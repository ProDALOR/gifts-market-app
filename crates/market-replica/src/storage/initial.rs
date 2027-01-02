//! Build the derived archive indexes in the unpublished snapshot file.
use super::*;
use market_hub_protocol::sync_blocks::{DAY_MS, DayCacheRow};
#[cfg(test)]
use std::ops::Bound::Unbounded;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct InitialIndexCursor {
    pub(crate) after: Position,
    pub(crate) rows: u64,
}

pub(crate) struct InitialIndexWork {
    pub(crate) day: i64,
    pub(crate) total: u64,
    pub(crate) previous: Option<InitialIndexCursor>,
}

pub(crate) struct InitialIndexBatch {
    keys: InitialIndexKeys,
    pub(crate) cursors: Vec<InitialIndexCursor>,
    pub(crate) rows: usize,
    pub(crate) prepared: Duration,
}

enum InitialIndexKeys {
    Sorted(HistoryIndexes<'static>),
    Single(Box<w::Order>),
}

pub(super) fn execution_day_bounds(day: i64) -> Result<(i64, i64), Status> {
    let from = day
        .checked_mul(DAY_MS)
        .ok_or_else(|| Status::data_loss("invalid execution day"))?;
    let until = from
        .checked_add(DAY_MS)
        .ok_or_else(|| Status::data_loss("invalid execution day"))?;
    Ok((from, until))
}

#[cfg(test)]
impl Snapshot {
    pub(crate) fn earliest_execution_at(&self) -> Result<Option<i64>, Status> {
        let table = self.read.open_table(EXECUTIONS).map_err(failure)?;
        Ok(table
            .first()
            .map_err(failure)?
            .map(|(key, _)| key.value().0))
    }
}

#[cfg(test)]
impl Snapshot {
    pub(crate) fn history_index_counts(&self) -> (u64, u64) {
        (
            self.read.open_table(INDEX).unwrap().len().unwrap(),
            self.read.open_table(SORTED).unwrap().len().unwrap(),
        )
    }
}

impl Store {
    pub(crate) fn is_empty_replica(&self) -> Result<bool, Status> {
        let snapshot = self.snapshot()?;
        Ok(snapshot.checkpoint()?.cursor.is_empty()
            && snapshot
                .read
                .open_table(CURRENT)
                .map_err(failure)?
                .is_empty()
                .map_err(failure)?
            && snapshot
                .read
                .open_table(EXECUTIONS)
                .map_err(failure)?
                .is_empty()
                .map_err(failure)?)
    }

    pub(crate) fn prepare_initial_indexes(
        &self,
        work: &[InitialIndexWork],
        row_limit: usize,
        key_budget: usize,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<InitialIndexBatch, Status> {
        let started = Instant::now();
        let mut keys = HistoryIndexes::default();
        let mut cursors = Vec::with_capacity(work.len());
        let mut single = None;
        let mut rows = 0;
        {
            // Pin the read only while collecting keys. Sort without holding a
            // database transaction so raw staging writes can continue.
            let read = self.0.begin_read().map_err(failure)?;
            let executions = read.open_table(EXECUTIONS).map_err(failure)?;
            for work in work {
                let (from, until) = execution_day_bounds(work.day)?;
                let start = work
                    .previous
                    .as_ref()
                    .map_or(Included((from, "", "")), |cursor| {
                        Excluded(cursor.after.stored())
                    });
                let previous = work.previous.as_ref().map_or(0, |cursor| cursor.rows);
                let remaining = work.total - previous;
                let count =
                    (row_limit - rows).min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let mut single_position = None;
                let mut added = 0;
                for row in executions
                    .range((start, Excluded((until, "", ""))))
                    .map_err(failure)?
                    .take(count)
                {
                    check()?;
                    let (key, payload) = row.map_err(failure)?;
                    let position = key.value();
                    let mut order = decode_index_order(position, payload.value())?;
                    match keys.add_owned(&mut order, position.0, key_budget) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) if error.code() == tonic::Code::ResourceExhausted => {
                            // The writer streams the terms of a single unusually large row.
                            single = Some(Box::new(order));
                            single_position = Some(history_position(position));
                        }
                        Err(error) => return Err(error),
                    }
                    added += 1;
                    if single.is_some() {
                        break;
                    }
                }
                if added != 0 {
                    let after = single_position.unwrap_or_else(|| {
                        history_position(keys.orders.last().expect("indexed order").key())
                    });
                    cursors.push(InitialIndexCursor {
                        after,
                        rows: previous + added as u64,
                    });
                    rows += added;
                } else if rows == 0 {
                    return Err(Status::data_loss(
                        "verified execution block is missing rows",
                    ));
                }
                if (added as u64) < remaining || rows == row_limit || single.is_some() {
                    break;
                }
            }
        }
        check()?;
        let keys = if let Some(order) = single {
            InitialIndexKeys::Single(order)
        } else {
            keys.sort();
            InitialIndexKeys::Sorted(keys)
        };
        Ok(InitialIndexBatch {
            keys,
            cursors,
            rows,
            prepared: started.elapsed(),
        })
    }

