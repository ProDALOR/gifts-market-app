//! Build unpublished book partitions from the same pinned read transaction as the checkpoint.
use super::*;
use crate::{
    book_index::{RestoredBooks, RestoredOrder},
    types::EntityKind,
};
use market_hub_protocol::sync_blocks::{BlockId, ManifestBuilder};
use std::{
    hash::RandomState,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

const ROWS_PER_WORKER: u64 = 16_384;
const WORKER_BATCH_ROWS: usize = 256;
const WORKER_BATCH_BYTES: usize = 256 * 1024;
type Payload = redb::AccessGuard<'static, &'static [u8]>;
type Job = (RestoredOrder, Payload);

pub(super) const RESTORE_SAMPLE_STRIDE: usize = 64;

#[derive(Default)]
pub(super) struct RestoreTimings {
    pub(super) restored: usize,
    pub(super) payload_bytes: u64,
    pub(super) samples: usize,
    table_open: Duration,
    pub(super) read: Duration,
    pub(super) decode: Duration,
    pub(super) identity: Duration,
    pub(super) indexes: Duration,
    worker_time: Duration,
    worker_wait: Duration,
    workers: usize,
}

impl RestoreTimings {
    fn split(sample: &mut Option<Instant>, phase: &mut Duration) {
        if let Some(started) = sample {
            let now = Instant::now();
            *phase += now.duration_since(*started);
            *started = now;
        }
    }

    pub(super) fn estimate_ms(&self, sampled: Duration) -> u128 {
        sampled.as_nanos() * self.restored as u128 / self.samples.max(1) as u128 / 1_000_000
    }

    fn log(&self, rows: u64, elapsed: Duration, message: &'static str) {
        tracing::info!(
            rows,
            restored = self.restored,
            payload_bytes = self.payload_bytes,
            elapsed_ms = elapsed.as_millis(),
            table_open_ms = self.table_open.as_millis(),
            samples = self.samples,
            sample_stride = RESTORE_SAMPLE_STRIDE,
            row_read_estimated_ms = self.estimate_ms(self.read),
            protobuf_decode_estimated_ms = self.estimate_ms(self.decode),
            identity_check_estimated_ms = self.estimate_ms(self.identity),
            index_build_estimated_ms = self.estimate_ms(self.indexes),
            partition_workers = self.workers,
            partition_worker_ms = self.worker_time.as_millis(),
            partition_queue_wait_ms = self.worker_wait.as_millis(),
            "{message}"
        );
    }
}

pub(crate) struct RestoredState {
    pub state: State,
    pub current_blocks: Option<Vec<w::SnapshotBlock>>,
    #[cfg(test)]
    pub(super) timings: RestoreTimings,
}

impl Snapshot {
    pub fn state(&self) -> Result<State, Status> {
        self.restore(&|| Ok(()), false, None)
            .map(|restored| restored.state)
    }

    pub(crate) fn restore_with_manifest(
        &self,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<RestoredState, Status> {
        self.restore(check, true, None)
    }

    pub(super) fn restore(
        &self,
        check: &impl Fn() -> Result<(), Status>,
        warm_manifest: bool,
        workers: Option<usize>,
    ) -> Result<RestoredState, Status> {
        check()?;
        let started = Instant::now();
        let table = self.read.open_table(CURRENT).map_err(failure)?;
        let rows = table.len().map_err(failure)?;
        let workers = workers.unwrap_or_else(|| {
            thread::available_parallelism()
                .map_or(1, usize::from)
                .saturating_sub(1)
                .clamp(1, 6)
                .min(rows.div_ceil(ROWS_PER_WORKER).clamp(1, 6) as usize)
        });
        let mut timings = RestoreTimings {
            table_open: started.elapsed(),
            workers,
            ..Default::default()
        };
        tracing::info!(rows, workers, "restoring replica state and order indexes");
        let mut state = State::default();
        let mut manifest = warm_manifest.then(ManifestBuilder::default);
        let mut build = RestoreScan {
            table,
            rows,
            started,
            check,
            timings: &mut timings,
        };
        let mut worker_blocks = Vec::new();
        if workers == 1 {
            build.scan(|key, entity, payload| {
                hash_row(&mut manifest, &entity, payload.value());
                state.insert_restored(key, entity)
            })?;
        } else {
            let (books, build_ms, wait) =
                build.parallel(&mut state, &mut manifest, workers, warm_manifest)?;
            timings.worker_time = build_ms;
            timings.worker_wait = wait;
            for books in books {
                check()?;
                state
                    .books_for_restore()
                    .install_restored(books, manifest.as_ref().map(|_| &mut worker_blocks));
            }
        }
        let current_blocks = manifest.and_then(|manifest| {
            worker_blocks.extend(manifest.finish());
            let identified: Option<Vec<_>> = worker_blocks
                .into_iter()
                .map(|row| Some((BlockId::try_from(row.id.as_ref()?).ok()?, row)))
                .collect();
            let mut identified = identified?;
            identified.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Some(identified.into_iter().map(|(_, row)| row).collect())
        });
        check()?;
        timings.log(rows, started.elapsed(), "replica state restored");
        Ok(RestoredState {
            state,
            current_blocks,
            #[cfg(test)]
            timings,
        })
    }
}

fn hash_row(manifest: &mut Option<ManifestBuilder>, entity: &w::Entity, payload: &[u8]) {
    if let Some(builder) = manifest {
        match BlockId::of_entity(entity) {
            Ok(block) => builder.push(block, payload),
            // Restore keeps supporting legacy executed rows in CURRENT. Leave
            // unusual payloads to the ordinary manifest validation path.
            Err(_) => *manifest = None,
        }
    }
}

struct RestoreScan<'a, F> {
    table: redb::ReadOnlyTable<Identity<'static>, &'static [u8]>,
    rows: u64,
    started: Instant,
    check: &'a F,
    timings: &'a mut RestoreTimings,
}

impl<F: Fn() -> Result<(), Status>> RestoreScan<'_, F> {
    fn scan(
        &mut self,
        mut build: impl FnMut(Key, w::Entity, Payload) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let mut entries = self.table.range::<Identity<'_>>(..).map_err(failure)?;
        let mut progress = Instant::now();
        let timings = &mut self.timings;
        loop {
            let mut sample = timings
                .restored
                .is_multiple_of(RESTORE_SAMPLE_STRIDE)
                .then(Instant::now);
            let Some(row) = entries.next() else { break };
            (self.check)()?;
            let (stored, payload) = row.map_err(failure)?;
            RestoreTimings::split(&mut sample, &mut timings.read);
            let entity = w::Entity::decode(payload.value()).map_err(failure)?;
            RestoreTimings::split(&mut sample, &mut timings.decode);
            let key = state::entity_key(&entity)?;
            if key.stored() != stored.value() {
                return Err(Status::data_loss(
                    "stored entity identity does not match payload",
                ));
            }
            RestoreTimings::split(&mut sample, &mut timings.identity);
            let bytes = payload.value().len() as u64;
            build(key, entity, payload)?;
            RestoreTimings::split(&mut sample, &mut timings.indexes);
            timings.samples += usize::from(sample.is_some());
            timings.restored += 1;
            timings.payload_bytes += bytes;
            if timings.restored.is_multiple_of(10_000)
                && progress.elapsed() >= Duration::from_secs(5)
            {
                timings.log(
                    self.rows,
                    self.started.elapsed(),
                    "replica state restore progress",
                );
                progress = Instant::now();
            }
        }
        Ok(())
    }

    fn parallel(
        &mut self,
        state: &mut State,
        manifest: &mut Option<ManifestBuilder>,
        workers: usize,
        warm_manifest: bool,
    ) -> Result<(Vec<RestoredBooks>, Duration, Duration), Status> {
        let cancelled = AtomicBool::new(false);
        let hash = RandomState::new();
        thread::scope(|scope| {
            let mut queues = Vec::with_capacity(workers);
            let mut handles = Vec::with_capacity(workers);
            for index in 0..workers {
                let (send, receive) = mpsc::sync_channel::<Vec<Job>>(2);
                let cancelled = &cancelled;
                let thread = thread::Builder::new()
                    .name(format!("replica-book-restore-{index}"))
                    .spawn_scoped(scope, move || {
                        build_books(receive, cancelled, warm_manifest)
                    })
                    .map_err(failure)?;
                queues.push(RestoreQueue {
                    send,
                    batch: Vec::with_capacity(WORKER_BATCH_ROWS),
                    bytes: 0,
                });
                handles.push(thread);
            }
            let mut wait = Duration::ZERO;
            let result = self
                .scan(|key, entity, payload| {
                    if key.kind == EntityKind::Order
                        && state::order(&entity)
                            .is_some_and(|order| order.mode != w::OrderMode::Executed as i32)
                    {
                        let order = state.books_for_restore().reserve_restored(key, entity)?;
                        queues[order.worker(&hash, workers)].push((order, payload), &mut wait)
                    } else {
                        hash_row(manifest, &entity, payload.value());
                        state.insert_restored(key, entity)
                    }
                })
                .and_then(|()| {
                    for queue in &mut queues {
                        (self.check)()?;
                        queue.flush(&mut wait)?;
                    }
                    Ok(())
                });
            if result.is_err() {
                cancelled.store(true, Ordering::Relaxed);
            }
            drop(queues);
            let mut books = Vec::with_capacity(workers);
            let mut work = Duration::ZERO;
            let mut worker_error = None;
            for worker in handles {
                match worker.join() {
                    Ok(Ok((built, elapsed))) => {
                        books.push(built);
                        work += elapsed;
                    }
                    Ok(Err(error)) => {
                        worker_error.get_or_insert(error);
                    }
                    Err(_) => {
                        worker_error.get_or_insert_with(|| {
                            Status::internal("book restore worker panicked")
                        });
                    }
                }
            }
            if let Some(error) = worker_error {
                return Err(error);
            }
            result?;
            Ok((books, work, wait))
        })
    }
}

