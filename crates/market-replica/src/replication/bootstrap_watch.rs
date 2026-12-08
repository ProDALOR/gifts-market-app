//! Watch intake stays independent of both journal I/O and snapshot construction.
use super::{StorageJobs, StorageValue, live_deliveries};
use crate::active_recovery::ActiveRecovery;
use crate::{SnapshotJournal, limits::*, staging::SnapshotLease};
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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tonic::Status;
pub(super) type BoxWatch = Pin<Box<dyn Stream<Item = Result<w::Batch, Status>> + Send>>;
pub(super) type BoxWatchEvents = Pin<Box<dyn Stream<Item = Result<WatchEvent, Status>> + Send>>;

pub(super) enum WatchEvent {
    Batch(w::Batch),
    CaughtUp(u64),
}
impl From<w::Batch> for WatchEvent {
    fn from(batch: w::Batch) -> Self {
        Self::Batch(batch)
    }
}
/// Keep a transient upstream disconnect inside the recovery attempt. The
/// intake only polls for the next delivery after enqueuing the previous one,
/// so this cursor always follows the accepted FIFO prefix when reconnecting.
pub(super) fn resumable_intake(
    hub: market_hub_client::HubClient,
    stream: tonic::Streaming<w::Batch>,
    cursor: String,
) -> BoxWatch {
    struct Connection {
        hub: market_hub_client::HubClient,
        stream: Option<tonic::Streaming<w::Batch>>,
        cursor: String,
        retries: u32,
    }
    const RETRIES: u32 = 3;
    let connection = Connection {
        hub,
        stream: Some(stream),
        cursor,
        retries: 0,
    };
    Box::pin(futures_util::stream::unfold(
        Some(connection),
        |connection| async move {
            let mut state = connection?;
            loop {
                let error = if let Some(stream) = &mut state.stream {
                    match stream.message().await {
                        Ok(Some(batch)) if !batch.cursor.is_empty() => {
                            if state.cursor != batch.cursor {
                                state.cursor.clone_from(&batch.cursor);
                                state.retries = 0;
                            }
                            return Some((Ok(batch), Some(state)));
                        }
                        Ok(Some(_)) => Status::data_loss("empty replication checkpoint"),
                        Ok(None) => Status::unavailable("replication Watch stream closed"),
                        Err(error) => error,
                    }
                } else {
                    state.retries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        250 * u64::from(state.retries),
                    ))
                    .await;
                    match state.hub.watch(state.cursor.clone()).await {
                        Ok(stream) => {
                            state.stream = Some(stream);
                            tracing::info!(attempt = state.retries, "replica Watch intake resumed");
                            continue;
                        }
                        Err(error) => error,
                    }
                };
                if state.retries >= RETRIES
                    || !matches!(
                        error.code(),
                        tonic::Code::Unavailable
                            | tonic::Code::DeadlineExceeded
                            | tonic::Code::ResourceExhausted
                    )
                {
                    return Some((Err(error), None));
                }
                state.stream = None;
            }
        },
    ))
}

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
    projection: mpsc::Sender<(ProjectionRequest, oneshot::Sender<()>)>,
    pub stats: Arc<IntakeStats>,
}
enum ProjectionRequest {
    Start(StorageValue<ActiveRecovery>),
    History(StorageValue<crate::storage::Snapshot>),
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
        let (project, mut projection_request) =
            mpsc::channel::<(ProjectionRequest, oneshot::Sender<()>)>(1);
        let worker = spawning.spawn(async move {
            let mut journal = StorageValue::new(journal, &jobs);
            let work = async {
                let mut pending = None;
                let mut batches = Vec::new();
                let mut projection: Option<StorageValue<ActiveRecovery>> = None;
                loop {
                    let deliveries = tokio::select! { biased;
                        _ = cancelled.cancelled() => break,
                        Some((request, ready)) = projection_request.recv() => {
                            match request {
                                ProjectionRequest::Start(active) => {
                                    projection = Some(catch_up_active(active, journal.get(), &jobs, &cancelled).await?);
                                }
                                ProjectionRequest::History(history) => {
                                    projection = Some(jobs.journal(move || {
                                        let mut active = projection.ok_or_else(|| Status::internal("missing active book projection"))?;
                                        active.get().replace_history(history.take())?;
                                        Ok(active)
                                    }).await?);
                                }
                            }
                            let _ = ready.send(());
                            batches = Vec::new();
                            continue;
                        }
                        deliveries = live_deliveries(&mut stream, &mut pending, batches) => deliveries?,
                    };
                    let writing = journal.get().clone();
                    (batches, projection) = jobs.journal(move || {
                        writing.push_many(&deliveries.batches)?;
                        if let Some(active) = projection.as_mut() {
                            let active = active.get();
                            if let Some(changed) = active.apply(&deliveries.batches)? {
                                active.publish(changed)?;
                            }
                        }
                        if let Some(error) = deliveries.disconnected { return Err(error); }
                        let mut batches = deliveries.batches;
                        batches.clear();
                        Ok((batches, projection))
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
            projection: project,
            stats,
        }
    }
    pub async fn project(&mut self, active: StorageValue<ActiveRecovery>) -> Result<(), Status> {
        self.update_projection(ProjectionRequest::Start(active))
            .await
    }
    pub async fn project_history(
        &mut self,
        history: StorageValue<crate::storage::Snapshot>,
    ) -> Result<(), Status> {
        self.update_projection(ProjectionRequest::History(history))
            .await
    }
    async fn update_projection(&mut self, request: ProjectionRequest) -> Result<(), Status> {
        let (ready, initialized) = oneshot::channel();
        self.projection
            .try_send((request, ready))
            .map_err(|_| Status::unavailable("Watch journal worker stopped"))?;
        self.healthy(async {
            initialized
                .await
                .map_err(|_| Status::unavailable("active book catch-up stopped"))
        })
        .await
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

async fn catch_up_active(
    mut active: StorageValue<ActiveRecovery>,
    journal: &SnapshotJournal,
    jobs: &StorageJobs,
    stop: &CancellationToken,
) -> Result<StorageValue<ActiveRecovery>, Status> {
    // Journal intake may buffer during this finite prefix. After attachment the
    // same writer projects each admitted delivery before replay can reclaim it.
    let end = journal.stats()?.deliveries;
    let mut position = 0;
    while position < end {
        if stop.is_cancelled() {
            return Err(Status::cancelled("active book catch-up stopped"));
        }
        let reading = journal.clone();
        let count = (end - position).min(MAX_APPLY_BATCHES as u64) as usize;
        (active, position) = jobs
            .journal(move || {
                let batches = reading.range(position, count, MAX_APPLY_BYTES)?;
                if batches.is_empty() {
                    return Err(Status::data_loss("missing active book journal prefix"));
                }
                active.get().apply(&batches)?;
                Ok((active, position + batches.len() as u64))
            })
            .await?;
    }
    jobs.journal(move || {
        active.get().publish(true)?;
        Ok(active)
    })
    .await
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
    stream: impl Stream<Item = Result<w::Batch, Status>> + Send + 'static,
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

/// Continue spooling while live application drains the journal. Once the
/// consumer reaches the committed end, the only unjournaled work is the
/// small in-flight group and the normal bounded receive queue.
pub(super) fn follow_journal(
    journal: StorageValue<SnapshotJournal>,
    position: u64,
    jobs: &StorageJobs,
    pipe: JournalWatch,
    lease: StorageValue<SnapshotLease>,
) -> BoxWatchEvents {
    struct CatchUp {
        journal: StorageValue<SnapshotJournal>,
        position: u64,
        pending: std::vec::IntoIter<w::Batch>,
        logged: std::time::Instant,
        jobs: StorageJobs,
        pipe: JournalWatch,
        lease: StorageValue<SnapshotLease>,
    }
    enum Source {
        CatchUp(Box<CatchUp>),
        Live(BoxWatchEvents),
        Failed,
    }
    let state = Source::CatchUp(Box::new(CatchUp {
        journal,
        position,
        pending: Default::default(),
        logged: std::time::Instant::now(),
        jobs: jobs.clone(),
        pipe,
        lease,
    }));
    Box::pin(futures_util::stream::unfold(state, |state| async move {
        let result = async {
            let mut state = match state {
                Source::Live(mut live) => {
                    return Ok(live.next().await.map(|item| (item, Source::Live(live))));
                }
                Source::CatchUp(state) => state,
                Source::Failed => return Ok(None),
            };
            if let Some(batch) = state.pending.next() {
                return Ok(Some((Ok(WatchEvent::Batch(batch)), Source::CatchUp(state))));
            }
            let stats = state.journal.get().stats()?;
            let end = stats.deliveries;
            if state.position < end {
                if state.logged.elapsed() >= std::time::Duration::from_secs(5) {
                    tracing::info!(
                        journaled = end,
                        replayed = state.position,
                        backlog = end - state.position,
                        retained_bytes = stats.bytes.saturating_sub(stats.discarded_bytes),
                        "replica live catch-up progress"
                    );
                    state.logged = std::time::Instant::now();
                }
                let at = state.position;
                let count = (end - at).min(MAX_APPLY_BATCHES as u64) as usize;
                let journal = state.journal.get().clone();
                let batches = state
                    .jobs
                    .journal(move || {
                        // Older deliveries are already owned by the live apply
                        // path. On failure it resumes from the durable replica.
                        journal.reclaim(at)?;
                        journal.range(at, count, MAX_APPLY_BYTES)
                    })
                    .await?;
                if batches.is_empty() {
                    return Err(Status::data_loss("missing snapshot journal tail"));
                }
                state.position += batches.len() as u64;
                state.pending = batches.into_iter();
                let batch = state.pending.next().expect("nonempty journal chunk");
                return Ok(Some((Ok(WatchEvent::Batch(batch)), Source::CatchUp(state))));
            }

            let CatchUp {
                mut journal,
                position,
                jobs,
                pipe,
                lease,
                ..
            } = *state;
            let next: BoxWatch = match pipe.handoff().await {
                Ok(stream) => Box::pin(stream),
                Err(error) => Box::pin(futures_util::stream::once(async { Err(error) })),
            };
            let end = journal.get().stats()?.deliveries;
            drop(lease);
            let tail = replay_tail(journal, position, end, &jobs, futures_util::stream::empty());
            let mut live: BoxWatchEvents = Box::pin(
                tail.map(|batch| batch.map(WatchEvent::Batch))
                    .chain(futures_util::stream::once(async move {
                        Ok(WatchEvent::CaughtUp(end))
                    }))
                    .chain(next.map(|batch| batch.map(WatchEvent::Batch))),
            );
            Ok(live.next().await.map(|item| (item, Source::Live(live))))
        }
        .await;
        match result {
            Ok(item) => item,
            Err(error) => Some((Err(phase(error, "watch.replay")), Source::Failed)),
        }
    }))
}

#[cfg(test)]
#[path = "bootstrap_watch_tests.rs"]
mod tests;
