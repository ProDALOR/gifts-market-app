use super::*;
use crate::{
    ReplicaWriter,
    test_support::{catalog, entity, order, order_entity, upsert},
};
use sync_blocks::{DAY_MS, ManifestBuilder};

fn ask(id: &str, price: &str) -> w::Entity {
    entity(w::entity::Entity::Order(order(id, price, None)))
}

fn bid(id: &str, price: &str) -> w::Entity {
    let mut value = order(id, price, None);
    value.mode = w::OrderMode::Bid as i32;
    entity(w::entity::Entity::Order(value))
}

fn execution(id: &str, day: i64) -> w::Entity {
    entity(w::entity::Entity::Order(order(id, "2", Some(day * DAY_MS))))
}

fn catalog_rows() -> Vec<w::Entity> {
    catalog()
        .into_iter()
        .map(|change| match change.change.unwrap() {
            w::change::Change::Upsert(entity) => entity,
            _ => unreachable!(),
        })
        .collect()
}

fn manifest(rows: &[w::Entity]) -> w::SnapshotManifest {
    // Test peers use exactly the same order and payload format as the real hub.
    let mut rows: Vec<_> = rows.iter().collect();
    rows.sort_by_key(|entity| {
        (
            order_entity(entity).and_then(|order| order.executed_at_ms),
            crate::state::entity_key(entity).unwrap(),
        )
    });
    let mut blocks = ManifestBuilder::default();
    let mut encoded = Vec::new();
    for row in rows {
        blocks.push_entity(row, &mut encoded).unwrap();
    }
    w::SnapshotManifest {
        cursor: "pinned".into(),
        version: sync_blocks::VERSION,
        blocks: blocks.finish(),
        complete: true,
    }
}

fn seed(writer: &mut ReplicaWriter, rows: &[w::Entity], cursor: &str) {
    let mut builder = writer.begin_snapshot().unwrap();
    builder
        .append(&rows.iter().cloned().map(upsert).collect::<Vec<_>>())
        .unwrap();
    writer
        .install_snapshot(builder.finish(cursor).unwrap())
        .unwrap();
}

#[test]
fn plan_uses_the_same_block_protocol_for_empty_unchanged_and_changed_replicas() {
    let rows = vec![ask("listing", "1"), bid("bid", "1"), execution("sale", 1)];
    let remote = manifest(&rows);
    let plan = RepairPlan::new(&[], remote.clone(), false).unwrap();
    assert_eq!(plan.read_rows, 3);
    assert_eq!(plan.incoming.len(), 3);
    assert!(plan.replace.is_empty());
    let unchanged = RepairPlan::new(&remote.blocks, remote.clone(), false).unwrap();
    assert_eq!(unchanged.reused, 3);
    assert_eq!(unchanged.read_rows, 0);
    let changed = manifest(&[ask("listing", "9"), bid("bid", "1"), execution("sale", 2)]);
    let plan = RepairPlan::new(&remote.blocks, changed.clone(), false).unwrap();
    assert_eq!(plan.reused, 1);
    assert!(plan.replace.contains(&BlockId::Executions(1)));
    assert!(plan.incoming.contains_key(&BlockId::Executions(2)));
    assert_eq!(plan.incoming.len(), 2);

    let mut malformed = changed.clone();
    malformed.blocks.push(changed.blocks[0].clone());
    assert!(RepairPlan::new(&[], malformed, false).is_err());
    let mut unsupported = changed;
    unsupported.version += 1;
    assert_eq!(
        RepairPlan::new(&[], unsupported, false)
            .err()
            .unwrap()
            .code(),
        tonic::Code::FailedPrecondition
    );
}

#[test]
fn checkpoint_recovery_keeps_shared_rows_and_resets_consumers_only_after_commit() {
    use std::sync::Arc;

    for committed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(directory.path(), "checkpoint-test").unwrap();
        let row = ask("kept", "1");
        let key = crate::state::entity_key(&row).unwrap();
        seed(&mut writer, &[row], "before");
        let reader = writer.reader();
        let before = reader.view().unwrap();
        let mut changes = reader.entity_changes();
        let cancelled = || Err(Status::cancelled("journal already closed"));
        assert!(
            writer
                .advance_sync_checkpoint("abandoned", &cancelled)
                .is_err()
        );
        assert!(Arc::ptr_eq(&before, &reader.view().unwrap()));
        assert_eq!(writer.cursor().unwrap(), "before");

        writer.store.fail_commit_once(committed);
        assert!(writer.advance_sync_checkpoint("after", &|| Ok(())).is_err());
        assert!(changes.try_recv().is_err());
        let expected = if committed { "after" } else { "before" };
        assert_eq!(writer.resume_cursor().unwrap(), expected);
        let after = reader.view().unwrap();
        assert!(Arc::ptr_eq(
            before.state.entity(&key).unwrap(),
            after.state.entity(&key).unwrap()
        ));
        if committed {
            let crate::EntityChanges::Reset { checkpoint } = changes.try_recv().unwrap() else {
                panic!("checkpoint reset")
            };
            assert_eq!(checkpoint, after.change_checkpoint());
        } else {
            assert!(Arc::ptr_eq(&before, &after));
        }
        writer.resume_cursor().unwrap();
        assert!(changes.try_recv().is_err());
    }
}

