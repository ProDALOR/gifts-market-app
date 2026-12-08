//! End-to-end initial sync against a streaming hub on loopback.
use super::*;
use crate::{
    ReplicaReader, ReplicaRuntime, ReplicaWriter,
    test_support::{catalog, entity, order},
};
use market_hub_protocol::sync_blocks::{self, BlockId, ManifestBuilder};
use std::collections::BTreeMap;
use tokio::sync::Notify;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response};

type Frames<T> = std::pin::Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[derive(Clone)]
struct Fixture {
    manifest: w::SnapshotManifest,
    blocks: Arc<BTreeMap<BlockId, Vec<w::Entity>>>,
}
impl Fixture {
    fn new(days: i64, per_day: usize) -> Self {
        Self::for_days(1..=days, per_day)
    }

    fn for_days(days: impl IntoIterator<Item = i64>, per_day: usize) -> Self {
        let mut blocks = BTreeMap::<BlockId, Vec<_>>::new();
        for change in catalog() {
            let Some(w::change::Change::Upsert(row)) = change.change else {
                unreachable!()
            };
            blocks.entry(BlockId::Catalog).or_default().push(row);
        }
        for day in days {
            let sales = (0..per_day)
                .map(|i| {
                    let time = day * sync_blocks::DAY_MS + i as i64;
                    let mut sale = order(
                        &format!("sale-{day}-{i:05}"),
                        &(1 + i % 97).to_string(),
                        Some(time),
                    );
                    for (trait_name, modulus) in
                        [("tg.model", 64), ("tg.backdrop", 16), ("tg.pattern", 128)]
                    {
                        sale.attributes.insert(
                            trait_name.into(),
                            w::AttributePredicate {
                                predicate: Some(w::attribute_predicate::Predicate::Eq(
                                    w::AttributeValue {
                                        value: Some(w::attribute_value::Value::OptionId(format!(
                                            "option-{}",
                                            i % modulus
                                        ))),
                                    },
                                )),
                            },
                        );
                    }
                    entity(w::entity::Entity::Order(sale))
                })
                .collect();
            blocks.insert(BlockId::Executions(day), sales);
        }
        let mut digest = ManifestBuilder::default();
        let mut encoded = Vec::new();
        for rows in blocks.values_mut() {
            rows.sort_by_key(|row| {
                let position = sync_blocks::row_position(row).unwrap();
                (
                    position.executed_at_ms,
                    crate::state::entity_key(row).unwrap(),
                )
            });
            for row in rows {
                digest.push_entity(row, &mut encoded).unwrap();
            }
        }
        Self {
            manifest: w::SnapshotManifest {
                cursor: "pinned".into(),
                version: sync_blocks::VERSION,
                blocks: digest.finish(),
                complete: true,
            },
            blocks: Arc::new(blocks),
        }
    }
}

struct Peer {
    fixture: Fixture,
    blocked_day: Option<(i64, Arc<Notify>)>,
}
#[tonic::async_trait]
impl w::market_read_server::MarketRead for Peer {
    type GetSnapshotManifestStream = Frames<w::SnapshotManifest>;
    type ReadSnapshotBlocksStream = Frames<w::SnapshotRows>;
    type ReadStream = Frames<w::Page>;
    type WatchStream = Frames<w::Batch>;

