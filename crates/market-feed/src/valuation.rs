//! Lazy event enrichment; ingestion never waits for estimates.
use crate::*;
use market_gifts::{Amount, GiftOrderKind, GiftTarget};
use market_valuation::{EventValuationQuery, ValuationErrorCode};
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

fn query(event: &Activity, at: tokio::time::Instant) -> EventValuationQuery {
    use market_valuation::ValuationTarget;
    let target = match &event.order.target {
        GiftTarget::Gift { gift } => {
            ValuationTarget::GiftAttributes(market_valuation::GiftAttributesInput {
                collection_id: gift.collection_id.clone().into(),
                traits: market_gifts::GiftTraits {
                    model: gift.traits.model.clone().map(Into::into),
                    backdrop: gift.traits.backdrop.clone().map(Into::into),
                    pattern: gift.traits.pattern.clone().map(Into::into),
                },
                number: gift.number,
            })
        }
        GiftTarget::Criteria { criteria } => ValuationTarget::Selection {
            collection_id: event.order.book.collection_id.clone().into(),
            criteria: market_gifts_hub::input::GiftCriteriaInput {
                models: criteria.models.iter().cloned().map(Into::into).collect(),
                backdrops: criteria.backdrops.iter().cloned().map(Into::into).collect(),
                patterns: criteria.patterns.iter().cloned().map(Into::into).collect(),
                number: criteria.number.clone(),
            },
        },
        _ => unreachable!("checked comparable target"),
    };
    EventValuationQuery {
        target,
        currency_id: event.order.book.currency_id.clone(),
        identity: event.observation.0,
        at,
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
        let mut pending = events
            .iter()
            .rev()
            .filter(|event| needed(event))
            .filter_map(|event| {
                let Some(at) = observation_at(event) else {
                    let _ = event.valuation.set(FeedValuation::Unavailable {
                        code: ValuationErrorCode::NotEnoughData,
                    });
                    return None;
                };
                Some((query(event, at), event.clone()))
            });
        loop {
            let (queries, events): (Vec<_>, Vec<_>) = pending
                .by_ref()
                .take(market_valuation::MAX_VALUATION_BATCH)
                .unzip();
            if queries.is_empty() {
                break;
            }
            let result = self
                .0
                .valuation
                .event_batch(queries, move |index, result| {
                    let event = &events[index];
                    let value = match result {
                        Ok(value) => valued(value.estimate, &event.order.price, value.observed_at)
                            .or_else(|| unavailable(ValuationErrorCode::InvalidBaseline)),
                        Err(code) => unavailable(code),
                    };
                    if let Some(value) = value {
                        let _ = event.valuation.set(value);
                    }
                })
                .await;
            if result.is_err() {
                // An admission or runtime failure applies to the work, not to individual events.
                break;
            }
        }
    }
}
fn unavailable(code: ValuationErrorCode) -> Option<FeedValuation> {
    use ValuationErrorCode as C;
    match code {
        C::Unavailable | C::CapacityExceeded | C::TimedOut | C::RestartRead => None,
        _ => Some(FeedValuation::Unavailable { code }),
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
    fn temporary_failures_are_not_cached_as_missing_history() {
        use ValuationErrorCode as Code;
        for code in [
            Code::Unavailable,
            Code::TimedOut,
            Code::CapacityExceeded,
            Code::RestartRead,
        ] {
            assert!(unavailable(code).is_none());
        }
        for code in [Code::NotEnoughData, Code::InvalidBaseline, Code::NotFound] {
            assert!(
                matches!(unavailable(code), Some(FeedValuation::Unavailable { code: recorded }) if recorded == code)
            );
        }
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
