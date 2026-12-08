//! Storage startup/upgrade regression tests, always against temporary databases.
use super::schema::{OBSOLETE_JOURNAL, OLD_RANKS, RANKS_READY};
use super::*;

fn initialized(database: &Database, source: &str) -> Result<bool, Status> {
    schema::inspect(database, source).map(|schema| schema == Schema::Current)
}
use crate::test_support::{entity, order, upsert};
use w::entity::Entity as E;

#[test]
fn clean_validation_reads_committed_schema_without_waiting_for_writer() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
    store
        .apply(
            &[upsert(entity(E::Order(order("active", "2", None))))],
            Some("checkpoint"),
        )
        .unwrap();
    // A read-only validator must complete even while a write transaction is open.
    let tx = store.0.begin_write().unwrap();
    tx.open_table(META)
        .unwrap()
        .insert("source", b"uncommitted".as_slice())
        .unwrap();
    let database = store.0.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let validator = std::thread::spawn(move || {
        send.send(initialized(&database, "source")).unwrap();
    });
    let result = receive.recv_timeout(Duration::from_secs(5));
    // Release the writer even on failure, so a regression cannot hang the suite.
    tx.abort().unwrap();
    validator.join().unwrap();
    assert!(result.expect("validation waited for a writer").unwrap());
    assert_eq!(
        initialized(&store.0, "other").unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    drop(store);
    let reopened = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "checkpoint");
    assert_eq!(reopened.state().unwrap().range(None, None).count(), 1);
}

#[test]
fn missing_history_table_or_marker_rebuilds_ranks_without_losing_checkpoint() {
    for missing_table in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "source").unwrap();
        store
            .apply(
                &[upsert(entity(E::Order(order("sale", "2", Some(100)))))],
                Some("checkpoint"),
            )
            .unwrap();
        let tx = store.0.begin_write().unwrap();
        if missing_table {
            tx.delete_table(SORTED).unwrap();
        } else {
            tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
        }
        tx.commit().unwrap();
        assert!(!initialized(&store.0, "source").unwrap());
        drop(store);
        let reopened = Store::open(&path, "source").unwrap();
        assert_eq!(reopened.cursor().unwrap(), "checkpoint");
        let snapshot = reopened.snapshot().unwrap();
        assert_eq!(
            snapshot.read.open_table(EXECUTIONS).unwrap().len().unwrap(),
            1
        );
        assert_eq!(snapshot.read.open_table(SORTED).unwrap().len().unwrap(), 2);
        assert!(initialized(&reopened.0, "source").unwrap());
    }
}

