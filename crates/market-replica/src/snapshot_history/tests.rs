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
        .snapshot_history(SnapshotHistoryConfig {
            contents: SnapshotContents::AsksAndCatalog,
            rotation: Some(delay),
            ..Default::default()
        })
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
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 2);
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
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn delayed_selection_uses_cutoff_and_shares_immutable_roots_without_blocking_live() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let task = reader.snapshot_history(Default::default()).unwrap();
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 10 })
            .is_err()
    );
    task.capture().unwrap();
    let captured = reader.view().unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    writer
        .apply(w::Batch {
            cursor: "new".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "one", "20", None,
            ))))],
        })
        .unwrap();
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    let old = reader
        .snapshot_for(SnapshotPolicy::Delayed { seconds: 10 })
        .unwrap();
    assert_eq!(price(&old.reader), "10");
    assert_eq!(
        price(&reader.snapshot_for(SnapshotPolicy::Live).unwrap().reader),
        "20"
    );
    assert!(Arc::ptr_eq(&old.reader.view().unwrap(), &captured));
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(
        price(
            &reader
                .snapshot_for(SnapshotPolicy::Delayed { seconds: 10 })
                .unwrap()
                .reader
        ),
        "20"
    );
    assert_eq!(
        price(&old.reader),
        "10",
        "a calculation keeps its pinned view"
    );
}

#[tokio::test(start_paused = true)]
async fn retention_enforces_count_age_and_bytes_and_dropped_owner_releases_views() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let weight = FRAME_BYTES;
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_snapshots: 3,
            max_bytes: weight * 2,
            retention: Duration::from_secs(10),
            ..Default::default()
        })
        .unwrap();
    for _ in 0..4 {
        task.capture().unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    {
        let retained = reader.0.history.retained.lock().unwrap();
        assert_eq!(retained.entries.len(), 2);
        assert_eq!(retained.bytes, weight * 2);
    }
    tokio::time::advance(Duration::from_secs(15)).await;
    task.capture().unwrap();
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 1);
    drop(task);
    assert_eq!(reader.0.history.retained.lock().unwrap().bytes, 0);
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes: weight - 1,
            ..Default::default()
        })
        .unwrap();
    task.capture().unwrap();
    assert!(reader.0.history.retained.lock().unwrap().entries.is_empty());
    tokio::time::advance(Duration::from_secs(15)).await;
    assert!(matches!(
        reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 10 }),
        Err(SnapshotError::Evicted)
    ));
    let replacement = writer
        .begin_snapshot()
        .unwrap()
        .finish("empty-history-replacement")
        .unwrap();
    writer.install_snapshot(replacement).unwrap();
    assert!(matches!(
        reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 10 }),
        Err(SnapshotError::WarmingUp)
    ));
    task.capture().unwrap();
    assert!(
        matches!(
            reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 10 }),
            Err(SnapshotError::WarmingUp)
        ),
        "a dataset reset clears the epoch even when pressure had already evicted every frame"
    );
}

#[tokio::test(start_paused = true)]
async fn replacement_rejects_old_dataset_but_failed_publication_does_not_clear_history() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let task = reader.snapshot_history(Default::default()).unwrap();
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
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 5 })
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
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 5 })
            .is_err()
    );
    task.capture().unwrap();
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 1);
}

#[tokio::test]
async fn worker_is_single_owned_cancelled_and_drained() {
    let (_dir, writer) = replica();
    let reader = writer.reader();
    let task = reader.snapshot_history(Default::default()).unwrap();
    assert!(reader.snapshot_history(Default::default()).is_err());
    let stop = CancellationToken::new();
    let run = tokio::spawn(task.run(stop.clone()));
    stop.cancel();
    run.await.unwrap().unwrap();
    assert!(reader.0.history.retained.lock().unwrap().entries.is_empty());
    let task = reader.snapshot_history(Default::default()).unwrap();
    reader.1.cancel();
    task.run(CancellationToken::new()).await.unwrap();
    assert_eq!(reader.status().state, SyncState::Live);
    assert!(reader.snapshot_for(SnapshotPolicy::Live).is_err());
}

