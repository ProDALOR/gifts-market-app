//! Standalone replicas only. The app uses an external execution archive and
//! never downloads, projects or indexes historical execution blocks.
use super::*;

pub(super) enum ProjectedBooks {
    Initial(crate::state::State),
    Repair(crate::storage::SnapshotRepair),
}

const HISTORY_GROUP_DAYS: i64 = 30;

/// Prioritize newer coverage while preserving the hub's ascending order within each request.
fn history_groups<'a>(ids: impl DoubleEndedIterator<Item = &'a BlockId>) -> Vec<Vec<BlockId>> {
    let mut groups = Vec::<Vec<BlockId>>::new();
    let mut anchor = None;
    let mut current_group = None;
    for id in ids.rev() {
        let BlockId::Executions(day) = id else { break };
        let newest = *anchor.get_or_insert(*day);
        let group = (newest - day) / HISTORY_GROUP_DAYS;
        if current_group != Some(group) {
            groups.push(Vec::new());
            current_group = Some(group);
        }
        groups.last_mut().unwrap().push(id.clone());
    }
    groups
}

impl RepairPlan {
    pub(super) fn split_history(&mut self) -> Self {
        let first_day = BlockId::Executions(i64::MIN);
        let history = self.incoming.split_off(&first_day);
        let replace = self.replace.split_off(&first_day);
        // Both sums are subsets of the already checked totals.
        let read_rows = history.values().map(|block| block.rows).sum();
        self.read_rows -= read_rows;
        Self {
            incoming: history,
            replace,
            reused: 0,
            read_rows,
        }
    }
}

pub(super) struct Transfer<'a> {
    pub replication: &'a ReplicationWorker,
    pub jobs: &'a StorageJobs,
    pub session: &'a market_hub_client::SnapshotSession,
    pub intake: &'a mut JournalWatch,
    pub journal: &'a crate::SnapshotJournal,
    pub progress: &'a mut BootstrapProgress,
}
impl Transfer<'_> {
    pub(super) async fn download(
        self,
        plan: &mut RepairPlan,
        history: RepairPlan,
        initial: bool,
        cancelled: &CancellationToken,
    ) -> Result<StorageValue<ProjectedBooks>, Status> {
        let Self {
            replication,
            jobs,
            session,
            intake,
            journal,
            progress,
        } = self;
        #[cfg(test)]
        let small_index_batches = replication
            .mutate(jobs, |writer| Ok(writer.small_index_batches))
            .await?;
        #[cfg(not(test))]
        let small_index_batches = false;
        let mut history_groups = history_groups(history.incoming.keys()).into_iter();
        let mut indexer = (initial && !history.incoming.is_empty())
            .then(|| InitialIndexer::start(replication, jobs, small_index_batches));
        let repair = {
            let pages = intake
                .healthy(snapshot_pages(
                    replication,
                    jobs,
                    history_groups.next().unwrap_or_default(),
                    session,
                ))
                .await?;
            // A retry can reuse verified active blocks and attach to the fresh Watch
            // before the archive returns its first page.
            let prefetched = AbortOnDropHandle::new(jobs.spawn(pages.prefetch()));
            progress.phase = "snapshot.active.verify";
            let checking = cancelled.clone();
            let active_cursor = session.cursor().to_owned();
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
                intake,
                journal,
                progress,
                indexer.as_ref(),
            )
            .await?;
            repair
        };
        for ids in history_groups {
            let pages = intake
                .healthy(snapshot_pages(replication, jobs, ids, session))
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
                        Ok(Some(StorageValue::new(history, &cleanup)))
                    }))
                    .await?;
                if let Some(history) = history
                    && intake.project_history(history).await?
                {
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
                            prefetched.await.map_err(|_| {
                                Status::unavailable("replica archive prefetch stopped")
                            })?
                        })
                        .await?
                }
                None => (pages.expect("unpinned archive reader"), None),
            };
            download_blocks(
                replication,
                prefetched,
                jobs,
                intake,
                journal,
                progress,
                indexer.as_ref(),
            )
            .await?;
        }
        if let Some(indexer) = indexer {
            intake.healthy(indexer.finish()).await?;
        }
        Ok(repair)
    }
}