#[test]
fn local_manifest_reuses_failed_attempt_work_until_the_replica_advances() {
    use std::sync::Arc;

    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "manifest-retry").unwrap();
    seed(&mut writer, &[ask("listing", "1")], "before");
    let first = writer.local_sync_manifest(|| Ok(())).unwrap();
    let retried = writer
        .local_sync_manifest(|| Err(Status::cancelled("unexpected rescan")))
        .unwrap();
    assert!(Arc::ptr_eq(&first, &retried));

    writer
        .apply(w::Batch {
            cursor: "after".into(),
            changes: vec![upsert(ask("listing", "2"))],
        })
        .unwrap();
    assert_eq!(writer.resume_cursor().unwrap(), "after");
    let advanced = writer.local_sync_manifest(|| Ok(())).unwrap();
    assert_ne!(first, advanced);
}

#[test]
fn restored_current_manifest_skips_a_rescan_and_is_invalidated_by_writes() {
    let directory = tempfile::tempdir().unwrap();
    let row = ask("listing", "1");
    let mut writer = ReplicaWriter::open(directory.path(), "manifest-restore").unwrap();
    seed(&mut writer, &[row.clone(), execution("sale", 1)], "before");
    drop(writer);
    let mut writer = ReplicaWriter::open(directory.path(), "manifest-restore").unwrap();
    let calls = std::cell::Cell::new(0);
    let actual = writer
        .local_sync_manifest(|| {
            calls.set(calls.get() + 1);
            Ok(())
        })
        .unwrap();
    // One check for the execution day, one for its first row. An extra check
    // would mean reopening the current-row scan as well.
    assert_eq!(calls.get(), 2);
    let expected = manifest(&[row, execution("sale", 1)]);
    assert_eq!(actual.as_ref(), expected.blocks);
    writer
        .apply(w::Batch {
            cursor: "after".into(),
            changes: vec![upsert(ask("listing", "2"))],
        })
        .unwrap();
    writer.resume_cursor().unwrap();
    let actual = writer.local_sync_manifest(|| Ok(())).unwrap();
    assert_eq!(
        actual.as_ref(),
        manifest(&[ask("listing", "2"), execution("sale", 1)]).blocks
    );
}

#[test]
fn unified_repair_moves_identities_and_keeps_rows_absent_from_the_download() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "blocks").unwrap();
    let catalog = catalog_rows();
    let original = [
        catalog.clone(),
        vec![
            ask("moved-order", "1"),
            ask("same-ask", "3"),
            bid("keep-bid", "2"),
            execution("dated", 1),
            execution("untouched", 1),
            execution("obsolete", 3),
        ],
    ]
    .concat();
    seed(&mut writer, &original, "before");
    let reader = writer.reader();
    let previous = reader.view().unwrap();
    let before = previous
        .execution_snapshot()
        .unwrap()
        .blocks_with_state(Some(&previous.state), || Ok(()))
        .unwrap();

    let expected = [
        catalog,
        vec![
            bid("moved-order", "4"),
            ask("same-ask", "3"),
            bid("keep-bid", "2"),
            execution("dated", 2),
            execution("untouched", 1),
            execution("backfill", 1),
        ],
    ]
    .concat();
    let remote = manifest(&expected);
    let plan = RepairPlan::new(&before, remote.clone(), false).unwrap();
    assert!(plan.replace.contains(&BlockId::Executions(3)));
    assert!(!plan.incoming.contains_key(&BlockId::Catalog));
    let rows: Vec<_> = expected
        .into_iter()
        .filter(|row| {
            plan.incoming
                .contains_key(&BlockId::of_entity(row).unwrap())
        })
        .map(upsert)
        .collect();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append_for_sync(&rows).unwrap();
    let mut staged = builder.prepare().unwrap();
    let staged_view = staged.store.snapshot().unwrap();
    staged.verified_days = plan.verify(&staged_view, || Ok(())).unwrap();
    let mut invalid = plan.incoming.clone();
    invalid.first_entry().unwrap().get_mut().digest[0] ^= 1;
    assert!(
        RepairPlan {
            incoming: invalid,
            replace: plan.replace.clone(),
            reused: 0,
            read_rows: 0,
        }
        .verify(&staged_view, || Ok(()))
        .is_err()
    );

    // Reconstructing a moved execution requires removing its old identity.
    let mut incomplete = plan.replace.clone();
    incomplete.remove(&BlockId::Executions(1));
    assert!(
        writer
            .repair_snapshot(&mut staged, &incomplete, "broken", &|| Ok(()))
            .is_err()
    );
    assert_eq!(writer.resume_cursor().unwrap(), "before");
    assert_eq!(
        reader
            .view()
            .unwrap()
            .execution_snapshot()
            .unwrap()
            .blocks(|| Ok(()))
            .unwrap(),
        before
    );

    let before_apply = reader.view().unwrap();
    writer
        .repair_snapshot(&mut staged, &plan.replace, "after", &|| Ok(()))
        .unwrap();
    assert_eq!(reader.cursor().unwrap(), "after");
    assert_eq!(
        previous
            .execution_snapshot()
            .unwrap()
            .blocks(|| Ok(()))
            .unwrap(),
        before
    );
    let current = reader.view().unwrap();
    assert_eq!(
        current
            .execution_snapshot()
            .unwrap()
            .blocks(|| Ok(()))
            .unwrap(),
        remote.blocks
    );
    assert_eq!(
        current
            .execution_snapshot()
            .unwrap()
            .blocks_with_state(Some(&current.state), || Ok(()))
            .unwrap(),
        remote.blocks
    );
    let key = crate::types::Key::order("venue".into(), "same-ask".into());
    assert!(std::sync::Arc::ptr_eq(
        before_apply.state.entity(&key).unwrap(),
        current.state.entity(&key).unwrap()
    ));
    let mut query = crate::test_support::read(0, true);
    query.limit = 50;
    let read = reader.read(query).unwrap();
    let ids: Vec<_> = read
        .page
        .entities
        .iter()
        .map(|row| order_entity(row).unwrap().id.as_str())
        .collect();
    assert_eq!(ids, vec!["backfill", "untouched", "dated"]);
    drop((
        staged_view,
        staged,
        previous,
        before_apply,
        current,
        writer,
        reader,
    ));

    let reopened = ReplicaWriter::open(dir.path(), "blocks").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "after");
    assert_eq!(
        reopened
            .store
            .snapshot()
            .unwrap()
            .blocks(|| Ok(()))
            .unwrap(),
        remote.blocks
    );
}

