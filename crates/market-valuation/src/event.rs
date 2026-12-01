//! Finite valuation work over exact event-time captures.
use crate::{
    AskFloor, GiftFloor, Strategy, StrategyFailureCode, StrategyId, StrategyOutcome,
    StrategyValuation, ValuationError, ValuationErrorCode, ValuationIssueCode, ValuationMetric,
    ValuationQuery, ValuationSnapshot, ValuationTarget,
    floors::BookCache,
    market::{BatchInput, ValuationSession, evaluate_batch},
};
use market_gifts::{Amount, CurrencyId};
use market_replica::SnapshotIdentity;
use std::collections::HashMap;
use tokio::time::Instant;

#[derive(Clone)]
pub struct EventValuationQuery {
    pub target: ValuationTarget,
    pub currency_id: CurrencyId,
    pub identity: SnapshotIdentity,
    pub at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventEstimate {
    pub estimate: Amount,
    pub observed_at: jiff::Timestamp,
}

impl EventValuationQuery {
    fn resolve(self, snapshot: &ValuationSnapshot) -> Result<BatchInput, ValuationErrorCode> {
        let strategy = match self.target {
            ValuationTarget::GiftAttributes(_) => GiftFloor::ID,
            ValuationTarget::Selection { .. } => AskFloor::ID,
            _ => return Err(ValuationErrorCode::UnsupportedTarget),
        };
        let query = ValuationQuery {
            target: self.target,
            currency_id: self.currency_id,
            strategies: vec![StrategyId::new(strategy).expect("registered strategy ID")],
            period: None,
        };
        query
            .prepare()
            .and_then(|prepared| BatchInput::resolve(snapshot, prepared, None))
            .map_err(|error| error.code())
    }
}

struct Group {
    snapshot: ValuationSnapshot,
    requests: Vec<(usize, EventValuationQuery)>,
}

pub(crate) fn evaluate(
    root: &ValuationSnapshot,
    books: &BookCache,
    queries: Vec<EventValuationQuery>,
    mut report: impl FnMut(usize, Result<EventEstimate, ValuationErrorCode>),
) -> Result<(), ValuationError> {
    let count = queries.len();
    let mut captures = HashMap::new();
    let mut groups = Vec::new();
    for (index, query) in queries.into_iter().enumerate() {
        root.check_cancelled()?;
        let snapshot = match root
            .clone()
            .at_observation(query.identity, query.at)
            .and_then(|snapshot| snapshot.select(GiftFloor::SNAPSHOT))
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                report(index, Err(error.code()));
                continue;
            }
        };
        // Capture time also controls quote expiry. A shared publication alone
        // is insufficient if two successive captures observed it at different times.
        let key = (snapshot.identity()?, snapshot.observed());
        let group = *captures.entry(key).or_insert_with(|| {
            let group = groups.len();
            groups.push(Group {
                snapshot,
                requests: Vec::new(),
            });
            group
        });
        groups[group].requests.push((index, query));
    }
    tracing::debug!(
        events = count,
        captures = groups.len(),
        "event valuations grouped"
    );

    // Input order chooses the first capture to evaluate. The batch engine
    // then evaluates each collection/currency together on that pinned capture.
    for Group { snapshot, requests } in groups {
        let mut indices = Vec::with_capacity(requests.len());
        let mut inputs = Vec::with_capacity(requests.len());
        for (index, query) in requests {
            snapshot.check_cancelled()?;
            match query.resolve(&snapshot) {
                Ok(input) => {
                    indices.push(index);
                    inputs.push(Ok(input));
                }
                Err(error) => report(index, Err(error)),
            }
        }
        let observed_at = snapshot.observed_at();
        let mut session = ValuationSession::new(&snapshot, books);
        evaluate_batch(
            &mut session,
            inputs,
            |index, _, outcomes| {
                let result = estimate(outcomes.into_iter().next().expect("one event strategy"))
                    .map(|estimate| EventEstimate {
                        estimate,
                        observed_at,
                    });
                report(indices[index], result);
            },
            |_| {},
        )?;
    }
    Ok(())
}

