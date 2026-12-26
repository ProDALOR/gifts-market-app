//! Unpublished snapshot construction with an on-disk change journal.
use crate::{
    state::State,
    storage::{self, Store},
};
use market_hub_protocol::wire as w;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tonic::Status;

mod journal;
mod sync;
pub(crate) use sync::SyncDownload;
pub struct SnapshotBuilder {
    store: Store,
    file: Arc<StagingFile>,
    state: Option<State>,
    timings: BuildTimings,
    lease: SnapshotLease,
    owner: Arc<()>,
}
/// Accumulated successful staging/replay work, excluding worker queue time.
#[derive(Clone, Copy, Default)]
pub(crate) struct BuildTimings {
    pub transactions: u64,
    pub state: Duration,
    pub db_wait: Duration,
    pub db_write: Duration,
    pub db_commit: Duration,
    pub history_payload: Duration,
    pub history_indexes: Duration,
}
#[cfg(test)]
pub(crate) struct Replayed {
    pub next_position: u64,
    pub cursor: String,
}
/// An opaque, finalized snapshot that only `ReplicaWriter` can publish.
pub struct PreparedSnapshot {
    pub(crate) store: Store,
    _file: Arc<StagingFile>,
    #[cfg(test)]
    pub(crate) timings: BuildTimings,
    pub(crate) owner: Arc<()>,
    pub(crate) verified_days: Vec<(i64, market_hub_protocol::sync_blocks::DayCacheRow)>,
    pub(crate) initial_indexed: bool,
    lease: Option<SnapshotLease>,
}
/// A temporary journal; writes seal at handoff and reads drain the remaining live tail.
#[derive(Clone)]
pub struct SnapshotJournal(Arc<JournalState>);
struct JournalState {
    store: journal::JournalStore,
    stats: Mutex<JournalStats>,
    open: AtomicBool,
    failed: AtomicBool,
    writes: Mutex<Vec<u8>>,
    lease: Weak<()>,
}
struct StagingFile(PathBuf, bool);
impl StagingFile {
    fn new(target: &Path, kind: &str) -> Self {
        let name = format!("building-{kind}-{}.redb", uuid::Uuid::new_v4());
        Self(target.with_file_name(name), true)
    }
}
impl Drop for StagingFile {
    fn drop(&mut self) {
        if self.1
            && let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not discard replica staging database");
        }
    }
}
pub(crate) fn discard_interrupted(
    directory: &Path,
    check: &impl Fn() -> Result<(), Status>,
) -> Result<(), Status> {
    for entry in std::fs::read_dir(directory).map_err(storage::failure)? {
        check()?;
        let entry = entry.map_err(storage::failure)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let temporary = ["building-journal-", "building-stage-"]
            .into_iter()
            .any(|prefix| {
                name.strip_prefix(prefix)
                    .and_then(|suffix| suffix.strip_suffix(".redb"))
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            });
        if temporary {
            std::fs::remove_file(entry.path()).map_err(storage::failure)?;
            tracing::info!(file = %name, "discarded interrupted replica staging file");
        }
    }
    Ok(())
}
#[derive(Clone, Copy, Default)]
pub(crate) struct JournalStats {
    pub transactions: u64,
    pub deliveries: u64,
    pub changes: u64,
    pub bytes: u64,
    pub write_time: Duration,
    pub discarded: u64,
    pub discarded_bytes: u64,
}
pub(crate) struct SnapshotLease {
    journal: SnapshotJournal,
    _token: Arc<()>,
}
impl SnapshotLease {
    pub(crate) fn open(target: &Path, token: Arc<()>) -> Result<Self, Status> {
        let journal = SnapshotJournal(Arc::new(JournalState {
            store: journal::JournalStore::open(target)?,
            stats: Mutex::default(),
            open: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            writes: Mutex::default(),
            lease: Arc::downgrade(&token),
        }));
        Ok(Self {
            journal,
            _token: token,
        })
    }

