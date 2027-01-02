//! Storage startup/upgrade regression tests, always against temporary databases.
use super::*;
use crate::Sort;
use redb::TableHandle;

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
        send.send(schema::inspect(&database, "source")).unwrap();
    });
    let result = receive.recv_timeout(Duration::from_secs(5));
    // Release the writer even on failure, so a regression cannot hang the suite.
    tx.abort().unwrap();
    validator.join().unwrap();
    assert_eq!(
        result.expect("validation waited for a writer").unwrap(),
        Schema::Current
    );
    assert_eq!(
        schema::inspect(&store.0, "other").unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    drop(store);
    let reopened = Store::open(&directory.path().join("replica.redb"), "source").unwrap();
    assert_eq!(reopened.cursor().unwrap(), "checkpoint");
    assert_eq!(reopened.state().unwrap().range(None, None).count(), 1);
}

#[test]
fn existing_active_database_ignores_old_execution_payloads_and_keeps_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replica.redb");
    let old: TableDefinition<(i64, &str, &str), &[u8]> = TableDefinition::new("executions");
    {
        let store = Store::open(&path, "source").unwrap();
        store
            .apply(
                &[upsert(entity(E::Order(order("ask", "2", None))))],
                Some("live"),
            )
            .unwrap();
        let tx = store.begin_write().unwrap();
        // An unreadable old payload must never be decoded or reindexed.
        tx.open_table(old)
            .unwrap()
            .insert((1, "venue", "sale"), b"invalid".as_slice())
            .unwrap();
        tx.commit().unwrap();
    }
    let store = Store::open(&path, "source").unwrap();
    assert_eq!(store.cursor().unwrap(), "live");
    assert_eq!(store.state().unwrap().range(None, None).count(), 1);
    let read = store.0.begin_read().unwrap();
    let table = read.open_table(old).unwrap();
    assert_eq!(
        table.get((1, "venue", "sale")).unwrap().unwrap().value(),
        b"invalid"
    );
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
fn startup_rejects_missing_identity_or_primary_tables_without_adopting_checkpoint() {
    for missing in ["metadata", "source", "empty_source", "current"] {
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
