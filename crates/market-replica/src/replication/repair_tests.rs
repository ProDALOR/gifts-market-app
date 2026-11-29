use super::*;
use crate::{
    ReplicaWriter,
    test_support::{catalog, entity, order, order_entity, upsert},
};
use execution_blocks::DAY_MS;

fn row(id: &str, price: &str, time: Option<i64>) -> w::Change {
    upsert(entity(w::entity::Entity::Order(order(id, price, time))))
}

#[test]
fn plan_reuses_matching_days_even_for_large_repairs() {
    let mut digest = execution_blocks::BlockDigest::new(1);
    digest.push(b"execution");
    let kept = digest.finish();
    let manifest = |blocks| w::ExecutionManifest {
        cursor: "pinned".into(),
        version: execution_blocks::VERSION,
        blocks,
    };
    let unchanged = RepairPlan::new(std::slice::from_ref(&kept), manifest(vec![kept.clone()]))
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.reused, 1);
    assert!(unchanged.days().is_empty());
    assert!(unchanged.remove_days.is_empty());

    let mut digest = execution_blocks::BlockDigest::new(2);
    digest.push(b"backfill");
    let mut changed = digest.finish();
    let plan = RepairPlan::new(
        std::slice::from_ref(&kept),
        manifest(vec![kept.clone(), changed.clone()]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.days(), vec![2]);
    assert_eq!(plan.read_rows, 1);

    changed.bytes = 128 * 1024 * 1024;
    let large = RepairPlan::new(
        std::slice::from_ref(&kept),
        manifest(vec![kept.clone(), changed]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(large.days(), vec![2]);
    assert_eq!(large.read_bytes, 128 * 1024 * 1024);
    assert!(
        RepairPlan::new(
            std::slice::from_ref(&kept),
            manifest(vec![kept.clone(), kept.clone()])
        )
        .is_err()
    );
    assert!(
        RepairPlan::new(&[kept], manifest(vec![]))
            .unwrap()
            .is_none()
    );
}

#[test]
fn repair_moves_executions_and_preserves_pinned_reads_and_unchanged_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "repair").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    builder
        .append(&[
            row("move", "1", Some(DAY_MS)),
            row("keep", "2", Some(DAY_MS * 2)),
            row("delete", "3", Some(DAY_MS * 4)),
            row("stale-order", "1", None),
        ])
        .unwrap();
    writer
        .install_snapshot(builder.finish("before").unwrap())
        .unwrap();
    let previous = writer.reader().view().unwrap();
    let local = previous.history.execution_blocks(|| Ok(())).unwrap();

    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    builder
        .append(&[
            row("move", "4", Some(DAY_MS * 3)),
            row("new-order", "5", None),
        ])
        .unwrap();
    let mut prepared = builder.prepare().unwrap();
    let staged = prepared.store.snapshot().unwrap();
    let mut remote = vec![local[1].clone()];
    remote.extend(staged.execution_blocks(|| Ok(())).unwrap());
    let plan = RepairPlan::new(
        &local,
        w::ExecutionManifest {
            cursor: "after".into(),
            version: execution_blocks::VERSION,
            blocks: remote.clone(),
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.remove_days, vec![1, 4]);
    assert_eq!(plan.days(), vec![3]);
    plan.verify(&staged).unwrap();
    let mut wrong = plan.incoming[0].clone();
    wrong.digest[0] ^= 1;
    let wrong_plan = RepairPlan {
        incoming: vec![wrong],
        ..plan
    };
    assert!(wrong_plan.verify(&staged).is_err());
    // Omit the source day of the moved identity and force an error after
    // current rows have been written to the uncommitted transaction.
    assert!(
        writer
            .repair_snapshot(&mut prepared, &[4], "broken", &|| Ok(()))
            .is_err()
    );
    assert_eq!(writer.resume_cursor().unwrap(), "before");
    assert_eq!(
        writer
            .reader()
            .view()
            .unwrap()
            .history
            .execution_blocks(|| Ok(()))
            .unwrap(),
        local
    );

    writer
        .repair_snapshot(&mut prepared, &wrong_plan.remove_days, "after", &|| Ok(()))
        .unwrap();
    assert_eq!(writer.cursor().unwrap(), "after");
    assert_eq!(previous.history.execution_blocks(|| Ok(())).unwrap(), local);
    let current = writer.reader().view().unwrap();
    assert_eq!(current.history.execution_blocks(|| Ok(())).unwrap(), remote);
    let mut seeks = crate::test_support::read(0, true);
    seeks.limit = 50;
    let results = writer.reader().read(seeks).unwrap().page.entities;
    let ids: Vec<_> = results
        .iter()
        .map(|row| order_entity(row).unwrap().id.as_str())
        .collect();
    assert_eq!(ids, vec!["keep", "move"]);
    let asks = writer
        .reader()
        .read(crate::test_support::read(0, false))
        .unwrap()
        .page
        .entities;
    assert_eq!(asks.len(), 1);
    assert_eq!(order_entity(&asks[0]).unwrap().id, "new-order");
    drop(staged);
    drop(prepared);
    drop(current);
    drop(previous);
    drop(writer);
    let writer = ReplicaWriter::open(dir.path(), "repair").unwrap();
    assert_eq!(writer.cursor().unwrap(), "after");
    assert_eq!(
        writer
            .reader()
            .view()
            .unwrap()
            .history
            .execution_blocks(|| Ok(()))
            .unwrap(),
        remote
    );
}
#[tokio::test]
async fn repair_resumes_watch_during_verification_and_applies_the_live_tail() {
    use prost::Message;
    use std::{sync::Arc, time::Duration};
    use tokio_stream::{StreamExt, wrappers::TcpListenerStream};
    use tokio_util::sync::CancellationToken;
    use tonic::{Request, Response, transport::Server};

    type Stream<T> = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<T, Status>> + Send>>;
    struct Peer {
        requested: Arc<std::sync::Mutex<Vec<Vec<i64>>>>,
        resumed: tokio::sync::Notify,
    }
    #[tonic::async_trait]
    impl w::market_read_server::MarketRead for Peer {
        type ReadStream = Stream<w::Page>;
        type ReadSnapshotPartStream = Stream<w::Page>;
        type WatchStream = Stream<w::Batch>;

        async fn open_snapshot(
            &self,
            _: Request<w::Empty>,
        ) -> Result<Response<w::SnapshotSession>, Status> {
            Ok(Response::new(w::SnapshotSession {
                token: "session".into(),
                cursor: "restart".into(),
            }))
        }
        async fn execution_blocks(
            &self,
            request: Request<w::SnapshotToken>,
        ) -> Result<Response<w::ExecutionManifest>, Status> {
            assert_eq!(request.into_inner().token, "session");
            // The repair needs to survive the disconnect before it can finish verification.
            tokio::time::timeout(Duration::from_secs(2), self.resumed.notified())
                .await
                .unwrap();
            let blocks = [("keep", 1), ("backfill", 2)]
                .into_iter()
                .map(|(id, day)| {
                    let mut digest = execution_blocks::BlockDigest::new(day);
                    digest.push(&order(id, "2", Some(DAY_MS * day)).encode_to_vec());
                    digest.finish()
                })
                .collect();
            Ok(Response::new(w::ExecutionManifest {
                cursor: "restart".into(),
                version: execution_blocks::VERSION,
                blocks,
            }))
        }
        async fn read_snapshot_part(
            &self,
            request: Request<w::SnapshotPartRequest>,
        ) -> Result<Response<Self::ReadSnapshotPartStream>, Status> {
            let request = request.into_inner();
            assert_eq!(request.token, "session");
            let entities = if request.part == w::SnapshotPart::Current as i32 {
                catalog()
                    .into_iter()
                    .map(|change| match change.change.unwrap() {
                        w::change::Change::Upsert(entity) => entity,
                        _ => unreachable!(),
                    })
                    .collect()
            } else {
                let days = request
                    .execution_days
                    .expect("history must be selective")
                    .utc_days;
                self.requested.lock().unwrap().push(days.clone());
                assert_eq!(days, vec![2]);
                vec![entity(w::entity::Entity::Order(order(
                    "backfill",
                    "2",
                    Some(DAY_MS * 2),
                )))]
            };
            let page = w::Page {
                entities,
                cursor: "restart".into(),
                next_page_token: String::new(),
            };
            Ok(Response::new(Box::pin(tokio_stream::once(Ok(page)))))
        }
        async fn close_snapshot(
            &self,
            _: Request<w::SnapshotToken>,
        ) -> Result<Response<w::Empty>, Status> {
            Ok(Response::new(w::Empty {}))
        }
        async fn books(
            &self,
            _: Request<w::BooksRequest>,
        ) -> Result<Response<w::BooksPage>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn read(
            &self,
            _: Request<w::ReadRequest>,
        ) -> Result<Response<Self::ReadStream>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn watch(
            &self,
            request: Request<w::WatchRequest>,
        ) -> Result<Response<Self::WatchStream>, Status> {
            match request.into_inner().after_cursor.as_str() {
                "old" => Err(Status::failed_precondition("hub restarted")),
                "restart" => Ok(Response::new(Box::pin(tokio_stream::iter([
                    Ok(w::Batch {
                        cursor: "intake-prefix".into(),
                        changes: vec![row("after-snapshot", "3", Some(DAY_MS * 3))],
                    }),
                    Err(Status::unavailable("connection lost during verification")),
                ])))),
                "intake-prefix" => {
                    self.resumed.notify_one();
                    Ok(Response::new(Box::pin(
                        tokio_stream::once(Ok(w::Batch {
                            cursor: "live".into(),
                            changes: vec![row("after-reconnect", "4", Some(DAY_MS * 4))],
                        }))
                        .chain(tokio_stream::pending()),
                    )))
                }
                cursor => panic!("unexpected Watch cursor {cursor}"),
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let market = crate::ReplicaRuntime::open(dir.path(), "repair")
        .await
        .unwrap();
    {
        let mut writer = market.replication.writer.lock().unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        builder.append(&[row("keep", "2", Some(DAY_MS))]).unwrap();
        writer
            .install_snapshot(builder.finish("old").unwrap())
            .unwrap();
    }
    let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
    let peer = Peer {
        requested: requested.clone(),
        resumed: tokio::sync::Notify::new(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = market_hub_client::HubClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        "test.private-test-token".into(),
    )
    .unwrap();
    let server_stop = CancellationToken::new();
    let cancellation = server_stop.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(w::market_read_server::MarketReadServer::new(peer))
            .serve_with_incoming_shutdown(
                TcpListenerStream::new(listener),
                cancellation.cancelled_owned(),
            )
            .await
            .unwrap()
    });
    let stop = CancellationToken::new();
    let task = tokio::spawn(market.replication.run(hub, stop.clone()));
    tokio::time::timeout(Duration::from_secs(6), async {
        while market.reader.cursor().unwrap() != "live" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*requested.lock().unwrap(), vec![vec![2]]);
    let mut query = crate::test_support::read(0, true);
    query.limit = 10;
    let rows = market.reader.read(query).unwrap().page.entities;
    assert_eq!(
        rows.iter()
            .map(|row| order_entity(row).unwrap().id.as_str())
            .collect::<Vec<_>>(),
        vec!["keep", "backfill", "after-snapshot", "after-reconnect"]
    );
    stop.cancel();
    task.await.unwrap().unwrap();
    server_stop.cancel();
    server.await.unwrap();
}

#[test]
#[ignore = "manual release benchmark"]
fn history_repair_comparison() {
    use std::time::Instant;
    const DAYS: i64 = 120;
    const PER_DAY: i64 = 1000;
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "repair-benchmark").unwrap();
    let start = Instant::now();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    for day in 1..=DAYS {
        let rows: Vec<_> = (0..PER_DAY)
            .map(|index| row(&format!("{day}-{index}"), "1", Some(day * DAY_MS + index)))
            .collect();
        builder.append(&rows).unwrap();
    }
    writer
        .install_snapshot(builder.finish("full").unwrap())
        .unwrap();
    println!(
        "full: {} history rows, {:?}",
        DAYS * PER_DAY,
        start.elapsed()
    );
    let start = Instant::now();
    let local = writer
        .store
        .snapshot()
        .unwrap()
        .execution_blocks(|| Ok(()))
        .unwrap();
    let scan = start.elapsed();
    let manifest = |blocks| w::ExecutionManifest {
        cursor: "baseline".into(),
        version: execution_blocks::VERSION,
        blocks,
    };
    let start = Instant::now();
    let unchanged = RepairPlan::new(&local, manifest(local.clone()))
        .unwrap()
        .unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let mut prepared = builder.prepare().unwrap();
    unchanged
        .verify(&prepared.store.snapshot().unwrap())
        .unwrap();
    writer
        .repair_snapshot(&mut prepared, &unchanged.remove_days, "unchanged", &|| {
            Ok(())
        })
        .unwrap();
    drop(prepared);
    println!(
        "unchanged: {} reused, {} fetched, manifest scan {scan:?}, plan/install {:?}",
        unchanged.reused,
        unchanged.read_rows,
        start.elapsed()
    );

    let start = Instant::now();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let mut rows: Vec<_> = (0..PER_DAY)
        .map(|index| row(&format!("1-{index}"), "1", Some(DAY_MS + index)))
        .collect();
    rows.push(row("backfill", "2", Some(DAY_MS + PER_DAY)));
    builder.append(&rows).unwrap();
    let mut prepared = builder.prepare().unwrap();
    let mut remote = local.clone();
    remote[0] = prepared
        .store
        .snapshot()
        .unwrap()
        .execution_blocks(|| Ok(()))
        .unwrap()
        .remove(0);
    let plan = RepairPlan::new(&local, manifest(remote)).unwrap().unwrap();
    plan.verify(&prepared.store.snapshot().unwrap()).unwrap();
    writer
        .repair_snapshot(&mut prepared, &plan.remove_days, "backfill", &|| Ok(()))
        .unwrap();
    println!(
        "backfill: {} reused, {} fetched, stage/verify/install {:?}",
        plan.reused,
        plan.read_rows,
        start.elapsed()
    );

    let mut divergent = local.clone();
    for block in &mut divergent {
        block.digest[0] ^= 1;
    }
    assert!(
        RepairPlan::new(&local, manifest(divergent))
            .unwrap()
            .is_none()
    );
    println!("divergent: full bootstrap selected");
}
