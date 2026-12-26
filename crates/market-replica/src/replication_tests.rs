use crate::ReplicaRuntime;
use crate::SyncState;
use crate::test_support::*;
use market_hub_protocol::wire as w;
use std::{sync::Arc, time::Duration};
use tonic::Status;
use w::entity::Entity as E;

#[tokio::test]
async fn abandoned_returned_snapshot_results_release_resources_off_thread_and_drain() {
    use super::StorageValue;
    use crate::replication::storage_jobs::StorageJobs;
    struct Held {
        _builder: crate::SnapshotBuilder,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.entered.take().unwrap().send(());
            let _ = self.release.recv_timeout(Duration::from_secs(5));
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut writer = crate::ReplicaWriter::open(directory.path(), "cleanup").unwrap();
    let jobs = StorageJobs::new().unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let value = StorageValue::new(
        Held {
            _builder: writer.begin_snapshot().unwrap(),
            entered: Some(entered),
            release: blocked,
        },
        &jobs,
    );
    jobs.close();
    let owner_untracked = tokio::time::timeout(Duration::from_millis(25), jobs.wait())
        .await
        .is_ok();
    drop(value);
    started.await.unwrap();
    let exclusive = writer.begin_snapshot().is_err();
    let mut draining = Box::pin(jobs.drain());
    let premature = tokio::time::timeout(Duration::from_millis(25), &mut draining)
        .await
        .is_ok();
    let _ = release.send(());
    draining.await;
    assert!(
        !owner_untracked,
        "returned values remain tracked while awaiting prefetch"
    );
    assert!(
        exclusive,
        "cleanup must retain the build lease until resources are released"
    );
    assert!(!premature, "recovery must drain off-thread result cleanup");
    assert!(writer.begin_snapshot().is_ok());
}

#[tokio::test]
async fn live_grouping_preserves_bounds_pending_frames_and_terminal_errors() {
    use super::live_deliveries;
    use crate::limits::{MAX_APPLY_BATCHES, MAX_APPLY_BYTES};
    use prost::Message;

    let frame = |index| w::Batch {
        cursor: format!("c{index}"),
        changes: vec![],
    };
    let mut stream = futures_util::stream::iter((0..130).map(|index| Ok(frame(index))));
    let mut pending = None;
    let mut batches = Vec::with_capacity(MAX_APPLY_BATCHES);
    let allocation = batches.as_ptr();
    let mut count = 0;
    for expected in [64, 64, 2] {
        let deliveries = live_deliveries(&mut stream, &mut pending, batches)
            .await
            .unwrap();
        assert_eq!(deliveries.batches.len(), expected);
        for batch in &deliveries.batches {
            assert_eq!(batch.cursor, format!("c{count}"));
            count += 1;
        }
        assert_eq!(deliveries.disconnected.is_some(), count == 130);
        assert!(pending.is_none());
        batches = deliveries.batches;
        assert_eq!(batches.as_ptr(), allocation, "group storage must be reused");
        batches.clear();
    }
    assert_eq!(MAX_APPLY_BATCHES, 64);
    let mut large = order("large", "1", None);
    large.meta.insert("payload".into(), "x".repeat(600 * 1024));
    let mut stream = futures_util::stream::iter((0..3).map(|index| {
        Ok(w::Batch {
            cursor: format!("large{index}"),
            changes: vec![upsert(entity(E::Order(large.clone())))],
        })
    }));
    for index in 0..3 {
        let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
            .await
            .unwrap();
        assert_eq!(deliveries.batches.len(), 1);
        assert_eq!(deliveries.batches[0].cursor, format!("large{index}"));
        assert!(deliveries.batches[0].encoded_len() <= MAX_APPLY_BYTES);
        assert_eq!(pending.is_some(), index < 2);
    }
    let mut stream =
        futures_util::stream::iter([Ok(frame(0)), Err(Status::out_of_range("expired"))]);
    let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
        .await
        .unwrap();
    assert_eq!(deliveries.batches[0].cursor, "c0");
    assert_eq!(
        deliveries.disconnected.unwrap().code(),
        tonic::Code::OutOfRange
    );
}

#[tokio::test]
async fn live_grouping_keeps_the_first_live_batch_after_the_catch_up_boundary() {
    use super::{WatchEvent, live_deliveries};
    let frame = |cursor: &str| {
        WatchEvent::Batch(w::Batch {
            cursor: cursor.into(),
            changes: vec![],
        })
    };
    let mut stream = futures_util::stream::iter([
        Ok(frame("old")),
        Ok(WatchEvent::CaughtUp(1)),
        Ok(frame("live")),
    ]);
    let mut pending = None;
    let replay = live_deliveries(&mut stream, &mut pending, Vec::new())
        .await
        .unwrap();
    assert_eq!(replay.caught_up, Some(1));
    assert_eq!(replay.batches.len(), 1);
    assert_eq!(replay.batches[0].cursor, "old");
    let live = live_deliveries(&mut stream, &mut pending, Vec::new())
        .await
        .unwrap();
    assert_eq!(live.caught_up, None);
    assert_eq!(live.batches.len(), 1);
    assert_eq!(live.batches[0].cursor, "live");
}

#[tokio::test]
async fn live_grouping_does_not_wait_for_another_delivery() {
    use super::live_deliveries;
    use futures_util::FutureExt;
    use tokio_stream::StreamExt;
    let mut stream = tokio_stream::once(Ok(w::Batch {
        cursor: "ready".into(),
        changes: vec![],
    }))
    .chain(tokio_stream::pending());
    let mut pending = None;
    let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(deliveries.batches.len(), 1);
    assert_eq!(deliveries.batches[0].cursor, "ready");
    assert!(deliveries.disconnected.is_none());
}

#[cfg(feature = "profile-allocations")]
#[tokio::test]
#[ignore = "isolated allocation benchmark; use --test-threads=1"]
async fn live_group_buffer_allocation_benchmark() {
    use super::live_deliveries;
    use crate::limits::MAX_APPLY_BATCHES;
    let frames: Vec<_> = (0..1024)
        .map(|index| {
            Ok(w::Batch {
                cursor: format!("c{index}"),
                changes: vec![],
            })
        })
        .collect();
    let mut stream = futures_util::stream::iter(frames);
    let mut pending = None;
    let mut batches = Vec::with_capacity(MAX_APPLY_BATCHES);
    let allocation = batches.as_ptr();
    let region = stats_alloc::Region::new(&stats_alloc::INSTRUMENTED_SYSTEM);
    for _ in 0..16 {
        let deliveries = live_deliveries(&mut stream, &mut pending, batches)
            .await
            .unwrap();
        assert_eq!(deliveries.batches.len(), MAX_APPLY_BATCHES);
        assert!(deliveries.disconnected.is_none());
        batches = deliveries.batches;
        assert_eq!(batches.as_ptr(), allocation);
        batches.clear();
    }
    println!(
        "grouping 1,024 decoded frames into 16 groups: {:?}",
        region.change()
    );
}

#[tokio::test]
async fn cancellation_replays_buffered_frames_after_the_last_admitted_group() {
    use super::live_deliveries;
    use crate::replication::storage_jobs::StorageJobs;
    use futures_util::StreamExt;

    for admitted in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let market = ReplicaRuntime::open(directory.path(), "buffered-cancellation")
            .await
            .unwrap();
        {
            let mut writer = market.replication.writer.lock().unwrap();
            let mut builder = writer.begin_snapshot().unwrap();
            builder.append(&catalog()).unwrap();
            writer
                .install_snapshot(builder.finish("baseline").unwrap())
                .unwrap();
        }
        let frames: Vec<_> = (0..3)
            .map(|index| {
                let mut row = order(&format!("o{index}"), "1", None);
                row.meta.insert("payload".into(), "x".repeat(600 * 1024));
                w::Batch {
                    cursor: format!("c{index}"),
                    changes: vec![upsert(entity(E::Order(row)))],
                }
            })
            .collect();
        let mut stream = futures_util::stream::iter(frames.iter().cloned().map(Ok))
            .chain(futures_util::stream::pending());
        let mut pending = None;
        let deliveries = live_deliveries(&mut stream, &mut pending, Vec::new())
            .await
            .unwrap();
        assert_eq!(deliveries.batches.len(), 1);
        assert_eq!(pending.as_ref().unwrap().cursor, "c1");
        let jobs = StorageJobs::new().unwrap();
        if admitted {
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let mut work = Box::pin(market.replication.mutate(&jobs, move |writer| {
                let _ = started.send(());
                let _ = blocked.recv();
                writer.apply_deliveries(&deliveries.batches)
            }));
            tokio::select! {
                _ = running => {},
                _ = &mut work => panic!("admitted write must be blocked"),
            }
            drop(work);
            drop(pending);
            drop(stream);
            release.send(()).unwrap();
        } else {
            drop(deliveries);
            drop(pending);
            drop(stream);
        }
        jobs.drain().await;
        let first = usize::from(admitted);
        {
            let mut writer = market.replication.writer.lock().unwrap();
            writer.mark(SyncState::Stale);
            assert_eq!(
                writer.resume_cursor().unwrap(),
                if admitted { "c0" } else { "baseline" }
            );
        }
        // A new connection owns a new buffer. Its replay starts strictly after
        // the committed group, not after the frame read ahead by the old one.
        let replay = futures_util::stream::iter(frames.into_iter().skip(first).map(Ok)).chain(
            futures_util::stream::once(async {
                Err(Status::unavailable("closed after complete frames"))
            }),
        );
        tokio::pin!(replay);
        let mut pending = None;
        let mut batches = Vec::new();
        for index in first..3 {
            let mut deliveries = live_deliveries(&mut replay, &mut pending, batches)
                .await
                .unwrap();
            assert_eq!(deliveries.batches[0].cursor, format!("c{index}"));
            market
                .replication
                .writer
                .lock()
                .unwrap()
                .apply_deliveries(&deliveries.batches)
                .unwrap();
            assert_eq!(market.reader.cursor().unwrap(), format!("c{index}"));
            assert_eq!(deliveries.disconnected.is_some(), index == 2);
            deliveries.batches.clear();
            batches = deliveries.batches;
        }
        // These deliberately large transport fixtures exceed the separate
        // public page budget; inspect the replicated state directly.
        assert_eq!(
            market
                .reader
                .view()
                .unwrap()
                .state
                .range(None, Some(crate::types::EntityKind::Order))
                .count(),
            3
        );
    }
}

