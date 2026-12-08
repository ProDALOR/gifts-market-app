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
    BoxWatchEvents, BufferedWatch, IntakeStats, JournalWatch, WatchEvent, follow_journal, phase,
    resumable_intake,
};
pub(crate) mod storage_jobs;
use repair::RepairPlan;
use snapshot::{SnapshotPages, SnapshotStats};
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
        let stopping = Instant::now();
        tracing::info!("draining replica storage jobs");
        jobs.drain().await;
        tracing::info!(
            elapsed_ms = stopping.elapsed().as_millis(),
            "replica storage jobs drained"
        );
        jobs.reopen();
        let flushed = self
            .mutate(&jobs, |writer| {
                let started = Instant::now();
                let flushed = writer.finish_persistence();
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis(),
                    success = flushed.is_ok(),
                    "replica persistence worker stopped"
                );
                let started = Instant::now();
                writer.abort_active_recovery()?;
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis(),
                    "replica recovery cleanup finished"
                );
                writer.mark(SyncState::Stale);
                flushed
            })
            .await;
        jobs.shutdown().await;
        tracing::info!(
            elapsed_ms = stopping.elapsed().as_millis(),
            success = flushed.is_ok(),
            "replica storage worker stopped"
        );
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
    fn log(&mut self) {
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
                build_worker_wait_ms = self.worker_wait.as_millis(),
                build_db_wait_ms = self.build.db_wait.as_millis(),
                build_db_write_ms = self.build.db_write.as_millis(),
                build_db_commit_ms = self.build.db_commit.as_millis(),
                history_payload_ms = self.build.history_payload.as_millis(),
                queued = self.journal_stats.deliveries,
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
) -> Result<BoxWatchEvents, Status> {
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
) -> Result<BoxWatchEvents, Status> {
    tracing::info!("replica block sync started");
    let session = hub
        .open_snapshot()
        .await
        .map_err(|e| phase(e, "snapshot.setup"))?;
    let baseline = session.cursor().to_owned();
    let stream = hub
        .watch(baseline.clone())
        .await
        .map_err(|e| phase(e, "watch.setup"))?;
    let mut intake = BufferedWatch::start(
        resumable_intake(hub.clone(), stream, baseline.clone()),
        jobs,
    );
    let cleanup = jobs.clone();
    let mut lease = intake
        .healthy(replication.mutate(jobs, move |writer| {
            writer
                .begin_sync_journal()
                .map(|lease| StorageValue::new(lease, &cleanup))
        }))
        .await?;
    let mut journal = StorageValue::new(lease.get().journal(), jobs);
    let mut intake = JournalWatch::start(intake, journal.get().clone(), jobs);

    progress.phase = "snapshot.manifest";
    let started = Instant::now();
    let mut plan = intake
        .healthy(plan_repair(replication, jobs, &session))
        .await?;
    tracing::info!(
        reused_rows = plan.reused,
        rows_to_fetch = plan.read_rows,
        blocks_to_fetch = plan.incoming.len(),
        blocks_to_replace = plan.replace.len(),
        manifest_ms = started.elapsed().as_millis(),
        "replica block sync planned"
    );
    if plan.checkpoint_only() {
        progress.phase = "snapshot.checkpoint";
        *recovery = Recovery::Resume;
        let cancelled = CancellationToken::new();
        let _guard = cancelled.clone().drop_guard();
        intake
            .healthy(replication.mutate(jobs, move |writer| {
                writer.begin_watch_catch_up();
                writer.advance_sync_checkpoint(&baseline, &|| sync_running(&cancelled))
            }))
            .await?;
        tracing::info!(
            rows_reused = plan.reused,
            "replica block sync advanced checkpoint"
        );
        return Ok(follow_journal(journal, 0, jobs, intake, lease));
    }
    let cleanup = jobs.clone();
    let mut builder = intake
        .healthy(replication.mutate(jobs, move |writer| {
            writer
                .stage_snapshot(lease.take())
                .map(|builder| StorageValue::new(builder, &cleanup))
        }))
        .await?;
    let history = plan.split_history();
    let reused = plan.reused;
    progress.phase = "snapshot.active.download";
    builder = download_blocks(
        builder,
        &plan,
        &session,
        jobs,
        &mut intake,
        journal.get(),
        progress,
    )
    .await?;

    // Private CURRENT rows remain covered by the same savepoint as archive repair.
    // Use their verified RAM root as the base for the journal's live projection.
    let cancelled = CancellationToken::new();
    let _guard = cancelled.clone().drop_guard();
    let (repair, final_plan) = if history.checkpoint_only() {
        (None, plan)
    } else {
        progress.phase = "snapshot.active.verify";
        let checking = cancelled.clone();
        let active_cursor = baseline.clone();
        let cleanup = jobs.clone();
        let (staged, repair, active) = intake
            .healthy(replication.mutate(jobs, move |writer| {
                let staged = builder.get().staged()?;
                let check = || sync_running(&checking);
                plan.verify(&staged, check)?;
                let (repair, active) =
                    writer.begin_active_repair(&staged, &plan.replace, active_cursor, &check)?;
                Ok((
                    builder,
                    StorageValue::new(repair, &cleanup),
                    StorageValue::new(active, &cleanup),
                ))
            }))
            .await?;
        builder = staged;
        intake.project(active).await?;
        tracing::info!(
            elapsed_ms = progress.started.elapsed().as_millis(),
            "replica active books caught up; repairing execution archive"
        );
        progress.phase = "snapshot.history.download";
        builder = download_blocks(
            builder,
            &history,
            &session,
            jobs,
            &mut intake,
            journal.get(),
            progress,
        )
        .await?;
        (Some(repair), history)
    };
    drop(session);
    tracing::info!(
        pages = progress.pages,
        rows = progress.rows,
        snapshot_bytes = progress.snapshot.bytes,
        staging_ms = progress.staging.as_millis(),
        download_ms = progress.download.as_millis(),
        elapsed_ms = progress.started.elapsed().as_millis(),
        "replica block download completed"
    );

    progress.phase = "snapshot.verify";
    let verifying = cancelled.clone();
    let cleanup = jobs.clone();
    let history_only = repair.is_some();
    let (mut snapshot, final_plan) = intake
        .healthy(jobs.run(move || {
            let mut staged = builder.take().prepare()?;
            let snapshot = staged.store.snapshot()?;
            let check = || sync_running(&verifying);
            staged.verified_days = if history_only {
                final_plan.verify_blocks(snapshot.execution_blocks(false, check)?)?
            } else {
                final_plan.verify(&snapshot, check)?
            };
            Ok((StorageValue::new(staged, &cleanup), final_plan))
        }))
        .await?;

    progress.phase = "snapshot.publish";
    let installing = Instant::now();
    let cleanup = jobs.clone();
    *recovery = Recovery::Resume;
    let lease = intake
        .healthy(replication.mutate(jobs, move |writer| {
            let check = || sync_running(&cancelled);
            let snapshot = snapshot.get();
            writer.begin_watch_catch_up();
            if let Some(repair) = repair {
                writer.finish_active_repair(
                    repair.take(),
                    snapshot,
                    &final_plan.replace,
                    &baseline,
                    &check,
                )?;
            } else {
                writer.repair_snapshot(snapshot, &final_plan.replace, &baseline, &check)?;
            }
            Ok(StorageValue::new(snapshot.take_journal_lease(), &cleanup))
        }))
        .await?;
    progress.observe_watch(journal.get(), &intake.stats)?;
    tracing::info!(
        rows_reused = reused,
        rows_fetched = progress.rows,
        install_ms = installing.elapsed().as_millis(),
        live_tail_deliveries = progress.journal_stats.deliveries,
        elapsed_ms = progress.started.elapsed().as_millis(),
        "replica block sync published"
    );
    Ok(follow_journal(journal, 0, jobs, intake, lease))
}

