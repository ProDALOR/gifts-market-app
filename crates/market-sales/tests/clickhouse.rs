use anyhow::Result;
use clickhouse_native_rs::{
    Pool,
    types::{Options, Query},
};
use market_gifts::{CollectionId, CurrencyId};
use market_hub_protocol::wire as w;
use market_replica::{
    Sort,
    archive::{ArchiveQuery, Bound, ExecutionArchive, Scope},
};
use market_sales::{SalesArchive, ensure_sales, recent};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Use a disposable server with the Hub schema installed. Never drop an existing view.
#[tokio::test]
#[ignore = "requires a fresh CLICKHOUSE_TEST_URL with hub.executions"]
async fn backfill_and_live_rows_have_the_same_shape_and_identity() -> Result<()> {
    let pool = Pool::new(
        std::env::var("CLICKHOUSE_TEST_URL")?
            .parse::<Options>()?
            .with_compression()
            .with_setting("insert_deduplicate", false, true),
    );
    let mut client = pool.get_handle().await?;
    assert_eq!(
        client
            .query("EXISTS TABLE igifts.sales")
            .fetch_all()
            .await?
            .get::<u8, _>(0, 0)?,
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
    let fence = Arc::new(OnceLock::new());
    let page = |sort: Sort, after: Option<w::Order>, fence: Arc<OnceLock<u64>>| {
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
                        until_ms: Some(8000000001),
                    }),
                    sort,
                    limit: 5,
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
    let original = page(Sort::TimeDesc, None, fence.clone()).await??;
    assert_eq!(original.len(), 2);
    for _ in 0..2 {
        client
            .execute(insert("one", "late", &collection, 2, 4294967296))
            .await?;
    }
    let live = recent(&pool, &collection, &currency).await?;
    assert_eq!(page(Sort::TimeDesc, None, fence).await??, original);
    for sort in [
        Sort::TimeDesc,
        Sort::TimeAsc,
        Sort::PriceAsc,
        Sort::PriceDesc,
        Sort::NumberAsc,
        Sort::NumberDesc,
    ] {
        let fence = Arc::new(OnceLock::new());
        let rows = page(sort, None, fence.clone()).await??;
        assert_eq!(rows.len(), 3);
        assert_eq!(page(sort, Some(rows[0].clone()), fence).await??, rows[1..]);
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