#[test]
fn obsolete_journal_is_removed_on_upgrade() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    store.apply(&[], Some("saved")).unwrap();
    let tx = store.0.begin_write().unwrap();
    tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
    tx.open_table(OBSOLETE_JOURNAL)
        .unwrap()
        .insert(1, b"obsolete".as_slice())
        .unwrap();
    tx.commit().unwrap();
    drop(store);
    let reopened = Store::open(&path, "source").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "saved");
    assert!(matches!(
        reopened
            .snapshot()
            .unwrap()
            .read
            .open_table(OBSOLETE_JOURNAL),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
}

#[test]
fn ready_legacy_ranks_reuse_the_chronological_book_index() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    let sales = [
        order("a", "1.02", Some(100)),
        order("b", "1.0002", Some(100)),
        order("c", "1", Some(200)),
    ];
    let changes: Vec<_> = sales
        .iter()
        .cloned()
        .map(|sale| upsert(entity(E::Order(sale))))
        .collect();
    store.apply(&changes, Some("saved")).unwrap();
    let tx = store.0.begin_write().unwrap();
    tx.delete_table(SORTED).unwrap();
    {
        let mut meta = tx.open_table(META).unwrap();
        meta.remove(RANKS_READY).unwrap();
        meta.insert(OLD_RANKS.name(), b"1".as_slice()).unwrap();
        let mut ranked = tx.open_table(OLD_RANKS).unwrap();
        for order in &sales {
            for sort in HISTORY_SORTS {
                let rank = crate::ranking::ordered_decimal(sort.rank(order, true).unwrap());
                ranked
                    .insert(
                        (
                            sort.criterion(),
                            "gift",
                            "GRAM",
                            rank.as_slice(),
                            (order.executed_at_ms.unwrap(), "venue", order.id.as_str()),
                        ),
                        (),
                    )
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    drop(store);
    let reopened = Store::open(&path, "source").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "saved");
    let snapshot = reopened.snapshot().unwrap();
    assert!(matches!(
        snapshot.read.open_table(OLD_RANKS),
        Err(TableError::TableDoesNotExist(_))
    ));
    let ranked = snapshot.read.open_table(SORTED).unwrap();
    assert_eq!(ranked.len().unwrap(), 6);
    for row in ranked.iter().unwrap() {
        let (key, _) = row.unwrap();
        assert_ne!(key.value().0, Sort::TimeAsc.criterion());
        assert_eq!(key.value().3.len(), 58);
    }
    let index = snapshot.read.open_table(INDEX).unwrap();
    let time_ids: Vec<_> = index
        .iter()
        .unwrap()
        .filter_map(|row| {
            let (key, _) = row.unwrap();
            let (kind, _, _, (_, _, id)) = key.value();
            (kind == IndexKind::Book as u8).then(|| id.to_owned())
        })
        .collect();
    assert_eq!(time_ids, ["a", "b", "c"]);
}

#[test]
fn wrong_source_and_wrong_table_types_are_rejected_without_reinitializing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    store.apply(&[], Some("checkpoint")).unwrap();
    drop(store);
    assert_eq!(
        Store::open(&path, "other").err().unwrap().code(),
        tonic::Code::FailedPrecondition
    );
    let store = Store::open(&path, "source").unwrap();
    assert_eq!(store.cursor().unwrap(), "checkpoint");
    let tx = store.0.begin_write().unwrap();
    tx.delete_table(CURRENT).unwrap();
    tx.open_table(TableDefinition::<u64, u64>::new("current"))
        .unwrap()
        .insert(1, 2)
        .unwrap();
    tx.commit().unwrap();
    drop(store);
    assert!(Store::open(&path, "source").is_err());
    let db = Database::create(&path).unwrap();
    assert_eq!(
        db.begin_read()
            .unwrap()
            .open_table(META)
            .unwrap()
            .get("cursor")
            .unwrap()
            .unwrap()
            .value(),
        b"checkpoint"
    );
}

#[test]
fn restore_rejects_identity_mismatch_and_invalid_active_order() {
    for invalid_rank in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
        let mut value = order("actual", "1", None);
        if invalid_rank {
            value.price = "invalid".into();
        }
        let value = entity(E::Order(value)).encode_to_vec();
        let tx = store.0.begin_write().unwrap();
        tx.open_table(CURRENT)
            .unwrap()
            .insert(
                (7, "venue", if invalid_rank { "actual" } else { "wrong" }),
                value.as_slice(),
            )
            .unwrap();
        tx.commit().unwrap();
        let error = store
            .state()
            .err()
            .expect("invalid record must fail restore");
        assert_eq!(
            error.code(),
            if invalid_rank {
                tonic::Code::InvalidArgument
            } else {
                tonic::Code::DataLoss
            }
        );
    }
}

