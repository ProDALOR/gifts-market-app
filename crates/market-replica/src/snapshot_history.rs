//! Process-local temporal views. Persistent roots and database read transactions are shared.
use crate::{ReplicaReader, ReplicaView};
use im::{OrdMap, ordmap::DiffItem};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::Status;

const FRAME_BYTES: usize = 4096;
const SMALL_DELTA_BYTES: u128 = 128 * 1024;
// Allow for retained index leaves alongside payloads in a sampled root.
// Multiple mutations share those leaves, and intermediate roots are discarded.
const INDEX_BYTES_PER_ROW: usize = 8 * 1024;
const DENSE_INDEX_BYTES_PER_ROW: usize = 2 * 1024;
/// A conservative fast-path allowance for copied index paths per mutation.
/// Large intervals account for the retained versions instead.
pub(crate) fn allocation_charge(payload: usize) -> u128 {
    (payload as u128).saturating_add(32 * 1024)
}

pub(crate) fn retained_map_bytes<K, V>(
    previous: &OrdMap<K, V>,
    next: &OrdMap<K, V>,
    payload_bytes: impl Fn(&V) -> usize,
    budget: usize,
) -> usize
where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    if previous.ptr_eq(next) {
        return 0;
    }
    // Dense changes reuse the same node paths. Charge no more index overhead
    // than an estimate for retaining the entire old index.
    let index_cap = previous
        .len()
        .saturating_mul(DENSE_INDEX_BYTES_PER_ROW)
        .saturating_add(INDEX_BYTES_PER_ROW);
    let mut index_bytes = INDEX_BYTES_PER_ROW;
    let mut payload = 0usize;
    for change in previous.diff(next) {
        let retained = match change {
            DiffItem::Remove(_, value)
            | DiffItem::Update {
                old: (_, value), ..
            } => payload_bytes(value),
            DiffItem::Add(..) => 0,
        };
        payload = payload.saturating_add(retained);
        index_bytes = index_bytes
            .saturating_add(INDEX_BYTES_PER_ROW)
            .min(index_cap);
        if payload.saturating_add(index_bytes) > budget {
            break;
        }
    }
    payload.saturating_add(index_bytes)
}

#[derive(Debug, Clone)]
pub enum SnapshotError {
    Disabled,
    WarmingUp,
    Evicted,
    DelayOutOfRange,
    Read(Status),
}
impl From<Status> for SnapshotError {
    fn from(error: Status) -> Self {
        Self::Read(error)
    }
}
impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "snapshot history is disabled",
            Self::WarmingUp => "snapshot history is warming up",
            Self::Evicted => "requested snapshot was evicted",
            Self::DelayOutOfRange => "requested delay exceeds retention",
            Self::Read(error) => return error.fmt(f),
        })
    }
}
impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            _ => None,
        }
    }
}