fn estimate(outcome: StrategyOutcome) -> Result<Amount, ValuationErrorCode> {
    use ValuationErrorCode as Code;
    let metric = match outcome {
        StrategyOutcome::Value(StrategyValuation::GiftFloor(value)) => value.final_mark,
        StrategyOutcome::Value(StrategyValuation::AskFloor(value)) => value.price,
        StrategyOutcome::Error { error, .. } => {
            return Err(match error.code {
                StrategyFailureCode::InvalidQuery => Code::InvalidQuery,
                StrategyFailureCode::NotFound => Code::NotFound,
                StrategyFailureCode::CapacityExceeded => Code::CapacityExceeded,
                StrategyFailureCode::Unavailable => Code::Unavailable,
                StrategyFailureCode::TimedOut => Code::TimedOut,
                StrategyFailureCode::NotEnoughData => Code::NotEnoughData,
                StrategyFailureCode::InvalidBaseline => Code::InvalidBaseline,
                StrategyFailureCode::UnsupportedTarget => Code::UnsupportedTarget,
            });
        }
        _ => unreachable!("event valuations select the gift floor or ask floor"),
    };
    match metric {
        ValuationMetric::Value { value } => Ok(value),
        ValuationMetric::Unavailable { error } => Err(match error.code {
            ValuationIssueCode::InvalidBaseline | ValuationIssueCode::CalculationOverflow => {
                Code::InvalidBaseline
            }
            _ => Code::NotEnoughData,
        }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        GiftAttributesInput, ValuationHandle,
        gift_floor::tests::{ask, book},
        integration_tests::entity,
        test_support::MarketDataService,
    };
    use market_hub_protocol::wire as w;
    use std::{sync::atomic::Ordering, time::Duration};
    use tokio_util::sync::CancellationToken;

    pub(crate) async fn collect(
        handle: &ValuationHandle,
        queries: Vec<EventValuationQuery>,
    ) -> Vec<Result<EventEstimate, ValuationErrorCode>> {
        let mut results = vec![None; queries.len()];
        let (send, receive) = std::sync::mpsc::channel();
        handle
            .event_batch(queries, move |index, value| {
                send.send((index, value)).unwrap()
            })
            .await
            .unwrap();
        for (index, value) in receive {
            assert!(results[index].replace(value).is_none());
        }
        results.into_iter().map(Option::unwrap).collect()
    }

    #[tokio::test]
    async fn event_batches_keep_capture_time_when_the_book_does_not_change() {
        let (_dir, mut writer) = book();
        let expires = jiff::Timestamp::now().as_millisecond() + 1_500;
        writer
            .apply(w::Batch {
                cursor: "expiring-ask".into(),
                changes: vec![ask("short-lived", "m", "b", "1", 9000, Some(expires))],
            })
            .unwrap();
        let reader = writer.reader();
        let data = MarketDataService::start(reader.clone(), 2, 1)
            .await
            .unwrap();
        let (handle, task) = ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let identity = reader.snapshot_identity().unwrap();
        let early = Instant::now();
        tokio::time::sleep(Duration::from_millis(1_600)).await;
        crate::test_support::refresh_interval().await;
        assert_eq!(reader.snapshot_identity().unwrap(), identity);
        let query = |at| EventValuationQuery {
            target: ValuationTarget::Selection {
                collection_id: "gift".into(),
                criteria: Default::default(),
            },
            currency_id: "GRAM".into(),
            identity,
            at,
        };
        let results = collect(&handle, vec![query(Instant::now()), query(early)]).await;
        let after = results[0].as_ref().unwrap();
        let before = results[1].as_ref().unwrap();
        assert_eq!(after.estimate.as_str(), "3");
        assert_eq!(before.estimate.as_str(), "1");
        assert!(before.observed_at.as_millisecond() < expires);
        assert!(after.observed_at.as_millisecond() >= expires);
        task.shutdown().await.unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }

    #[tokio::test]
    async fn broad_events_prepare_each_collection_once_per_capture() {
        const COLLECTIONS: usize = 16;
        const EVENTS: usize = COLLECTIONS * 3;
        let (_dir, mut writer) = book();
        let mut changes = Vec::new();
        let collection = |index| format!("event-collection-{index}");
        let price = |index: usize| (index + 5).to_string();
        for index in 0..COLLECTIONS {
            let id = collection(index);
            changes.push(entity(w::entity::Entity::ItemType(w::ItemType {
                id: id.clone(),
                name: id.clone(),
                quantity_step: "1".into(),
                attributes: ["tg.model", "tg.backdrop", "tg.number"]
                    .into_iter()
                    .map(|attribute| (attribute.into(), w::AttributeRule::default()))
                    .collect(),
                ..Default::default()
            })));
            let price = price(index);
            for number in 1..=256 {
                let mut change = ask(&format!("{id}-{number}"), "m", "b", &price, number, None);
                let Some(w::change::Change::Upsert(row)) = &mut change.change else {
                    panic!("expected an ask upsert")
                };
                let Some(w::entity::Entity::Order(order)) = &mut row.entity else {
                    panic!("expected an ask")
                };
                order.book.as_mut().unwrap().item_type_id = id.clone();
                changes.push(change);
            }
        }
        writer
            .apply(w::Batch {
                cursor: "event-batch-benchmark".into(),
                changes,
            })
            .unwrap();
        let data = MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let identity = writer.reader().snapshot_identity().unwrap();
        let start = Instant::now();
        let queries = (0..EVENTS)
            .map(|index| EventValuationQuery {
                target: ValuationTarget::GiftAttributes(GiftAttributesInput {
                    collection_id: collection(index % COLLECTIONS).try_into().unwrap(),
                    traits: market_gifts::GiftTraits {
                        model: Some("m".into()),
                        backdrop: Some("b".into()),
                        pattern: None,
                    },
                    number: None,
                }),
                currency_id: "GRAM".into(),
                identity,
                at: start + Duration::from_millis(index as u64),
            })
            .collect::<Vec<_>>();
        tokio::time::sleep(Duration::from_millis(EVENTS as u64)).await;

        let (separate, task) = ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let mut expected = Vec::new();
        for query in &queries {
            expected.extend(collect(&separate, vec![query.clone()]).await);
        }
        let separate_time = started.elapsed();
        let separate_reads = separate.books.preparations.load(Ordering::Relaxed);
        task.shutdown().await.unwrap();

        let (batched, task) = ValuationHandle::start(&data.arbiter(), data.reader.executor())
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let actual = collect(&batched, queries).await;
        let batched_time = started.elapsed();
        let batched_reads = batched.books.preparations.load(Ordering::Relaxed);
        assert_eq!(actual, expected);
        for (index, result) in actual.into_iter().enumerate() {
            assert_eq!(
                result.unwrap().estimate.as_str(),
                price(index % COLLECTIONS)
            );
        }
        assert_eq!(separate_reads, EVENTS);
        assert_eq!(batched_reads, COLLECTIONS);
        println!(
            "{EVENTS} events, {COLLECTIONS} collections: separate {separate_time:?} ({separate_reads} preparations); batched {batched_time:?} ({batched_reads} preparations)"
        );

        task.shutdown().await.unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
}
