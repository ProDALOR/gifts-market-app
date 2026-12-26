//! Gift-specific read projections over the generic replica and its shared executor.
mod aliases;
mod catalog;
mod dependencies;
mod gift;
mod inventory;
mod orders;
mod references;
pub(crate) use dependencies::{METADATA_KEY_LIMIT, OrderDependency, ReadDependencies};
pub use market_gifts::GiftTraitKind;
use market_replica::{ReadExecutor, ReplicaReader};
pub use orders::BookScope;
pub(crate) use orders::{AskBookSnapshot, OrderRead};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tonic::Status;
type Result<T> = std::result::Result<T, Status>;
#[derive(Clone)]
pub struct ValuationSource {
    executor: ReadExecutor,
    alias_indexes: SharedAliasIndexes,
}
type SharedAliasIndexes =
    Arc<market_gifts_hub::AliasCatalogCache<market_replica::MetadataRevision>>;
#[derive(Clone, Copy)]
enum ReferenceTime {
    Current(tokio::time::Instant),
    Event(tokio::time::Instant),
}
impl ReferenceTime {
    fn at(self) -> tokio::time::Instant {
        match self {
            Self::Current(at) | Self::Event(at) => at,
        }
    }
}
#[derive(Clone)]
pub struct ValuationSnapshot {
    reader: ReplicaReader,
    cancelled: CancellationToken,
    aliases: std::sync::OnceLock<Result<Arc<market_gifts_hub::AliasCatalog>>>,
    alias_indexes: SharedAliasIndexes,
    policy: market_replica::SnapshotPolicy,
    observed_at: jiff::Timestamp,
    observed: tokio::time::Instant,
    reference: ReferenceTime,
    pub(crate) refresh_after: tokio::time::Instant,
    pub(crate) stale: bool,
    delayed: Arc<std::sync::OnceLock<(market_replica::SnapshotPolicy, DelayedRead)>>,
}
type DelayedRead = std::result::Result<market_replica::SnapshotRead, market_replica::SnapshotError>;

impl ValuationSource {
    pub(crate) fn snapshot_updates(&self) -> tokio::sync::watch::Receiver<()> {
        self.executor.reader().snapshot_updates()
    }
    #[cfg(test)]
    pub(crate) fn executor(&self) -> ReadExecutor {
        self.executor.clone()
    }
    pub fn new(executor: ReadExecutor) -> Self {
        Self::with_aliases(executor, Default::default())
    }

    pub(crate) fn with_aliases(executor: ReadExecutor, alias_indexes: SharedAliasIndexes) -> Self {
        Self {
            executor,
            alias_indexes,
        }
    }
    pub fn snapshot(&self) -> Result<ValuationSnapshot> {
        Ok(ValuationSnapshot::new(
            self.executor.snapshot()?,
            self.executor.stop_token().child_token(),
            self.alias_indexes.clone(),
        ))
    }
    pub async fn prepare<T: Send + 'static>(
        &self,
        work: impl FnOnce(ValuationSnapshot) -> T + Send + 'static,
    ) -> Result<T> {
        let alias_indexes = self.alias_indexes.clone();
        self.executor
            .prepare(move |reader, cancelled| {
                work(ValuationSnapshot::new(reader, cancelled, alias_indexes))
            })
            .await
    }
}
impl ValuationSnapshot {
    pub(crate) fn history_updates_independently(&self) -> bool {
        self.reader.history_updates_independently()
    }

    fn new(
        reader: ReplicaReader,
        cancelled: CancellationToken,
        alias_indexes: SharedAliasIndexes,
    ) -> Self {
        let reference = tokio::time::Instant::now();
        Self {
            reader,
            cancelled,
            aliases: Default::default(),
            alias_indexes,
            policy: Default::default(),
            observed_at: jiff::Timestamp::now(),
            observed: reference,
            reference: ReferenceTime::Current(reference),
            refresh_after: reference + crate::floors::REFRESH_INTERVAL,
            stale: false,
            delayed: Default::default(),
        }
    }
    /// The eligibility clock belongs to the selected observation, including expirations.
    pub fn observed_at(&self) -> jiff::Timestamp {
        self.observed_at
    }
    /// Cache ordering uses monotonic capture time, independent of wall-clock corrections.
    pub(crate) fn observed(&self) -> tokio::time::Instant {
        self.observed
    }
    pub(crate) fn at_observation(
        mut self,
        identity: market_replica::SnapshotIdentity,
        at: tokio::time::Instant,
    ) -> std::result::Result<Self, crate::ValuationError> {
        if !identity.not_newer_than(self.identity()?) || at > self.reference.at() {
            return Err(crate::ValuationError::not_enough_data(
                "The event's market observation is no longer available",
            ));
        }
        self.reference = ReferenceTime::Event(at);
        Ok(self)
    }
    pub(crate) fn fixed_reference(&self) -> bool {
        matches!(self.reference, ReferenceTime::Event(_))
    }
    pub(crate) fn policy(&self) -> market_replica::SnapshotPolicy {
        self.policy
    }
    pub(crate) fn with_job_cancellation(mut self, job: &Self) -> Self {
        self.cancelled = job.cancelled.clone();
        self.reader = self.reader.with_cancellation(self.cancelled.clone());
        self
    }
    pub(crate) fn report_stale(
        &self,
        strategies: &[&crate::strategy::Registration],
    ) -> Result<bool> {
        Ok(self.sync()?.state != market_gifts::SyncState::Live
            || strategies
                .iter()
                .flat_map(|entry| entry.metadata().snapshot_policies())
                .find(|policy| *policy != market_replica::SnapshotPolicy::Live)
                .is_some_and(|policy| self.select(policy).is_ok_and(|selected| selected.stale)))
    }
    pub(crate) fn identity(&self) -> Result<market_replica::SnapshotIdentity> {
        self.reader.snapshot_identity()
    }
    pub(crate) fn select(
        &self,
        policy: market_replica::SnapshotPolicy,
    ) -> std::result::Result<Self, crate::ValuationError> {
        self.check_cancelled()?;
        // The selected observation stays pinned for the lifetime of a batch.
        if policy == market_replica::SnapshotPolicy::Live || self.policy == policy {
            return Ok(self.clone());
        }
        let reference = self.reference.at();
        let read = match self.reference {
            ReferenceTime::Event(_) => self.reader.snapshot_for_at(policy, reference),
            ReferenceTime::Current(_) => {
                let (cached_policy, read) = self
                    .delayed
                    .get_or_init(|| (policy, self.reader.snapshot_for_at(policy, reference)));
                if *cached_policy == policy {
                    read.clone()
                } else {
                    self.reader.snapshot_for_at(policy, reference)
                }
            }
        }
        .map_err(references::history_error)?;
        references::selected(self, read, policy)
    }

    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.is_cancelled() {
            Err(Status::unavailable("Market read cancelled"))
        } else {
            Ok(())
        }
    }
    pub fn sync(&self) -> Result<market_gifts::SyncStatus> {
        self.check_cancelled()?;
        let status = self.reader.status();
        Ok(market_gifts::SyncStatus {
            ready: status.ready,
            active_live: status.active_live,
            archive: status.archive.map(|archive| market_gifts::ArchiveProgress {
                downloaded_rows: archive.downloaded_rows,
                total_rows: archive.total_rows,
                earliest_available_at: archive
                    .earliest_available_at
                    .and_then(|time| jiff::Timestamp::from_millisecond(time).ok()),
            }),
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
