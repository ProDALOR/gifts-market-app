//! Last published prices outlive the bounded event journal.
use crate::{Activity, ActivityKind as Kind};
use market_gifts::{OrderId, VenueId};
use rust_decimal::Decimal;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

const MAX_TRACKED_QUOTES: usize = 32_768;
const REPUBLISH_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const MIN_CHANGE: Decimal = Decimal::from_parts(2, 0, 0, false, 2);
type Key = (VenueId, OrderId);

struct Quote {
    price: Decimal,
    at: Instant,
}

#[derive(Default)]
pub(crate) struct Quotes {
    prices: HashMap<Arc<Key>, Quote>,
    age: BTreeSet<(Instant, Arc<Key>)>,
}

impl Quotes {
    pub(crate) fn should_publish(&mut self, event: &mut Activity) -> bool {
        match event.kind {
            Kind::Updated => return true,
            Kind::BidChanged if event.previous_price.is_none() => return true,
            _ => {}
        }
        let order = &event.order;
        let key = (order.book.venue_id.clone(), order.id.clone());
        if matches!(event.kind, Kind::Removed | Kind::BidRemoved | Kind::Sold) {
            if let Some((key, old)) = self.prices.remove_entry(&key) {
                self.age.remove(&(old.at, key));
            }
            return true;
        }

        let at = event.observation.1;
        let price = order.price.decimal();
        if let Some(previous) = event.previous_price.as_ref() {
            let tracked = self.prices.get(&key);
            let baseline = tracked.map_or_else(|| previous.decimal(), |quote| quote.price);
            if price == baseline {
                return false;
            }
            let material = (price - baseline).abs() > baseline * MIN_CHANGE;
            let due = tracked
                .is_some_and(|quote| at.saturating_duration_since(quote.at) >= REPUBLISH_AFTER);
            if !material && !due {
                // After start/eviction, seed from the observed before-image without scanning active books.
                if tracked.is_none() {
                    self.record(key, baseline, at);
                }
                return false;
            }
            event.previous_price = baseline.try_into().ok();
        }
        self.record(key, price, at);
        true
    }

    fn record(&mut self, key: Key, price: Decimal, at: Instant) {
        let key = if let Some((key, old)) = self.prices.remove_entry(&key) {
            self.age.remove(&(old.at, key.clone()));
            key
        } else {
            Arc::new(key)
        };
        self.age.insert((at, key.clone()));
        self.prices.insert(key, Quote { price, at });
        if self.prices.len() > MAX_TRACKED_QUOTES
            && let Some((_, key)) = self.age.pop_first()
        {
            self.prices.remove(&key);
        }
    }
}
