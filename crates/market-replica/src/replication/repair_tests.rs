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
    let rows = vec![ask("listing", "1"), bid("bid", "1")];
    let remote = manifest(&rows);
    let plan = RepairPlan::new(&[], remote.clone()).unwrap();
    assert_eq!(plan.read_rows, 2);
    assert_eq!(plan.incoming.len(), 2);
    assert!(plan.replace.is_empty());
    let unchanged = RepairPlan::new(&remote.blocks, remote.clone()).unwrap();
    assert_eq!(unchanged.reused, 2);
    assert_eq!(unchanged.read_rows, 0);
    let changed = manifest(&[ask("listing", "9"), bid("bid", "1"), execution("sale", 2)]);
    let plan = RepairPlan::new(&remote.blocks, changed.clone()).unwrap();
    assert_eq!(plan.reused, 1);
    assert_eq!(plan.replace.len(), 1);
    assert_eq!(plan.incoming.len(), 1);

    let mut malformed = changed.clone();
    malformed.blocks.push(changed.blocks[0].clone());
    assert!(RepairPlan::new(&[], malformed).is_err());
    let mut unsupported = changed;
    unsupported.version += 1;
    assert_eq!(
        RepairPlan::new(&[], unsupported).err().unwrap().code(),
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
            let crate::EntityChanges::Baseline { checkpoint, .. } = changes.try_recv().unwrap()
            else {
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
    // The restored manifest already covers every local row.
    assert_eq!(calls.get(), 0);
    let expected = manifest(&[row]);
    assert_eq!(actual.as_ref(), expected.blocks);
    writer
        .apply(w::Batch {
            cursor: "after".into(),
            changes: vec![upsert(ask("listing", "2"))],
        })
        .unwrap();
    writer.resume_cursor().unwrap();
    let actual = writer.local_sync_manifest(|| Ok(())).unwrap();
    assert_eq!(actual.as_ref(), manifest(&[ask("listing", "2")]).blocks);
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
        ],
    ]
    .concat();
    seed(&mut writer, &original, "before");
    let reader = writer.reader();
    let previous = reader.view().unwrap();

    let expected = [
        catalog,
        vec![
            bid("moved-order", "4"),
            ask("same-ask", "3"),
            bid("keep-bid", "2"),
        ],
    ]
    .concat();
    let before = writer.local_sync_manifest(|| Ok(())).unwrap();
    let remote = manifest(&expected);
    let plan = RepairPlan::new(&before, remote.clone()).unwrap();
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
    let before_apply = reader.view().unwrap();
    writer
        .repair_snapshot(&mut staged, &plan.replace, "after", &|| Ok(()))
        .unwrap();
    assert_eq!(reader.cursor().unwrap(), "after");
    let current = reader.view().unwrap();
    let key = crate::types::Key::order("venue".into(), "same-ask".into());
    assert!(std::sync::Arc::ptr_eq(
        before_apply.state.entity(&key).unwrap(),
        current.state.entity(&key).unwrap()
    ));
    drop((staged, previous, before_apply, current, writer, reader));

    let reopened = ReplicaWriter::open(dir.path(), "blocks").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "after");
    assert_eq!(
        reopened
            .store
            .snapshot()
            .unwrap()
            .current_manifest(None, || Ok(()))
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
                    assert_eq!(id, BlockId::of_entity(&ask("listing", "5")).unwrap());
                    assert_eq!(
                        position,
                        sync_blocks::row_position(&entities.remove(0)).unwrap()
                    );
                }
                let interrupted = matches!(
                    id,
                    BlockId::Book {
                        side: w::OrderMode::Ask,
                        ..
                    }
                ) && (expiring || self.interrupt.swap(false, Ordering::Relaxed));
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
    }
    for initial in [
        Initial::Empty,
        Initial::Partial,
        Initial::Matching,
        Initial::Expiring,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (market, path) = (
            crate::ReplicaRuntime::open(
                directory.path(),
                "test",
                CancellationToken::new(),
                Arc::new(Offline),
            )
            .await
            .unwrap(),
            directory.path().join("active"),
        );
        #[cfg(unix)]
        let original_inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path.join("replica.redb")).unwrap().ino()
        };
        let rows = [
            catalog_rows(),
            vec![
                ask("listing", "5"),
                ask("second", "7"),
                bid("bid", "1"),
                execution("saved", 1),
                execution("backfill-2", 2),
            ],
        ]
        .concat();
        let local = match initial {
            Initial::Partial => {
                [catalog_rows(), vec![ask("listing", "1"), bid("bid", "1")]].concat()
            }
            Initial::Matching => rows
                .iter()
                .filter(|row| !matches!(BlockId::of_entity(row).unwrap(), BlockId::Executions(_)))
                .cloned()
                .collect(),
            Initial::Empty | Initial::Expiring => Vec::new(),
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
                Initial::Empty => !matches!(id, BlockId::Executions(_)),
                Initial::Partial => matches!(
                    id,
                    BlockId::Book {
                        side: w::OrderMode::Ask,
                        ..
                    }
                ),
                Initial::Expiring => matches!(id, BlockId::Book { .. }),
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
                .filter(|id| !matches!(id, BlockId::Executions(_)))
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
        assert!(matches!(
            first_changes,
            crate::EntityChanges::Baseline { .. }
        ));
        let mut query = crate::test_support::read(0, true);
        query.limit = 10;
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
    }
}

#[test]
fn active_replica_never_downloads_or_repairs_execution_days() {
    let live = [ask("a", "2"), bid("b", "1")];
    let mut all = live.to_vec();
    all.extend([execution("sold", 1), execution("late", 400)]);
    let plan = RepairPlan::new(&[], manifest(&all)).unwrap();
    assert_eq!(plan.read_rows, 2);
    assert!(
        plan.incoming
            .keys()
            .all(|id| !matches!(id, BlockId::Executions(_)))
    );
    let unchanged = RepairPlan::new(&manifest(&live).blocks, manifest(&all)).unwrap();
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