    async fn open_snapshot(
        &self,
        _: Request<w::Empty>,
    ) -> Result<Response<w::SnapshotSession>, Status> {
        Ok(Response::new(w::SnapshotSession {
            token: "test".into(),
            cursor: "pinned".into(),
        }))
    }
    async fn close_snapshot(
        &self,
        _: Request<w::SnapshotToken>,
    ) -> Result<Response<w::Empty>, Status> {
        Ok(Response::new(w::Empty {}))
    }
    async fn get_snapshot_manifest(
        &self,
        _: Request<w::SnapshotToken>,
    ) -> Result<Response<Self::GetSnapshotManifestStream>, Status> {
        Ok(Response::new(Box::pin(tokio_stream::once(Ok(self
            .fixture
            .manifest
            .clone())))))
    }
    async fn read_snapshot_blocks(
        &self,
        request: Request<w::SnapshotBlocksRequest>,
    ) -> Result<Response<Self::ReadSnapshotBlocksStream>, Status> {
        let request = request.into_inner();
        assert!(request.resume_after.is_none());
        let blocks = self.fixture.blocks.clone();
        let blocked_day = self.blocked_day.clone();
        let lanes = futures_util::stream::iter(request.blocks).then(move |wire| {
            let blocks = blocks.clone();
            let blocked_day = blocked_day.clone();
            async move {
                let id = BlockId::try_from(&wire).unwrap();
                if let Some((day, release)) = blocked_day
                    && id == BlockId::Executions(day)
                {
                    release.notified().await;
                }
                let len = blocks[&id].len();
                futures_util::stream::iter((0..len).step_by(500).map(move |start| {
                    let end = (start + 500).min(len);
                    Ok(w::SnapshotRows {
                        block: Some(wire.clone()),
                        entities: blocks[&id][start..end].to_vec(),
                        complete: end == len,
                    })
                }))
            }
        });
        Ok(Response::new(Box::pin(lanes.flatten())))
    }
    async fn watch(
        &self,
        _: Request<w::WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let delivery = w::Batch {
            cursor: "live".into(),
            changes: Vec::new(),
        };
        Ok(Response::new(Box::pin(
            tokio_stream::once(Ok(delivery)).chain(tokio_stream::pending()),
        )))
    }
    async fn read(&self, _: Request<w::ReadRequest>) -> Result<Response<Self::ReadStream>, Status> {
        Err(Status::unimplemented("unused"))
    }
    async fn books(&self, _: Request<w::BooksRequest>) -> Result<Response<w::BooksPage>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

async fn serve_peer(
    peer: Peer,
) -> (
    HubClient,
    CancellationToken,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = HubClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        "test.private-token".into(),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(w::market_read_server::MarketReadServer::new(peer))
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(listener),
                stop.clone().cancelled_owned(),
            ),
    );
    (hub, stop, server)
}

struct SyncRun {
    reader: ReplicaReader,
    writer: Arc<Mutex<ReplicaWriter>>,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    worker: tokio::task::JoinHandle<Result<(), Status>>,
    started: Instant,
}
impl SyncRun {
    async fn start(directory: &std::path::Path, peer: Peer, baseline: bool) -> Self {
        let runtime = ReplicaRuntime::open(directory, "sync-benchmark")
            .await
            .unwrap();
        let writer = runtime.replication.writer.clone();
        writer.lock().unwrap().small_index_batches = baseline;
        let (hub, stop, server) = serve_peer(peer).await;
        let started = Instant::now();
        let worker = tokio::spawn(runtime.replication.run(hub, stop.clone()));
        Self {
            reader: runtime.reader,
            writer,
            stop,
            server,
            worker,
            started,
        }
    }

