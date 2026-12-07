//! Two process-local catalog and ask observations over shared immutable roots.
use crate::{ReplicaReader, ReplicaView};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::Status;

#[derive(Debug, Clone)]
pub enum SnapshotError {
    Disabled,
    WarmingUp,
    Evicted,
    UnsupportedDelay,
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
            Self::UnsupportedDelay => "requested delay differs from the configured delay",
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
    /// Use the shared observation of the catalog and active asks.
    Delayed { seconds: u32 },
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
}

#[derive(Debug, Clone, Copy)]
pub struct SnapshotHistoryConfig {
    pub interval: Duration,
    pub delay: Duration,
}
impl SnapshotHistoryConfig {
    pub fn new(delay: Duration) -> Self {
        Self {
            interval: Duration::from_secs(5),
            delay,
        }
    }

    fn validate(self) -> Result<(), Status> {
        let now = Instant::now();
        if self.interval.is_zero()
            || self.delay.is_zero()
            || self.delay.subsec_nanos() != 0
            || self.delay.as_secs() > u64::from(u32::MAX)
            || now.checked_add(self.delay * 2).is_none()
            || now.checked_add(self.interval).is_none()
        {
            return Err(Status::invalid_argument("invalid snapshot history timing"));
        }
        Ok(())
    }
}

struct Entry {
    at: Instant,
    observed_at_ms: i64,
    view: Arc<ReplicaView>,
}
#[derive(Default)]
struct Retention {
    latest: Option<Entry>,
    previous: Option<Entry>,
    config: Option<SnapshotHistoryConfig>,
    epoch_started: Option<Instant>,
    dataset: Option<SnapshotIdentity>,
}
impl Retention {
    fn next_capture(&self, delay: Duration) -> Option<Instant> {
        self.latest.as_ref().map(|entry| entry.at + delay)
    }

    fn reset(&mut self, dataset: SnapshotIdentity) -> (Option<Entry>, Option<Entry>) {
        self.dataset = Some(dataset);
        self.epoch_started = None;
        (self.latest.take(), self.previous.take())
    }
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
        self.observations.history.changed.subscribe()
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
            .observations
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

    /// The newest observation no newer than the requested cutoff.
    pub fn snapshot_for(&self, policy: SnapshotPolicy) -> Result<SnapshotRead, SnapshotError> {
        self.snapshot_for_at(policy, Instant::now())
    }

    /// A pinned reader also bounds selection by its publication sequence and dataset.
    pub fn snapshot_for_at(
        &self,
        policy: SnapshotPolicy,
        reference: Instant,
    ) -> Result<SnapshotRead, SnapshotError> {
        let view = self.view()?;
        let SnapshotPolicy::Delayed { seconds } = policy else {
            return Ok(SnapshotRead {
                reader: self.pin(view),
                observed_at_ms: crate::now(),
                observed_at: reference,
                refresh_after: None,
                stale: false,
            });
        };
        let retained = self
            .observations
            .history
            .retained
            .lock()
            .map_err(crate::storage::failure)?;
        let config = retained.config.ok_or(SnapshotError::Disabled)?;
        if Duration::from_secs(seconds.into()) != config.delay {
            return Err(SnapshotError::UnsupportedDelay);
        }
        let cutoff = reference
            .checked_sub(config.delay)
            .ok_or(SnapshotError::WarmingUp)?;
        let identity = view.identity();
        if retained
            .dataset
            .is_some_and(|dataset| !dataset.same_dataset(identity))
        {
            return Err(SnapshotError::WarmingUp);
        }
        let entry = [retained.latest.as_ref(), retained.previous.as_ref()]
            .into_iter()
            .flatten()
            .find(|entry| entry.at <= cutoff && entry.view.identity().not_newer_than(identity))
            .ok_or_else(|| {
                if retained.epoch_started.is_none_or(|at| at > cutoff) {
                    SnapshotError::WarmingUp
                } else {
                    SnapshotError::Evicted
                }
            })?;
        let now = Instant::now();
        let stale_at = entry.at + config.delay * 2;
        let promotion = retained.next_capture(config.delay).filter(|_| {
            retained
                .latest
                .as_ref()
                .is_some_and(|latest| latest.at > entry.at)
        });
        let next = promotion
            .into_iter()
            .chain([stale_at])
            .filter(|deadline| *deadline > now)
            .min()
            .unwrap_or(now + config.interval);
        Ok(SnapshotRead {
            reader: self.pin(entry.view.clone()),
            observed_at_ms: entry.observed_at_ms,
            observed_at: entry.at,
            refresh_after: Some(next),
            stale: reference >= stale_at,
        })
    }
}

pub struct SnapshotHistoryTask {
    reader: ReplicaReader,
    config: SnapshotHistoryConfig,
}
impl SnapshotHistoryTask {
    fn capture(&self) -> Result<(), Status> {
        self.reader.check_cancelled()?;
        let (view, at, observed_at_ms, live) =
            if let crate::ReadSource::Pinned(pinned) = &self.reader.source {
                (
                    pinned.view.clone(),
                    Instant::now(),
                    crate::now(),
                    pinned.status.state == crate::SyncState::Live,
                )
            } else {
                let published = self
                    .reader
                    .live_state()
                    .published
                    .read()
                    .map_err(crate::storage::failure)?;
                let Some(view) = published.visible() else {
                    return Ok(());
                };
                let status = self.reader.status();
                let live = if published.active.is_some() {
                    status.active_live
                } else {
                    status.state == crate::SyncState::Live
                };
                (view.clone(), Instant::now(), crate::now(), live)
            };
        let history = &self.reader.observations.history;
        let identity = view.identity();
        let mut retained = history.retained.lock().map_err(crate::storage::failure)?;
        let new_dataset = retained
            .dataset
            .is_none_or(|dataset| !dataset.same_dataset(identity));
        let reset = new_dataset.then(|| retained.reset(identity));
        let capture = live
            && retained
                .next_capture(self.config.delay)
                .is_none_or(|next| at >= next);
        let retired = if capture {
            let view = Arc::new(ReplicaView {
                state: view.state.ask_snapshot(),
                history: None,
                ..view.as_ref().clone()
            });
            let latest = retained.latest.replace(Entry {
                at,
                observed_at_ms,
                view,
            });
            retained.epoch_started.get_or_insert(at);
            std::mem::replace(&mut retained.previous, latest)
        } else {
            None
        };
        drop(retained);
        if reset.is_some() || capture {
            history.changed.send_replace(());
        }
        // A displaced root can own many old orders. Release it outside the lock.
        drop(retired);
        drop(reset);
        Ok(())
    }

    pub async fn run(self, stop: CancellationToken) -> Result<(), Status> {
        tracing::info!(config = ?self.config, "starting replica snapshot history");
        let mut timer = tokio::time::interval(self.config.interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let task = Arc::new(self);
        let result = loop {
            let maturity = task
                .reader
                .observations
                .history
                .retained
                .lock()
                .ok()
                .and_then(|retained| retained.next_capture(task.config.delay))
                .filter(|deadline| *deadline > Instant::now());
            tokio::select! { biased;
                _ = stop.cancelled() => break Ok(()),
                _ = task.reader.cancelled.cancelled() => break Ok(()),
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
                break if stop.is_cancelled() || task.reader.cancelled.is_cancelled() {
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
            .observations
            .history
            .retained
            .lock()
            .map(|mut retained| std::mem::take(&mut *retained));
        drop(retired);
    }
}

#[cfg(test)]
mod tests;