async fn download_blocks(
    mut builder: StorageValue<crate::SnapshotBuilder>,
    plan: &RepairPlan,
    session: &market_hub_client::SnapshotSession,
    jobs: &StorageJobs,
    intake: &mut JournalWatch,
    journal: &crate::SnapshotJournal,
    progress: &mut BootstrapProgress,
) -> Result<StorageValue<crate::SnapshotBuilder>, Status> {
    let history_only = matches!(
        plan.incoming.keys().next(),
        Some(market_hub_protocol::sync_blocks::BlockId::Executions(_))
    );
    let mut pages = SnapshotPages::new(
        session
            .clone()
            .read(plan.incoming.keys().cloned().collect()),
    );
    let mut next = intake.healthy(pages.next_batch()).await?;
    let mut rows = 0;
    let mut payload_bytes = 0;
    while let Some(batch) = next {
        let row_count = batch.rows as u64;
        let stats = batch.stats;
        rows += row_count;
        payload_bytes += stats.payload_bytes;
        if rows > plan.read_rows || payload_bytes > plan.read_bytes {
            return Err(Status::data_loss(
                "snapshot transfer exceeds declared manifest size",
            ));
        }
        if stats.executions != if history_only { row_count } else { 0 } {
            return Err(Status::data_loss(
                "snapshot row is outside its recovery lane",
            ));
        }
        let page_count = batch.pages.len() as u64;
        let queued = Instant::now();
        let stage = jobs.run(move || {
            let wait = queued.elapsed();
            let started = Instant::now();
            let rows = batch.into_changes();
            builder
                .get()
                .append_for_sync(&rows)
                .map_err(|e| phase(e, "snapshot.stage"))?;
            drop(rows);
            Ok((builder, started.elapsed(), wait))
        });
        let ((staged, elapsed, wait), fetched) = intake
            .healthy(async { tokio::try_join!(stage, pages.next_batch()) })
            .await?;
        builder = staged;
        next = fetched;
        progress.rows += row_count;
        progress.pages += page_count;
        progress.snapshot.add(stats);
        progress.observe_watch(journal, &intake.stats)?;
        progress.batches += 1;
        progress.staging += elapsed;
        progress.worker_wait += wait;
        progress.build = builder.get().timings();
        progress.log();
    }
    progress.download += pages.download;
    Ok(builder)
}

