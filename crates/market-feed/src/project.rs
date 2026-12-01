use crate::*;
use market_gifts::{GiftOrderKind as K, GiftTarget};
use market_hub_protocol::wire as w;
// Allow for owned projection fields and a later cached estimate.
const ROW_OVERHEAD: usize = 2048;
fn project(entity: Option<&Arc<w::Entity>>) -> Option<market_gifts::GiftOrder> {
    match entity?.entity.as_ref()? {
        w::entity::Entity::Order(order) => {
            if market_gifts_hub::is_exhausted(order).ok()? {
                return None;
            }
            market_gifts_hub::order_ref(order).ok()
        }
        _ => None,
    }
}
pub(crate) fn activity(
    change: &market_replica::EntityChange,
    identity: market_replica::SnapshotIdentity,
    at: tokio::time::Instant,
    observed_at_ms: i64,
) -> Option<Activity> {
    let before = project(change.before.as_ref());
    let after = project(change.after.as_ref());
    if after.is_none()
        && change
            .after
            .as_ref()
            .is_some_and(|entity| match entity.entity.as_ref() {
                Some(w::entity::Entity::Order(order)) => {
                    !market_gifts_hub::is_exhausted(order).unwrap_or(false)
                }
                _ => true,
            })
    {
        return None;
    }
    let (kind, order) = match (before.as_ref(), after) {
        (_, Some(order)) if order.kind == K::Executed => (ActivityKind::Sold, order),
        (None, Some(order)) => (
            if order.kind == K::Bid {
                ActivityKind::BidPlaced
            } else {
                ActivityKind::Listed
            },
            order,
        ),
        (Some(old), Some(order)) if old.book != order.book || old.kind != order.kind => (
            if order.kind == K::Bid {
                ActivityKind::BidPlaced
            } else {
                ActivityKind::Listed
            },
            order,
        ),
        (Some(old), Some(order)) => {
            if old.price == order.price
                && old.quantity == order.quantity
                && old.target == order.target
                && old.expires_at == order.expires_at
            {
                return None;
            }
            let kind = if order.kind == K::Bid {
                ActivityKind::BidChanged
            } else if old.price != order.price {
                ActivityKind::Repriced
            } else {
                ActivityKind::Updated
            };
            (kind, order)
        }
        (Some(old), None) => (
            if old.kind == K::Bid {
                ActivityKind::BidRemoved
            } else {
                ActivityKind::Removed
            },
            old.clone(),
        ),
        _ => return None,
    };
    let strings = order.id.as_str().len()
        + order.book.venue_id.as_str().len()
        + order.book.collection_id.as_str().len()
        + order.book.currency_id.as_str().len()
        + order.market_url.as_ref().map_or(0, String::len);
    let traits = match &order.target {
        GiftTarget::Gift { gift } => {
            gift.id.as_str().len()
                + gift.traits.model.as_ref().map_or(0, |id| id.as_str().len())
                + gift
                    .traits
                    .backdrop
                    .as_ref()
                    .map_or(0, |id| id.as_str().len())
                + gift
                    .traits
                    .pattern
                    .as_ref()
                    .map_or(0, |id| id.as_str().len())
        }
        GiftTarget::Criteria { criteria } => {
            criteria
                .models
                .iter()
                .map(|id| id.as_str().len() + 32)
                .sum::<usize>()
                + criteria
                    .backdrops
                    .iter()
                    .map(|id| id.as_str().len() + 32)
                    .sum::<usize>()
                + criteria
                    .patterns
                    .iter()
                    .map(|id| id.as_str().len() + 32)
                    .sum::<usize>()
        }
        _ => 0,
    };
    Some(Activity {
        id: FeedCursor {
            epoch: uuid::Uuid::nil(),
            sequence: 0,
        },
        kind,
        previous_price: before
            .as_ref()
            .filter(|old| {
                matches!(kind, ActivityKind::Repriced | ActivityKind::BidChanged)
                    && old.price != order.price
            })
            .map(|old| old.price.clone()),
        order: Arc::new(order),
        observed_at: jiff::Timestamp::from_millisecond(observed_at_ms).ok()?,
        observation: (identity, at),
        bytes: ROW_OVERHEAD + strings + traits,
        inserted: tokio::time::Instant::now(),
        valuation: Default::default(),
    })
}
