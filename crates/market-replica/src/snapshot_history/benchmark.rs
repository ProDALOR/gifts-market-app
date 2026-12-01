//! Deterministic capture latency and delayed-coverage benchmark.
use super::*;
use crate::{ReplicaWriter, benchmarks::fixture, test_support::upsert};
use market_hub_protocol::wire as w;

const ORDERS: usize = 40_000;
const MIB: usize = 1024 * 1024;
const DELAY: Duration = Duration::from_secs(60);
const POLICY: SnapshotPolicy = SnapshotPolicy::Delayed { seconds: 60 };

fn market() -> (tempfile::TempDir, ReplicaWriter, Vec<w::Change>) {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = ReplicaWriter::open(directory.path(), "snapshot-retention-benchmark").unwrap();
    let mut rows = fixture(ORDERS);
    let mut snapshot = writer.begin_snapshot().unwrap();
    for page in rows.chunks(500) {
        snapshot.append(page).unwrap();
    }
    writer
        .install_snapshot(snapshot.finish("initial").unwrap())
        .unwrap();
    rows.retain(|row| matches!(&row.change, Some(w::change::Change::Upsert(entity)) if crate::state::order(entity).is_some()));
    (directory, writer, rows)
}

fn reprice(rows: &[w::Change], price: &str) -> Vec<w::Change> {
    rows.iter()
        .cloned()
        .map(|row| {
            let Some(w::change::Change::Upsert(mut entity)) = row.change else {
                unreachable!()
            };
            let Some(w::entity::Entity::Order(order)) = &mut entity.entity else {
                unreachable!()
            };
            order.price = price.into();
            upsert(entity)
        })
        .collect()
}

fn order_key(row: &w::Change) -> crate::state::Key {
    let Some(w::change::Change::Upsert(entity)) = &row.change else {
        unreachable!()
    };
    crate::state::entity_key(entity).unwrap()
}

fn price(reader: &ReplicaReader, key: &crate::state::Key) -> String {
    let view = reader.view().unwrap();
    crate::state::order(view.state.entity(key).unwrap())
        .unwrap()
        .price
        .clone()
}

fn publish(writer: &mut ReplicaWriter, cursor: impl ToString, changes: Vec<w::Change>) {
    writer
        .apply(w::Batch {
            cursor: cursor.to_string(),
            changes,
        })
        .unwrap();
}

fn capture(task: &SnapshotHistoryTask) -> Duration {
    let started = std::time::Instant::now();
    task.capture().unwrap();
    started.elapsed()
}

fn verify(reader: &ReplicaReader, config: SnapshotHistoryConfig) -> (SnapshotRead, usize) {
    let read = reader
        .snapshot_for(POLICY)
        .expect("delayed valuation lost its observation");
    assert!(read.observed_at.elapsed() >= DELAY);
    let retained = reader.0.history.retained.lock().unwrap();
    assert!(retained.bytes <= config.max_bytes);
    assert!(retained.entries.len() <= config.max_snapshots);
    (read, retained.bytes)
}

fn report(
    case: &str,
    mut timings: Vec<Duration>,
    available: usize,
    peak: usize,
    config: SnapshotHistoryConfig,
) {
    timings.sort_unstable();
    let percentile =
        |percent: usize| timings[(timings.len() * percent).div_ceil(100) - 1].as_micros();
    println!(
        "{case}: {ORDERS} orders, {} captures, {available} eligible reads, peak {peak}/{} estimated bytes, p50={} µs, p95={} µs, max={} µs",
        timings.len(),
        config.max_bytes,
        percentile(50),
        percentile(95),
        percentile(100),
    );
}

async fn steady_churn() {
    let (_directory, mut writer, rows) = market();
    let reader = writer.reader();
    let config = SnapshotHistoryConfig {
        max_bytes: 48 * MIB,
        protected_delay: Some(DELAY),
        ..Default::default()
    };
    let task = reader.snapshot_history(config).unwrap();
    let start = Instant::now();
    let key = order_key(&rows[0]);
    let mut timings = Vec::new();
    let mut peak = 0;
    let mut available = 0;
    let mut pressured = false;
    for tick in 0..90 {
        publish(
            &mut writer,
            tick,
            reprice(&rows[..1024], &(tick + 1).to_string()),
        );
        timings.push(capture(&task));
        let retained = reader.0.history.retained.lock().unwrap();
        assert!(retained.bytes <= config.max_bytes);
        peak = peak.max(retained.bytes);
        let expected = (tick + 1).min(61);
        pressured |= retained.entries.len() < expected;
        drop(retained);
        if start.elapsed() >= DELAY {
            let (read, _) = verify(&reader, config);
            let observed_tick = (read.observed_at - start).as_secs() / config.interval.as_secs();
            assert_eq!(price(&read.reader, &key), (observed_tick + 1).to_string());
            available += 1;
        }
        tokio::time::advance(config.interval).await;
    }
    assert!(pressured, "steady churn must exercise retention pressure");
    assert_eq!(available, 78);
    report("steady churn", timings, available, peak, config);
}

async fn deep_burst() {
    const FRAMES: usize = 40;
    const REPEATS: usize = 24;
    let (_directory, mut writer, rows) = market();
    let reader = writer.reader();
    let config = SnapshotHistoryConfig {
        max_bytes: 14 * MIB,
        protected_delay: Some(DELAY),
        ..Default::default()
    };
    let task = reader.snapshot_history(config).unwrap();
    for tick in 0..FRAMES {
        let changes = if tick < 3 {
            reprice(&rows[..512], &(tick + 1).to_string())
        } else {
            reprice(&rows[1536..1537], &(tick + 20).to_string())
        };
        publish(&mut writer, tick, changes);
        task.capture().unwrap();
        tokio::time::advance(config.interval).await;
    }
    let seed = reader.0.history.retained.lock().unwrap().clone();
    assert_eq!(seed.entries.len(), FRAMES);
    tokio::time::advance(DELAY - config.interval).await;
    let changes = reprice(&rows[..512], "2")
        .into_iter()
        .chain(reprice(&rows[512..1536], "10001"))
        .collect();
    publish(&mut writer, "burst", changes);
    let live = reader.view().unwrap();
    let burst_order = order_key(&rows[512]);
    for (index, entry) in seed.entries.iter().enumerate() {
        let bytes = entry.view.retained_root_bytes(&live, config.max_bytes) + FRAME_BYTES;
        assert_eq!(
            bytes <= config.max_bytes,
            index == 1,
            "frame {index} costs {bytes} bytes"
        );
    }
    let mut timings = Vec::new();
    let mut peak = seed.bytes;
    for _ in 0..REPEATS {
        // Replay the same measured burst without rebuilding its historical state.
        *reader.0.history.retained.lock().unwrap() = seed.clone();
        timings.push(capture(&task));
        let (read, bytes) = verify(&reader, config);
        assert!(Arc::ptr_eq(
            &read.reader.view().unwrap(),
            &seed.entries[1].view
        ));
        assert_ne!(price(&read.reader, &burst_order), "10001");
        peak = peak.max(bytes);
    }
    report("deep burst", timings, REPEATS, peak, config);
}

#[tokio::test(start_paused = true)]
#[ignore = "manual release benchmark; use --test-threads=1"]
async fn snapshot_retention_benchmark() {
    steady_churn().await;
    deep_burst().await;
}