#[test]
fn legacy_executions_are_moved_from_current_without_overwriting_history() {
    for conflict in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "source").unwrap();
        let original = order("existing", "2", Some(100));
        store
            .apply(&[upsert(entity(E::Order(original.clone())))], Some("saved"))
            .unwrap();
        let mut duplicate = original.clone();
        duplicate.observed_at_ms += 1;
        if conflict {
            duplicate.price = "3".into();
        }
        let tx = store.0.begin_write().unwrap();
        tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
        let mut current = tx.open_table(CURRENT).unwrap();
        for old in [order("only-current", "4", Some(200)), duplicate] {
            let value = entity(E::Order(old));
            current
                .insert(
                    state::entity_key(&value).unwrap().stored(),
                    value.encode_to_vec().as_slice(),
                )
                .unwrap();
        }
        drop(current);
        tx.commit().unwrap();
        drop(store);
        if conflict {
            assert_eq!(
                Store::open(&path, "source").err().unwrap().code(),
                tonic::Code::DataLoss
            );
            let db = Database::create(&path).unwrap();
            let read = db.begin_read().unwrap();
            assert_eq!(read.open_table(CURRENT).unwrap().len().unwrap(), 2);
            assert_eq!(read.open_table(EXECUTIONS).unwrap().len().unwrap(), 1);
            continue;
        }
        let upgraded = Store::open(&path, "source").unwrap();
        assert_eq!(upgraded.cursor().unwrap(), "saved");
        let snapshot = upgraded.snapshot().unwrap();
        assert_eq!(snapshot.read.open_table(CURRENT).unwrap().len().unwrap(), 0);
        let executions = snapshot.read.open_table(EXECUTIONS).unwrap();
        assert_eq!(executions.len().unwrap(), 2);
        assert_eq!(
            w::Order::decode(
                executions
                    .get((100, "venue", "existing"))
                    .unwrap()
                    .unwrap()
                    .value()
            )
            .unwrap(),
            original
        );
        assert_eq!(snapshot.read.open_table(SORTED).unwrap().len().unwrap(), 4);
        assert!(
            snapshot
                .restore_with_manifest(&|| Ok(()))
                .unwrap()
                .current_blocks
                .is_some()
        );
    }
}

#[test]
fn startup_rejects_missing_identity_or_primary_tables_without_adopting_checkpoint() {
    for missing in [
        "metadata",
        "source",
        "empty_source",
        "current",
        "executions",
        "identities",
        "index",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "source").unwrap();
        store
            .apply(
                &[
                    upsert(entity(E::Order(order("active", "2", None)))),
                    upsert(entity(E::Order(order("sale", "3", Some(100))))),
                ],
                Some("checkpoint"),
            )
            .unwrap();
        let tx = store.0.begin_write().unwrap();
        match missing {
            "metadata" => {
                tx.delete_table(META).unwrap();
            }
            "source" => {
                tx.open_table(META).unwrap().remove("source").unwrap();
            }
            "empty_source" => {
                tx.open_table(META)
                    .unwrap()
                    .insert("source", b"".as_slice())
                    .unwrap();
            }
            "current" => {
                tx.delete_table(CURRENT).unwrap();
            }
            "executions" => {
                tx.delete_table(EXECUTIONS).unwrap();
            }
            "identities" => {
                tx.delete_table(IDENTITIES).unwrap();
            }
            "index" => {
                tx.delete_table(INDEX).unwrap();
            }
            _ => unreachable!(),
        }
        tx.commit().unwrap();
        drop(store);
        let error = Store::open(&path, "source")
            .err()
            .expect("incomplete saved data must not be silently adopted");
        assert_eq!(error.code(), tonic::Code::DataLoss, "missing {missing}");
        let db = Database::create(&path).unwrap();
        let read = db.begin_read().unwrap();
        if missing == "empty_source" {
            assert!(
                read.open_table(META)
                    .unwrap()
                    .get("source")
                    .unwrap()
                    .unwrap()
                    .value()
                    .is_empty()
            );
        } else if missing == "source" {
            assert!(
                read.open_table(META)
                    .unwrap()
                    .get("source")
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(
                !read
                    .list_tables()
                    .unwrap()
                    .any(|table| table.name() == missing)
            );
        }
        if missing != "metadata" {
            assert_eq!(
                read.open_table(META)
                    .unwrap()
                    .get("cursor")
                    .unwrap()
                    .unwrap()
                    .value(),
                b"checkpoint"
            );
        }
    }
}

