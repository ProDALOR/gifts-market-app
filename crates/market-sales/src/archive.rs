//! Publish the pool to history and valuation workers after setup completes.
use super::{SELECT_SALES, Sale};
use clickhouse_native_rs::{
    Pool,
    types::{Query, SqlType, Value as Param},
};
use market_hub_protocol::wire::{
    self as w, attribute_predicate::Predicate, attribute_value::Value,
};
use market_replica::{
    Sort,
    archive::{ArchiveQuery, Bound, ExecutionArchive},
};
use std::{sync::OnceLock, time::Duration};
use tokio_util::sync::CancellationToken;
use tonic::Status;

#[derive(Default)]
pub struct SalesArchive {
    pool: OnceLock<Pool>,
}

impl SalesArchive {
    /// Keep incomplete history out of valuations while live books are served.
    pub async fn initialize(&self, pool: Pool, stop: CancellationToken) {
        let mut retry = 1;
        loop {
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = super::ensure_sales(&pool) => result,
            };
            match result {
                Ok(partitions) => {
                    self.pool.get_or_init(|| pool);
                    tracing::info!(partitions, "sales archive ready");
                    return;
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), retry_seconds = retry, "sales setup failed; retrying");
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(retry)) => {}
                    }
                    retry = (2 * retry).min(60);
                }
            }
        }
    }

    async fn fetch(&self, q: ArchiveQuery<'_>) -> Result<Vec<w::Order>, Status> {
        let pool = self
            .pool
            .get()
            .ok_or_else(|| Status::unavailable("sales archive unavailable"))?;
        let query = statement(&q)?;
        let result: anyhow::Result<_> = async {
            let block = pool.get_handle().await?.query(query).fetch_all().await?;
            let mut rows = Vec::with_capacity(block.row_count());
            for row in block.rows() {
                rows.push(Sale::decode(row)?.into());
            }
            if !rows.is_empty() {
                let _ = q.fence.set(block.get(0, "watermark")?);
            }
            Ok(rows)
        }
        .await;
        result.map_err(|error| {
            tracing::warn!(%error, "sales archive query failed");
            Status::unavailable("sales archive temporarily unavailable")
        })
    }
}

impl ExecutionArchive for SalesArchive {
    fn read(
        &self,
        query: ArchiveQuery<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<w::Order>, Status> {
        // ReadExecutor enters the application's I/O runtime on its blocking workers.
        let clock = tokio::runtime::Handle::try_current()
            .map_err(|_| Status::unavailable("sales runtime unavailable"))?;
        clock.block_on(async {
            tokio::select! { biased;
                _ = cancel.cancelled() => Err(Status::cancelled("sales read cancelled")),
                result = tokio::time::timeout(Duration::from_secs(6), self.fetch(query)) =>
                    result.map_err(|_| Status::deadline_exceeded("sales archive timed out"))?,
            }
        })
    }
}

fn unsupported() -> Status {
    Status::invalid_argument("unsupported sales filter")
}

fn scalar(value: &w::AttributeValue) -> Result<Param, Status> {
    match &value.value {
        Some(Value::Integer(n)) => Ok((*n).into()),
        Some(Value::OptionId(id)) => Ok(id.as_str().into()),
        _ => Err(unsupported()),
    }
}

fn statement(q: &ArchiveQuery<'_>) -> Result<Query, Status> {
    let mut clauses = Vec::new();
    let mut args = Vec::new();
    let mut bind = |value: Param| {
        let name = format!("p{}", args.len());
        let token = format!("{{{name}:{}}}", SqlType::from(value.clone()));
        args.push((name, value));
        token
    };
    let mut predicate = |sql: &str, value: Param| {
        clauses.push(sql.replace('?', &bind(value)));
    };
    let scope = q.scope;
    if let Some(id) = &scope.item_type_id {
        predicate("collection_id = ?", id.as_str().into());
    } else if let Some(collections) = &scope.collection_attributes {
        predicate(
            "collection_id IN ?",
            collections.keys().cloned().collect::<Vec<_>>().into(),
        );
    } else {
        return Err(unsupported());
    }
    if let Some(currency) = &scope.currency_id {
        predicate("currency_id = ?", currency.as_str().into());
    }
    if let Some(venue) = &scope.venue_id {
        predicate("venue_id = ?", venue.as_str().into());
    }
    if let Some(period) = q.period {
        if let Some(from) = period.from_ms {
            predicate("executed_at_ms >= ?", from.into());
        }
        if let Some(until) = period.until_ms {
            predicate("executed_at_ms < ?", until.into());
        }
    }
    if let Some(price) = &scope.price {
        if let Some(min) = price.min {
            predicate("s.price >= toDecimal256(?, 28)", min.to_string().into());
        }
        if let Some(max) = price.max {
            predicate("s.price <= toDecimal256(?, 28)", max.to_string().into());
        }
    }
    for (key, attr) in &scope.attributes {
        let column = match key.as_str() {
            "tg.model" => "model_id",
            "tg.backdrop" => "backdrop_id",
            "tg.pattern" => "pattern_id",
            "tg.number" => "number",
            _ => return Err(unsupported()),
        };
        match attr.predicate.as_ref().ok_or_else(unsupported)? {
            Predicate::Eq(value) => predicate(&format!("{column} = ?"), scalar(value)?),
            Predicate::OneOf(values) => {
                let values = values
                    .values
                    .iter()
                    .map(scalar)
                    .collect::<Result<Vec<_>, _>>()?;
                let Some(first) = values.first() else {
                    return Err(unsupported());
                };
                let ty = SqlType::from(first.clone());
                predicate(
                    &format!("{column} IN ?"),
                    Param::Array(ty.into(), values.into()),
                );
            }
            Predicate::Range(range) if column == "number" => {
                if let Some(min) = &range.min {
                    predicate("number >= ?", scalar(min)?);
                }
                if let Some(max) = &range.max {
                    predicate("number <= ?", scalar(max)?);
                }
            }
            _ => return Err(unsupported()),
        }
    }
    if let Some(fence) = q.fence.get() {
        predicate("first_seen_version >= ?", (*fence).into());
    }
    // Missing numbers have Decimal::MAX rank, just like the active book index.
    let rank = match q.sort {
        Sort::NumberAsc | Sort::NumberDesc => {
            Some("ifNull(toDecimal256(number,28),toDecimal256('79228162514264337593543950335',28))")
        }
        Sort::PriceAsc | Sort::PriceDesc => Some("s.price"),
        Sort::Identity | Sort::TimeAsc | Sort::TimeDesc => None,
    };
    let key = match rank {
        Some(expr) => format!("({expr}, executed_at_ms, venue_id, order_id)"),
        None => "(executed_at_ms, venue_id, order_id)".to_owned(),
    };
    let descending = q.sort.descending();
    let mut boundary = |point: &Bound<'_>, start: bool| {
        let sign = if start != descending { ">" } else { "<" };
        let eq = if point.inclusive { "=" } else { "" };
        let first = if rank.is_some() {
            format!(
                "toDecimal256({}, 28), ",
                bind(point.rank.to_string().into())
            )
        } else {
            String::new()
        };
        clauses.push(format!(
            "{key} {sign}{eq} ({first}{}, {}, {})",
            bind(point.executed_at_ms.into()),
            bind(point.venue_id.into()),
            bind(point.order_id.into())
        ));
    };
    if let Some(start) = &q.start {
        boundary(start, true);
    }
    if let Some(end) = &q.end {
        boundary(end, false);
    }
    let direction = if descending { "DESC" } else { "ASC" };
    let sql = format!(
        "{SELECT_SALES}, bitNot(toUInt64(toUnixTimestamp64Micro(now64(6)))) AS watermark
        FROM igifts.sales AS s FINAL WHERE {} ORDER BY {key} {direction} LIMIT {}
        SETTINGS max_threads=2, max_execution_time=5, max_memory_usage=268435456, max_result_bytes=8388608",
        clauses.join(" AND "), q.limit
    );
    Ok(args
        .into_iter()
        .fold(Query::new(sql), |query, (key, value)| {
            query.param(key, value)
        }))
}

