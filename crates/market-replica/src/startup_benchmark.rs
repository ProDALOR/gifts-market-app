//! Deterministic startup measurements; temporary databases only, without a hub.
use super::*;
use std::hint::black_box;

fn measure<T>(phase: &str, work: impl FnOnce() -> T) -> T {
    #[cfg(feature = "profile-allocations")]
    let region = stats_alloc::Region::new(&stats_alloc::INSTRUMENTED_SYSTEM);
    let started = Instant::now();
    let value = work();
    let elapsed = started.elapsed();
    #[cfg(feature = "profile-allocations")]
    {
        let stats = region.change();
        println!(
            "startup {phase}: elapsed={elapsed:?} allocations={} allocated_bytes={} retained_bytes={}",
            stats.allocations,
            stats.bytes_allocated,
            stats.bytes_allocated as isize - stats.bytes_deallocated as isize
        );
    }
    #[cfg(not(feature = "profile-allocations"))]
    println!("startup {phase}: elapsed={elapsed:?}");
    value
}

#[test]
#[ignore = "manual startup timing/allocation benchmark"]
fn startup_restore_benchmark() {
    let count = std::env::var("MARKET_RESTORE_BENCH_ORDERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20_000);
    let rows = crate::benchmarks::fixture(count);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("replica.redb");
    let store = Store::open(&path, "startup-benchmark").unwrap();
    store.apply(&rows, Some("checkpoint")).unwrap();
    drop(store);
    for sample in 0..3 {
        println!("startup sample={sample} orders={count}");
        let store = measure("database_open", || {
            Store::open(&path, "startup-benchmark").unwrap()
        });
        let snapshot = store.snapshot().unwrap();
        measure("decode_only", || {
            let table = snapshot.read.open_table(CURRENT).unwrap();
            let mut count = 0;
            for row in table.iter().unwrap() {
                let (_, payload) = row.unwrap();
                black_box(w::Entity::decode(payload.value()).unwrap());
                count += 1;
            }
            assert_eq!(count, rows.len());
        });
        let serial = measure("serial_restore", || {
            snapshot.restore(&|| Ok(()), false, Some(1)).unwrap()
        });
        let state = serial.state;
        let timings = serial.timings;
        println!(
            "startup restore phases: samples={} read_estimated_ms={} protobuf_estimated_ms={} identity_estimated_ms={} indexes_estimated_ms={}",
            timings.samples,
            timings.estimate_ms(timings.read),
            timings.estimate_ms(timings.decode),
            timings.estimate_ms(timings.identity),
            timings.estimate_ms(timings.indexes),
        );
        let previous_manifest = measure("previous_current_manifest_scan", || {
            use market_hub_protocol::sync_blocks::ManifestBuilder;
            let table = snapshot.read.open_table(CURRENT).unwrap();
            let mut builder = ManifestBuilder::default();
            let mut identify = repair::current_blocks(Some(&state));
            for row in table.iter().unwrap() {
                let (key, payload) = row.unwrap();
                builder.push(
                    identify(key.value(), payload.value()).unwrap(),
                    payload.value(),
                );
            }
            builder.finish()
        });
        let current_manifest = measure("current_manifest_scan", || {
            snapshot.current_manifest(Some(&state), || Ok(())).unwrap()
        });
        assert_eq!(current_manifest, previous_manifest);
        let revisions = measure("revision_indexes", || {
            crate::revisions::Revisions::replaced(None, &state)
        });
        assert_eq!(state.range(None, None).count(), rows.len());
        drop((revisions, state));
        for workers in [1, 3, 6] {
            let restored = measure(&format!("restore_with_manifest_{workers}_workers"), || {
                snapshot.restore(&|| Ok(()), true, Some(workers)).unwrap()
            });
            assert_eq!(restored.state.range(None, None).count(), rows.len());
            assert_eq!(
                restored.current_blocks.as_deref(),
                Some(current_manifest.as_slice())
            );
            measure("reuse_current_manifest", || {
                let mut blocks = restored.current_blocks.unwrap();
                blocks.extend(snapshot.execution_blocks(true, || Ok(())).unwrap());
                black_box(blocks);
            });
        }
        drop((snapshot, store));
        let writer = measure("writer_open", || {
            crate::ReplicaWriter::open(directory.path(), "startup-benchmark").unwrap()
        });
        assert_eq!(writer.cursor().unwrap(), "checkpoint");
        drop(writer);
    }
}
