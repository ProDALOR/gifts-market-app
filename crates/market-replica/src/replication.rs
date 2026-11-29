//! Snapshot bootstrap, Watch recovery and staged-storage draining.
use crate::{ReplicaWriter, SyncState};
use futures_util::{FutureExt, Stream, StreamExt};
use market_hub_client::HubClient;
use market_hub_protocol::wire as w;
use prost::Message;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tonic::Status;
mod bootstrap_watch;
mod repair;
mod snapshot;
use bootstrap_watch::{
    BoxWatch, BufferedWatch, IntakeStats, JournalWatch, follow_journal, phase, resumable_intake,
};
pub(crate) mod storage_jobs;
use repair::RepairPlan;
use snapshot::{SnapshotBatch, SnapshotPages, SnapshotStats};
use storage_jobs::{StorageJobs, StorageValue};

/// The single upstream worker with permission to submit replica mutations.
pub struct ReplicationWorker {
    pub(crate) writer: Arc<Mutex<ReplicaWriter>>,
}
impl ReplicationWorker {
    async fn mutate<T: Send + 'static>(
        &self,
        jobs: &StorageJobs,
        work: impl FnOnce(&mut ReplicaWriter) -> Result<T, Status> + Send + 'static,
    ) -> Result<T, Status> {
        let writer = self.writer.clone();
        jobs.run(move || {
            let mut writer = writer
                .lock()
                .map_err(|_| Status::unavailable("Replica writer lock poisoned"))?;
            work(&mut writer)
        })
        .await
    }

    pub async fn run(self, hub: HubClient, stop: CancellationToken) -> Result<(), Status> {
        let jobs = StorageJobs::new()?;
        let result = std::panic::AssertUnwindSafe(async {
            let work = run_replication(&self, hub, jobs.clone());
            // A queued storage maintenance job must not suspend snapshot prefetch
            // or Watch journaling while a batch owns the serial storage worker.
            let maintenance = async {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return Ok::<(), Status>(()),
                        _ = interval.tick() => {},
                    }
                    self.mutate(&jobs, |writer| {
                        writer.poll_persistence()?;
                        writer.expire_views();
                        Ok(())
                    })
                    .await?;
                }
            };
            tokio::select! { biased;
                _ = stop.cancelled() => Ok(()),
                result = work => result,
                result = maintenance => result,
            }
        })
        .catch_unwind()
        .await;
        let flushed = self
            .mutate(&jobs, |writer| writer.finish_persistence())
            .await;
        jobs.shutdown().await;
        self.writer
            .lock()
            .map_err(|_| Status::unavailable("Replica writer lock poisoned"))?
            .mark(SyncState::Stale);
        match result {
            Ok(result) => result.and(flushed),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

struct BootstrapProgress {
    started: Instant,
    logged: Instant,
    pages: u64,
    rows: u64,
    download: Duration,
    staging: Duration,
    replay: Duration,
    batches: u64,
    worker_wait: Duration,
    build: crate::staging::BuildTimings,
    snapshot: SnapshotStats,
    journal_stats: crate::staging::JournalStats,
    received: u64,
    queue_peak_bytes: u64,
    phase: &'static str,
}
impl BootstrapProgress {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            logged: Instant::now(),
            pages: 0,
            rows: 0,
            download: Duration::ZERO,
            staging: Duration::ZERO,
            replay: Duration::ZERO,
            batches: 0,
            worker_wait: Duration::ZERO,
            build: Default::default(),
            snapshot: Default::default(),
            journal_stats: Default::default(),
            received: 0,
            queue_peak_bytes: 0,
            phase: "snapshot.setup",
        }
    }
    fn observe_watch(
        &mut self,
        journal: &crate::SnapshotJournal,
        intake: &IntakeStats,
    ) -> Result<(), Status> {
        use std::sync::atomic::Ordering;
        self.journal_stats = journal.stats()?;
        self.received = intake.received.load(Ordering::Relaxed);
        self.queue_peak_bytes = intake.peak_bytes.load(Ordering::Relaxed);
        Ok(())
    }
    fn log(&mut self, queued: u64, replayed: u64) {
        if self.logged.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                pages = self.pages,
                rows = self.rows,
                catalog_rows = self.snapshot.catalog,
                feed_rows = self.snapshot.feeds,
                ask_rows = self.snapshot.asks,
                bid_rows = self.snapshot.bids,
                execution_rows = self.snapshot.executions,
                snapshot_bytes = self.snapshot.bytes,
                rows_per_second =
                    self.rows as f64 / self.started.elapsed().as_secs_f64().max(0.001),
                phase = self.phase,
                watch_received = self.received,
                watch_queue_peak_bytes = self.queue_peak_bytes,
                journal_transactions = self.journal_stats.transactions,
                journal_bytes = self.journal_stats.bytes,
                journal_changes = self.journal_stats.changes,
                snapshot_batches = self.batches,
                build_state_ms = self.build.state.as_millis(),
                build_db_wait_ms = self.build.db_wait.as_millis(),
                build_db_write_ms = self.build.db_write.as_millis(),
                build_db_commit_ms = self.build.db_commit.as_millis(),
                history_payload_ms = self.build.history_payload.as_millis(),
                history_indexes_ms = self.build.history_indexes.as_millis(),
                queued,
                replayed,
                backlog = queued.saturating_sub(replayed),
                elapsed_ms = self.started.elapsed().as_millis(),
                "replica snapshot bootstrap progress"
            );
            self.logged = Instant::now();
        }
    }
}
async fn bootstrap(
    replication: &ReplicationWorker,
    hub: &HubClient,
    jobs: &StorageJobs,
    recovery: &mut Recovery,
) -> Result<BoxWatch, Status> {
    let mut progress = BootstrapProgress::new();
    let result = bootstrap_inner(replication, hub, jobs, recovery, &mut progress).await;
    if let Err(error) = &result {
        tracing::warn!(phase=error.metadata().get("market-replica-phase").and_then(|v|v.to_str().ok()).unwrap_or(progress.phase), reset_reason=error.metadata().get("market-reset-reason").and_then(|v|v.to_str().ok()).unwrap_or("unspecified"), code=?error.code(), message=error.message(), pages=progress.pages, rows=progress.rows, received=progress.received, queued=progress.journal_stats.deliveries, journal_bytes=progress.journal_stats.bytes, history_indexes_ms=progress.build.history_indexes.as_millis(), elapsed_ms=progress.started.elapsed().as_millis(), "replica snapshot bootstrap failed");
    }
    result
}
async fn bootstrap_inner(
    replication: &ReplicationWorker,
    hub: &HubClient,
    jobs: &StorageJobs,
    recovery: &mut Recovery,
    progress: &mut BootstrapProgress,
) -> Result<BoxWatch, Status> {
    let (prepared, saved) = replication
        .mutate(jobs, |writer| {
            if matches!(writer.publication, crate::PublicationState::Prepared { .. }) {
                return writer.resume_cursor().map(|cursor| (Some(cursor), true));
            }
            if matches!(writer.publication, crate::PublicationState::Uncertain) {
                writer.resume_cursor()?;
            }
            writer.mark(SyncState::Syncing);
            Ok((None, !writer.cursor()?.is_empty()))
        })
        .await?;
    if let Some(cursor) = prepared {
        // Publication has completed. A transient Watch setup failure must
        // resume this checkpoint rather than download another full snapshot.
        *recovery = Recovery::Resume;
        return hub
            .watch(cursor)
            .await
            .map(|stream| Box::pin(stream) as BoxWatch)
            .map_err(|e| phase(e, "watch.setup"));
    }
    tracing::info!("replica snapshot bootstrap started");
    let started = Instant::now();
    let session = hub
        .open_snapshot_session()
        .await
        .map_err(|e| phase(e, "snapshot.setup"))?;
    let (baseline, paged) = if let Some(session) = &session {
        (session.cursor().to_owned(), None)
    } else {
        let mut source = hub.paged_snapshot();
        let first = snapshot_first(&mut source).await?;
        (first.cursor.clone(), Some((source, first)))
    };
    if baseline.is_empty() {
        return Err(Status::data_loss("missing snapshot checkpoint"));
    }
    let changes = hub
        .watch(baseline.clone())
        .await
        .map_err(|e| phase(e, "watch.setup"))?;
    let mut changes = BufferedWatch::start(
        resumable_intake(hub.clone(), changes, baseline.clone()),
        jobs,
    );
    let builder_jobs = jobs.clone();
    let mut builder = changes
        .healthy(replication.mutate(jobs, move |writer| {
            writer
                .begin_snapshot()
                .map(|builder| StorageValue::new(builder, &builder_jobs))
        }))
        .await?;
    let mut journal = StorageValue::new(builder.get().journal(), jobs);
    let mut changes = JournalWatch::start(changes, journal.get().clone(), jobs);
    progress.phase = "snapshot.manifest";
    let (source, first, repair) = match session {
        Some(session) => {
            let verifying = Instant::now();
            let repair = if saved {
                changes
                    .healthy(plan_repair(replication, jobs, &session))
                    .await?
            } else {
                None
            };
            if let Some(repair) = &repair {
                tracing::info!(
                    history_rows_reused = repair.reused,
                    history_rows_to_fetch = repair.read_rows,
                    history_days_to_fetch = repair.incoming.len(),
                    manifest_ms = verifying.elapsed().as_millis(),
                    "replica history repair planned"
                );
            }
            let (source, first) = changes
                .healthy(async {
                    let mut source = session.read(repair.as_ref().map(RepairPlan::days)).await?;
                    let first = snapshot_first(&mut source).await?;
                    Ok((source, first))
                })
                .await?;
            (source, first, repair)
        }
        None => {
            let (source, first) = paged.expect("paged snapshot");
            (source, first, None)
        }
    };
    if first.cursor != baseline {
        return Err(Status::data_loss("snapshot checkpoint changed"));
    }
    let download = started.elapsed();
    tracing::info!(
        transport = source.transport(),
        "replica snapshot transport selected"
    );
    progress.download += download;
    progress.phase = "snapshot.download";
    let mut pages = SnapshotPages::new(source, baseline.clone());
    let mut next = SnapshotBatch::first(first)?;
    let mut repair_bytes = 0u64;
    loop {
        let row_count = next.rows as u64;
        let stats = next.stats;
        if let Some(plan) = &repair {
            repair_bytes += next.execution_bytes();
            if progress.snapshot.executions + stats.executions > plan.read_rows
                || repair_bytes > plan.read_bytes
            {
                return Err(Status::data_loss(
                    "execution repair exceeds declared manifest size",
                ));
            }
        }
        let page_count = next.pages.len() as u64;
        let queued_at = Instant::now();
        let stage = jobs.run(move || {
            let wait = queued_at.elapsed();
            let start = Instant::now();
            let rows = next.into_changes();
            builder
                .get()
                .append(&rows)
                .map_err(|e| phase(e, "snapshot.stage"))?;
            drop(rows);
            Ok((builder, start.elapsed(), wait))
        });
        // One bounded batch downloads while another stages; tokens remain sequential.
        let ((prepared, staging, wait), fetched) = changes
            .healthy(async {
                tokio::try_join!(stage, async {
                    pages
                        .next_batch()
                        .await
                        .map_err(|e| phase(e, "snapshot.read"))
                })
            })
            .await?;
        builder = prepared;
        progress.pages += page_count;
        progress.rows += row_count;
        progress.snapshot.add(stats);
        progress.observe_watch(journal.get(), &changes.stats)?;
        progress.batches += 1;
        progress.staging += staging;
        progress.worker_wait += wait;
        progress.download = download + pages.download;
        progress.build = builder.get().timings();
        progress.log(progress.journal_stats.deliveries, 0);
        match fetched {
            Some(batch) => next = batch,
            None => break,
        }
    }
    tracing::info!(
        pages = progress.pages,
        rows = progress.rows,
        catalog_rows = progress.snapshot.catalog,
        feed_rows = progress.snapshot.feeds,
        ask_rows = progress.snapshot.asks,
        bid_rows = progress.snapshot.bids,
        execution_rows = progress.snapshot.executions,
        snapshot_bytes = progress.snapshot.bytes,
        journal_transactions = progress.journal_stats.transactions,
        journal_bytes = progress.journal_stats.bytes,
        journal_changes = progress.journal_stats.changes,
        queued = progress.journal_stats.deliveries,
        download_ms = progress.download.as_millis(),
        staging_ms = progress.staging.as_millis(),
        snapshot_batches = progress.batches,
        build_state_ms = progress.build.state.as_millis(),
        build_db_wait_ms = progress.build.db_wait.as_millis(),
        build_db_write_ms = progress.build.db_write.as_millis(),
        build_db_commit_ms = progress.build.db_commit.as_millis(),
        history_payload_ms = progress.build.history_payload.as_millis(),
        history_indexes_ms = progress.build.history_indexes.as_millis(),
        worker_wait_ms = progress.worker_wait.as_millis(),
        journal_ms = progress.journal_stats.write_time.as_millis(),
        elapsed_ms = progress.started.elapsed().as_millis(),
        "replica snapshot download completed"
    );
    if let Some(plan) = repair {
        progress.phase = "snapshot.repair";
        let cleanup = jobs.clone();
        let (mut snapshot, plan) = changes
            .healthy(jobs.run(move || {
                let staged = builder.take().prepare()?;
                plan.verify(&staged.store.snapshot()?)?;
                Ok((StorageValue::new(staged, &cleanup), plan))
            }))
            .await?;
        let reused = plan.reused;
        let install_cursor = baseline;
        changes.healthy(async { Ok(()) }).await?;
        // The private batches can roll back until the final checkpoint commit.
        // A terminal Watch error cancels the repair between batches.
        *recovery = Recovery::Resume;
        let installing = Instant::now();
        let cleanup = jobs.clone();
        let cancelled = CancellationToken::new();
        let _guard = cancelled.clone().drop_guard();
        let lease = changes
            .healthy(replication.mutate(jobs, move |writer| {
                writer.repair_snapshot(
                    snapshot.get(),
                    &plan.remove_days,
                    &install_cursor,
                    &|| {
                        if cancelled.is_cancelled() {
                            return Err(Status::cancelled("replica history repair cancelled"));
                        }
                        Ok(())
                    },
                )?;
                Ok(StorageValue::new(
                    snapshot.get().take_journal_lease(),
                    &cleanup,
                ))
            }))
            .await?;
        let installed = installing.elapsed();
        progress.observe_watch(journal.get(), &changes.stats)?;
        tracing::info!(
            history_rows_reused = reused,
            history_rows_fetched = progress.snapshot.executions,
            history_bytes_fetched = repair_bytes,
            repair_install_ms = installed.as_millis(),
            live_tail_deliveries = progress.journal_stats.deliveries,
            elapsed_ms = progress.started.elapsed().as_millis(),
            "replica snapshot repaired"
        );
        return Ok(follow_journal(journal, 0, jobs, changes, lease));
    }
    progress.phase = "snapshot.replay";
    let mut position = 0;
    let mut cursor = baseline;
    // Replay one committed prefix, not a moving target. Deliveries accepted
    // after this watermark join the finite live tail, including during fsync.
    let replay_end = journal.get().stats()?.deliveries;
    while position < replay_end {
        let (prepared, replayed, elapsed) = changes
            .healthy(jobs.run(move || {
                let start = Instant::now();
                let replayed = builder
                    .get()
                    .replay_chunk(position, replay_end)
                    .map_err(|e| phase(e, "snapshot.replay"))?;
                Ok((builder, replayed, start.elapsed()))
            }))
            .await?;
        builder = prepared;
        progress.replay += elapsed;
        progress.observe_watch(journal.get(), &changes.stats)?;
        progress.build = builder.get().timings();
        let replayed =
            replayed.ok_or_else(|| Status::data_loss("missing snapshot journal delivery"))?;
        cursor = replayed.cursor;
        position = replayed.next_position;
        progress.log(progress.journal_stats.deliveries, position);
    }
    // Intake and journal writes remain independent during final index flush/fsync.
    progress.phase = "snapshot.finalize";
    let finalizing = Instant::now();
    let builder_jobs = jobs.clone();
    let mut snapshot = changes
        .healthy(jobs.run(move || {
            let prepared = builder
                .take()
                .finish_streaming(&cursor)
                .map_err(|e| phase(e, "snapshot.finalize"))?;
            Ok(StorageValue::new(prepared, &builder_jobs))
        }))
        .await?;
    progress.build = snapshot.get().timings;
    let finalized = finalizing.elapsed();
    progress.phase = "snapshot.publish";
    let publishing = Instant::now();
    changes.healthy(async { Ok(()) }).await?;
    // Finish admitted publication while Watch continues to journal. Its
    // saved checkpoint can resume even if the stream fails concurrently.
    let cleanup = jobs.clone();
    let lease = replication
        .mutate(jobs, move |writer| {
            let lease = StorageValue::new(snapshot.get().take_journal_lease(), &cleanup);
            writer.install_snapshot(snapshot.take())?;
            Ok(lease)
        })
        .await
        .map_err(|e| phase(e, "snapshot.publish"))?;
    *recovery = Recovery::Resume;
    progress.observe_watch(journal.get(), &changes.stats)?;
    let queued = progress.journal_stats.deliveries;
    tracing::info!(
        pages = progress.pages,
        rows = progress.rows,
        catalog_rows = progress.snapshot.catalog,
        feed_rows = progress.snapshot.feeds,
        ask_rows = progress.snapshot.asks,
        bid_rows = progress.snapshot.bids,
        execution_rows = progress.snapshot.executions,
        snapshot_bytes = progress.snapshot.bytes,
        journal_transactions = progress.journal_stats.transactions,
        journal_bytes = progress.journal_stats.bytes,
        journal_changes = progress.journal_stats.changes,
        replayed = position,
        live_tail_deliveries = queued.saturating_sub(position),
        watch_received = progress.received,
        watch_queue_peak_bytes = progress.queue_peak_bytes,
        download_ms = progress.download.as_millis(),
        staging_ms = progress.staging.as_millis(),
        replay_ms = progress.replay.as_millis(),
        finalize_ms = finalized.as_millis(),
        publish_ms = publishing.elapsed().as_millis(),
        snapshot_batches = progress.batches,
        build_transactions = progress.build.transactions,
        build_state_ms = progress.build.state.as_millis(),
        build_db_wait_ms = progress.build.db_wait.as_millis(),
        build_db_write_ms = progress.build.db_write.as_millis(),
        build_db_commit_ms = progress.build.db_commit.as_millis(),
        history_payload_ms = progress.build.history_payload.as_millis(),
        history_indexes_ms = progress.build.history_indexes.as_millis(),
        worker_wait_ms = progress.worker_wait.as_millis(),
        journal_ms = progress.journal_stats.write_time.as_millis(),
        elapsed_ms = progress.started.elapsed().as_millis(),
        "replica snapshot bootstrap completed"
    );
    Ok(follow_journal(journal, position, jobs, changes, lease))
}
async fn snapshot_first(source: &mut market_hub_client::Snapshot) -> Result<w::Page, Status> {
    source
        .next()
        .await?
        .ok_or_else(|| Status::data_loss("missing snapshot page"))
}