#[tokio::test]
async fn empty_and_expired_replicas_sync_blocks_then_resume_watch_in_order() {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use tokio_stream::{StreamExt, wrappers::TcpListenerStream};
    use tokio_util::sync::CancellationToken;
    use tonic::{Request, Response, transport::Server};

    type Stream<T> = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<T, Status>> + Send>>;
    struct Peer {
        rows: Vec<w::Entity>,
        requested: Arc<Mutex<BTreeMap<String, BTreeSet<BlockId>>>>,
        expiring_rows: Option<Vec<w::Entity>>,
        opened: AtomicBool,
        resumed: tokio::sync::Notify,
        interrupt: AtomicBool,
    }
    #[tonic::async_trait]
    impl w::market_read_server::MarketRead for Peer {
        type GetSnapshotManifestStream = Stream<w::SnapshotManifest>;
        type ReadStream = Stream<w::Page>;
        type ReadSnapshotBlocksStream = Stream<w::SnapshotRows>;
        type WatchStream = Stream<w::Batch>;

        async fn open_snapshot(
            &self,
            _: Request<w::Empty>,
        ) -> Result<Response<w::SnapshotSession>, Status> {
            let expiring =
                self.expiring_rows.is_some() && !self.opened.swap(true, Ordering::Relaxed);
            Ok(Response::new(w::SnapshotSession {
                token: if expiring { "expiring" } else { "session" }.into(),
                cursor: if expiring { "old-pin" } else { "pinned" }.into(),
            }))
        }
        async fn get_snapshot_manifest(
            &self,
            request: Request<w::SnapshotToken>,
        ) -> Result<Response<Self::GetSnapshotManifestStream>, Status> {
            let expiring = request.into_inner().token == "expiring";
            tokio::time::timeout(Duration::from_secs(3), self.resumed.notified())
                .await
                .unwrap();
            let mut result = manifest(if expiring {
                self.expiring_rows.as_ref().unwrap()
            } else {
                &self.rows
            });
            if expiring {
                result.cursor = "old-pin".into();
            }
            Ok(Response::new(Box::pin(tokio_stream::once(Ok(result)))))
        }
        async fn read_snapshot_blocks(
            &self,
            request: Request<w::SnapshotBlocksRequest>,
        ) -> Result<Response<Self::ReadSnapshotBlocksStream>, Status> {
            let request = request.into_inner();
            let expiring = request.token == "expiring";
            let rows = if expiring {
                self.expiring_rows.as_ref().unwrap()
            } else {
                &self.rows
            };
            let ids: BTreeSet<_> = request
                .blocks
                .iter()
                .map(|id| BlockId::try_from(id).unwrap())
                .collect();
            self.requested
                .lock()
                .unwrap()
                .entry(request.token)
                .or_default()
                .extend(ids.iter().cloned());
            let mut after = request.resume_after;
            let mut frames = Vec::new();
            for id in ids {
                let mut entities: Vec<_> = rows
                    .iter()
                    .filter(|row| BlockId::of_entity(row).unwrap() == id)
                    .cloned()
                    .collect();
                entities.sort_by_key(|entity| crate::state::entity_key(entity).unwrap());
                if let Some(position) = after.take() {
                    assert_eq!(id, BlockId::Executions(2));
                    assert_eq!(
                        position,
                        sync_blocks::row_position(&entities.remove(0)).unwrap()
                    );
                }
                let interrupted = id == BlockId::Executions(2)
                    && (expiring || self.interrupt.swap(false, Ordering::Relaxed));
                if interrupted {
                    entities.truncate(1);
                }
                frames.push(Ok(w::SnapshotRows {
                    entities,
                    complete: !interrupted,
                    block: Some(id.into()),
                }));
                if interrupted {
                    frames.push(Err(if expiring {
                        Status::failed_precondition("snapshot session expired; reopen snapshot")
                    } else {
                        Status::unavailable("download interrupted after first row")
                    }));
                    break;
                }
            }
            Ok(Response::new(Box::pin(tokio_stream::iter(frames))))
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
            panic!("legacy snapshot read")
        }
        async fn watch(
            &self,
            request: Request<w::WatchRequest>,
        ) -> Result<Response<Self::WatchStream>, Status> {
            match request.into_inner().after_cursor.as_str() {
                "expired" => Err(Status::failed_precondition("cursor expired")),
                "old-pin" => {
                    self.resumed.notify_one();
                    Ok(Response::new(Box::pin(
                        tokio_stream::once(Ok(w::Batch {
                            cursor: "abandoned".into(),
                            changes: vec![upsert(execution("old-watch-sale", 6))],
                        }))
                        .chain(tokio_stream::pending()),
                    )))
                }
                "pinned" => Ok(Response::new(Box::pin(tokio_stream::iter([
                    Ok(w::Batch {
                        cursor: "seen".into(),
                        changes: vec![upsert(execution("after-pin", 3))],
                    }),
                    Err(Status::unavailable(
                        "Watch disconnected during block planning",
                    )),
                ])))),
                "seen" => {
                    self.resumed.notify_one();
                    Ok(Response::new(Box::pin(
                        tokio_stream::once(Ok(w::Batch {
                            cursor: "live".into(),
                            changes: vec![upsert(execution("after-reconnect", 4))],
                        }))
                        .chain(tokio_stream::pending()),
                    )))
                }
                cursor => panic!("unexpected Watch cursor {cursor}"),
            }
        }
    }

    struct Offline;
    impl crate::archive::ExecutionArchive for Offline {
        fn read(
            &self,
            _: crate::archive::ArchiveQuery<'_>,
            _: &CancellationToken,
        ) -> Result<Vec<w::Order>, Status> {
            Err(Status::unavailable("sales offline"))
        }
    }
    #[derive(Clone, Copy)]
    enum Initial {
        Empty,
        Partial,
        Matching,
        Expiring,
        ActiveOnly,
    }
    for initial in [
        Initial::Empty,
        Initial::Partial,
        Initial::Matching,
        Initial::Expiring,
        Initial::ActiveOnly,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let active = matches!(initial, Initial::ActiveOnly);
        let (market, path) = if active {
            (
                crate::ReplicaRuntime::open_active(
                    directory.path(),
                    "test",
                    CancellationToken::new(),
                    Arc::new(Offline),
                )
                .await
                .unwrap(),
                directory.path().join("active"),
            )
        } else {
            (
                crate::ReplicaRuntime::open(directory.path(), "test")
                    .await
                    .unwrap(),
                directory.path().to_path_buf(),
            )
        };
        #[cfg(unix)]
        let original_inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path.join("replica.redb")).unwrap().ino()
        };
        let rows = [
            catalog_rows(),
            vec![
                ask("listing", "5"),
                bid("bid", "1"),
                execution("saved", 1),
                execution("backfill", 2),
                execution("backfill-2", 2),
            ],
        ]
        .concat();
        let local = match initial {
            Initial::Partial => [
                catalog_rows(),
                vec![ask("listing", "1"), bid("bid", "1"), execution("saved", 1)],
            ]
            .concat(),
            Initial::Matching => rows.clone(),
            Initial::Empty | Initial::Expiring | Initial::ActiveOnly => Vec::new(),
        };
        if !local.is_empty() {
            seed(
                &mut market.replication.writer.lock().unwrap(),
                &local,
                "expired",
            );
        }
        let expected: BTreeSet<_> = rows
            .iter()
            .map(|row| BlockId::of_entity(row).unwrap())
            .filter(|id| match initial {
                Initial::Empty => true,
                Initial::ActiveOnly => !matches!(id, BlockId::Executions(_)),
                Initial::Partial | Initial::Expiring => matches!(
                    id,
                    BlockId::Book {
                        side: w::OrderMode::Ask,
                        ..
                    } | BlockId::Executions(2)
                ),
                Initial::Matching => false,
            })
            .collect();
        let expiring_rows = matches!(initial, Initial::Expiring).then(|| {
            let mut expiring_rows = rows.clone();
            expiring_rows.retain(|row| order_entity(row).is_none_or(|order| order.id != "listing"));
            expiring_rows.extend([ask("listing", "4"), execution("absent-in-new-manifest", 0)]);
            expiring_rows
        });
        let expiring_blocks = expiring_rows.as_ref().map(|rows| {
            rows.iter()
                .map(|row| BlockId::of_entity(row).unwrap())
                .collect()
        });
        let requested = Arc::new(Mutex::new(BTreeMap::new()));
        let peer = Peer {
            rows,
            expiring_rows,
            opened: AtomicBool::new(false),
            requested: requested.clone(),
            resumed: tokio::sync::Notify::new(),
            interrupt: AtomicBool::new(matches!(initial, Initial::Partial)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = market_hub_client::HubClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "test.private-test-token".into(),
        )
        .unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(
            Server::builder()
                .add_service(w::market_read_server::MarketReadServer::new(peer))
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    stop.clone().cancelled_owned(),
                ),
        );
        let mut changes = market.reader.entity_changes();
        let task = tokio::spawn(market.replication.run(hub, stop.clone()));
        tokio::time::timeout(Duration::from_secs(8), async {
            while market.reader.cursor().unwrap_or_default() != "live"
                || market.reader.status().state != crate::SyncState::Live
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        {
            let requests = requested.lock().unwrap();
            assert_eq!(
                requests.get("session").cloned().unwrap_or_default(),
                expected
            );
            assert_eq!(requests.get("expiring"), expiring_blocks.as_ref());
        }
        let view = market.reader.view().unwrap();
        let key = crate::state::entity_key(&ask("listing", "5")).unwrap();
        assert_eq!(
            order_entity(view.state.entity(&key).unwrap())
                .unwrap()
                .price,
            "5"
        );
        let first_changes = tokio::time::timeout(Duration::from_secs(2), changes.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(initial, Initial::Matching) {
            assert!(matches!(first_changes, crate::EntityChanges::Reset { .. }));
        } else {
            assert!(matches!(
                first_changes,
                crate::EntityChanges::Baseline { .. }
            ));
        }
        let mut query = crate::test_support::read(0, true);
        query.limit = 10;
        if active {
            assert!(
                matches!(market.reader.read(query.clone()), Err(e) if e.code() == tonic::Code::Unavailable)
            );
            assert_eq!(view.execution_snapshot().unwrap().recent().count(), 2);
            assert_eq!(
                market
                    .reader
                    .read(crate::test_support::read(0, false))
                    .unwrap()
                    .page
                    .entities
                    .len(),
                1
            );
            stop.cancel();
            task.await.unwrap().unwrap();
            server.await.unwrap().unwrap();
            drop((view, market.reader));
            let reopened = ReplicaWriter::open(&path, "test").unwrap();
            assert_eq!(reopened.cursor().unwrap(), "live");
            assert!(
                reopened
                    .reader()
                    .read(query)
                    .unwrap()
                    .page
                    .entities
                    .is_empty()
            );
            continue;
        }
        let result = market.reader.read(query).unwrap();
        let ids: Vec<_> = result
            .page
            .entities
            .iter()
            .map(|row| order_entity(row).unwrap().id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "saved",
                "backfill",
                "backfill-2",
                "after-pin",
                "after-reconnect"
            ]
        );
        stop.cancel();
        task.await.unwrap().unwrap();
        server.await.unwrap().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let inode = std::fs::metadata(path.join("replica.redb")).unwrap().ino();
            assert_eq!(
                inode == original_inode,
                matches!(initial, Initial::Partial | Initial::Matching)
            );
        }
        drop((view, market.reader));
        let reopened = ReplicaWriter::open(directory.path(), "test").unwrap();
        assert_eq!(reopened.cursor().unwrap(), "live");
        let mut query = crate::test_support::read(0, true);
        query.limit = 10;
        assert_eq!(
            crate::test_support::ids(&reopened.reader().read(query).unwrap().page),
            ids
        );
    }
}