    pub(crate) fn write_initial_indexes(
        &self,
        batch: InitialIndexBatch,
        work: &[InitialIndexWork],
        durable: bool,
    ) -> Result<WriteTimings, Status> {
        let waiting = Instant::now();
        let mut tx = if durable {
            self.begin_write()?
        } else {
            self.0.begin_write().map_err(failure)?
        };
        let wait = waiting.elapsed();
        if !durable {
            tx.set_durability(Durability::None).map_err(failure)?;
        }
        let writing = Instant::now();
        {
            let mut ranked = tx.open_table(SORTED).map_err(failure)?;
            let mut index = tx.open_table(INDEX).map_err(failure)?;
            match batch.keys {
                InitialIndexKeys::Sorted(mut keys) => keys.write_sorted(&mut ranked, &mut index)?,
                InitialIndexKeys::Single(order) => {
                    insert_ranks(&mut ranked, &order)?;
                    execution_terms(&order, &mut |term| {
                        index
                            .insert(
                                (
                                    term.kind as u8,
                                    term.path.as_slice(),
                                    term.value.as_slice(),
                                    batch.cursors[0].after.stored(),
                                ),
                                (),
                            )
                            .map_err(failure)?;
                        Ok(())
                    })?;
                }
            }
        }
        if !work.is_empty() {
            let mut progress = tx
                .open_table(super::sync_staging::STAGED_INDEXES)
                .map_err(failure)?;
            for (work, cursor) in work.iter().zip(&batch.cursors) {
                let (time, venue, order) = cursor.after.stored();
                progress
                    .insert(work.day, (cursor.rows, time, venue, order))
                    .map_err(failure)?;
            }
        }
        let write = writing.elapsed();
        let committing = Instant::now();
        tx.commit().map_err(failure)?;
        Ok(WriteTimings {
            wait,
            write,
            commit: committing.elapsed(),
            history_indexes: batch.prepared,
            ..Default::default()
        })
    }