    pub(crate) fn journal(&self) -> SnapshotJournal {
        self.journal.clone()
    }
}
impl Drop for SnapshotLease {
    fn drop(&mut self) {
        // Closing on cancellation must not wait for a database writer. An
        // admitted push owns its own lease until its transaction has finished.
        self.journal.0.open.store(false, Ordering::Release);
    }
}
impl SnapshotBuilder {
    pub(crate) fn open(
        target: &Path,
        source: &str,
        owner: Arc<()>,
        lease: SnapshotLease,
    ) -> Result<Self, Status> {
        let file = Arc::new(StagingFile::new(target, "stage"));
        let store = Store::open(&file.0, source)?;
        Ok(Self {
            lease,
            owner,
            store,
            file,
            state: Some(State::default()),
            timings: BuildTimings::default(),
        })
    }
    #[cfg(test)]
    pub(crate) fn hold_write_for_test(&self) -> redb::WriteTransaction {
        self.store.hold_write_for_test()
    }
    pub fn journal(&self) -> SnapshotJournal {
        self.lease.journal()
    }
    pub fn append(&mut self, changes: &[w::Change]) -> Result<(), Status> {
        self.append_changes(changes)
    }
    #[cfg(test)]
    pub(crate) fn append_for_sync(&mut self, changes: &[w::Change]) -> Result<(), Status> {
        let result = self.store.write_sync_rows(|tables| {
            for change in changes {
                let Some(w::change::Change::Upsert(row)) = &change.change else {
                    return Err(Status::data_loss("invalid snapshot change"));
                };
                tables.insert(row)?;
            }
            Ok(())
        });
        if result.is_err() {
            self.state = None;
        }
        self.record_write(result?);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn timings(&self) -> BuildTimings {
        self.timings
    }
    fn append_changes<'a>(
        &mut self,
        changes: impl IntoIterator<Item = &'a w::Change> + Clone,
    ) -> Result<(), Status> {
        // No published view can share these roots. Any failure leaves None:
        // production abandons the build, so rebuilding it just to discard it
        // wastes a complete database scan and duplicates its RAM allocations.
        let mut state = self.state.take().ok_or_else(failed_builder)?;
        let started = Instant::now();
        state.apply(changes.clone())?;
        let state_time = started.elapsed();
        let applied = self.store.apply(changes, None)?;
        self.state = Some(state);
        self.timings.state += state_time;
        self.record_apply(applied);
        Ok(())
    }
    fn record_apply(&mut self, applied: storage::Applied) {
        self.record_write(applied.timings);
    }
    fn record_write(&mut self, timings: storage::WriteTimings) {
        self.timings.transactions += 1;
        self.timings.db_wait += timings.wait;
        self.timings.db_write += timings.write;
        self.timings.db_commit += timings.commit;
        self.timings.history_payload += timings.history_payload;
        self.timings.history_indexes += timings.history_indexes;
    }
    #[cfg(test)]
    pub fn replay(&mut self, position: u64) -> Result<Option<String>, Status> {
        Ok(self
            .replay_up_to(position, 1, usize::MAX)?
            .map(|replayed| replayed.cursor))
    }
    #[cfg(test)]
    pub(crate) fn replay_chunk(
        &mut self,
        position: u64,
        end: u64,
    ) -> Result<Option<Replayed>, Status> {
        self.replay_up_to(
            position,
            end.saturating_sub(position)
                .min(crate::limits::MAX_APPLY_BATCHES as u64) as usize,
            crate::limits::MAX_APPLY_BYTES,
        )
    }
    #[cfg(test)]
    fn replay_up_to(
        &mut self,
        position: u64,
        deliveries: usize,
        bytes: usize,
    ) -> Result<Option<Replayed>, Status> {
        if self.state.is_none() {
            return Err(failed_builder());
        }
        let mut batches = self.lease.journal.range(position, deliveries, bytes)?;
        if batches.is_empty() {
            return Ok(None);
        }
        if batches.iter().any(|batch| batch.cursor.is_empty()) {
            return Err(Status::data_loss("empty snapshot journal checkpoint"));
        }
        let next_position = position + batches.len() as u64;
        if batches.iter().any(|batch| !batch.changes.is_empty()) {
            // Borrow decoded changes directly for both passes. Flattening into
            // a second Vec copied every large Change wrapper during catch-up.
            self.append_changes(batches.iter().flat_map(|batch| &batch.changes))?;
        }
        Ok(Some(Replayed {
            next_position,
            cursor: batches.pop().unwrap().cursor,
        }))
    }
    pub fn finish(self, cursor: &str) -> Result<PreparedSnapshot, Status> {
        self.finish_inner(cursor, true)
    }
    #[cfg(test)]
    pub(crate) fn finish_streaming(self, cursor: &str) -> Result<PreparedSnapshot, Status> {
        self.finish_inner(cursor, false)
    }
    fn finish_inner(mut self, cursor: &str, seal: bool) -> Result<PreparedSnapshot, Status> {
        if cursor.is_empty() {
            return Err(Status::data_loss("missing snapshot checkpoint"));
        }
        if self.state.is_none() {
            return Err(failed_builder());
        }
        // Serialize closing with admitted journal writes, including tracked storage jobs.
        if seal {
            self.lease.journal.close()?;
        }
        let finalizing = self.store.finish(cursor)?;
        self.timings.transactions += 1;
        self.timings.db_wait += finalizing.wait;
        self.timings.db_write += finalizing.write;
        self.timings.db_commit += finalizing.commit;
        self.timings.history_indexes += finalizing.history_indexes;
        self.prepare()
    }
    pub(crate) fn prepare(self) -> Result<PreparedSnapshot, Status> {
        self.state.ok_or_else(failed_builder)?;
        Ok(PreparedSnapshot {
            store: self.store,
            _file: self.file,
            #[cfg(test)]
            timings: self.timings,
            owner: self.owner,
            verified_days: Vec::new(),
            initial_indexed: false,
            lease: Some(self.lease),
        })
    }
}
fn failed_builder() -> Status {
    Status::failed_precondition("snapshot builder must be discarded after a failed batch")
}
impl PreparedSnapshot {
    pub(crate) fn file_path(&self) -> &Path {
        &self._file.0
    }

