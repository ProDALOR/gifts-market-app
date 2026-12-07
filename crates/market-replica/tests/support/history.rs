//! Run the production capture worker with a fast-forwarded monotonic test clock.
use market_replica::{ReplicaReader, SnapshotHistoryConfig, SyncState};
use std::{
    cell::RefCell,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

thread_local! { static ACTIVE: RefCell<Vec<Weak<Owner>>> = const { RefCell::new(Vec::new()) }; }
struct Owner {
    reader: ReplicaReader,
    config: SnapshotHistoryConfig,
    stop: CancellationToken,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
pub struct History {
    owner: Arc<Owner>,
    job: Option<tokio::task::JoinHandle<Result<(), String>>>,
}
impl History {
    pub async fn start(reader: ReplicaReader, config: SnapshotHistoryConfig) -> Self {
        let stop = CancellationToken::new();
        let task = reader.snapshot_history(config).unwrap();
        let mut updates = reader.snapshot_updates();
        let owner = Arc::new(Owner {
            reader,
            config,
            stop: stop.clone(),
        });
        let job =
            tokio::spawn(async move { task.run(stop).await.map_err(|error| error.to_string()) });
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            active.retain(|owner| owner.strong_count() > 0);
            active.push(Arc::downgrade(&owner));
        });
        let history = Self {
            owner,
            job: Some(job),
        };
        if history.owner.reader.status().state == SyncState::Live {
            capture(&mut updates).await;
            advance(config.delay).await;
            capture(&mut updates).await;
        }
        history
    }
    pub async fn stop(mut self) {
        self.owner.stop.cancel();
        self.job.take().unwrap().await.unwrap().unwrap();
    }
    #[allow(dead_code)] // Used by the delayed valuation benchmark.
    pub async fn capture_after(&self, interval: Duration) {
        let mut updates = self.owner.reader.snapshot_updates();
        advance(interval).await;
        capture(&mut updates).await;
    }
}
impl Drop for History {
    fn drop(&mut self) {
        self.owner.stop.cancel();
    }
}
async fn capture(updates: &mut tokio::sync::watch::Receiver<()>) {
    tokio::time::timeout(Duration::from_secs(3), updates.changed())
        .await
        .expect("history capture made progress")
        .unwrap();
}
pub async fn advance(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}
#[allow(dead_code)] // Some consumers only need initial history.
pub async fn refresh() {
    let owners = ACTIVE.with(|active| {
        active
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|owner| owner.reader.status().state == SyncState::Live)
            .collect::<Vec<_>>()
    });
    let mut updates = Vec::with_capacity(owners.len());
    let mut delay = Duration::ZERO;
    for owner in owners {
        delay = delay.max(owner.config.delay);
        updates.push(owner.reader.snapshot_updates());
    }
    if updates.is_empty() {
        advance(Duration::from_secs(60)).await;
        return;
    }
    advance(delay).await;
    for receiver in &mut updates {
        capture(receiver).await;
    }
    advance(delay).await;
}
