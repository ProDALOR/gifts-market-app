use anyhow::Result;
use clickhouse_native_rs::{
    Pool,
    types::{Options, Query},
};
use market_gifts::{CollectionId, CurrencyId};
use market_hub_protocol::wire as w;
use market_replica::{
    Sort,
    archive::{ArchiveQuery, ArchiveSnapshot, Bound, ExecutionArchive, Scope},
};
use market_sales::{SalesArchive, ensure_sales, recent};
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

/// Use a disposable server with the Hub schema installed. Only remove objects created by this test.
#[tokio::test]
#[ignore = "requires a fresh CLICKHOUSE_TEST_URL with hub.executions"]
async fn backfill_and_live_rows_have_the_same_shape_and_identity() -> Result<()> {
    // This scenario holds several native queries and worker futures.
    Box::pin(sales_scenario()).await
}

async fn sales_scenario() -> Result<()> {
    let pool = Pool::new(
        std::env::var("CLICKHOUSE_TEST_URL")?
            .parse::<Options>()?
            .with_compression()
            .with_setting("insert_deduplicate", false, true),
    );
    let mut client = pool.get_handle().await?;
    assert_eq!(
        client
            .query("SELECT count() FROM system.tables WHERE database='igifts'")
            .fetch_all()
            .await?
            .get::<u64, _>(0, 0)?,
        0,
        "use a fresh test server"
    );
    assert_eq!(
        client
            .query("SELECT count() FROM hub.executions")
            .fetch_all()
            .await?
            .get::<u64, _>(0, 0)?,
        0,
        "the test requires an empty, disposable Hub table"
    );
    let insert = |venue: &str, order: &str, collection: &str, timestamp: i64, number: i64| {
        Query::new("INSERT INTO hub.executions
            (venue_id, order_id, item_type_id, currency_id, executed_at_ms, observed_at_ms, price, quantity, options, integers)
            SELECT {venue:String}, {order:String}, {collection:String}, 'GRAM', {ts:Int64}, {ts:Int64}+1, toDecimal256('10.000000000000000000000000001', 28), 1,
                map('tg.model', 'red', 'tg.pattern', 'sun'), map('tg.number', {number:Int64})")
            .param("venue",venue).param("order",order).param("collection",collection).param("ts",timestamp).param("number",number)
    };
    let collection = CollectionId::from("tg.gift.777");
    let currency = CurrencyId::from("GRAM");
    for _ in 0..2 {
        client
            .execute(insert("one", "same", &collection, 8000000000, 123))
            .await?;
    }
    client
        .execute(insert("two", "same", &collection, 1, -1))
        .await?;
    client
        .execute(insert("one", "other", "other.asset", 1, 123))
        .await?;
    client.execute("INSERT INTO hub.executions
        (venue_id, order_id, item_type_id, currency_id, executed_at_ms, observed_at_ms, price, quantity)
        VALUES ('one', 'fraction', 'tg.gift.777', 'GRAM', 1, 1, 2, 0.25)").await?;
    assert_eq!(ensure_sales(&pool).await?, 2);
    Box::pin(verify_layout(&pool)).await?;
    let archive = Arc::new(SalesArchive::default());
    archive
        .initialize(pool.clone(), CancellationToken::new())
        .await;
    let sales = recent(&pool, &collection, &currency).await?;
    assert_eq!(sales.len(), 2);
    assert_eq!(sales[0].number.unwrap().get(), 123);
    assert_eq!(sales[0].model_id.as_deref(), Some("red"));
    assert_eq!(sales[0].pattern_id.as_deref(), Some("sun"));
    assert_eq!(sales[0].price.as_str(), "10.000000000000000000000000001");
    assert!(sales[0].backdrop_id.is_none());
    assert!(sales[1].number.is_none());
    type Fence = Arc<OnceCell<ArchiveSnapshot>>;
    let fence = Fence::default();
    let page = |sort: Sort, after: Option<w::Order>, fence: Fence, limit| {
        let archive = archive.clone();
        tokio::task::spawn_blocking(move || {
            let attr = w::AttributePredicate {
                predicate: Some(w::attribute_predicate::Predicate::OneOf(
                    w::AttributeValues {
                        values: ["red", "blue"]
                            .map(|id| w::AttributeValue {
                                value: Some(w::attribute_value::Value::OptionId(id.into())),
                            })
                            .to_vec(),
                    },
                )),
            };
            let scope = Scope::try_from(w::Scope {
                item_type_id: Some("tg.gift.777".into()),
                currency_id: Some("GRAM".into()),
                attributes: [("tg.model".into(), attr)].into(),
                price: Some(w::PriceRange {
                    min: Some("10.000000000000000000000000001".into()),
                    max: Some("11".into()),
                }),
                modes: vec![w::OrderMode::Executed as i32],
                ..Default::default()
            })
            .unwrap();
            archive.read(
                ArchiveQuery {
                    scope: &scope,
                    period: Some(&w::Period {
                        from_ms: Some(1),
                        until_ms: Some(25_920_000_000),
                    }),
                    sort,
                    limit,
                    start: after.as_ref().map(|row| Bound {
                        rank: sort.rank(row, true).unwrap(),
                        executed_at_ms: row.executed_at_ms.unwrap(),
                        venue_id: &row.book.as_ref().unwrap().venue_id,
                        order_id: &row.id,
                        inclusive: false,
                    }),
                    end: None,
                    fence: &fence,
                },
                &CancellationToken::new(),
            )
        })
    };
    let original = page(Sort::TimeDesc, None, fence.clone(), 5).await??;
    assert_eq!(original.len(), 2);
    // A retained page can still have live Watch rows when the archive is empty.
    let empty = Fence::default();
    let exhausted = page(Sort::TimeDesc, original.last().cloned(), empty.clone(), 5);
    assert!(exhausted.await??.is_empty());
    assert_eq!(empty.get().unwrap().partitions, [0, 3]);
    for _ in 0..2 {
        client
            .execute(insert("one", "late", &collection, 2, 4294967296))
            .await?;
    }
    let live = recent(&pool, &collection, &currency).await?;
    assert_eq!(page(Sort::TimeDesc, None, empty, 5).await??, original);
    assert_eq!(
        page(Sort::TimeDesc, None, fence.clone(), 5).await??,
        original
    );
    for sort in [
        Sort::TimeDesc,
        Sort::TimeAsc,
        Sort::PriceAsc,
        Sort::PriceDesc,
        Sort::NumberAsc,
        Sort::NumberDesc,
    ] {
        let fence = Fence::default();
        let rows = page(sort, None, fence.clone(), 5).await??;
        assert_eq!(rows.len(), 3);
        let times: Vec<_> = rows.iter().map(|r| r.executed_at_ms.unwrap()).collect();
        let mut expected = match sort {
            Sort::NumberAsc | Sort::NumberDesc => [8000000000, 1, 2],
            _ => [1, 2, 8000000000],
        };
        if sort.descending() {
            expected.reverse();
        }
        assert_eq!(times, expected, "{sort:?}");
        assert_eq!(page(sort, None, fence.clone(), 1).await??, rows[..1]);
        assert_eq!(
            page(sort, Some(rows[0].clone()), fence, 2).await??,
            rows[1..]
        );
    }
    assert_eq!(live.len(), 3);
    verify_workers(archive.clone()).await?;
    assert_eq!(live[1].order_id.as_str(), "late");
    assert!(live[1].number.is_none());
    assert_eq!(
        ensure_sales(&pool).await?,
        0,
        "warm startup skips all partitions"
    );
    // Simulate a shutdown after filling partitions but before marking completion.
    client
        .execute("ALTER TABLE igifts.sales MODIFY COMMENT ''")
        .await?;
    assert_eq!(ensure_sales(&pool).await?, 2);
    assert_eq!(ensure_sales(&pool).await?, 0);
    assert_eq!(recent(&pool, &collection, &currency).await?, live);
    assert!(
        recent(&pool, &CollectionId::from("other.asset"), &currency)
            .await?
            .is_empty()
    );
    // Fill more than one batch. Prices and gift numbers interleave across
    // partitions and include ties, missing numbers and a late new partition.
    client.execute("INSERT INTO hub.executions
        (venue_id, order_id, item_type_id, currency_id, executed_at_ms, observed_at_ms, price, quantity, options, integers)
        SELECT 'one', concat('extra-',toString(number)), 'tg.gift.777', 'GRAM',
            (number+4)*2592000000, (number+4)*2592000000+1,
            toDecimal256(concat('10.', toString(number%3), '00000000000000000000000001'),28),
            1, map('tg.model','red'), map('tg.number',toInt64(123 - number%2))
        FROM numbers(6)").await?;
    assert_eq!(page(Sort::PriceDesc, None, fence, 12).await??.len(), 2);
    let shared = Fence::default();
    let (first, second) = tokio::join!(
        page(Sort::TimeAsc, None, shared.clone(), 20),
        page(Sort::TimeDesc, None, shared.clone(), 20)
    );
    let all = first??;
    assert_eq!(all.len(), 9);
    assert!(all.iter().eq(second??.iter().rev()));
    assert_eq!(shared.get().unwrap().partitions.len(), 8);
    for sort in [
        Sort::PriceAsc,
        Sort::PriceDesc,
        Sort::NumberAsc,
        Sort::NumberDesc,
    ] {
        let mut expected = all.clone();
        expected.sort_by_key(|row| sort.rank(row, true).unwrap());
        if sort.descending() {
            expected.reverse();
        }
        let mut seen = Vec::new();
        for _ in 0..5 {
            let chunk = page(sort, seen.last().cloned(), shared.clone(), 2).await??;
            seen.extend(chunk);
        }
        assert_eq!(seen, expected, "{sort:?}");
    }
    tokio::spawn(async move { verify_repair(&pool, &collection, &currency).await }).await?
}

async fn verify_layout(pool: &Pool) -> Result<()> {
    let rows = pool
        .get_handle()
        .await?
        .query("SELECT name, engine FROM system.tables WHERE database='igifts' ORDER BY name")
        .fetch_all()
        .await?;
    assert_eq!(rows.row_count(), 2, "no hidden storage table");
    assert_eq!(rows.get::<&str, _>(0, "name")?, "sales");
    assert_eq!(rows.get::<&str, _>(0, "engine")?, "ReplacingMergeTree");
    assert_eq!(rows.get::<&str, _>(1, "name")?, "sales_mv");
    assert_eq!(rows.get::<&str, _>(1, "engine")?, "MaterializedView");
    Ok(())
}

async fn verify_repair(
    pool: &Pool,
    collection: &CollectionId,
    currency: &CurrencyId,
) -> Result<()> {
    let mut client = pool.get_handle().await?;
    let before = recent(pool, collection, currency).await?;
    client.execute("DROP VIEW igifts.sales_mv SYNC").await?;
    client.execute("INSERT INTO hub.executions
        (venue_id, order_id, item_type_id, currency_id, executed_at_ms, observed_at_ms, price, quantity)
        VALUES ('one', 'during-gap', 'tg.gift.777', 'GRAM', 3, 4, 9, 1)").await?;
    assert_eq!(recent(pool, collection, currency).await?, before);
    // The target still has its completion marker. The view UUID must invalidate it.
    assert_eq!(ensure_sales(pool).await?, 8);
    assert_eq!(ensure_sales(pool).await?, 0);
    let repaired = recent(pool, collection, currency).await?;
    assert_eq!(repaired.len(), before.len() + 1);
    assert!(repaired.iter().any(|s| s.order_id.as_str() == "during-gap"));
    verify_layout(pool).await?;
    // Reject an unrelated view without dropping it or overwriting the sales table.
    client.execute("DROP VIEW igifts.sales_mv SYNC").await?;
    client.execute("CREATE MATERIALIZED VIEW igifts.sales_mv ENGINE=Null AS SELECT order_id FROM hub.executions").await?;
    assert!(
        ensure_sales(pool)
            .await
            .unwrap_err()
            .to_string()
            .contains("TO igifts.sales")
    );
    assert_eq!(recent(pool, collection, currency).await?, repaired);
    client.execute("DROP VIEW igifts.sales_mv SYNC").await?;
    assert_eq!(ensure_sales(pool).await?, 8);
    Ok(())
}

/// Run through the same admitted workers as the order actor and valuation service.
async fn verify_workers(archive: Arc<SalesArchive>) -> Result<()> {
    use market_replica::{ReadRuntime, ReplicaRuntime, ReplicaWriter};
    use w::entity::Entity as E;
    let root = tempfile::tempdir()?;
    {
        let mut writer = ReplicaWriter::open(&root.path().join("active"), "test")?;
        let mut builder = writer.begin_snapshot()?;
        builder.append(
            &[
                E::ItemType(w::ItemType {
                    id: "tg.gift.777".into(),
                    name: "Gift".into(),
                    quantity_step: "1".into(),
                    ..Default::default()
                }),
                E::Currency(w::Currency {
                    id: "GRAM".into(),
                    name: "Gram".into(),
                    decimals: 9,
                }),
            ]
            .map(|entity| w::Change {
                change: Some(w::change::Change::Upsert(w::Entity {
                    entity: Some(entity),
                })),
            }),
        )?;
        writer.install_snapshot(builder.finish("ready")?)?;
    }
    let stop = CancellationToken::new();
    let replica = ReplicaRuntime::open_active(root.path(), "test", stop.clone(), archive).await?;
    let runtime = ReadRuntime::new(replica.reader, 2, stop)?;
    let reads = runtime.handle();
    let query = w::ReadRequest {
        selection: Some(w::Selection {
            source: Some(w::selection::Source::Scope(w::Scope {
                item_type_id: Some("tg.gift.777".into()),
                currency_id: Some("GRAM".into()),
                modes: vec![w::OrderMode::Executed as i32],
                ..Default::default()
            })),
            ..Default::default()
        }),
        mode: w::ReadMode::Live as i32,
        limit: 3,
        ..Default::default()
    };
    let request = query.clone();
    let sales = reads
        .for_history()
        .admitted(reads.budget().try_query()?, move |reader| {
            reader.read(request)
        })
        .await??;
    let observations = reads.prepare(move |reader, _| reader.read(query)).await??;
    assert_eq!(sales.page.entities.len(), 3);
    assert_eq!(sales.page.entities, observations.page.entities);
    runtime.shutdown().await;
    Ok(())
}
