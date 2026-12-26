use super::*;
use crate::{ReplicaWriter, test_support::catalog};
use std::time::Duration;
async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker did not advance");
}
fn frame(n: usize) -> w::Batch {
    w::Batch {
        cursor: format!("c{n}"),
        changes: vec![],
    }
}

#[tokio::test]
async fn full_journal_keeps_projecting_orders_and_requires_a_new_checkpoint() {
    use crate::test_support::{entity, order, upsert};

    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "journal-projection-only").unwrap();
    let lease = writer.begin_sync_journal().unwrap();
    let journal = lease.journal();
    let reader = writer.reader();
    let mut activity = reader.entity_changes();
    let mut state = crate::State::default();
    state.apply(catalog().iter()).unwrap();
    let projection = ActiveRecovery::new(
        reader.clone(),
        None,
        state,
        writer.store.snapshot().unwrap(),
        "baseline".into(),
        &|| Ok(()),
    )
    .unwrap();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(2);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let initial = frame(0);
    let mut pipe = JournalWatch::start_with_budget(
        stream,
        journal.clone(),
        &jobs,
        initial.encoded_len() as u64,
    );
    assert!(
        pipe.project(StorageValue::new(projection, &jobs))
            .await
            .unwrap()
    );
    assert!(matches!(
        activity.try_recv().unwrap(),
        crate::EntityChanges::Baseline { .. }
    ));
    send.send(Ok(initial)).await.unwrap();
    until(|| journal.stats().unwrap().deliveries == 1).await;

    for (n, price) in [(1, "2"), (2, "3")] {
        let delivery = w::Batch {
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "ask", price, None,
            ))))],
            ..frame(n)
        };
        send.send(Ok(delivery)).await.unwrap();
        until(|| {
            reader.active_orders([("venue", "ask")]).unwrap()[0]
                .as_ref()
                .and_then(|row| crate::state::order(row))
                .is_some_and(|row| row.price == price)
        })
        .await;
        assert!(reader.status().active_live);
        let crate::EntityChanges::Batch { changes, .. } =
            tokio::time::timeout(Duration::from_secs(1), activity.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("live activity must survive a full recovery journal");
        };
        assert_eq!(
            crate::state::order(changes[0].after.as_ref().unwrap())
                .unwrap()
                .price,
            price
        );
    }
    assert_eq!(journal.stats().unwrap().deliveries, 1);
    assert_eq!(writer.cursor().unwrap(), "");
    let error = pipe.begin_finalization().await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.metadata().get("market-replica-phase").unwrap(),
        "snapshot.rebase"
    );
    assert!(pipe.handoff().await.is_err());
    jobs.shutdown().await;
}

#[tokio::test]
async fn journal_capacity_failure_after_finalization_stops_watch() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "full-finalizing-journal").unwrap();
    let lease = writer.begin_sync_journal().unwrap();
    let journal = lease.journal();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(1);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut pipe = JournalWatch::start_with_budget(stream, journal.clone(), &jobs, 0);
    pipe.begin_finalization().await.unwrap();
    send.send(Ok(frame(0))).await.unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        pipe.healthy(std::future::pending::<Result<(), Status>>()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    assert_eq!(journal.stats().unwrap().deliveries, 0);
    assert!(pipe.handoff().await.is_err());
    jobs.shutdown().await;
}

