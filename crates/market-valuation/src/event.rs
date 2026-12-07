//! Finite valuation work over exact event-time captures.
use crate::{
    GiftFloor, Strategy, ValuationError, ValuationErrorCode, ValuationIssueCode, ValuationMetric,
    ValuationSnapshot, ValuationTarget,
    floors::BookCache,
    market::{BatchInput, ValuationSession, map_batch},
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
    fn resolve(mut self, snapshot: &ValuationSnapshot) -> Result<BatchInput, ValuationErrorCode> {
        if !matches!(
            self.target,
            ValuationTarget::GiftAttributes(_) | ValuationTarget::Selection { .. }
        ) {
            return Err(ValuationErrorCode::UnsupportedTarget);
        }
        self.target.normalize().map_err(|error| error.code())?;
        let target = self
            .target
            .resolve_in_currency(snapshot, &self.currency_id)
            .map_err(|error| error.code())?;
        Ok(BatchInput {
            target,
            currency: self.currency_id,
        })
    }
}

struct Group {
    snapshot: ValuationSnapshot,
    requests: Vec<(usize, EventValuationQuery)>,
}

pub struct PreparedEventValuations {
    groups: Vec<Group>,
    errors: Vec<(usize, ValuationErrorCode)>,
}

pub(crate) fn prepare(
    root: &ValuationSnapshot,
    queries: Vec<EventValuationQuery>,
) -> Result<PreparedEventValuations, ValuationError> {
    let mut errors = Vec::new();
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
                errors.push((index, error.code()));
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
    Ok(PreparedEventValuations { groups, errors })
}
pub(crate) fn evaluate(
    job: &ValuationSnapshot,
    books: &BookCache,
    prepared: PreparedEventValuations,
    mut report: impl FnMut(usize, Result<EventEstimate, ValuationErrorCode>),
) -> Result<(), ValuationError> {
    for (index, error) in prepared.errors {
        report(index, Err(error));
    }
    // Input order chooses the first capture to evaluate. The batch engine
    // then evaluates each collection/currency together on that pinned capture.
    for Group { snapshot, requests } in prepared.groups {
        let snapshot = snapshot.with_job_cancellation(job);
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
        map_batch(
            &mut session,
            inputs,
            |target| target,
            |index, input, session| {
                let result = session
                    .estimate(&input.target, &input.currency)
                    .map_err(|error| error.code())
                    .and_then(estimate)
                    .map(|estimate| EventEstimate {
                        estimate,
                        observed_at,
                    });
                report(indices[index], result);
                Ok(())
            },
            |_| {},
        )?;
    }
    Ok(())
}

fn estimate(metric: ValuationMetric) -> Result<Amount, ValuationErrorCode> {
    use ValuationErrorCode as Code;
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
        let count = queries.len();
        let prepared = handle.prepare_events(queries).unwrap();
        collect_prepared(handle, prepared, count).await
    }

    pub(crate) async fn collect_prepared(
        handle: &ValuationHandle,
        prepared: PreparedEventValuations,
        count: usize,
    ) -> Vec<Result<EventEstimate, ValuationErrorCode>> {
        let mut results = vec![None; count];
        let (send, receive) = std::sync::mpsc::channel();
        handle
            .evaluate_events(prepared, move |index, value| {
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
    async fn queued_event_keeps_its_observation_after_rotation() {
        let (_dir, writer) = book();
        let reader = writer.reader();
        let config = crate::required_snapshot_history().unwrap().unwrap();
        let history = crate::test_support::history::History::start(reader.clone(), config).await;
        let stop = CancellationToken::new();
        let reads =
            market_replica::ReadRuntime::new(reader.clone(), 2, stop.child_token()).unwrap();
        let data = market_actors::MarketDataService::start(reads.handle(), 1)
            .await
            .unwrap();
        let (handle, task) = ValuationHandle::start(&data.arbiter(), reads.handle())
            .await
            .unwrap();
        let at = Instant::now();
        let original = reader
            .snapshot_for(GiftFloor::SNAPSHOT)
            .unwrap()
            .observed_at_ms;
        let prepared = handle
            .prepare_events(vec![EventValuationQuery {
                target: ValuationTarget::Selection {
                    collection_id: "gift".into(),
                    criteria: Default::default(),
                },
                currency_id: "GRAM".into(),
                identity: reader.snapshot_identity().unwrap(),
                at,
            }])
            .unwrap();

        history.capture_after(config.delay).await;
        assert!(reader.snapshot_for_at(GiftFloor::SNAPSHOT, at).is_err());
        let (send, receive) = std::sync::mpsc::channel();
        handle
            .evaluate_events(prepared, move |_, value| send.send(value).unwrap())
            .await
            .unwrap();
        let estimate = receive.recv().unwrap().unwrap();
        assert_eq!(estimate.estimate.as_str(), "3");
        assert_eq!(estimate.observed_at.as_millisecond(), original);

        task.shutdown().await.unwrap();
        stop.cancel();
        data.task.run(stop).await.unwrap();
        history.stop().await;
        reads.shutdown().await;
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
        let query = |at| EventValuationQuery {
            target: ValuationTarget::Selection {
                collection_id: "gift".into(),
                criteria: Default::default(),
            },
            currency_id: "GRAM".into(),
            identity,
            at,
        };
        let early = handle.prepare_events(vec![query(Instant::now())]).unwrap();
        tokio::time::sleep(Duration::from_millis(1_600)).await;
        crate::test_support::refresh_interval().await;
        assert_eq!(reader.snapshot_identity().unwrap(), identity);
        let current = collect(&handle, vec![query(Instant::now())]).await;
        let historical = collect_prepared(&handle, early, 1).await;
        let after = current[0].as_ref().unwrap();
        let before = historical[0].as_ref().unwrap();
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
