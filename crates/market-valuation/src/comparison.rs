//! Compare a recorded prediction with a sale that takes place later.
use crate::{ResolvedTarget, SalesMarkBasis, StrategyOutcome, StrategyValuation, ValuationReport};
use jiff::Timestamp;
use market_gifts::{
    Amount, CollectionId, CurrencyId, GiftOrder, GiftOrderKind, GiftTarget, GiftTraits,
};
use rust_decimal::Decimal;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

const MAX_PREDICTIONS: usize = 4096;
const MAX_AGE_MS: i64 = 7 * 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    collection: CollectionId,
    currency: CurrencyId,
    // Gift numbers are not priced by either estimate.
    model: market_gifts::ModelId,
    backdrop: market_gifts::BackdropId,
    pattern: Option<market_gifts::PatternId>,
}
impl Key {
    fn new(collection: &CollectionId, currency: &CurrencyId, traits: &GiftTraits) -> Option<Self> {
        Some(Self {
            collection: collection.clone(),
            currency: currency.clone(),
            model: traits.model.clone()?,
            backdrop: traits.backdrop.clone()?,
            pattern: traits.pattern.clone(),
        })
    }
}

struct Prediction {
    at: Timestamp,
    floor: Amount,
    mark: Amount,
}

#[derive(Default)]
struct Pending {
    by_selection: BTreeMap<Key, Prediction>,
    order: VecDeque<(Timestamp, Key)>,
}

#[derive(Default)]
pub(crate) struct Comparison(Mutex<Pending>);

impl Comparison {
    pub fn record(&self, report: &ValuationReport) {
        if report.stale {
            return;
        }
        let Some(mark) = report.results.iter().find_map(|row| match row {
            StrategyOutcome::Value(StrategyValuation::SalesMark(mark))
                if mark.basis == SalesMarkBasis::Blended =>
            {
                Some(mark)
            }
            _ => None,
        }) else {
            return;
        };
        let (collection, traits) = match &report.target {
            ResolvedTarget::GiftAttributes(gift) => (&gift.collection_id, &gift.traits),
            ResolvedTarget::Gift { gift, .. } => (&gift.collection_id, &gift.traits),
            _ => return,
        };
        let Some(key) = Key::new(collection, &report.currency_id, traits) else {
            return;
        };
        // Timestamp the prediction when it becomes available, including cached results.
        let now = Timestamp::now();
        if now.as_millisecond() - report.evaluated_at.as_millisecond() > 120_000 {
            return;
        }
        self.insert(
            key,
            Prediction {
                at: now,
                floor: mark.floor.clone().expect("blended mark includes a floor"),
                mark: mark
                    .price
                    .value()
                    .cloned()
                    .expect("blended mark includes a price"),
            },
        );
    }

    fn insert(&self, key: Key, prediction: Prediction) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        while state.order.front().is_some_and(|(at, _)| {
            state.order.len() >= MAX_PREDICTIONS
                || prediction.at.as_millisecond() - at.as_millisecond() > MAX_AGE_MS
        }) {
            let (at, key) = state.order.pop_front().expect("nonempty queue");
            if state.by_selection.get(&key).is_some_and(|old| old.at == at) {
                state.by_selection.remove(&key);
            }
        }
        // Keep the original prediction even when the same page is viewed again.
        if !state.by_selection.contains_key(&key) {
            state.order.push_back((prediction.at, key.clone()));
            state.by_selection.insert(key, prediction);
        }
    }

    fn match_later_sale(&self, key: &Key, executed_at: Timestamp) -> Option<Prediction> {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let prediction = state.by_selection.get(key)?;
        let age = executed_at.as_millisecond() - prediction.at.as_millisecond();
        if age <= 0 {
            return None;
        }
        let prediction = state.by_selection.remove(key)?;
        (age <= MAX_AGE_MS).then_some(prediction)
    }

    pub fn observe_sale(&self, sale: &GiftOrder) {
        if sale.kind != GiftOrderKind::Executed || sale.price.decimal() <= Decimal::ZERO {
            return;
        }
        let (GiftTarget::Gift { gift }, Some(executed_at)) = (&sale.target, sale.executed_at)
        else {
            return;
        };
        let Some(key) = Key::new(&gift.collection_id, &sale.book.currency_id, &gift.traits) else {
            return;
        };
        let Some(prediction) = self.match_later_sale(&key, executed_at) else {
            return;
        };
        let price = sale.price.decimal();
        let percent = |estimate: &Amount| {
            (estimate.decimal() - price)
                .abs()
                .checked_div(price)
                .and_then(|ratio| ratio.checked_mul(Decimal::ONE_HUNDRED))
                .map(|value| value.round_dp(6))
        };
        if let (Some(floor_error), Some(mark_error)) =
            (percent(&prediction.floor), percent(&prediction.mark))
        {
            tracing::info!(
                currency = %key.currency,
                collection = %key.collection,
                predicted_at = %prediction.at,
                sold_at = %executed_at,
                actual = %sale.price,
                floor = %prediction.floor,
                sales_mark = %prediction.mark,
                floor_error_pct = %floor_error,
                sales_error_pct = %mark_error,
                "valuation comparison"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_uses_only_later_sales_and_consumes_each_prediction_once() {
        let comparison = Comparison::default();
        let key = Key {
            collection: "collection".into(),
            currency: "GRAM".into(),
            model: "model".into(),
            backdrop: "backdrop".into(),
            pattern: Some("pattern".into()),
        };
        let at = |ms| Timestamp::from_millisecond(ms).unwrap();
        let predict = |time, floor| Prediction {
            at: at(time),
            floor,
            mark: "12".into(),
        };
        comparison.insert(key.clone(), predict(1000, "10".into()));
        comparison.insert(key.clone(), predict(2000, "11".into()));
        assert!(comparison.match_later_sale(&key, at(1000)).is_none());
        assert!(comparison.match_later_sale(&key, at(500)).is_none());
        let out = comparison.match_later_sale(&key, at(3000)).unwrap();
        assert_eq!(out.floor.as_str(), "10");
        assert!(comparison.match_later_sale(&key, at(3001)).is_none());
        comparison.insert(key.clone(), predict(4000, "12".into()));
        assert!(
            comparison
                .match_later_sale(&key, at(4001 + MAX_AGE_MS))
                .is_none()
        );
    }
}
