# Replica bootstrap and recovery

## Market app

The app uses a separate `active/replica.redb` under its data directory. Bootstrap and repair request only catalog and active books. The Watch journal covers concurrent changes up to handoff. Live executions reach Feed and a short in-memory tail, then only the corresponding active removal and checkpoint reach local storage. A ClickHouse outage cannot hold up publication. See [sales setup and upgrades](../README.md#clickhouse-sales) for the shared archive.

The live Watch connection has its own 4 MiB HTTP/2 stream and connection windows. A bounded reader keeps receiving while storage is busy. Both normal operation and bootstrap retry transient stream failures up to three times from the last delivery accepted into the ordered queue. The queue holds up to 1,024 deliveries or 16 MiB of encoded data, plus one in-flight delivery. If the worker exits, the next session resumes from the durable checkpoint after accepted writes drain.

A Watch rejection with `reset_reason="retention"` means the Hub no longer has the needed commits. The app must compare blocks again to avoid missing updates. Check the Hub's `reader_revision`, `retained_floor` and `current_revision` alongside the app's `queue_peak_bytes`. The Hub evicts commits when either `MARKET_MAX_LOG_BYTES` or `MARKET_MAX_LOG_BATCHES` is exceeded. Size both for peak traffic and the longest expected pause, allowing for the extra Hub memory. A Hub restart also invalidates its previous cursors.

When the local manifest cache misses, the app walks the pinned catalog and ordered in-memory books after persistence drains. During repair, it compares stored bytes against verified staged rows in identity order. The existing location index identifies replaced books without reconstructing each order. Only changed rows are written under the rollback savepoint.

## Block sync

1. Open a pinned Hub snapshot and start Watch at its cursor. The snapshot connection also streams the manifest. Watch uses a separate connection.
2. Compare the catalog and active books to the local manifest. Ignore execution-day descriptors. A matching dataset needs only a durable checkpoint update.
3. Download changed blocks into a temporary database. Verify their ordering, counts and digests against the pinned manifest. On a transient failure, resume after the last accepted row. Staged prefixes can be reused only for matching descriptors.
4. On an empty replica on Unix, commit the checkpoint in the verified staging file, rename it over the empty database and sync the parent directory. For an existing replica, apply changes under a persistent rollback savepoint. Commit the new checkpoint and release the savepoint together.
5. Publish the active view and catalog baseline for Feed. Replay the temporary Watch journal in order, then continue on the same buffered stream. The journal can contain complete Watch events including sales. It is discarded after handoff. Exceeding its 1 GiB budget requires another checkpoint.

## Live publication

The worker drains ready Watch frames in order, up to 64 deliveries or 1 MiB per group. A duplicate acknowledgement at the published cursor requires no write. A new cursor with no changes updates only metadata.

A sale closes the corresponding active order and reaches Feed immediately. The reader retains at most 2,048 sales and 4 MiB of encoded order data per view. Retries of a retained execution must have the same contents apart from the observation timestamp. Reads merge these sales with ClickHouse results, deduplicate overlapping rows and pin the archive watermark for pagination. A ClickHouse error propagates to the historical read. The live buffer alone cannot establish a complete result.

The dedicated writer commits active changes and their cursor in one transaction. Live publication can precede durable storage. A failed publication can reuse its prepared view. An uncertain commit requires reconciliation with the database before resuming Watch. Reconnect and graceful shutdown drain pending writes.

## Restart recovery

The writer locks `replica.lock` before opening the database. Startup validates the source and required tables, restores any interrupted repair savepoint and rebuilds the active indexes. Watch resumes from the committed cursor. A rejected cursor starts block sync again. Neither path reconstructs a local sales archive.

The in-memory sales buffer is empty after restart. Sales already in ClickHouse remain available. If Hub export is behind, a sale may be missing until export catches up. A new active snapshot cannot reconstruct missing sales. Keep the Hub export and the ClickHouse projection operational.

## Diagnostics

Use the restore, manifest, staged row, repair and Watch backlog logs to identify slow phases. The Hub and app have independent storage lifecycles. See [bootstrap performance](bootstrap-performance.md) and [startup benchmarks](startup-benchmark.md).
