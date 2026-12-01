//! Lazy event enrichment; ingestion never waits for estimates.
use crate::*;
use market_gifts::{Amount, GiftOrderKind, GiftTarget};
use market_valuation::Strategy;
pub(crate) fn comparable(event: &Activity, include_bids: bool) -> bool {
    match (&event.order.target, event.order.kind) {
        (GiftTarget::Gift { .. }, GiftOrderKind::Ask | GiftOrderKind::Executed) => true,
        (GiftTarget::Gift { .. } | GiftTarget::Criteria { .. }, GiftOrderKind::Bid) => include_bids,
        _ => false,
    }
}

fn observation_at(event: &Activity) -> Option<tokio::time::Instant> {
    let observed = event.observation.1;
    match event.order.executed_at {
        Some(executed) => {
            let age = event
                .observed_at
                .as_millisecond()
                .checked_sub(executed.as_millisecond())?;
            observed.checked_sub(Duration::from_millis(age.try_into().ok()?))
        }
        None => Some(observed),
    }
}

fn query(event: &Activity) -> market_valuation::ValuationQuery {
    use market_valuation::{AskFloor, GiftFloor, ValuationTarget};
    let (target, strategy) = match &event.order.target {
        GiftTarget::Gift { gift } => (
            ValuationTarget::GiftAttributes(market_valuation::GiftAttributesInput {
                collection_id: gift.collection_id.clone().into(),
                traits: market_gifts::GiftTraits {
                    model: gift.traits.model.clone().map(Into::into),
                    backdrop: gift.traits.backdrop.clone().map(Into::into),
                    pattern: gift.traits.pattern.clone().map(Into::into),
                },
                number: gift.number,
            }),
            GiftFloor::ID,
        ),
        GiftTarget::Criteria { criteria } => (
            ValuationTarget::Selection {
                collection_id: event.order.book.collection_id.clone().into(),
                criteria: market_gifts_hub::input::GiftCriteriaInput {
                    models: criteria.models.iter().cloned().map(Into::into).collect(),
                    backdrops: criteria.backdrops.iter().cloned().map(Into::into).collect(),
                    patterns: criteria.patterns.iter().cloned().map(Into::into).collect(),
                    number: criteria.number.clone(),
                },
            },
            AskFloor::ID,
        ),
        _ => unreachable!("checked comparable target"),
    };
    market_valuation::ValuationQuery {
        target,
        currency_id: event.order.book.currency_id.clone(),
        strategies: vec![
            market_valuation::StrategyId::new(strategy).expect("registered strategy ID"),
        ],
        period: None,
    }
}

