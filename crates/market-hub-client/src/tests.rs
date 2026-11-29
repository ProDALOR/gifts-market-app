use super::*;
use market_hub_protocol::sync_blocks::BlockId;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, transport::Server};

const TOKEN: &str = "reader.private-test-secret";
type Stream<T> = tokio_stream::Iter<std::vec::IntoIter<Result<T, Status>>>;

#[derive(Clone, Default)]
struct Peer {
    mode: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    addresses: Arc<Mutex<Vec<std::net::SocketAddr>>>,
    history_reads: Arc<AtomicUsize>,
    history_started: Arc<tokio::sync::Notify>,
    release_history: Arc<tokio::sync::Notify>,
    requested_blocks: Arc<Mutex<Vec<Vec<BlockId>>>>,
}

fn authenticated<T>(request: &Request<T>) {
    assert_eq!(
        request.metadata().get("authorization").unwrap(),
        format!("Bearer {TOKEN}").as_str()
    );
}

#[tonic::async_trait]
impl w::market_read_server::MarketRead for Peer {
    type GetSnapshotManifestStream = Stream<w::SnapshotManifest>;
    type ReadSnapshotBlocksStream = Stream<w::SnapshotRows>;
    type ReadStream = Stream<w::Page>;
    type WatchStream = Stream<w::Batch>;