    #[cfg(test)]
    pub(crate) fn index_initial_history(
        &self,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        use crate::limits::{MAX_HISTORY_INDEX_BYTES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_ROWS};

        let started = Instant::now();
        let mut read_time = Duration::ZERO;
        let mut index_time = Duration::ZERO;
        let mut commit_time = Duration::ZERO;
        let mut logged = started;
        let mut indexed = 0u64;
        let mut orders = Vec::with_capacity(MAX_SNAPSHOT_ROWS);
        let mut after = None::<Position>;

        // A cancelled build can leave private indexes behind. Start them over
        // while retaining the verified primary rows for the next attempt.
        check()?;
        let mut tx = self.0.begin_write().map_err(failure)?;
        tx.set_durability(Durability::None).map_err(failure)?;
        tx.delete_table(INDEX).map_err(failure)?;
        tx.delete_table(SORTED).map_err(failure)?;
        tx.open_table(INDEX).map_err(failure)?;
        tx.open_table(SORTED).map_err(failure)?;
        tx.commit().map_err(failure)?;
        let rows = self
            .0
            .begin_read()
            .map_err(failure)?
            .open_table(EXECUTIONS)
            .map_err(failure)?
            .len()
            .map_err(failure)?;
        tracing::info!(rows, "building initial execution indexes");

        loop {
            check()?;
            let reading = Instant::now();
            {
                // Release the read transaction before each write, so old index
                // pages can be reclaimed as the new database grows.
                let read = self.0.begin_read().map_err(failure)?;
                let executions = read.open_table(EXECUTIONS).map_err(failure)?;
                let start = after
                    .as_ref()
                    .map_or(Unbounded, |last| Excluded(last.stored()));
                let mut bytes = 0usize;
                for row in executions
                    .range((start, Unbounded))
                    .map_err(failure)?
                    .take(MAX_SNAPSHOT_ROWS)
                {
                    check()?;
                    let (key, payload) = row.map_err(failure)?;
                    let size = payload.value().len();
                    if !orders.is_empty() && size > MAX_SNAPSHOT_BYTES.saturating_sub(bytes) {
                        break;
                    }
                    let order = decode_index_order(key.value(), payload.value())?;
                    bytes += size;
                    orders.push(order);
                }
            }
            read_time += reading.elapsed();
            let Some(last) = orders.last() else { break };
            after = Some(Position {
                executed_at_ms: last.executed_at_ms.expect("validated execution time"),
                venue_id: last
                    .book
                    .as_ref()
                    .expect("validated execution book")
                    .venue_id
                    .clone(),
                order_id: last.id.clone(),
            });

            let indexing = Instant::now();
            let mut tx = self.0.begin_write().map_err(failure)?;
            tx.set_durability(Durability::None).map_err(failure)?;
            {
                let mut ranked = tx.open_table(SORTED).map_err(failure)?;
                let mut index = tx.open_table(INDEX).map_err(failure)?;
                let mut pending = HistoryIndexes::default();
                for order in &orders {
                    check()?;
                    pending.add(order)?;
                    if pending.bytes >= MAX_HISTORY_INDEX_BYTES {
                        pending.flush(&mut ranked, &mut index)?;
                    }
                }
                pending.flush(&mut ranked, &mut index)?;
            }
            index_time += indexing.elapsed();
            let committing = Instant::now();
            tx.commit().map_err(failure)?;
            commit_time += committing.elapsed();
            indexed += orders.len() as u64;
            orders.clear();
            if logged.elapsed() >= Duration::from_secs(5) {
                tracing::info!(
                    indexed,
                    rows,
                    read_ms = read_time.as_millis(),
                    index_ms = index_time.as_millis(),
                    commit_ms = commit_time.as_millis(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "initial execution index progress"
                );
                logged = Instant::now();
            }
        }
        if indexed != rows {
            return Err(Status::data_loss(
                "initial execution index row count changed",
            ));
        }
        tracing::info!(
            rows,
            read_ms = read_time.as_millis(),
            index_ms = index_time.as_millis(),
            commit_ms = commit_time.as_millis(),
            elapsed_ms = started.elapsed().as_millis(),
            "initial execution indexes built"
        );
        Ok(())
    }

    pub(crate) fn finish_initial(
        &self,
        cursor: &str,
        verified_days: &[(i64, DayCacheRow)],
    ) -> Result<(), Status> {
        let started = Instant::now();
        let tx = self.begin_write()?;
        checkpoint(&tx, cursor)?;
        day_hashes::install_verified(&tx, verified_days)?;
        tx.commit().map_err(failure)?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "initial replica checkpoint committed"
        );
        Ok(())
    }
}

fn decode_index_order(position: TimeKey<'_>, payload: &[u8]) -> Result<w::Order, Status> {
    let order = w::Order::decode(payload).map_err(failure)?;
    let book = order
        .book
        .as_ref()
        .ok_or_else(|| Status::data_loss("missing indexed execution book"))?;
    if order.mode != w::OrderMode::Executed as i32
        || order.executed_at_ms != Some(position.0)
        || book.venue_id != position.1
        || order.id != position.2
    {
        return Err(Status::data_loss(
            "stored execution identity does not match payload",
        ));
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{entity, order};

    #[test]
    fn oversized_index_row_streams_through_the_writer_and_advances_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("staging.redb"), "test").unwrap();
        store
            .write_sync_rows(|tables| {
                for (id, time) in [("first", DAY_MS), ("second", DAY_MS + 1)] {
                    tables.insert(&entity(w::entity::Entity::Order(order(
                        id,
                        "1",
                        Some(time),
                    ))))?;
                }
                Ok(())
            })
            .unwrap();
        let mut work = InitialIndexWork {
            day: 1,
            total: 2,
            previous: None,
        };
        let batch = store
            .prepare_initial_indexes(std::slice::from_ref(&work), 4_000, 1, &|| Ok(()))
            .unwrap();
        assert!(matches!(batch.keys, InitialIndexKeys::Single(_)));
        assert_eq!(batch.cursors[0].rows, 1);
        work.previous = Some(batch.cursors[0].clone());
        store.write_initial_indexes(batch, &[], false).unwrap();
        assert_eq!(store.snapshot().unwrap().history_index_counts(), (3, 2));

        let batch = store
            .prepare_initial_indexes(&[work], 4_000, 8 * 1024 * 1024, &|| Ok(()))
            .unwrap();
        assert_eq!(batch.cursors[0].rows, 2);
        store.write_initial_indexes(batch, &[], false).unwrap();
        assert_eq!(store.snapshot().unwrap().history_index_counts(), (6, 4));
    }
}
