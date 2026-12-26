//! Install the sales projection before reconciling any missed Hub executions.
use super::PARTITION_MS;
use anyhow::{Context, Result, ensure};
use clickhouse_native_rs::{ClientHandle, Pool, types::Query};
use uuid::Uuid;

const PROJECTION: &str = include_str!("projection.sql");
const SORT_KEY: &str = "collection_id, currency_id, executed_at_ms, venue_id, order_id";
const MARKER: &str = "igifts.sales.v2:";

struct Schema {
    source: Uuid,
    table: Option<Uuid>,
    view: Option<Uuid>,
    comment: String,
}

impl Schema {
    fn marker(&self) -> Result<String> {
        let table = self.table.context("missing igifts.sales")?;
        let view = self.view.context("missing igifts.sales_mv")?;
        Ok(format!("{MARKER}{}:{table}:{view}", self.source))
    }
}

// One metadata round trip on a warm start. Older ClickHouse versions have
// no target_table column, so check the canonical TO clause and source dependency.
async fn inspect(client: &mut ClientHandle) -> Result<Schema> {
    let objects = client.query(
        "SELECT name, uuid, engine, comment, engine_full, sorting_key, partition_key,
            has(arrayZip(dependencies_database, dependencies_table), ('igifts','sales_mv')) AS feeds_view,
            position(replaceAll(create_table_query, '`', ''), ' TO igifts.sales ') > 0 AS targets_sales
         FROM system.tables
         WHERE (database, name) IN (('hub','executions'), ('igifts','sales'), ('igifts','sales_mv'))"
    ).fetch_all().await?;
    let (mut source, mut table, mut view) = (None, None, None);
    let mut feeds_view = false;
    let mut comment = String::new();
    for row in objects.rows() {
        let id: Uuid = row.get("uuid")?;
        let engine: &str = row.get("engine")?;
        match row.get::<&str, _>("name")? {
            "executions" => {
                source = Some(id);
                feeds_view = row.get::<u8, _>("feeds_view")? != 0;
            }
            "sales" => {
                ensure!(
                    engine != "MaterializedView",
                    "igifts.sales is the old materialized view. Follow the one-time sales upgrade in README before restarting"
                );
                ensure!(
                    engine == "ReplacingMergeTree"
                        && row
                            .get::<&str, _>("engine_full")?
                            .starts_with("ReplacingMergeTree(first_seen_version)")
                        && row.get::<&str, _>("sorting_key")? == SORT_KEY
                        && row.get::<&str, _>("partition_key")?
                            == format!("intDiv(executed_at_ms, {PARTITION_MS})"),
                    "incompatible igifts.sales engine, version or keys"
                );
                table = Some(id);
                comment = row.get("comment")?;
                ensure!(
                    comment.is_empty() || comment.starts_with(MARKER),
                    "igifts.sales has a custom comment, reserve the table comment for backfill status"
                );
            }
            "sales_mv" => {
                ensure!(
                    engine == "MaterializedView" && row.get::<u8, _>("targets_sales")? != 0,
                    "expected a materialized view TO igifts.sales. Check igifts.sales_mv and its SHOW COLUMNS grant"
                );
                view = Some(id);
            }
            _ => unreachable!(),
        }
    }
    let source = source.context("waiting for Hub to create hub.executions or grant SELECT")?;
    ensure!(
        view.is_none() || feeds_view,
        "igifts.sales_mv must read from hub.executions"
    );
    Ok(Schema {
        source,
        table,
        view,
        comment,
    })
}

/// Returns the number of partitions checked. A completed projection needs
/// only metadata reads, even if the app restarts with an empty local volume.
pub fn ensure_sales(pool: &Pool) -> impl Future<Output = Result<usize>> + '_ {
    // Keep the native driver's large DDL futures off the calling task's stack.
    Box::pin(prepare_sales(pool))
}

async fn prepare_sales(pool: &Pool) -> Result<usize> {
    let mut client = pool.get_handle().await?;
    let mut schema = inspect(&mut client).await?;
    if schema.table.is_none() || schema.view.is_none() {
        if schema.table.is_none() {
            client
                .execute("CREATE DATABASE IF NOT EXISTS igifts")
                .await?;
            // Infer the physical columns from the same SELECT used for inserts.
            // EMPTY avoids reading history until the live view is attached.
            client
                .execute(format!(
                    "CREATE TABLE IF NOT EXISTS igifts.sales
                 ENGINE = ReplacingMergeTree(first_seen_version)
                 PARTITION BY intDiv(executed_at_ms, {PARTITION_MS})
                 ORDER BY ({SORT_KEY})
                 EMPTY AS {PROJECTION}"
                ))
                .await
                .context("create igifts.sales")?;
        }
        if schema.view.is_none() {
            client
                .execute(format!(
                    "CREATE MATERIALIZED VIEW IF NOT EXISTS igifts.sales_mv
                 TO igifts.sales DEFINER = CURRENT_USER SQL SECURITY DEFINER
                 AS {PROJECTION}"
                ))
                .await
                .context("attach igifts.sales_mv")?;
        }
        schema = inspect(&mut client).await?;
    }
    let marker = schema.marker()?;
    if schema.comment == marker {
        return Ok(0);
    }
    let count = backfill(&mut client).await?;
    // A view recreated mid-backfill may have missed writes to an earlier partition.
    ensure!(
        inspect(&mut client).await?.marker()? == marker,
        "sales schema changed during backfill"
    );
    client
        .execute(format!(
            "ALTER TABLE igifts.sales MODIFY COMMENT '{marker}'"
        ))
        .await
        .context("record completed sales backfill")?;
    Ok(count)
}

async fn backfill(client: &mut ClientHandle) -> Result<usize> {
    let granted = client
        .query("CHECK GRANT ALTER MODIFY COMMENT ON igifts.sales")
        .fetch_all()
        .await?;
    ensure!(
        granted.get::<u8, _>(0, 0)? == 1,
        "grant ALTER MODIFY COMMENT ON igifts.sales to record backfill completion"
    );

    let partitions = client
        .query(
            "SELECT DISTINCT _partition_id FROM hub.executions
        ORDER BY toInt64(_partition_id) DESC
        SETTINGS max_threads=2, max_memory_usage=536870912",
        )
        .fetch_all()
        .await?;
    // Leave room under the 512 MiB cap for FINAL, the existing key set and
    // sorting each output block while the source maps are still in memory.
    let insert = format!(
        "INSERT INTO igifts.sales {PROJECTION}
        AND _partition_id = {{part:String}}
        AND (venue_id, order_id) NOT IN (
            SELECT venue_id, order_id FROM igifts.sales WHERE _partition_id = {{part:String}}
        ) SETTINGS final=1, max_memory_usage=536870912,
            max_threads=1, max_final_threads=1, max_insert_threads=1,
            max_block_size=8192,
            min_insert_block_size_rows=65536, min_insert_block_size_bytes=16777216"
    );
    for row in partitions.rows() {
        let partition: &str = row.get(0)?;
        tracing::info!(partition, "backfilling sales");
        // Keep the nested native INSERT future off the runtime worker stack.
        Box::pin(client.execute(Query::new(&insert).param("part", partition)))
            .await
            .with_context(|| format!("backfill sales partition {partition}"))?;
    }
    Ok(partitions.row_count())
}
