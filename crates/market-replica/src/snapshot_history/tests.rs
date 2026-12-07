use super::*;
use crate::{
    ReplicaWriter, SyncState,
    test_support::{catalog, entity, order, upsert},
};
use market_hub_protocol::wire as w;

fn replica() -> (tempfile::TempDir, ReplicaWriter) {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(dir.path(), "history-test").unwrap();
    let mut snapshot = writer.begin_snapshot().unwrap();
    snapshot.append(&catalog()).unwrap();
    snapshot
        .append(&[upsert(entity(w::entity::Entity::Order(order(
            "one", "10", None,
        ))))])
        .unwrap();
    writer
        .install_snapshot(snapshot.finish("initial").unwrap())
        .unwrap();
    (dir, writer)
}
fn price(reader: &ReplicaReader) -> String {
    reader
        .order_book_snapshot("gift", "GRAM", w::OrderMode::Ask)
        .unwrap()
        .candidates(Default::default())
        .filter_map(|entity| crate::state::order(entity))
        .find(|order| order.id == "one")
        .expect("ask")
        .price
        .clone()
}

#[tokio::test(start_paused = true)]
async fn rotation_keeps_two_frames_and_serves_stale_until_replacement() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let mut updates = reader.snapshot_updates();
    let delay = Duration::from_secs(60);
    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(delay))
        .unwrap();
    task.capture().unwrap();
    updates.changed().await.unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::WarmingUp)
    ));
    tokio::time::advance(delay).await;
    writer
        .apply(w::Batch {
            cursor: "next".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "one", "20", None,
            ))))],
        })
        .unwrap();
    task.capture().unwrap();
    updates.changed().await.unwrap();
    let pinned = reader.snapshot_for(policy).unwrap();
    assert_eq!(price(&pinned.reader), "10");
    assert!(!pinned.stale);
    tokio::time::advance(delay - Duration::from_secs(1)).await;
    let event_time = Instant::now();
    tokio::time::advance(Duration::from_secs(1)).await;
    task.capture().unwrap();
    updates.changed().await.unwrap();
    assert!(
        reader
            .observations
            .history
            .retained
            .lock()
            .unwrap()
            .previous
            .is_some()
    );
    assert_eq!(price(&reader.snapshot_for(policy).unwrap().reader), "20");
    assert!(matches!(
        reader.snapshot_for_at(policy, event_time),
        Err(SnapshotError::Evicted)
    ));
    assert_eq!(
        price(&pinned.reader),
        "10",
        "an admitted event survives the swap"
    );

    writer.mark(SyncState::Stale);
    tokio::time::advance(Duration::from_secs(360)).await;
    task.capture().unwrap();
    let stale = reader.snapshot_for(policy).unwrap();
    assert!(stale.stale);
    assert_eq!(price(&stale.reader), "20");
    writer.mark(SyncState::Live);
    task.capture().unwrap();
    assert!(
        reader.snapshot_for(policy).unwrap().stale,
        "an aging replacement cannot freshen an old reference"
    );
    let replacement = writer
        .begin_snapshot()
        .unwrap()
        .finish("new-generation")
        .unwrap();
    writer.install_snapshot(replacement).unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::WarmingUp)
    ));
    task.capture().unwrap();
    let retained = reader.observations.history.retained.lock().unwrap();
    assert!(retained.latest.is_some());
    assert!(retained.previous.is_none());
}

#[tokio::test(start_paused = true)]
async fn replacement_rejects_old_dataset_but_failed_publication_does_not_clear_history() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(10)))
        .unwrap();
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    writer.fail_publish_once = true;
    assert!(
        writer
            .apply(w::Batch {
                cursor: "retry".into(),
                changes: vec![]
            })
            .is_err()
    );
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 10 })
            .is_ok()
    );
    writer.resume_cursor().unwrap();
    let mut replacement = writer.begin_snapshot().unwrap();
    replacement.append(&catalog()).unwrap();
    writer
        .install_snapshot(replacement.finish("replacement").unwrap())
        .unwrap();
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 10 })
            .is_err()
    );
    task.capture().unwrap();
    let retained = reader.observations.history.retained.lock().unwrap();
    assert!(retained.latest.is_some());
    assert!(retained.previous.is_none());
}