#[test]
fn rank_rebuild_replaces_stale_entries_and_rolls_back_on_invalid_history() {
    for invalid in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "source").unwrap();
        store
            .apply(
                &[upsert(entity(E::Order(order("sale", "2", Some(100)))))],
                Some("checkpoint"),
            )
            .unwrap();
        let tx = store.0.begin_write().unwrap();
        tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
        let stale_rank = crate::ranking::ordered_decimal(rust_decimal::Decimal::ONE);
        tx.open_table(SORTED)
            .unwrap()
            .insert(
                (
                    0,
                    "gift",
                    "GRAM",
                    stale_rank.as_slice(),
                    (100, "venue", "sale"),
                ),
                (),
            )
            .unwrap();
        if invalid {
            tx.open_table(EXECUTIONS)
                .unwrap()
                .insert((200, "venue", "bad"), b"invalid protobuf".as_slice())
                .unwrap();
        }
        tx.commit().unwrap();
        drop(store);
        if invalid {
            assert!(Store::open(&path, "source").is_err());
            let db = Database::create(&path).unwrap();
            let read = db.begin_read().unwrap();
            assert_eq!(
                read.open_table(SORTED).unwrap().len().unwrap(),
                3,
                "repair failure must roll back removal and rebuild"
            );
            assert!(
                read.open_table(META)
                    .unwrap()
                    .get(RANKS_READY)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                read.open_table(META)
                    .unwrap()
                    .get("cursor")
                    .unwrap()
                    .unwrap()
                    .value(),
                b"checkpoint"
            );
        } else {
            let reopened = Store::open(&path, "source").unwrap();
            let snapshot = reopened.snapshot().unwrap();
            assert_eq!(snapshot.read.open_table(SORTED).unwrap().len().unwrap(), 2);
            assert_eq!(reopened.cursor().unwrap(), "checkpoint");
        }
    }
}

#[test]
fn rank_rebuild_rejects_mismatched_execution_identity() {
    for invalid in ["id", "venue", "time", "mode"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replica.redb");
        let store = Store::open(&path, "source").unwrap();
        let mut payload = order("actual", "2", Some(100));
        match invalid {
            "id" => payload.id = "wrong".into(),
            "venue" => payload.book.as_mut().unwrap().venue_id = "wrong".into(),
            "time" => payload.executed_at_ms = Some(200),
            "mode" => payload.mode = w::OrderMode::Ask as i32,
            _ => unreachable!(),
        }
        let tx = store.0.begin_write().unwrap();
        tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
        tx.open_table(EXECUTIONS)
            .unwrap()
            .insert((100, "venue", "actual"), payload.encode_to_vec().as_slice())
            .unwrap();
        tx.commit().unwrap();
        drop(store);
        assert_eq!(
            Store::open(&path, "source")
                .err()
                .expect("execution identity mismatch")
                .code(),
            tonic::Code::DataLoss,
            "invalid {invalid}"
        );
    }
}

#[test]
fn restore_uses_one_pinned_transaction_for_rows_and_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
    store
        .apply(
            &[upsert(entity(E::Order(order("active", "2", None))))],
            Some("before"),
        )
        .unwrap();
    let pinned = store.snapshot().unwrap();
    let writer = store.clone();
    std::thread::spawn(move || {
        writer
            .apply(
                &[upsert(entity(E::Order(order("active", "9", None))))],
                Some("after"),
            )
            .unwrap()
    })
    .join()
    .unwrap();
    let old = pinned.restore(&|| Ok(()), true, Some(2)).unwrap();
    let old_blocks = pinned.current_manifest(None, || Ok(())).unwrap();
    assert_eq!(old.current_blocks.as_ref(), Some(&old_blocks));
    assert_ne!(
        store
            .snapshot()
            .unwrap()
            .current_manifest(None, || Ok(()))
            .unwrap(),
        old_blocks
    );
    let current = store.state().unwrap();
    let key = state::Key::order("venue".into(), "active".into());
    assert_eq!(pinned.checkpoint().unwrap().cursor, "before");
    assert_eq!(
        state::order(old.state.entity(&key).unwrap()).unwrap().price,
        "2"
    );
    assert_eq!(store.cursor().unwrap(), "after");
    assert_eq!(
        state::order(current.entity(&key).unwrap()).unwrap().price,
        "9"
    );
}

