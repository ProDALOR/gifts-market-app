# Replica bootstrap and recovery

A saved replica restores its local state and resumes Watch from its durable checkpoint. A fresh replica, an expired cursor or a changed hub generation starts block sync. Readers can keep using the previous consistent view during repair.

## Block sync

1. `OpenSnapshot` pins catalog, current orders and the logical execution archive at one Watch checkpoint. The replica starts Watch at that cursor before verifying any blocks. Watch intake and its disk journal run independently of snapshot reads and repair writes.
2. `GetSnapshotManifest` streams versioned SHA-256 fingerprints, row counts and encoded byte counts in frames of up to 512 KiB. Catalog and current books are sent before the execution archive. Both stores persist execution-day digests and seek past days whose generation still matches. Execution inserts and repair changes invalidate the affected days in the same transaction. The hub hashes pending executions into their day instead of reusing a durable digest. The first scan warms the cache on existing databases. A pinned scan can save a digest only while its generation still matches the current day.
3. `ReadSnapshotBlocks` fetches changed catalog and active books first. A repair verifies their staged hashes, then compares rows by storage identity and payload. Identical rows keep their indexes. When archive blocks also need repair, the journal catches the verified catalog and books up to its committed end. Asks and bids become live together, and subsequent journal writes update both sides atomically. A matching manifest advances the checkpoint directly and keeps the existing state and indexes.
4. Changed execution blocks then stream over the history channel. A transient failure in either lane requests unfinished blocks from the pinned view. In the first unfinished block, the hub validates the last accepted row and seeks strictly after it. Staging groups frames into batches of up to 4,000 rows or 4 MiB. History reports delayed when saved data is available, otherwise unavailable until archive recovery completes. History readers can see saved executions and new Watch sales from a bounded tail. Activity feed and delayed valuation snapshots wait for a complete view.
5. A persistent rollback savepoint protects both the early current-row writes and the archive repair. Old execution identities are removed before inserting replacements so an execution can move between days. The final transaction commits the verified execution hashes and pinned checkpoint together, then clears the rollback marker. The normal persistence path catches the complete view up to the same journal position as the live books before the reader switches to it. Activity consumers receive one reset at that boundary. Pinned readers keep their selected view.

If recovery is interrupted before the final transaction, the saved checkpoint and its rows are restored together. A failed attempt withdraws the partial view and reports delayed availability while recovery retries. An archive failure can reuse the local manifest when the saved view has not changed.

The paged bootstrap fallback and history-specific export have been retired. Upgrade the hub and app together. The hub's ordinary `Read` API remains available for market queries. Existing replica files can be reused.

In a local release benchmark with 120,000 saved executions, the replica built its cold manifest in 31.7 ms and rebuilt it in 0.24 ms using cached day hashes. One late sale changed one day. The repair fetched 1,001 rows and kept the indexes for the 1,000 unchanged executions in that day. Staging, verification and installation took 47.1 ms combined. These timings exclude network transfer and the hub manifest scan.

To repeat the benchmark:

