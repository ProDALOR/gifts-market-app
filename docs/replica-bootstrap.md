# Replica bootstrap and recovery

## Market app

The app uses a separate `active/replica.redb` under its data directory. Bootstrap and repair request only catalog and active books. The Watch journal covers concurrent changes up to handoff. Live executions reach Feed and a short in-memory tail, then only the corresponding active removal and checkpoint reach local storage. A ClickHouse outage cannot hold up publication. See [sales setup and upgrades](../README.md#clickhouse-sales) for the shared archive.

The live Watch connection has its own 4 MiB HTTP/2 stream and connection windows. A bounded reader keeps receiving while storage is busy. Both normal operation and bootstrap retry transient stream failures up to three times from the last delivery accepted into the ordered queue. The queue holds up to 1,024 deliveries or 16 MiB of encoded data, plus one in-flight delivery. If the worker exits, the next session resumes from the durable checkpoint after accepted writes drain.

A Watch rejection with `reset_reason="retention"` means the Hub no longer has the needed commits. The app must compare blocks again to avoid missing updates. Check the Hub's `reader_revision`, `retained_floor` and `current_revision` alongside the app's `queue_peak_bytes`. The Hub evicts commits when either `MARKET_MAX_LOG_BYTES` or `MARKET_MAX_LOG_BATCHES` is exceeded. Size both for peak traffic and the longest expected pause, allowing for the extra Hub memory. A Hub restart also invalidates its previous cursors.

When the local manifest cache misses, the app walks the pinned catalog and ordered in-memory books after persistence drains. During repair, it compares stored bytes against verified staged rows in identity order. The existing location index identifies replaced books without reconstructing each order. Only changed rows are written under the rollback savepoint.

## Standalone replica and historical benchmarks

The following measurements and full-history recovery procedures apply to the standalone replica with local executions enabled. The app skips execution block download, index preparation, archive progress and local historical replay.

A saved replica restores its local state and resumes Watch from its durable checkpoint. A fresh replica, an expired cursor or a changed hub generation starts block sync. Readers can keep using the previous consistent view during repair.

## Block sync

1. `OpenSnapshot` pins catalog, current orders and the logical execution archive at one Watch checkpoint. The replica starts Watch at that cursor before verifying any blocks. Watch intake and its disk journal run independently of snapshot reads and repair writes.
2. `GetSnapshotManifest` streams versioned SHA-256 fingerprints, row counts and encoded byte counts in frames of up to 512 KiB. Catalog and current books are sent before the execution archive. Both stores persist execution-day digests and seek past days whose generation still matches. Execution inserts and repair changes invalidate the affected days in the same transaction. The hub hashes pending executions into their day instead of reusing a durable digest. The first scan warms the cache on existing databases. A pinned scan can save a digest only while its generation still matches the current day.
3. `ReadSnapshotBlocks` fetches changed catalog and orderbooks. The staging writer encodes each row once, checks block membership and size, and verifies the completed block against its pinned fingerprint. Every attempt prioritizes the active blocks, including retries on an existing replica. It reuses matching verified blocks and connects the repaired catalog, books and Feed to Watch while the archive is still pending. It prefetches one bounded archive batch during active installation. A matching manifest advances the checkpoint directly and keeps the existing state and indexes.
4. Active and history downloads use separate channels. History requests up to 30 UTC days per group, starting at the newest requested day and working backwards. Within each group, blocks keep the hub's ascending order. Each staging transaction overlaps the next bounded read. The next month can prefetch one bounded batch while the current month finishes indexing, which keeps its unverified rows out of the published view. A transient stream failure resumes from the last accepted row. When a hub lease expires, the replica keeps complete blocks and ordered prefixes whose fingerprints match the new manifest, deletes changed or removed blocks from staging, and fetches only the remaining data under a fresh Watch journal. Staging groups frames into batches of up to 4,000 rows or 4 MiB.
5. A fresh replica can serve Sales as soon as the newest group is verified and indexed, then expands the visible history as older groups finish. The active view keeps live orders and its bounded Watch sales tail while changing the archive it reads. History reports delayed while this view or previous saved executions are available. It reports unavailable during initial loading. A retained unverified prefix can defer an early sale history publication until its group finishes. Feed begins with the verified active catalog when Watch attaches and reports subsequent order activity while the archive loads.
6. On an empty replica on Unix, two workers prepare and sort index keys for verified execution days while block downloads continue. Each worker handles one sorted batch at a time, with up to 8,000 rows across eight verified days and an 8 MiB key budget. A row that exceeds the key budget goes to the writer as a single order, and the writer inserts its terms one at a time. The existing replica database writer commits both staged rows and prepared keys. A retry keeps index progress for matching blocks and removes the indexed portion of any changed block alongside its raw rows.
7. All incoming blocks must match the same pinned manifest before its checkpoint is committed. The empty-replica path atomically replaces the canonical file once the indexes are complete. Existing replicas merge changed rows under a persistent rollback savepoint. The merge removes old execution identities before inserting replacements so a sale can move between days. Both paths replay the new Watch journal before marking the complete view live. When the active projection has already delivered activity, promotion preserves the Feed cursor and emits no duplicate events. Pinned readers keep their selected view.

When the Watch journal reaches its 1 GiB budget during download, the replica stops recording deliveries and keeps applying them to any attached live order view. It finishes downloading and indexing the pinned blocks, then opens a fresh snapshot and journals from its new checkpoint. Matching blocks and indexes are reused. A journal with a gap cannot install a checkpoint or hand off to live replication. Database and upstream failures still follow normal reconnect handling.

A cancelled merge restores its saved checkpoint and rows together. The first install writes sorted execution indexes in bounded private batches, commits the checkpoint and day hashes durably, then renames the file and syncs the parent directory under the replica lock. A restart opens either the old empty file or the complete indexed file. A failed attempt withdraws its partial active view. Staged rows and index cursors are committed together with private progress metadata. Matching verified blocks survive reconnects and restarts.

The hub and app use block sync for recovery. The hub's ordinary `Read` API remains available for market queries. Current-format replicas reopen in place. If startup reports an unsupported storage format, stop the app, move `replica.redb` aside, and restart to sync from the hub. Keep the old file until you have checked the rebuilt history.

In a local release benchmark with 120,000 saved executions, the replica built its cold manifest in 31.7 ms and rebuilt it in 0.24 ms using cached day hashes. One late sale changed one day. The repair fetched 1,001 rows and kept the indexes for the 1,000 unchanged executions in that day. Staging, verification and installation took 47.1 ms combined. These timings exclude network transfer and the hub manifest scan.

To repeat the benchmark:

```sh
cargo test --release --locked -p market-replica history_repair_comparison -- --ignored --nocapture --test-threads=1
```

For a fresh replica, a local release benchmark with 120,000 staged executions measured a median of **5.44 s** for the former merge and **2.19 s** for file promotion. Both produced 840,000 filter and 240,000 rank entries. Initial indexing spent a median of **1.60 s** building and writing sorted keys, **0.10 s** in private commits and **0.30 s** in the final durable commit. The measurement starts with the verified data already staged and excludes download and Watch catch-up.

```sh
cargo test --release --locked -p market-replica initial_history_install_benchmark -- --ignored --nocapture --test-threads=1
```

The full initial-sync benchmark streamed **1,024,000 sales** in newest-first groups over local gRPC in three runs per mode. Median time from sync start to live went from **46.43 s** with 4,000-row index batches and sequential month reads to **37.21 s** with 8,000-row index batches and month prefetch, a **20% reduction**. Both modes used restart-safe staging and produced 6,144,000 filter keys and 2,048,000 rank keys. The timing includes manifest transfer, block download, index writes, durable installation and Watch handoff.

```sh
cargo test --release --locked -p market-replica --lib initial_full_sync_benchmark -- --ignored --nocapture --test-threads=1
```

## Live updates

After receiving a Watch delivery, the worker drains only additional frames already ready, up to 64 deliveries or 1 MiB of encoded data per transaction. It does not wait on a timer or delay a lone frame to fill a group. A frame exceeding the remaining group budget is kept for the next transaction, so the worker may hold one additional decoded delivery. Changes retain their original order. A stream error or EOF after collected frames is handled after admitting and publishing those frames. Cancellation discards unadmitted buffered frames; accepted background writes drain before choosing the durable reconnect checkpoint.

An empty acknowledgement at the published cursor confirms live availability without a transaction, new view or data notification. A changed cursor is queued for background persistence, even when no entities changed. Checkpoint-only writes open only metadata. Identical active entities retain their shared references and skip row replacement; execution retries still validate immutable contents but do not invalidate history. Actual writes reuse one serialization buffer per transaction. Revision invalidation groups affected books with borrowed keys rather than allocating two separate sets of book identities. Data-change notifications are independent of checkpoint/observation timestamps; availability transitions still wake consumers.

Live publication prepares the RAM root, scoped revisions and an immutable execution tail, reserves bounded background-write capacity, then publishes the whole view. A dedicated `replica-persistence` thread stores accepted deliveries in order. It groups only jobs already available, with no collection timer. Up to 256 queued/unreconciled jobs and 16 MiB of estimated payload are admitted; when those limits are reached, upstream application keeps the next delivery on the storage worker until a completed write frees capacity. Watch intake and the recovery journal continue independently while application waits. Production transfers ownership of received batches to persistence without cloning their payloads.

New history records are immediately queryable from the pending tail, with the same chronological, price, number, range and pagination rules as the disk indexes. Completing a write replaces the durable base and retires only its acknowledged tail. Logical revisions, data notifications and pinned snapshots do not change during this maintenance. Live updates and reads remain available while the database writer is blocked.

Publication recovery retains current, uncertain and prepared states. A prepared view retains its RAM root and scoped revisions; retry does not scan entities. Background completion may refresh its backing database without changing logical content. Ordinary reconnect drains accepted writes before choosing a recoverable cursor. Invalid input fails before enqueue/publication. A background failure marks availability delayed and recovery rebuilds from one consistent database snapshot, even when the cursor happens to be unchanged. Facts and their durable cursor always share one redb transaction.

The live cursor and view timestamp can run ahead of the database checkpoint. Published success acknowledges memory visibility, not fsync. A hard crash may lose the unflushed tail, which upstream replay or a replacement snapshot repairs. Graceful shutdown drains pending writes. Block repair drains accepted live writes before updating the canonical database under a rollback savepoint.

Checkpoint timestamps remain attached to immutable views. The hub protocol and stored formats stay compatible. The public WebSocket status can carry a separate availability value for active books.

An isolated 10,000-order debug benchmark, without network or credentials:

```sh
CARGO_INCREMENTAL=0 cargo test -p market-replica live_update_benchmark -- --ignored --nocapture --test-threads=1
```

One local run measured 1,000 repeated acknowledgements in 0.30 ms, 256 individual foreground updates in 15.25 ms, and four ready groups of 64 in 4.30 ms. Remaining persistence drained in about 12 ms for each case. The earlier synchronous version took about 1.53 s for 256 individual updates. These are local debug measurements, not end-to-end network latency or production guarantees.

## Restart recovery

The canonical `replica.redb` is authoritative. Startup validates source identity, rolls back an interrupted repair when its savepoint marker is present, then restores state, history and the durable checkpoint from one transaction. The final repair commit removes the marker and publishes the new checkpoint atomically. The temporary Watch journal is discarded after a stopped process. The replica opens a fresh Watch journal and compares verified blocks from `replica-staging.redb` with the new hub manifest. It resumes committed index cursors and downloads an interrupted block from its first row. Staging is flushed during transfer at ten-second intervals, at indexed month boundaries and on graceful shutdown. After an abrupt exit the replica reuses the last durable staging transaction. An unusable staging database can be rebuilt independently of the canonical replica.

Restore progress and completion report exact elapsed time, table-open time, row count and encoded payload bytes. They also report estimated time spent reading rows, decoding protobuf, checking stored identities and building the in-memory indexes. The phase estimates sample one row in 64 and include the sample count.

## Cancellation and memory ownership

Writer admission uses an OS lock on the stable `replica.lock` file, acquired before opening the database or cleaning staging files. The lock is released after the writer’s database and publication handles, or automatically on process exit. Readers retain consistent read transactions while the canonical database changes. The restartable staging database has a stable filename. The next opener cleans up orphaned Watch journals and disposable build files.

The replication worker owns cancellation once, covering page requests, retries, replay and reconnect backoff. Dropping a network future does not stop an already running blocking transaction. On session failure, recovery drains admitted storage jobs before starting another session; shutdown does the same before marking the replica stale. Tracking includes deferred destruction of abandoned snapshot builders, staging databases and prepared snapshots, including results already returned into async prefetch buffers. Builders receive their cleanup guard inside the creation job, before crossing any async wait. Their cleanup runs on storage workers rather than async threads. This prevents an old job from retaining a build lease or publishing after a new session starts. Transactions already admitted at cancellation finish atomically; cancellation does not interrupt their disk writes.

Decoded snapshot frames are written and dropped on the storage worker. The writer records a verified block only after its staged data is committed. Network errors preserve a buffered prefix long enough to commit the accepted frames. After a staging write failure, the next attempt reopens the private database and reuses its committed progress after verification. Journal writes use a separate database and worker, so a blocked snapshot writer does not stop intake or journaling. Replay reads the collected journal prefix in bounded batches and applies its changes in order.

Journal closure on abandonment is atomic and an admitted append keeps the build lease until its transaction finishes. The journal remains writable while live application catches up. The storage worker reads committed prefixes independently of the journal writer. It starts reclaiming transferred prefixes in bounded batches at half the journal byte budget, keeping delivery positions absolute. Once the reader reaches the committed end, handoff finishes the admitted append and releases the lease after retaining the final suffix. Recovery drains writes and deferred cleanup before reopening a build. If the process stops, the temporary journal is discarded and recovery uses the durable replica checkpoint. An expired upstream cursor still requires snapshot recovery.

## Timing logs

INFO logs report local and hub manifest durations, the number of reused rows and requested blocks, staging and download durations, and the time spent installing the repair. The active-books and archive catch-up messages show when each part becomes live. Snapshot retries log how many staged blocks and rows they kept. Each initial indexing worker reports rows, transactions, key preparation, index writes and commits. Progress includes remaining archive rows, retained journal bytes and the journal budget. WebSocket clients receive optional archive progress while order availability is tracked separately. Incremental repair reports write and commit times by phase. `scan_ms` counts the remaining elapsed time, including comparisons and read waits. Catch-up logs show the backlog and retained journal bytes until live application reaches the end of the journal.

When active books attach to Watch, Feed receives the exact catalog and its activity checkpoint. The initial journal prefix establishes the baseline. Subsequent Watch deliveries produce live activity while the canonical archive restores. The GUI opens All activity by default and can show it before delayed valuations are ready. Replay into the canonical database stays hidden from Feed, and promotion carries the visible activity checkpoint forward. During catch-up without an active projection, a batch that exceeds the activity observation budget schedules one reset and pauses activity capture through the replay. A checkpoint gap or replacement still establishes a fresh baseline.

The activity budget counts order transitions and collection changes. Timestamp-only quote refreshes and unrelated catalog metadata still update the replica without consuming activity capacity.

Gift Floor uses two rotating catalog and ranked-ask snapshots while active books are live, including during execution archive repair. One is serving and the other ages for 60 seconds. If a replacement is delayed, the eligible snapshot remains readable and the estimate is marked stale. Cold starts and dataset replacements establish a new observation epoch. Each capture shares immutable ask roots, so the memory footprint depends on the ask dataset and how much data changes between observations. Bounded readers and queued Feed jobs may finish on an already pinned observation after promotion.

Delayed strategies share one configured delay over catalog and asks. Execution strategies read the live replica, including its execution archive. The capture worker keeps two roots and checks their timestamps directly.

A pinned reader holds an immutable view. Compound reads reuse that pin. Pagination lease storage and pinned notification channels are allocated only when used. In a 10,000-operation release benchmark, a fresh pin used one allocation and 96 bytes per operation. Recreating the previous eager path used three allocations and 824 bytes. Repeated pins used zero allocations. The benchmark measures reader setup, excluding order queries and retained book data.

```sh
cargo test --release --locked -p market-replica --features profile-allocations pinned_read_allocation_benchmark -- --ignored --nocapture --test-threads=1
```

## Local replay benchmark

Run without a hub or credentials:

```sh
CARGO_INCREMENTAL=0 cargo test --release --locked -p market-replica bootstrap_ -- --ignored --nocapture --test-threads=1
```

`bootstrap_storage_benchmark` stages 10,000 active orders in 500-row chunks, journals 2,000 one-order deliveries, replays them, and finalizes the replica. `bootstrap_batching_benchmark` compares the previous clone-per-page loop with direct mutation at 500 and 4,000 rows per transaction. It uses 100,000 orders split equally between active orders and executions, validates persisted state, and reports three samples per mode. Timers exclude fixture construction; the whole-build comparisons now include durable finalization/publication in every mode. Phase timings separately identify staging work and final commit cost.

The staging-only measurements below predate independent journaling. Current isolated-journal and durable whole-build measurements are in [bootstrap transfer and storage](bootstrap-performance.md#bootstrap-isolation-follow-up-2026-11-29). Docker end-to-end gains depend on upstream latency, disk performance and concurrent load.

| Staging mode | Transactions | Median |
| --- | ---: | ---: |
| Previous per-page copy-on-write, 500 rows | 201 | 2.030 s |
| Unique staging roots, 500 rows | 201 | 1.385 s |
| Unique staging roots, 4,000 rows | 26 | 1.196 s |

The combined change reduced staging time by about 41% in this local macOS arm64 release run. The original 10,000-active-order fixture, keeping 500-row transactions in both runs, improved from 132 ms to 80 ms. In the mixed fixture, the remaining database row/index work took about 847–888 ms per optimized run, while database commit work took about 37–38 ms. Full bootstrap also includes download, journaling, finalization and publication; the production log's 333-second rebuild needs a deployed measurement after this change.

An additional allocation regression checks that applying an execution with a 2 MiB metadata payload to RAM does not duplicate that payload. Run it alone because allocation counters are process-wide:

```sh
cargo test -p market-replica --features profile-allocations execution_replay_allocation_regression -- --ignored --nocapture --test-threads=1
```

An allocation regression also loads 10,000 staged orders, injects a partially applied invalid batch, and verifies that aborting allocates less than 128 KiB instead of rebuilding all staged orders. A local optimized run allocated 3,113 bytes for that failure while releasing approximately 29 MB of staged indexes/payloads. Run it in isolation:

```sh
CARGO_INCREMENTAL=0 cargo test --release --locked -p market-replica --features profile-allocations failed_snapshot_batch_allocation_regression -- --ignored --nocapture --test-threads=1
```


## Remaining upstream improvements

Longer replay retention could avoid manifest comparisons after extended disconnects. If the manifest timings dominate a deployed repair, caching block digests would reduce the cost of scanning unchanged data.
