//! Session-independent transfer data. A Watch journal belongs to one snapshot baseline.
use super::*;
use crate::storage::{InitialIndexBatch, InitialIndexCursor, InitialIndexWork, WriteTimings};
use market_hub_protocol::sync_blocks::{self, BlockDigest, BlockId, DayCacheRow, day_cache_row};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const STAGING_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

pub(crate) struct SyncDownload {
    store: Store,
    file: Arc<StagingFile>,
    expected: BTreeMap<BlockId, w::SnapshotBlock>,
    complete: BTreeSet<BlockId>,
    partial: BTreeMap<BlockId, Prefix>,
    pending_indexes: BTreeSet<i64>,
    indexed: BTreeMap<i64, InitialIndexCursor>,
    timings: BuildTimings,
    last_flush: Instant,
}

#[derive(Default)]
struct Prefix {
    digest: BlockDigest,
    position: Option<w::SnapshotRowPosition>,
}

impl SyncDownload {
    #[cfg(test)]
    pub(crate) fn indexed_rows(&self, day: i64) -> u64 {
        self.indexed.get(&day).map_or(0, |cursor| cursor.rows)
    }

    fn path(target: &Path) -> PathBuf {
        target.with_file_name("replica-staging.redb")
    }

    pub(crate) fn discard(target: &Path) -> Result<(), Status> {
        match std::fs::remove_file(Self::path(target)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage::failure(error)),
        }
    }

    pub(crate) fn open(
        target: &Path,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let path = Self::path(target);
        let existed = path.try_exists().map_err(storage::failure)?;
        let file = Arc::new(StagingFile(path, false));
        let result = match Self::load(file.clone(), source, check) {
            Err(error)
                if existed
                    && matches!(
                        error.code(),
                        tonic::Code::DataLoss | tonic::Code::FailedPrecondition
                    ) =>
            {
                tracing::warn!(%error, "discarding unusable replica staging database");
                Self::discard(target)?;
                Self::load(file, source, check)
            }
            result => result,
        }?;
        #[cfg(unix)]
        std::fs::File::open(target.parent().expect("replica directory"))
            .and_then(|dir| dir.sync_all())
            .map_err(storage::failure)?;
        Ok(result)
    }

    fn load(
        file: Arc<StagingFile>,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let store = Store::open_checked(&file.0, source, check)?;
        store.init_sync_stage()?;
        let progress = store.sync_progress()?;
        // A streaming digest is session-local. Restart at a block boundary
        // while retaining verified blocks and their committed index cursors.
        store.discard_sync_blocks(&progress.incomplete, &progress.indexed, check)?;
        let pending_indexes = progress
            .complete
            .iter()
            .filter_map(|(id, block)| {
                let BlockId::Executions(day) = id else {
                    return None;
                };
                (progress.indexed.get(day).map_or(0, |cursor| cursor.rows) < block.rows)
                    .then_some(*day)
            })
            .collect();
        let complete = progress.complete.keys().cloned().collect();
        Ok(Self {
            file,
            store,
            expected: progress.complete,
            complete,
            partial: BTreeMap::new(),
            pending_indexes,
            indexed: progress.indexed,
            timings: BuildTimings::default(),
            last_flush: Instant::now(),
        })
    }

    pub(crate) fn has_blocks(&self) -> bool {
        !self.complete.is_empty() || !self.partial.is_empty()
    }

    pub(crate) fn archive_rows(&self) -> (u64, u64) {
        self.expected
            .iter()
            .filter(|(id, _)| matches!(id, BlockId::Executions(_)))
            .fold((0, 0), |(downloaded, total), (id, block)| {
                let rows = if self.complete.contains(id) {
                    block.rows
                } else {
                    self.partial
                        .get(id)
                        .map_or(0, |prefix| prefix.digest.size().0)
                };
                (downloaded + rows, total + block.rows)
            })
    }

    pub(crate) fn flush(&mut self) -> Result<(), Status> {
        self.store.flush_sync_stage()?;
        self.last_flush = Instant::now();
        Ok(())
    }

    pub(crate) fn rebase(
        &mut self,
        expected: BTreeMap<BlockId, w::SnapshotBlock>,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(usize, u64), Status> {
        let discard: BTreeSet<_> = self
            .complete
            .iter()
            .chain(self.partial.keys())
            .filter(|id| expected.get(*id) != self.expected.get(*id))
            .cloned()
            .collect();
        self.store
            .discard_sync_blocks(&discard, &self.indexed, check)?;
        self.complete.retain(|id| !discard.contains(id));
        self.partial.retain(|id, _| !discard.contains(id));
        self.pending_indexes
            .retain(|day| !discard.contains(&BlockId::Executions(*day)));
        self.indexed
            .retain(|day, _| !discard.contains(&BlockId::Executions(*day)));
        self.expected = expected;
        self.timings = BuildTimings::default();
        let rows = self
            .complete
            .iter()
            .map(|id| self.expected[id].rows)
            .sum::<u64>()
            + self
                .partial
                .values()
                .map(|prefix| prefix.digest.size().0)
                .sum::<u64>();
        Ok((self.complete.len(), rows))
    }

    pub(crate) fn request(
        &self,
        ids: impl Iterator<Item = BlockId>,
    ) -> (Vec<BlockId>, Vec<(BlockId, w::SnapshotRowPosition)>) {
        let missing: Vec<_> = ids.filter(|id| !self.complete.contains(id)).collect();
        let resume = missing
            .iter()
            .filter_map(|id| {
                let position = self.partial.get(id)?.position.clone()?;
                Some((id.clone(), position))
            })
            .collect();
        (missing, resume)
    }

    pub(crate) fn append(
        &mut self,
        pages: &[w::SnapshotRows],
    ) -> Result<(BuildTimings, bool), Status> {
        let mut history_verified = false;
        let durable = self.last_flush.elapsed() >= STAGING_FLUSH_INTERVAL;
        let timing = self.store.write_sync_rows_with(durable, |tables| {
            for page in pages {
                let id = page
                    .block
                    .as_ref()
                    .ok_or_else(|| Status::data_loss("missing snapshot page block"))?;
                let id = BlockId::try_from(id).map_err(Status::data_loss)?;
                let expected = self
                    .expected
                    .get(&id)
                    .filter(|_| !self.complete.contains(&id))
                    .ok_or_else(|| Status::data_loss("unexpected snapshot block"))?;
                if !page.complete && !self.partial.contains_key(&id) {
                    tables.record_block(expected, false)?;
                }
                let prefix = self.partial.entry(id.clone()).or_default();
                for entity in &page.entities {
                    if !id.contains(entity) {
                        return Err(Status::data_loss(
                            "snapshot row is outside its declared block",
                        ));
                    }
                    prefix.digest.push(tables.insert(entity)?);
                    let (rows, bytes) = prefix.digest.size();
                    if rows > expected.rows || bytes > expected.bytes {
                        return Err(Status::data_loss("snapshot block exceeds declared size"));
                    }
                }
                if page.complete {
                    let actual = self
                        .partial
                        .remove(&id)
                        .expect("staged prefix")
                        .digest
                        .finish(id.clone());
                    if actual != *expected {
                        return Err(Status::data_loss(
                            "downloaded rows differ from snapshot manifest",
                        ));
                    }
                    tables.record_block(expected, true)?;
                    if let BlockId::Executions(day) = id {
                        self.pending_indexes.insert(day);
                        history_verified = true;
                    }
                    self.complete.insert(id);
                } else if let Some(last) = page.entities.last() {
                    prefix.position =
                        Some(sync_blocks::row_position(last).map_err(Status::data_loss)?);
                }
            }
            Ok(())
        })?;
        if durable {
            self.last_flush = Instant::now();
        }
        self.timings.transactions += 1;
        self.timings.db_wait += timing.wait;
        self.timings.db_write += timing.write;
        self.timings.db_commit += timing.commit;
        if pages.iter().all(|page| {
            page.block.as_ref().is_some_and(|id| {
                matches!(id.kind, Some(w::snapshot_block_id::Kind::ExecutionDay(_)))
            })
        }) {
            self.timings.history_payload += timing.write;
        }
        Ok((self.timings, history_verified))
    }

    pub(crate) fn index_work(
        &self,
        lane: i64,
        lanes: i64,
        max_days: usize,
    ) -> Vec<InitialIndexWork> {
        self.pending_indexes
            .iter()
            .copied()
            .filter(|day| day.rem_euclid(lanes) == lane)
            .take(max_days)
            .map(|day| InitialIndexWork {
                day,
                total: self.expected[&BlockId::Executions(day)].rows,
                previous: self.indexed.get(&day).cloned(),
            })
            .collect()
    }

    pub(crate) fn index_store(&self) -> Store {
        self.store.clone()
    }

    pub(crate) fn write_indexes(
        &mut self,
        work: &[InitialIndexWork],
        batch: InitialIndexBatch,
    ) -> Result<WriteTimings, Status> {
        for (work, cursor) in work.iter().zip(&batch.cursors) {
            if !self.pending_indexes.contains(&work.day)
                || self.indexed.get(&work.day) != work.previous.as_ref()
                || cursor.rows > work.total
            {
                return Err(Status::data_loss(
                    "execution index work no longer matches staging",
                ));
            }
        }
        let cursors = batch.cursors.clone();
        let durable = self.last_flush.elapsed() >= STAGING_FLUSH_INTERVAL;
        let timing = self.store.write_initial_indexes(batch, work, durable)?;
        if durable {
            self.last_flush = Instant::now();
        }
        for (work, cursor) in work.iter().zip(cursors) {
            if cursor.rows == work.total {
                self.pending_indexes.remove(&work.day);
            }
            self.indexed.insert(work.day, cursor);
        }
        Ok(timing)
    }

    pub(crate) fn verify(&self, ids: impl Iterator<Item = BlockId>) -> Result<(), Status> {
        if ids.into_iter().any(|id| !self.complete.contains(&id)) {
            return Err(Status::data_loss("missing complete snapshot block"));
        }
        Ok(())
    }

    pub(crate) fn staged(&self) -> Result<storage::Snapshot, Status> {
        self.store.snapshot()
    }

    pub(crate) fn indexed_history(&self) -> Result<Option<storage::Snapshot>, Status> {
        // A retry can retain a prefix in an older group. Never open a public
        // read transaction containing those still-unverified executions.
        if self.indexed.is_empty()
            || !self.pending_indexes.is_empty()
            || self
                .partial
                .keys()
                .any(|id| matches!(id, BlockId::Executions(_)))
        {
            return Ok(None);
        }
        self.staged().map(Some)
    }

    pub(crate) fn prepare(
        &self,
        owner: Arc<()>,
        lease: SnapshotLease,
    ) -> Result<PreparedSnapshot, Status> {
        self.verify(self.expected.keys().cloned())?;
        let verified_days: Vec<(i64, DayCacheRow)> = self
            .expected
            .iter()
            .filter_map(|(id, block)| match id {
                BlockId::Executions(day) => Some((*day, day_cache_row(0, block))),
                _ => None,
            })
            .collect();
        Ok(PreparedSnapshot {
            store: self.store.clone(),
            _file: self.file.clone(),
            owner,
            #[cfg(test)]
            timings: self.timings,
            verified_days,
            initial_indexed: self.pending_indexes.is_empty(),
            lease: Some(lease),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{entity, order};

    fn sale(id: &str, price: &str, day: i64) -> w::Entity {
        entity(w::entity::Entity::Order(order(
            id,
            price,
            Some(day * sync_blocks::DAY_MS),
        )))
    }

    fn page(id: BlockId, entities: Vec<w::Entity>, complete: bool) -> w::SnapshotRows {
        w::SnapshotRows {
            block: Some(id.into()),
            entities,
            complete,
        }
    }

    fn descriptors(rows: &[w::Entity]) -> BTreeMap<BlockId, w::SnapshotBlock> {
        let mut manifest = sync_blocks::ManifestBuilder::default();
        let mut buffer = Vec::new();
        for row in rows {
            manifest.push_entity(row, &mut buffer).unwrap();
        }
        manifest
            .finish()
            .into_iter()
            .map(|block| {
                (
                    BlockId::try_from(block.id.as_ref().unwrap()).unwrap(),
                    block,
                )
            })
            .collect()
    }

    fn restart_fixture() -> (Vec<w::Entity>, Vec<w::Entity>) {
        let verified = (0..=crate::limits::MAX_SNAPSHOT_ROWS)
            .map(|n| sale(&format!("sale-{n:05}"), "1", 1))
            .collect();
        let interrupted = vec![sale("a", "2", 2), sale("b", "2", 2)];
        (verified, interrupted)
    }

    #[test]
    #[ignore = "subprocess for staging crash recovery"]
    fn stage_crash_child() {
        let path = PathBuf::from(std::env::var_os("MARKET_TEST_STAGE_CRASH_DB").unwrap());
        let (verified, interrupted) = restart_fixture();
        let mut stage = SyncDownload::open(&path, "restart", &|| Ok(())).unwrap();
        let mut expected = descriptors(&verified);
        expected.extend(descriptors(&interrupted));
        stage.rebase(expected, &|| Ok(())).unwrap();
        stage
            .append(&[
                page(BlockId::Executions(1), verified, true),
                page(BlockId::Executions(2), interrupted[..1].to_vec(), false),
            ])
            .unwrap();
        let work = stage.index_work(0, 1, 1);
        let batch = stage
            .store
            .prepare_initial_indexes(
                &work,
                crate::limits::MAX_SNAPSHOT_ROWS,
                crate::limits::MAX_HISTORY_INDEX_BYTES,
                &|| Ok(()),
            )
            .unwrap();
        stage.write_indexes(&work, batch).unwrap();
        stage.flush().unwrap();
        std::process::exit(77);
    }

    #[test]
    fn crash_reuses_verified_blocks_and_committed_index_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "staging::sync::tests::stage_crash_child",
            ])
            .env("MARKET_TEST_STAGE_CRASH_DB", &path)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(77), "{:?}", child);
        assert!(!path.exists(), "crash must not install a checkpoint");
        let (verified, interrupted) = restart_fixture();
        let mut stage = SyncDownload::open(&path, "restart", &|| Ok(())).unwrap();
        let mut expected = descriptors(&verified);
        expected.extend(descriptors(&interrupted));
        assert_eq!(
            stage.rebase(expected, &|| Ok(())).unwrap(),
            (1, verified.len() as u64)
        );
        assert_eq!(
            stage.indexed_rows(1),
            crate::limits::MAX_SNAPSHOT_ROWS as u64
        );
        let (missing, cursors) =
            stage.request([BlockId::Executions(1), BlockId::Executions(2)].into_iter());
        assert_eq!(missing, [BlockId::Executions(2)]);
        assert!(cursors.is_empty());
        // The old unverified prefix was discarded, so starting at the first row is safe.
        stage
            .append(&[page(BlockId::Executions(2), interrupted, true)])
            .unwrap();
        let work = stage.index_work(0, 1, 2);
        let batch = stage
            .store
            .prepare_initial_indexes(
                &work,
                8_000,
                crate::limits::MAX_HISTORY_INDEX_BYTES,
                &|| Ok(()),
            )
            .unwrap();
        assert_eq!(batch.rows, 3);
        stage.write_indexes(&work, batch).unwrap();
        assert!(stage.indexed_history().unwrap().is_some());
    }

    #[test]
    fn a_busy_staging_database_is_preserved_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let stage = SyncDownload::open(&path, "retry", &|| Ok(())).unwrap();
        let pinned = stage.staged().unwrap();
        drop(stage);
        assert!(SyncDownload::open(&path, "retry", &|| Ok(())).is_err());
        assert!(SyncDownload::path(&path).exists());
        drop(pinned);
        assert!(SyncDownload::open(&path, "retry", &|| Ok(())).is_ok());
    }

    #[test]
    fn rebase_discards_only_indexes_for_changed_days_including_partial_index_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged =
            SyncDownload::open(&dir.path().join("replica.redb"), "retry", &|| Ok(())).unwrap();
        let rows: Vec<_> = (0..=crate::limits::MAX_SNAPSHOT_ROWS)
            .map(|n| sale(&format!("sale-{n:05}"), "1", 1))
            .collect();
        let kept = sale("kept", "2", 2);
        let day_one = BlockId::Executions(1);
        let day_two = BlockId::Executions(2);
        let mut expected = descriptors(&rows);
        expected.extend(descriptors(std::slice::from_ref(&kept)));
        staged.rebase(expected, &|| Ok(())).unwrap();
        let (prefix, tail) = rows.split_at(crate::limits::MAX_SNAPSHOT_ROWS);
        staged
            .append(&[page(day_one.clone(), prefix.to_vec(), false)])
            .unwrap();
        assert!(staged.index_work(1, 2, 1).is_empty());
        staged
            .append(&[
                page(day_one.clone(), tail.to_vec(), true),
                page(day_two, vec![kept.clone()], true),
            ])
            .unwrap();
        for lane in [0, 1] {
            let work = staged.index_work(lane, 2, 1);
            let batch = staged
                .store
                .prepare_initial_indexes(
                    &work,
                    crate::limits::MAX_SNAPSHOT_ROWS,
                    crate::limits::MAX_HISTORY_INDEX_BYTES,
                    &|| Ok(()),
                )
                .unwrap();
            staged.write_indexes(&work, batch).unwrap();
        }
        assert!(
            !staged.index_work(1, 2, 1).is_empty(),
            "day one still has an unindexed suffix"
        );
        let changed = sale("sale-00000", "3", 1);
        staged
            .rebase(descriptors(&[changed.clone(), kept]), &|| Ok(()))
            .unwrap();
        assert_eq!(staged.staged().unwrap().history_index_counts(), (3, 2));
        assert_eq!(staged.indexed_rows(1), 0);
        assert_eq!(staged.indexed_rows(2), 1);
        assert!(staged.index_work(0, 2, 1).is_empty());

        staged
            .append(&[page(day_one, vec![changed], true)])
            .unwrap();
        let work = staged.index_work(1, 2, 1);
        let batch = staged
            .store
            .prepare_initial_indexes(
                &work,
                crate::limits::MAX_SNAPSHOT_ROWS,
                crate::limits::MAX_HISTORY_INDEX_BYTES,
                &|| Ok(()),
            )
            .unwrap();
        staged.write_indexes(&work, batch).unwrap();
        assert_eq!(staged.staged().unwrap().history_index_counts(), (6, 4));
    }

    #[test]
    fn changed_prefix_is_removed_and_unchanged_prefix_can_finish_with_an_empty_frame() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged =
            SyncDownload::open(&dir.path().join("replica.redb"), "retry", &|| Ok(())).unwrap();
        let old = sale("a", "1", 1);
        let changed = sale("a", "2", 1);
        let kept = sale("b", "1", 2);
        let day_one = BlockId::Executions(1);
        let day_two = BlockId::Executions(2);
        staged
            .rebase(descriptors(&[old.clone(), kept.clone()]), &|| Ok(()))
            .unwrap();
        staged
            .append(&[
                page(day_one.clone(), vec![old], false),
                page(day_two.clone(), vec![kept.clone()], false),
            ])
            .unwrap();

        let current = descriptors(&[changed.clone(), kept.clone()]);
        assert_eq!(staged.rebase(current.clone(), &|| Ok(())).unwrap(), (0, 1));
        let (_, resume) = staged.request([day_one.clone(), day_two.clone()].into_iter());
        assert_eq!(
            resume,
            [(day_two.clone(), sync_blocks::row_position(&kept).unwrap())]
        );
        staged
            .append(&[
                page(day_two, Vec::new(), true),
                page(day_one, vec![changed], true),
            ])
            .unwrap();
        staged.verify(current.keys().cloned()).unwrap();
        assert_eq!(
            staged.staged().unwrap().blocks(|| Ok(())).unwrap(),
            current.into_values().collect::<Vec<_>>()
        );
    }
}
