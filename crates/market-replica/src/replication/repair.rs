//! Compare a pinned hub manifest against the durable local replica.
use market_hub_protocol::{
    sync_blocks::{self, BlockId},
    wire as w,
};
use std::collections::{BTreeMap, BTreeSet};
use tonic::Status;

pub(super) struct RepairPlan {
    pub replace: BTreeSet<BlockId>,
    pub incoming: BTreeMap<BlockId, w::SnapshotBlock>,
    pub reused: u64,
    pub read_rows: u64,
}

impl RepairPlan {
    pub(super) fn checkpoint_only(&self) -> bool {
        self.replace.is_empty() && self.incoming.is_empty()
    }
    pub(super) fn new(
        local: &[w::SnapshotBlock],
        remote: w::SnapshotManifest,
        active_only: bool,
    ) -> Result<Self, Status> {
        if remote.version != sync_blocks::VERSION {
            return Err(Status::failed_precondition(
                "unsupported snapshot manifest version",
            ));
        }
        let mut remote = by_id(remote.blocks)?;
        if active_only {
            remote.retain(|id, _| !matches!(id, BlockId::Executions(_)));
        }
        let mut plan = Self {
            replace: BTreeSet::new(),
            incoming: BTreeMap::new(),
            reused: 0,
            read_rows: 0,
        };
        // Local descriptors are unique by construction. Only remote entries
        // need the lookup map because unchanged entries are removed from it.
        for previous in local {
            let id = block_id(previous)?;
            if active_only && matches!(id, BlockId::Executions(_)) {
                continue;
            }
            if remote.get(&id) == Some(previous) {
                plan.reused = plan.reused.saturating_add(previous.rows);
                remote.remove(&id);
            } else {
                plan.replace.insert(id);
            }
        }
        for block in remote.values() {
            plan.read_rows = plan
                .read_rows
                .checked_add(block.rows)
                .ok_or_else(|| Status::data_loss("snapshot row count overflow"))?;
        }
        plan.incoming = remote;
        Ok(plan)
    }

    #[cfg(test)]
    pub(super) fn verify(
        &self,
        snapshot: &crate::storage::Snapshot,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Vec<(i64, sync_blocks::DayCacheRow)>, Status> {
        self.verify_blocks(snapshot.blocks(check)?)
    }

    pub(super) fn includes_history(&self) -> bool {
        matches!(
            self.incoming.keys().next_back(),
            Some(BlockId::Executions(_))
        ) || matches!(self.replace.last(), Some(BlockId::Executions(_)))
    }

    #[cfg(test)]
    pub(super) fn verify_blocks(
        &self,
        blocks: Vec<w::SnapshotBlock>,
    ) -> Result<Vec<(i64, sync_blocks::DayCacheRow)>, Status> {
        if !blocks.iter().eq(self.incoming.values()) {
            return Err(Status::data_loss(
                "downloaded rows differ from snapshot manifest",
            ));
        }
        Ok(self
            .incoming
            .iter()
            .filter_map(|(id, block)| match id {
                BlockId::Executions(day) => Some((*day, sync_blocks::day_cache_row(0, block))),
                _ => None,
            })
            .collect())
    }
}

fn block_id(block: &w::SnapshotBlock) -> Result<BlockId, Status> {
    let id = block
        .id
        .as_ref()
        .ok_or_else(|| Status::data_loss("missing snapshot block ID"))?;
    BlockId::try_from(id).map_err(Status::data_loss)
}

fn by_id(blocks: Vec<w::SnapshotBlock>) -> Result<BTreeMap<BlockId, w::SnapshotBlock>, Status> {
    let mut result = BTreeMap::new();
    for block in blocks {
        if block.digest.len() != 32 || block.rows == 0 || block.bytes < block.rows {
            return Err(Status::data_loss("invalid snapshot block digest or size"));
        }
        let id = block_id(&block)?;
        if result.insert(id, block).is_some() {
            return Err(Status::data_loss("duplicate snapshot block"));
        }
    }
    Ok(result)
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
