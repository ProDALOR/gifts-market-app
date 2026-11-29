//! Bounded recovery using a manifest from the same snapshot as the staged rows.
use market_hub_protocol::{execution_blocks, wire as w};
use std::collections::BTreeMap;
use tonic::Status;

pub(super) struct RepairPlan {
    pub remove_days: Vec<i64>,
    pub incoming: Vec<w::ExecutionBlock>,
    pub reused: u64,
    pub read_rows: u64,
    pub read_bytes: u64,
}

impl RepairPlan {
    pub(super) fn new(
        local: &[w::ExecutionBlock],
        remote: w::ExecutionManifest,
    ) -> Result<Option<Self>, Status> {
        if remote.version != execution_blocks::VERSION {
            return Ok(None);
        }
        if remote.blocks.len() > execution_blocks::MAX_DAYS
            || !remote
                .blocks
                .windows(2)
                .all(|pair| pair[0].utc_day < pair[1].utc_day)
            || remote.blocks.iter().any(|block| {
                block.utc_day < 0
                    || block
                        .utc_day
                        .checked_add(1)
                        .and_then(|day| day.checked_mul(execution_blocks::DAY_MS))
                        .is_none()
                    || block.digest.len() != 32
                    || block.rows == 0
                    || block.bytes < block.rows
            })
        {
            return Err(Status::data_loss("invalid execution block manifest"));
        }
        let mut saved: BTreeMap<_, _> = local.iter().map(|block| (block.utc_day, block)).collect();
        let mut plan = Self {
            remove_days: Vec::new(),
            incoming: Vec::new(),
            reused: 0,
            read_rows: 0,
            read_bytes: 0,
        };
        let mut rows = 0u64;
        let mut bytes = 0u64;
        for block in remote.blocks {
            if let Some(previous) = saved.remove(&block.utc_day) {
                if previous == &block {
                    plan.reused = plan.reused.saturating_add(block.rows);
                    continue;
                }
                plan.remove_days.push(previous.utc_day);
                rows = rows.saturating_add(previous.rows);
                bytes = bytes.saturating_add(previous.bytes);
            }
            rows = rows.saturating_add(block.rows);
            bytes = bytes.saturating_add(block.bytes);
            plan.read_rows = plan.read_rows.saturating_add(block.rows);
            plan.read_bytes = plan.read_bytes.saturating_add(block.bytes);
            plan.incoming.push(block);
        }
        for deleted in saved.into_values() {
            plan.remove_days.push(deleted.utc_day);
            rows = rows.saturating_add(deleted.rows);
            bytes = bytes.saturating_add(deleted.bytes);
        }
        if plan.reused == 0 {
            tracing::info!(
                reason = "no_matching_blocks",
                history_rows_reusable = plan.reused,
                history_rows_to_fetch = plan.read_rows,
                history_rows_to_replace = rows,
                history_bytes_to_replace = bytes,
                "replica history repair skipped; using full snapshot"
            );
            return Ok(None);
        }
        plan.remove_days.sort_unstable();
        Ok(Some(plan))
    }

    pub(super) fn days(&self) -> Vec<i64> {
        self.incoming.iter().map(|block| block.utc_day).collect()
    }

    pub(super) fn verify(&self, snapshot: &crate::storage::Snapshot) -> Result<(), Status> {
        if snapshot.execution_blocks(|| Ok(()))? != self.incoming {
            return Err(Status::data_loss(
                "execution blocks differ from the snapshot manifest",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