#[tokio::test]
async fn worker_is_single_owned_cancelled_and_drained() {
    let (_dir, writer) = replica();
    let reader = writer.reader();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(10)))
        .unwrap();
    assert!(
        reader
            .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(10)))
            .is_err()
    );
    let stop = CancellationToken::new();
    let run = tokio::spawn(task.run(stop.clone()));
    stop.cancel();
    run.await.unwrap().unwrap();
    assert!(
        reader
            .observations
            .history
            .retained
            .lock()
            .unwrap()
            .latest
            .is_none()
    );
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(10)))
        .unwrap();
    reader.cancelled.cancel();
    task.run(CancellationToken::new()).await.unwrap();
    assert_eq!(reader.status().state, SyncState::Live);
    assert!(reader.snapshot_for(SnapshotPolicy::Live).is_err());
}

#[tokio::test(start_paused = true)]
async fn active_market_observations_mature_during_archive_repair_and_survive_promotion() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let original = reader.view().unwrap();
    let mut active = crate::active_recovery::ActiveRecovery::new(
        reader.clone(),
        Some(&original),
        original.state.clone(),
        original.execution_snapshot().unwrap().clone(),
        original.cursor.clone(),
        &|| Ok(()),
    )
    .unwrap();
    writer.mark(SyncState::Syncing);
    active.publish(true).unwrap();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(60)))
        .unwrap();
    task.capture().unwrap();
    let first = reader.snapshot_identity().unwrap();
    tokio::time::advance(Duration::from_secs(30)).await;
    let change = w::Batch {
        cursor: "archive-catch-up".into(),
        changes: vec![
            upsert(entity(w::entity::Entity::Order(order("one", "20", None)))),
            upsert(entity(w::entity::Entity::Order(order(
                "sale",
                "50",
                Some(1000),
            )))),
        ],
    };
    let changed = active
        .apply(std::slice::from_ref(&change))
        .unwrap()
        .unwrap();
    active.publish(changed).unwrap();
    writer.apply(change).unwrap();
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(30)).await;

    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    let before_promotion = reader.snapshot_for(policy).unwrap();
    assert_eq!(price(&reader), "20");
    assert_eq!(price(&before_promotion.reader), "10");
    assert_eq!(before_promotion.reader.snapshot_identity().unwrap(), first);
    assert!(before_promotion.reader.view().unwrap().history.is_none());
    let executions = crate::test_support::read(w::ReadMode::Live as i32, true);
    assert_eq!(
        before_promotion
            .reader
            .read(executions.clone())
            .err()
            .unwrap()
            .code(),
        tonic::Code::FailedPrecondition
    );

    writer.promote_active_recovery().unwrap();
    task.capture().unwrap();
    assert_eq!(reader.status().state, SyncState::Live);
    assert_eq!(reader.read(executions).unwrap().page.entities.len(), 1);
    assert_eq!(
        reader.snapshot_for(policy).unwrap().observed_at,
        before_promotion.observed_at
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    let after_promotion = reader.snapshot_for(policy).unwrap();
    assert_eq!(price(&after_promotion.reader), "20");
    assert!(after_promotion.reader.view().unwrap().history.is_none());
}

#[tokio::test(start_paused = true)]
async fn history_failures_distinguish_disabled_warmup_eviction_and_unsupported_delays() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let policy = SnapshotPolicy::Delayed { seconds: 10 };
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::Disabled)
    ));
    let task = reader
        .snapshot_history(SnapshotHistoryConfig::new(Duration::from_secs(10)))
        .unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::WarmingUp)
    ));
    assert!(matches!(
        reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 301 }),
        Err(SnapshotError::UnsupportedDelay)
    ));
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(15)).await;
    assert!(reader.snapshot_for(policy).is_ok());
    let replacement = writer
        .begin_snapshot()
        .unwrap()
        .finish("fresh-dataset")
        .unwrap();
    writer.install_snapshot(replacement).unwrap();
    assert!(
        matches!(reader.snapshot_for(policy), Err(SnapshotError::WarmingUp)),
        "replacement invalidates the previous epoch before the next capture"
    );
    reader.cancelled.cancel();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::Read(_))
    ));
}