async fn plan_repair(
    replication: &ReplicationWorker,
    jobs: &StorageJobs,
    session: &market_hub_client::SnapshotSession,
) -> Result<Option<RepairPlan>, Status> {
    let hub_started = Instant::now();
    let Some(remote) = session.execution_blocks().await? else {
        return Ok(None);
    };
    let hub_elapsed = hub_started.elapsed();
    if remote.version != market_hub_protocol::execution_blocks::VERSION {
        tracing::info!(
            hub_version = remote.version,
            supported_version = market_hub_protocol::execution_blocks::VERSION,
            "unsupported execution manifest version; using full snapshot"
        );
        return Ok(None);
    }
    let cancelled = CancellationToken::new();
    let _guard = cancelled.clone().drop_guard();
    let local_started = Instant::now();
    let local = replication
        .mutate(jobs, move |writer| {
            writer.store.snapshot()?.execution_blocks(|| {
                if cancelled.is_cancelled() {
                    return Err(Status::cancelled("execution manifest cancelled"));
                }
                Ok(())
            })
        })
        .await;
    match local {
        Ok(local) => {
            tracing::info!(
                hub_days = remote.blocks.len(),
                local_days = local.len(),
                hub_manifest_ms = hub_elapsed.as_millis(),
                local_manifest_ms = local_started.elapsed().as_millis(),
                "replica execution manifests read"
            );
            RepairPlan::new(&local, remote)
        }
        Err(error) if error.code() == tonic::Code::OutOfRange => {
            tracing::info!(
                message = error.message(),
                "local execution manifest unavailable; using full snapshot"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug)]
enum Recovery {
    Bootstrap,
    Resume,
}

struct Deliveries {
    batches: Vec<w::Batch>,
    disconnected: Option<Status>,
}
async fn live_deliveries(
    stream: &mut (impl Stream<Item = Result<w::Batch, Status>> + Unpin),
    pending: &mut Option<w::Batch>,
    mut batches: Vec<w::Batch>,
) -> Result<Deliveries, Status> {
    use crate::limits::{MAX_APPLY_BATCHES, MAX_APPLY_BYTES};
    let first = match pending.take() {
        Some(batch) => batch,
        None => stream
            .next()
            .await
            .transpose()?
            .ok_or_else(|| Status::unavailable("replication stream closed"))?,
    };
    let mut bytes = first.encoded_len();
    if bytes > MAX_APPLY_BYTES {
        return Err(Status::resource_exhausted(
            "replication delivery exceeds apply budget",
        ));
    }
    debug_assert!(batches.is_empty());
    batches.push(first);
    let mut deliveries = Deliveries {
        batches,
        disconnected: None,
    };
    // Drain only frames already ready; never wait to fill a group. Keep one
    // over-budget frame for the following transaction.
    while deliveries.batches.len() < MAX_APPLY_BATCHES && bytes < MAX_APPLY_BYTES {
        match stream.next().now_or_never() {
            Some(Some(Ok(batch))) => {
                let size = batch.encoded_len();
                if size > MAX_APPLY_BYTES - bytes {
                    *pending = Some(batch);
                    break;
                }
                bytes += size;
                deliveries.batches.push(batch);
            }
            Some(ended) => {
                deliveries.disconnected = Some(match ended {
                    Some(Err(error)) => error,
                    _ => Status::unavailable("replication stream closed"),
                });
                break;
            }
            None => break,
        }
    }
    Ok(deliveries)
}

async fn session(
    replication: &ReplicationWorker,
    hub: &HubClient,
    jobs: &StorageJobs,
    recovery: &mut Recovery,
    backoff: &mut u64,
) -> Result<(), Status> {
    let mut stream = match recovery {
        Recovery::Bootstrap => {
            let stream = bootstrap(replication, hub, jobs, recovery).await?;
            *backoff = 1;
            stream
        }
        Recovery::Resume => {
            // Reconcile a committed-but-unpublished view before requesting the
            // next delivery, including history/cache invalidation after repair.
            let cursor = replication
                .mutate(jobs, |writer| writer.resume_cursor())
                .await?;
            Box::pin(
                hub.watch(cursor)
                    .await
                    .map_err(|e| phase(e, "watch.setup"))?,
            ) as BoxWatch
        }
    };
    *recovery = Recovery::Resume;
    let mut pending = None;
    loop {
        let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
            .await
            .map_err(|e| phase(e, "watch.receive"))?;
        replication
            .mutate(jobs, move |writer| writer.apply_owned(deliveries.batches))
            .await?;
        *backoff = 1;
        if let Some(error) = deliveries.disconnected {
            return Err(phase(error, "watch.receive"));
        }
    }
}
async fn run_replication(
    replication: &ReplicationWorker,
    hub: HubClient,
    jobs: StorageJobs,
) -> Result<(), Status> {
    let needs_snapshot = replication
        .mutate(&jobs, |writer| writer.cursor())
        .await?
        .is_empty();
    let mut recovery = if needs_snapshot {
        Recovery::Bootstrap
    } else {
        Recovery::Resume
    };
    let mut backoff = 1;
    loop {
        let error = match session(replication, &hub, &jobs, &mut recovery, &mut backoff).await {
            Ok(()) => break,
            Err(error) => error,
        };
        // A failed network future can leave blocking staging/replay work behind.
        // Release its builder/results before another session can acquire a lease
        // or mutate the published replica. Shutdown drains the same tracker.
        jobs.drain().await;
        jobs.reopen();
        if matches!(
            error.code(),
            tonic::Code::FailedPrecondition
                | tonic::Code::OutOfRange
                | tonic::Code::InvalidArgument
        ) {
            recovery = Recovery::Bootstrap;
        }
        tracing::warn!(code=?error.code(), message=error.message(), phase=error.metadata().get("market-replica-phase").and_then(|v|v.to_str().ok()).unwrap_or("live"), reset_reason=error.metadata().get("market-reset-reason").and_then(|v|v.to_str().ok()).unwrap_or("unspecified"), recovery=?recovery, "replica disconnected; reconnecting");
        replication
            .mutate(&jobs, |writer| {
                writer.mark(SyncState::Stale);
                Ok(())
            })
            .await?;
        let delay =
            Duration::from_millis(backoff * 1000 + (uuid::Uuid::new_v4().as_u128() % 251) as u64);
        tokio::time::sleep(delay).await;
        backoff = (backoff * 2).min(30);
    }
    Ok(())
}

#[cfg(test)]
#[path = "replication_tests.rs"]
mod tests;