#[tokio::test]
async fn failure_during_builder_creation_drains_the_abandoned_result_before_retry() {
    let directory = tempfile::tempdir().unwrap();
    let writer = ReplicaWriter::open(directory.path(), "cancel-create").unwrap();
    let replication = super::super::ReplicationWorker {
        writer: Arc::new(std::sync::Mutex::new(writer)),
    };
    let jobs = StorageJobs::new().unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocking_jobs = jobs.clone();
    let blocker = tokio::spawn(async move {
        blocking_jobs
            .run(move || {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    let (send, receive) = mpsc::channel(10);
    let mut stream =
        BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let cleanup = jobs.clone();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let mut setup = Box::pin(stream.healthy(async {
        entered.send(()).unwrap();
        replication
            .mutate(&jobs, move |writer| {
                writer
                    .begin_snapshot()
                    .map(|builder| StorageValue::new(builder, &cleanup))
            })
            .await
    }));
    tokio::select! {
        _ = ready => {},
        _ = &mut setup => panic!("creation must be queued behind the storage job"),
    }
    send.send(Err(Status::unavailable("disconnected during creation")))
        .await
        .unwrap();
    let error = match tokio::time::timeout(Duration::from_secs(1), &mut setup)
        .await
        .unwrap()
    {
        Ok(_) => panic!("Watch failure must interrupt builder setup"),
        Err(error) => error,
    };
    assert_eq!(error.code(), tonic::Code::Unavailable);
    drop(setup);
    drop(stream);
    release.send(()).unwrap();
    blocker.await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), jobs.drain())
        .await
        .unwrap();
    jobs.reopen();
    {
        let mut writer = replication.writer.lock().unwrap();
        assert!(writer.cursor().unwrap().is_empty());
        assert!(!writer.reader().status().ready);
        assert!(writer.begin_snapshot().is_ok());
    }
    jobs.shutdown().await;
}

#[tokio::test]
async fn replay_watermark_stays_finite_while_new_deliveries_arrive() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "replay-watermark").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let jobs = StorageJobs::new().unwrap();
    let mut journal = StorageValue::new(builder.journal(), &jobs);
    let (send, receive) = mpsc::channel(100);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let pipe = JournalWatch::start(stream, journal.get().clone(), &jobs);
    for n in 0..70 {
        send.send(Ok(frame(n))).await.unwrap();
    }
    until(|| journal.get().stats().unwrap().deliveries == 70).await;
    let end = journal.get().stats().unwrap().deliveries;
    let mut position = 0;
    let mut received = 70;
    let mut checkpoint = String::new();
    while position < end {
        // A moving catch-up target would absorb these on every iteration.
        for n in received..received + 10 {
            send.send(Ok(frame(n))).await.unwrap();
        }
        received += 10;
        until(|| journal.get().stats().unwrap().deliveries == received as u64).await;
        let replayed = builder.replay_chunk(position, end).unwrap().unwrap();
        position = replayed.next_position;
        checkpoint = replayed.cursor;
        assert!(position <= end);
    }
    assert_eq!(position, 70);
    assert_eq!(checkpoint, "c69");
    assert!(builder.replay_chunk(position, end).unwrap().is_none());
    let snapshot = builder.finish_streaming(&checkpoint).unwrap();
    let stream = pipe.handoff().await.unwrap();
    let count = snapshot.seal_journal().unwrap().deliveries;
    writer.install_snapshot(snapshot).unwrap();
    let mut stream = replay_tail(journal, position, count, &jobs, stream);
    for n in 70..received {
        assert_eq!(
            stream.next().await.unwrap().unwrap().cursor,
            format!("c{n}")
        );
    }
    // Exhaust the tail while the live source stays idle. Its database must
    // be released now, rather than retained for the lifetime of the Watch.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.next())
            .await
            .is_err()
    );
    until(|| {
        std::fs::read_dir(directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("building-journal-")
        })
    })
    .await;
    send.send(Ok(frame(received))).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().cursor,
        format!("c{received}")
    );
    drop(stream);
    jobs.shutdown().await;
}
#[tokio::test]
async fn cancelled_handoff_drains_its_admitted_write_before_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "cancel-handoff").unwrap();
    let builder = writer.begin_snapshot().unwrap();
    let journal = builder.journal();
    let lock = journal.hold_write_for_test();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(10);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let pipe = JournalWatch::start(stream, journal.clone(), &jobs);
    send.send(Ok(frame(0))).await.unwrap();
    until(|| journal.admitted_for_test() >= 2).await;
    let mut handoff = Box::pin(pipe.handoff());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut handoff)
            .await
            .is_err()
    );
    // Drop the future itself, including its detached join handle.
    drop(handoff);
    drop(builder);
    drop(journal);
    assert!(writer.begin_snapshot().is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), jobs.drain())
            .await
            .is_err()
    );
    drop(lock);
    tokio::time::timeout(Duration::from_secs(3), jobs.drain())
        .await
        .unwrap();
    jobs.reopen();
    assert!(send.is_closed(), "abandoned handoff must stop intake");
    assert!(writer.begin_snapshot().is_ok());
    assert!(!writer.reader().status().ready);
    jobs.shutdown().await;
}
#[tokio::test]
async fn cancelled_tail_read_drains_before_reconnecting() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "cancel-tail").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    builder.journal().push(&frame(0)).unwrap();
    let jobs = StorageJobs::new().unwrap();
    let journal = StorageValue::new(builder.journal(), &jobs);
    writer
        .install_snapshot(builder.finish("baseline").unwrap())
        .unwrap();
    let (send, receive) = mpsc::channel(10);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut stream = replay_tail(journal, 0, 1, &jobs, stream);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocking_jobs = jobs.clone();
    let blocked = tokio::spawn(async move {
        blocking_jobs
            .journal(move || {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.next())
            .await
            .is_err()
    );
    drop(stream);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), jobs.drain())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    blocked.await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), jobs.drain())
        .await
        .unwrap();
    assert!(send.is_closed());
    jobs.reopen();
    assert_eq!(writer.resume_cursor().unwrap(), "baseline");
    assert!(writer.begin_snapshot().is_ok());
    jobs.shutdown().await;
}
#[tokio::test]
async fn disconnect_during_admitted_publication_keeps_the_checkpoint_and_ordered_tail() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "publish-disconnect").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let journal = builder.journal();
    journal.push(&frame(0)).unwrap();
    assert_eq!(builder.replay(0).unwrap().as_deref(), Some("c0"));
    journal.push(&frame(1)).unwrap();
    let snapshot = builder.finish_streaming("c0").unwrap();
    let jobs = StorageJobs::new().unwrap();
    let journal = StorageValue::new(journal, &jobs);
    let (send, receive) = mpsc::channel(10);
    let mut stream =
        BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    stream.healthy(async { Ok(()) }).await.unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let publishing_jobs = jobs.clone();
    let publication = tokio::spawn(async move {
        publishing_jobs
            .run(move || {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                let end = snapshot.seal_journal()?.deliveries;
                writer.install_snapshot(snapshot)?;
                Ok((writer, end))
            })
            .await
            .unwrap()
    });
    ready.await.unwrap();
    send.send(Ok(frame(2))).await.unwrap();
    send.send(Err(Status::unavailable("disconnected during publication")))
        .await
        .unwrap();
    until(|| stream.failed.borrow().is_some()).await;
    release.send(()).unwrap();
    let (mut writer, end) = publication.await.unwrap();
    assert_eq!(writer.cursor().unwrap(), "c0");
    let mut stream = replay_tail(journal, 1, end, &jobs, stream);
    for n in 1..=2 {
        let batch = stream.next().await.unwrap().unwrap();
        assert_eq!(batch.cursor, format!("c{n}"));
        writer.apply(batch).unwrap();
    }
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(
        error.metadata().get("market-replica-phase").unwrap(),
        "watch.receive"
    );
    assert_eq!(writer.resume_cursor().unwrap(), "c2");
    drop(stream);
    jobs.shutdown().await;
    drop(writer);
    assert_eq!(
        ReplicaWriter::open(directory.path(), "publish-disconnect")
            .unwrap()
            .cursor()
            .unwrap(),
        "c2"
    );
}
#[tokio::test]
async fn intake_and_journaling_progress_independently_and_handoff_is_exact() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "pipeline").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let staging_lock = builder.hold_write_for_test();
    let journal = builder.journal();
    let journal_lock = journal.hold_write_for_test();
    let jobs = StorageJobs::new().unwrap();
    let polled = Arc::new(AtomicU64::new(0));
    let reads = polled.clone();
    let total = MAX_WATCH_QUEUE_BATCHES + 2 * MAX_APPLY_BATCHES;
    let source = futures_util::stream::iter((0..total).map(move |n| {
        reads.fetch_add(1, Ordering::Relaxed);
        Ok(frame(n))
    }))
    .chain(futures_util::stream::pending());
    let stream = BufferedWatch::start(source, &jobs);
    let pipe = JournalWatch::start(stream, journal.clone(), &jobs);
    until(|| pipe.stats.received.load(Ordering::Relaxed) >= MAX_WATCH_QUEUE_BATCHES as u64).await;
    assert!(
        polled.load(Ordering::Relaxed) <= (MAX_WATCH_QUEUE_BATCHES + MAX_APPLY_BATCHES + 2) as u64,
        "full intake must apply bounded backpressure"
    );
    assert!(pipe.stats.peak_bytes.load(Ordering::Relaxed) <= MAX_WATCH_QUEUE_BYTES as u64);
    drop(journal_lock);
    until(|| journal.stats().unwrap().deliveries == total as u64).await;
    // The snapshot transaction is still held: a shared DB/writer would deadlock here.
    drop(staging_lock);
    let mut stream = pipe.handoff().await.unwrap();
    let mut position = 0;
    let mut checkpoint = String::new();
    while let Some(replayed) = builder.replay_chunk(position, total as u64).unwrap() {
        position = replayed.next_position;
        checkpoint = replayed.cursor;
    }
    assert_eq!(position, total as u64);
    assert_eq!(checkpoint, format!("c{}", total - 1));
    writer
        .install_snapshot(builder.finish(&checkpoint).unwrap())
        .unwrap();
    assert_eq!(writer.cursor().unwrap(), checkpoint);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.next())
            .await
            .is_err(),
        "handoff must not replay already journaled frames"
    );
    drop(stream);
    jobs.shutdown().await;
}
#[tokio::test]
async fn handoff_keeps_unjournaled_overflow_in_order_and_intake_running() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "handoff").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let journal = builder.journal();
    let lock = journal.hold_write_for_test();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(10);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut row = crate::test_support::order("large", "1", None);
    row.meta.insert("payload".into(), "x".repeat(600 * 1024));
    // Queue before starting the consumer: its first group must retain the
    // second oversized-for-the-group frame in its separate overflow slot.
    for n in 0..3 {
        send.send(Ok(w::Batch {
            cursor: format!("c{n}"),
            changes: vec![crate::test_support::upsert(crate::test_support::entity(
                w::entity::Entity::Order(row.clone()),
            ))],
        }))
        .await
        .unwrap();
    }
    until(|| stream.stats.received.load(Ordering::Relaxed) == 3).await;
    let pipe = JournalWatch::start(stream, journal.clone(), &jobs);
    until(|| journal.admitted_for_test() >= 2).await;
    let mut handoff = Box::pin(pipe.handoff());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut handoff)
            .await
            .is_err()
    );
    drop(lock);
    let mut stream = handoff.await.unwrap();
    assert_eq!(journal.stats().unwrap().deliveries, 1);
    let lock = builder.hold_write_for_test();
    send.send(Ok(frame(3))).await.unwrap();
    until(|| stream.stats.received.load(Ordering::Relaxed) == 4).await;
    drop(lock);
    assert_eq!(builder.replay(0).unwrap(), Some("c0".into()));
    writer
        .install_snapshot(builder.finish("c0").unwrap())
        .unwrap();
    for n in 1..4 {
        assert_eq!(
            stream.next().await.unwrap().unwrap().cursor,
            format!("c{n}")
        );
    }
    drop(stream);
    drop(send);
    jobs.shutdown().await;
}
#[tokio::test]
async fn upstream_failure_is_reported_while_journal_writer_is_blocked() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "failed").unwrap();
    let builder = writer.begin_snapshot().unwrap();
    let journal = builder.journal();
    let lock = journal.hold_write_for_test();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(10);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut pipe = JournalWatch::start(stream, journal.clone(), &jobs);
    send.send(Ok(frame(0))).await.unwrap();
    until(|| journal.admitted_for_test() >= 2).await;
    let mut expired = Status::failed_precondition("cursor expired or hub restarted; restart Read");
    expired
        .metadata_mut()
        .insert("market-reset-reason", "retention".parse().unwrap());
    send.send(Err(expired)).await.unwrap();
    let error = tokio::time::timeout(
        Duration::from_millis(500),
        pipe.healthy(futures_util::future::pending::<Result<(), Status>>()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.metadata().get("market-replica-phase").unwrap(),
        "watch.receive"
    );
    assert_eq!(
        error.metadata().get("market-reset-reason").unwrap(),
        "retention"
    );
    drop(pipe);
    drop(builder);
    let premature = tokio::time::timeout(Duration::from_millis(20), jobs.drain())
        .await
        .is_ok();
    assert!(
        !premature,
        "shutdown/recovery must drain admitted journal writes"
    );
    drop(lock);
    jobs.drain().await;
    jobs.reopen();
    assert!(!writer.reader().status().ready);
    assert!(writer.begin_snapshot().is_ok());
    jobs.shutdown().await;
}
#[tokio::test]
async fn journal_runs_through_finalization_and_its_tail_precedes_live_intake() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "finalization").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let jobs = StorageJobs::new().unwrap();
    let mut journal = StorageValue::new(builder.journal(), &jobs);
    let (send, receive) = mpsc::channel(16);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut pipe = JournalWatch::start(stream, journal.get().clone(), &jobs);
    send.send(Ok(frame(0))).await.unwrap();
    until(|| journal.get().stats().unwrap().deliveries == 1).await;
    assert_eq!(builder.replay(0).unwrap(), Some("c0".into()));
    let lock = builder.hold_write_for_test();
    let finalizing = jobs.run(move || builder.finish_streaming("c0"));
    tokio::pin!(finalizing);
    let progress = async {
        for n in 1..10 {
            send.send(Ok(frame(n))).await.unwrap();
        }
        until(|| journal.get().stats().unwrap().deliveries == 10).await;
        drop(lock);
        Ok::<(), Status>(())
    };
    let (snapshot, ()) = pipe
        .healthy(async { tokio::try_join!(&mut finalizing, progress) })
        .await
        .unwrap();
    let stream = pipe.handoff().await.unwrap();
    let count = snapshot.seal_journal().unwrap().deliveries;
    assert_eq!(count, 10);
    writer.install_snapshot(snapshot).unwrap();
    assert_eq!(
        writer.cursor().unwrap(),
        "c0",
        "unreplayed tail must not advance the durable snapshot checkpoint"
    );
    let mut stream = replay_tail(journal, 1, count, &jobs, stream);
    send.send(Ok(frame(10))).await.unwrap();
    for n in 1..=10 {
        assert_eq!(
            stream.next().await.unwrap().unwrap().cursor,
            format!("c{n}")
        );
    }
    drop(stream);
    drop(send);
    jobs.shutdown().await;
}
#[tokio::test]
async fn cancelled_finalization_releases_the_prepared_result_without_replacing_the_replica() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "cancel-finalize").unwrap();
    let mut previous = writer.begin_snapshot().unwrap();
    previous.append(&catalog()).unwrap();
    writer
        .install_snapshot(previous.finish("saved").unwrap())
        .unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let journal = builder.journal();
    let lock = builder.hold_write_for_test();
    let jobs = StorageJobs::new().unwrap();
    let (send, receive) = mpsc::channel(10);
    let stream = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let mut pipe = JournalWatch::start(stream, journal.clone(), &jobs);
    let cleanup = jobs.clone();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let mut finalizing = Box::pin(pipe.healthy(jobs.run(move || {
        entered.send(()).unwrap();
        builder
            .finish_streaming("replacement")
            .map(|snapshot| StorageValue::new(snapshot, &cleanup))
    })));
    tokio::select! {
        _ = ready => {},
        _ = &mut finalizing => panic!("finalization must wait on the held writer"),
    }
    send.send(Ok(frame(0))).await.unwrap();
    until(|| journal.stats().unwrap().deliveries == 1).await;
    drop(finalizing);
    drop(pipe);
    drop(journal);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), jobs.drain())
            .await
            .is_err()
    );
    drop(lock);
    tokio::time::timeout(Duration::from_secs(3), jobs.drain())
        .await
        .unwrap();
    jobs.reopen();
    assert!(send.is_closed());
    assert_eq!(writer.resume_cursor().unwrap(), "saved");
    assert!(writer.begin_snapshot().is_ok());
    jobs.shutdown().await;
}
#[tokio::test]
async fn large_deliveries_respect_byte_budget_and_cancellation_releases_a_full_queue() {
    let jobs = StorageJobs::new().unwrap();
    let mut order = crate::test_support::order("large", "1", None);
    order.meta.insert("payload".into(), "x".repeat(600 * 1024));
    let source = futures_util::stream::iter((0..50).map(move |n| {
        Ok(w::Batch {
            cursor: format!("c{n}"),
            changes: vec![crate::test_support::upsert(crate::test_support::entity(
                w::entity::Entity::Order(order.clone()),
            ))],
        })
    }))
    .chain(futures_util::stream::pending());
    let stream = BufferedWatch::start(source, &jobs);
    let capacity = (MAX_WATCH_QUEUE_BYTES / (600 * 1024)) as u64;
    until(|| stream.stats.received.load(Ordering::Relaxed) >= capacity).await;
    assert_eq!(stream.stats.received.load(Ordering::Relaxed), capacity);
    assert!(stream.stats.peak_bytes.load(Ordering::Relaxed) <= MAX_WATCH_QUEUE_BYTES as u64);
    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), jobs.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn stalled_live_application_keeps_intake_journaling_and_reclaims_caught_up_prefix() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "follow-journal").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let jobs = StorageJobs::new().unwrap();
    let journal = builder.journal();
    let (send, receive) = mpsc::channel(16);
    let input = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let total = MAX_WATCH_QUEUE_BATCHES + 512;
    let budget = (0..total).map(|i| frame(i).encoded_len() as u64).sum();
    let pipe = JournalWatch::start_with_budget(input, journal.clone(), &jobs, budget);
    for n in 0..128 {
        send.send(Ok(frame(n))).await.unwrap();
    }
    until(|| journal.stats().unwrap().deliveries == 128).await;

    let mut snapshot = builder.finish_streaming("base").unwrap();
    let lease = StorageValue::new(snapshot.take_journal_lease(), &jobs);
    writer.install_snapshot(snapshot).unwrap();
    let mut stream = follow_journal(
        StorageValue::new(journal.clone(), &jobs),
        0,
        &jobs,
        pipe,
        lease,
    );
    // The journal must keep accepting more than a full queue while apply stalls.
    for n in 128..total {
        send.send(Ok(frame(n))).await.unwrap();
    }
    until(|| journal.stats().unwrap().deliveries == total as u64).await;
    for n in 0..total {
        let WatchEvent::Batch(batch) = stream.next().await.unwrap().unwrap() else {
            panic!("caught-up marker before the journal drained");
        };
        assert_eq!(batch.cursor, format!("c{n}"));
    }
    let stats = journal.stats().unwrap();
    assert!(stats.discarded >= 256);
    assert!(stats.discarded_bytes > 0);
    assert_eq!(stats.deliveries, total as u64);
    // The temporary journal is released once caught up even if the source idles.
    drop(journal);
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        WatchEvent::CaughtUp(end) if end == total as u64
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.next())
            .await
            .is_err()
    );
    until(|| {
        std::fs::read_dir(directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("building-journal-")
        })
    })
    .await;
    send.send(Ok(frame(600))).await.unwrap();
    let WatchEvent::Batch(batch) = stream.next().await.unwrap().unwrap() else {
        panic!("unexpected second caught-up marker");
    };
    assert_eq!(batch.cursor, "c600");
    drop(stream);
    jobs.shutdown().await;
}