#[test]
fn obsolete_journal_is_not_required_or_recreated_on_clean_startup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    store.apply(&[], Some("checkpoint")).unwrap();
    let tx = store.0.begin_write().unwrap();
    tx.delete_table(OBSOLETE_JOURNAL).unwrap();
    // Any attempt to rebuild ready history would fail on this sentinel.
    tx.open_table(EXECUTIONS)
        .unwrap()
        .insert((100, "venue", "sentinel"), b"invalid protobuf".as_slice())
        .unwrap();
    tx.commit().unwrap();
    drop(store);
    let reopened = Store::open(&path, "source").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "checkpoint");
    assert!(matches!(
        reopened
            .snapshot()
            .unwrap()
            .read
            .open_table(OBSOLETE_JOURNAL),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
    assert!(initialized(&reopened.0, "source").unwrap());
}

#[test]
fn rank_repair_does_not_delete_an_incompatible_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    let incompatible = TableDefinition::<u64, u64>::new(SORTED.name());
    let tx = store.0.begin_write().unwrap();
    tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
    tx.delete_table(SORTED).unwrap();
    tx.open_table(incompatible).unwrap().insert(1, 2).unwrap();
    tx.commit().unwrap();
    drop(store);
    assert!(Store::open(&path, "source").is_err());
    let db = Database::create(&path).unwrap();
    assert_eq!(
        db.begin_read()
            .unwrap()
            .open_table(incompatible)
            .unwrap()
            .get(1)
            .unwrap()
            .unwrap()
            .value(),
        2
    );
}

#[test]
fn empty_source_is_rejected_before_creating_storage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    assert_eq!(
        Store::open(&path, "").err().unwrap().code(),
        tonic::Code::InvalidArgument
    );
    assert!(!path.exists());
}

#[test]
fn cancelled_rank_rebuild_rolls_back_and_can_be_retried() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "source").unwrap();
    store
        .apply(
            &[
                upsert(entity(E::Order(order("one", "2", Some(100))))),
                upsert(entity(E::Order(order("two", "3", Some(200))))),
            ],
            Some("saved"),
        )
        .unwrap();
    let tx = store.0.begin_write().unwrap();
    tx.open_table(META).unwrap().remove(RANKS_READY).unwrap();
    tx.commit().unwrap();
    drop(store);
    let calls = std::cell::Cell::new(0);
    let error = Store::open_checked(&path, "source", &|| {
        let n = calls.get();
        calls.set(n + 1);
        if n == 4 {
            Err(Status::cancelled("test cancellation"))
        } else {
            Ok(())
        }
    })
    .err()
    .unwrap();
    assert_eq!(error.code(), tonic::Code::Cancelled);
    let db = Database::create(&path).unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(read.open_table(SORTED).unwrap().len().unwrap(), 4);
    assert!(
        read.open_table(META)
            .unwrap()
            .get(RANKS_READY)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read.open_table(META)
            .unwrap()
            .get("cursor")
            .unwrap()
            .unwrap()
            .value(),
        b"saved"
    );
    drop((read, db));
    let reopened = Store::open(&path, "source").unwrap();
    assert!(initialized(&reopened.0, "source").unwrap());
    assert_eq!(reopened.cursor().unwrap(), "saved");
}

#[test]
fn cancelled_state_restore_discards_partial_indexes_without_changing_storage() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
    let rows = crate::benchmarks::fixture(2_048);
    store.apply(&rows, Some("saved")).unwrap();
    let snapshot = store.snapshot().unwrap();
    let calls = std::cell::Cell::new(0);
    for workers in [1, 3] {
        calls.set(0);
        let result = snapshot.restore(
            &|| {
                let n = calls.get();
                calls.set(n + 1);
                if n == 1200 {
                    Err(Status::cancelled("test cancellation"))
                } else {
                    Ok(())
                }
            },
            true,
            Some(workers),
        );
        assert_eq!(result.err().unwrap().code(), tonic::Code::Cancelled);
    }
    assert_eq!(snapshot.checkpoint().unwrap().cursor, "saved");
    assert_eq!(
        snapshot.state().unwrap().range(None, None).count(),
        rows.len()
    );
}