    async fn finish(self) -> (Duration, (u64, u64)) {
        tokio::time::timeout(
            Duration::from_secs(120),
            self.reader
                .status_updates()
                .wait_for(|status| status.state == SyncState::Live),
        )
        .await
        .unwrap()
        .unwrap();
        let elapsed = self.started.elapsed();
        assert_eq!(self.reader.cursor().unwrap(), "live");
        assert!(self.reader.status().archive.is_none());
        let counts = self
            .reader
            .view()
            .unwrap()
            .execution_snapshot()
            .unwrap()
            .history_index_counts();
        self.stop.cancel();
        self.worker.await.unwrap().unwrap();
        self.server.await.unwrap().unwrap();
        (elapsed, counts)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn full_watch_journal_defers_checkpoint_and_reuses_verified_blocks_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = ReplicaRuntime::open(dir.path(), "journal-rebase")
        .await
        .unwrap();
    let replication = runtime.replication;
    let jobs = StorageJobs::new().unwrap();
    let (hub, stop, server) = serve_peer(Peer {
        fixture: Fixture::new(2, crate::limits::MAX_SNAPSHOT_ROWS),
        blocked_day: None,
    })
    .await;
    let mut progress = BootstrapProgress::new();
    let mut recovery = Recovery::Bootstrap;
    let Err(error) =
        bootstrap_inner(&replication, &hub, &jobs, &mut recovery, &mut progress, 0).await
    else {
        panic!("a checkpoint requires a complete Watch journal");
    };
    assert_eq!(
        error.metadata().get("market-replica-phase").unwrap(),
        "snapshot.rebase"
    );
    assert_eq!(
        progress.snapshot.executions,
        2 * crate::limits::MAX_SNAPSHOT_ROWS as u64
    );

    jobs.drain().await;
    jobs.reopen();
    {
        let writer = replication.writer.lock().unwrap();
        assert_eq!(writer.cursor().unwrap(), "");
        assert!(writer.sync_download.is_some());
        writer.abort_active_recovery().unwrap();
    }
    let mut retry = BootstrapProgress::new();
    let stream = bootstrap_inner(
        &replication,
        &hub,
        &jobs,
        &mut recovery,
        &mut retry,
        crate::limits::MAX_BOOTSTRAP_JOURNAL_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(
        retry.rows, 0,
        "the fresh snapshot reuses unchanged verified rows"
    );
    {
        let writer = replication.writer.lock().unwrap();
        assert_eq!(writer.cursor().unwrap(), "pinned");
        assert!(writer.sync_download.is_none());
    }
    drop(stream);
    jobs.shutdown().await;
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn verified_day_is_indexed_while_the_next_day_is_still_downloading() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let run = SyncRun::start(
        dir.path(),
        Peer {
            fixture: Fixture::new(2, crate::limits::MAX_SNAPSHOT_ROWS),
            blocked_day: Some((2, release.clone())),
        },
        false,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if run
                .writer
                .lock()
                .unwrap()
                .sync_download
                .as_ref()
                .is_some_and(|stage| {
                    stage.indexed_rows(1) == crate::limits::MAX_SNAPSHOT_ROWS as u64
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        run.writer
            .lock()
            .unwrap()
            .sync_download
            .as_ref()
            .unwrap()
            .indexed_rows(2),
        0
    );
    assert_eq!(run.reader.status().state, SyncState::Syncing);
    release.notify_one();
    assert_eq!(run.finish().await.1, (48_000, 16_000));
}

#[cfg(unix)]
#[tokio::test]
async fn recent_sales_are_readable_while_older_months_are_still_downloading() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let run = SyncRun::start(
        dir.path(),
        Peer {
            fixture: Fixture::for_days([1, 31, 60, 90], 1),
            blocked_day: Some((31, release.clone())),
        },
        false,
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(10),
        run.reader.status_updates().wait_for(|status| {
            status.ready
                && status
                    .archive
                    .is_some_and(|archive| archive.earliest_available_at.is_some())
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let status = run.reader.status();
    assert_eq!(status.state, SyncState::Syncing);
    assert!(status.active_live);
    let archive = status.archive.unwrap();
    assert_eq!(archive.downloaded_rows, 1);
    assert_eq!(archive.total_rows, 4);
    assert_eq!(
        archive.earliest_available_at,
        Some(90 * sync_blocks::DAY_MS)
    );
    {
        let view = run.reader.view().unwrap();
        let history = view.execution_snapshot().unwrap();
        assert_eq!(history.history_index_counts(), (6, 2));
        assert_eq!(view.cursor, "live");
    }
    {
        let writer = run.writer.lock().unwrap();
        assert!(writer.store.is_empty_replica().unwrap());
    }
    release.notify_one();
    assert_eq!(run.finish().await.1, (24, 8));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual full initial sync comparison over loopback"]
async fn initial_full_sync_benchmark() {
    const DAYS: i64 = 64;
    let sales_per_day = std::env::var("MARKET_SYNC_BENCH_SALES_PER_DAY")
        .map_or(16_000, |value| value.parse::<usize>().unwrap());
    let sales = DAYS as u64 * sales_per_day as u64;
    let fixture = Fixture::new(DAYS, sales_per_day);
    let mut baseline = Vec::new();
    let mut batched = Vec::new();
    for _ in 0..3 {
        for mode in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let run = SyncRun::start(
                dir.path(),
                Peer {
                    fixture: fixture.clone(),
                    blocked_day: None,
                },
                mode,
            )
            .await;
            let (sample, counts) = run.finish().await;
            println!(
                "sample {}: {sample:?}",
                if mode { "baseline" } else { "batched" }
            );
            assert_eq!(counts, (sales * 6, sales * 2));
            if mode { &mut baseline } else { &mut batched }.push(sample);
        }
    }
    for (name, mut samples) in [
        ("4,000 rows without month prefetch", baseline),
        ("8,000 rows with month prefetch", batched),
    ] {
        samples.sort_unstable();
        println!(
            "full initial sync ({sales} sales), {name}: median={:?}; samples={samples:?}",
            samples[1]
        );
    }
}
