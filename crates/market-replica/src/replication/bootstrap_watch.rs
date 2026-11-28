//! Watch intake stays independent of both journal I/O and snapshot construction.
use super::{StorageJobs, StorageValue, live_deliveries};
use crate::{SnapshotJournal, limits::*};
use futures_util::{FutureExt, Stream, StreamExt};
use market_hub_protocol::wire as w;
use prost::Message;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tonic::Status;
pub(super) type BoxWatch = Pin<Box<dyn Stream<Item = Result<w::Batch, Status>> + Send>>;
struct Queued {
    batch: w::Batch,
    _budget: OwnedSemaphorePermit,
}
#[derive(Default)]
pub(super) struct IntakeStats {
    pub received: AtomicU64,
    pub peak_bytes: AtomicU64,
}
pub(super) struct BufferedWatch {
    queue: mpsc::Receiver<Result<Queued, Status>>,
    pending: Option<w::Batch>,
    stop: CancellationToken,
    errors: watch::Sender<Option<Status>>,
    failed: watch::Receiver<Option<Status>>,
    pub stats: Arc<IntakeStats>,
}
pub(super) fn phase(mut error: Status, stage: &'static str) -> Status {
    if error.metadata().get("market-replica-phase").is_none() {
        error.metadata_mut().insert(
            "market-replica-phase",
            tonic::metadata::MetadataValue::from_static(stage),
        );
    }
    error
}
fn fail(errors: &watch::Sender<Option<Status>>, error: Status) {
    errors.send_if_modified(|state| {
        if state.is_some() {
            false
        } else {
            *state = Some(error);
            true
        }
    });
}
impl BufferedWatch {
    pub fn start<S: Stream<Item = Result<w::Batch, Status>> + Send + Unpin + 'static>(
        mut source: S,
        jobs: &StorageJobs,
    ) -> Self {
        let (send, queue) = mpsc::channel(MAX_BOOTSTRAP_QUEUE_BATCHES);
        let (errors, failed) = watch::channel(None);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let failures = errors.clone();
        let stats = Arc::new(IntakeStats::default());
        let received = stats.clone();
        let budget = Arc::new(Semaphore::new(MAX_BOOTSTRAP_QUEUE_BYTES));
        jobs.spawn(async move {
            let work = async {
                loop {
                    let batch = tokio::select! { biased;
                        _ = cancelled.cancelled() => return Ok(()),
                        batch = source.next() => batch.transpose()?.ok_or_else(|| Status::unavailable("replication Watch stream closed"))?,
                    };
                    let size = batch.encoded_len().max(1);
                    if size > MAX_APPLY_BYTES { return Err(Status::resource_exhausted("replication delivery exceeds journal budget")); }
                    let permit = tokio::select! { biased;
                        _ = cancelled.cancelled() => return Ok(()),
                        permit = budget.clone().acquire_many_owned(size as u32) => permit.map_err(|_| Status::cancelled("Watch intake stopped"))?,
                    };
                    received.peak_bytes.fetch_max((MAX_BOOTSTRAP_QUEUE_BYTES - budget.available_permits()) as u64, Ordering::Relaxed);
                    tokio::select! { biased;
                        _ = cancelled.cancelled() => return Ok(()),
                        result = send.send(Ok(Queued { batch, _budget: permit })) => result.map_err(|_| Status::cancelled("Watch consumer stopped"))?,
                    }
                    received.received.fetch_add(1, Ordering::Relaxed);
                }
            };
            let error = match std::panic::AssertUnwindSafe(work).catch_unwind().await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => error,
                Err(_) => Status::internal("Watch intake worker panicked"),
            };
            tracing::warn!(code=?error.code(), message=error.message(), reset_reason=error.metadata().get("market-reset-reason").and_then(|v|v.to_str().ok()).unwrap_or("unspecified"), phase="watch.receive", "replica bootstrap Watch failed");
            let error = phase(error, "watch.receive");
            fail(&failures, error.clone());
            let _ = tokio::select! { _ = cancelled.cancelled() => Ok(()), result = send.send(Err(error)) => result.map_err(|_| ()) };
        });
        Self {
            queue,
            pending: None,
            stop,
            errors,
            failed,
            stats,
        }
    }
    pub async fn healthy<T>(
        &mut self,
        work: impl std::future::Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        healthy(&mut self.failed, work).await
    }
}
impl Stream for BufferedWatch {
    type Item = Result<w::Batch, Status>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(batch) = self.pending.take() {
            return Poll::Ready(Some(Ok(batch)));
        }
        self.queue
            .poll_recv(cx)
            .map(|value| value.map(|value| value.map(|queued| queued.batch)))
    }
}
impl Drop for BufferedWatch {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
async fn healthy<T>(
    failed: &mut watch::Receiver<Option<Status>>,
    work: impl std::future::Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    if let Some(error) = failed.borrow().clone() {
        return Err(error);
    }
    tokio::select! { biased;
        _ = failed.changed() => Err(failed.borrow().clone().unwrap_or_else(||Status::unavailable("Watch workers stopped"))),
        result = work => result,
    }
}
pub(super) struct JournalWatch {
    worker: Option<tokio::task::JoinHandle<Result<BufferedWatch, Status>>>,
    stop: CancellationToken,
    failed: watch::Receiver<Option<Status>>,
    pub stats: Arc<IntakeStats>,
}
impl JournalWatch {
    pub fn start(mut stream: BufferedWatch, journal: SnapshotJournal, jobs: &StorageJobs) -> Self {
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let failed = stream.failed.clone();
        let failures = stream.errors.clone();
        let stats = stream.stats.clone();
        let jobs = jobs.clone();
        let spawning = jobs.clone();
        let worker = spawning.spawn(async move {
            let mut journal = StorageValue::new(journal, &jobs);
            let work = async {
                let mut pending = None;
                let mut batches = Vec::new();
                loop {
                    let deliveries = tokio::select! { biased;
                        _ = cancelled.cancelled() => break,
                        deliveries = live_deliveries(&mut stream, &mut pending, batches) => deliveries?,
                    };
                    let writing = journal.get().clone();
                    batches = jobs.journal(move || {
                        writing.push_many(&deliveries.batches)?;
                        if let Some(error) = deliveries.disconnected { return Err(error); }
                        let mut batches = deliveries.batches;
                        batches.clear();
                        Ok(batches)
                    }).await?;
                }
                stream.pending = pending;
                Ok(stream)
            };
            match std::panic::AssertUnwindSafe(work).catch_unwind().await {
                Ok(Ok(stream)) => Ok(stream),
                result => {
                    let error = match result { Ok(Err(error)) => error, _ => Status::internal("Watch journal worker panicked") };
                    tracing::warn!(code=?error.code(), message=error.message(), phase="watch.journal", "replica bootstrap journal failed");
                    let error = phase(error, "watch.journal");
                    fail(&failures, error.clone());
                    Err(error)
                }
            }
        });
        Self {
            worker: Some(worker),
            stop,
            failed,
            stats,
        }
    }
    pub async fn healthy<T>(
        &mut self,
        work: impl std::future::Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        healthy(&mut self.failed, work).await
    }
    pub async fn handoff(mut self) -> Result<BufferedWatch, Status> {
        self.stop.cancel();
        self.worker
            .take()
            .expect("journal worker")
            .await
            .map_err(|_| Status::internal("Watch journal worker stopped"))?
    }
}
impl Drop for JournalWatch {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Journal writes continue through the final snapshot fsync. Apply that finite tail
/// through ordinary live publication before consuming the still-running intake queue.
pub(super) fn replay_tail(
    journal: StorageValue<SnapshotJournal>,
    start: u64,
    end: u64,
    jobs: &StorageJobs,
    stream: BufferedWatch,
) -> BoxWatch {
    struct Tail {
        journal: StorageValue<SnapshotJournal>,
        position: u64,
        end: u64,
        pending: std::vec::IntoIter<w::Batch>,
        jobs: StorageJobs,
        failed: bool,
    }
    let tail = futures_util::stream::unfold(
        Tail {
            journal,
            position: start,
            end,
            pending: Default::default(),
            jobs: jobs.clone(),
            failed: false,
        },
        |mut state| async move {
            if state.failed {
                return None;
            }
            if state.pending.as_slice().is_empty() && state.position < state.end {
                let reading = state.journal.get().clone();
                let position = state.position;
                let count = (state.end - position).min(MAX_APPLY_BATCHES as u64) as usize;
                match state
                    .jobs
                    .journal(move || reading.range(position, count, MAX_APPLY_BYTES))
                    .await
                {
                    Ok(batches) if !batches.is_empty() => {
                        state.position += batches.len() as u64;
                        state.pending = batches.into_iter();
                    }
                    result => {
                        let error = result
                            .err()
                            .unwrap_or_else(|| Status::data_loss("missing snapshot journal tail"));
                        state.failed = true;
                        return Some((Err(phase(error, "watch.replay")), state));
                    }
                }
            }
            state.pending.next().map(|batch| (Ok(batch), state))
        },
    );
    Box::pin(tail.chain(stream))
}

#[cfg(test)]
#[path = "bootstrap_watch_tests.rs"]
mod tests;