#[tokio::test(start_paused = true)]
async fn delayed_execution_reads_stay_at_the_same_checkpoint_as_active_orders() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let task = reader.snapshot_history(Default::default()).unwrap();
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    writer
        .apply(w::Batch {
            cursor: "sale".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "one",
                "20",
                Some(1000),
            ))))],
        })
        .unwrap();
    let previous = reader
        .snapshot_for(SnapshotPolicy::Delayed { seconds: 5 })
        .unwrap();
    let history = crate::test_support::read(w::ReadMode::Live as i32, true);
    assert!(
        previous
            .reader
            .read(history.clone())
            .unwrap()
            .page
            .entities
            .is_empty()
    );
    assert_eq!(price(&previous.reader), "10");
    assert_eq!(reader.read(history).unwrap().page.entities.len(), 1);
    assert!(
        reader
            .view()
            .unwrap()
            .state
            .entity(
                &crate::state::entity_key(&entity(w::entity::Entity::Order(order(
                    "one", "0", None
                ))))
                .unwrap()
            )
            .is_none()
    );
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
        .snapshot_history(SnapshotHistoryConfig {
            contents: SnapshotContents::AsksAndCatalog,
            protected_delay: Some(Duration::from_secs(60)),
            ..Default::default()
        })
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
    tokio::time::advance(Duration::from_secs(30)).await;
    let after_promotion = reader.snapshot_for(policy).unwrap();
    assert_eq!(price(&after_promotion.reader), "20");
    assert!(after_promotion.reader.view().unwrap().history.is_none());
}

#[tokio::test(start_paused = true)]
async fn bids_and_executions_do_not_consume_the_ask_snapshot_budget() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let initial_read = Arc::downgrade(&reader.view().unwrap().execution_snapshot().unwrap().read);
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            contents: SnapshotContents::AsksAndCatalog,
            max_bytes: FRAME_BYTES * 13,
            protected_delay: Some(Duration::from_secs(60)),
            ..Default::default()
        })
        .unwrap();
    task.capture().unwrap();
    let mut old_bid = None;
    for tick in 1..=12 {
        let mut bid = order("bid", &tick.to_string(), None);
        bid.mode = w::OrderMode::Bid as i32;
        writer
            .apply(w::Batch {
                cursor: format!("executions-{tick}"),
                changes: (0..16)
                    .map(|i| {
                        upsert(entity(w::entity::Entity::Order(order(
                            &format!("sale-{tick}-{i}"),
                            "20",
                            Some(1000 + tick),
                        ))))
                    })
                    .chain([upsert(entity(w::entity::Entity::Order(bid)))])
                    .collect(),
            })
            .unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        task.capture().unwrap();
        if tick == 1 {
            let view = reader.view().unwrap();
            let key = crate::types::Key::order("venue".into(), "bid".into());
            old_bid = view.state.entity(&key).map(Arc::downgrade);
        }
    }
    writer.finish_persistence().unwrap();
    assert!(
        initial_read.upgrade().is_none(),
        "the old archive transaction was released"
    );
    assert!(
        old_bid.expect("first bid was live").upgrade().is_none(),
        "delayed snapshots do not pin replaced bid payloads"
    );
    let delayed = reader
        .snapshot_for(SnapshotPolicy::Delayed { seconds: 60 })
        .unwrap();
    assert_eq!(price(&delayed.reader), "10");
    let bids = reader
        .order_book_snapshot("gift", "GRAM", w::OrderMode::Bid)
        .unwrap();
    assert_eq!(bids.candidates(Default::default()).count(), 1);
    assert!(
        delayed
            .reader
            .order_book_snapshot("gift", "GRAM", w::OrderMode::Bid)
            .is_err()
    );
    assert_eq!(
        reader.0.history.retained.lock().unwrap().bytes,
        FRAME_BYTES * 13
    );
}