    pub(crate) fn take_journal_lease(&mut self) -> SnapshotLease {
        self.lease.take().expect("snapshot journal lease")
    }
    #[cfg(test)]
    pub(crate) fn seal_journal(&self) -> Result<JournalStats, Status> {
        let lease = self.lease.as_ref().expect("snapshot journal lease");
        lease.journal.close()?;
        lease.journal.stats()
    }
}
impl SnapshotJournal {
    pub(crate) fn range(
        &self,
        position: u64,
        batches: usize,
        bytes: usize,
    ) -> Result<Vec<w::Batch>, Status> {
        if self.0.failed.load(Ordering::Acquire) {
            return Err(Status::failed_precondition(
                "snapshot journal write failed; discard build",
            ));
        }
        self.0.store.range(position, batches, bytes)
    }
    #[cfg(test)]
    pub(crate) fn hold_write_for_test(&self) -> redb::WriteTransaction {
        self.0.store.hold_write()
    }
    #[cfg(test)]
    pub(crate) fn admitted_for_test(&self) -> usize {
        self.0.lease.strong_count()
    }
    pub fn push(&self, batch: &w::Batch) -> Result<(), Status> {
        self.push_many(std::slice::from_ref(batch))
    }
    pub fn push_many(&self, batches: &[w::Batch]) -> Result<(), Status> {
        if !self.try_push_many(batches, crate::limits::MAX_BOOTSTRAP_JOURNAL_BYTES)? {
            return Err(Status::resource_exhausted(
                "snapshot journal exceeds disk budget",
            ));
        }
        Ok(())
    }
    pub(crate) fn try_push_many(
        &self,
        batches: &[w::Batch],
        byte_limit: u64,
    ) -> Result<bool, Status> {
        let mut buffer = self.0.writes.lock().map_err(storage::failure)?;
        if !self.0.open.load(Ordering::Acquire) {
            return Err(Status::failed_precondition("snapshot journal is closed"));
        }
        let _lease = self
            .0
            .lease
            .upgrade()
            .ok_or_else(|| Status::failed_precondition("snapshot journal is closed"))?;
        if !batches.is_empty() {
            use prost::Message;
            let stats = self.stats()?;
            let mut remaining =
                byte_limit.saturating_sub(stats.bytes.saturating_sub(stats.discarded_bytes));
            for batch in batches {
                let size = batch.encoded_len() as u64;
                if size > remaining {
                    return Ok(false);
                }
                remaining -= size;
            }
            let started = Instant::now();
            let bytes = self
                .0
                .store
                .append(stats.deliveries, batches, &mut buffer)
                .inspect_err(|_| {
                    self.0.failed.store(true, Ordering::Release);
                    self.0.open.store(false, Ordering::Release);
                })?;
            let mut stats = self.0.stats.lock().map_err(storage::failure)?;
            stats.write_time += started.elapsed();
            stats.transactions += 1;
            stats.deliveries += batches.len() as u64;
            stats.changes += batches
                .iter()
                .map(|batch| batch.changes.len() as u64)
                .sum::<u64>();
            stats.bytes += bytes as u64;
        }
        Ok(true)
    }
    /// Forget an already transferred prefix. The remaining positions stay
    /// absolute so writes and reads can run independently.
    pub(crate) fn reclaim(&self, position: u64) -> Result<(), Status> {
        const STEP: u64 = 256;
        // Only the catch-up reader advances discarded. Appends update the
        // other counters and need the write lock only during actual cleanup.
        let from = self.stats()?.discarded;
        if position.saturating_sub(from) < STEP {
            return Ok(());
        }
        let _writes = self.0.writes.lock().map_err(storage::failure)?;
        let until = from + STEP;
        let bytes = self.0.store.discard(from, until)?;
        let mut stats = self.0.stats.lock().map_err(storage::failure)?;
        stats.discarded = until;
        stats.discarded_bytes += bytes;
        Ok(())
    }
    pub(crate) fn stats(&self) -> Result<JournalStats, Status> {
        Ok(*self.0.stats.lock().map_err(storage::failure)?)
    }
    fn close(&self) -> Result<(), Status> {
        self.0.open.store(false, Ordering::Release);
        // Finalization must wait for admitted pushes before flushing/removing
        // their journal. Waiting pushes see closed and cannot write afterwards.
        drop(self.0.writes.lock().map_err(storage::failure)?);
        if self.0.failed.load(Ordering::Acquire) {
            return Err(Status::failed_precondition(
                "snapshot journal write failed; discard build",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ReplicaWriter, state,
        tests::{catalog, entity, order, read, upsert},
    };
    use market_hub_protocol::wire as w;

    #[tokio::test]
    async fn abandoning_a_builder_does_not_wait_for_an_admitted_journal_write() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let builder = writer.begin_snapshot().unwrap();
        let journal = builder.journal();
        let transaction = journal.0.store.hold_write();
        let writing = journal.clone();
        let job = tokio::task::spawn_blocking(move || {
            writing.push(&w::Batch {
                cursor: "queued".into(),
                changes: vec![],
            })
        });
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while journal.0.lease.strong_count() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        if !admitted {
            drop(transaction);
            let _ = job.await;
            panic!("journal write was not admitted");
        }
        let (dropped, done) = tokio::sync::oneshot::channel();
        let dropping = std::thread::spawn(move || {
            drop(builder);
            let _ = dropped.send(());
        });
        let prompt = tokio::time::timeout(std::time::Duration::from_millis(100), done)
            .await
            .is_ok();
        let exclusive = writer.begin_snapshot().is_err();
        // Release before asserting, so an old blocking destructor cannot hang a failed test.
        drop(transaction);
        let result = job.await.unwrap();
        dropping.join().unwrap();
        assert!(
            prompt,
            "builder drop must not wait on journal/database locks"
        );
        assert!(
            exclusive,
            "admitted writes retain the exclusive build lease"
        );
        result.unwrap();
        assert!(
            journal
                .push(&w::Batch {
                    cursor: "closed".into(),
                    changes: vec![]
                })
                .is_err()
        );
        assert!(writer.begin_snapshot().is_ok());
    }

    #[test]
    fn uncertain_staging_commits_cannot_be_finished_or_reused() {
        for committed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut writer = ReplicaWriter::open(directory.path(), "test").unwrap();
            let mut initial = writer.begin_snapshot().unwrap();
            initial.append(&catalog()).unwrap();
            writer
                .install_snapshot(initial.finish("old").unwrap())
                .unwrap();
            let mut builder = writer.begin_snapshot().unwrap();
            builder.append(&catalog()).unwrap();
            builder.store.fail_commit_once(committed);
            assert!(
                builder
                    .append(&[upsert(entity(w::entity::Entity::Order(order(
                        "new", "1", None
                    ))))])
                    .is_err()
            );
            assert!(builder.append(&[]).is_err());
            assert!(builder.replay(0).is_err());
            assert!(builder.finish("new").is_err());
            assert_eq!(writer.cursor().unwrap(), "old");
            drop(writer);
            let mut reopened = ReplicaWriter::open(directory.path(), "test").unwrap();
            assert_eq!(reopened.cursor().unwrap(), "old");
            assert!(reopened.begin_snapshot().is_ok());
        }
    }

    #[test]
    fn failed_staging_storage_validation_aborts_without_rebuilding_ram() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        builder
            .append(&[upsert(entity(w::entity::Entity::Order(order(
                "sale",
                "1",
                Some(1),
            ))))])
            .unwrap();
        // RAM accepts execution removal, while storage rejects changing immutable history.
        let rejected = upsert(entity(w::entity::Entity::Order(order("new", "2", None))));
        let conflict = upsert(entity(w::entity::Entity::Order(order(
            "sale",
            "3",
            Some(1),
        ))));
        assert!(builder.append(&[rejected, conflict]).is_err());
        assert!(builder.state.is_none());
        assert!(
            builder
                .store
                .state()
                .unwrap()
                .entity(
                    &state::entity_key(&entity(w::entity::Entity::Order(order("new", "2", None))))
                        .unwrap()
                )
                .is_none()
        );
        assert!(builder.finish("failed").is_err());
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        builder
            .append(&[upsert(entity(w::entity::Entity::Order(order(
                "accepted", "4", None,
            ))))])
            .unwrap();
        writer
            .install_snapshot(builder.finish("ok").unwrap())
            .unwrap();
        let result = writer.reader().read(read(1, false)).unwrap();
        assert_eq!(result.page.entities.len(), 1);
        assert_eq!(
            state::order(&result.page.entities[0]).unwrap().id,
            "accepted"
        );
        drop(writer);
        let writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let result = writer.reader().read(read(1, false)).unwrap();
        assert_eq!(result.page.entities.len(), 1);
        assert_eq!(
            state::order(&result.page.entities[0]).unwrap().id,
            "accepted"
        );
    }

