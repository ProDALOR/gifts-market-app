//! Application-owned ClickHouse sales projection and bounded archive reads.
use anyhow::{Context, Result};
use clickhouse_native_rs::{
    Pool,
    types::{Complex, Options, Query, Row},
};
use market_gifts::{
    Amount, BackdropId, CollectionId, CurrencyId, GiftId, GiftNumber, ModelId, OrderId, PatternId,
    VenueId,
};
use serde::Serialize;
mod archive;
pub use archive::SalesArchive;

const PROJECTION: &str = include_str!("projection.sql");

const DEFAULT_URL: &str = "tcp://clickhouse:9000";

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn connect(url: &str, user: &str, password: &str) -> Result<Pool> {
    anyhow::ensure!(!password.is_empty(), "missing ClickHouse password");
    let options = url
        .parse::<Options>()
        .context("expected native ClickHouse URL tcp://host:port")?
        .username(user)
        .password(password)
        .with_compression()
        .skip_verify(false)
        .send_retries(1)
        .connection_timeout(std::time::Duration::from_secs(3))
        .pool_min(4)
        .pool_max(8);
    Ok(Pool::new(options))
}

pub fn pool_from_env() -> Result<Option<Pool>> {
    let url = setting("MARKET_CLICKHOUSE_URL");
    let password = setting("MARKET_CLICKHOUSE_PASSWORD");
    if url.is_none() && password.is_none() {
        return Ok(None);
    }
    let user = setting("MARKET_CLICKHOUSE_USER");
    connect(
        url.as_deref().unwrap_or(DEFAULT_URL),
        user.as_deref().unwrap_or("igifts_owner"),
        &password.context("set MARKET_CLICKHOUSE_PASSWORD for sales")?,
    )
    .map(Some)
}

/// Returns the number of partitions checked. A completed projection needs
/// only metadata reads, even if the app restarts with an empty local volume.
pub fn ensure_sales(pool: &Pool) -> impl Future<Output = Result<usize>> + '_ {
    // Keep the native driver's large DDL futures off the calling task's stack.
    Box::pin(prepare_sales(pool))
}

async fn prepare_sales(pool: &Pool) -> Result<usize> {
    let mut client = pool.get_handle().await?;
    let source = client
        .query("SELECT uuid FROM system.tables WHERE database='hub' AND name='executions'")
        .fetch_all()
        .await?;
    anyhow::ensure!(
        source.row_count() == 1,
        "waiting for Hub to create hub.executions or grant SELECT"
    );
    let source: uuid::Uuid = source.get(0, 0)?;
    let marker = format!("igifts.sales.v1:{source}");
    let view = client
        .query("SELECT engine, comment FROM system.tables WHERE database='igifts' AND name='sales'")
        .fetch_all()
        .await?;
    if view.row_count() == 0 {
        client
            .execute("CREATE DATABASE IF NOT EXISTS igifts")
            .await?;
        // Attach first so even late arrivals into an already scanned partition
        // reach sales. The same immutable key handles overlap and retried inserts.
        client
            .execute(format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS igifts.sales
        ENGINE = ReplacingMergeTree(first_seen_version)
        PARTITION BY intDiv(executed_at_ms, 2592000000)
        ORDER BY (collection_id, currency_id, executed_at_ms, venue_id, order_id)
        DEFINER = CURRENT_USER SQL SECURITY DEFINER
        AS {PROJECTION}"
            ))
            .await
            .context("install igifts.sales")?;
    } else {
        anyhow::ensure!(
            view.get::<&str, _>(0, 0)? == "MaterializedView",
            "igifts.sales must be a materialized view"
        );
        let comment: &str = view.get(0, 1)?;
        if comment == marker {
            return Ok(0);
        }
        anyhow::ensure!(
            comment.is_empty() || comment.starts_with("igifts.sales.v1:"),
            "igifts.sales has a custom comment, reserve the view comment for backfill status"
        );
    }
    client
        .execute("SELECT first_seen_version, market_url FROM igifts.sales LIMIT 0")
        .await
        .context("legacy igifts.sales projection, follow the upgrade steps in README")?;

    let granted = client
        .query("CHECK GRANT ALTER MODIFY COMMENT ON igifts.sales")
        .fetch_all()
        .await?;
    anyhow::ensure!(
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
        client
            .execute(Query::new(&insert).param("part", partition))
            .await
            .with_context(|| format!("backfill sales partition {partition}"))?;
    }
    // The marker belongs to this view and this source table. Only a successful
    // final partition may mark it complete. The literal contains a typed UUID.
    client
        .execute(format!(
            "ALTER TABLE igifts.sales MODIFY COMMENT '{marker}'"
        ))
        .await
        .context("record completed sales backfill")?;
    Ok(partitions.row_count())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Sale {
    pub collection_id: CollectionId,
    pub currency_id: CurrencyId,
    pub executed_at_ms: i64,
    pub venue_id: VenueId,
    pub order_id: OrderId,
    pub observed_at_ms: i64,
    pub gift_id: Option<GiftId>,
    pub parent_order_id: Option<OrderId>,
    pub market_url: Option<String>,
    pub number: Option<GiftNumber>,
    pub model_id: Option<ModelId>,
    pub backdrop_id: Option<BackdropId>,
    pub pattern_id: Option<PatternId>,
    pub price: Amount,
    pub units: u32,
}