struct RestoreQueue {
    send: mpsc::SyncSender<Vec<Job>>,
    batch: Vec<Job>,
    bytes: usize,
}
impl RestoreQueue {
    fn push(&mut self, job: Job, wait: &mut Duration) -> Result<(), Status> {
        self.bytes += job.1.value().len();
        self.batch.push(job);
        if self.batch.len() == WORKER_BATCH_ROWS || self.bytes >= WORKER_BATCH_BYTES {
            self.flush(wait)?;
        }
        Ok(())
    }
    fn flush(&mut self, wait: &mut Duration) -> Result<(), Status> {
        if !self.batch.is_empty() {
            let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(WORKER_BATCH_ROWS));
            let started = Instant::now();
            self.send
                .send(batch)
                .map_err(|_| Status::unavailable("book restore worker stopped"))?;
            *wait += started.elapsed();
            self.bytes = 0;
        }
        Ok(())
    }
}
fn build_books(
    receive: mpsc::Receiver<Vec<Job>>,
    cancelled: &AtomicBool,
    warm_manifest: bool,
) -> Result<(RestoredBooks, Duration), Status> {
    let mut work = Duration::ZERO;
    let mut books = RestoredBooks::default();
    for batch in receive {
        let started = Instant::now();
        for (order, payload) in batch {
            if cancelled.load(Ordering::Relaxed) {
                return Ok((books, work));
            }
            books.push(order, warm_manifest.then(|| payload.value()))?;
        }
        work += started.elapsed();
    }
    Ok((books, work))
}