#[test]
#[ignore = "manual release benchmark"]
fn history_repair_comparison() {
    use std::time::Instant;
    const DAYS: i64 = 120;
    const PER_DAY: i64 = 1000;
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "benchmark").unwrap();
    let start = Instant::now();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    for day in 1..=DAYS {
        let rows: Vec<_> = (0..PER_DAY)
            .map(|index| upsert(execution(&format!("{day}-{index:04}"), day)))
            .collect();
        builder.append(&rows).unwrap();
    }
    writer
        .install_snapshot(builder.finish("full").unwrap())
        .unwrap();
    println!(
        "full staging: {} history rows, {:?}",
        DAYS * PER_DAY,
        start.elapsed()
    );

    let start = Instant::now();
    let local = writer
        .store
        .snapshot()
        .unwrap()
        .blocks_with_state(None, || Ok(()))
        .unwrap();
    println!("cold local manifest: {:?}", start.elapsed());
    let start = Instant::now();
    let cached = writer
        .store
        .snapshot()
        .unwrap()
        .blocks_with_state(None, || Ok(()))
        .unwrap();
    println!("cached local manifest: {:?}", start.elapsed());
    assert_eq!(local, cached);
    let start = Instant::now();
    let mut day: Vec<_> = (0..PER_DAY)
        .map(|index| execution(&format!("1-{index:04}"), 1))
        .collect();
    day.push(execution("backfill", 1));
    let mut remote = w::SnapshotManifest {
        cursor: "backfill".into(),
        version: sync_blocks::VERSION,
        blocks: local.clone(),
        complete: true,
    };
    let changed = remote
        .blocks
        .iter_mut()
        .find(|block| {
            BlockId::try_from(block.id.as_ref().unwrap()).unwrap() == BlockId::Executions(1)
        })
        .unwrap();
    *changed = manifest(&day).blocks.remove(0);
    let plan = RepairPlan::new(&local, remote, false).unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder
        .append_for_sync(&day.into_iter().map(upsert).collect::<Vec<_>>())
        .unwrap();
    let mut repaired = builder.prepare().unwrap();
    repaired.verified_days = plan
        .verify(&repaired.store.snapshot().unwrap(), || Ok(()))
        .unwrap();
    writer
        .repair_snapshot(&mut repaired, &plan.replace, "backfill", &|| Ok(()))
        .unwrap();
    println!(
        "one backfill: {} reused, {} fetched, stage/verify/install {:?}",
        plan.reused,
        plan.read_rows,
        start.elapsed()
    );
}