const SELECT_SALES: &str = "SELECT collection_id, currency_id, executed_at_ms, venue_id, order_id,
    observed_at_ms, gift_id, parent_order_id, market_url, number, model_id, backdrop_id, pattern_id,
    toString(s.price) AS price, units";

impl Sale {
    fn decode(row: Row<'_, Complex>) -> Result<Self> {
        Ok(Self {
            collection_id: CollectionId::new(row.get::<String, _>("collection_id")?)?,
            currency_id: CurrencyId::new(row.get::<String, _>("currency_id")?)?,
            executed_at_ms: row.get("executed_at_ms")?,
            venue_id: VenueId::new(row.get::<String, _>("venue_id")?)?,
            order_id: OrderId::new(row.get::<String, _>("order_id")?)?,
            observed_at_ms: row.get("observed_at_ms")?,
            gift_id: row
                .get::<Option<String>, _>("gift_id")?
                .map(GiftId::new)
                .transpose()?,
            parent_order_id: row
                .get::<Option<String>, _>("parent_order_id")?
                .map(OrderId::new)
                .transpose()?,
            market_url: row.get("market_url")?,
            number: row
                .get::<Option<u32>, _>("number")?
                .map(GiftNumber::new)
                .transpose()?,
            model_id: row
                .get::<Option<String>, _>("model_id")?
                .map(ModelId::new)
                .transpose()?,
            backdrop_id: row
                .get::<Option<String>, _>("backdrop_id")?
                .map(BackdropId::new)
                .transpose()?,
            pattern_id: row
                .get::<Option<String>, _>("pattern_id")?
                .map(PatternId::new)
                .transpose()?,
            price: Amount::new(row.get::<String, _>("price")?)?,
            units: row.get("units")?,
        })
    }
}

/// One deterministic page, including executions with incomplete trait data.
/// FINAL is required even before background merges have run.
pub async fn recent(
    pool: &Pool,
    collection: &CollectionId,
    currency: &CurrencyId,
) -> Result<Vec<Sale>> {
    let query = Query::new(format!(
        "{SELECT_SALES} FROM igifts.sales AS s FINAL
        WHERE collection_id = {{collection:String}} AND currency_id = {{currency:String}}
        ORDER BY executed_at_ms DESC, venue_id DESC, order_id DESC LIMIT 100"
    ))
    .param("collection", collection.as_str())
    .param("currency", currency.as_str());
    let block = pool.get_handle().await?.query(query).fetch_all().await?;
    block.rows().map(Sale::decode).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_native_endpoint_and_credentials() {
        assert!(connect(DEFAULT_URL, "reader", "").is_err());
        assert!(connect("http://clickhouse:8123", "reader", "test").is_err());
        assert!(connect(DEFAULT_URL, "reader", "test").is_ok());
        assert!(connect("tcp://db.example.org:9440?secure=true", "reader", "test").is_ok());
    }
}
