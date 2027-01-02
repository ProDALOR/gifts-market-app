# Bootstrap transfer and storage

The market app syncs catalog data and active orderbooks. It reads historical sales from ClickHouse through `igifts.sales`. When ClickHouse is unconfigured, historical queries are unavailable. The app keeps a short in-memory tail for incoming sales and persists active order removals and the Watch checkpoint. See [app recovery](replica-bootstrap.md#market-app).

## Transport and recovery

`OpenSnapshot` pins a view and returns its token and Watch checkpoint. The replica starts Watch immediately, compares the streamed manifest with local state and requests changed blocks through `ReadSnapshotBlocks`. A fresh database follows the same path. Snapshot counts refer to rows, so one gift can contribute multiple orders.

A transient block retry resumes after the last accepted row. The replica verifies the completed block against its pinned fingerprint before installation.

## Execution isolation

The hub keeps its single authoritative writer on its Actix Arbiter. Interactive page/Books reads and Watch projections each retain the existing `MARKET_READ_WORKERS` capacity (default two) and now use independent blocking pools. Bulk snapshot exports have two dedicated permits/threads, shared across sessions and request streams. Backpressure releases calculation permits between pages. Snapshot admission and execution have separate operation histograms (`snapshot_wait`, `snapshot_work`); `market_snapshot_workers_busy` / `market_snapshot_workers_limit` expose bulk occupancy without hiding interactive capacity.

The app has a serial storage pool for staging, live writes, replay, repair and cleanup, plus an independent serial journal pool and temporary redb database. One asynchronous reader handles both live Watch and bootstrap. Its queue holds at most 1,024 deliveries or 16 MiB of encoded data, whichever fills first. Source reads, disk journaling and snapshot writes run independently. Maintenance runs concurrently with the replication future, so queuing an expiry job behind disk work cannot suspend prefetch or Watch journaling. Ordinary query execution uses up to four dedicated threads and valuation preparation up to two, capped by CPU count and the configured read limit. Both share the existing total read budget; cancellation keeps permits until work exits. Shutdown drains tracked work before closing the pools.

Valuation reports coalesce by canonical query **before** read admission and snapshot pinning. Floor preparations additionally coalesce per collection/currency outside the global cache lock. Active entries cannot be evicted, and an older pinned snapshot can compute a private result but cannot overwrite a newer cached generation. Summary/trait refresh deadlines and the one-minute policy remain shared. API and bot retain the same actors, replica and caches.

The bot and its invocation scheduler run on a dedicated supervised thread/current-thread Tokio runtime. Failures propagate to the existing optional-worker supervisor; shutdown cancels and joins the thread after invocation cleanup. Application and bot event loops report delays above 100 ms. Blocking-job debug logs separate queue wait from execution time by pool. Isolation bounds contention; it does not remove shared CPU/disk limits or promise faster storage on a single-core container.

## Watch journal

Ready Watch deliveries share a journal transaction without a collection timer. A group holds at most 64 deliveries / 1 MiB of encoded data; one additional bounded delivery can wait for the next group. Each delivery retains its own cursor/position. Encoded queue limits exclude decoded-object overhead, admitted write groups and one in-flight network frame. The journal has its own 8 MiB cache and a 1 GiB encoded-data budget. Catch-up reclaims consumed prefixes once retained bytes reach half the budget. Smaller journals are removed intact at handoff. If the journal fills, recovery needs a fresh checkpoint. Journal files are removed after consumers release them and interrupted journal files are discarded on startup. No successful transaction is counted before commit. Cancellation drains admitted storage work before another build can acquire its lease. Replay keeps its independent count/byte limits.

Block repair commits its checkpoint durably. Live publication uses background persistence. Fetch, staging and journal work overlap, so use the total elapsed time to measure recovery.

## Local measurements

Run these separately to avoid competing for the same disk. They use temporary replicas and require no Hub or ClickHouse credentials.

```sh
cargo test --release --locked -p market-replica bootstrap_batching_benchmark -- --ignored --nocapture --test-threads=1
cargo test --release --locked -p market-replica current_book_repair_benchmark -- --ignored --nocapture --test-threads=1
cargo test --release --locked -p market-replica journal_batching_benchmark -- --ignored --nocapture --test-threads=1
```

The batching benchmark compares 500-row and 4,000-row active-order batches. The repair benchmark measures changes within an existing book. The journal workload measures concurrent Watch storage. These isolated runs exclude network transfer and ClickHouse queries.
