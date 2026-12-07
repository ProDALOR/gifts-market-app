//! Shared replacement snapshots for active quotes and qualifying sales.
use crate::{Activity, FeedError, FeedFilters, FeedHandle, FeedPage, FeedQuery, FeedValuation};
use market_gifts::{GiftOrderKind, GiftTarget};
use market_hub_protocol::wire as w;
use market_replica::{ReplicaReader, SnapshotIdentity};
use rust_decimal::Decimal;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::Instant;

const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const RECENT_SNAPSHOTS: usize = 8;

type WatchKey = FeedFilters;

#[derive(Default)]
pub(crate) struct InterestingWatches(Mutex<InterestingEntries>);

#[derive(Default)]
struct InterestingEntries {
    watches: HashMap<WatchKey, Weak<InterestingRefresh>>,
    recent: VecDeque<Arc<InterestingRefresh>>,
}

impl InterestingWatches {
    pub(crate) fn join(&self, query: &FeedQuery) -> Result<Arc<InterestingRefresh>, FeedError> {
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
        let key = filters;
        let mut entries = self.0.lock().map_err(|_| FeedError::Stopped)?;
        if let Some(refresh) = entries.watches.get(&key).and_then(Weak::upgrade) {
            return Ok(refresh);
        }
        entries.watches.retain(|_, weak| weak.strong_count() > 0);
        let refresh = Arc::new(InterestingRefresh::default());
        entries.watches.insert(key, Arc::downgrade(&refresh));
        Ok(refresh)
    }

