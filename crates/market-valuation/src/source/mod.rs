//! Gift-specific read projections over the generic replica and its shared executor.
mod aliases;
mod catalog;
mod dependencies;
mod gift;
mod inventory;
mod orders;
pub(crate) use dependencies::METADATA_KEY_LIMIT;
pub(crate) use dependencies::OrderDependency;
pub use dependencies::ReadDependencies;
pub use market_gifts::GiftTraitKind;
use market_replica::{ReadExecutor, ReplicaReader};
pub(crate) use orders::AskBookSnapshot;
pub use orders::BookScope;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tonic::Status;
type Result<T> = std::result::Result<T, Status>;
type SelectedSnapshots = std::collections::BTreeMap<
    market_replica::SnapshotPolicy,
    Result<Arc<market_replica::SnapshotRead>>,
>;
#[derive(Clone)]
pub struct ValuationSource {
    executor: ReadExecutor,
}
#[derive(Clone)]
pub struct ValuationSnapshot {
    reader: ReplicaReader,
    cancelled: CancellationToken,
    aliases: std::sync::OnceLock<Result<Arc<market_gifts_hub::AliasCatalog>>>,
    policy: market_replica::SnapshotPolicy,
    observed_at: jiff::Timestamp,
    selected: Arc<std::sync::Mutex<SelectedSnapshots>>,
}
impl ValuationSource {
    #[cfg(test)]
    pub(crate) fn executor(&self) -> ReadExecutor {
        self.executor.clone()
    }
    pub fn new(executor: ReadExecutor) -> Self {
        Self { executor }
    }
    pub fn snapshot(&self) -> Result<ValuationSnapshot> {
        Ok(ValuationSnapshot {
            reader: self.executor.snapshot()?,
            cancelled: self.executor.stop_token().child_token(),
            aliases: Default::default(),
            policy: Default::default(),
            observed_at: jiff::Timestamp::now(),
            selected: Default::default(),
        })
    }
    pub async fn prepare<T: Send + 'static>(
        &self,
        work: impl FnOnce(ValuationSnapshot) -> T + Send + 'static,
    ) -> Result<T> {
        self.executor
            .prepare(move |reader, cancelled| {
                work(ValuationSnapshot {
                    reader,
                    cancelled,
                    aliases: Default::default(),
                    policy: Default::default(),
                    observed_at: jiff::Timestamp::now(),
                    selected: Default::default(),
                })
            })
            .await
    }
}
impl ValuationSnapshot {
    /// The eligibility clock belongs to the selected observation, including expirations.
    pub fn observed_at(&self) -> jiff::Timestamp {
        self.observed_at
    }
    pub(crate) fn policy(&self) -> market_replica::SnapshotPolicy {
        self.policy
    }
    pub(crate) fn identity(&self) -> Result<market_replica::SnapshotIdentity> {
        self.reader.snapshot_identity()
    }
    pub(crate) fn select(
        &self,
        policy: market_replica::SnapshotPolicy,
    ) -> std::result::Result<Self, crate::ValuationError> {
        self.check_cancelled()?;
        if policy == self.policy {
            return Ok(self.clone());
        }
        // Every collection in this admitted batch shares the same selected observation,
        // even if capture advances while an earlier collection is being calculated.
        let read = {
            let mut selected = self.selected.lock().map_err(|_| {
                crate::ValuationError::unavailable("Snapshot selection is unavailable")
            })?;
            selected
                .entry(policy)
                .or_insert_with(|| self.reader.snapshot_for(policy).map(Arc::new))
                .clone()
        };
        let read = read.map_err(|error| {
            if error.code() == tonic::Code::Unavailable {
                crate::ValuationError::not_enough_data("Delayed market observations are not available yet or exceed history retention limits")
            } else {
                error.into()
            }
        })?;
        Ok(Self {
            reader: read.reader.clone(),
            cancelled: self.cancelled.clone(),
            aliases: Default::default(),
            policy,
            observed_at: jiff::Timestamp::from_millisecond(read.observed_at_ms)
                .map_err(|error| Status::data_loss(error.to_string()))?,
            selected: self.selected.clone(),
        })
    }
    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.is_cancelled() {
            Err(Status::unavailable("Market read cancelled"))
        } else {
            Ok(())
        }
    }
    pub(crate) fn generation(&self) -> Result<u64> {
        self.reader.generation()
    }
    pub fn revision(&self) -> Result<String> {
        self.check_cancelled()?;
        self.reader.cursor()
    }
    pub fn sync(&self) -> Result<market_gifts::SyncStatus> {
        self.check_cancelled()?;
        let status = self.reader.status();
        Ok(market_gifts::SyncStatus {
            ready: status.ready,
            state: match status.state {
                market_replica::SyncState::Starting => market_gifts::SyncState::Starting,
                market_replica::SyncState::Syncing => market_gifts::SyncState::Syncing,
                market_replica::SyncState::Live => market_gifts::SyncState::Live,
                market_replica::SyncState::Stale => market_gifts::SyncState::Stale,
            },
            updated_at: status
                .updated_at
                .map(jiff::Timestamp::from_millisecond)
                .transpose()
                .map_err(|e| Status::data_loss(e.to_string()))?,
        })
    }
}
#[cfg(test)]
mod tests;

/// Internal bounded traversal result used by strategy preparation.
pub struct Page<T> {
    pub data: Vec<T>,
    pub next_page_token: String,
}