#[tokio::test]
async fn books_and_watch_updates_stay_visible_during_archive_transfer_and_retry() {
    use crate::{ReplicaRuntime, SyncState};
    use futures_util::{Stream, StreamExt, stream};
    use std::{
        pin::Pin,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::{Notify, mpsc};
    use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
    use tokio_util::sync::CancellationToken;
    use tonic::{Request, Response, transport::Server};
    type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

    struct Hub {
        blocks: BTreeMap<BlockId, Vec<w::Entity>>,
        retained: BTreeSet<BlockId>,
        manifest: w::SnapshotManifest,
        archive_started: Arc<Notify>,
        archive_release: Arc<Notify>,
        batches: Mutex<Option<mpsc::Receiver<Result<w::Batch, Status>>>>,
    }
    #[tonic::async_trait]
    impl w::market_read_server::MarketRead for Hub {
        type WatchStream = ReceiverStream<Result<w::Batch, Status>>;
        async fn watch(
            &self,
            request: Request<w::WatchRequest>,
        ) -> Result<Response<Self::WatchStream>, Status> {
            if request.into_inner().after_cursor == "before" {
                return Err(Status::failed_precondition("checkpoint expired"));
            }
            Ok(Response::new(ReceiverStream::new(
                self.batches
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one Watch for both lanes"),
            )))
        }

        async fn open_snapshot(
            &self,
            _: Request<w::Empty>,
        ) -> Result<Response<w::SnapshotSession>, Status> {
            Ok(Response::new(w::SnapshotSession {
                token: "snapshot".into(),
                cursor: "pinned".into(),
            }))
        }

        type GetSnapshotManifestStream = BoxStream<w::SnapshotManifest>;
        async fn get_snapshot_manifest(
            &self,
            _: Request<w::SnapshotToken>,
        ) -> Result<Response<Self::GetSnapshotManifestStream>, Status> {
            Ok(Response::new(Box::pin(stream::iter([Ok(self
                .manifest
                .clone())]))))
        }

        type ReadSnapshotBlocksStream = BoxStream<w::SnapshotRows>;
        async fn read_snapshot_blocks(
            &self,
            request: Request<w::SnapshotBlocksRequest>,
        ) -> Result<Response<Self::ReadSnapshotBlocksStream>, Status> {
            let pages: Vec<_> = request
                .into_inner()
                .blocks
                .into_iter()
                .map(|id| {
                    let key = BlockId::try_from(&id).unwrap();
                    assert!(
                        !self.retained.contains(&key),
                        "verified block downloaded again"
                    );
                    Ok(w::SnapshotRows {
                        block: Some(id),
                        entities: self.blocks[&key].clone(),
                        complete: true,
                    })
                })
                .collect();
            let history = pages.iter().any(|page| {
                let page = page.as_ref().unwrap();
                matches!(
                    BlockId::try_from(page.block.as_ref().unwrap()).unwrap(),
                    BlockId::Executions(_)
                )
            });
            if history {
                self.archive_started.notify_one();
                let release = self.archive_release.clone();
                Ok(Response::new(Box::pin(
                    stream::once(async move {
                        release.notified().await;
                        stream::iter(pages)
                    })
                    .flatten(),
                )))
            } else {
                Ok(Response::new(Box::pin(stream::iter(pages))))
            }
        }

        async fn close_snapshot(
            &self,
            _: Request<w::SnapshotToken>,
        ) -> Result<Response<w::Empty>, Status> {
            Ok(Response::new(w::Empty {}))
        }
        type ReadStream = BoxStream<w::Page>;
        async fn read(
            &self,
            _: Request<w::ReadRequest>,
        ) -> Result<Response<Self::ReadStream>, Status> {
            panic!("block recovery uses one snapshot session")
        }
        async fn books(
            &self,
            _: Request<w::BooksRequest>,
        ) -> Result<Response<w::BooksPage>, Status> {
            Err(Status::unimplemented("unused"))
        }
    }

    for (cancel, retry) in [(false, false), (true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let replica = ReplicaRuntime::open(dir.path(), "partial").await.unwrap();
        let key = crate::state::entity_key(&ask("listing", "1")).unwrap();
        let initial_bid = bid("bid", "1");
        let bid_key = crate::state::entity_key(&initial_bid).unwrap();
        let mut collection = catalog_rows()
            .into_iter()
            .find(|row| matches!(row.entity, Some(w::entity::Entity::ItemType(_))))
            .unwrap();
        let collection_key = crate::state::entity_key(&collection).unwrap();
        let mut pinned = catalog_rows();
        pinned.extend([
            ask("listing", "2"),
            initial_bid.clone(),
            execution("archive", 2),
        ]);
        let manifest = manifest(&pinned);
        let mut blocks = BTreeMap::<BlockId, Vec<_>>::new();
        for row in pinned {
            blocks
                .entry(BlockId::of_entity(&row).unwrap())
                .or_default()
                .push(row);
        }
        for rows in blocks.values_mut() {
            rows.sort_by_key(|row| crate::state::entity_key(row).unwrap());
        }
        seed(
            &mut replica.replication.writer.lock().unwrap(),
            &[ask("listing", "1"), execution("old-history", 1)],
            "before",
        );
        let mut retained = BTreeSet::new();
        if retry {
            // Simulate a previous attempt that saved verified catalog and bid
            // blocks before losing its lease. Reopen staging from disk.
            let mut staged = crate::staging::SyncDownload::open(
                &dir.path().join("replica.redb"),
                "partial",
                &|| Ok(()),
            )
            .unwrap();
            let expected = manifest
                .blocks
                .iter()
                .map(|block| (block_id(block).unwrap(), block.clone()))
                .collect();
            staged.rebase(expected, &|| Ok(())).unwrap();
            retained.extend([BlockId::Catalog, BlockId::of_entity(&initial_bid).unwrap()]);
            let pages: Vec<_> = retained
                .iter()
                .map(|id| w::SnapshotRows {
                    block: Some(id.clone().into()),
                    entities: blocks[id].clone(),
                    complete: true,
                })
                .collect();
            staged.append(&pages).unwrap();
            staged.flush().unwrap();
        }
        let held = {
            let mut writer = replica.replication.writer.lock().unwrap();
            writer.local_sync_manifest(|| Ok(())).unwrap();
            writer.store.hold_write_for_test()
        };
        let reader = replica.reader;
        let original = reader.view().unwrap();
        let mut events = reader.entity_changes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = market_hub_client::HubClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "test.private-test-token".into(),
        )
        .unwrap();
        let archive_started = Arc::new(Notify::new());
        let archive_release = Arc::new(Notify::new());
        let (send, batches) = mpsc::channel(8);
        let server_stop = CancellationToken::new();
        let server = tokio::spawn(
            Server::builder()
                .add_service(w::market_read_server::MarketReadServer::new(Hub {
                    blocks,
                    retained,
                    manifest,
                    archive_started: archive_started.clone(),
                    archive_release: archive_release.clone(),
                    batches: Mutex::new(Some(batches)),
                }))
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    server_stop.clone().cancelled_owned(),
                ),
        );
        let stop = CancellationToken::new();
        let worker = tokio::spawn(replica.replication.run(hub, stop.clone()));
        let mut status = reader.status_updates();
        let mut changes = reader.changes();
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, archive_started.notified())
            .await
            .unwrap();
        assert!(
            !status.borrow().active_live,
            "archive opens while active writes are blocked"
        );
        drop(held);
        tokio::time::timeout(wait, status.wait_for(|status| status.active_live))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.borrow().state, SyncState::Syncing);
        let repaired = reader.view().unwrap();
        assert_eq!(repaired.cursor, "pinned");
        let crate::EntityChanges::Baseline {
            checkpoint,
            collections,
        } = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("verified active books must establish an activity baseline");
        };
        assert_eq!(checkpoint, repaired.change_checkpoint());
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].as_ref(), &collection);
        assert_eq!(
            order_entity(repaired.state.entity(&key).unwrap())
                .unwrap()
                .price,
            "2"
        );
        let Some(w::entity::Entity::ItemType(item)) = collection.entity.as_mut() else {
            unreachable!();
        };
        item.name = "Live collection".into();
        send.send(Ok(w::Batch {
            cursor: "watch-catalog-and-bid".into(),
            changes: vec![upsert(collection.clone()), upsert(bid("bid", "3"))],
        }))
        .await
        .unwrap();
        let crate::EntityChanges::Batch {
            checkpoint,
            changes: activity,
            ..
        } = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("catalog and bid changes must reach activity while the archive is blocked");
        };
        let updated = reader.view().unwrap();
        assert_eq!(updated.change_checkpoint(), checkpoint);
        assert_eq!(
            updated.state.entity(&collection_key).unwrap().as_ref(),
            &collection
        );
        assert_eq!(
            order_entity(updated.state.entity(&bid_key).unwrap())
                .unwrap()
                .price,
            "3"
        );
        assert_eq!(activity.len(), 2);
        let mut sale = order("listing", "3", Some(3 * DAY_MS));
        sale.observed_at_ms = 3 * DAY_MS;
        send.send(Ok(w::Batch {
            cursor: "watch-sale".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(sale)))],
        }))
        .await
        .unwrap();
        tokio::time::timeout(wait, async {
            while reader.cursor().unwrap() != "watch-sale" {
                changes.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let tail = reader.view().unwrap();
        assert!(
            tail.state.entity(&key).is_none(),
            "sale removes the active order"
        );
        let found = |view: &crate::ReplicaView, id: &str, day| {
            view.execution_snapshot()
                .unwrap()
                .execution(&crate::types::Position {
                    executed_at_ms: day * DAY_MS,
                    venue_id: "venue".into(),
                    order_id: id.into(),
                })
                .unwrap()
                .is_some()
        };
        assert!(found(&tail, "listing", 3));
        assert!(found(&tail, "old-history", 1));
        assert!(!found(&tail, "archive", 2));
        let crate::EntityChanges::Batch {
            checkpoint,
            changes: activity,
            ..
        } = tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("Watch sale must reach activity while the archive is blocked");
        };
        assert_eq!(activity.len(), 1);
        assert_eq!(
            order_entity(activity[0].after.as_ref().unwrap())
                .unwrap()
                .id,
            "listing"
        );
        assert_eq!(checkpoint, tail.change_checkpoint());

        if !cancel {
            archive_release.notify_one();
            tokio::time::timeout(
                wait,
                status.wait_for(|status| status.state == SyncState::Live),
            )
            .await
            .unwrap()
            .unwrap();
            let live = reader.view().unwrap();
            assert_eq!(live.cursor, "watch-sale");
            assert!(live.state.entity(&key).is_none());
            assert!(found(&live, "listing", 3));
            assert!(found(&live, "archive", 2));
            assert!(!found(&live, "old-history", 1));
            assert!(tail.identity().same_dataset(live.identity()));
            assert!(found(&original, "old-history", 1));
            assert_eq!(live.change_sequence, checkpoint.sequence);
            assert!(
                events.try_recv().is_err(),
                "archive replay produced duplicate activity"
            );
            send.send(Ok(w::Batch {
                cursor: "after-handoff".into(),
                changes: vec![upsert(ask("after-handoff", "2"))],
            }))
            .await
            .unwrap();
            let crate::EntityChanges::Batch {
                checkpoint: next,
                changes,
                ..
            } = tokio::time::timeout(wait, events.recv())
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("direct Watch must continue the same activity stream");
            };
            assert!(next.identity.same_dataset(checkpoint.identity));
            assert_eq!(next.sequence, checkpoint.sequence + 1);
            assert_eq!(
                order_entity(changes[0].after.as_ref().unwrap()).unwrap().id,
                "after-handoff"
            );
        }
        stop.cancel();
        tokio::time::timeout(wait, worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(send);
        server_stop.cancel();
        tokio::time::timeout(wait, server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        drop((reader, original, repaired, updated, tail));
        let reopened = ReplicaWriter::open(dir.path(), "partial").unwrap();
        assert_eq!(
            reopened.cursor().unwrap(),
            if cancel { "before" } else { "after-handoff" }
        );
        let durable = reopened.reader().view().unwrap();
        assert_eq!(durable.state.entity(&key).is_some(), cancel);
        assert_eq!(found(&durable, "old-history", 1), cancel);
        assert_eq!(found(&durable, "archive", 2), !cancel);
        assert_eq!(found(&durable, "listing", 3), !cancel);
    }
}

#[test]
fn active_replica_never_downloads_or_repairs_execution_days() {
    let live = [ask("a", "2"), bid("b", "1")];
    let mut all = live.to_vec();
    all.extend([execution("sold", 1), execution("late", 400)]);
    let plan = RepairPlan::new(&[], manifest(&all), true).unwrap();
    assert_eq!(plan.read_rows, 2);
    assert!(
        plan.incoming
            .keys()
            .all(|id| !matches!(id, BlockId::Executions(_)))
    );
    let unchanged = RepairPlan::new(&manifest(&live).blocks, manifest(&all), true).unwrap();
    assert!(unchanged.checkpoint_only());
    assert_eq!(unchanged.reused, 2);
}

#[test]
#[ignore = "manual release benchmark"]
fn current_book_repair_benchmark() {
    let count = 100_000;
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "current-benchmark").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    for offset in (0..count).step_by(4000) {
        let rows: Vec<_> = (offset..offset + 4000)
            .map(|i| {
                let id = format!("bid-level:{i:064x}");
                upsert(if i % 5 == 0 {
                    ask(&id, "5")
                } else {
                    bid(&id, "1")
                })
            })
            .collect();
        builder.append(&rows).unwrap();
    }
    writer
        .install_snapshot(builder.finish("base").unwrap())
        .unwrap();
    let start = std::time::Instant::now();
    let local = writer.local_sync_manifest(|| Ok(())).unwrap();
    let manifest = start.elapsed();
    let mut builder = writer.begin_snapshot().unwrap();
    for offset in (0..count).step_by(4000) {
        let rows: Vec<_> = (offset..offset + 4000)
            .filter(|i| i % 5 != 0 && i % 13 != 0)
            .map(|i| {
                upsert(bid(
                    &format!("bid-level:{i:064x}"),
                    if i % 11 == 0 { "2" } else { "1" },
                ))
            })
            .collect();
        builder.append_for_sync(&rows).unwrap();
    }
    let mut staged = builder.prepare().unwrap();
    let replace = BTreeSet::from([BlockId::of_entity(&bid("example", "1")).unwrap()]);
    let start = std::time::Instant::now();
    writer
        .repair_snapshot(&mut staged, &replace, "after", &|| Ok(()))
        .unwrap();
    let repair = start.elapsed();
    assert_eq!(local.len(), 3);
    assert_eq!(
        writer
            .reader()
            .view()
            .unwrap()
            .state
            .range(None, None)
            .count(),
        catalog().len() + (0..count).filter(|i| i % 5 == 0 || i % 13 != 0).count()
    );
    println!("current orders={count} manifest={manifest:?} repair={repair:?}");
}

