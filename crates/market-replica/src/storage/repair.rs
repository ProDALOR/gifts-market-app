//! Repair the canonical store from verified blocks under a durable rollback savepoint.
use super::*;
use crate::book_index::BookPartition;
use market_hub_protocol::sync_blocks::{BlockDigest, BlockId, ManifestBuilder};
use std::collections::{BTreeMap, HashSet};
impl Snapshot {
    pub(crate) fn current_manifest(
        &self,
        state: Option<&State>,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        let current = self.read.open_table(CURRENT).map_err(failure)?;
        let Some(state) = state else {
            let mut manifest = ManifestBuilder::default();
            for (i, row) in current.iter().map_err(failure)?.enumerate() {
                if i.is_multiple_of(512) {
                    check()?;
                }
                let (_, payload) = row.map_err(failure)?;
                let entity = w::Entity::decode(payload.value()).map_err(failure)?;
                manifest.push(
                    BlockId::of_entity(&entity).map_err(Status::data_loss)?,
                    payload.value(),
                );
            }
            return Ok(manifest.finish());
        };
        // The writer drained persistence before planning. Walk each ordered RAM
        // partition once instead of rereading millions of interleaved disk rows.
        if current.len().map_err(failure)? != state.current_count() as u64 {
            return Err(Status::data_loss(
                "replica manifest state differs from storage",
            ));
        }
        let mut payload = Vec::new();
        let mut blocks = BTreeMap::new();
        let mut push = |digest: &mut BlockDigest, row: &w::Entity| -> Result<(), Status> {
            if digest.size().0.is_multiple_of(512) {
                check()?;
            }
            payload.clear();
            row.encode(&mut payload).map_err(failure)?;
            digest.push(&payload);
            Ok(())
        };
        for row in state.catalog_rows() {
            push(blocks.entry(BlockId::Catalog).or_default(), row)?;
        }
        for (partition, rows) in state.books().snapshot_books() {
            let mut digest = BlockDigest::default();
            for row in rows {
                push(&mut digest, row)?;
            }
            blocks.insert(partition.block_id(), digest);
        }
        Ok(blocks
            .into_iter()
            .map(|(id, digest)| digest.finish(id))
            .collect())
    }
}
// Retain the existing key so interrupted repairs can roll back after an upgrade.
// Keep this on-disk key so an interrupted repair from a previous version rolls back.
const REPAIR_MARKER: &str = "history_repair_savepoint";
const REPAIR_BATCH_ROWS: usize = 4_000;
const REPAIR_BATCH_BYTES: usize = 4 * 1024 * 1024;

impl Store {
    pub(crate) fn recover_repair(&self) -> Result<(), Status> {
        let pending = {
            let read = self.0.begin_read().map_err(failure)?;
            pending_savepoint(&read.open_table(META).map_err(failure)?)?
        };
        if let Some(id) = pending {
            restore_savepoint(&self.0, self.1, id)?;
        }
        Ok(())
    }

