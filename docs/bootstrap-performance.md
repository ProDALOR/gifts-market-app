# Bootstrap transfer and storage

The app retains complete history. Snapshot rows count catalog entries, feeds, active orders and archived executions; they are not a unique-gift count. Hub ordering/deletion records are not replica entities. Executions remain disk-backed rather than entering active orderbook indexes.

## Transport and recovery

`OpenSnapshot` pins one view and returns its authenticated token and Watch checkpoint. The replica starts Watch immediately and compares `GetSnapshotManifest` with its local state. It requests only missing or changed catalog, active book-side and execution-day blocks using `ReadSnapshotBlocks`. An empty local database uses the same path. The app keeps separate connections for current blocks, executions, and Watch/control.

Manifest frames are capped at 512 KiB. Block streams are bounded by request size and per-frame row and byte limits. Each frame identifies its block, so a transient retry skips completed blocks and replays only the current unfinished block’s prefix. The replica verifies clean stream completion and the hash of every fetched block. Matching rows retain their indexes even inside mismatched blocks. Explicit close or idle expiry releases the pinned session, and root cleanup stays off the async event loop. Both repositories need the updated contract. See [replica sync](replica-bootstrap.md#block-sync).

## Execution isolation

The hub keeps its single authoritative writer on its Actix Arbiter. Interactive page/Books reads and Watch projections each retain the existing `MARKET_READ_WORKERS` capacity (default two) and now use independent blocking pools. Bulk snapshot exports have two dedicated permits/threads, shared across sessions and request streams. Backpressure releases calculation permits between pages. Snapshot admission and execution have separate operation histograms (`snapshot_wait`, `snapshot_work`); `market_snapshot_workers_busy` / `market_snapshot_workers_limit` expose bulk occupancy without hiding interactive capacity.

The app has a serial storage pool for staging, live writes, replay, repair and cleanup, plus an independent serial journal pool and temporary redb database. One asynchronous reader handles both live Watch and bootstrap. Its queue holds at most 1,024 deliveries or 16 MiB of encoded data, whichever fills first. Source reads, disk journaling and snapshot writes run independently. Maintenance runs concurrently with the replication future, so queuing an expiry job behind disk work cannot suspend prefetch or Watch journaling. Ordinary query execution uses up to four dedicated threads and valuation preparation up to two, capped by CPU count and the configured read limit. Both share the existing total read budget; cancellation keeps permits until work exits. Shutdown drains tracked work before closing the pools.

Valuation reports coalesce by canonical query **before** read admission and snapshot pinning. Floor preparations additionally coalesce per collection/currency outside the global cache lock. Active entries cannot be evicted, and an older pinned snapshot can compute a private result but cannot overwrite a newer cached generation. Summary/trait refresh deadlines and the one-minute policy remain shared. API and bot retain the same actors, replica and caches.

The bot and its invocation scheduler run on a dedicated supervised thread/current-thread Tokio runtime. Failures propagate to the existing optional-worker supervisor; shutdown cancels and joins the thread after invocation cleanup. Application and bot event loops report delays above 100 ms. Blocking-job debug logs separate queue wait from execution time by pool. Isolation bounds contention; it does not remove shared CPU/disk limits or promise faster storage on a single-core container.

The app and hub proto copies now match exactly. Time/number ranking uses native replica read options, preserving persistent sort codes without adding unsupported upstream enum values.

## Journal and indexes

Ready Watch deliveries share a journal transaction without a collection timer. A group holds at most 64 deliveries / 1 MiB of encoded data; one additional bounded delivery can wait for the next group. Each delivery retains its own cursor/position. Encoded queue limits exclude decoded-object overhead, admitted write groups and one in-flight network frame. The journal has its own 8 MiB cache and a 1 GiB encoded-data budget. Catch-up reclaims consumed prefixes once retained bytes reach half the budget. Smaller journals are removed intact at handoff. If the journal fills, recovery needs a fresh checkpoint. Journal files are removed after consumers release them and interrupted journal files are discarded on startup. No successful transaction is counted before commit. Cancellation drains admitted storage work before another build can acquire its lease. Replay keeps its independent count/byte limits.

Unpublished block staging stores raw history rows and validates their execution identities. The replica builds history rank and filter entries only for rows that are inserted or changed in the canonical store. Published live writes use the same incremental indexing. Persisted tables, keys, read results and cursor ordering remain unchanged. Block repair finalization commits the checkpoint durably. Normal live publication uses background persistence. [Replica recovery](replica-bootstrap.md)

Progress/completion logs split catalog, feed, ask, bid and execution rows; include encoded snapshot bytes and rows/second; and distinguish journal transactions, deliveries (`queued`), changes and encoded bytes. History payload and secondary-index times are subsets of database write time. Fetch, staging and journal durations overlap and must not be added to obtain elapsed time. Wire byte counts exclude HTTP/2 framing/compression.

## Local release measurements

2026-11-24, three samples per case, temporary redb databases, ordinary allocator. These are local staging microbenchmarks, not projected production bootstrap durations. The development bot and other checks were running, so timings have contention/noise. Transaction and row counts are deterministic.

| Workload | Previous behavior | Batched/sorted behavior |
|---|---:|---:|
| 2,000 Watch deliveries: journal transactions | 2,000 | 32 |
| Same journal workload: median | 52.01 ms | 32.10 ms |
| 12,000 executions: staging median | 175.17 ms | 175.98 ms |
| 120,000 executions, model/number/backdrop/pattern indexes: staging median | 2.919 s | 2.384 s |

A follow-up run after execution isolation measured 39.34 ms versus 15.91 ms for the same 2,000-delivery journal workload (2,000 versus 32 transactions). The 120,000-execution comparison measured 2.501 s versus 2.245 s, preserving the same payload/index counts. Samples were 2.439/2.501/2.656 s incremental and 2.171/2.245/2.257 s sorted. These runs overlapped verification and the disposable smoke test; compare implementations within each run rather than treating differences across runs as an isolation speedup.

The smaller history case showed no overall improvement; the larger case showed a lower median. Its incremental samples were 2.485/2.919/4.084 s, sorted samples 2.337/2.384/2.464 s. Both produced 120,000 execution payloads, 840,000 filter memberships and 360,000 rank memberships. Differential tests compare every derived key, including duplicate execution retries.

Reproduce journal measurements:

```sh
cargo test --release --locked -p market-replica --lib \
  bootstrap_benchmark::journal_batching_benchmark -- --ignored --exact --test-threads=1 --nocapture
```

Reproduce the larger history comparison:

```sh
cargo test --release --locked -p market-replica --lib \
  storage::tests::history_index_batching_benchmark -- --ignored --exact --test-threads=1 --nocapture
```

Tests cover frozen block exports and Watch continuity, physical connection isolation, view-capacity cleanup after cancellation and terminal-frame and manifest validation, batching/replay positions, counters, derived-index equivalence and existing process-crash replacement boundaries. Execution regressions occupy every bulk/preparation worker and verify interactive/Watch work still runs, assert serial storage execution, coalesce concurrent reports, reject stale cache replacement and exercise bot thread shutdown/panic propagation. The disposable real-hub smoke run additionally verifies the app consumes the stream and remains usable across hub restart.

Validation passed: hub client/replica unit and crash-recovery tests, market API integration tests, core hub unit/protocol tests, the real-hub REST/WebSocket/browser/restart smoke, the all-feature app check and the hub frontend production build. Hub Clippy is warning-free. The former eight-argument slice helper has been removed; order queries use one range reader without a lint exception. The smoke harness now uses half-open response ranges, checks exact prices through accessible labels, forces diagnostic logging and runs disposable apps outside the repository so they cannot auto-discover real account exports.

## Bootstrap isolation follow-up (2026-11-29)

Watch intake, journal I/O and snapshot staging run independently. Block repair commits the pinned snapshot checkpoint while the journal keeps accepting updates. The ordinary live path then drains the journal in order. Once the live consumer reaches the committed end, the journal worker finishes its admitted write and hands off the remaining journal suffix and buffered Watch receiver. Catch-up reclaims transferred prefixes and releases the journal after handoff even if the network is idle. Dropping a build cancels intake and drains admitted work and cleanup before recovery can acquire another build lease.

The hub adds `market-reset-reason: retention` or `restart` to the failed precondition status when Watch needs a new checkpoint. App logs include the failure phase, snapshot counts, received and persisted deliveries, encoded journal bytes and peak receive-queue bytes.

Before this change, the 120,000-execution sorted-index benchmark measured a median 1.817 s inside index construction. The allocation-reduced version measured 1.704 s, approximately 6% lower in these local release samples, with identical 840,000 filter and 360,000 rank memberships. The updated whole-store comparison includes a final durable commit: 4.674 s incremental versus 4.315 s sorted in the same run. These end-to-end numbers cannot be compared directly to older staging-only measurements. A trial cross-batch index arena showed no improvement and was removed.

The separate-journal fixture processed 2,000 deliveries in 32 transactions with a 15.35 ms median. Correctness tests deliberately block snapshot and journal writers, prove bounded Watch reception continues, verify journal progress with the snapshot writer still locked, and validate exact prefix/tail/live ordering through finalization. Process-crash rollback, interrupted-journal cleanup, failed commits and cancellation have regression coverage. Production throughput still depends on the shared disk/CPU and the hub's replay-retention window.
