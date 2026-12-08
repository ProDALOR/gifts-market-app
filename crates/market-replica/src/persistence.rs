//! Ordered bounded writes. Replication waits for capacity on its storage worker.
use crate::storage::{Snapshot, Store};
use market_hub_protocol::wire as w;
use prost::Message;
use std::sync::{Arc, mpsc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::Status;
const MAX_JOBS: usize = 256;
const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) struct Completed {
    pub sequence: u64,
    pub snapshot: Result<Snapshot, Status>,
    _permits: Vec<OwnedSemaphorePermit>,
}
struct Write {
    sequence: u64,
    batches: Vec<w::Batch>,
    permits: Vec<OwnedSemaphorePermit>,
}
pub(super) struct Persistence {
    sender: Option<mpsc::Sender<Write>>,
    worker: Option<std::thread::JoinHandle<()>>,
    completed: mpsc::Receiver<Completed>,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    sequence: u64,
    panicked: bool,
}
impl Persistence {
    pub fn new(store: Store) -> Result<Self, Status> {
        let (sender, receiver) = mpsc::channel::<Write>();
        let (complete, completed) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("replica-persistence".into())
            .spawn(move || {
                while let Ok(mut write) = receiver.recv() {
                    while let Ok(next) = receiver.try_recv() {
                        write.sequence = next.sequence;
                        write.batches.extend(next.batches);
                        write.permits.extend(next.permits);
                    }
                    let last = write.batches.last().expect("nonempty write");
                    let snapshot = store
                        .apply(
                            write.batches.iter().flat_map(|batch| &batch.changes),
                            Some(&last.cursor),
                        )
                        .inspect(|applied| {
                            let elapsed = applied.timings.wait
                                + applied.timings.write
                                + applied.timings.commit;
                            if elapsed >= std::time::Duration::from_secs(1) {
                                tracing::info!(
                                    deliveries = write.batches.len(),
                                    wait_ms = applied.timings.wait.as_millis(),
                                    write_ms = applied.timings.write.as_millis(),
                                    commit_ms = applied.timings.commit.as_millis(),
                                    "replica persistence batch completed"
                                );
                            }
                        })
                        .map_err(|error| {
                            tracing::error!(
                                commit_attempted = error.commit_attempted,
                                "replica background commit failed"
                            );
                            error.status
                        })
                        .and_then(|_| store.snapshot());
                    let failed = snapshot.is_err();
                    if complete
                        .send(Completed {
                            sequence: write.sequence,
                            snapshot,
                            _permits: write.permits,
                        })
                        .is_err()
                        || failed
                    {
                        break;
                    }
                }
            })
            .map_err(|error| {
                Status::unavailable(format!("cannot start replica persistence: {error}"))
            })?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            completed,
            slots: Arc::new(Semaphore::new(MAX_JOBS)),
            bytes: Arc::new(Semaphore::new(MAX_BYTES)),
            sequence: 0,
            panicked: false,
        })
    }
    pub fn next_sequence(&self) -> Result<u64, Status> {
        self.sequence
            .checked_add(1)
            .ok_or_else(|| Status::resource_exhausted("persistence sequence exhausted"))
    }
    pub fn weight(batches: &[w::Batch]) -> Result<u32, Status> {
        let bytes = batches
            .iter()
            .map(|batch| batch.encoded_len() + 512 + batch.changes.len() * 256)
            .sum::<usize>()
            .max(1);
        if bytes > MAX_BYTES {
            return Err(Status::resource_exhausted(
                "replica persistence group exceeds byte limit",
            ));
        }
        Ok(bytes as u32)
    }
    pub fn has_capacity(&self, bytes: u32) -> bool {
        self.slots.available_permits() > 0 && self.bytes.available_permits() >= bytes as usize
    }
    pub fn wait_completed(&self) -> Result<Completed, Status> {
        self.completed
            .recv()
            .map_err(|_| Status::unavailable("replica persistence worker stopped"))
    }
    pub fn submit(&mut self, batches: Vec<w::Batch>, bytes: u32) -> Result<u64, Status> {
        let permits = vec![
            self.slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| Status::resource_exhausted("replica persistence queue is full"))?,
            self.bytes
                .clone()
                .try_acquire_many_owned(bytes)
                .map_err(|_| {
                    Status::resource_exhausted("replica persistence byte limit reached")
                })?,
        ];
        let sequence = self.next_sequence()?;
        self.sender
            .as_ref()
            .ok_or_else(|| Status::unavailable("replica persistence stopped"))?
            .send(Write {
                sequence,
                batches,
                permits,
            })
            .map_err(|_| Status::unavailable("replica persistence stopped"))?;
        self.sequence = sequence;
        Ok(sequence)
    }
    pub fn completed(&self) -> Result<Option<Completed>, Status> {
        if self.panicked {
            return Err(Status::unavailable("replica persistence worker panicked"));
        }
        match self.completed.try_recv() {
            Ok(completed) => Ok(Some(completed)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) if self.worker.is_none() => Ok(None),
            Err(_) => Err(Status::unavailable("replica persistence worker stopped")),
        }
    }
    pub fn finish(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            self.panicked = worker.join().is_err();
        }
    }
}
impl Drop for Persistence {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_writes_are_bounded_and_shutdown_drains_the_ordered_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(
            &directory.path().join("replica.redb"),
            "bounded-persistence",
        )
        .unwrap();
        let blocked = store.hold_write_for_test();
        let mut persistence = Persistence::new(store.clone()).unwrap();
        let mut submit = |cursor: String| {
            let batches = vec![w::Batch {
                cursor,
                changes: vec![],
            }];
            let weight = Persistence::weight(&batches).unwrap();
            persistence.submit(batches, weight)
        };
        for sequence in 0..MAX_JOBS {
            submit(format!("c{sequence}")).unwrap();
        }
        assert_eq!(
            submit("overflow".into()).unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
        assert!(store.cursor().unwrap().is_empty());
        drop(blocked);
        persistence.finish();
        while let Some(completed) = persistence.completed().unwrap() {
            completed.snapshot.as_ref().unwrap();
        }
        assert_eq!(persistence.slots.available_permits(), MAX_JOBS);
        assert_eq!(persistence.bytes.available_permits(), MAX_BYTES);
        assert_eq!(store.cursor().unwrap(), format!("c{}", MAX_JOBS - 1));
    }
    #[test]
    fn upstream_byte_pressure_waits_and_applies_the_same_delivery_once() {
        use crate::{
            ReplicaWriter,
            test_support::{catalog, entity, order, upsert},
        };
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "upstream-pressure").unwrap();
        let mut snapshot = writer.begin_snapshot().unwrap();
        snapshot.append(&catalog()).unwrap();
        writer
            .install_snapshot(snapshot.finish("initial").unwrap())
            .unwrap();
        let reader = writer.reader();
        let store = writer.store.clone();
        let blocked = store.hold_write_for_test();
        let mut row = order("listing", "1", None);
        row.meta.insert("payload".into(), "x".repeat(600 * 1024));
        let change = upsert(entity(w::entity::Entity::Order(row)));
        let frame = |n| {
            vec![w::Batch {
                cursor: format!("c{n:03}"),
                changes: vec![change.clone()],
            }]
        };
        let weight = Persistence::weight(&frame(0)).unwrap();
        let count = MAX_BYTES / weight as usize;
        assert!(count < MAX_JOBS);
        for n in 0..count {
            writer.apply_upstream(frame(n)).unwrap();
        }
        assert!(
            writer
                .persistence
                .as_ref()
                .unwrap()
                .slots
                .available_permits()
                > 0
        );
        assert!(!writer.persistence.as_ref().unwrap().has_capacity(weight));

        let pending = frame(count);
        let last = pending[0].cursor.clone();
        let (entered, started) = mpsc::channel();
        let (done, applied) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered.send(()).unwrap();
            let result = writer.apply_upstream(pending);
            done.send(result).unwrap();
            writer.finish_persistence().unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = applied.recv_timeout(Duration::from_millis(30));
        let before = reader.cursor().unwrap();
        drop(blocked);
        assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
        assert_eq!(before, format!("c{:03}", count - 1));
        applied
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert_eq!(reader.cursor().unwrap(), last);
        assert_eq!(store.cursor().unwrap(), last);
    }
}