    pub(crate) fn repair_snapshot(
        &self,
        staged: &Snapshot,
        replace: &BTreeSet<BlockId>,
        cursor: &str,
        mut state: State,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<State, Status> {
        check()?;
        let previous = self.snapshot()?;
        let savepoint = self.begin_repair()?;
        let result = (|| {
            self.repair_current(&previous, staged, replace, &mut state, check)?;
            check()?;
            let tx = self.begin_write()?;
            checkpoint(&tx, cursor)?;
            tx.open_table(META)
                .map_err(failure)?
                .remove(REPAIR_MARKER)
                .map_err(failure)?;
            if !tx.delete_persistent_savepoint(savepoint).map_err(failure)? {
                return Err(Status::data_loss("repair savepoint missing"));
            }
            tx.commit().map_err(failure)?;
            Ok(state)
        })();
        if result.is_err() {
            // A failed final commit may already have taken effect. The marker
            // atomically records whether an incomplete repair needs rollback.
            self.recover_repair()?;
        }
        result
    }

    fn begin_repair(&self) -> Result<u64, Status> {
        let tx = self.begin_write()?;
        let savepoint = tx.persistent_savepoint().map_err(failure)?;
        {
            let mut meta = tx.open_table(META).map_err(failure)?;
            if meta.get(REPAIR_MARKER).map_err(failure)?.is_some() {
                return Err(Status::failed_precondition(
                    "a snapshot repair is already pending",
                ));
            }
            meta.insert(REPAIR_MARKER, savepoint.to_be_bytes().as_slice())
                .map_err(failure)?;
        }
        tx.commit().map_err(failure)?;
        Ok(savepoint)
    }

    fn repair_current(
        &self,
        previous: &Snapshot,
        staged: &Snapshot,
        replace: &BTreeSet<BlockId>,
        state: &mut State,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        let before = previous.read.open_table(CURRENT).map_err(failure)?;
        let after = staged.read.open_table(CURRENT).map_err(failure)?;
        if before.len().map_err(failure)? != state.current_count() as u64 {
            return Err(Status::data_loss(
                "replica repair state differs from storage",
            ));
        }
        // Match storage identities to the ordered location index once. The
        // merge can compare encoded rows directly without fetching or decoding
        // millions of orders just to find which book they belong to.
        let base = state.clone();
        let mut before = before
            .iter()
            .map_err(failure)?
            .zip(base.current_locations())
            .peekable();
        let mut after = after.iter().map_err(failure)?.peekable();
        let catalog = replace.contains(&BlockId::Catalog);
        let selected: HashSet<_> = base
            .books()
            .snapshot_books()
            .filter_map(|(book, _)| replace.contains(&book.block_id()).then_some(book))
            .collect();
        let replacing = |partition: Option<&BookPartition>| {
            partition.map_or(catalog, |book| selected.contains(book))
        };
        let mut compared = 0usize;
        enum Delta<'a> {
            Remove(&'a Key),
            Upsert(
                redb::AccessGuard<'a, Identity<'static>>,
                redb::AccessGuard<'a, &'static [u8]>,
            ),
        }
        let changes = std::iter::from_fn(move || {
            loop {
                if compared.is_multiple_of(REPAIR_BATCH_ROWS)
                    && let Err(error) = check()
                {
                    return Some(Err(error));
                }
                compared += 1;
                if let Some((row, location)) = before.peek() {
                    let (key, partition) = *location;
                    let old = match row {
                        Ok((id, value)) if id.value() == key.stored() => value,
                        Ok(_) => {
                            return Some(Err(Status::data_loss(
                                "replica repair identity mismatch",
                            )));
                        }
                        Err(err) => return Some(Err(failure(err))),
                    };
                    let new = match after.peek() {
                        Some(Ok((next, _))) => Some(next.value()),
                        Some(Err(err)) => return Some(Err(failure(err))),
                        None => None,
                    };
                    if new.is_none_or(|next| key.stored() < next) {
                        before.next();
                        if replacing(partition) {
                            return Some(Ok((
                                key.id.len() + key.venue_id.len(),
                                Delta::Remove(key),
                            )));
                        }
                        continue;
                    }
                    if Some(key.stored()) == new {
                        let (stored, staged) = after.next()?.expect("peeked row");
                        let unchanged = old.value() == staged.value();
                        before.next();
                        if unchanged {
                            continue;
                        }
                        if !replacing(partition) {
                            return Some(Err(Status::data_loss(
                                "snapshot order conflicts with a retained block",
                            )));
                        }
                        return Some(Ok((staged.value().len(), Delta::Upsert(stored, staged))));
                    }
                }
                return Some(
                    after
                        .next()?
                        .map(|(key, value)| (value.value().len(), Delta::Upsert(key, value)))
                        .map_err(failure),
                );
            }
        });
        self.write_repair_batches("current", changes, check, |tx, batch| {
            let mut table = tx.open_table(CURRENT).map_err(failure)?;
            for delta in batch {
                match delta {
                    Delta::Upsert(key, value) => {
                        let entity = w::Entity::decode(value.value()).map_err(failure)?;
                        table.insert(key.value(), value.value()).map_err(failure)?;
                        state.upsert(entity)?;
                    }
                    Delta::Remove(key) => {
                        table.remove(key.stored()).map_err(failure)?;
                        state.remove(key)?;
                    }
                }
            }
            Ok(())
        })
    }

    fn write_repair_batches<T>(
        &self,
        stage: &'static str,
        rows: impl Iterator<Item = Result<(usize, T), Status>>,
        check: &impl Fn() -> Result<(), Status>,
        mut apply: impl FnMut(&WriteTransaction, std::vec::Drain<'_, T>) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        let mut written = 0;
        let started = Instant::now();
        let mut last_log = started;
        let mut write_time = Duration::ZERO;
        let mut commit_time = Duration::ZERO;
        let mut commit = |batch: &mut Vec<T>| -> Result<(), Status> {
            if batch.is_empty() {
                return Ok(());
            }
            check()?;
            let len = batch.len();
            let writing = Instant::now();
            let tx = self.begin_write()?;
            apply(&tx, batch.drain(..))?;
            write_time += writing.elapsed();
            let committing = Instant::now();
            tx.commit().map_err(failure)?;
            commit_time += committing.elapsed();
            written += len;
            if last_log.elapsed() >= Duration::from_secs(5) {
                tracing::info!(
                    stage,
                    rows = written,
                    scan_ms = started
                        .elapsed()
                        .saturating_sub(write_time + commit_time)
                        .as_millis(),
                    write_ms = write_time.as_millis(),
                    commit_ms = commit_time.as_millis(),
                    "replica repair storage progress"
                );
                last_log = Instant::now();
            }
            Ok(())
        };
        for (i, row) in rows.enumerate() {
            if i.is_multiple_of(REPAIR_BATCH_ROWS) {
                check()?;
            }
            let (weight, row) = row?;
            if batch.len() >= REPAIR_BATCH_ROWS || weight > REPAIR_BATCH_BYTES.saturating_sub(bytes)
            {
                commit(&mut batch)?;
                bytes = 0;
            }
            batch.push(row);
            bytes += weight;
        }
        commit(&mut batch)?;
        if written != 0 {
            tracing::info!(
                stage,
                rows = written,
                scan_ms = started
                    .elapsed()
                    .saturating_sub(write_time + commit_time)
                    .as_millis(),
                write_ms = write_time.as_millis(),
                commit_ms = commit_time.as_millis(),
                elapsed_ms = started.elapsed().as_millis(),
                "replica repair storage completed"
            );
        }
        Ok(())
    }
}

pub(super) fn pending_savepoint(
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Option<u64>, Status> {
    meta.get(REPAIR_MARKER)
        .map_err(failure)?
        .map(|record| {
            record
                .value()
                .try_into()
                .map(u64::from_be_bytes)
                .map_err(|_| Status::data_loss("invalid replica repair marker"))
        })
        .transpose()
}

/// Restore privately committed repair batches before exposing the checkpoint.
pub(super) fn restore_savepoint(
    database: &Database,
    commits: CommitMode,
    id: u64,
) -> Result<(), Status> {
    let mut tx = commits.begin(database)?;
    let savepoint = tx.get_persistent_savepoint(id).map_err(failure)?;
    tx.restore_savepoint(&savepoint).map_err(failure)?;
    if !tx.delete_persistent_savepoint(id).map_err(failure)? {
        return Err(Status::data_loss(
            "repair savepoint missing during rollback",
        ));
    }
    tx.commit().map_err(failure)?;
    tracing::info!("rolled back incomplete replica repair");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{catalog, entity, order, upsert};

    #[test]
    fn startup_rejects_an_invalid_repair_marker_without_changing_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let store = Store::open(&path, "recovery").unwrap();
        store.apply(&catalog(), Some("saved")).unwrap();
        let tx = store.begin_write().unwrap();
        tx.open_table(META)
            .unwrap()
            .insert(REPAIR_MARKER, b"invalid".as_slice())
            .unwrap();
        tx.commit().unwrap();
        drop(store);

        let error = Store::open(&path, "recovery").err().unwrap();
        assert_eq!(error.code(), tonic::Code::DataLoss);
        assert_eq!(error.message(), "invalid replica repair marker");
        let db = Database::open(&path).unwrap();
        let read = db.begin_read().unwrap();
        let meta = read.open_table(META).unwrap();
        assert_eq!(value(&meta, "cursor").unwrap(), b"saved");
        assert_eq!(value(&meta, REPAIR_MARKER).unwrap(), b"invalid");
    }

    #[test]
    fn startup_rolls_back_committed_private_batches_before_reading_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let store = Store::open(&path, "recovery").unwrap();
        let rows = catalog();
        store.apply(&rows, Some("before")).unwrap();
        let count = |store: &Store| {
            store
                .snapshot()
                .unwrap()
                .read
                .open_table(CURRENT)
                .unwrap()
                .len()
                .unwrap()
        };
        let saved = count(&store);
        store.begin_repair().unwrap();
        let tx = store.0.begin_write().unwrap();
        let mut current = tx.open_table(CURRENT).unwrap();
        current.retain(|_, _| false).unwrap();
        drop(current);
        tx.commit().unwrap();
        assert_eq!(count(&store), 0);
        drop(store);
        let store = Store::open(&path, "recovery").unwrap();
        assert_eq!(store.cursor().unwrap(), "before");
        assert_eq!(count(&store), saved);
        assert!(
            store
                .0
                .begin_write()
                .unwrap()
                .list_persistent_savepoints()
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn cancelling_between_storage_batches_preserves_old_rows_and_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("replica.redb"), "repair").unwrap();
        store.apply(&catalog(), Some("before")).unwrap();
        let saved = store.snapshot().unwrap();
        let saved_count = saved.read.open_table(CURRENT).unwrap().len().unwrap();
        let staged = Store::open(&dir.path().join("staged.redb"), "repair").unwrap();
        staged.apply(&catalog(), None).unwrap();
        let changes: Vec<_> = (0..REPAIR_BATCH_ROWS + 10)
            .map(|number| {
                upsert(entity(w::entity::Entity::Order(order(
                    &format!("listing-{number}"),
                    "1",
                    None,
                ))))
            })
            .collect();
        staged.apply(&changes, None).unwrap();
        let observed = std::cell::Cell::new(false);
        let result = store.repair_snapshot(
            &staged.snapshot().unwrap(),
            &BTreeSet::new(),
            "after",
            saved.state().unwrap(),
            &|| {
                let count = store
                    .snapshot()?
                    .read
                    .open_table(CURRENT)
                    .map_err(failure)?
                    .len()
                    .map_err(failure)?;
                if count > saved_count {
                    // The pinned reader and stored checkpoint must still see the old state.
                    assert_eq!(count, saved_count + REPAIR_BATCH_ROWS as u64);
                    assert_eq!(
                        saved.read.open_table(CURRENT).unwrap().len().unwrap(),
                        saved_count
                    );
                    assert_eq!(store.cursor().unwrap(), "before");
                    observed.set(true);
                    return Err(Status::cancelled("cancelled after first repair batch"));
                }
                Ok(())
            },
        );
        assert_eq!(result.err().unwrap().code(), tonic::Code::Cancelled);
        assert!(observed.get());
        assert_eq!(store.cursor().unwrap(), "before");
        assert_eq!(
            store
                .snapshot()
                .unwrap()
                .read
                .open_table(CURRENT)
                .unwrap()
                .len()
                .unwrap(),
            saved_count
        );
    }
}
