//! Repair the canonical store from a verified partial snapshot using one transaction.
use super::*;
use market_hub_protocol::execution_blocks::{DAY_MS, ManifestBuilder};

impl Snapshot {
    pub(crate) fn execution_blocks(
        &self,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<w::ExecutionBlock>, Status> {
        let mut builder = ManifestBuilder::default();
        let executions = self.read.open_table(EXECUTIONS).map_err(failure)?;
        for (i, entry) in executions.iter().map_err(failure)?.enumerate() {
            if i.is_multiple_of(512) {
                check()?;
            }
            let (key, payload) = entry.map_err(failure)?;
            if !builder.push(key.value().0, payload.value()) {
                return Err(Status::out_of_range("execution manifest exceeds day limit"));
            }
        }
        Ok(builder.finish())
    }
}

const REPAIR_MARKER: &str = "history_repair_savepoint";
const REPAIR_BATCH_ROWS: usize = 4_000;
const REPAIR_BATCH_BYTES: usize = 4 * 1024 * 1024;

impl Store {
    pub(crate) fn recover_repair(&self) -> Result<(), Status> {
        rollback_repair(&self.0)
    }

    pub(crate) fn repair_snapshot(
        &self,
        staged: &Snapshot,
        remove_days: &[i64],
        cursor: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        check()?;
        let previous = self.snapshot()?;
        let savepoint = self.begin_repair()?;
        let result = (|| {
            self.repair_current(&previous, staged, check)?;
            self.repair_executions(&previous, staged, remove_days, check)?;
            check()?;
            let tx = self.0.begin_write().map_err(failure)?;
            checkpoint(&tx, cursor)?;
            tx.open_table(META)
                .map_err(failure)?
                .remove(REPAIR_MARKER)
                .map_err(failure)?;
            if !tx.delete_persistent_savepoint(savepoint).map_err(failure)? {
                return Err(Status::data_loss("repair savepoint missing"));
            }
            tx.commit().map_err(failure)
        })();
        if result.is_err() {
            // A failed final commit may already have taken effect. The marker
            // atomically records whether an incomplete repair needs rollback.
            rollback_repair(&self.0)?;
        }
        result
    }

    fn begin_repair(&self) -> Result<u64, Status> {
        let tx = self.0.begin_write().map_err(failure)?;
        let savepoint = tx.persistent_savepoint().map_err(failure)?;
        {
            let mut meta = tx.open_table(META).map_err(failure)?;
            if meta.get(REPAIR_MARKER).map_err(failure)?.is_some() {
                return Err(Status::failed_precondition(
                    "a history repair is already pending",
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
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        let before = previous.read.open_table(CURRENT).map_err(failure)?;
        let after = staged.read.open_table(CURRENT).map_err(failure)?;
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
                        return Some(
                            row.map(|(key, value)| (value.value().len(), (key, None)))
                                .map_err(failure),
                        );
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
                            return Some(Ok((value.value().len(), (key, Some(value)))));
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
                } else {
                    table.remove(key.value()).map_err(failure)?;
                }
            }
            Ok(())
        })
    }

