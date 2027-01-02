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

fn orders(batch: usize) -> Vec<w::Change> {
    (0..ROWS_PER_BATCH)
        .map(|row| {
            let mut order = order(
                &format!("benchmark-recovery-{batch}-{row}"),
                &(1 + row % 97).to_string(),
                None,
            );
            order.book.as_mut().unwrap().venue_id = "recovery-benchmark".into();
            upsert(entity(w::entity::Entity::Order(order)))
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
            .apply(&orders(batch), Some(&format!("batch-{batch}")))
            .unwrap();
        timings.push(result.commit);
    }
    timings.sort_unstable();
    println!(
        "{mode:?}: commit p50={:?}, p95={:?} ({batches} batches, {ROWS_PER_BATCH} orders per batch)",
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
    let current = read.open_table(CURRENT).unwrap();
    for batch in [0, batches - 1] {
        for change in orders(batch) {
            let Some(w::change::Change::Upsert(row)) = change.change else {
                unreachable!()
            };
            let key = state::entity_key(&row).unwrap();
            let saved = current.get(key.stored()).unwrap().unwrap();
            assert_eq!(w::Entity::decode(saved.value()).unwrap(), row);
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
fn unclean_reopen_keeps_the_last_committed_order_batch() {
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
            store.apply(&orders(batch), None).unwrap();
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
        .open_table(CURRENT)
        .unwrap()
        .len()
        .unwrap();
    drop(store);
    println!(
        "fixture bytes={}, orders={rows}, first open={:?}",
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