#[tokio::test(start_paused = true)]
async fn idle_and_disconnected_history_expires_without_recording_stale_observations() {
    let (_dir, writer) = replica();
    let reader = writer.reader();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_snapshots: 2,
            ..Default::default()
        })
        .unwrap();
    for _ in 0..4 {
        task.capture().unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 2);
    writer.mark(SyncState::Stale);
    tokio::time::advance(Duration::from_secs(301)).await;
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 1 })
            .is_err(),
        "expired history is rejected even before cleanup runs"
    );
    task.capture().unwrap();
    assert_eq!(reader.0.history.retained.lock().unwrap().bytes, 0);
    writer.mark(SyncState::Live);
    task.capture().unwrap();
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 1 })
            .is_err(),
        "reconnecting does not manufacture old observations"
    );
    drop(task);
    for invalid in [
        SnapshotHistoryConfig {
            interval: Duration::ZERO,
            ..Default::default()
        },
        SnapshotHistoryConfig {
            retention: Duration::ZERO,
            ..Default::default()
        },
        SnapshotHistoryConfig {
            max_snapshots: 0,
            ..Default::default()
        },
        SnapshotHistoryConfig {
            max_bytes: 0,
            ..Default::default()
        },
        SnapshotHistoryConfig {
            retention: Duration::MAX,
            ..Default::default()
        },
        SnapshotHistoryConfig {
            protected_delay: Some(Duration::from_secs(301)),
            ..Default::default()
        },
    ] {
        assert!(reader.snapshot_history(invalid).is_err());
    }
    assert!(
        reader.snapshot_history(Default::default()).is_ok(),
        "invalid configuration does not claim the worker lease"
    );
}

#[test]
fn memory_accounting_follows_replacement_terminal_orders_and_restore() {
    let (dir, mut writer) = replica();
    let before = writer.reader().view().unwrap().state.retention_watermark();
    for cursor in ["same-one", "same-two"] {
        writer
            .apply(w::Batch {
                cursor: cursor.into(),
                changes: vec![upsert(entity(w::entity::Entity::Order(order(
                    "one", "10", None,
                ))))],
            })
            .unwrap();
        assert_eq!(
            writer.reader().view().unwrap().state.retention_watermark(),
            before
        );
    }
    writer
        .apply(w::Batch {
            cursor: "larger".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "one", "10000", None,
            ))))],
        })
        .unwrap();
    assert!(writer.reader().view().unwrap().state.retention_watermark() > before);
    writer
        .apply(w::Batch {
            cursor: "executed".into(),
            changes: vec![upsert(entity(w::entity::Entity::Order(order(
                "one",
                "10000",
                Some(1000),
            ))))],
        })
        .unwrap();
    let final_weight = writer.reader().view().unwrap().state.retention_watermark();
    assert!(final_weight > before);
    drop(writer);
    let restored = ReplicaWriter::open(dir.path(), "history-test").unwrap();
    assert_eq!(
        restored
            .reader()
            .view()
            .unwrap()
            .state
            .retention_watermark(),
        0,
        "restoring a new dataset starts a fresh allocation watermark"
    );
}

