//! Raw payloads for a transfer in progress. The canonical replica owns indexes and its cursor.
use super::*;
use market_hub_protocol::sync_blocks::BlockId;
use std::collections::BTreeMap;

impl Store {
    pub(crate) fn write_sync_rows(
        &self,
        write: impl FnOnce(&mut SyncRows<'_>) -> Result<(), Status>,
    ) -> Result<WriteTimings, Status> {
        let started = Instant::now();
        let mut tx = self.0.begin_write().map_err(failure)?;
        let wait = started.elapsed();
        tx.set_durability(Durability::None).map_err(failure)?;
        let started = Instant::now();
        write(&mut SyncRows {
            tx: &tx,
            current: tx.open_table(CURRENT).map_err(failure)?,
            executions: tx.open_table(EXECUTIONS).map_err(failure)?,
            identities: tx.open_table(IDENTITIES).map_err(failure)?,
            payload: Vec::new(),
        })?;
        let write = started.elapsed();
        let committing = Instant::now();
        tx.commit().map_err(failure)?;
        Ok(WriteTimings {
            wait,
            write,
            commit: committing.elapsed(),
            ..Default::default()
        })
    }

    pub(crate) fn discard_sync_blocks(
        &self,
        blocks: &BTreeSet<BlockId>,
        indexed: &BTreeMap<i64, InitialIndexCursor>,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        if blocks.is_empty() {
            return Ok(());
        }
        self.write_sync_rows(|tables| {
            if blocks
                .iter()
                .any(|id| !matches!(id, BlockId::Executions(_)))
            {
                // Read a committed view while deleting from the private write transaction.
                let read = self.0.begin_read().map_err(failure)?;
                let table = read.open_table(CURRENT).map_err(failure)?;
                for (index, row) in table.iter().map_err(failure)?.enumerate() {
                    if index.is_multiple_of(512) {
                        check()?;
                    }
                    let (key, raw) = row.map_err(failure)?;
                    let entity = w::Entity::decode(raw.value()).map_err(failure)?;
                    let id = BlockId::of_entity(&entity).map_err(Status::data_loss)?;
                    if blocks.contains(&id) {
                        tables.current.remove(key.value()).map_err(failure)?;
                    }
                }
            }
            let mut indexes = if blocks.iter().any(|id| match id {
                BlockId::Executions(day) => indexed.contains_key(day),
                _ => false,
            }) {
                Some((
                    tables.tx.open_table(SORTED).map_err(failure)?,
                    tables.tx.open_table(INDEX).map_err(failure)?,
                ))
            } else {
                None
            };
            for id in blocks {
                let BlockId::Executions(day) = id else {
                    continue;
                };
                let (from, until) = initial::execution_day_bounds(*day)?;
                let prefix = indexed.get(day);
                let rows = tables
                    .executions
                    .extract_from_if((from, "", "")..(until, "", ""), |_, _| true)
                    .map_err(failure)?;
                for (index, row) in rows.enumerate() {
                    if index.is_multiple_of(512) {
                        check()?;
                    }
                    let (key, payload) = row.map_err(failure)?;
                    let position = key.value();
                    if let Some((ranked, index)) = &mut indexes
                        && prefix.is_some_and(|cursor| position <= cursor.after.stored())
                    {
                        let order = w::Order::decode(payload.value()).map_err(failure)?;
                        repair::remove_execution_indexes(&order, position, ranked, index)?;
                    }
                    let (_, venue, order) = position;
                    tables.identities.remove((venue, order)).map_err(failure)?;
                }
            }
            check()
        })?;
        Ok(())
    }
}

pub(crate) struct SyncRows<'tx> {
    tx: &'tx WriteTransaction,
    current: redb::Table<'tx, Identity<'static>, &'static [u8]>,
    executions: redb::Table<'tx, TimeKey<'static>, &'static [u8]>,
    identities: redb::Table<'tx, (&'static str, &'static str), i64>,
    payload: Vec<u8>,
}

impl SyncRows<'_> {
    pub(crate) fn insert(&mut self, entity: &w::Entity) -> Result<&[u8], Status> {
        let key = state::entity_key(entity)?;
        self.payload.clear();
        let duplicate = if let Some(order) =
            state::order(entity).filter(|order| order.mode == w::OrderMode::Executed as i32)
        {
            let time = order
                .executed_at_ms
                .ok_or_else(|| Status::data_loss("missing execution time"))?;
            let venue = key.venue_id.as_str();
            let id = key.id.as_str();
            order.encode(&mut self.payload).map_err(failure)?;
            self.identities
                .insert((venue, id), time)
                .map_err(failure)?
                .is_some()
                || self
                    .executions
                    .insert((time, venue, id), self.payload.as_slice())
                    .map_err(failure)?
                    .is_some()
        } else {
            entity.encode(&mut self.payload).map_err(failure)?;
            self.current
                .insert(key.stored(), self.payload.as_slice())
                .map_err(failure)?
                .is_some()
        };
        if duplicate {
            return Err(Status::data_loss("snapshot contains a duplicate identity"));
        }
        Ok(&self.payload)
    }
}