    fn repair_executions(
        &self,
        previous: &Snapshot,
        staged: &Snapshot,
        remove_days: &[i64],
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        let previous = previous.read.open_table(EXECUTIONS).map_err(failure)?;
        let staged_rows = staged.read.open_table(EXECUTIONS).map_err(failure)?;
        let mut ranges = Vec::with_capacity(remove_days.len());
        for &day in remove_days {
            let from = day.checked_mul(DAY_MS).ok_or_else(invalid_day)?;
            let until = from.checked_add(DAY_MS).ok_or_else(invalid_day)?;
            ranges.push(
                previous
                    .range((from, "", "")..(until, "", ""))
                    .map_err(failure)?,
            );
        }
        // Remove all old identities before inserting replacements. A
        // corrected execution can move across day boundaries.
        let removals = ranges.into_iter().flatten().map(|row| {
            row.map(|(key, value)| (value.value().len(), (key, value)))
                .map_err(failure)
        });
        self.write_repair_batches("history.remove", removals, check, |tx, batch| {
            let mut tables = ExecutionTables::open(tx)?;
            for (key, payload) in batch {
                tables.remove(key.value(), payload.value())?;
            }
            Ok(())
        })?;
        let updates = staged_rows.iter().map_err(failure)?.map(|row| {
            row.map(|(key, value)| (value.value().len(), (key, value)))
                .map_err(failure)
        });
        self.write_repair_batches("history.upsert", updates, check, |tx, batch| {
            let mut executions = tx.open_table(EXECUTIONS).map_err(failure)?;
            let mut identities = tx.open_table(IDENTITIES).map_err(failure)?;
            for (key, payload) in batch {
                let key = key.value();
                if identities.get((key.1, key.2)).map_err(failure)?.is_some() {
                    return Err(Status::data_loss(
                        "execution repair conflicts with a retained identity",
                    ));
                }
                identities.insert((key.1, key.2), key.0).map_err(failure)?;
                executions.insert(key, payload.value()).map_err(failure)?;
            }
            Ok(())
        })?;

        let indexes = staged.read.open_table(INDEX).map_err(failure)?;
        let filters = indexes.iter().map_err(failure)?.map(|row| {
            row.map(|(key, _)| {
                let (_, path, value, (_, venue, id)) = key.value();
                (path.len() + value.len() + venue.len() + id.len(), key)
            })
            .map_err(failure)
        });
        self.write_repair_batches("history.filters", filters, check, |tx, batch| {
            let mut table = tx.open_table(INDEX).map_err(failure)?;
            for key in batch {
                table.insert(key.value(), ()).map_err(failure)?;
            }
            Ok(())
        })?;
        let indexes = staged.read.open_table(SORTED).map_err(failure)?;
        let ranks = indexes.iter().map_err(failure)?.map(|row| {
            row.map(|(key, _)| {
                let (_, item_type, currency, rank, (_, venue, id)) = key.value();
                (
                    item_type.len() + currency.len() + rank.len() + venue.len() + id.len(),
                    key,
                )
            })
            .map_err(failure)
        });
        self.write_repair_batches("history.ranks", ranks, check, |tx, batch| {
            let mut table = tx.open_table(SORTED).map_err(failure)?;
            for key in batch {
                table.insert(key.value(), ()).map_err(failure)?;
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
        let mut last_log = Instant::now();
        let mut commit = |batch: &mut Vec<T>| -> Result<(), Status> {
            if batch.is_empty() {
                return Ok(());
            }
            check()?;
            let len = batch.len();
            let tx = self.0.begin_write().map_err(failure)?;
            apply(&tx, batch.drain(..))?;
            tx.commit().map_err(failure)?;
            written += len;
            if last_log.elapsed() >= Duration::from_secs(5) {
                tracing::info!(stage, rows = written, "replica repair storage progress");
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
        commit(&mut batch)
    }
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
    fn remove(&mut self, key: TimeKey<'_>, payload: &[u8]) -> Result<(), Status> {
        let order = w::Order::decode(payload).map_err(failure)?;
        let book = order
            .book
            .as_ref()
            .ok_or_else(|| Status::data_loss("execution book missing"))?;
        for sort in HISTORY_SORTS {
            let value = crate::ranking::ordered_decimal(sort.rank(&order, true)?);
            self.ranked
                .remove((
                    sort.criterion(),
                    book.item_type_id.as_str(),
                    book.currency_id.as_str(),
                    value.as_slice(),
                    key,
                ))
                .map_err(failure)?;
        }
        for IndexTerm { kind, path, value } in execution_indexes(&order)? {
            self.index
                .remove((kind as u8, path.as_slice(), value.as_slice(), key))
                .map_err(failure)?;
        }
        self.executions.remove(key).map_err(failure)?;
        self.identities.remove((key.1, key.2)).map_err(failure)?;
        Ok(())
    }
}

/// Repair batches commit privately. Restore the old database before startup
/// exposes a partially repaired file or reads its checkpoint.
pub(super) fn rollback_repair(database: &Database) -> Result<(), Status> {
    let read = database.begin_read().map_err(failure)?;
    let meta = read.open_table(META).map_err(failure)?;
    let Some(record) = meta.get(REPAIR_MARKER).map_err(failure)? else {
        return Ok(());
    };
    let id = u64::from_be_bytes(
        record
            .value()
            .try_into()
            .map_err(|_| Status::data_loss("invalid history repair marker"))?,
    );
    drop(record);
    drop(meta);
    drop(read);
    let mut tx = database.begin_write().map_err(failure)?;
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
        let result = store.repair_snapshot(&staged.snapshot().unwrap(), &[], "after", &|| {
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
        });
        assert_eq!(result.unwrap_err().code(), tonic::Code::Cancelled);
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
