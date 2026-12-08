//! Compare durable Watch commits and unclean reopens using a private database.
use super::*;
use crate::test_support::{entity, order, upsert};
use std::{
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

const CHILD: &str = "storage::recovery_benchmark::unclean_writer_child";
const PATH: &str = "MARKET_RECOVERY_TEST_CHILD_PATH";
const SOURCE: &str = "MARKET_RECOVERY_TEST_CHILD_SOURCE";
const BATCHES: &str = "MARKET_RECOVERY_TEST_CHILD_BATCHES";
const MODE: &str = "MARKET_RECOVERY_TEST_CHILD_MODE";
const ROWS_PER_BATCH: usize = 128;

fn sales(batch: usize) -> Vec<w::Change> {
    (0..ROWS_PER_BATCH)
        .map(|row| {
            let mut sale = order(
                &format!("benchmark-recovery-{batch}-{row}"),
                &(1 + row % 97).to_string(),
                Some(1_791_000_000_000 + (batch * ROWS_PER_BATCH + row) as i64),
            );
            sale.book.as_mut().unwrap().venue_id = "recovery-benchmark".into();
            upsert(entity(w::entity::Entity::Order(sale)))
        })
        .collect()
}

#[test]
#[ignore = "subprocess for recovery tests"]
fn unclean_writer_child() {
    let Some(path) = std::env::var_os(PATH) else {
        return;
    };
    let batches: usize = std::env::var(BATCHES).unwrap().parse().unwrap();
    let mode = match std::env::var(MODE).unwrap().as_str() {
        "Normal" => CommitMode::Normal,
        "QuickRepair" => CommitMode::QuickRepair,
        _ => panic!("invalid recovery benchmark mode"),
    };
    let store = Store::open_with_commits(
        Path::new(&path),
        &std::env::var(SOURCE).unwrap(),
        mode,
        &|| Ok(()),
    )
    .unwrap();
    let mut timings = Vec::with_capacity(batches);
    for batch in 0..batches {
        let result = store
            .apply(&sales(batch), Some(&format!("batch-{batch}")))
            .unwrap();
        timings.push(result.timings.commit);
    }
    timings.sort_unstable();
    println!(
        "{mode:?}: commit p50={:?}, p95={:?} ({batches} batches, {ROWS_PER_BATCH} sales per batch)",
        timings[batches / 2],
        timings[(batches * 95).div_ceil(100) - 1],
    );
    store.apply(&[], Some("saved")).unwrap();
    // Leave the database open with another change in flight. The recovered
    // checkpoint must include the last full commit but exclude this write.
    let tx = store.begin_write().unwrap();
    checkpoint(&tx, "uncommitted").unwrap();
    std::process::exit(0);
}

fn crash_and_verify(
    executable: &Path,
    path: &Path,
    source: &str,
    batches: usize,
    mode: CommitMode,
) {
    let output = Command::new(executable)
        .args(["--ignored", "--exact", CHILD, "--nocapture"])
        .env(PATH, path)
        .env(SOURCE, source)
        .env(BATCHES, batches.to_string())
        .env(MODE, format!("{mode:?}"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));

    let callbacks = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&callbacks);
    let started = Instant::now();
    let database = Database::builder()
        .set_repair_callback(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
        })
        .create(path)
        .unwrap();
    let reopen = started.elapsed();
    let read = database.begin_read().unwrap();
    let meta = read.open_table(META).unwrap();
    assert_eq!(value(&meta, "cursor").unwrap(), b"saved");
    let executions = read.open_table(EXECUTIONS).unwrap();
    let identities = read.open_table(IDENTITIES).unwrap();
    let book_index = read.open_table(INDEX).unwrap();
    for batch in [0, batches - 1] {
        for sale in sales(batch) {
            let Some(w::change::Change::Upsert(sale)) = sale.change else {
                unreachable!()
            };
            let order = state::order(&sale).unwrap();
            let book = order.book.as_ref().unwrap();
            let time = order.executed_at_ms.unwrap();
            let position = (time, book.venue_id.as_str(), order.id.as_str());
            assert_eq!(
                identities
                    .get((position.1, position.2))
                    .unwrap()
                    .unwrap()
                    .value(),
                time
            );
            assert_eq!(
                w::Order::decode(executions.get(position).unwrap().unwrap().value()).unwrap(),
                *order
            );
            assert!(
                book_index
                    .get((
                        IndexKind::Book as u8,
                        book.item_type_id.as_bytes(),
                        book.currency_id.as_bytes(),
                        position
                    ))
                    .unwrap()
                    .is_some()
            );
        }
    }
    println!(
        "{mode:?}: database reopen={reopen:?}, repair callbacks={}",
        callbacks.load(Ordering::Relaxed)
    );
    match mode {
        CommitMode::Normal => assert!(callbacks.load(Ordering::Relaxed) > 0),
        CommitMode::QuickRepair => assert_eq!(callbacks.load(Ordering::Relaxed), 0),
    }
}

#[test]
fn unclean_reopen_keeps_the_last_committed_sale_batch() {
    let executable = std::env::current_exe().unwrap();
    for mode in [CommitMode::Normal, CommitMode::QuickRepair] {
        let directory = tempfile::tempdir().unwrap();
        crash_and_verify(
            &executable,
            &directory.path().join("crash.redb"),
            "recovery-test",
            2,
            mode,
        );
    }
}

#[test]
#[ignore = "manual benchmark; optionally set MARKET_RECOVERY_BENCH_DB to an offline replica file"]
fn replica_recovery_benchmark() {
    let directory = tempfile::tempdir().unwrap();
    // Keep the child and harness on the same build during long repairs.
    let original = std::env::current_exe().unwrap();
    let executable = directory.path().join(original.file_name().unwrap());
    std::fs::copy(&original, &executable).unwrap();
    let fixture = directory.path().join("fixture.redb");
    let source = if let Some(input) = std::env::var_os("MARKET_RECOVERY_BENCH_DB") {
        std::fs::copy(input, &fixture).unwrap();
        let db = Database::open(&fixture).unwrap();
        let read = db.begin_read().unwrap();
        String::from_utf8(value(&read.open_table(META).unwrap(), "source").unwrap()).unwrap()
    } else {
        let store = Store::open(&fixture, "recovery-benchmark").unwrap();
        for batch in 64..1_664 {
            store.apply(&sales(batch), None).unwrap();
        }
        store.finish("fixture").unwrap();
        "recovery-benchmark".into()
    };
    let started = Instant::now();
    let store = Store::open(&fixture, &source).unwrap();
    let rows = store
        .snapshot()
        .unwrap()
        .read
        .open_table(EXECUTIONS)
        .unwrap()
        .len()
        .unwrap();
    drop(store);
    println!(
        "fixture bytes={}, executions={rows}, first open={:?}",
        fixture.metadata().unwrap().len(),
        started.elapsed()
    );
    for mode in [CommitMode::Normal, CommitMode::QuickRepair] {
        let path = directory.path().join(format!("{mode:?}.redb"));
        std::fs::copy(&fixture, &path).unwrap();
        crash_and_verify(&executable, &path, &source, 40, mode);
        std::fs::remove_file(&path).unwrap();
    }
}