    async fn open_snapshot(
        &self,
        request: Request<w::Empty>,
    ) -> Result<Response<w::SnapshotSession>, Status> {
        authenticated(&request);
        if self.mode.load(Ordering::Relaxed) == 3 {
            return Err(Status::permission_denied("denied"));
        }
        self.addresses
            .lock()
            .unwrap()
            .push(request.remote_addr().unwrap());
        Ok(Response::new(w::SnapshotSession {
            token: "session".into(),
            cursor: "checkpoint".into(),
        }))
    }
    async fn get_snapshot_manifest(
        &self,
        request: Request<w::SnapshotToken>,
    ) -> Result<Response<Self::GetSnapshotManifestStream>, Status> {
        authenticated(&request);
        assert_eq!(request.into_inner().token, "session");
        if self.mode.load(Ordering::Relaxed) == 6 {
            let mut frames = (0..4)
                .map(|frame| {
                    Ok(w::SnapshotManifest {
                        cursor: "checkpoint".into(),
                        version: 1,
                        blocks: (frame * 8500..(frame + 1) * 8500)
                            .map(|day| w::SnapshotBlock {
                                id: Some(BlockId::Executions(day).into()),
                                rows: 1,
                                bytes: 50,
                                digest: vec![0; 32],
                            })
                            .collect(),
                        complete: frame == 3,
                    })
                })
                .collect::<Vec<_>>();
            frames.insert(
                1,
                Ok(w::SnapshotManifest {
                    cursor: "checkpoint".into(),
                    version: 1,
                    blocks: Vec::new(),
                    complete: false,
                }),
            );
            return Ok(Response::new(tokio_stream::iter(frames)));
        }
        let cursor = if self.mode.load(Ordering::Relaxed) == 4 {
            "wrong"
        } else {
            "checkpoint"
        };
        Ok(Response::new(tokio_stream::iter(vec![Ok(
            w::SnapshotManifest {
                cursor: cursor.into(),
                version: 1,
                blocks: vec![],
                complete: true,
            },
        )])))
    }
    async fn read_snapshot_blocks(
        &self,
        request: Request<w::SnapshotBlocksRequest>,
    ) -> Result<Response<Self::ReadSnapshotBlocksStream>, Status> {
        authenticated(&request);
        self.addresses
            .lock()
            .unwrap()
            .push(request.remote_addr().unwrap());
        let request = request.into_inner();
        assert_eq!(request.token, "session");
        if self.mode.load(Ordering::Relaxed) == 5 {
            let ids: Vec<_> = request
                .blocks
                .iter()
                .map(|id| BlockId::try_from(id).unwrap())
                .collect();
            self.requested_blocks.lock().unwrap().push(ids.clone());
            let page = |day, id: &str, complete| {
                Ok(w::SnapshotRows {
                    block: Some(BlockId::Executions(day).into()),
                    entities: vec![w::Entity {
                        entity: Some(w::entity::Entity::Order(w::Order {
                            id: id.into(),
                            mode: w::OrderMode::Executed as i32,
                            book: Some(w::BookKey {
                                venue_id: "venue".into(),
                                ..Default::default()
                            }),
                            executed_at_ms: Some(
                                day * market_hub_protocol::sync_blocks::DAY_MS + 1,
                            ),
                            ..Default::default()
                        })),
                    }],
                    complete,
                })
            };
            let frames = if ids == [BlockId::Executions(0), BlockId::Executions(1)] {
                assert!(request.resume_after.is_none());
                vec![
                    page(0, "complete", true),
                    page(1, "prefix", false),
                    Err(Status::unavailable("interrupted")),
                ]
            } else {
                assert_eq!(ids, [BlockId::Executions(1)]);
                let prefix = page(1, "prefix", false).unwrap();
                assert_eq!(
                    request.resume_after,
                    Some(
                        market_hub_protocol::sync_blocks::row_position(&prefix.entities[0])
                            .unwrap()
                    )
                );
                vec![page(1, "suffix", true)]
            };
            return Ok(Response::new(tokio_stream::iter(frames)));
        }
        assert_eq!(request.blocks.len(), 1);
        if self.mode.load(Ordering::Relaxed) == 0 {
            match BlockId::try_from(&request.blocks[0]).unwrap() {
                BlockId::Executions(_) => {
                    self.history_reads.fetch_add(1, Ordering::Relaxed);
                    self.history_started.notify_one();
                    self.release_history.notified().await;
                }
                _ => self.history_started.notified().await,
            }
        }
        let terminal = w::SnapshotRows {
            entities: vec![w::Entity {
                entity: Some(w::entity::Entity::Currency(w::Currency::default())),
            }],
            complete: self.mode.load(Ordering::Relaxed) != 1,
            block: request.blocks.into_iter().next(),
        };
        let frames = if self.mode.load(Ordering::Relaxed) == 2 {
            vec![Ok(terminal.clone()), Ok(terminal)]
        } else {
            vec![Ok(terminal)]
        };
        Ok(Response::new(tokio_stream::iter(frames)))
    }
    async fn close_snapshot(
        &self,
        request: Request<w::SnapshotToken>,
    ) -> Result<Response<w::Empty>, Status> {
        authenticated(&request);
        assert_eq!(request.into_inner().token, "session");
        self.closed.fetch_add(1, Ordering::Relaxed);
        Ok(Response::new(w::Empty {}))
    }
    async fn watch(
        &self,
        request: Request<w::WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        authenticated(&request);
        let request = request.into_inner();
        assert_eq!(request.after_cursor, "checkpoint");
        assert!(request.selection.is_none());
        Ok(Response::new(tokio_stream::iter(vec![Ok(w::Batch {
            cursor: request.after_cursor,
            changes: vec![],
        })])))
    }
    async fn read(&self, _: Request<w::ReadRequest>) -> Result<Response<Self::ReadStream>, Status> {
        panic!("snapshot sync must not use Read")
    }
    async fn books(&self, _: Request<w::BooksRequest>) -> Result<Response<w::BooksPage>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

#[tokio::test]
async fn sync_authenticates_the_session_and_watch_and_releases_it_on_drop() {
    let peer = Peer::default();
    let (hub, stop, server) = start_peer(&peer).await;
    let session = hub.open_snapshot().await.unwrap();
    assert_eq!(session.manifest().await.unwrap().cursor, session.cursor());
    let mut watch = hub.watch(session.cursor().into()).await.unwrap();
    assert_eq!(watch.message().await.unwrap().unwrap().cursor, "checkpoint");
    drop(watch);
    let mut rows = session.read(vec![BlockId::Catalog, BlockId::Executions(0)]);
    assert!(rows.next().await.unwrap().is_some());
    assert_eq!(peer.history_reads.load(Ordering::Relaxed), 1);
    peer.release_history.notify_one();
    assert!(rows.next().await.unwrap().is_some());
    assert!(rows.next().await.unwrap().is_none());
    assert_eq!(peer.history_reads.load(Ordering::Relaxed), 1);
    let addresses: std::collections::BTreeSet<_> =
        peer.addresses.lock().unwrap().iter().copied().collect();
    assert_eq!(addresses.len(), 3);
    drop(rows);
    tokio::time::timeout(Duration::from_secs(2), async {
        while peer.closed.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    for mode in [1, 2] {
        peer.mode.store(mode, Ordering::Relaxed);
        let mut rows = hub
            .open_snapshot()
            .await
            .unwrap()
            .read(vec![BlockId::Catalog]);
        rows.next().await.unwrap().unwrap();
        assert_eq!(rows.next().await.unwrap_err().code(), tonic::Code::DataLoss);
    }
    peer.mode.store(3, Ordering::Relaxed);
    assert_eq!(
        hub.open_snapshot().await.err().unwrap().code(),
        tonic::Code::PermissionDenied
    );
    peer.mode.store(4, Ordering::Relaxed);
    assert_eq!(
        hub.open_snapshot()
            .await
            .unwrap()
            .manifest()
            .await
            .unwrap_err()
            .code(),
        tonic::Code::DataLoss
    );
    stop.cancel();
    server.await.unwrap().unwrap();
}

async fn start_peer(
    peer: &Peer,
) -> (
    HubClient,
    CancellationToken,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = HubClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        TOKEN.into(),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(
        Server::builder()
            .add_service(
                w::market_read_server::MarketReadServer::new(peer.clone())
                    .max_encoding_message_size(1024 * 1024),
            )
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(listener),
                stop.clone().cancelled_owned(),
            ),
    );
    (hub, stop, server)
}

#[tokio::test]
async fn sync_reads_large_manifests_and_resumes_only_unfinished_blocks() {
    let peer = Peer::default();
    let (hub, stop, server) = start_peer(&peer).await;
    peer.mode.store(6, Ordering::Relaxed);
    let session = hub.open_snapshot().await.unwrap();
    let manifest = session.manifest().await.unwrap();
    assert_eq!(manifest.blocks.len(), 34_000);
    peer.mode.store(5, Ordering::Relaxed);
    let mut rows = session.read(vec![BlockId::Executions(0), BlockId::Executions(1)]);
    let mut seen = Vec::new();
    while let Some(frame) = rows.next().await.unwrap() {
        for row in frame.entities {
            let Some(w::entity::Entity::Order(order)) = row.entity else {
                panic!("test row")
            };
            seen.push(order.id);
        }
    }
    assert_eq!(seen, ["complete", "prefix", "suffix"]);
    assert_eq!(
        *peer.requested_blocks.lock().unwrap(),
        [
            vec![BlockId::Executions(0), BlockId::Executions(1)],
            vec![BlockId::Executions(1)]
        ]
    );
    drop(rows);
    stop.cancel();
    server.await.unwrap().unwrap();
}
#[tokio::test]
async fn source_binding_survives_token_rotation_and_never_contains_the_secret() {
    let client = HubClient::new("http://127.0.0.1:50051".into(), TOKEN.into()).unwrap();
    let rotated = HubClient::new(
        "http://127.0.0.1:50051".into(),
        "reader.rotated-private-secret".into(),
    )
    .unwrap();
    assert_eq!(client.source(), "http://127.0.0.1:50051|reader");
    assert_eq!(client.source(), rotated.source());
    assert!(client.auth.is_sensitive());
    for endpoint in [
        "https://example.com",
        "http://user:secret@example.com",
        "http://example.com/path",
        "http://example.com/?token=secret",
    ] {
        let error = HubClient::new(endpoint.into(), TOKEN.into()).err().unwrap();
        assert!(!error.to_string().contains("secret"));
    }
    for token in [
        "missing_separator",
        "bad id.private-secret",
        "reader.",
        "reader.private\nsecret",
    ] {
        let error = HubClient::new("http://127.0.0.1:50051".into(), token.into())
            .err()
            .unwrap();
        assert!(!error.to_string().contains(token));
    }
}