#[tokio::test]
async fn reconnect_after_failed_publication_repairs_history_and_replays_remaining_frames() {
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, transport::Server};
    type Stream<T> = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<T, Status>> + Send>>;
    #[derive(Clone)]
    struct Peer {
        cursors: tokio::sync::mpsc::UnboundedSender<String>,
        fail_watch_setup: Arc<std::sync::atomic::AtomicBool>,
    }
    #[tonic::async_trait]
    impl w::market_read_server::MarketRead for Peer {
        type GetSnapshotManifestStream = Stream<w::SnapshotManifest>;
        type ReadSnapshotBlocksStream = Stream<w::SnapshotRows>;
        async fn open_snapshot(
            &self,
            _: tonic::Request<w::Empty>,
        ) -> Result<tonic::Response<w::SnapshotSession>, tonic::Status> {
            Err(tonic::Status::unimplemented(
                "coordinated snapshots unavailable",
            ))
        }
        async fn read_snapshot_blocks(
            &self,
            _: tonic::Request<w::SnapshotBlocksRequest>,
        ) -> Result<tonic::Response<Self::ReadSnapshotBlocksStream>, tonic::Status> {
            Err(tonic::Status::unimplemented(
                "coordinated snapshots unavailable",
            ))
        }
        async fn get_snapshot_manifest(
            &self,
            _: Request<w::SnapshotToken>,
        ) -> Result<Response<Self::GetSnapshotManifestStream>, Status> {
            Err(Status::unimplemented("execution manifest unavailable"))
        }

        async fn close_snapshot(
            &self,
            _: tonic::Request<w::SnapshotToken>,
        ) -> Result<tonic::Response<w::Empty>, tonic::Status> {
            Ok(tonic::Response::new(w::Empty {}))
        }

        async fn books(
            &self,
            _: Request<w::BooksRequest>,
        ) -> Result<Response<w::BooksPage>, Status> {
            Err(Status::unimplemented("unused"))
        }
        type ReadStream = Stream<w::Page>;
        async fn read(
            &self,
            _: Request<w::ReadRequest>,
        ) -> Result<Response<Self::ReadStream>, Status> {
            panic!("ordinary publication recovery must not request a hub snapshot");
        }
        type WatchStream = Stream<w::Batch>;
        async fn watch(
            &self,
            request: Request<w::WatchRequest>,
        ) -> Result<Response<Self::WatchStream>, Status> {
            use futures_util::StreamExt;
            let cursor = request.into_inner().after_cursor;
            let first = match cursor.as_str() {
                "baseline" => 0,
                "c0" => 1,
                "c1" => 2,
                _ => panic!("unexpected resume cursor: {cursor}"),
            };
            let _ = self.cursors.send(cursor);
            if self
                .fail_watch_setup
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Status::unavailable("test transient Watch setup failure"));
            }
            // An EOF after c1 must resume the live intake in place. Use the
            // c0 reconnect case so the initial failed publication stays isolated.
            let interrupted = first == 1;
            let end = if interrupted { 2 } else { 3 };
            let frames = (first..end).map(|index| {
                let mut row = order(&format!("o{index}"), "1", (index == 0).then_some(42));
                row.meta.insert("payload".into(), "x".repeat(600 * 1024));
                Ok(w::Batch {
                    cursor: format!("c{index}"),
                    changes: vec![upsert(entity(E::Order(row)))],
                })
            });
            if interrupted {
                return Ok(Response::new(Box::pin(futures_util::stream::iter(frames))));
            }
            Ok(Response::new(Box::pin(
                futures_util::stream::iter(frames).chain(futures_util::stream::pending()),
            )))
        }
    }
    for snapshot_publication in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let market = ReplicaRuntime::open(directory.path(), "publication-reconnect")
            .await
            .unwrap();
        {
            let mut writer = market.replication.writer.lock().unwrap();
            let mut builder = writer.begin_snapshot().unwrap();
            builder.append(&catalog()).unwrap();
            writer.fail_publish_once = snapshot_publication;
            let result = writer.install_snapshot(builder.finish("baseline").unwrap());
            assert_eq!(result.is_err(), snapshot_publication);
            writer.mark(SyncState::Stale);
            if !snapshot_publication {
                writer.fail_publish_once = true;
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = market_hub_client::HubClient::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "test.private-test-token".into(),
        )
        .unwrap();
        let (cursors, mut resumes) = tokio::sync::mpsc::unbounded_channel();
        let server_stop = tokio_util::sync::CancellationToken::new();
        let server = tokio::spawn(
            Server::builder()
                .add_service(w::market_read_server::MarketReadServer::new(Peer {
                    cursors,
                    fail_watch_setup: Arc::new(std::sync::atomic::AtomicBool::new(
                        snapshot_publication,
                    )),
                }))
                .serve_with_incoming_shutdown(
                    TcpListenerStream::new(listener),
                    server_stop.clone().cancelled_owned(),
                ),
        );
        let stop = tokio_util::sync::CancellationToken::new();
        let reader = market.reader;
        let history = reader.read_revision(&read(0, true)).ok();
        let worker = tokio::spawn(market.replication.run(hub, stop.clone()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while reader.cursor().unwrap_or_default() != "c2" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(resumes.recv().await.unwrap(), "baseline");
        if snapshot_publication {
            assert_eq!(
                resumes.recv().await.unwrap(),
                "baseline",
                "a failed Watch setup must resume the prepared snapshot without a Read"
            );
        } else {
            assert_eq!(resumes.recv().await.unwrap(), "c0");
            assert_eq!(resumes.recv().await.unwrap(), "c1");
        }
        let view = reader.view().unwrap();
        assert_eq!(
            view.state
                .range(None, Some(crate::types::EntityKind::Order))
                .count(),
            2
        );
        let sale = view
            .execution_snapshot()
            .unwrap()
            .execution(&crate::types::Position {
                executed_at_ms: 42,
                venue_id: "venue".into(),
                order_id: "o0".into(),
            })
            .unwrap()
            .unwrap();
        assert_eq!(order_entity(&sale).unwrap().id, "o0");
        assert_ne!(history, Some(reader.read_revision(&read(0, true)).unwrap()));
        assert_eq!(reader.status().state, SyncState::Live);
        stop.cancel();
        worker.await.unwrap().unwrap();
        server_stop.cancel();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn draining_cancelled_storage_work_waits_for_returned_builder_cleanup() {
    use crate::replication::storage_jobs::StorageJobs;
    use tokio::sync::oneshot;

    struct HeldBuilder {
        _builder: crate::SnapshotBuilder,
        dropping: Option<oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Drop for HeldBuilder {
        fn drop(&mut self) {
            let _ = self.dropping.take().unwrap().send(());
            let _ = self.release.recv();
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut writer = crate::ReplicaWriter::open(directory.path(), "cancelled-work").unwrap();
    let jobs = StorageJobs::new().unwrap();
    let (started, running) = oneshot::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let (dropping, dropped) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let builder = writer.begin_snapshot().unwrap();
    let mut work = Box::pin(jobs.run(move || {
        let _ = started.send(());
        let _ = finished.recv();
        Ok(HeldBuilder {
            _builder: builder,
            dropping: Some(dropping),
            release: released,
        })
    }));
    tokio::select! {
        _ = running => {},
        _ = &mut work => panic!("storage job must wait for cancellation"),
    }
    drop(work);
    finish.send(()).unwrap();
    dropped.await.unwrap();
    let mut drained = Box::pin(jobs.drain());
    let premature = tokio::time::timeout(Duration::from_millis(25), &mut drained)
        .await
        .is_ok();
    // Always release the blocking destructor before asserting, including when
    // the regression occurs, so a failed assertion cannot hang runtime exit.
    release.send(()).unwrap();
    drained.await;
    assert!(
        !premature,
        "draining must include abandoned result destruction"
    );
    assert!(!writer.reader().status().ready);
    jobs.reopen();
    assert!(writer.begin_snapshot().is_ok());
    assert_eq!(jobs.run(|| Ok(42)).await.unwrap(), 42);
    jobs.drain().await;
}

#[tokio::test]
async fn cancellation_drains_an_admitted_prepared_publication_retry_without_rebuilding() {
    use crate::replication::storage_jobs::StorageJobs;
    let directory = tempfile::tempdir().unwrap();
    let market = ReplicaRuntime::open(directory.path(), "cancelled-publication")
        .await
        .unwrap();
    let prepared = {
        let mut writer = market.replication.writer.lock().unwrap();
        let mut builder = writer.begin_snapshot().unwrap();
        builder.append(&catalog()).unwrap();
        writer
            .install_snapshot(builder.finish("baseline").unwrap())
            .unwrap();
        writer.mark(SyncState::Stale);
        writer.fail_publish_once = true;
        assert!(
            writer
                .apply(w::Batch {
                    cursor: "next".into(),
                    changes: vec![upsert(entity(E::Order(order("listing", "1", None))))]
                })
                .is_err()
        );
        match &writer.publication {
            crate::PublicationState::Prepared { view, .. } => view.clone(),
            _ => unreachable!(),
        }
    };
    let jobs = StorageJobs::new().unwrap();
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let mut work = Box::pin(market.replication.mutate(&jobs, move |writer| {
        let _ = started.send(());
        let _ = blocked.recv();
        writer.resume_cursor()
    }));
    tokio::select! { _ = running => {}, _ = &mut work => panic!("retry must be blocked") }
    drop(work);
    release.send(()).unwrap();
    jobs.drain().await;
    assert!(prepared.revisions.sequence == market.reader.view().unwrap().revisions.sequence);
    assert_eq!(market.reader.cursor().unwrap(), "next");
    assert_eq!(market.reader.status().state, SyncState::Stale);
    let mut writer = market.replication.writer.lock().unwrap();
    assert!(matches!(
        writer.publication,
        crate::PublicationState::Current
    ));
    writer.resume_cursor().unwrap();
    assert!(prepared.revisions.sequence == market.reader.view().unwrap().revisions.sequence);
}

#[tokio::test]
async fn storage_panic_releases_tracking_and_preserves_the_published_replica() {
    use crate::replication::storage_jobs::StorageJobs;
    let directory = tempfile::tempdir().unwrap();
    let mut writer = crate::ReplicaWriter::open(directory.path(), "panicked-work").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    writer
        .install_snapshot(builder.finish("saved").unwrap())
        .unwrap();
    let builder = writer.begin_snapshot().unwrap();
    let jobs = StorageJobs::new().unwrap();
    let error = jobs
        .run::<()>(move || {
            let _builder = builder;
            panic!("test storage worker panic");
        })
        .await
        .unwrap_err();
    jobs.drain().await;
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(writer.cursor().unwrap(), "saved");
    assert!(writer.reader().status().ready);
    assert!(writer.begin_snapshot().is_ok());
}

#[test]
fn only_a_rejected_watch_cursor_forces_block_sync_after_publication() {
    use super::{phase, watch_cursor_rejected};
    for stage in ["watch.receive", "watch.setup"] {
        assert!(watch_cursor_rejected(&phase(
            Status::failed_precondition("expired"),
            stage
        )));
        assert!(!watch_cursor_rejected(&phase(
            Status::unavailable("offline"),
            stage
        )));
    }
    assert!(!watch_cursor_rejected(&Status::invalid_argument(
        "local validation"
    )));
    assert!(!watch_cursor_rejected(&phase(
        Status::failed_precondition("closed"),
        "watch.journal"
    )));
}
