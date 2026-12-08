//! Bounded inventory valuation using the same gift strategy and collection preparation.
use crate::{GiftAttributes, GiftFloor, Strategy, ValuationError, ValuationMetric};
use market_gifts::{Amount, CollectibleGift, CurrencyId, inventory::InventoryGift};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct InventoryValue {
    pub gift: InventoryGift,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<CollectibleGift>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(utoipa::ToSchema))]
pub struct InventoryValuation {
    pub currency_id: CurrencyId,
    #[cfg_attr(feature="schema", schema(value_type=String, format=DateTime))]
    pub evaluated_at: jiff::Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature="schema", schema(value_type=Option<String>, format=DateTime))]
    pub observed_at: Option<jiff::Timestamp>,
    pub stale: bool,
    pub total: Option<Amount>,
    pub priced: usize,
    pub unpriced: usize,
    pub unverified: usize,
    pub collections: Vec<market_gifts::CollectionId>,
    pub items: Vec<InventoryValue>,
}
impl crate::ValuationHandle {
    pub async fn inventory(
        &self,
        gifts: Arc<Vec<InventoryGift>>,
        currency: CurrencyId,
        progress: tokio::sync::watch::Sender<usize>,
    ) -> Result<Arc<InventoryValuation>, ValuationError> {
        if gifts.len() > 10_000 {
            return Err(ValuationError::invalid("inventory exceeds 10000 gifts"));
        }
        let books = self.books.clone();
        let queued = std::time::Instant::now();
        let read = self
            .source
            .prepare(move |snapshot| -> Result<_, ValuationError> {
                snapshot.require_currency(&currency)?;
                let mut session = crate::market::ValuationSession::new(&snapshot, &books);
                // Warmup must not resolve thousands of gifts or publish an unpriced total.
                let (observed_at, observation_stale) = if gifts.is_empty() {
                    (None, false)
                } else {
                    let selected = session.selected(GiftFloor::SNAPSHOT)?;
                    (Some(selected.observed_at()), selected.stale)
                };
                let started = std::time::Instant::now();
                tracing::info!(
                    gifts = gifts.len(),
                    admission_ms = queued.elapsed().as_millis(),
                    "portfolio valuation started"
                );
                // Resolve aliases once, then process each collection contiguously.
                // A collection's context/estimates are released before preparing the next.
                let resolved = snapshot.inventory_gifts(&gifts)?;
                let resolution_ms = started.elapsed().as_millis();
                let mut items: Vec<_> = gifts
                    .iter()
                    .map(|gift| InventoryValue {
                        gift: gift.clone(),
                        resolved: None,
                        estimate: None,
                        error: None,
                    })
                    .collect();
                let mut inputs = Vec::with_capacity(gifts.len());
                for (item, resolution) in items.iter_mut().zip(resolved) {
                    snapshot.check_cancelled()?;
                    inputs.push(
                        resolution
                            .map(|gift| {
                                let attributes = GiftAttributes {
                                    collection_id: gift.collection_id.clone(),
                                    traits: gift.traits.clone(),
                                    number: gift.number,
                                };
                                item.resolved = Some(gift);
                                crate::market::BatchInput {
                                    target: crate::ResolvedTarget::GiftAttributes(attributes),
                                    currency: currency.clone(),
                                }
                            })
                            .map_err(|message| crate::StrategyFailure {
                                code: crate::StrategyFailureCode::NotFound,
                                message,
                                retry_after_ms: None,
                            }),
                    );
                }
                let collections = inputs
                    .iter()
                    .filter_map(|input| input.as_ref().ok()?.target.collection())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>();
                tracing::info!(
                    gifts = gifts.len(),
                    collections = collections.len(),
                    resolution_ms,
                    "portfolio attributes resolved"
                );
                let estimates = crate::market::map_batch(
                    &mut session,
                    inputs,
                    |target| target,
                    |_, input, session| {
                        Ok(session
                            .estimate(&input.target, &input.currency)
                            .map_err(|error| error.message().to_owned())
                            .and_then(|metric| match metric {
                                ValuationMetric::Value { value } => Ok(value),
                                ValuationMetric::Unavailable { error } => {
                                    Err(format!("{:?}", error.code))
                                }
                            }))
                    },
                    |count| {
                        progress.send_replace(count);
                    },
                )?;
                let mut total = rust_decimal::Decimal::ZERO;
                let mut priced = 0;
                let mut unverified = 0;
                for (item, estimate) in items.iter_mut().zip(estimates) {
                    snapshot.check_cancelled()?;
                    unverified += usize::from(
                        item.gift.relation == market_gifts::inventory::GiftRelation::Unverified,
                    );
                    match estimate
                        .map_err(|error| error.message)
                        .and_then(|result| result)
                    {
                        Ok(value) => {
                            total = total.checked_add(value.decimal()).ok_or_else(|| {
                                ValuationError::unavailable("portfolio total overflow")
                            })?;
                            priced += 1;
                            item.estimate = Some(value);
                        }
                        Err(error) => item.error = Some(error),
                    }
                }
                tracing::info!(
                    gifts = gifts.len(),
                    collections = collections.len(),
                    priced,
                    resolution_ms,
                    elapsed_ms = started.elapsed().as_millis(),
                    "portfolio valuation completed"
                );
                Ok(Arc::new(InventoryValuation {
                    currency_id: currency,
                    evaluated_at: jiff::Timestamp::now(),
                    observed_at,
                    stale: observation_stale
                        || snapshot.sync()?.state != market_gifts::SyncState::Live,
                    total: if priced > 0 || gifts.is_empty() {
                        Some(
                            Amount::new(total.to_string())
                                .map_err(|e| ValuationError::invalid(e.to_string()))?,
                        )
                    } else {
                        None
                    },
                    priced,
                    unpriced: gifts.len() - priced,
                    unverified,
                    collections,
                    items,
                }))
            });
        tokio::select! { biased;
            _ = self.closed() => Err(ValuationError::unavailable("Valuation service stopped")),
            result = read => result?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_tests::entity;
    use crate::test_support::MarketDataService;
    use market_gifts::{
        TelegramDocumentId, TelegramGiftDetails, TelegramGiftId, inventory::GiftRelation,
    };
    use market_hub_protocol::wire as w;

    fn gift(number: u32) -> InventoryGift {
        InventoryGift {
            gift: TelegramGiftDetails {
                id: format!("unlisted-{number}").try_into().unwrap(),
                slug: format!("Gift-{number}").try_into().unwrap(),
                number: number.try_into().unwrap(),
                collection: TelegramGiftId::new(1).unwrap(),
                model: TelegramDocumentId::new(2).unwrap(),
                backdrop: Some(3),
                pattern: Some(TelegramDocumentId::new(4).unwrap()),
            },
            relation: GiftRelation::Hosted,
        }
    }
    #[tokio::test]
    async fn service_shutdown_cancels_queued_inventory_and_rejects_new_work() {
        let (_dir, writer) = crate::gift_floor::tests::book();
        let data = MarketDataService::start(writer.reader(), 1, 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let held = crate::integration_tests::hold(&handle.source).await;
        let pending = handle.clone();
        let job = tokio::spawn(async move {
            let (progress, _) = tokio::sync::watch::channel(0);
            pending
                .inventory(Arc::new(vec![gift(1)]), "GRAM".into(), progress)
                .await
        });
        // A queued read cannot complete until a permit is released.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        task.shutdown().await.unwrap();
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), crate::ValuationErrorCode::Unavailable);
        let (progress, _) = tokio::sync::watch::channel(0);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                handle.inventory(Arc::new(vec![]), "GRAM".into(), progress)
            )
            .await
            .unwrap()
            .is_err()
        );
        drop(held);
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
    fn inventory_book() -> (tempfile::TempDir, market_replica::ReplicaWriter) {
        let (dir, mut writer) = crate::gift_floor::tests::book();
        let mut changes = Vec::new();
        // Preserve collection rules while adding Telegram identities to the fixture.
        let rows = market_replica::catalog_read::entities_cancellable(
            &writer.reader(),
            w::EntityKind::ItemType,
            None,
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        for row in rows {
            if let w::entity::Entity::ItemType(mut item) = row {
                item.aliases.push(w::ExternalId {
                    namespace: "tg".into(),
                    id: "1".into(),
                });
                changes.push(entity(w::entity::Entity::ItemType(item)));
            }
        }
        for (kind, id, alias) in [
            ("tg.model", "m", "2"),
            ("tg.backdrop", "b", "3"),
            ("tg.pattern", "symbol", "4"),
        ] {
            changes.push(entity(w::entity::Entity::AttributeOption(
                w::AttributeOption {
                    id: id.into(),
                    attribute_id: kind.into(),
                    name: id.into(),
                    aliases: vec![w::ExternalId {
                        namespace: "tg".into(),
                        id: alias.into(),
                    }],
                    ..Default::default()
                },
            )));
        }
        writer
            .apply(w::Batch {
                cursor: "aliases".into(),
                changes,
            })
            .unwrap();
        (dir, writer)
    }
    fn request(strategies: &[&str]) -> crate::ValuationQuery {
        serde_json::from_value(serde_json::json!({
            "target": {"kind":"gift_attributes","collection_id":"gift","traits":{"model":"m","backdrop":"b"}},
            "currency_id":"GRAM", "strategies": strategies
        })).unwrap()
    }
    fn mark(report: &crate::ValuationReport) -> &Amount {
        report
            .results
            .iter()
            .find_map(|outcome| match outcome {
                crate::StrategyOutcome::Value(crate::StrategyValuation::GiftFloor(value)) => {
                    value.final_mark.value()
                }
                _ => None,
            })
            .expect("gift estimate")
    }
    #[tokio::test]
    async fn registered_gift_queries_batches_and_portfolios_share_delayed_marks_while_quotes_are_live()
     {
        let (_dir, mut writer) = inventory_book();
        let data = MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        assert_eq!(
            GiftFloor::SNAPSHOT,
            crate::SnapshotPolicy::Delayed { seconds: 60 }
        );
        let history = crate::required_snapshot_history().unwrap().unwrap();
        assert_eq!(history.delay, std::time::Duration::from_secs(60));
        for id in ["ask_floor", "catalog_floor", "best_bid"] {
            assert_eq!(
                crate::strategy(id).unwrap().snapshot,
                crate::SnapshotPolicy::Live
            );
        }
        assert_eq!(
            mark(&handle.query(request(&["gift_floor"])).await.unwrap()).as_str(),
            "18"
        );
        let bid = entity(w::entity::Entity::Order(w::Order {
            id: "new-bid".into(),
            book: Some(w::BookKey {
                venue_id: "venue".into(),
                item_type_id: "gift".into(),
                currency_id: "GRAM".into(),
            }),
            mode: w::OrderMode::Bid as i32,
            price: "2".into(),
            quantity: "3".into(),
            ..Default::default()
        }));
        writer
            .apply(w::Batch {
                cursor: "new-quotes".into(),
                changes: vec![
                    crate::gift_floor::tests::ask("cheap", "m", "b", "1", 9000, None),
                    bid,
                ],
            })
            .unwrap();
        let query = request(&["gift_floor", "ask_floor", "best_bid"]);
        let current = handle.query(query.clone()).await.unwrap();
        assert_eq!(mark(&current).as_str(), "18");
        assert!(current.results.iter().any(|result| matches!(result, crate::StrategyOutcome::Value(crate::StrategyValuation::AskFloor(value)) if value.value().unwrap().as_str() == "1")));
        assert!(current.results.iter().any(|result| matches!(result, crate::StrategyOutcome::Value(crate::StrategyValuation::BestBid(value)) if value.best.price.value().unwrap().as_str() == "2")));
        let batch = handle
            .batch(crate::ValuationBatchQuery {
                queries: vec![query],
            })
            .await
            .unwrap();
        let crate::ValuationBatchItem::Value { data: batch } = &batch.results[0] else {
            panic!("batch report")
        };
        assert_eq!(mark(batch).as_str(), "18");
        let (progress, _) = tokio::sync::watch::channel(0);
        let portfolio = handle
            .inventory(Arc::new(vec![gift(1), gift(2)]), "GRAM".into(), progress)
            .await
            .unwrap();
        assert_eq!(portfolio.total.as_ref().unwrap().as_str(), "36");
        assert!(
            portfolio
                .items
                .iter()
                .all(|gift| gift.estimate.as_ref().unwrap().as_str() == "18")
        );
        crate::test_support::refresh_interval().await;
        assert_eq!(
            mark(&handle.query(request(&["gift_floor"])).await.unwrap()).as_str(),
            "1"
        );
        let (progress, _) = tokio::sync::watch::channel(0);
        assert_eq!(
            handle
                .inventory(Arc::new(vec![gift(1), gift(2)]), "GRAM".into(), progress)
                .await
                .unwrap()
                .total
                .as_ref()
                .unwrap()
                .as_str(),
            "2"
        );
        task.shutdown().await.unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
    #[tokio::test]
    async fn queued_event_estimates_use_event_time_without_replacing_the_current_reference() {
        let (_dir, mut writer) = inventory_book();
        let data = MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        writer
            .apply(w::Batch {
                cursor: "new-event".into(),
                changes: vec![crate::gift_floor::tests::ask(
                    "cheap", "m", "b", "1", 9000, None,
                )],
            })
            .unwrap();
        let reader = writer.reader();
        let identity = reader.snapshot_identity().unwrap();
        let at = tokio::time::Instant::now();
        let original_capture = reader.snapshot_for_at(GiftFloor::SNAPSHOT, at).unwrap();
        // Cold historical work must not seed the current reference or its floor cache.
        let floor = serde_json::from_value::<crate::ValuationQuery>(serde_json::json!({
            "target": {"kind":"selection","collection_id":"gift","criteria":{"models":["m"]}},
            "currency_id":"GRAM", "strategies":["ask_floor"]
        }))
        .unwrap();
        let event = |query: crate::ValuationQuery, at| crate::EventValuationQuery {
            target: query.target,
            currency_id: query.currency_id,
            identity,
            at,
        };
        let gift_floor = request(&["gift_floor"]);
        let mut invalid = event(gift_floor.clone(), at);
        invalid.currency_id = "missing".into();
        let historical = handle
            .prepare_events(vec![
                event(gift_floor.clone(), at),
                invalid,
                event(floor.clone(), at),
                event(gift_floor.clone(), at),
            ])
            .unwrap();
        crate::test_support::refresh_interval().await;
        let latest = tokio::time::Instant::now();
        let latest_capture = reader.snapshot_for_at(GiftFloor::SNAPSHOT, latest).unwrap();
        let mut current =
            crate::event::tests::collect(&handle, vec![event(gift_floor.clone(), latest)])
                .await
                .into_iter();
        let new = current.next().unwrap().unwrap();
        let mut values = crate::event::tests::collect_prepared(&handle, historical, 4)
            .await
            .into_iter();
        let original = values.next().unwrap().unwrap();
        assert_eq!(
            values.next().unwrap(),
            Err(crate::ValuationErrorCode::InvalidQuery)
        );
        let ask_floor = values.next().unwrap().unwrap();
        let same_capture = values.next().unwrap().unwrap();
        assert_eq!(new.estimate.as_str(), "1");
        assert_eq!(
            original.estimate.as_str(),
            "18",
            "the event cannot affect its own baseline"
        );
        assert_eq!(ask_floor.estimate.as_str(), "10");
        assert_eq!(ask_floor.observed_at, original.observed_at);
        assert_eq!(same_capture, original);
        // The fixture advances monotonic time. Both captures can share a wall-clock millisecond.
        assert!(latest_capture.observed_at > original_capture.observed_at);
        assert_eq!(
            original.observed_at.as_millisecond(),
            original_capture.observed_at_ms
        );
        assert_eq!(
            new.observed_at.as_millisecond(),
            latest_capture.observed_at_ms
        );
        let current_floor = handle.query(floor).await.unwrap();
        assert!(current_floor.results.iter().any(|result| matches!(result,
            crate::StrategyOutcome::Value(crate::StrategyValuation::AskFloor(value))
                if value.value().unwrap().as_str() == "1")));
        assert_eq!(
            mark(&handle.query(gift_floor.clone()).await.unwrap()).as_str(),
            "1"
        );

        let replacement = writer
            .begin_snapshot()
            .unwrap()
            .finish("new-dataset")
            .unwrap();
        writer.install_snapshot(replacement).unwrap();
        let results = crate::event::tests::collect(&handle, vec![event(gift_floor, at)]).await;
        assert!(matches!(
            results.as_slice(),
            [Err(crate::ValuationErrorCode::NotEnoughData)]
        ));
        task.shutdown().await.unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
    #[tokio::test]
    async fn startup_warmup_is_not_a_live_fallback_or_a_completed_unpriced_portfolio() {
        let (_dir, writer) = inventory_book();
        // Reserve real history, but no minute-old frame exists at startup.
        let history = writer
            .reader()
            .snapshot_history(crate::required_snapshot_history().unwrap().unwrap())
            .unwrap();
        let reads = market_replica::ReadRuntime::new(
            writer.reader(),
            2,
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let data = market_actors::MarketDataService::start(reads.handle(), 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), reads.handle())
            .await
            .unwrap();
        let report = handle
            .query(request(&["gift_floor", "ask_floor"]))
            .await
            .unwrap();
        assert!(report.results.iter().any(|result| matches!(result, crate::StrategyOutcome::Error { strategy, error } if strategy.as_str() == "gift_floor" && error.code == crate::StrategyFailureCode::NotEnoughData)));
        assert!(report.results.iter().any(|result| matches!(result, crate::StrategyOutcome::Value(crate::StrategyValuation::AskFloor(value)) if value.value().unwrap().as_str() == "100")));
        let (progress, observed) = tokio::sync::watch::channel(0);
        let error = handle
            .inventory(Arc::new(vec![gift(1)]), "GRAM".into(), progress)
            .await
            .unwrap_err();
        assert_eq!(error.code(), crate::ValuationErrorCode::NotEnoughData);
        assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(5)));
        assert_eq!(*observed.borrow(), 0);
        let (progress, _) = tokio::sync::watch::channel(0);
        assert_eq!(
            handle
                .inventory(Arc::new(vec![]), "GRAM".into(), progress)
                .await
                .unwrap()
                .total
                .as_ref()
                .unwrap()
                .as_str(),
            "0"
        );
        task.shutdown().await.unwrap();
        drop(history);
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
        reads.shutdown().await;
    }
    #[tokio::test]
    async fn inventory_uses_the_gift_strategy_and_keeps_unknown_gifts_unpriced() {
        let (_dir, writer) = inventory_book();
        let data = MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let mut minted = gift(2);
        minted.relation = GiftRelation::Unverified;
        let mut unknown = gift(3);
        unknown.gift.model = TelegramDocumentId::new(999).unwrap();
        let (tx, progress) = tokio::sync::watch::channel(0);
        let report = handle
            .inventory(
                Arc::new(vec![gift(1), minted, unknown.clone()]),
                "GRAM".into(),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(report.total.as_ref().unwrap().as_str(), "36");
        assert_eq!((report.priced, report.unpriced), (2, 1));
        assert_eq!(*progress.borrow(), 3);
        assert_eq!(report.items[0].estimate.as_ref().unwrap().as_str(), "18");
        assert_eq!(
            report.items[0]
                .resolved
                .as_ref()
                .unwrap()
                .traits
                .pattern
                .as_ref()
                .unwrap()
                .as_str(),
            "symbol"
        );
        assert_eq!(report.items[0].gift.relation, GiftRelation::Hosted);
        assert_eq!(report.items[1].gift.relation, GiftRelation::Unverified);
        assert_eq!(report.items[1].estimate.as_ref().unwrap().as_str(), "18");
        assert!(report.items[2].error.is_some());
        let (tx, _) = tokio::sync::watch::channel(0);
        let unknown = handle
            .inventory(Arc::new(vec![unknown]), "GRAM".into(), tx)
            .await
            .unwrap();
        assert!(
            unknown.total.is_none(),
            "unpriced inventory must not be reported as zero"
        );
        let (tx, _) = tokio::sync::watch::channel(0);
        let empty = handle
            .inventory(Arc::new(vec![]), "GRAM".into(), tx)
            .await
            .unwrap();
        assert_eq!(empty.total.as_ref().unwrap().as_str(), "0");
        task.shutdown().await.unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
}

#[cfg(test)]
mod scaling_tests {
    use super::*;
    use crate::ValuationContext;
    use market_gifts::{
        TelegramDocumentId, TelegramGiftDetails, TelegramGiftId, inventory::GiftRelation,
    };
    use market_hub_protocol::wire as w;
    #[tokio::test]
    async fn mixed_6000_gift_inventory_prepares_each_collection_once_and_preserves_input_order() {
        use crate::integration_tests::entity;
        use std::sync::atomic::Ordering;
        const COLLECTIONS: usize = 12; // More than the shared eight-entry trait cache.
        const MODELS: usize = 50;
        let (_dir, mut writer) = crate::gift_floor::tests::book();
        let mut changes = vec![entity(w::entity::Entity::AttributeOption(
            w::AttributeOption {
                id: "b".into(),
                attribute_id: "tg.backdrop".into(),
                name: "Backdrop".into(),
                aliases: vec![w::ExternalId {
                    namespace: "tg".into(),
                    id: "3".into(),
                }],
                ..Default::default()
            },
        ))];
        for model in 0..MODELS {
            changes.push(entity(w::entity::Entity::AttributeOption(
                w::AttributeOption {
                    id: format!("model-{model}"),
                    attribute_id: "tg.model".into(),
                    name: "Model".into(),
                    aliases: vec![w::ExternalId {
                        namespace: "tg".into(),
                        id: (1000 + model).to_string(),
                    }],
                    ..Default::default()
                },
            )));
        }
        for collection in 0..COLLECTIONS {
            let id = format!("batch-{collection}");
            changes.push(entity(w::entity::Entity::ItemType(w::ItemType {
                id: id.clone(),
                name: "Batch".into(),
                quantity_step: "1".into(),
                aliases: vec![w::ExternalId {
                    namespace: "tg".into(),
                    id: (100 + collection).to_string(),
                }],
                attributes: [
                    (
                        "tg.model".into(),
                        w::AttributeRule {
                            allowed_values: (collection % 2 == 0).then(|| {
                                w::AllowedAttributeValues {
                                    ids: (0..MODELS).map(|m| format!("model-{m}")).collect(),
                                }
                            }),
                            required: false,
                        },
                    ),
                    (
                        "tg.backdrop".into(),
                        w::AttributeRule {
                            allowed_values: Some(w::AllowedAttributeValues {
                                ids: vec!["b".into()],
                            }),
                            required: false,
                        },
                    ),
                ]
                .into(),
                ..Default::default()
            })));
            for model in 0..MODELS {
                let mut change = crate::gift_floor::tests::ask(
                    &format!("batch-{collection}-{model}"),
                    &format!("model-{model}"),
                    "b",
                    "10",
                    1,
                    None,
                );
                if let Some(w::change::Change::Upsert(w::Entity {
                    entity: Some(w::entity::Entity::Order(order)),
                })) = &mut change.change
                {
                    order.book.as_mut().unwrap().item_type_id = id.clone();
                }
                changes.push(change);
            }
        }
        writer
            .apply(w::Batch {
                cursor: "large-inventory".into(),
                changes,
            })
            .unwrap();
        let data = crate::test_support::MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let (handle, task) = crate::ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let gifts: Arc<Vec<_>> = Arc::new(
            (0..6000)
                .map(|i| InventoryGift {
                    gift: TelegramGiftDetails {
                        id: format!("owned-{i}").try_into().unwrap(),
                        slug: format!("Gift-{}", i + 1).try_into().unwrap(),
                        number: (i as u32 + 1).try_into().unwrap(),
                        collection: TelegramGiftId::new((100 + i % COLLECTIONS) as i64).unwrap(),
                        model: TelegramDocumentId::new((1000 + (i / COLLECTIONS) % MODELS) as i64)
                            .unwrap(),
                        backdrop: Some(3),
                        pattern: None,
                    },
                    relation: GiftRelation::Owned,
                })
                .collect(),
        );
        let (tx, progress) = tokio::sync::watch::channel(0);
        let started = std::time::Instant::now();
        let report = handle
            .inventory(gifts.clone(), "GRAM".into(), tx)
            .await
            .unwrap();
        eprintln!(
            "6000 gifts / 12 collections / 600 appearances: {:?}, {} statistics builds",
            started.elapsed(),
            handle.books.preparations.load(Ordering::Relaxed)
        );
        assert_eq!(report.total.as_ref().unwrap().as_str(), "60000");
        assert_eq!((report.priced, report.unpriced), (6000, 0));
        assert_eq!(*progress.borrow(), 6000);
        assert_eq!(
            handle.books.preparations.load(Ordering::Relaxed),
            COLLECTIONS
        );
        for (input, output) in gifts.iter().zip(&report.items) {
            assert_eq!(input.gift.id, output.gift.gift.id);
            assert_eq!(output.estimate.as_ref().unwrap().as_str(), "10");
        }
        // A pinned context also survives eviction by unrelated cache consumers.
        handle
            .source
            .prepare(move |snapshot| -> Result<(), ValuationError> {
                let books = crate::floors::BookCache::default();
                let currency = "GRAM".into();
                let context = ValuationContext::new(&snapshot, &currency, &books);
                let collection = "batch-0".into();
                let first = context.floor_statistics(&collection)?;
                for i in 1..COLLECTIONS {
                    books.get(
                        &snapshot,
                        &crate::source::BookScope {
                            collection: format!("batch-{i}").try_into().unwrap(),
                            currency: currency.clone(),
                        },
                    )?;
                }
                assert!(Arc::ptr_eq(&first, &context.floor_statistics(&collection)?));
                assert!(Arc::ptr_eq(
                    &first,
                    &context.collection_statistics(&collection)?
                ));
                assert_eq!(books.preparations.load(Ordering::Relaxed), COLLECTIONS);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        task.shutdown().await.unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
}
