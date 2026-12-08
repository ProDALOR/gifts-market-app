//! Repair the canonical store from verified blocks under a durable rollback savepoint.
use super::*;
use crate::book_index::BookPartition;
use market_hub_protocol::sync_blocks::{
    BlockDigest, BlockId, DAY_MS, DayCacheRow, ManifestBuilder, cached_day, day, day_cache_row,
};
use std::{
    borrow::Cow,
    collections::HashMap,
    ops::Bound::{Excluded, Included, Unbounded},
};

impl Snapshot {
    #[cfg(test)]
    pub(crate) fn blocks(
        &self,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        self.read_blocks(None, false, check)
    }

    pub(crate) fn blocks_with_state(
        &self,
        state: Option<&State>,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        self.read_blocks(state, true, check)
    }

    fn read_blocks(
        &self,
        state: Option<&State>,
        cache: bool,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        let mut blocks = self.current_manifest(state, &check)?;
        blocks.extend(self.execution_blocks(cache, check)?);
        Ok(blocks)
    }

    pub(super) fn current_manifest(
        &self,
        state: Option<&State>,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        let mut other = ManifestBuilder::default();
        let mut books = HashMap::<Cow<'_, BookPartition>, BlockDigest>::new();
        let current = self.read.open_table(CURRENT).map_err(failure)?;
        let mut locations = state
            .into_iter()
            .flat_map(State::current_locations)
            .peekable();
        for (i, entry) in current.iter().map_err(failure)?.enumerate() {
            if i.is_multiple_of(512) {
                check()?;
            }
            let (key, payload) = entry.map_err(failure)?;
            let key = key.value();
            while locations
                .peek()
                .is_some_and(|(known, _)| known.stored() < key)
            {
                locations.next();
            }
            if let Some((_, partition)) = locations.next_if(|(known, _)| known.stored() == key) {
                match partition {
                    Some(partition) => books
                        .entry(Cow::Borrowed(partition))
                        .or_default()
                        .push(payload.value()),
                    None => other.push(BlockId::Catalog, payload.value()),
                }
                continue;
            }
            let entity = w::Entity::decode(payload.value()).map_err(failure)?;
            if let Some(order) = state::order(&entity)
                && order.mode != w::OrderMode::Executed as i32
            {
                let partition = BookPartition::for_order(order)?;
                books
                    .entry(Cow::Owned(partition))
                    .or_default()
                    .push(payload.value());
            } else {
                other.push(
                    BlockId::of_entity(&entity).map_err(Status::data_loss)?,
                    payload.value(),
                );
            }
        }
        let mut books: Vec<_> = books.into_iter().collect();
        books.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut blocks = other.finish();
        let start = usize::from(blocks.first().is_some_and(|row| {
            row.id
                .as_ref()
                .is_some_and(|id| matches!(id.kind, Some(w::snapshot_block_id::Kind::Catalog(_))))
        }));
        blocks.splice(
            start..start,
            books
                .into_iter()
                .map(|(book, digest)| digest.finish(book.block_id())),
        );
        Ok(blocks)
    }