```sh
cargo test --release --locked -p market-replica history_repair_comparison -- --ignored --nocapture --test-threads=1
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

The canonical `replica.redb` is authoritative. Startup validates source identity, rolls back an interrupted repair when its savepoint marker is present, then restores state, history and the durable checkpoint from one transaction. The final repair commit removes the marker and publishes the new checkpoint atomically. Temporary staging and journal files left by a stopped process are discarded.

Restore progress and completion report exact elapsed time, table-open time, row count and encoded payload bytes. They also report estimated time spent reading rows, decoding protobuf, checking stored identities and building the in-memory indexes. The phase estimates sample one row in 64 and include the sample count.

## Cancellation and memory ownership

Writer admission uses an OS lock on the stable `replica.lock` file, acquired before opening the database or cleaning staging files. The lock is released after the writer’s database and publication handles, or automatically on process exit. Readers retain consistent read transactions while the canonical database changes. Temporary staging and journal databases use unique names, and the next opener cleans up files left by a crash.

The replication worker owns cancellation once, covering page requests, retries, replay and reconnect backoff. Dropping a network future does not stop an already running blocking transaction. On session failure, recovery drains admitted storage jobs before starting another session; shutdown does the same before marking the replica stale. Tracking includes deferred destruction of abandoned snapshot builders, staging databases and prepared snapshots, including results already returned into async prefetch buffers. Builders receive their cleanup guard inside the creation job, before crossing any async wait. Their cleanup runs on storage workers rather than async threads. This prevents an old job from retaining a build lease or publishing after a new session starts. Transactions already admitted at cancellation finish atomically; cancellation does not interrupt their disk writes.

Page-to-change conversion and decoded payload destruction run inside the storage worker, once per batch. The staging timer includes payload destruction. Prefetch retains its buffered prefix and continuation across awaits, so cancelling a fetch cannot lose completed pages or turn a retry into false EOF. Journal writes use a separate database and worker, so a blocked snapshot writer does not stop intake or journaling. The committed journal position advances only after a successful write. Replay borrows each decoded batch's changes for its state and storage passes instead of allocating another flattened vector, and stops at the collected journal position without an extra empty read. Execution payloads are not cloned into the in-memory state: only their active-order identities need removal, while the original payload is indexed in storage. Active entities still need owned data in immutable published views. Unpublished staging roots are mutated directly instead of being cloned for every transaction. Any failed batch or interrupted mutation makes the builder unpublishable; it must be discarded before another build begins. Production already restarts failed builds, so there is no full RAM rebuild from staging storage just to discard it. These paths preserve the old canonical database and the exclusive build lease. Live updates retain their persistent transactional clones for rollback.

Journal closure on abandonment is atomic and an admitted append keeps the build lease until its transaction finishes. The journal remains writable while live application catches up. Its reader reclaims transferred prefixes in bounded batches, keeping delivery positions absolute. Once the reader reaches the committed end, handoff finishes the admitted append and releases the lease after retaining the final suffix. Recovery drains writes and deferred cleanup before reopening a build. During recovery, transient Watch failures retry up to three times from the last frame accepted by the still-running intake queue. If the process stops, the temporary journal is discarded and recovery uses the durable replica checkpoint. An expired upstream cursor still requires snapshot recovery.

## Timing logs

INFO logs report local and hub manifest durations, the number of reused rows and requested blocks, staging and download durations, and the time spent installing the repair. The active-books and archive catch-up messages show when each part becomes live. Download and staging overlap. Catch-up logs show the backlog and retained journal bytes until live application reaches the end of the journal.

A published repair establishes an activity baseline. During journal catch-up, a batch that exceeds the activity observation budget schedules one reset and stops further activity capture for that replay. Market state, persistence and revision notifications continue through the backlog. The reset establishes a new activity baseline after the final replayed delivery and before the first live delivery. If the connection fails first, the next session reconciles publication before emitting the deferred reset. Small replay batches continue to produce activities while the feed can keep up.

The activity budget counts order transitions and collection changes. Timestamp-only quote refreshes and unrelated catalog metadata still update the replica without consuming activity capacity.

For large update bursts, delayed snapshots charge retained versions across sample boundaries. The comparison runs outside the read and retention locks and skips shared subtrees. The count, age and byte limits still apply, and delayed valuations use observations at or before their cutoff.

The valuation registry sets the protected delay to the longest registered observation delay, currently 60 seconds. Gift floor uses catalog and ranked ask snapshots. Asks and bids use separate persistent partition indexes, so these captures share the ask index without retaining bid rows or the global order identity index. These captures proceed while active books are live during execution archive repair, and keep their original observation times through promotion. They leave execution rows and archive read transactions with the live replica. A delayed execution strategy can request complete snapshots.

If ordinary eviction would remove the last eligible capture, the history worker drops intermediate captures and estimates retention directly between the remaining roots. It keeps an ageing successor when it fits, so the reference can rotate before it expires. When every eligible capture exceeds the limits, it preserves the oldest younger capture that fits and lets it mature. The same estimated 1 GiB budget and five-minute expiry apply. Cold starts and dataset replacements establish a fresh history.

When the worker loses delayed coverage, it logs whether captures expired or were removed by the retention limits, whether capture was live, and the time until the oldest remaining capture reaches the configured delay.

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