#[tokio::test(start_paused = true)]
async fn large_unchanged_payloads_share_retention_while_churn_is_bounded() {
    let (_dir, mut writer) = replica();
    writer
        .apply(w::Batch {
            cursor: "large".into(),
            changes: vec![upsert(entity(w::entity::Entity::Venue(w::Venue {
                id: "large".into(),
                name: "x".repeat(256 * 1024),
            })))],
        })
        .unwrap();
    let reader = writer.reader();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes: 128 * 1024,
            ..Default::default()
        })
        .unwrap();
    for _ in 0..20 {
        task.capture().unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    assert_eq!(reader.0.history.retained.lock().unwrap().entries.len(), 20);
    assert_eq!(
        reader.0.history.retained.lock().unwrap().bytes,
        FRAME_BYTES * 20
    );
    assert!(
        reader
            .snapshot_for(SnapshotPolicy::Delayed { seconds: 60 })
            .is_ok(),
        "shared live payload is not charged once per frame"
    );
    for i in 0..20 {
        writer
            .apply(w::Batch {
                cursor: format!("change-{i}"),
                changes: vec![upsert(entity(w::entity::Entity::Order(order(
                    "one",
                    &format!("{}", 100 + i),
                    None,
                ))))],
            })
            .unwrap();
        task.capture().unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(reader.0.history.retained.lock().unwrap().bytes <= 128 * 1024);
    }
    assert!(matches!(
        reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 60 }),
        Err(SnapshotError::Evicted)
    ));
}

#[tokio::test(start_paused = true)]
async fn repeated_refreshes_keep_a_minute_of_sampled_versions_within_budget() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let budget = 512 * 1024;
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes: budget,
            ..Default::default()
        })
        .unwrap();
    task.capture().unwrap();
    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    for tick in 1..=18 {
        tokio::time::advance(Duration::from_secs(5)).await;
        let changes = (0..256)
            .map(|refresh| {
                let mut row = order("one", &(10 + tick).to_string(), None);
                row.observed_at_ms += tick * 1000 + refresh;
                upsert(entity(w::entity::Entity::Order(row)))
            })
            .collect();
        writer
            .apply(w::Batch {
                cursor: format!("tick-{tick}"),
                changes,
            })
            .unwrap();
        task.capture().unwrap();
        assert!(reader.0.history.retained.lock().unwrap().bytes <= budget);
        if tick >= 12 {
            let old = reader.snapshot_for(policy).unwrap();
            assert_eq!(price(&old.reader), (tick - 2).to_string());
            assert!(old.observed_at.elapsed() >= Duration::from_secs(60));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn protected_delay_survives_sustained_churn_and_rotates_before_expiry() {
    for protected in [false, true] {
        let (_dir, mut writer) = replica();
        let reader = writer.reader();
        // This budget fits a few sampled roots, far below the normal dozen
        // five-second captures needed to cover a minute at this write rate.
        let max_bytes = 300 * 1024;
        let delay = Duration::from_secs(60);
        let task = reader
            .snapshot_history(SnapshotHistoryConfig {
                max_bytes,
                protected_delay: protected.then_some(delay),
                ..Default::default()
            })
            .unwrap();
        let start = Instant::now();
        task.capture().unwrap();
        let policy = SnapshotPolicy::Delayed { seconds: 60 };
        let mut latest_selected = None;
        for tick in 1..=90 {
            tokio::time::advance(Duration::from_secs(5)).await;
            let price_at_tick = (10 + tick).to_string();
            let changes = std::iter::once("one".into())
                .chain((1..32).map(|id| format!("order-{id}")))
                .map(|id| {
                    upsert(entity(w::entity::Entity::Order(order(
                        &id,
                        &price_at_tick,
                        None,
                    ))))
                })
                .collect();
            writer
                .apply(w::Batch {
                    cursor: format!("tick-{tick}"),
                    changes,
                })
                .unwrap();
            task.capture().unwrap();
            let bytes = reader.0.history.retained.lock().unwrap().bytes;
            assert!(bytes <= max_bytes, "tick {tick}: {bytes} bytes");
            if tick < 12 {
                assert!(matches!(
                    reader.snapshot_for(policy),
                    Err(SnapshotError::WarmingUp)
                ));
            } else if protected {
                let old = reader.snapshot_for(policy).unwrap_or_else(|error| {
                    panic!("lost the delayed reference at tick {tick}: {error}")
                });
                assert!(old.observed_at.elapsed() >= delay);
                let source_tick = old.observed_at.duration_since(start).as_secs() / 5;
                assert_eq!(price(&old.reader), (10 + source_tick).to_string());
                assert!(latest_selected.is_none_or(|previous| old.observed_at >= previous));
                latest_selected = Some(old.observed_at);
            } else {
                assert!(matches!(
                    reader.snapshot_for(policy),
                    Err(SnapshotError::Evicted)
                ));
            }
        }
        if protected {
            assert!(latest_selected.unwrap() > start + Duration::from_secs(300));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn protected_delay_cannot_use_an_expired_or_over_budget_reference() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let delay = Duration::from_secs(60);
    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    let max_bytes = 64 * 1024;
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes,
            protected_delay: Some(delay),
            ..Default::default()
        })
        .unwrap();
    let set_name = |writer: &mut ReplicaWriter, letter: char| {
        writer
            .apply(w::Batch {
                cursor: letter.to_string(),
                changes: vec![upsert(entity(w::entity::Entity::Venue(w::Venue {
                    id: "large".into(),
                    name: letter.to_string().repeat(128 * 1024),
                })))],
            })
            .unwrap();
    };
    set_name(&mut writer, 'a');
    task.capture().unwrap();
    tokio::time::advance(delay).await;
    assert!(reader.snapshot_for(policy).is_ok());
    set_name(&mut writer, 'b');
    task.capture().unwrap();
    assert!(reader.0.history.retained.lock().unwrap().bytes <= max_bytes);
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::Evicted)
    ));
    tokio::time::advance(delay).await;
    assert!(reader.snapshot_for(policy).is_ok());
    writer.mark(SyncState::Stale);
    tokio::time::advance(Duration::from_secs(301)).await;
    task.capture().unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::Evicted)
    ));
    assert!(reader.0.history.retained.lock().unwrap().entries.is_empty());
}