fn sync_running(cancelled: &CancellationToken) -> Result<(), Status> {
    if cancelled.is_cancelled() {
        return Err(Status::cancelled("replica block sync cancelled"));
    }
    Ok(())
}

async fn plan_repair(
    replication: &ReplicationWorker,
    jobs: &StorageJobs,
    session: &market_hub_client::SnapshotSession,
) -> Result<RepairPlan, Status> {
    let cancelled = CancellationToken::new();
    let _guard = cancelled.clone().drop_guard();
    let local = async {
        let started = Instant::now();
        let blocks = replication
            .mutate(jobs, move |writer| {
                writer.local_sync_manifest(|| sync_running(&cancelled))
            })
            .await?;
        Ok::<_, Status>((blocks, started.elapsed()))
    };
    let remote = async {
        let started = Instant::now();
        Ok::<_, Status>((session.manifest().await?, started.elapsed()))
    };
    let ((local, local_elapsed), (remote, remote_elapsed)) = tokio::try_join!(local, remote)?;
    tracing::info!(
        local_blocks = local.len(),
        hub_blocks = remote.blocks.len(),
        local_manifest_ms = local_elapsed.as_millis(),
        hub_manifest_ms = remote_elapsed.as_millis(),
        "replica block manifests read"
    );
    RepairPlan::new(&local, remote)
}

#[derive(Clone, Copy, Debug)]
enum Recovery {
    Bootstrap,
    Resume,
}

struct Deliveries {
    batches: Vec<w::Batch>,
    disconnected: Option<Status>,
    caught_up: Option<u64>,
}
async fn live_deliveries<T: Into<WatchEvent>>(
    stream: &mut (impl Stream<Item = Result<T, Status>> + Unpin),
    pending: &mut Option<w::Batch>,
    mut batches: Vec<w::Batch>,
) -> Result<Deliveries, Status> {
    use crate::limits::{MAX_APPLY_BATCHES, MAX_APPLY_BYTES};
    let first = match pending.take() {
        Some(batch) => WatchEvent::Batch(batch),
        None => stream
            .next()
            .await
            .transpose()?
            .ok_or_else(|| Status::unavailable("replication stream closed"))?
            .into(),
    };
    let first = match first {
        WatchEvent::Batch(first) => first,
        WatchEvent::CaughtUp(replayed) => {
            return Ok(Deliveries {
                batches,
                disconnected: None,
                caught_up: Some(replayed),
            });
        }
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
        caught_up: None,
    };
    // Drain only frames already ready; never wait to fill a group. Keep one
    // over-budget frame for the following transaction.
    while deliveries.batches.len() < MAX_APPLY_BATCHES && bytes < MAX_APPLY_BYTES {
        match stream.next().now_or_never() {
            Some(Some(Ok(event))) => {
                let batch = match event.into() {
                    WatchEvent::Batch(batch) => batch,
                    WatchEvent::CaughtUp(replayed) => {
                        deliveries.caught_up = Some(replayed);
                        break;
                    }
                };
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
    let allow_resume = matches!(recovery, Recovery::Resume);
    // Reconcile a committed but unpublished view once before opening either
    // stream. A rejected Watch cursor still requires a fresh pinned snapshot.
    let cursor = replication
        .mutate(jobs, move |writer| {
            let cursor = writer.resume_cursor()?;
            writer.finish_watch_catch_up()?;
            if allow_resume && !cursor.is_empty() {
                return Ok(Some(cursor));
            }
            writer.mark(SyncState::Syncing);
            Ok(None)
        })
        .await?;
    let mut stream: BoxWatchEvents = if let Some(cursor) = cursor {
        Box::pin(
            hub.watch(cursor)
                .await
                .map_err(|e| phase(e, "watch.setup"))?
                .map(|batch| batch.map(WatchEvent::Batch)),
        )
    } else {
        *recovery = Recovery::Bootstrap;
        let stream = bootstrap(replication, hub, jobs, recovery).await?;
        *backoff = 1;
        stream
    };
    *recovery = Recovery::Resume;
    let mut pending = None;
    loop {
        let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
            .await
            .map_err(|e| phase(e, "watch.receive"))?;
        replication
            .mutate(jobs, move |writer| {
                if !deliveries.batches.is_empty() {
                    writer.apply_upstream(deliveries.batches)?;
                }
                if let Some(replayed) = deliveries.caught_up {
                    writer.promote_active_recovery()?;
                    writer.finish_watch_catch_up()?;
                    writer.mark(SyncState::Live);
                    tracing::info!(replayed, "replica Watch caught up to journal");
                }
                Ok(())
            })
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
    let mut recovery = Recovery::Resume;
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
                writer.abort_active_recovery()?;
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
