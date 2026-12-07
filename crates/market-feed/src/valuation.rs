//! Bounded background enrichment of events against their pinned observations.
use crate::*;
use market_gifts::{Amount, GiftOrderKind, GiftTarget};
use market_valuation::{EventValuationQuery, ValuationErrorCode};
pub(super) const VALUATION_BUDGET: Duration = Duration::from_secs(2);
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

pub(super) struct Pending {
    observations: market_valuation::PreparedEventValuations,
    events: Arc<[Arc<Activity>]>,
    epoch: CancellationToken,
    deadline: tokio::time::Instant,
}

fn unavailable(event: &Activity, code: ValuationErrorCode) {
    let _ = event.valuation.set(FeedValuation::Unavailable { code });
}

impl FeedHandle {
    pub(super) fn queue_valuations(
        &self,
        queue: &tokio::sync::mpsc::Sender<Pending>,
        events: Vec<Arc<Activity>>,
        epoch: &CancellationToken,
    ) {
        let candidates: Vec<_> = events
            .into_iter()
            .filter_map(|event| {
                if !comparable(&event, true) {
                    return None;
                }
                let Some(at) = observation_at(&event) else {
                    unavailable(&event, ValuationErrorCode::NotEnoughData);
                    return None;
                };
                Some((event, at))
            })
            .collect();
        for batch in candidates.rchunks(market_valuation::MAX_VALUATION_BATCH) {
            let Ok(slot) = queue.try_reserve() else {
                for (event, _) in batch {
                    unavailable(event, ValuationErrorCode::CapacityExceeded);
                }
                continue;
            };
            let queries = batch.iter().map(|(event, at)| query(event, *at)).collect();
            match self.0.valuation.prepare_events(queries) {
                Ok(observations) => slot.send(Pending {
                    observations,
                    events: batch.iter().map(|(event, _)| event.clone()).collect(),
                    epoch: epoch.clone(),
                    deadline: tokio::time::Instant::now() + VALUATION_BUDGET,
                }),
                Err(error) => {
                    for (event, _) in batch {
                        unavailable(event, error.code());
                    }
                }
            }
        }
    }

    pub(super) async fn value_pending(
        &self,
        mut queue: tokio::sync::mpsc::Receiver<Pending>,
        stop: &CancellationToken,
    ) {
        loop {
            let Some(Pending {
                observations,
                events,
                epoch,
                deadline,
            }) = (tokio::select! { biased;
                _ = stop.cancelled() => return,
                next = queue.recv() => next,
            })
            else {
                return;
            };
            let publish = events.clone();
            let work = self
                .0
                .valuation
                .evaluate_events(observations, move |index, result| {
                    let event = &publish[index];
                    match result {
                        Ok(value) => {
                            if let Some(value) =
                                valued(value.estimate, &event.order.price, value.observed_at)
                            {
                                let _ = event.valuation.set(value);
                            } else {
                                unavailable(event, ValuationErrorCode::InvalidBaseline);
                            }
                        }
                        Err(code) => unavailable(event, code),
                    }
                });
            let outcome = tokio::select! { biased;
                _ = stop.cancelled() => return,
                _ = epoch.cancelled() => continue,
                result = tokio::time::timeout_at(deadline, work) => match result {
                    Ok(result) => result,
                    Err(_) => Err(market_valuation::ValuationError::timed_out("Feed valuation deadline elapsed")),
                },
            };
            if let Err(error) = outcome {
                for event in events.iter() {
                    unavailable(event, error.code());
                }
            }
            self.0.valued.send_replace(());
        }
    }

    pub(super) async fn wait_for_valuations(&self, events: &[Arc<Activity>], include_bids: bool) {
        let mut updates = self.0.valued.subscribe();
        while events
            .iter()
            .any(|event| comparable(event, include_bids) && event.valuation.get().is_none())
        {
            if updates.changed().await.is_err() {
                break;
            }
        }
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
