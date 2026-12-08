//! Prepare indexes for verified execution days while the snapshot is downloading.
use super::*;
use storage_jobs::INDEX_WORKERS;
use tokio::sync::watch;

pub(super) struct InitialIndexer {
    ready: watch::Sender<bool>,
    worker: AbortOnDropHandle<Result<(), Status>>,
}

impl InitialIndexer {
    pub(super) fn start(
        replication: &ReplicationWorker,
        jobs: &StorageJobs,
        small_batches: bool,
    ) -> Self {
        let replication = ReplicationWorker {
            writer: replication.writer.clone(),
        };
        let (ready, receiver) = watch::channel(false);
        let executor = jobs.clone();
        let worker = AbortOnDropHandle::new(jobs.spawn(async move {
            let cancelled = CancellationToken::new();
            let _guard = cancelled.clone().drop_guard();
            // Each lane owns different days. A lane holds only one prepared
            // batch and waits for the same storage writer before reading again.
            let lanes = (0..INDEX_WORKERS).map(|lane| {
                index_lane(
                    &replication,
                    &executor,
                    receiver.clone(),
                    cancelled.clone(),
                    lane,
                    small_batches,
                )
            });
            futures_util::future::try_join_all(lanes).await?;
            Ok(())
        }));
        Self { ready, worker }
    }

    pub(super) fn block_verified(&self) {
        self.ready.send_modify(|_| {});
    }

    pub(super) async fn finish(self) -> Result<(), Status> {
        self.ready.send_replace(true);
        self.worker
            .await
            .map_err(|_| Status::unavailable("initial execution index worker stopped"))?
    }
}

async fn index_lane(
    replication: &ReplicationWorker,
    jobs: &StorageJobs,
    mut ready: watch::Receiver<bool>,
    cancelled: CancellationToken,
    lane: i64,
    small_batches: bool,
) -> Result<(), Status> {
    // Two lanes can each hold one batch. Keep the combined prepared key
    // payload bounded while giving the writer larger sorted transactions.
    let (days, row_limit, key_budget) = if small_batches {
        (
            1,
            crate::limits::MAX_SNAPSHOT_ROWS,
            crate::limits::MAX_HISTORY_INDEX_BYTES,
        )
    } else {
        (8, 8_000, crate::limits::MAX_HISTORY_INDEX_BYTES)
    };
    let mut rows = 0;
    let mut transactions = 0;
    let mut prepare = Duration::ZERO;
    let mut write = Duration::ZERO;
    let mut commit = Duration::ZERO;
    loop {
        let download_finished = *ready.borrow_and_update();
        let (store, work) = replication
            .mutate(jobs, move |writer| {
                let staged = writer
                    .sync_download
                    .as_ref()
                    .ok_or_else(|| Status::cancelled("snapshot staging ended"))?;
                Ok((
                    staged.index_store(),
                    staged.index_work(lane, INDEX_WORKERS, days),
                ))
            })
            .await?;
        if work.is_empty() {
            if download_finished {
                break;
            }
            ready
                .changed()
                .await
                .map_err(|_| Status::cancelled("snapshot download ended"))?;
            continue;
        }
        let checking = cancelled.clone();
        let (work, prepared) = jobs
            .prepare_indexes(move || {
                let prepared =
                    store.prepare_initial_indexes(&work, row_limit, key_budget, &|| {
                        sync_running(&checking)
                    })?;
                Ok((work, prepared))
            })
            .await?;
        let count = prepared.rows;
        let timing = replication
            .mutate(jobs, move |writer| {
                let staged = writer
                    .sync_download
                    .as_mut()
                    .ok_or_else(|| Status::cancelled("snapshot staging ended"))?;
                let result = staged.write_indexes(&work, prepared);
                if result.is_err() {
                    // Keep progress only when its corresponding transaction succeeded.
                    writer.sync_download = None;
                }
                result
            })
            .await?;
        rows += count;
        transactions += 1;
        prepare += timing.history_indexes;
        write += timing.write;
        commit += timing.commit;
    }
    if rows != 0 {
        tracing::info!(
            lane,
            rows,
            transactions,
            prepare_ms = prepare.as_millis(),
            write_ms = write.as_millis(),
            commit_ms = commit.as_millis(),
            "initial execution indexing lane finished"
        );
    }
    Ok(())
}
