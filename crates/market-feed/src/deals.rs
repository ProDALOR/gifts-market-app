//! Periodic snapshots of eligible asks. The activity stream remains append-only for normal watches.
use crate::{Activity, FeedError, FeedValuation};
use market_gifts::GiftOrderKind;
use market_hub_protocol::wire as w;
use market_replica::ReplicaReader;
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

pub(crate) fn next_refresh() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

pub(crate) fn below_estimate(event: &Activity) -> bool {
    matches!(
        event.valuation.get(),
        Some(FeedValuation::Value { discount_percent, .. }) if Decimal::from_str_exact(discount_percent).is_ok_and(|discount| discount > Decimal::ZERO)
    )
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