    #[test]
    fn snapshot_builds_are_exclusive_and_failed_appends_do_not_publish_partial_state() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let reader = writer.reader();
        let mut builder = writer.begin_snapshot().unwrap();
        let journal = builder.journal();
        assert!(writer.begin_snapshot().is_err());
        builder.append(&catalog()).unwrap();
        assert!(
            builder
                .append(&[
                    upsert(entity(w::entity::Entity::Order(order(
                        "rejected", "1", None
                    )))),
                    w::Change { change: None },
                ])
                .is_err()
        );
        assert!(!reader.status().ready);
        assert!(builder.state.is_none());
        assert!(builder.finish("failed").is_err());
        let batch = w::Batch {
            cursor: "c1".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "accepted", "1", None,
            ))))],
        };
        assert!(journal.push(&batch).is_err());
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        let journal = builder.journal();
        journal.push(&batch).unwrap();
        assert_eq!(builder.replay(0).unwrap(), Some("c1".into()));
        assert_eq!(builder.replay(1).unwrap(), None);
        let snapshot = builder.finish("c1").unwrap();
        assert!(journal.push(&batch).is_err());
        assert!(
            writer.begin_snapshot().is_err(),
            "the prepared snapshot still owns the build lease"
        );
        writer.install_snapshot(snapshot).unwrap();
        let result = reader.read(read(1, false)).unwrap();
        assert_eq!(result.page.cursor, "c1");
        assert_eq!(result.page.entities.len(), 1);
        assert_eq!(
            state::order(&result.page.entities[0]).unwrap().id,
            "accepted"
        );
        let next = writer.begin_snapshot().unwrap();
        let abandoned_journal = next.journal();
        drop(next);
        assert!(abandoned_journal.push(&batch).is_err());
        assert!(writer.begin_snapshot().is_ok());
    }
    #[test]
    fn a_prepared_snapshot_cannot_replace_a_different_writer_even_in_the_same_directory() {
        let directory = tempfile::tempdir().unwrap();
        let mut old_writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let mut old_builder = old_writer.begin_snapshot().unwrap();
        old_builder.append(&catalog()).unwrap();
        let old_snapshot = old_builder.finish("old").unwrap();
        drop(old_writer);
        let mut writer = ReplicaWriter::open(directory.path(), "test").unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        let snapshot = builder.finish("current").unwrap();
        assert!(writer.install_snapshot(old_snapshot).is_err());
        assert!(snapshot._file.0.exists());
        assert_eq!(writer.cursor().unwrap(), "");
        writer.install_snapshot(snapshot).unwrap();
        assert_eq!(writer.cursor().unwrap(), "current");
        assert_eq!(
            writer.reader().read(read(1, false)).unwrap().page.cursor,
            "current"
        );
    }
    #[test]
    fn grouped_replay_is_ordered_bounded_atomic_and_durable() {
        let directory = tempfile::tempdir().unwrap();
        {
            let mut writer = ReplicaWriter::open(directory.path(), "grouped-replay").unwrap();
            let reader = writer.reader();
            let mut builder = writer.begin_snapshot().unwrap();
            builder.append(&catalog()).unwrap();
            builder
                .append(&[upsert(entity(w::entity::Entity::Order(order(
                    "listing", "999", None,
                ))))])
                .unwrap();
            let journal = builder.journal();
            for index in 0..130 {
                let mut changes = if index % 3 == 0 {
                    vec![]
                } else {
                    vec![upsert(entity(w::entity::Entity::Order(order(
                        "listing",
                        &index.to_string(),
                        None,
                    ))))]
                };
                if index == 65 {
                    changes.push(upsert(entity(w::entity::Entity::Order(order(
                        "sale",
                        "2",
                        Some(1),
                    )))));
                }
                journal
                    .push(&w::Batch {
                        cursor: format!("c{index}"),
                        changes,
                    })
                    .unwrap();
            }
            let mut position = 0;
            let mut cursor = String::new();
            for expected in [64, 128, 130] {
                let replayed = builder.replay_chunk(position, 130).unwrap().unwrap();
                assert_eq!(replayed.next_position, expected);
                assert_eq!(replayed.cursor, format!("c{}", expected - 1));
                position = replayed.next_position;
                cursor = replayed.cursor;
                assert!(
                    !reader.status().ready,
                    "Staged replay must remain unpublished"
                );
            }
            assert!(builder.replay_chunk(position, 130).unwrap().is_none());
            let prepared = builder.finish(&cursor).unwrap();
            assert!(!journal.0.open.load(std::sync::atomic::Ordering::Acquire));
            writer.install_snapshot(prepared).unwrap();
            assert_eq!(reader.cursor().unwrap(), "c129");
            assert_eq!(
                state::order(&reader.read(read(1, false)).unwrap().page.entities[0])
                    .unwrap()
                    .price,
                "128"
            );
            assert_eq!(reader.read(read(0, true)).unwrap().page.entities.len(), 1);
        }
        let restored = ReplicaWriter::open(directory.path(), "grouped-replay").unwrap();
        assert_eq!(restored.cursor().unwrap(), "c129");
        assert_eq!(
            state::order(
                &restored
                    .reader()
                    .read(read(1, false))
                    .unwrap()
                    .page
                    .entities[0]
            )
            .unwrap()
            .price,
            "128"
        );
        assert_eq!(
            restored
                .reader()
                .read(read(0, true))
                .unwrap()
                .page
                .entities
                .len(),
            1
        );
    }
    #[test]
    fn replay_respects_byte_budget_and_rejects_a_whole_invalid_chunk() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "bounded-replay").unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        let journal = builder.journal();
        for index in 0..2 {
            let mut row = order(&format!("large-{index}"), "1", None);
            row.meta.insert("payload".into(), "x".repeat(600 * 1024));
            journal
                .push(&w::Batch {
                    cursor: format!("c{index}"),
                    changes: vec![upsert(entity(w::entity::Entity::Order(row)))],
                })
                .unwrap();
        }
        assert_eq!(
            builder.replay_chunk(0, 2).unwrap().unwrap().next_position,
            1
        );
        assert_eq!(
            builder.replay_chunk(1, 2).unwrap().unwrap().next_position,
            2
        );
        let valid = entity(w::entity::Entity::Order(order("rejected", "1", None)));
        let key = state::entity_key(&valid).unwrap();
        journal
            .push(&w::Batch {
                cursor: "valid-prefix".into(),
                changes: vec![upsert(valid)],
            })
            .unwrap();
        journal
            .push(&w::Batch {
                cursor: "invalid-tail".into(),
                changes: vec![w::Change { change: None }],
            })
            .unwrap();
        assert!(builder.replay_chunk(2, 4).is_err());
        assert!(builder.state.is_none());
        assert!(builder.store.state().unwrap().entity(&key).is_none());
        assert!(builder.finish("failed").is_err());
        assert!(!writer.reader().status().ready);
    }
}

