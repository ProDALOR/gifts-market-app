//! Process-local temporal views. Persistent roots and database read transactions are shared.
use crate::{ReplicaReader, ReplicaView};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::Status;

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
    pub fn same_dataset(self, other: Self) -> bool {
        self.instance == other.instance && self.dataset == other.dataset
    }
}
impl ReplicaView {
    fn identity(&self) -> SnapshotIdentity {
        SnapshotIdentity {
            instance: self.revisions.instance,
            dataset: self.revisions.dataset,
            sequence: self.revisions.sequence,
        }
    }
    fn history_weight(&self) -> usize {
        // Charge the complete logical payload of each view, even when roots are shared.
        // Database pages stay on disk; pending executions are included in this charge.
        self.state
            .history_weight()
            .saturating_add(self.history.pending.history_weight())
            .saturating_add(4096)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SnapshotHistoryConfig {
    pub interval: Duration,
    pub retention: Duration,
    pub max_snapshots: usize,
    /// Conservative accounted payload/index allowance, not a process RSS limit.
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
    weight: usize,
}
#[derive(Default)]
struct Retention {
    entries: VecDeque<Entry>,
    bytes: usize,
}
impl Retention {
    fn trim(&mut self, config: SnapshotHistoryConfig) -> Vec<Entry> {
        let now = Instant::now();
        let mut retired = Vec::new();
        while self.entries.len() > config.max_snapshots
            || self.bytes > config.max_bytes
            || self
                .entries
                .front()
                .is_some_and(|entry| now > entry.expires)
        {
            let old = self.entries.pop_front().expect("nonempty retained history");
            self.bytes -= old.weight;
            retired.push(old);
        }
        retired
    }
}
#[derive(Default)]
pub(crate) struct History {
    running: AtomicBool,
    retained: Mutex<Retention>,
}
/// One pinned coherent view and the time at which its contents were observed.
pub struct SnapshotRead {
    pub reader: ReplicaReader,
    pub observed_at_ms: i64,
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
        self.0
            .history
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Status::already_exists("snapshot history is already running"))?;
        Ok(SnapshotHistoryTask {
            reader: self.clone(),
            config,
        })
    }
    /// The newest observation no newer than the requested cutoff; never falls back to live.
    /// A pinned reader also bounds selection by its own publication sequence/dataset.
    pub fn snapshot_for(&self, policy: SnapshotPolicy) -> Result<SnapshotRead, Status> {
        let view = self.view()?;
        match policy {
            SnapshotPolicy::Live => Ok(SnapshotRead {
                reader: self.pin(view),
                observed_at_ms: crate::now(),
            }),
            SnapshotPolicy::Delayed { seconds } => {
                let cutoff = Instant::now()
                    .checked_sub(Duration::from_secs(seconds.into()))
                    .ok_or_else(|| {
                        Status::unavailable("delayed snapshot history is not available yet")
                    })?;
                let retained = self
                    .0
                    .history
                    .retained
                    .lock()
                    .map_err(crate::storage::failure)?;
                let entry = retained.entries.iter().rev().find(|entry| {
                    entry.at <= cutoff && Instant::now() <= entry.expires && entry.view.identity().same_dataset(view.identity())
                        && entry.view.revisions.sequence <= view.revisions.sequence
                }).ok_or_else(|| Status::unavailable("delayed snapshot history is not available yet or exceeds retention limits"))?;
                Ok(SnapshotRead {
                    reader: self.pin(entry.view.clone()),
                    observed_at_ms: entry.observed_at_ms,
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
        // Admit an Arc and evict under short locks; no scans, writes or tree copies.
        let published = self
            .reader
            .0
            .published
            .read()
            .map_err(crate::storage::failure)?;
        let Some(view) = published.as_ref() else {
            return Ok(());
        };
        let mut retired = Vec::new();
        let mut retained = self
            .reader
            .0
            .history
            .retained
            .lock()
            .map_err(crate::storage::failure)?;
        if retained
            .entries
            .back()
            .is_some_and(|old| !old.view.identity().same_dataset(view.identity()))
        {
            retired.extend(retained.entries.drain(..));
            retained.bytes = 0;
        }
        if self.reader.status().state == crate::SyncState::Live {
            let at = Instant::now();
            let entry = Entry {
                at,
                expires: at
                    .checked_add(self.config.retention)
                    .ok_or_else(|| Status::invalid_argument("snapshot retention is too large"))?,
                observed_at_ms: crate::now(),
                weight: view.history_weight(),
                view: view.clone(),
            };
            retained.bytes = retained.bytes.saturating_add(entry.weight);
            retained.entries.push_back(entry);
        }
        retired.extend(retained.trim(self.config));
        tracing::debug!(
            snapshots = retained.entries.len(),
            accounted_bytes = retained.bytes,
            retired = retired.len(),
            "replica observation history captured"
        );
        drop(retained);
        drop(published);
        // Potentially expensive root/transaction destruction stays outside both locks.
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
        self.reader
            .0
            .history
            .running
            .store(false, Ordering::Release);
        drop(retired);
    }
}

#[cfg(test)]
mod tests;