impl FeedHandle {
    pub(super) async fn enrich(&self, events: &[Arc<Activity>], include_bids: bool) {
        let needed =
            |event: &Activity| event.valuation.get().is_none() && comparable(event, include_bids);
        if !events.iter().any(|event| needed(event)) {
            return;
        }
        let Ok(_permit) = self.0.enrichment.acquire().await else {
            return;
        };
        let mut pending = Vec::new();
        for event in events.iter().filter(|event| needed(event)) {
            if let Some(at) = observation_at(event) {
                pending.push((event, (event.observation.0, at)));
            } else {
                let _ = event.valuation.set(FeedValuation::Unavailable {
                    code: market_valuation::ValuationErrorCode::NotEnoughData,
                });
            }
        }
        while let Some((first, observation)) = pending.pop() {
            let mut group = vec![first];
            let mut index = 0;
            while index < pending.len() && group.len() < market_valuation::MAX_VALUATION_BATCH {
                if pending[index].1 == observation {
                    group.push(pending.swap_remove(index).0);
                } else {
                    index += 1;
                }
            }
            let queries = group.iter().map(|event| query(event)).collect();
            let result = self
                .0
                .valuation
                .event_batch_at(
                    market_valuation::ValuationBatchQuery { queries },
                    observation.0,
                    observation.1,
                )
                .await;
            match result {
                Ok((report, observed_at)) => {
                    for (event, result) in group.iter().zip(&report.results) {
                        if let Some(valuation) = outcome(result, &event.order.price, observed_at) {
                            let _ = event.valuation.set(valuation);
                        }
                    }
                }
                Err(error) => {
                    // Capacity/timeouts can be retried by another caller; historical absence cannot
                    // be repaired by using a newer, potentially self-influenced observation.
                    if let Some(valuation) = unavailable(error.code()) {
                        for event in group {
                            let _ = event.valuation.set(valuation.clone());
                        }
                    }
                }
            }
        }
    }
}
fn unavailable(code: market_valuation::ValuationErrorCode) -> Option<FeedValuation> {
    use market_valuation::ValuationErrorCode as C;
    match code {
        C::Unavailable | C::CapacityExceeded | C::TimedOut | C::RestartRead => None,
        _ => Some(FeedValuation::Unavailable { code }),
    }
}
fn failure(code: market_valuation::StrategyFailureCode) -> Option<FeedValuation> {
    use market_valuation::{StrategyFailureCode as S, ValuationErrorCode as V};
    unavailable(match code {
        S::InvalidQuery => V::InvalidQuery,
        S::NotFound => V::NotFound,
        S::CapacityExceeded => V::CapacityExceeded,
        S::Unavailable => V::Unavailable,
        S::TimedOut => V::TimedOut,
        S::NotEnoughData => V::NotEnoughData,
        S::InvalidBaseline => V::InvalidBaseline,
        S::UnsupportedTarget => V::UnsupportedTarget,
    })
}
fn outcome(
    result: &market_valuation::ValuationBatchItem,
    price: &Amount,
    at: jiff::Timestamp,
) -> Option<FeedValuation> {
    use market_valuation::{
        StrategyOutcome as S, StrategyValuation as V, ValuationBatchItem as B,
        ValuationErrorCode as E, ValuationIssueCode as I, ValuationMetric as M,
    };
    let metric = |metric: &M| match metric {
        M::Value { value } => {
            valued(value.clone(), price, at).or_else(|| unavailable(E::InvalidBaseline))
        }
        M::Unavailable { error } => unavailable(match error.code {
            I::InvalidBaseline | I::CalculationOverflow => E::InvalidBaseline,
            _ => E::NotEnoughData,
        }),
    };
    match result {
        B::Error { error } => failure(error.code),
        B::Value { data } => match data.results.first()? {
            S::Error { error, .. } => failure(error.code),
            S::Value(V::GiftFloor(value)) => metric(&value.final_mark),
            S::Value(V::AskFloor(value)) => metric(&value.price),
            _ => None,
        },
    }
}
fn valued(estimate: Amount, price: &Amount, observed_at: jiff::Timestamp) -> Option<FeedValuation> {
    let discount = estimate
        .decimal()
        .checked_sub(price.decimal())?
        .checked_div(estimate.decimal())?
        .checked_mul(rust_decimal::Decimal::from(100))?
        .round_dp(2)
        .normalize()
        .to_string();
    Some(FeedValuation::Value {
        estimate,
        observed_at,
        discount_percent: discount,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporary_batch_and_strategy_failures_are_not_cached_as_missing_history() {
        use market_valuation::{
            GiftAttributes, ResolvedTarget, StrategyFailure, StrategyFailureCode as C, StrategyId,
            StrategyOutcome, ValuationBatchItem as B, ValuationErrorCode as V, ValuationReport,
        };
        let price = "1".to_owned().try_into().unwrap();
        for code in [C::Unavailable, C::TimedOut, C::CapacityExceeded] {
            let error = StrategyFailure {
                code,
                message: "temporary".into(),
            };
            assert!(
                outcome(
                    &B::Error {
                        error: error.clone()
                    },
                    &price,
                    jiff::Timestamp::UNIX_EPOCH
                )
                .is_none()
            );
            let result = B::Value {
                data: Arc::new(ValuationReport {
                    target: ResolvedTarget::GiftAttributes(GiftAttributes {
                        collection_id: "gift".into(),
                        traits: Default::default(),
                        number: None,
                    }),
                    currency_id: "GRAM".into(),
                    evaluated_at: jiff::Timestamp::UNIX_EPOCH,
                    stale: false,
                    results: vec![StrategyOutcome::Error {
                        strategy: StrategyId::new("gift_floor").unwrap(),
                        error,
                    }],
                }),
            };
            assert!(outcome(&result, &price, jiff::Timestamp::UNIX_EPOCH).is_none());
        }
        assert!(matches!(
            failure(C::InvalidBaseline),
            Some(FeedValuation::Unavailable {
                code: V::InvalidBaseline
            })
        ));
        assert!(matches!(
            failure(C::NotFound),
            Some(FeedValuation::Unavailable { code: V::NotFound })
        ));
    }
    #[test]
    fn discounts_use_the_delayed_mark_as_baseline_and_keep_negative_comparisons() {
        for (estimate, price, discount) in [
            ("100", "80", "20"),
            ("100", "120", "-20"),
            ("3", "2", "33.33"),
            ("100", "100", "0"),
        ] {
            let estimate: Amount = estimate.to_owned().try_into().unwrap();
            let price: Amount = price.to_owned().try_into().unwrap();
            let result = valued(estimate, &price, jiff::Timestamp::UNIX_EPOCH).unwrap();
            let FeedValuation::Value {
                discount_percent, ..
            } = result
            else {
                panic!()
            };
            assert_eq!(discount_percent, discount);
        }
        assert!(
            valued(
                "0".to_owned().try_into().unwrap(),
                &"1".to_owned().try_into().unwrap(),
                jiff::Timestamp::UNIX_EPOCH
            )
            .is_none()
        );
    }
}