    fn remember(&self, refresh: &Arc<InterestingRefresh>) -> Result<(), FeedError> {
        let mut entries = self.0.lock().map_err(|_| FeedError::Stopped)?;
        entries
            .recent
            .retain(|cached| !Arc::ptr_eq(cached, refresh));
        let evicted = if entries.recent.len() == RECENT_SNAPSHOTS {
            entries.recent.pop_front()
        } else {
            None
        };
        entries.recent.push_back(refresh.clone());
        drop(entries);
        drop(evicted);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct InterestingRefresh(tokio::sync::Mutex<Option<Candidates>>);

struct Candidates {
    page: FeedPage,
    next: Instant,
    value_deadline: Instant,
    rendered: Option<Rendered>,
}

struct Rendered {
    page: Arc<FeedPage>,
    revision: Option<SnapshotIdentity>,
    checked_at_ms: i64,
    expires_at_ms: Option<i64>,
}

impl InterestingRefresh {
    /// One-shot queries require the feed head. Watches coalesce new activity
    /// until their refresh deadline. Both share quote checks for the same book.
    pub(crate) async fn read(
        self: &Arc<Self>,
        handle: &FeedHandle,
        query: &FeedQuery,
        require_head: bool,
    ) -> Result<(Arc<FeedPage>, Instant), FeedError> {
        handle.ready().await?;
        let mut cached = tokio::select! { biased;
            _ = handle.0.stopped.cancelled() => return Err(FeedError::Stopped),
            value = self.0.lock() => value,
        };
        let reusable = if let Some(previous) = cached.as_ref()
            && Instant::now() < previous.next
        {
            let mut history = handle.0.history.lock().map_err(|_| FeedError::Stopped)?;
            history.validate_current(previous.page.cursor).is_ok()
                && (!require_head || history.at_head(previous.page.cursor))
        } else {
            false
        };
        if !reusable {
            let page = handle.page(query, None).await?;
            let prepared = Instant::now();
            *cached = Some(Candidates {
                page,
                next: prepared + REFRESH_INTERVAL,
                value_deadline: prepared + super::valuation::VALUATION_BUDGET,
                rendered: None,
            });
        }
        let cached = cached.as_mut().expect("candidates prepared");
        let mut reader = quote_snapshot(handle, &cached.page)?;
        let mut revision = quote_revision(reader.as_ref())?;
        let now = Instant::now();
        let mut now_ms = jiff::Timestamp::now().as_millisecond();
        let page = if let Some(rendered) = &cached.rendered
            && rendered.revision == revision
            && now_ms >= rendered.checked_at_ms
            && rendered.expires_at_ms.is_none_or(|expiry| now_ms < expiry)
            && rendered
                .page
                .events
                .iter()
                .all(|event| super::history::recent(event, now))
        {
            rendered.page.clone()
        } else {
            let mut page = cached.page.clone();
            page.events
                .retain(|event| super::history::recent(event, now));
            let mut expires_at_ms = retain_active(reader.as_ref(), &mut page.events, now_ms)?;
            // All readers of these candidates share one wait budget.
            if Instant::now() < cached.value_deadline
                && !page
                    .events
                    .iter()
                    .all(|event| event.valuation.get().is_some())
            {
                handle
                    .wait_for_page_values(&page.events, true, cached.value_deadline)
                    .await?;
                // Recheck from all candidates in case an earlier quote changed again.
                reader = quote_snapshot(handle, &cached.page)?;
                revision = quote_revision(reader.as_ref())?;
                now_ms = jiff::Timestamp::now().as_millisecond();
                let now = Instant::now();
                page.events.clone_from(&cached.page.events);
                page.events
                    .retain(|event| super::history::recent(event, now));
                expires_at_ms = retain_active(reader.as_ref(), &mut page.events, now_ms)?;
            }
            let complete = page
                .events
                .iter()
                .all(|event| event.valuation.get().is_some());
            page.events.retain(|event| qualifies(event));
            retain_cheapest(&mut page.events);
            let page = Arc::new(page);
            cached.rendered = complete.then(|| Rendered {
                page: page.clone(),
                revision,
                checked_at_ms: now_ms,
                expires_at_ms,
            });
            page
        };
        handle.validate_page(page.cursor)?;
        handle.0.interesting.remember(self)?;
        let limit = usize::from(query.limit);
        let page = if page.events.len() <= limit {
            page
        } else {
            Arc::new(FeedPage {
                events: page.events[page.events.len() - limit..].to_vec(),
                ..*page
            })
        };
        Ok((page, cached.next))
    }
}

fn quote_snapshot(
    handle: &FeedHandle,
    page: &FeedPage,
) -> Result<Option<ReplicaReader>, FeedError> {
    page.events
        .iter()
        .any(|event| event.order.kind != GiftOrderKind::Executed)
        .then(|| handle.0.reader.snapshot().map_err(|_| FeedError::Capacity))
        .transpose()
}

fn quote_revision(reader: Option<&ReplicaReader>) -> Result<Option<SnapshotIdentity>, FeedError> {
    reader
        .map(|reader| reader.snapshot_identity().map_err(|_| FeedError::Capacity))
        .transpose()
}

pub(crate) fn qualifies(event: &Activity) -> bool {
    const MIN_DIFFERENCE: Decimal = Decimal::from_parts(5, 0, 0, false, 2);
    let Some(FeedValuation::Value { estimate, .. }) = event.valuation.get() else {
        return false;
    };
    let estimate = estimate.decimal();
    let price = event.order.price.decimal();
    let difference = match event.order.kind {
        GiftOrderKind::Ask => estimate - price,
        GiftOrderKind::Bid | GiftOrderKind::Executed => price - estimate,
    };
    estimate > Decimal::ZERO && difference >= estimate * MIN_DIFFERENCE
}

/// Choose the cheapest eligible quote per collectible and currency. Keep
/// chronological order for transport and prefer the newer event on a price tie.
pub(crate) fn retain_cheapest(candidates: &mut Vec<Arc<Activity>>) {
    if candidates.len() < 2 {
        return;
    }
    let mut winners = HashMap::new();
    for (index, event) in candidates.iter().enumerate() {
        let order = &event.order;
        if order.kind != GiftOrderKind::Ask {
            continue;
        }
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
    let mut keep: Vec<_> = candidates
        .iter()
        .map(|event| event.order.kind != GiftOrderKind::Ask)
        .collect();
    for (_, index) in winners.into_values() {
        keep[index] = true;
    }
    let mut keep = keep.into_iter();
    candidates.retain(|_| keep.next().expect("one decision per candidate"));
}

/// Compare with one live publication. Price, gift and venue must still describe the advertised quote.
fn retain_active(
    reader: Option<&ReplicaReader>,
    candidates: &mut Vec<Arc<Activity>>,
    now_ms: i64,
) -> Result<Option<i64>, FeedError> {
    let Some(reader) = reader else {
        return Ok(None);
    };
    let quotes = candidates
        .iter()
        .filter(|event| event.order.kind != GiftOrderKind::Executed);
    let current = reader
        .active_orders(
            quotes.map(|event| (event.order.book.venue_id.as_str(), event.order.id.as_str())),
        )
        .map_err(|_| FeedError::Capacity)?;
    let mut current = current.into_iter();
    let mut expiry = None;
    candidates.retain(|event| {
        if event.order.kind == GiftOrderKind::Executed {
            return true;
        }
        let active = current.next().flatten();
        let Some(w::entity::Entity::Order(raw)) =
            active.as_ref().and_then(|entity| entity.entity.as_ref())
        else {
            return false;
        };
        let matches = raw.expires_at_ms.is_none_or(|expiry| expiry > now_ms)
            && Decimal::from_str_exact(&raw.price).ok() == Some(event.order.price.decimal())
            && market_gifts_hub::is_exhausted(raw).ok() == Some(false)
            && market_gifts_hub::order_ref(raw).is_ok_and(|order| {
                order.kind == event.order.kind
                    && order.book == event.order.book
                    && order.target == event.order.target
                    && order.quantity == event.order.quantity
            });
        if matches && let Some(at) = raw.expires_at_ms {
            expiry = Some(expiry.map_or(at, |previous: i64| previous.min(at)));
        }
        matches
    });
    Ok(expiry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_snapshots_evict_without_breaking_active_sharing() {
        let watches = InterestingWatches::default();
        let query = |index: u16| FeedQuery {
            filters: FeedFilters {
                collections: vec![market_gifts::CollectionId::try_from(index.to_string()).unwrap()],
                ..Default::default()
            },
            ..FeedQuery::default()
        };
        let active = watches.join(&query(1)).unwrap();
        watches.remember(&active).unwrap();
        let idle = watches.join(&query(2)).unwrap();
        watches.remember(&idle).unwrap();
        let idle_ref = Arc::downgrade(&idle);
        drop(idle);
        for limit in 3..=RECENT_SNAPSHOTS as u16 + 2 {
            let refresh = watches.join(&query(limit)).unwrap();
            watches.remember(&refresh).unwrap();
        }
        assert_eq!(watches.0.lock().unwrap().recent.len(), RECENT_SNAPSHOTS);
        assert!(idle_ref.upgrade().is_none());
        assert!(Arc::ptr_eq(&active, &watches.join(&query(1)).unwrap()));
    }
}
