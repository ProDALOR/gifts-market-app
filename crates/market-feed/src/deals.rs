//! Periodic snapshots of eligible asks. The activity stream remains append-only for normal watches.
use crate::{Activity, FeedError, FeedFilters, FeedHandle, FeedPage, FeedQuery, FeedValuation};
use market_gifts::{GiftOrderKind, GiftTarget};
use market_hub_protocol::wire as w;
use market_replica::ReplicaReader;
use rust_decimal::Decimal;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::Instant;

const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

type WatchKey = (u16, FeedFilters);

#[derive(Default)]
pub(crate) struct DealWatches(Mutex<HashMap<WatchKey, Weak<DealRefresh>>>);

impl DealWatches {
    pub(crate) fn join(&self, query: &FeedQuery) -> Result<Arc<DealRefresh>, FeedError> {
        fn canonical<T: Ord>(values: &mut Vec<T>) {
            values.sort_unstable();
            values.dedup();
        }

        let mut filters = query.filters.clone();
        canonical(&mut filters.collections);
        canonical(&mut filters.venues);
        canonical(&mut filters.currencies);
        canonical(&mut filters.kinds);
        canonical(&mut filters.models);
        canonical(&mut filters.backdrops);
        canonical(&mut filters.patterns);
        let key = (query.limit, filters);
        let mut watches = self.0.lock().map_err(|_| FeedError::Stopped)?;
        if let Some(refresh) = watches.get(&key).and_then(Weak::upgrade) {
            return Ok(refresh);
        }
        watches.retain(|_, weak| weak.strong_count() > 0);
        let refresh = Arc::new(DealRefresh::default());
        watches.insert(key, Arc::downgrade(&refresh));
        Ok(refresh)
    }
}

#[derive(Default)]
pub(crate) struct DealRefresh(tokio::sync::Mutex<Option<(Arc<FeedPage>, Instant)>>);

impl DealRefresh {
    /// The caller owns the work while it holds the lock. Aborting it releases
    /// the lock without replacing the previous snapshot or advancing its deadline.
    pub(crate) async fn read(
        &self,
        handle: &FeedHandle,
        query: &FeedQuery,
    ) -> Result<(Arc<FeedPage>, Instant), FeedError> {
        let mut snapshot = tokio::select! { biased;
            _ = handle.0.stopped.cancelled() => return Err(FeedError::Stopped),
            snapshot = self.0.lock() => snapshot,
        };
        if let Some((page, next)) = snapshot.as_ref()
            && Instant::now() < *next
            && handle
                .0
                .history
                .lock()
                .map_err(|_| FeedError::Stopped)?
                .validate_current(page.cursor)
                .is_ok()
        {
            return Ok((page.clone(), *next));
        }
        let page = Arc::new(handle.read(query, None).await?);
        let next = Instant::now() + REFRESH_INTERVAL;
        *snapshot = Some((page.clone(), next));
        Ok((page, next))
    }
}

pub(crate) fn below_estimate(event: &Activity) -> bool {
    matches!(
        event.valuation.get(),
        Some(FeedValuation::Value { discount_percent, .. }) if Decimal::from_str_exact(discount_percent).is_ok_and(|discount| discount > Decimal::ZERO)
    )
}

/// Choose the cheapest eligible quote per collectible and currency. Keep
/// chronological order for transport and prefer the newer event on a price tie.
pub(crate) fn retain_cheapest(candidates: &mut Vec<Arc<Activity>>) {
    if candidates.len() < 2 {
        return;
    }
    let mut winners = HashMap::with_capacity(candidates.len());
    for (index, event) in candidates.iter().enumerate() {
        let order = &event.order;
        let GiftTarget::Gift { gift } = &order.target else {
            continue;
        };
        let key = (&order.book.collection_id, &gift.id, &order.book.currency_id);
        let price = order.price.decimal();
        let winner = winners.entry(key).or_insert((price, index));
        if price <= winner.0 {
            *winner = (price, index);
        }
    }
    let mut keep = vec![false; candidates.len()];
    for (_, index) in winners.into_values() {
        keep[index] = true;
    }
    let mut keep = keep.into_iter();
    candidates.retain(|_| keep.next().unwrap_or(false));
}

/// Compare with one live publication. Price, gift and venue must still describe the advertised quote.
pub(crate) fn retain_active(
    reader: &ReplicaReader,
    candidates: &mut Vec<Arc<Activity>>,
) -> Result<(), FeedError> {
    if candidates.is_empty() {
        return Ok(());
    }
    let current = reader
        .active_orders(
            candidates
                .iter()
                .map(|event| (event.order.book.venue_id.as_str(), event.order.id.as_str())),
        )
        .map_err(|_| FeedError::Capacity)?;
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let mut current = current.into_iter();
    candidates.retain(|event| {
        let active = current.next().flatten();
        let Some(w::entity::Entity::Order(raw)) =
            active.as_ref().and_then(|entity| entity.entity.as_ref())
        else {
            return false;
        };
        raw.mode == w::OrderMode::Ask as i32
            && raw.expires_at_ms.is_none_or(|expiry| expiry > now_ms)
            && Decimal::from_str_exact(&raw.price).ok() == Some(event.order.price.decimal())
            && market_gifts_hub::is_exhausted(raw).ok() == Some(false)
            && market_gifts_hub::order_ref(raw).is_ok_and(|order| {
                order.kind == GiftOrderKind::Ask
                    && order.book == event.order.book
                    && order.target == event.order.target
            })
    });
    Ok(())
}