#[tokio::test(start_paused = true)]
async fn protected_delay_keeps_an_older_reference_when_a_burst_reverses() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes: 64 * 1024,
            protected_delay: Some(Duration::from_secs(60)),
            ..Default::default()
        })
        .unwrap();
    task.capture().unwrap();
    let before = reader.snapshot_identity().unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    writer
        .apply(w::Batch {
            cursor: "burst".into(),
            changes: vec![upsert(entity(w::entity::Entity::Venue(w::Venue {
                id: "large".into(),
                name: "x".repeat(128 * 1024),
            })))],
        })
        .unwrap();
    task.capture().unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    writer
        .apply(w::Batch {
            cursor: "burst-reversed".into(),
            changes: vec![w::Change {
                change: Some(w::change::Change::Remove(w::Removal {
                    key: Some(w::Key {
                        kind: crate::types::EntityKind::Venue as i32,
                        id: "large".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
            }],
        })
        .unwrap();
    task.capture().unwrap();
    let delayed = reader
        .snapshot_for(SnapshotPolicy::Delayed { seconds: 60 })
        .unwrap();
    assert_eq!(delayed.reader.snapshot_identity().unwrap(), before);
    assert!(reader.0.history.retained.lock().unwrap().bytes <= 64 * 1024);
}

#[tokio::test(start_paused = true)]
async fn protected_delay_keeps_a_compatible_middle_capture_after_a_burst() {
    assert_compatible_middle_capture_survives_burst(Duration::from_secs(90)).await;
}

#[tokio::test(start_paused = true)]
async fn protected_delay_keeps_a_compatible_capture_until_it_ages_into_the_cutoff() {
    assert_compatible_middle_capture_survives_burst(Duration::from_secs(60)).await;
}

async fn assert_compatible_middle_capture_survives_burst(burst_at: Duration) {
    let start = Instant::now();
    let delay = Duration::from_secs(60);
    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let max_bytes = 166 * 1024;
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_bytes,
            protected_delay: Some(Duration::from_secs(60)),
            ..Default::default()
        })
        .unwrap();
    let update = |id: &str, letter: &str, size: usize| {
        upsert(entity(w::entity::Entity::Venue(w::Venue {
            id: id.into(),
            name: letter.repeat(size * 1024),
        })))
    };
    let mut captures = Vec::new();
    // A run of newer captures with the same hot data makes the only fitting
    // observation neither an endpoint nor close to the latest capture.
    for (index, revision) in ["a", "b", "c", "c", "c", "c", "c"].into_iter().enumerate() {
        let mut changes = vec![update("hot", revision, 12)];
        if index == 0 {
            changes.push(update("large", "x", 27));
        }
        writer
            .apply(w::Batch {
                cursor: format!("capture-{index}"),
                changes,
            })
            .unwrap();
        task.capture().unwrap();
        captures.push(reader.view().unwrap());
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    assert_eq!(
        reader.0.history.retained.lock().unwrap().entries.len(),
        captures.len()
    );
    tokio::time::advance(burst_at - start.elapsed()).await;
    writer
        .apply(w::Batch {
            cursor: "burst".into(),
            changes: vec![update("hot", "b", 12), update("large", "y", 27)],
        })
        .unwrap();
    let current = reader.view().unwrap();
    for (index, capture) in captures.iter().enumerate() {
        let bytes = capture.retained_root_bytes(&current, max_bytes) + FRAME_BYTES;
        assert_eq!(
            bytes <= max_bytes,
            index == 1,
            "capture {index}: {bytes} bytes"
        );
    }
    task.capture().unwrap();
    if burst_at == delay {
        assert!(matches!(
            reader.snapshot_for(policy),
            Err(SnapshotError::Evicted)
        ));
        // The only affordable frame is still five seconds too young. It
        // should become available without waiting for a new frame to mature.
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    let delayed = reader.snapshot_for(policy).unwrap();
    assert!(Arc::ptr_eq(&delayed.reader.view().unwrap(), &captures[1]));
    assert!(delayed.observed_at.elapsed() >= delay);
    assert!(reader.0.history.retained.lock().unwrap().bytes <= max_bytes);
}

#[tokio::test(start_paused = true)]
async fn protected_delay_respects_count_limit_and_dataset_replacement() {
    let (_dir, mut writer) = replica();
    let reader = writer.reader();
    let delay = Duration::from_secs(60);
    let policy = SnapshotPolicy::Delayed { seconds: 60 };
    let task = reader
        .snapshot_history(SnapshotHistoryConfig {
            max_snapshots: 2,
            protected_delay: Some(delay),
            ..Default::default()
        })
        .unwrap();
    task.capture().unwrap();
    for tick in 1..=80 {
        tokio::time::advance(Duration::from_secs(5)).await;
        task.capture().unwrap();
        assert!(reader.0.history.retained.lock().unwrap().entries.len() <= 2);
        if tick >= 12 {
            assert!(reader.snapshot_for(policy).unwrap().observed_at.elapsed() >= delay);
        }
    }
    let previous = reader.snapshot_for(policy).unwrap();
    let replacement = writer
        .begin_snapshot()
        .unwrap()
        .finish("new-dataset")
        .unwrap();
    writer.install_snapshot(replacement).unwrap();
    task.capture().unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::WarmingUp)
    ));
    assert_eq!(price(&previous.reader), "10");
    tokio::time::advance(delay).await;
    assert!(
        !previous.reader.snapshot_identity().unwrap().same_dataset(
            reader
                .snapshot_for(policy)
                .unwrap()
                .reader
                .snapshot_identity()
                .unwrap()
        )
    );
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
    let task = reader.snapshot_history(Default::default()).unwrap();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::WarmingUp)
    ));
    assert!(matches!(
        reader.snapshot_for(SnapshotPolicy::Delayed { seconds: 301 }),
        Err(SnapshotError::DelayOutOfRange)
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
    reader.1.cancel();
    assert!(matches!(
        reader.snapshot_for(policy),
        Err(SnapshotError::Read(_))
    ));
}