#[test]
fn memory_manifest_matches_stored_bytes_across_venues_sides_and_currencies() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "ordered-books").unwrap();
    let mut rows = catalog_rows();
    rows.push(entity(w::entity::Entity::Venue(w::Venue {
        id: "second".into(),
        name: "Second".into(),
    })));
    for venue in ["venue", "second"] {
        for (id, side, currency) in [
            ("z", w::OrderMode::Bid, "GRAM"),
            ("b", w::OrderMode::Ask, "GRAM"),
            ("a", w::OrderMode::Bid, "GRAM"),
            ("c", w::OrderMode::Ask, "XTR"),
        ] {
            let mut row = order(id, "2", None);
            let book = row.book.as_mut().unwrap();
            book.venue_id = venue.into();
            book.currency_id = currency.into();
            row.mode = side as i32;
            row.meta.insert("z".into(), "last".into());
            row.meta.insert("a".into(), "first".into());
            rows.push(entity(w::entity::Entity::Order(row)));
        }
    }
    seed(&mut writer, &rows, "before");
    let snapshot = writer.store.snapshot().unwrap();
    let view = writer.reader().view().unwrap();
    let live = snapshot
        .current_manifest(Some(&view.state), || Ok(()))
        .unwrap();
    assert_eq!(live, snapshot.current_manifest(None, || Ok(())).unwrap());
    assert_eq!(live, manifest(&rows).blocks);
}