    pub(crate) fn execution_blocks(
        &self,
        cache: bool,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::SnapshotBlock>, Status> {
        let mut blocks = Vec::new();
        let versions = if cache {
            day_hashes::read(&self.read)?
        } else {
            None
        };
        let executions = self.read.open_table(EXECUTIONS).map_err(failure)?;
        let mut start = Unbounded;
        let mut computed = Vec::new();
        while let Some(entry) = executions
            .range((start, Unbounded))
            .map_err(failure)?
            .next()
        {
            check()?;
            let (key, _) = entry.map_err(failure)?;
            let day = day(key.value().0);
            let from = day.checked_mul(DAY_MS).ok_or_else(invalid_day)?;
            let until = from.checked_add(DAY_MS).ok_or_else(invalid_day)?;
            start = Included((until, "", ""));
            let version = day_hashes::get(versions.as_ref(), day)?;
            if let Some(block) = version.and_then(|row| cached_day(day, row, row.0)) {
                blocks.push(block);
                continue;
            }
            let mut digest = BlockDigest::default();
            for (i, entry) in executions
                .range((Included((from, "", "")), Excluded((until, "", ""))))
                .map_err(failure)?
                .enumerate()
            {
                if i.is_multiple_of(512) {
                    check()?;
                }
                let (_, payload) = entry.map_err(failure)?;
                digest.push(payload.value());
            }
            let block = digest.finish(BlockId::Executions(day));
            if cache {
                computed.push((day, day_cache_row(version.map_or(0, |row| row.0), &block)));
            }
            blocks.push(block);
        }
        day_hashes::save(&self._store, computed);
        Ok(blocks)
    }
}

/// Both current tables and in-memory state use the same identity order.
pub(super) fn current_blocks(
    state: Option<&State>,
) -> impl FnMut(Identity<'_>, &[u8]) -> Result<BlockId, Status> + '_ {
    let mut rows = state
        .into_iter()
        .flat_map(|state| state.range(None, None))
        .peekable();
    move |key, payload| {
        while rows.peek().is_some_and(|(known, _)| known.stored() < key) {
            rows.next();
        }
        if let Some((_, row)) = rows.next_if(|(known, _)| known.stored() == key) {
            return BlockId::of_entity(row).map_err(Status::data_loss);
        }
        let entity = w::Entity::decode(payload).map_err(failure)?;
        BlockId::of_entity(&entity).map_err(Status::data_loss)
    }
}

const REPAIR_MARKER: &str = "history_repair_savepoint";
const REPAIR_BATCH_ROWS: usize = 4_000;
const REPAIR_BATCH_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct SnapshotRepair {
    pub previous: Snapshot,
    pub state: State,
    savepoint: u64,
}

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
        state: State,
        verified_days: &[(i64, DayCacheRow)],
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<State, Status> {
        let repair = self.begin_snapshot_repair(staged, replace, state, check)?;
        self.finish_snapshot_repair(repair, staged, replace, cursor, verified_days, check)
    }

    pub(crate) fn begin_snapshot_repair(
        &self,
        staged: &Snapshot,
        replace: &BTreeSet<BlockId>,
        mut state: State,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<SnapshotRepair, Status> {
        check()?;
        let previous = self.snapshot()?;
        let savepoint = self.begin_repair()?;
        if let Err(error) = self.repair_current(&previous, staged, replace, &mut state, check) {
            self.recover_repair()?;
            return Err(error);
        }
        Ok(SnapshotRepair {
            previous,
            state,
            savepoint,
        })
    }

    pub(crate) fn finish_snapshot_repair(
        &self,
        repair: SnapshotRepair,
        staged: &Snapshot,
        replace: &BTreeSet<BlockId>,
        cursor: &str,
        verified_days: &[(i64, DayCacheRow)],
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<State, Status> {
        let result = (|| {
            self.repair_executions(&repair.previous, staged, replace, check)?;
            check()?;
            let tx = self.begin_write()?;
            checkpoint(&tx, cursor)?;
            day_hashes::install_verified(&tx, verified_days)?;
            tx.open_table(META)
                .map_err(failure)?
                .remove(REPAIR_MARKER)
                .map_err(failure)?;
            if !tx
                .delete_persistent_savepoint(repair.savepoint)
                .map_err(failure)?
            {
                return Err(Status::data_loss("repair savepoint missing"));
            }
            tx.commit().map_err(failure)?;
            Ok(repair.state)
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
        if after.is_empty().map_err(failure)?
            && replace
                .iter()
                .all(|id| matches!(id, BlockId::Executions(_)))
        {
            return Ok(());
        }
        let base = state.clone();
        let mut block_for = current_blocks(Some(&base));
        let mut before = before.iter().map_err(failure)?.peekable();
        let mut after = after.iter().map_err(failure)?.peekable();
        let mut compared = 0usize;
        let changes = std::iter::from_fn(move || {
            loop {
                if compared.is_multiple_of(REPAIR_BATCH_ROWS)
                    && let Err(error) = check()
                {
                    return Some(Err(error));
                }
                compared += 1;
                use std::cmp::Ordering;
                let order = match (before.peek(), after.peek()) {
                    (Some(Err(_)), _) => Ordering::Less,
                    (_, Some(Err(_))) => Ordering::Greater,
                    (Some(Ok((old, _))), Some(Ok((new, _)))) => old.value().cmp(&new.value()),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => return None,
                };
                match order {
                    Ordering::Less => {
                        let row = before.next().expect("previous current row");
                        let removed = row.map_err(failure).and_then(|(key, value)| {
                            Ok(replace
                                .contains(&block_for(key.value(), value.value())?)
                                .then(|| (value.value().len(), (key, None))))
                        });
                        match removed {
                            Ok(None) => continue,
                            item => return item.transpose(),
                        }
                    }
                    Ordering::Greater => {
                        let row = after.next().expect("new current row");
                        return Some(
                            row.map(|(key, value)| (value.value().len(), (key, Some(value))))
                                .map_err(failure),
                        );
                    }
                    Ordering::Equal => {
                        let (_, old) = before
                            .next()
                            .expect("previous current row")
                            .expect("peeked row");
                        let (key, value) =
                            after.next().expect("new current row").expect("peeked row");
                        if old.value() != value.value() {
                            match block_for(key.value(), old.value()) {
                                Ok(id) if replace.contains(&id) => {
                                    return Some(Ok((value.value().len(), (key, Some(value)))));
                                }
                                Ok(_) => {
                                    return Some(Err(Status::data_loss(
                                        "snapshot order conflicts with a retained block",
                                    )));
                                }
                                Err(error) => return Some(Err(error)),
                            }
                        }
                    }
                }
            }
        });
        self.write_repair_batches("current", changes, check, |tx, batch| {
            let mut table = tx.open_table(CURRENT).map_err(failure)?;
            for (key, value) in batch {
                if let Some(value) = value {
                    table.insert(key.value(), value.value()).map_err(failure)?;
                    let entity = w::Entity::decode(value.value()).map_err(failure)?;
                    state.apply([&w::Change {
                        change: Some(w::change::Change::Upsert(entity)),
                    }])?;
                } else {
                    let (kind, venue_id, id) = key.value();
                    table.remove((kind, venue_id, id)).map_err(failure)?;
                    state.apply([&w::Change {
                        change: Some(w::change::Change::Remove(w::Removal {
                            key: Some(w::Key {
                                kind,
                                venue_id: venue_id.into(),
                                id: id.into(),
                            }),
                            ..Default::default()
                        })),
                    }])?;
                }
            }
            Ok(())
        })
    }

    fn repair_executions(
        &self,
        previous: &Snapshot,
        staged: &Snapshot,
        replace: &BTreeSet<BlockId>,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        let previous = previous.read.open_table(EXECUTIONS).map_err(failure)?;
        let staged = staged.read.open_table(EXECUTIONS).map_err(failure)?;
        let mut ranges = Vec::new();
        for block in replace {
            let BlockId::Executions(day) = block else {
                continue;
            };
            let from = day.checked_mul(DAY_MS).ok_or_else(invalid_day)?;
            let until = from.checked_add(DAY_MS).ok_or_else(invalid_day)?;
            ranges.push(
                previous
                    .range((from, "", "")..(until, "", ""))
                    .map_err(failure)?,
            );
        }
        // Remove every changed identity before inserting new rows. Moves
        // across days may otherwise collide with their old identity.
        let removals = differing_executions(ranges.into_iter().flatten(), &staged, check);
        self.write_repair_batches("history.remove", removals, check, |tx, batch| {
            let mut tables = ExecutionTables::open(tx)?;
            let mut changed_days = BTreeSet::new();
            for (key, payload) in batch {
                let key = key.value();
                tables.remove(key, payload.value())?;
                changed_days.insert(day(key.0));
            }
            day_hashes::invalidate(tx, changed_days)
        })?;
        let updates = differing_executions(staged.iter().map_err(failure)?, &previous, check);
        self.write_repair_batches("history.upsert", updates, check, |tx, batch| {
            let mut tables = ExecutionTables::open(tx)?;
            let mut changed_days = BTreeSet::new();
            for (key, payload) in batch {
                let key = key.value();
                tables.insert(key, payload.value())?;
                changed_days.insert(day(key.0));
            }
            day_hashes::invalidate(tx, changed_days)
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
                write_ms = write_time.as_millis(),
                commit_ms = commit_time.as_millis(),
                elapsed_ms = started.elapsed().as_millis(),
                "replica repair storage completed"
            );
        }
        Ok(())
    }
}

type ExecutionRow<'a> = (
    redb::AccessGuard<'a, TimeKey<'static>>,
    redb::AccessGuard<'a, &'static [u8]>,
);

fn differing_executions<'a>(
    rows: impl Iterator<Item = Result<ExecutionRow<'a>, redb::StorageError>> + 'a,
    other: &'a redb::ReadOnlyTable<TimeKey<'static>, &'static [u8]>,
    check: &'a impl Fn() -> Result<(), Status>,
) -> impl Iterator<Item = Result<(usize, ExecutionRow<'a>), Status>> + 'a {
    rows.enumerate().filter_map(move |(n, row)| {
        let compare = || {
            if n.is_multiple_of(REPAIR_BATCH_ROWS) {
                check()?;
            }
            let (key, value) = row.map_err(failure)?;
            let same = other
                .get(key.value())
                .map_err(failure)?
                .is_some_and(|old| old.value() == value.value());
            Ok((!same).then(|| (value.value().len(), (key, value))))
        };
        compare().transpose()
    })
}

struct ExecutionTables<'tx> {
    executions: redb::Table<'tx, TimeKey<'static>, &'static [u8]>,
    identities: redb::Table<'tx, (&'static str, &'static str), i64>,
    index: redb::Table<'tx, IndexKey<'static>, ()>,
    ranked: redb::Table<'tx, RankedExecution<'static>, ()>,
}
impl<'tx> ExecutionTables<'tx> {
    fn open(tx: &'tx WriteTransaction) -> Result<Self, Status> {
        Ok(Self {
            executions: tx.open_table(EXECUTIONS).map_err(failure)?,
            identities: tx.open_table(IDENTITIES).map_err(failure)?,
            index: tx.open_table(INDEX).map_err(failure)?,
            ranked: tx.open_table(SORTED).map_err(failure)?,
        })
    }
    fn insert(&mut self, key: TimeKey<'_>, payload: &[u8]) -> Result<(), Status> {
        if self
            .identities
            .get((key.1, key.2))
            .map_err(failure)?
            .is_some()
        {
            return Err(Status::data_loss(
                "snapshot execution conflicts with a retained identity",
            ));
        }
        let order = w::Order::decode(payload).map_err(failure)?;
        insert_ranks(&mut self.ranked, &order)?;
        for IndexTerm { kind, path, value } in execution_indexes(&order)? {
            self.index
                .insert((kind as u8, path.as_slice(), value.as_slice(), key), ())
                .map_err(failure)?;
        }
        self.identities
            .insert((key.1, key.2), key.0)
            .map_err(failure)?;
        self.executions.insert(key, payload).map_err(failure)?;
        Ok(())
    }
    fn remove(&mut self, key: TimeKey<'_>, payload: &[u8]) -> Result<(), Status> {
        let order = w::Order::decode(payload).map_err(failure)?;
        remove_execution_indexes(&order, key, &mut self.ranked, &mut self.index)?;
        self.executions.remove(key).map_err(failure)?;
        self.identities.remove((key.1, key.2)).map_err(failure)?;
        Ok(())
    }
}

pub(super) fn remove_execution_indexes(
    order: &w::Order,
    key: TimeKey<'_>,
    ranked: &mut redb::Table<'_, RankedExecution<'static>, ()>,
    index: &mut redb::Table<'_, IndexKey<'static>, ()>,
) -> Result<(), Status> {
    let book = order
        .book
        .as_ref()
        .ok_or_else(|| Status::data_loss("execution book missing"))?;
    for sort in DURABLE_HISTORY_RANKS {
        let value = ExecutionRank::new(sort, sort.rank(&order, true)?);
        ranked
            .remove((
                sort.criterion(),
                book.item_type_id.as_str(),
                book.currency_id.as_str(),
                value.as_bytes(),
                key,
            ))
            .map_err(failure)?;
    }
    for IndexTerm { kind, path, value } in execution_indexes(order)? {
        index
            .remove((kind as u8, path.as_slice(), value.as_slice(), key))
            .map_err(failure)?;
    }
    Ok(())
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
                .map_err(|_| Status::data_loss("invalid history repair marker"))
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
    tracing::info!("rolled back incomplete replica history repair");
    Ok(())
}

fn invalid_day() -> Status {
    Status::data_loss("invalid execution day")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{catalog, entity, order, upsert};

    #[test]
    fn day_hashes_survive_reopen_and_an_old_scan_cannot_restore_an_invalidated_hash() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "cached").unwrap();
        let execution = |id: &str, day| {
            upsert(entity(w::entity::Entity::Order(order(
                id,
                "1",
                Some(day * DAY_MS),
            ))))
        };
        let mut rows: Vec<_> = (0..520)
            .map(|n| execution(&format!("sale-{n:04}"), 1))
            .collect();
        rows.push(execution("second-day", 2));
        store.apply(&rows, Some("seed")).unwrap();
        let checks = std::cell::Cell::new(0);
        let check = || {
            checks.set(checks.get() + 1);
            Ok(())
        };
        let original = store
            .snapshot()
            .unwrap()
            .blocks_with_state(None, check)
            .unwrap();
        assert!(checks.get() > 2);
        drop(store);
        let store = Store::open(&path, "cached").unwrap();
        checks.set(0);
        assert_eq!(
            store
                .snapshot()
                .unwrap()
                .blocks_with_state(None, check)
                .unwrap(),
            original
        );
        assert_eq!(checks.get(), 2, "one cache lookup per day and no row scan");

        store
            .apply(&[execution("late-1", 1)], Some("late-1"))
            .unwrap();
        let older = store.snapshot().unwrap();
        store
            .apply(&[execution("late-2", 1)], Some("late-2"))
            .unwrap();
        let older_blocks = older.blocks_with_state(None, || Ok(())).unwrap();
        assert_eq!(older_blocks[0].rows, original[0].rows + 1);
        let current = store.snapshot().unwrap();
        let cache = day_hashes::read(&current.read).unwrap().unwrap();
        assert_eq!(day_hashes::get(Some(&cache), 1).unwrap().unwrap().1, 0);
        assert_eq!(
            day_hashes::get(Some(&cache), 2).unwrap().map(|row| row.1),
            Some(1)
        );
        let updated = current.blocks_with_state(None, || Ok(())).unwrap();
        assert_eq!(updated[0].rows, original[0].rows + 2);
        assert_eq!(updated[1], original[1]);
        assert_eq!(current.checkpoint().unwrap().cursor, "late-2");
    }

    #[test]
    fn verified_repair_installs_day_hashes_with_the_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = Store::open(&directory.path().join("canonical.redb"), "cached").unwrap();
        let staging = Store::open(&directory.path().join("staging.redb"), "cached").unwrap();
        let rows: Vec<_> = (0..520)
            .map(|n| {
                entity(w::entity::Entity::Order(order(
                    &format!("sale-{n:04}"),
                    "1",
                    Some(DAY_MS),
                )))
            })
            .collect();
        staging
            .write_sync_rows(|tables| {
                for row in &rows {
                    tables.insert(row)?;
                }
                Ok(())
            })
            .unwrap();
        let staged = staging.snapshot().unwrap();
        let blocks = staged.blocks(|| Ok(())).unwrap();
        let verified = [(1, day_cache_row(0, &blocks[0]))];
        canonical
            .repair_snapshot(
                &staged,
                &BTreeSet::new(),
                "pinned",
                State::default(),
                &verified,
                &|| Ok(()),
            )
            .unwrap();
        let pinned = canonical.snapshot().unwrap();
        let checks = std::cell::Cell::new(0);
        assert_eq!(
            pinned
                .blocks_with_state(None, || {
                    checks.set(checks.get() + 1);
                    Ok(())
                })
                .unwrap(),
            blocks
        );
        assert_eq!(
            checks.get(),
            1,
            "already verified when installing the repair"
        );
        assert_eq!(pinned.checkpoint().unwrap().cursor, "pinned");
    }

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
        assert_eq!(error.message(), "invalid history repair marker");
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
            &[],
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
