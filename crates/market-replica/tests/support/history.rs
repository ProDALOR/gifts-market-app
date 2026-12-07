//! Shared temporal fixtures: exercise the real capture worker without real minute-long sleeps.
use market_replica::{ReplicaReader, SnapshotHistoryConfig, SnapshotPolicy, SyncState};
use std::{
    cell::RefCell,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

thread_local! { static ACTIVE: RefCell<Vec<Weak<Owner>>> = const { RefCell::new(Vec::new()) }; }
struct Owner {
    reader: ReplicaReader,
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
        let owner = Arc::new(Owner {
            reader,
            stop: stop.clone(),
        });
        let since = Instant::now();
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
            captured_since(&history.owner, since).await;
            if let Some(delay) = config.rotation {
                let first = history
                    .owner
                    .reader
                    .snapshot_for(SnapshotPolicy::Delayed { seconds: 0 })
                    .unwrap()
                    .observed_at;
                advance((first + delay).saturating_duration_since(Instant::now())).await;
                captured_since(&history.owner, first + delay).await;
            } else {
                advance(Duration::from_secs(60)).await;
            }
        }
        history
    }
    pub async fn stop(mut self) {
        self.owner.stop.cancel();
        self.job.take().unwrap().await.unwrap().unwrap();
    }
    #[allow(dead_code)] // Used by the delayed valuation benchmark.
    pub async fn capture_after(&self, interval: Duration) {
        let since = Instant::now();
        advance(interval).await;
        captured_since(&self.owner, since).await;
    }
}
impl Drop for History {
    fn drop(&mut self) {
        self.owner.stop.cancel();
    }
}
async fn captured_since(owner: &Owner, since: Instant) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if owner.reader.status().state != SyncState::Live {
                return;
            }
            if owner
                .reader
                .snapshot_for(SnapshotPolicy::Delayed { seconds: 0 })
                .is_ok_and(|read| {
                    read.observed_at >= since
                        && read.reader.snapshot_identity().unwrap()
                            == owner.reader.snapshot_identity().unwrap()
                })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("history capture made progress");
}
pub async fn advance(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}
#[allow(dead_code)] // Some consumers only need initial history, not subsequent fixture updates.
pub async fn refresh() {
    let owners = ACTIVE.with(|active| {
        active
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>()
    });
    if !owners.is_empty() {
        let since = Instant::now() + Duration::from_secs(5);
        advance(Duration::from_secs(5)).await;
        for owner in &owners {
            captured_since(owner, since).await;
        }
    }
    advance(Duration::from_secs(60)).await;
}
