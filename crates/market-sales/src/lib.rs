//! Application-owned ClickHouse sales projection and bounded archive reads.
use anyhow::{Context, Result};
use clickhouse_native_rs::{
    Pool,
    types::{Complex, Options, Row},
};
use market_gifts::{
    Amount, BackdropId, CollectionId, CurrencyId, GiftId, GiftNumber, ModelId, OrderId, PatternId,
    VenueId,
};
use serde::Serialize;
mod archive;
mod schema;
pub use archive::{SalesArchive, recent};
pub use schema::ensure_sales;

const PARTITION_MS: i64 = 2_592_000_000;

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
