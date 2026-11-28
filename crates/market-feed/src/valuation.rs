//! Lazy event enrichment; ingestion never waits for estimates.
use crate::*;
use market_gifts::{Amount, GiftOrderKind, GiftTarget};
use market_valuation::Strategy;
impl FeedHandle {
    pub(super) async fn enrich(&self, events: &[Arc<Activity>]) {
        fn needed(event: &Activity) -> bool {
            event.valuation.get().is_none()
                && matches!(event.order.target, GiftTarget::Gift { .. })
                && event.order.kind != GiftOrderKind::Bid
        }
        if !events.iter().any(|event| needed(event)) {
            return;
        }
        let Ok(_permit) = self.0.enrichment.acquire().await else {
            return;
        };
        let mut pending: Vec<_> = events
            .iter()
            .filter(|event| needed(event))
            .cloned()
            .collect();
        while let Some(first) = pending.pop() {
            let mut group = vec![first];
            let mut index = 0;
            while index < pending.len() {
                if pending[index].observation == group[0].observation {
                    group.push(pending.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            let queries = group
                .iter()
                .map(|event| {
                    let GiftTarget::Gift { gift } = &event.order.target else {
                        unreachable!()
                    };
                    market_valuation::ValuationQuery {
                        target: market_valuation::ValuationTarget::GiftAttributes(
                            market_valuation::GiftAttributesInput {
                                collection_id: gift.collection_id.clone().into(),
                                traits: market_gifts::GiftTraits {
                                    model: gift.traits.model.clone().map(Into::into),
                                    backdrop: gift.traits.backdrop.clone().map(Into::into),
                                    pattern: gift.traits.pattern.clone().map(Into::into),
                                },
                                number: gift.number,
                            },
                        ),
                        currency_id: event.order.book.currency_id.clone(),
                        strategies: vec![
                            market_valuation::StrategyId::new(market_valuation::GiftFloor::ID)
                                .unwrap(),
                        ],
                        period: None,
                    }
                })
                .collect();
            let result = self
                .0
                .valuation
                .gift_batch_at(
                    market_valuation::ValuationBatchQuery { queries },
                    group[0].observation.0,
                    group[0].observation.1,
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
    match result {
        B::Error { error } => failure(error.code),
        B::Value { data } => match data.results.first()? {
            S::Error { error, .. } => failure(error.code),
            S::Value(V::GiftFloor(value)) => match &value.final_mark {
                M::Value { value } => {
                    valued(value.clone(), price, at).or_else(|| unavailable(E::InvalidBaseline))
                }
                M::Unavailable { error } => unavailable(match error.code {
                    I::InvalidBaseline | I::CalculationOverflow => E::InvalidBaseline,
                    _ => E::NotEnoughData,
                }),
            },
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