#[tokio::test]
async fn replay_reads_committed_prefix_while_next_journal_append_is_blocked() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "replay-during-write").unwrap();
    let mut builder = writer.begin_snapshot().unwrap();
    builder.append(&catalog()).unwrap();
    let jobs = StorageJobs::new().unwrap();
    let journal = builder.journal();
    journal
        .push_many(&(0..320).map(frame).collect::<Vec<_>>())
        .unwrap();
    let mut snapshot = builder.finish_streaming("base").unwrap();
    let lease = StorageValue::new(snapshot.take_journal_lease(), &jobs);
    writer.install_snapshot(snapshot).unwrap();
    let (send, receive) = mpsc::channel(2);
    let input = BufferedWatch::start(tokio_stream::wrappers::ReceiverStream::new(receive), &jobs);
    let pipe = JournalWatch::start(input, journal.clone(), &jobs);
    let mut stream = follow_journal(
        StorageValue::new(journal.clone(), &jobs),
        0,
        &jobs,
        pipe,
        lease,
    );
    let idle = journal.admitted_for_test();
    let lock = journal.hold_write_for_test();
    send.send(Ok(frame(320))).await.unwrap();
    until(|| journal.admitted_for_test() > idle).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        for index in 0..320 {
            let WatchEvent::Batch(batch) = stream.next().await.unwrap().unwrap() else {
                panic!("handoff before the committed prefix drained");
            };
            assert_eq!(batch.cursor, format!("c{index}"));
        }
    })
    .await
    .expect("replay waited for an unrelated journal append");
    assert_eq!(journal.stats().unwrap().discarded, 0);
    drop(lock);
    until(|| journal.stats().unwrap().deliveries == 321).await;
    assert!(
        matches!(stream.next().await.unwrap().unwrap(), WatchEvent::Batch(b) if b.cursor == "c320")
    );
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        WatchEvent::CaughtUp(321)
    ));
    drop(stream);
    jobs.shutdown().await;
}