#[test]
fn restore_samples_timing_phases_and_keeps_exact_row_and_payload_totals() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "timings").unwrap();
    let rows = crate::benchmarks::fixture(2 * RESTORE_SAMPLE_STRIDE + 1);
    store.apply(&rows, Some("saved")).unwrap();
    let snapshot = store.snapshot().unwrap();
    let restored = snapshot.restore(&|| Ok(()), true, Some(3)).unwrap();
    let (state, timings) = (restored.state, restored.timings);
    let bytes = snapshot
        .read
        .open_table(CURRENT)
        .unwrap()
        .iter()
        .unwrap()
        .map(|row| row.unwrap().1.value().len() as u64)
        .sum::<u64>();
    assert_eq!(state.range(None, None).count(), rows.len());
    assert_eq!(timings.restored, rows.len());
    assert_eq!(timings.payload_bytes, bytes);
    assert_eq!(timings.samples, rows.len().div_ceil(RESTORE_SAMPLE_STRIDE));
    assert_eq!(RestoreTimings::default().estimate_ms(Duration::ZERO), 0);
}

#[test]
fn parallel_restore_keeps_ranks_book_directory_and_exact_current_digests() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "parallel").unwrap();
    let mut rows = crate::benchmarks::fixture(4096);
    rows.push(upsert(entity(E::Feed(w::Feed {
        id: "feed".into(),
        books: vec![w::BookKey {
            venue_id: "v0".into(),
            item_type_id: "declared".into(),
            currency_id: "GRAM".into(),
        }],
        ..Default::default()
    }))));
    store.apply(&rows, Some("saved")).unwrap();
    let snapshot = store.snapshot().unwrap();

    let serial = snapshot.restore(&|| Ok(()), true, Some(1)).unwrap();
    let parallel = snapshot.restore(&|| Ok(()), true, Some(3)).unwrap();
    assert!(
        serial
            .state
            .range(None, None)
            .eq(parallel.state.range(None, None))
    );
    let digests = snapshot.current_manifest(None, || Ok(())).unwrap();
    assert_eq!(serial.current_blocks.as_ref(), Some(&digests));
    assert_eq!(parallel.current_blocks.as_ref(), Some(&digests));
    assert_eq!(
        snapshot
            .current_manifest(Some(&parallel.state), || Ok(()))
            .unwrap(),
        digests
    );
    let serial = serial.state.books();
    let parallel = parallel.state.books();
    assert_eq!(serial.page(None, 500), parallel.page(None, 500));
    for mode in [w::OrderMode::Ask, w::OrderMode::Bid] {
        for currency in ["GRAM", "XTR"] {
            let scope = crate::query::Scope::try_from(w::Scope {
                item_type_id: Some("gift0".into()),
                currency_id: Some(currency.into()),
                modes: vec![mode as i32],
                ..Default::default()
            })
            .unwrap();
            for sort in [Sort::PriceAsc, Sort::TimeDesc, Sort::NumberAsc] {
                assert!(
                    serial
                        .ranked(&scope, None, sort)
                        .eq(parallel.ranked(&scope, None, sort))
                );
            }
        }
    }
    assert_eq!(snapshot.checkpoint().unwrap().cursor, "saved");
}

#[test]
fn parallel_restore_surfaces_worker_validation_and_leaves_the_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("replica.redb"), "parallel").unwrap();
    store
        .apply(&crate::benchmarks::fixture(1024), Some("saved"))
        .unwrap();
    let tx = store.0.begin_write().unwrap();
    tx.open_table(CURRENT)
        .unwrap()
        .insert(
            (crate::types::EntityKind::Order as i32, "venue", "bad-rank"),
            entity(E::Order(order("bad-rank", "invalid", None)))
                .encode_to_vec()
                .as_slice(),
        )
        .unwrap();
    tx.commit().unwrap();
    let snapshot = store.snapshot().unwrap();
    let error = snapshot.restore(&|| Ok(()), true, Some(3)).err().unwrap();
    assert_eq!(error.message(), "invalid exact decimal");
    assert_eq!(snapshot.checkpoint().unwrap().cursor, "saved");
}