#[cfg(test)]
mod isolated_journal_tests {
    use super::*;
    use crate::{ReplicaWriter, test_support::*};
    #[test]
    fn interrupted_journal_cleanup_preserves_canonical_checkpoint_and_unrelated_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "recovery").unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        writer
            .install_snapshot(builder.finish("canonical").unwrap())
            .unwrap();
        drop(writer);
        let abandoned = directory
            .path()
            .join(format!("building-journal-{}.redb", uuid::Uuid::new_v4()));
        let unrelated = directory.path().join("building-journal-user-notes.redb");
        std::fs::write(&abandoned, b"incomplete").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();
        let writer = ReplicaWriter::open(directory.path(), "recovery").unwrap();
        assert_eq!(writer.cursor().unwrap(), "canonical");
        assert!(!abandoned.exists());
        assert!(unrelated.exists());
    }
    #[test]
    fn failed_or_uncertain_journal_commit_cannot_publish_a_snapshot() {
        for committed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut writer = ReplicaWriter::open(directory.path(), "journal-fault").unwrap();
            let mut initial = writer.begin_snapshot().unwrap();
            initial.append(&catalog()).unwrap();
            writer
                .install_snapshot(initial.finish("old").unwrap())
                .unwrap();
            let mut builder = writer.begin_snapshot().unwrap();
            builder.append(&catalog()).unwrap();
            let journal = builder.journal();
            journal.0.store.fail_commit_once(committed);
            assert!(
                journal
                    .push(&w::Batch {
                        cursor: "uncertain".into(),
                        changes: vec![]
                    })
                    .is_err()
            );
            assert_eq!(journal.stats().unwrap().deliveries, 0);
            assert!(builder.replay(0).is_err());
            assert!(builder.finish("new").is_err());
            assert_eq!(writer.cursor().unwrap(), "old");
            drop(writer);
            let writer = ReplicaWriter::open(directory.path(), "journal-fault").unwrap();
            assert_eq!(writer.cursor().unwrap(), "old");
        }
    }
    #[test]
    fn journal_budget_is_checked_before_transaction_and_cannot_advance_position() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "budget").unwrap();
        let builder = writer.begin_snapshot().unwrap();
        let journal = builder.journal();
        journal.0.stats.lock().unwrap().bytes = crate::limits::MAX_BOOTSTRAP_JOURNAL_BYTES;
        let error = journal
            .push(&w::Batch {
                cursor: "not-stored".into(),
                changes: vec![],
            })
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert_eq!(journal.stats().unwrap().deliveries, 0);
        assert!(journal.0.store.range(0, 1, 1024).unwrap().is_empty());
    }
    #[test]
    fn execution_indexes_are_complete_before_a_durable_snapshot_is_exposed() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "indexes").unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        for i in 1..10 {
            builder
                .append(&[upsert(entity(w::entity::Entity::Order(order(
                    &format!("e{i}"),
                    &i.to_string(),
                    Some(i),
                ))))])
                .unwrap();
        }
        assert!(!writer.reader().status().ready);
        writer
            .install_snapshot(builder.finish("indexed").unwrap())
            .unwrap();
        assert_eq!(
            writer
                .reader()
                .read(w::ReadRequest {
                    limit: 100,
                    ..read(0, true)
                })
                .unwrap()
                .page
                .entities
                .len(),
            9
        );
        drop(writer);
        let writer = ReplicaWriter::open(directory.path(), "indexes").unwrap();
        assert_eq!(writer.cursor().unwrap(), "indexed");
        assert_eq!(
            writer
                .reader()
                .read(w::ReadRequest {
                    limit: 100,
                    ..read(0, true)
                })
                .unwrap()
                .page
                .entities
                .len(),
            9
        );
    }
}
