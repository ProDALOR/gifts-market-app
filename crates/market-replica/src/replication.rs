//! Snapshot bootstrap, Watch recovery and staged-storage draining.
use crate::{ReplicaWriter, SyncState};
use futures_util::{FutureExt, Stream, StreamExt};
use market_hub_client::HubClient;
use market_hub_protocol::sync_blocks::BlockId;
use market_hub_protocol::wire as w;
use prost::Message;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use tonic::Status;
mod bootstrap_watch;
mod initial_indexes;
use initial_indexes::InitialIndexer;
mod repair;
mod snapshot;
#[cfg(test)]
mod sync_benchmark;
use bootstrap_watch::{
    BoxWatchEvents, BufferedWatch, IntakeStats, JournalWatch, WatchEvent, follow_journal, phase,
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
                let staged = writer.flush_sync_download();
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
                flushed.and(staged)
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
    archive: Option<(crate::ReplicaReader, crate::ArchiveProgress)>,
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
            archive: None,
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
            self.publish_archive();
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
                journal_retained_bytes = self
                    .journal_stats
                    .bytes
                    .saturating_sub(self.journal_stats.discarded_bytes),
                journal_budget_bytes = crate::limits::MAX_BOOTSTRAP_JOURNAL_BYTES,
                journal_changes = self.journal_stats.changes,
                snapshot_batches = self.batches,
                build_worker_wait_ms = self.worker_wait.as_millis(),
                build_db_wait_ms = self.build.db_wait.as_millis(),
                build_db_write_ms = self.build.db_write.as_millis(),
                build_db_commit_ms = self.build.db_commit.as_millis(),
                history_payload_ms = self.build.history_payload.as_millis(),
                queued = self.journal_stats.deliveries,
                archive_rows_remaining = self.archive.as_ref().map_or(0, |(_, archive)| archive
                    .total_rows
                    .saturating_sub(archive.downloaded_rows)),
                elapsed_ms = self.started.elapsed().as_millis(),
                "replica snapshot bootstrap progress"
            );
            self.logged = Instant::now();
        }
    }

    fn publish_archive(&self) {
        if let Some((reader, archive)) = &self.archive {
            reader.update_archive_progress(Some(*archive));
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
    let result = bootstrap_inner(
        replication,
        hub,
        jobs,
        recovery,
        &mut progress,
        crate::limits::MAX_BOOTSTRAP_JOURNAL_BYTES,
    )
    .await;
    if let Err(error) = &result {
        tracing::warn!(phase=error.metadata().get("market-replica-phase").and_then(|v|v.to_str().ok()).unwrap_or(progress.phase), reset_reason=error.metadata().get("market-reset-reason").and_then(|v|v.to_str().ok()).unwrap_or("unspecified"), code=?error.code(), message=error.message(), pages=progress.pages, rows=progress.rows, received=progress.received, queued=progress.journal_stats.deliveries, journal_bytes=progress.journal_stats.bytes, history_indexes_ms=progress.build.history_indexes.as_millis(), elapsed_ms=progress.started.elapsed().as_millis(), "replica snapshot bootstrap failed");
    }
    result
}

enum ProjectedBooks {
    Initial(crate::state::State),
    Repair(crate::storage::SnapshotRepair),
}

async fn bootstrap_inner(
    replication: &ReplicationWorker,
    hub: &HubClient,
    jobs: &StorageJobs,
    recovery: &mut Recovery,
    progress: &mut BootstrapProgress,
    journal_byte_limit: u64,
) -> Result<BoxWatchEvents, Status> {
    tracing::info!("replica block sync started");
    let session = hub
        .open_snapshot()
        .await
        .map_err(|e| phase(e, "snapshot.setup"))?;
    let baseline = session.cursor().to_owned();
    let mut intake = BufferedWatch::connect(hub, baseline.clone(), jobs).await?;
    let cleanup = jobs.clone();
    let mut lease = intake
        .healthy(replication.mutate(jobs, move |writer| {
            writer
                .begin_sync_journal()
                .map(|lease| StorageValue::new(lease, &cleanup))
        }))
        .await?;
    let mut journal = StorageValue::new(lease.get().journal(), jobs);
    let mut intake =
        JournalWatch::start_with_budget(intake, journal.get().clone(), jobs, journal_byte_limit);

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
        intake.begin_finalization().await?;
        *recovery = Recovery::Resume;
        let cancelled = CancellationToken::new();
        let _guard = cancelled.clone().drop_guard();
        intake
            .healthy(replication.mutate(jobs, move |writer| {
                writer.begin_watch_catch_up();
                writer.advance_sync_checkpoint(&baseline, &|| sync_running(&cancelled))?;
                writer.discard_sync_download();
                Ok(())
            }))
            .await?;
        tracing::info!(
            rows_reused = plan.reused,
            "replica block sync advanced checkpoint"
        );
        return Ok(follow_journal(journal, 0, jobs, intake, lease));
    }
    let cancelled = CancellationToken::new();
    let _guard = cancelled.clone().drop_guard();
    let checking = cancelled.clone();
    let expected = plan.incoming.clone();
    let (initial, small_index_batches, reader, archive_rows) = intake
        .healthy(replication.mutate(jobs, move |writer| {
            let resumed = writer.sync_download.is_some();
            if !resumed {
                writer.sync_download = Some(crate::staging::SyncDownload::open(
                    &writer.path,
                    &writer.source,
                    &|| sync_running(&checking),
                )?);
            }
            let staged = writer.sync_download.as_mut().expect("sync download");
            let retry = resumed || staged.has_blocks();
            let (blocks, rows) = match staged.rebase(expected, &|| sync_running(&checking)) {
                Ok(retained) => retained,
                Err(error) => {
                    writer.sync_download = None;
                    return Err(error);
                }
            };
            let archive_rows = staged.archive_rows();
            if retry {
                tracing::info!(
                    retained_blocks = blocks,
                    retained_rows = rows,
                    "replica refreshed staged snapshot"
                );
            }
            let initial = writer.can_install_initial()?;
            #[cfg(test)]
            let small_index_batches = writer.small_index_batches;
            #[cfg(not(test))]
            let small_index_batches = false;
            Ok((initial, small_index_batches, writer.reader(), archive_rows))
        }))
        .await?;
    if archive_rows.1 > 0
        || plan
            .replace
            .iter()
            .any(|id| matches!(id, BlockId::Executions(_)))
    {
        progress.archive = Some((
            reader,
            crate::ArchiveProgress {
                downloaded_rows: archive_rows.0,
                total_rows: archive_rows.1,
                earliest_available_at: None,
            },
        ));
        progress.publish_archive();
    } else {
        reader.update_archive_progress(None);
    }
    let mut indexer = (initial && archive_rows.1 != 0)
        .then(|| InitialIndexer::start(replication, jobs, small_index_batches));
    let mut history_groups = repair::history_groups(plan.incoming.keys()).into_iter();
    let reused = plan.reused;
    let history = plan.split_history();
    progress.phase = "snapshot.active.download";
    let pages = intake
        .healthy(snapshot_pages(
            replication,
            jobs,
            plan.incoming.keys().cloned().collect(),
            &session,
        ))
        .await?;
    download_blocks(
        replication,
        (pages, None),
        jobs,
        &mut intake,
        journal.get(),
        progress,
        indexer.as_ref(),
    )
    .await?;

    let repair = if history.checkpoint_only() {
        None
    } else {
        let pages = intake
            .healthy(snapshot_pages(
                replication,
                jobs,
                history_groups.next().unwrap_or_default(),
                &session,
            ))
            .await?;
        // A retry can reuse verified active blocks and attach to the fresh Watch
        // before the archive returns its first page.
        let prefetched = AbortOnDropHandle::new(jobs.spawn(pages.prefetch()));
        progress.phase = "snapshot.active.verify";
        let checking = cancelled.clone();
        let active_cursor = baseline.clone();
        let blocks: Vec<_> = plan.incoming.keys().cloned().collect();
        let replace = std::mem::replace(&mut plan.replace, history.replace);
        let cleanup = jobs.clone();
        let (repair, active) = intake
            .healthy(replication.mutate(jobs, move |writer| {
                let staged = writer
                    .sync_download
                    .as_ref()
                    .ok_or_else(|| Status::cancelled("snapshot staging ended"))?;
                staged.verify(blocks.into_iter())?;
                let staged = staged.staged()?;
                let check = || sync_running(&checking);
                let (repair, active) = if initial {
                    let (state, active) =
                        writer.project_initial_books(&staged, active_cursor, &check)?;
                    (ProjectedBooks::Initial(state), active)
                } else {
                    let (repair, active) =
                        writer.begin_active_repair(&staged, &replace, active_cursor, &check)?;
                    (ProjectedBooks::Repair(repair), active)
                };
                Ok((
                    StorageValue::new(repair, &cleanup),
                    StorageValue::new(active, &cleanup),
                ))
            }))
            .await?;
        if intake.project(active).await? {
            tracing::info!(
                elapsed_ms = progress.started.elapsed().as_millis(),
                "replica active books caught up; repairing execution archive"
            );
        }
        progress.phase = "snapshot.history.download";
        let prefetched = intake
            .healthy(async {
                prefetched
                    .await
                    .map_err(|_| Status::unavailable("replica archive prefetch stopped"))?
            })
            .await?;
        download_blocks(
            replication,
            prefetched,
            jobs,
            &mut intake,
            journal.get(),
            progress,
            indexer.as_ref(),
        )
        .await?;
        Some(repair)
    };
    for ids in history_groups {
        let pages = intake
            .healthy(snapshot_pages(replication, jobs, ids, &session))
            .await?;
        let (prefetched, pages) = if indexer.is_some() && !small_index_batches {
            (
                Some(AbortOnDropHandle::new(jobs.spawn(pages.prefetch()))),
                None,
            )
        } else {
            (None, Some(pages))
        };
        if let Some(worker) = indexer.take() {
            progress.phase = "snapshot.history.index";
            intake.healthy(worker.finish()).await?;
            let cleanup = jobs.clone();
            let history = intake
                .healthy(replication.mutate(jobs, move |writer| {
                    writer.flush_sync_download()?;
                    let staged = writer
                        .sync_download
                        .as_ref()
                        .ok_or_else(|| Status::cancelled("snapshot staging ended"))?;
                    let Some(history) = staged.indexed_history()? else {
                        return Ok(None);
                    };
                    let earliest = history.earliest_execution_at()?;
                    Ok(Some((StorageValue::new(history, &cleanup), earliest)))
                }))
                .await?;
            if let Some((history, earliest)) = history
                && intake.project_history(history).await?
            {
                if let Some((_, archive)) = progress.archive.as_mut() {
                    archive.earliest_available_at = earliest;
                    progress.publish_archive();
                }
                tracing::info!(
                    elapsed_ms = progress.started.elapsed().as_millis(),
                    "replica recent execution history available; older history loading"
                );
            }
            indexer = Some(InitialIndexer::start(
                replication,
                jobs,
                small_index_batches,
            ));
        }
        progress.phase = "snapshot.history.download";
        let prefetched = match prefetched {
            Some(prefetched) => {
                intake
                    .healthy(async {
                        prefetched
                            .await
                            .map_err(|_| Status::unavailable("replica archive prefetch stopped"))?
                    })
                    .await?
            }
            None => (pages.expect("unpinned archive reader"), None),
        };
        download_blocks(
            replication,
            prefetched,
            jobs,
            &mut intake,
            journal.get(),
            progress,
            indexer.as_ref(),
        )
        .await?;
    }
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

    progress.phase = if initial {
        "snapshot.index"
    } else {
        "snapshot.publish"
    };
    if let Some(indexer) = indexer {
        intake.healthy(indexer.finish()).await?;
    }
    progress.publish_archive();
    // A full journal stops recording during transfer. Its incomplete prefix
    // cannot guard a durable checkpoint, even with all blocks verified.
    intake.begin_finalization().await?;
    let installing = Instant::now();
    let cleanup = jobs.clone();
    let replace = plan.replace;
    *recovery = Recovery::Resume;
    let lease = intake
        .healthy(replication.mutate(jobs, move |writer| {
            let check = || sync_running(&cancelled);
            check()?;
            writer.flush_sync_download()?;
            let staged = writer.sync_download.as_ref().expect("sync download");
            let mut snapshot = staged.prepare(writer.owner.clone(), lease.take())?;
            writer.begin_watch_catch_up();
            match repair.map(StorageValue::take) {
                Some(ProjectedBooks::Repair(repair)) => {
                    writer.finish_active_repair(repair, &snapshot, &replace, &baseline, &check)?;
                }
                Some(ProjectedBooks::Initial(state)) => {
                    writer.install_initial_snapshot(&snapshot, &baseline, Some(state), &check)?;
                }
                None if initial => {
                    writer.install_initial_snapshot(&snapshot, &baseline, None, &check)?;
                }
                None => {
                    writer.repair_snapshot(&mut snapshot, &replace, &baseline, &check)?;
                }
            }
            writer.discard_sync_download();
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

async fn snapshot_pages(
    replication: &ReplicationWorker,
    jobs: &StorageJobs,
    ids: Vec<BlockId>,
    session: &market_hub_client::SnapshotSession,
) -> Result<SnapshotPages, Status> {
    let (ids, resume) = replication
        .mutate(jobs, move |writer| {
            Ok(writer
                .sync_download
                .as_ref()
                .ok_or_else(|| Status::cancelled("snapshot staging ended"))?
                .request(ids.into_iter()))
        })
        .await?;
    Ok(SnapshotPages::new(
        session.clone().read_resuming(ids, resume),
    ))
}

async fn download_blocks(
    replication: &ReplicationWorker,
    (mut pages, first): (SnapshotPages, Option<SnapshotBatch>),
    jobs: &StorageJobs,
    intake: &mut JournalWatch,
    journal: &crate::SnapshotJournal,
    progress: &mut BootstrapProgress,
    indexer: Option<&InitialIndexer>,
) -> Result<(), Status> {
    let mut next = match first {
        Some(batch) => Some(batch),
        None => intake.healthy(pages.next_batch()).await?,
    };
    while let Some(batch) = next {
        let row_count = batch.rows as u64;
        let page_count = batch.pages.len() as u64;
        let stats = batch.stats;
        let queued = Instant::now();
        let stage = async {
            let ((timings, history_verified), elapsed, wait) = replication
                .mutate(jobs, move |writer| {
                    let wait = queued.elapsed();
                    let started = Instant::now();
                    let result = writer
                        .sync_download
                        .as_mut()
                        .ok_or_else(|| Status::cancelled("snapshot staging ended"))?
                        .append(&batch.pages);
                    if result.is_err() {
                        // A failed transaction may have advanced in-memory digests.
                        writer.sync_download = None;
                    }
                    Ok((
                        result.map_err(|e| phase(e, "snapshot.stage"))?,
                        started.elapsed(),
                        wait,
                    ))
                })
                .await?;
            if history_verified && let Some(indexer) = indexer {
                indexer.block_verified();
            }
            Ok::<_, Status>((timings, elapsed, wait))
        };
        let ((timings, elapsed, wait), fetched) = intake
            .healthy(async { tokio::try_join!(stage, async { Ok(pages.next_batch().await) }) })
            .await?;
        progress.rows += row_count;
        progress.pages += page_count;
        progress.snapshot.add(stats);
        if let Some((_, archive)) = progress.archive.as_mut() {
            archive.downloaded_rows += stats.executions;
        }
        progress.observe_watch(journal, &intake.stats)?;
        progress.batches += 1;
        progress.staging += elapsed;
        progress.worker_wait += wait;
        progress.build = timings;
        progress.log();
        next = fetched?;
    }
    progress.download += pages.download;
    Ok(())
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
        let (blocks, active_only) = replication
            .mutate(jobs, move |writer| {
                Ok((
                    writer.local_sync_manifest(|| sync_running(&cancelled))?,
                    writer.reader.archive().is_some(),
                ))
            })
            .await?;
        Ok::<_, Status>((blocks, active_only, started.elapsed()))
    };
    let remote = async {
        let started = Instant::now();
        Ok::<_, Status>((session.manifest().await?, started.elapsed()))
    };
    let ((local, active_only, local_elapsed), (remote, remote_elapsed)) =
        tokio::try_join!(local, remote)?;
    tracing::info!(
        local_blocks = local.len(),
        hub_blocks = remote.blocks.len(),
        local_manifest_ms = local_elapsed.as_millis(),
        hub_manifest_ms = remote_elapsed.as_millis(),
        "replica block manifests read"
    );
    RepairPlan::new(&local, remote, active_only)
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
        let intake = BufferedWatch::connect(hub, cursor, jobs).await?;
        Box::pin(intake.map(|batch| batch.map(WatchEvent::Batch)))
    } else {
        *recovery = Recovery::Bootstrap;
        let stream = bootstrap(replication, hub, jobs, recovery).await?;
        *backoff = 1;
        stream
    };
    *recovery = Recovery::Resume;
    let mut pending = None;
    let mut cleanup_staging = allow_resume;
    loop {
        let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new()).await?;
        let discard = !deliveries.batches.is_empty() && std::mem::take(&mut cleanup_staging);
        replication
            .mutate(jobs, move |writer| {
                if !deliveries.batches.is_empty() {
                    writer.apply_upstream(deliveries.batches)?;
                    if discard {
                        writer.discard_sync_download();
                    }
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
            return Err(error);
        }
    }
}
// Local apply/storage errors can use the last committed cursor. Only a
// rejection from Watch itself proves that replay cannot resume there.
fn watch_cursor_rejected(error: &Status) -> bool {
    let phase = error
        .metadata()
        .get("market-replica-phase")
        .and_then(|v| v.to_str().ok());
    matches!(phase, Some("watch.setup" | "watch.receive"))
        && matches!(
            error.code(),
            tonic::Code::FailedPrecondition
                | tonic::Code::OutOfRange
                | tonic::Code::InvalidArgument
        )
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
        if watch_cursor_rejected(&error) {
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
