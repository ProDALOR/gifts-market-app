//! Build the derived archive indexes in the unpublished snapshot file.
use super::*;
use market_hub_protocol::sync_blocks::DayCacheRow;
use std::ops::Bound::Unbounded;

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
                    let order = w::Order::decode(payload.value()).map_err(failure)?;
                    let position = key.value();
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
