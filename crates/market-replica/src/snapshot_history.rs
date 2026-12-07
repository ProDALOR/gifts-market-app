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
        let pending = self
            .history
            .as_ref()
            .map_or(0, |history| history.pending.retention_watermark());
        self.state.retention_watermark().saturating_add(pending)
    }
    fn retained_bytes(&self, next: &Self, budget: usize) -> usize {
        let allocated = next
            .retention_watermark()
            .saturating_sub(self.retention_watermark());
        if allocated <= SMALL_DELTA_BYTES {
            return allocated as usize;
        }
        self.retained_root_bytes(next, budget)
    }
    fn retained_root_bytes(&self, next: &Self, budget: usize) -> usize {
        // Under churn, compare sampled roots. Ordered-map diffs skip shared subtrees;
        // only versions retained across captures count against the history budget.
        let state = self.state.retained_bytes(&next.state, budget);
        if state > budget {
            return state;
        }
        match (&self.history, &next.history) {
            (Some(previous), Some(next)) => state.saturating_add(
                previous
                    .pending
                    .retained_bytes(&next.pending, budget - state),
            ),
            _ => state,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotContents {
    /// Catalog and ranked asks. Can be sampled during execution archive repair.
    AsksAndCatalog,
    /// Catalog, active orderbooks and executions at one complete checkpoint.
    #[default]
    Full,
}

#[derive(Debug, Clone, Copy)]
pub struct SnapshotHistoryConfig {
    pub contents: SnapshotContents,
    pub interval: Duration,
    pub retention: Duration,
    pub max_snapshots: usize,
    /// Estimated additional retention from mutations/index copies, excluding shared live data.
    pub max_bytes: usize,
    /// Preserve a reference for this delay by dropping intermediate captures under pressure.
    pub protected_delay: Option<Duration>,
    /// Rotate two immutable roots for one delayed policy. Sampled history uses
    /// the retention, count and estimated byte limits instead.
    pub rotation: Option<Duration>,
}
impl Default for SnapshotHistoryConfig {
    fn default() -> Self {
        Self {
            contents: SnapshotContents::Full,
            interval: Duration::from_secs(5),
            retention: Duration::from_secs(300),
            max_snapshots: 64,
            max_bytes: 1024 * 1024 * 1024,
            protected_delay: None,
            rotation: None,
        }
    }
}
impl SnapshotHistoryConfig {
    fn validate(self) -> Result<(), Status> {
        if self.interval.is_zero()
            || self.retention < self.interval
            || self.max_snapshots == 0
            || self.max_bytes == 0
            || self
                .protected_delay
                .is_some_and(|delay| delay.is_zero() || delay > self.retention)
            || Instant::now().checked_add(self.retention).is_none()
            || self
                .rotation
                .is_some_and(|delay| delay.is_zero() || delay > self.retention)
        {
            return Err(Status::invalid_argument("invalid snapshot history limits"));
        }
        Ok(())
    }
}
#[derive(Clone)]
struct Entry {
    at: Instant,
    expires: Instant,
    observed_at_ms: i64,
    view: Arc<ReplicaView>,
    watermark: u128,
}
#[derive(Clone, Default)]
struct Retention {
    entries: VecDeque<Entry>,
    bytes: usize,
    config: Option<SnapshotHistoryConfig>,
    epoch_started: Option<Instant>,
    dataset: Option<SnapshotIdentity>,
}
impl Retention {
    fn trim(
        &mut self,
        config: SnapshotHistoryConfig,
        view: &ReplicaView,
        at: Instant,
        watermark: u128,
        captured: bool,
    ) {
        let len = self.entries.len();
        let mut bytes = 0;
        let remove = self
            .entries
            .iter()
            .enumerate()
            .position(|(index, entry)| {
                bytes = accounted_bytes(watermark.saturating_sub(entry.watermark), len - index);
                len - index <= config.max_snapshots && bytes <= config.max_bytes
            })
            .unwrap_or(len);
        if remove == 0 {
            self.bytes = bytes;
            return;
        }
        if let Some(cutoff) = config
            .protected_delay
            .and_then(|delay| at.checked_sub(delay))
        {
            // Keep a warming seed when every capture is still younger than the cutoff.
            let anchor = self
                .entries
                .iter()
                .rposition(|entry| entry.at <= cutoff)
                .unwrap_or(0);
            if anchor < remove {
                // Keep the fast paths. If both fail, root sharing may still
                // allow an intermediate frame to survive a burst. Search the
                // bounded retained window before discarding the delayed history.
                if self.compact(config, anchor, view, captured, true)
                    || (anchor > 0 && self.compact(config, 0, view, captured, anchor > 1))
                {
                    return;
                }
                // Each candidate's immediate successor has already failed
                // alone. A pair has even less room for that successor's delta.
                for candidate in (1..anchor).rev() {
                    if self.compact(config, candidate, view, captured, false) {
                        return;
                    }
                }
                // No usable reference fits now. Keep the oldest affordable
                // capture that can still age into a reference, even when the
                // normal trim would discard it with the older frames.
                for candidate in anchor + 1..remove {
                    if self.compact(config, candidate, view, captured, false) {
                        return;
                    }
                }
            }
        }
        self.entries.drain(..remove);
        self.bytes = if remove == len { 0 } else { bytes };
    }

    fn compact(
        &mut self,
        config: SnapshotHistoryConfig,
        anchor: usize,
        view: &ReplicaView,
        captured: bool,
        consider_successor: bool,
    ) -> bool {
        let mut first = self.entries[anchor].clone();
        let latest = self.entries.len() - 1;
        let successor = anchor + 1;
        let pair = self
            .entries
            .get(successor)
            .filter(|_| consider_successor && config.max_snapshots >= 2)
            .and_then(|second| {
                let between = second.watermark - first.watermark;
                // Small transitions used a conservative allocation estimate.
                // Rebase it before rejecting the successor under pressure.
                let between = if between <= SMALL_DELTA_BYTES {
                    first
                        .view
                        .retained_root_bytes(&second.view, config.max_bytes)
                        as u128
                } else {
                    between
                };
                let remaining = config.max_bytes.checked_sub(accounted_bytes(between, 2))?;
                let tail = if successor == latest && captured {
                    0
                } else {
                    second.view.retained_root_bytes(view, remaining) as u128
                };
                (tail <= remaining as u128).then_some((second, between, between + tail))
            });
        let (second, delta) = match pair {
            Some((second, between, delta)) => {
                let mut second = second.clone();
                second.watermark = between;
                (Some(second), delta)
            }
            None => {
                let delta = first.view.retained_root_bytes(view, config.max_bytes) as u128;
                if accounted_bytes(delta, 1) > config.max_bytes {
                    return false;
                }
                (None, delta)
            }
        };
        first.watermark = 0;
        let mut entries = VecDeque::from([first]);
        let kept_latest = if let Some(second) = second {
            entries.push_back(second);
            successor == latest
        } else {
            anchor == latest
        };
        if captured
            && !kept_latest
            && entries.len() < config.max_snapshots
            && accounted_bytes(delta, entries.len() + 1) <= config.max_bytes
        {
            let mut current = self.entries[latest].clone();
            current.watermark = delta;
            entries.push_back(current);
        }
        self.bytes = accounted_bytes(delta, entries.len());
        self.entries = entries;
        true
    }
}
fn accounted_bytes(delta: u128, entries: usize) -> usize {
    usize::try_from(delta)
        .unwrap_or(usize::MAX)
        .saturating_add(entries.saturating_mul(FRAME_BYTES))
}
#[derive(Default)]
pub(crate) struct History {
    retained: Mutex<Retention>,
    changed: tokio::sync::watch::Sender<()>,
}
/// One pinned coherent view and the time at which its contents were observed.
#[derive(Clone)]
pub struct SnapshotRead {
    pub reader: ReplicaReader,
    pub observed_at_ms: i64,
    pub observed_at: Instant,
    /// The next expected rotation, including a retry deadline if overdue.
    pub refresh_after: Option<Instant>,
    pub stale: bool,
}
impl ReplicaReader {
    pub fn snapshot_updates(&self) -> tokio::sync::watch::Receiver<()> {
        self.0.history.changed.subscribe()
    }
    pub fn rotates_snapshots(&self) -> bool {
        self.snapshot_rotation().is_some()
    }
    pub fn snapshot_rotation(&self) -> Option<Duration> {
        self.0.history.retained.lock().ok()?.config?.rotation
    }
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
                refresh_after: None,
                stale: false,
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
                            && (config.rotation.is_some() || Instant::now() <= entry.expires)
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
                let rotation = config
                    .rotation
                    .filter(|delay| *delay == Duration::from_secs(seconds.into()));
                let now = Instant::now();
                let stale_at = rotation.map(|delay| entry.at + delay + delay);
                let next = rotation.map(|delay| {
                    let promotion = retained
                        .entries
                        .back()
                        .filter(|pending| pending.at > entry.at)
                        .map(|pending| pending.at + delay);
                    stale_at
                        .into_iter()
                        .chain(promotion)
                        .filter(|deadline| *deadline > now)
                        .min()
                        .unwrap_or(now + config.interval)
                });
                Ok(SnapshotRead {
                    reader: self.pin(entry.view.clone()),
                    observed_at_ms: entry.observed_at_ms,
                    observed_at: entry.at,
                    refresh_after: next,
                    stale: stale_at.is_some_and(|deadline| reference >= deadline),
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
            let status = self.reader.status();
            let live = if published.active.is_some() {
                self.config.contents == SnapshotContents::AsksAndCatalog && status.active_live
            } else {
                status.state == crate::SyncState::Live
            };
            (view.clone(), Instant::now(), crate::now(), live)
        };
        let view = match self.config.contents {
            SnapshotContents::AsksAndCatalog => Arc::new(ReplicaView {
                state: view.state.ask_snapshot(),
                history: None,
                ..view.as_ref().clone()
            }),
            SnapshotContents::Full => view,
        };
        // One capture worker owns updates. Readers can keep using the old
        // window while this worker prunes it or compares older roots.
        let history = &self.reader.0.history.retained;
        let mut retained = history.lock().map_err(crate::storage::failure)?.clone();
        if retained
            .dataset
            .is_some_and(|dataset| !dataset.same_dataset(view.identity()))
        {
            retained.entries.clear();
            retained.epoch_started = None;
        }
        retained.dataset = Some(view.identity());
        if let Some(delay) = self.config.rotation {
            if live
                && retained
                    .entries
                    .back()
                    .is_none_or(|pending| at >= pending.at + delay)
            {
                if retained.entries.len() == 2 {
                    retained.entries.pop_front();
                }
                retained.epoch_started.get_or_insert(at);
                retained.entries.push_back(Entry {
                    at,
                    expires: at + self.config.retention,
                    observed_at_ms,
                    view,
                    watermark: 0,
                });
            }
            let mut current = history.lock().map_err(crate::storage::failure)?;
            let changed = current.entries.front().map(|entry| entry.at)
                != retained.entries.front().map(|entry| entry.at)
                || current.entries.back().map(|entry| entry.at)
                    != retained.entries.back().map(|entry| entry.at);
            let retired = std::mem::replace(&mut *current, retained);
            drop(current);
            if changed {
                self.reader.0.history.changed.send_replace(());
            }
            drop(retired);
            return Ok(());
        }
        let cutoff = self
            .config
            .protected_delay
            .and_then(|delay| at.checked_sub(delay));
        let had_reference = cutoff
            .zip(retained.entries.front())
            .is_some_and(|(cutoff, entry)| entry.at <= cutoff);
        let previous_captures = retained.entries.len();
        retained.entries.retain(|entry| at <= entry.expires);
        let expired_captures = previous_captures - retained.entries.len();
        let reference_survived_expiry = cutoff
            .zip(retained.entries.front())
            .is_some_and(|(cutoff, entry)| entry.at <= cutoff);
        let watermark = retained.entries.back().map_or(0, |previous| {
            previous
                .watermark
                .saturating_add(previous.view.retained_bytes(&view, self.config.max_bytes) as u128)
        });
        if live {
            let entry = Entry {
                at,
                expires: at
                    .checked_add(self.config.retention)
                    .ok_or_else(|| Status::invalid_argument("snapshot retention is too large"))?,
                observed_at_ms,
                watermark,
                view: view.clone(),
            };
            retained.epoch_started.get_or_insert(at);
            retained.entries.push_back(entry);
        }
        retained.trim(self.config, &view, at, watermark, live);
        if had_reference
            && !cutoff
                .zip(retained.entries.front())
                .is_some_and(|(cutoff, entry)| entry.at <= cutoff)
        {
            let reason = if reference_survived_expiry {
                "retention_limit"
            } else {
                "expired"
            };
            tracing::warn!(
                reason,
                capturing = live,
                previous_captures,
                expired_captures,
                retained_captures = retained.entries.len(),
                accounted_bytes = retained.bytes,
                max_bytes = self.config.max_bytes,
                max_snapshots = self.config.max_snapshots,
                next_eligible_ms = cutoff.zip(retained.entries.front()).map(|(cutoff, entry)| {
                    entry.at.saturating_duration_since(cutoff).as_millis()
                }),
                "replica lost its delayed valuation reference"
            );
        }
        tracing::debug!(
            snapshots = retained.entries.len(),
            accounted_bytes = retained.bytes,
            oldest_ms = retained
                .entries
                .front()
                .map(|entry| entry.at.elapsed().as_millis()),
            "replica observation history captured"
        );
        let retired = {
            let mut current = history.lock().map_err(crate::storage::failure)?;
            std::mem::replace(&mut *current, retained)
        };
        // Potentially expensive root/transaction destruction stays outside the locks.
        drop(retired);
        Ok(())
    }
    pub async fn run(self, stop: CancellationToken) -> Result<(), Status> {
        tracing::info!(config = ?self.config, "starting replica snapshot history");
        let mut timer = tokio::time::interval(self.config.interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let task = Arc::new(self);
        let result = loop {
            let maturity = task.config.rotation.and_then(|delay| {
                task.reader
                    .0
                    .history
                    .retained
                    .lock()
                    .ok()
                    .and_then(|retained| retained.entries.back().map(|entry| entry.at + delay))
                    .filter(|deadline| *deadline > Instant::now())
            });
            tokio::select! { biased;
                _ = stop.cancelled() => break Ok(()),
                _ = task.reader.1.cancelled() => break Ok(()),
                _ = timer.tick() => {}
                _ = async {
                    match maturity {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {}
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
mod benchmark;
#[cfg(test)]
mod tests;
