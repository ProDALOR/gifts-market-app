//! Raw payloads for a transfer in progress. The canonical replica owns indexes and its cursor.
use super::*;
use market_hub_protocol::sync_blocks::{BlockId, VERSION};
use std::collections::BTreeMap;

const STAGED_BLOCKS: TableDefinition<&[u8], (bool, &[u8])> = TableDefinition::new("sync_blocks_v1");
pub(super) const STAGED_INDEXES: TableDefinition<i64, (u64, i64, &str, &str)> =
    TableDefinition::new("sync_index_progress_v1");
const STAGING_VERSION: &str = "staging_sync_version";

#[derive(Default)]
pub(crate) struct StagedBlocks {
    pub(crate) complete: BTreeMap<BlockId, w::SnapshotBlock>,
    pub(crate) incomplete: BTreeSet<BlockId>,
    pub(crate) indexed: BTreeMap<i64, InitialIndexCursor>,
}

impl Store {
    pub(crate) fn init_sync_stage(&self) -> Result<(), Status> {
        let snapshot = self.snapshot()?;
        let meta = snapshot.read.open_table(META).map_err(failure)?;
        let version = value(&meta, STAGING_VERSION)?;
        if version == VERSION.to_le_bytes() {
            return Ok(());
        }
        if !version.is_empty() || !self.is_empty_replica()? {
            return Err(Status::failed_precondition(
                "unsupported replica staging format",
            ));
        }
        let tx = self.begin_write()?;
        tx.open_table(META)
            .map_err(failure)?
            .insert(STAGING_VERSION, VERSION.to_le_bytes().as_slice())
            .map_err(failure)?;
        tx.open_table(STAGED_BLOCKS).map_err(failure)?;
        tx.open_table(STAGED_INDEXES).map_err(failure)?;
        tx.commit().map_err(failure)
    }

    pub(crate) fn sync_progress(&self) -> Result<StagedBlocks, Status> {
        let mut progress = StagedBlocks::default();
        let read = self.0.begin_read().map_err(failure)?;
        let blocks = read.open_table(STAGED_BLOCKS).map_err(failure)?;
        for item in blocks.iter().map_err(failure)? {
            let (key, saved) = item.map_err(failure)?;
            let wire = w::SnapshotBlockId::decode(key.value()).map_err(failure)?;
            let id = BlockId::try_from(&wire).map_err(Status::data_loss)?;
            let (complete, descriptor) = saved.value();
            if complete {
                let block = w::SnapshotBlock::decode(descriptor).map_err(failure)?;
                if block.id.as_ref() != Some(&wire) || block.rows == 0 || block.digest.len() != 32 {
                    return Err(Status::data_loss("invalid saved snapshot block"));
                }
                progress.complete.insert(id, block);
            } else {
                progress.incomplete.insert(id);
            }
        }
        let indexes = read.open_table(STAGED_INDEXES).map_err(failure)?;
        for item in indexes.iter().map_err(failure)? {
            let (day, cursor) = item.map_err(failure)?;
            let day = day.value();
            let (rows, time, venue, order) = cursor.value();
            let block = progress
                .complete
                .get(&BlockId::Executions(day))
                .ok_or_else(|| Status::data_loss("unverified staged execution indexes"))?;
            if rows == 0
                || rows > block.rows
                || time.div_euclid(market_hub_protocol::sync_blocks::DAY_MS) != day
            {
                return Err(Status::data_loss("invalid staged execution index cursor"));
            }
            progress.indexed.insert(
                day,
                InitialIndexCursor {
                    rows,
                    after: history_position((time, venue, order)),
                },
            );
        }
        Ok(progress)
    }

    pub(crate) fn flush_sync_stage(&self) -> Result<(), Status> {
        self.begin_write()?.commit().map_err(failure)
    }

    #[cfg(test)]
    pub(crate) fn write_sync_rows(
        &self,
        write: impl FnOnce(&mut SyncRows<'_>) -> Result<(), Status>,
    ) -> Result<WriteTimings, Status> {
        self.write_sync_rows_with(false, write)
    }

    pub(crate) fn write_sync_rows_with(
        &self,
        durable: bool,
        write: impl FnOnce(&mut SyncRows<'_>) -> Result<(), Status>,
    ) -> Result<WriteTimings, Status> {
        let started = Instant::now();
        let mut tx = if durable {
            self.begin_write()?
        } else {
            self.0.begin_write().map_err(failure)?
        };
        let wait = started.elapsed();
        if !durable {
            tx.set_durability(Durability::None).map_err(failure)?;
        }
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
        self.write_sync_rows_with(true, |tables| {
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
            let mut metadata = tables.tx.open_table(STAGED_BLOCKS).map_err(failure)?;
            let mut index_progress = tables.tx.open_table(STAGED_INDEXES).map_err(failure)?;
            for id in blocks {
                metadata
                    .remove(
                        w::SnapshotBlockId::from(id.clone())
                            .encode_to_vec()
                            .as_slice(),
                    )
                    .map_err(failure)?;
                if let BlockId::Executions(day) = id {
                    index_progress.remove(day).map_err(failure)?;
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
    pub(crate) fn record_block(
        &self,
        block: &w::SnapshotBlock,
        complete: bool,
    ) -> Result<(), Status> {
        let key = block
            .id
            .as_ref()
            .expect("verified manifest descriptor")
            .encode_to_vec();
        let descriptor = if complete {
            block.encode_to_vec()
        } else {
            Vec::new()
        };
        self.tx
            .open_table(STAGED_BLOCKS)
            .map_err(failure)?
            .insert(key.as_slice(), (complete, descriptor.as_slice()))
            .map_err(failure)?;
        Ok(())
    }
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
