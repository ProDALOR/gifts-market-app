//! Reproducible CPU comparison using real replica reads; no hub or Telegram connection.
use crate::{
    gift_floor::tests::{ask, book},
    integration_tests::entity,
    source::{BookScope, ValuationSource},
};
use market_hub_protocol::wire as w;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "manual mixed-churn valuation benchmark"]
async fn benchmark_delayed_gift_floor_under_mixed_churn() {
    use crate::{
        GiftFloor, Strategy, StrategyOutcome, StrategyValuation, ValuationError, ValuationQuery,
        floors::BookCache, market::ValuationRead, test_support,
    };
    use std::{collections::BTreeMap, sync::Arc, sync::atomic::Ordering, time::Duration};

    const ASKS: usize = 20_000;
    const BIDS: usize = 20_000;
    const BID_UPDATES: usize = 2_048;
    const TICKS: usize = 90;
    let (_dir, mut writer) = book();
    let ask_row = |i: usize, price: &str| {
        ask(
            &format!("ask-{i}"),
            "m",
            "b",
            price,
            10_000 + i as i64,
            None,
        )
    };
    let bid_row = |i: usize, price: &str| {
        entity(w::entity::Entity::Order(w::Order {
            id: format!("bid-{i}"),
            book: Some(w::BookKey {
                venue_id: "venue".into(),
                item_type_id: "gift".into(),
                currency_id: "GRAM".into(),
            }),
            mode: w::OrderMode::Bid as i32,
            quantity: "1".into(),
            price: price.into(),
            ..Default::default()
        }))
    };
    let marker = |price: &str| ask("marker", "m", "b", price, 9999, None);
    writer
        .apply(w::Batch {
            cursor: "benchmark-asks".into(),
            changes: (0..ASKS)
                .map(|i| ask_row(i, "100"))
                .chain([marker("1")])
                .collect(),
        })
        .unwrap();
    writer
        .apply(w::Batch {
            cursor: "benchmark-bids".into(),
            changes: (0..BIDS).map(|i| bid_row(i, "1")).collect(),
        })
        .unwrap();

    let reader = writer.reader();
    let seed_generation = reader.snapshot_identity().unwrap().generation();
    let config = crate::required_snapshot_history().unwrap();
    let rotation = config.rotation.expect("rotating history");
    assert_eq!(
        config.contents,
        market_replica::SnapshotContents::AsksAndCatalog
    );
    let history = test_support::history::History::start(reader.clone(), config).await;
    let runtime =
        market_replica::ReadRuntime::new(reader.clone(), 2, CancellationToken::new()).unwrap();
    let source = ValuationSource::new(runtime.handle());
    let books = Arc::new(BookCache::default());
    let query: ValuationQuery = serde_json::from_value(serde_json::json!({
        "target": {"kind":"gift_attributes","collection_id":"gift","traits":{"model":"m","backdrop":"b"}},
        "currency_id":"GRAM", "strategies":["gift_floor"]
    })).unwrap();
    let query = Arc::new(query.prepare().unwrap());
    let evaluate = |previous: Option<Arc<ValuationRead>>| {
        let query = query.clone();
        let books = books.clone();
        let source = source.clone();
        async move {
            source
                .prepare(move |snapshot| {
                    let read = ValuationRead::read(&snapshot, &query, &books, previous.as_ref())?;
                    let selected = snapshot.select(GiftFloor::SNAPSHOT)?;
                    assert!(selected.observed().elapsed() >= Duration::from_secs(60));
                    Ok::<_, ValuationError>((
                        read,
                        selected.identity()?.generation(),
                        selected.observed(),
                    ))
                })
                .await
                .unwrap()
                .unwrap()
        }
    };
    fn mark(read: &ValuationRead) -> &str {
        match &read.report.results[..] {
            [StrategyOutcome::Value(StrategyValuation::GiftFloor(result))] => {
                result.final_mark.value().expect("priced gift").as_str()
            }
            outcomes => panic!("gift floor unavailable: {outcomes:?}"),
        }
    }

    let first = evaluate(None).await.0;
    assert_eq!(mark(&first), "1");
    let preparations = books.preparations.load(Ordering::Relaxed);
    history.capture_after(rotation).await;
    let baseline = evaluate(Some(first)).await.0;
    assert_eq!(mark(&baseline), "1");
    let idle_preparations = books.preparations.load(Ordering::Relaxed) - preparations;

    writer
        .apply(w::Batch {
            cursor: "bid-only".into(),
            changes: vec![bid_row(0, "2")],
        })
        .unwrap();
    let early = evaluate(Some(baseline.clone())).await.0;
    assert!(Arc::ptr_eq(&baseline.report, &early.report));
    let preparations = books.preparations.load(Ordering::Relaxed);
    history.capture_after(rotation).await;
    let (mut previous, _, mut report_observation) = evaluate(Some(early)).await;
    assert_eq!(mark(&previous), "1");
    let bid_only_preparations = books.preparations.load(Ordering::Relaxed) - preparations;
    println!(
        "ask preparations on refresh: {idle_preparations} with no updates, {bid_only_preparations} after bid-only update"
    );

    assert_eq!(idle_preparations, 0);
    assert_eq!(bid_only_preparations, 0);

    let mut expected = BTreeMap::from([
        (seed_generation, "1".to_owned()),
        (
            reader.snapshot_identity().unwrap().generation(),
            "1".to_owned(),
        ),
    ]);
    let mut latencies = Vec::with_capacity(TICKS);
    let mut refreshes = 0;
    let mut max_age = Duration::ZERO;
    let mut ask_updates = 0;
    for tick in 1..=TICKS {
        let ask_count = if tick.is_multiple_of(15) { 2_048 } else { 512 };
        let marker_price = format!("1.{:02}", tick % 99 + 1);
        let next_price = (100 + tick).to_string();
        writer
            .apply(w::Batch {
                cursor: format!("churn-{tick}"),
                changes: (0..ask_count)
                    .map(|i| ask_row(i, &next_price))
                    .chain(
                        (0..BID_UPDATES)
                            .map(|i| bid_row((tick * BID_UPDATES + i) % BIDS, &next_price)),
                    )
                    .chain([marker(&marker_price)])
                    .collect(),
            })
            .unwrap();
        ask_updates += ask_count + 1;
        let price = market_gifts::Amount::new(marker_price).unwrap();
        expected.insert(
            reader.snapshot_identity().unwrap().generation(),
            price.as_str().to_owned(),
        );
        let next = reader
            .snapshot_for(GiftFloor::SNAPSHOT)
            .unwrap()
            .refresh_after
            .unwrap();
        let remaining = next.saturating_duration_since(tokio::time::Instant::now());
        if remaining <= config.interval {
            history.capture_after(remaining).await;
        } else {
            test_support::history::advance(config.interval).await;
        }
        let started = Instant::now();
        let (current, generation, observed_at) = evaluate(Some(previous.clone())).await;
        latencies.push(started.elapsed());
        let mark = mark(&current);
        if !Arc::ptr_eq(&current.report, &previous.report) {
            assert_eq!(mark, expected[&generation]);
            report_observation = observed_at;
            refreshes += 1;
        }
        max_age = max_age.max(report_observation.elapsed());
        previous = current;
    }
    assert!(
        refreshes > 1,
        "churn must advance the delayed valuation reference"
    );
    assert!(
        max_age <= rotation * 2 + Duration::from_secs(1),
        "oldest estimate: {max_age:?}"
    );
    latencies.sort_unstable();
    let p95 = latencies[(latencies.len() * 95).div_ceil(100) - 1];
    println!(
        "asks-only: {ASKS} seeded asks, {BIDS} bids, {ask_updates} ask updates, {} bid updates, {TICKS}/{TICKS} gift-floor reads, {refreshes} report refreshes, p95={p95:?}, max observation age={max_age:?}, two rotating roots",
        TICKS * BID_UPDATES
    );
    history.stop().await;
    runtime.shutdown().await;
}
#[tokio::test]
#[ignore = "manual preparation benchmark"]
async fn benchmark_preparation() {
    let (_dir, mut writer) = book();
    let models = (0..100)
        .map(|i| format!("bench-model-{i}"))
        .collect::<Vec<_>>();
    let backdrops = (0..100)
        .map(|i| format!("bench-backdrop-{i}"))
        .collect::<Vec<_>>();
    let mut changes = vec![];
    for (attribute, ids) in [("tg.model", &models), ("tg.backdrop", &backdrops)] {
        for id in ids {
            changes.push(entity(w::entity::Entity::AttributeOption(
                w::AttributeOption {
                    id: id.clone(),
                    attribute_id: attribute.into(),
                    name: id.clone(),
                    ..Default::default()
                },
            )));
        }
    }
    changes.push(entity(w::entity::Entity::ItemType(w::ItemType {
        id: "gift".into(),
        name: "Gift".into(),
        quantity_step: "1".into(),
        attributes: [
            (
                "tg.model".into(),
                w::AttributeRule {
                    allowed_values: Some(w::AllowedAttributeValues {
                        ids: models.clone(),
                    }),
                    ..Default::default()
                },
            ),
            (
                "tg.backdrop".into(),
                w::AttributeRule {
                    allowed_values: Some(w::AllowedAttributeValues {
                        ids: backdrops.clone(),
                    }),
                    ..Default::default()
                },
            ),
            ("tg.number".into(), w::AttributeRule::default()),
        ]
        .into(),
        ..Default::default()
    })));
    for i in 0..20_000 {
        changes.push(ask(
            &format!("bench-{i}"),
            &models[i % 100],
            &backdrops[(i / 100) % 100],
            "100",
            i as i64 + 1000,
            None,
        ));
    }
    writer
        .apply(w::Batch {
            cursor: "benchmark".into(),
            changes,
        })
        .unwrap();
    let runtime =
        market_replica::ReadRuntime::new(writer.reader(), 2, CancellationToken::new()).unwrap();
    let source = ValuationSource::new(runtime.handle());
    for shared in [false, true] {
        let mut elapsed = vec![];
        for _ in 0..5 {
            let time = Instant::now();
            let count = source
                .prepare(move |snapshot| -> Result<usize, tonic::Status> {
                    let scope = BookScope {
                        collection: "gift".into(),
                        currency: "GRAM".into(),
                    };
                    if shared {
                        let book = snapshot.ask_book(&scope)?;
                        let mut count = 0;
                        for quote in book.quotes(jiff::Timestamp::now().as_millisecond()) {
                            count += usize::from(quote?.is_some());
                        }
                        Ok(count)
                    } else {
                        let mut token = String::new();
                        let mut count = 0;
                        loop {
                            let page = snapshot.asks(
                                &scope,
                                jiff::Timestamp::now().as_millisecond(),
                                token,
                            )?;
                            count += page.data.len();
                            if page.next_page_token.is_empty() {
                                return Ok(count);
                            }
                            token = page.next_page_token;
                        }
                    }
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(count, 20_012);
            elapsed.push(time.elapsed());
        }
        elapsed.sort();
        println!(
            "ask_projection_{}: median={:?}; 20,012 asks",
            if shared { "shared" } else { "paged" },
            elapsed[2]
        );
    }
    for (label, preparation) in [
        ("collection", crate::floors::Preparation::Collection),
        ("independent_traits", crate::floors::Preparation::Traits),
    ] {
        let mut elapsed = vec![];
        for _ in 0..5 {
            let time = Instant::now();
            let stats = source
                .prepare(move |snapshot| {
                    crate::floors::Statistics::read(
                        &snapshot,
                        &BookScope {
                            collection: "gift".into(),
                            currency: "GRAM".into(),
                        },
                        preparation,
                    )
                })
                .await
                .unwrap()
                .unwrap();
            elapsed.push(time.elapsed());
            if preparation == crate::floors::Preparation::Collection {
                assert!(stats.known_models.is_empty());
                assert!(stats.models.is_empty());
                assert!(stats.backdrops.is_empty());
            }
            assert_eq!(stats.collection.observations, 20_012);
        }
        elapsed.sort();
        println!(
            "{label}: median={:?}; 20,012 asks; zero precomputed pairs",
            elapsed[2]
        );
    }
    let mut elapsed = vec![];
    for _ in 0..5 {
        let time = Instant::now();
        let pair = source
            .prepare(|snapshot| {
                let books = crate::floors::BookCache::default();
                let currency = "GRAM".into();
                let context = crate::ValuationContext::new(&snapshot, &currency, &books);
                context.floor_statistics(&"gift".into())?.pair_floor(
                    &snapshot,
                    &"bench-model-0".into(),
                    &"bench-backdrop-0".into(),
                )
            })
            .await
            .unwrap()
            .unwrap();
        elapsed.push(time.elapsed());
        assert_eq!(pair.count, 2);
    }
    elapsed.sort();
    println!(
        "requested_pair_cold: median={:?}; 2 matching asks",
        elapsed[2]
    );
    let books = std::sync::Arc::new(crate::floors::BookCache::default());
    let warm = books.clone();
    source
        .prepare(move |snapshot| {
            warm.get(
                &snapshot,
                &BookScope {
                    collection: "gift".into(),
                    currency: "GRAM".into(),
                },
            )
            .unwrap();
        })
        .await
        .unwrap();
    let mut elapsed = vec![];
    for _ in 0..5 {
        let books = books.clone();
        let time = Instant::now();
        let pair = source
            .prepare(move |snapshot| {
                let currency = "GRAM".into();
                crate::ValuationContext::new(&snapshot, &currency, &books)
                    .floor_statistics(&"gift".into())?
                    .pair_floor(
                        &snapshot,
                        &"bench-model-0".into(),
                        &"bench-backdrop-0".into(),
                    )
            })
            .await
            .unwrap()
            .unwrap();
        elapsed.push(time.elapsed());
        assert_eq!(pair.count, 2);
    }
    elapsed.sort();
    println!(
        "requested_pair_cached: median={:?}; shared immutable ask partitions; 2 matching asks",
        elapsed[2]
    );
    source
        .prepare(|snapshot| {
            let cache = crate::floors::BookCache::default();
            let scope = BookScope {
                collection: "gift".into(),
                currency: "GRAM".into(),
            };
            let first = cache.collection(&snapshot, &scope).unwrap().statistics;
            let time = Instant::now();
            for _ in 0..1_000 {
                assert!(std::sync::Arc::ptr_eq(
                    &first,
                    &cache.collection(&snapshot, &scope).unwrap().statistics
                ));
            }
            println!(
                "cached_collection: average={:?}; unchanged book, no traversal",
                time.elapsed() / 1_000
            );
        })
        .await
        .unwrap();
    runtime.shutdown().await;
}