impl From<Sale> for w::Order {
    fn from(sale: Sale) -> Self {
        let mut attributes = std::collections::BTreeMap::new();
        for (key, value) in [
            ("tg.model", sale.model_id.map(|v| Value::OptionId(v.into()))),
            (
                "tg.backdrop",
                sale.backdrop_id.map(|v| Value::OptionId(v.into())),
            ),
            (
                "tg.pattern",
                sale.pattern_id.map(|v| Value::OptionId(v.into())),
            ),
            (
                "tg.number",
                sale.number.map(|v| Value::Integer(v.get().into())),
            ),
        ] {
            if let Some(value) = value {
                attributes.insert(
                    key.to_owned(),
                    w::AttributePredicate {
                        predicate: Some(Predicate::Eq(w::AttributeValue { value: Some(value) })),
                    },
                );
            }
        }
        Self {
            id: sale.order_id.into(),
            book: Some(w::BookKey {
                item_type_id: sale.collection_id.into(),
                venue_id: sale.venue_id.into(),
                currency_id: sale.currency_id.into(),
            }),
            observed_at_ms: sale.observed_at_ms,
            executed_at_ms: Some(sale.executed_at_ms),
            item_id: sale.gift_id.map(Into::into),
            parent_order_id: sale.parent_order_id.map(Into::into),
            price: sale.price.into(),
            quantity: sale.units.to_string(),
            mode: w::OrderMode::Executed as i32,
            attributes,
            meta: sale
                .market_url
                .into_iter()
                .map(|url| ("market_url".to_owned(), url))
                .collect(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_interrupts_setup_before_the_server_responds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool = super::super::connect(
            &format!("tcp://{}", listener.local_addr().unwrap()),
            "user",
            "test",
        )
        .unwrap();
        let archive = SalesArchive::default();
        let stop = CancellationToken::new();
        let setup = archive.initialize(pool, stop.clone());
        tokio::pin!(setup);
        tokio::time::timeout(Duration::from_secs(2), async {
            let socket = tokio::select! {
                _ = &mut setup => panic!("setup completed before handshake"),
                incoming = listener.accept() => incoming.unwrap(),
            };
            stop.cancel();
            setup.await;
            drop(socket);
        })
        .await
        .unwrap();
        assert!(archive.pool.get().is_none());
    }
}