/// A strategy's observation policy, independent of its calculation/refresh cadence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SnapshotPolicy {
    #[default]
    Live,
    Delayed {
        seconds: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotIdentity {
    instance: uuid::Uuid,
    dataset: u64,
    sequence: u64,
}
impl SnapshotIdentity {
    pub fn generation(self) -> u64 {
        self.sequence
    }
    pub fn same_dataset(self, other: Self) -> bool {
        self.instance == other.instance && self.dataset == other.dataset
    }
    pub fn not_newer_than(self, other: Self) -> bool {
        self.same_dataset(other) && self.sequence <= other.sequence
    }
}
impl ReplicaView {
    pub(crate) fn identity(&self) -> SnapshotIdentity {
        SnapshotIdentity {
            instance: self.revisions.instance,
            dataset: self.revisions.dataset,
            sequence: self.revisions.sequence,
        }
    }
    fn retention_watermark(&self) -> u128 {
        self.state
            .retention_watermark()
            .saturating_add(self.history.pending.retention_watermark())
    }
    fn retained_bytes(&self, next: &Self, budget: usize) -> usize {
        let allocated = next
            .retention_watermark()
            .saturating_sub(self.retention_watermark());
        if allocated <= SMALL_DELTA_BYTES {
            return allocated as usize;
        }
        // Under churn, compare sampled roots. Ordered-map diffs skip shared subtrees;
        // only versions retained across captures count against the history budget.
        let state = self.state.retained_bytes(&next.state, budget);
        if state > budget {
            return state;
        }
        state.saturating_add(
            self.history
                .pending
                .retained_bytes(&next.history.pending, budget - state),
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SnapshotHistoryConfig {
    pub interval: Duration,
    pub retention: Duration,
    pub max_snapshots: usize,
    /// Estimated additional retention from mutations/index copies, excluding shared live data.
    pub max_bytes: usize,
}
impl Default for SnapshotHistoryConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(5),
            retention: Duration::from_secs(300),
            max_snapshots: 64,
            max_bytes: 1024 * 1024 * 1024,
        }
    }
}
impl SnapshotHistoryConfig {
    fn validate(self) -> Result<(), Status> {
        if self.interval.is_zero()
            || self.retention < self.interval
            || self.max_snapshots == 0
            || self.max_bytes == 0
            || Instant::now().checked_add(self.retention).is_none()
        {
            return Err(Status::invalid_argument("invalid snapshot history limits"));
        }
        Ok(())
    }
}
struct Entry {
    at: Instant,
    expires: Instant,
    observed_at_ms: i64,
    view: Arc<ReplicaView>,
    watermark: u128,
}
#[derive(Default)]
struct Retention {
    entries: VecDeque<Entry>,
    bytes: usize,
    config: Option<SnapshotHistoryConfig>,
    epoch_started: Option<Instant>,
    dataset: Option<SnapshotIdentity>,
}
impl Retention {
    fn trim(&mut self, config: SnapshotHistoryConfig, watermark: u128) -> Vec<Entry> {
        let now = Instant::now();
        let mut retired = Vec::new();
        loop {
            self.bytes = self.entries.front().map_or(0, |first| {
                usize::try_from(watermark.saturating_sub(first.watermark))
                    .unwrap_or(usize::MAX)
                    .saturating_add(self.entries.len().saturating_mul(FRAME_BYTES))
            });
            if !(self.entries.len() > config.max_snapshots
                || self.bytes > config.max_bytes
                || self
                    .entries
                    .front()
                    .is_some_and(|entry| now > entry.expires))
            {
                break;
            }
            let old = self.entries.pop_front().expect("nonempty retained history");
            retired.push(old);
        }
        retired
    }
}
#[derive(Default)]
pub(crate) struct History {
    retained: Mutex<Retention>,
}
/// One pinned coherent view and the time at which its contents were observed.
pub struct SnapshotRead {
    pub reader: ReplicaReader,
    pub observed_at_ms: i64,
    pub observed_at: Instant,
}
impl ReplicaReader {
    pub fn snapshot_identity(&self) -> Result<SnapshotIdentity, Status> {
        Ok(self.view()?.identity())
    }
    /// Reserve the single capture worker. The application owns and supervises `run`.
    pub fn snapshot_history(
        &self,
        config: SnapshotHistoryConfig,
    ) -> Result<SnapshotHistoryTask, Status> {
        self.check_cancelled()?;
        config.validate()?;
        let mut retained = self
            .0
            .history
            .retained
            .lock()
            .map_err(crate::storage::failure)?;
        if retained.config.is_some() {
            return Err(Status::already_exists(
                "snapshot history is already running",
            ));
        }
        retained.config = Some(config);
        Ok(SnapshotHistoryTask {
            reader: self.clone(),
            config,
        })
    }
    /// The newest observation no newer than the requested cutoff; never falls back to live.
    /// A pinned reader also bounds selection by its own publication sequence/dataset.
    pub fn snapshot_for(&self, policy: SnapshotPolicy) -> Result<SnapshotRead, SnapshotError> {
        self.snapshot_for_at(policy, Instant::now())
    }
    pub fn snapshot_for_at(
        &self,
        policy: SnapshotPolicy,
        reference: Instant,
    ) -> Result<SnapshotRead, SnapshotError> {
        let view = self.view()?;
        match policy {
            SnapshotPolicy::Live => Ok(SnapshotRead {
                reader: self.pin(view),
                observed_at_ms: crate::now(),
                observed_at: reference,
            }),
            SnapshotPolicy::Delayed { seconds } => {
                let cutoff = reference
                    .checked_sub(Duration::from_secs(seconds.into()))
                    .ok_or_else(|| SnapshotError::WarmingUp)?;
                let retained = self
                    .0
                    .history
                    .retained
                    .lock()
                    .map_err(crate::storage::failure)?;
                let config = retained.config.ok_or(SnapshotError::Disabled)?;
                if Duration::from_secs(seconds.into()) > config.retention {
                    return Err(SnapshotError::DelayOutOfRange);
                }
                if retained
                    .dataset
                    .is_some_and(|dataset| !dataset.same_dataset(view.identity()))
                {
                    return Err(SnapshotError::WarmingUp);
                }
                let entry = retained
                    .entries
                    .iter()
                    .rev()
                    .find(|entry| {
                        entry.at <= cutoff
                            && Instant::now() <= entry.expires
                            && entry.view.identity().same_dataset(view.identity())
                            && entry.view.revisions.sequence <= view.revisions.sequence
                    })
                    .ok_or_else(|| {
                        if retained.epoch_started.is_none_or(|at| at > cutoff) {
                            SnapshotError::WarmingUp
                        } else {
                            SnapshotError::Evicted
                        }
                    })?;
                Ok(SnapshotRead {
                    reader: self.pin(entry.view.clone()),
                    observed_at_ms: entry.observed_at_ms,
                    observed_at: entry.at,
                })
            }
        }
    }
}
pub struct SnapshotHistoryTask {
    reader: ReplicaReader,
    config: SnapshotHistoryConfig,
}
impl SnapshotHistoryTask {
    fn capture(&self) -> Result<(), Status> {
        self.reader.check_cancelled()?;
        // Pin the roots under short locks. Any retention comparison runs outside them.
        let (view, at, observed_at_ms, live) = {
            let published = self
                .reader
                .0
                .published
                .read()
                .map_err(crate::storage::failure)?;
            let Some(view) = published.visible() else {
                return Ok(());
            };
            let live =
                published.active.is_none() && self.reader.status().state == crate::SyncState::Live;
            (view.clone(), Instant::now(), crate::now(), live)
        };
        let previous = self
            .reader
            .0
            .history
            .retained
            .lock()
            .map_err(crate::storage::failure)?
            .entries
            .back()
            .filter(|entry| entry.view.identity().same_dataset(view.identity()))
            .map(|entry| (entry.view.clone(), entry.watermark));
        let watermark = previous.as_ref().map_or(0, |(previous, watermark)| {
            watermark.saturating_add(previous.retained_bytes(&view, self.config.max_bytes) as u128)
        });
        let mut retired = Vec::new();
        let mut retained = self
            .reader
            .0
            .history
            .retained
            .lock()
            .map_err(crate::storage::failure)?;
        if retained
            .dataset
            .is_some_and(|dataset| !dataset.same_dataset(view.identity()))
        {
            retired.extend(retained.entries.drain(..));
            retained.bytes = 0;
            retained.epoch_started = None;
        }
        retained.dataset = Some(view.identity());
        if live {
            let entry = Entry {
                at,
                expires: at
                    .checked_add(self.config.retention)
                    .ok_or_else(|| Status::invalid_argument("snapshot retention is too large"))?,
                observed_at_ms,
                watermark,
                view,
            };
            retained.epoch_started.get_or_insert(at);
            retained.entries.push_back(entry);
        }
        retired.extend(retained.trim(self.config, watermark));
        tracing::debug!(
            snapshots = retained.entries.len(),
            accounted_bytes = retained.bytes,
            oldest_ms = retained
                .entries
                .front()
                .map(|entry| entry.at.elapsed().as_millis()),
            retired = retired.len(),
            "replica observation history captured"
        );
        drop(retained);
        // Potentially expensive root/transaction destruction stays outside the locks.
        drop(retired);
        Ok(())
    }
    pub async fn run(self, stop: CancellationToken) -> Result<(), Status> {
        let mut timer = tokio::time::interval(self.config.interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let task = Arc::new(self);
        let result = loop {
            tokio::select! { biased;
                _ = stop.cancelled() => break Ok(()),
                _ = task.reader.1.cancelled() => break Ok(()),
                _ = timer.tick() => {}
            }
            let worker = task.clone();
            let cancel = stop.clone();
            // Join every job, including on cancellation: no detached read transactions.
            let result = tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    Ok(())
                } else {
                    worker.capture()
                }
            })
            .await
            .map_err(|_| Status::internal("snapshot history worker panicked"))
            .and_then(|result| result);
            if let Err(error) = result {
                break if stop.is_cancelled() || task.reader.1.is_cancelled() {
                    Ok(())
                } else {
                    Err(error)
                };
            }
        };
        tokio::task::spawn_blocking(move || drop(task))
            .await
            .map_err(|_| Status::internal("snapshot history cleanup panicked"))?;
        result
    }
}
impl Drop for SnapshotHistoryTask {
    fn drop(&mut self) {
        let retired = self
            .reader
            .0
            .history
            .retained
            .lock()
            .map(|mut retained| std::mem::take(&mut *retained));
        drop(retired);
    }
}

#[cfg(test)]
mod tests;
