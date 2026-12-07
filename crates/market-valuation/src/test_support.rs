//! Cross-service fixtures verify shared admission and shutdown with the data actors.
use crate::ValuationSource;
use market_replica::ReplicaReader;
use tonic::Status;
#[path = "../../market-replica/tests/support/history.rs"]
pub(crate) mod history;
pub struct MarketDataService {
    pub reader: ValuationSource,
    pub handle: market_actors::MarketDataHandle,
    pub task: TestTask,
    arbiter: actix::ArbiterHandle,
}
impl MarketDataService {
    pub async fn start(
        reader: ReplicaReader,
        queries: usize,
        subscriptions: usize,
    ) -> Result<Self, Status> {
        let history = history::History::start(
            reader.clone(),
            market_replica::SnapshotHistoryConfig {
                rotation: None,
                ..crate::required_snapshot_history().expect("delayed valuation configured")
            },
        )
        .await;
        let reads = market_replica::ReadRuntime::new(
            reader,
            queries,
            tokio_util::sync::CancellationToken::new(),
        )?;
        let data = market_actors::MarketDataService::start(reads.handle(), subscriptions).await?;
        Ok(Self {
            arbiter: data.arbiter(),
            reader: ValuationSource::new(reads.handle()),
            handle: data.handle,
            task: TestTask {
                data: data.task,
                reads,
                history,
            },
        })
    }
    pub fn arbiter(&self) -> actix::ArbiterHandle {
        self.arbiter.clone()
    }
}

pub struct TestTask {
    data: market_actors::MarketDataTask,
    reads: market_replica::ReadRuntime,
    history: history::History,
}
impl TestTask {
    pub async fn run(self, stop: tokio_util::sync::CancellationToken) -> Result<(), Status> {
        let result = self.data.run(stop).await;
        self.history.stop().await;
        self.reads.shutdown().await;
        result
    }
}

/// Advance only the test runtime's monotonic valuation clock, then resume it so
/// bounded waits still allow the actor and blocking executor to make progress.
pub async fn refresh_interval() {
    history::refresh().await;
}
