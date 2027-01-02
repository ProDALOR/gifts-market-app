use crate::error::DataError;
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
#[derive(Clone)]
pub enum DataUpdate {
    Connecting,
    Catalog(market_gifts_hub::input::CatalogVersions),
    Orders {
        result: Arc<crate::OrderResult>,
        version: market_replica::ReadRevision,
        observed: u64,
    },
    Error(DataError),
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum QueryKey {
    Catalog(Vec<market_gifts_hub::input::CollectionRef>),
    Range {
        selection: Vec<u8>,
        read: Box<market_replica::RangeRequest>,
    },
}
pub(super) struct OrdersFeed {
    pub request: crate::query::OrderQuery,
    pub read: market_replica::RangeRequest,
}
pub(super) enum FeedSpec {
    Catalog(Vec<market_gifts_hub::input::CollectionRef>),
    Orders(Box<OrdersFeed>),
}
/// An immutable per-caller baseline, followed by coalesced updates from a shared producer.
/// Hold the lease while consuming updates. Process the current receiver value after the baseline.
pub struct DataWatch {
    pub lease: Arc<DataSubscription>,
    pub initial: DataUpdate,
    pub updates: watch::Receiver<DataUpdate>,
}
impl DataWatch {
    pub(super) fn new(feed: Arc<QueryFeed>) -> Self {
        let updates = feed.sender.subscribe();
        Self {
            lease: Arc::new(DataSubscription { _feed: feed }),
            initial: DataUpdate::Connecting,
            updates,
        }
    }
}
/// One caller's lease. Clones retain it; the final lease cancels the shared feed.
pub struct DataSubscription {
    pub(super) _feed: Arc<QueryFeed>,
}
pub(super) struct QueryFeed {
    pub sender: watch::Sender<DataUpdate>,
    pub stop: CancellationToken,
}
impl QueryFeed {
    pub fn reusable(&self) -> bool {
        !self.stop.is_cancelled()
            && !self.sender.is_closed()
            && !matches!(*self.sender.borrow(), DataUpdate::Error(_))
    }
}
impl Drop for QueryFeed {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Publish in observation order, including removals whose scoped revision can fall back to zero.
/// The channel is the sole authority for both the last state and its observation clock.
pub(super) fn publish_orders(sender: &watch::Sender<DataUpdate>, incoming: DataUpdate) -> bool {
    let DataUpdate::Orders {
        result,
        version,
        observed,
    } = incoming
    else {
        unreachable!("order update required")
    };
    sender.send_if_modified(|state| {
        if matches!(state, DataUpdate::Connecting) {
            *state = DataUpdate::Orders {
                result,
                version,
                observed,
            };
            return true;
        }
        let DataUpdate::Orders {
            result: previous,
            version: old,
            observed: clock,
        } = state
        else {
            return false;
        };
        if observed < *clock {
            return false;
        }
        let rows_changed = !Arc::ptr_eq(previous, &result) && **previous != *result;
        let changed = version != *old || rows_changed;
        if rows_changed {
            *previous = result;
        }
        *old = version;
        *clock = observed;
        changed
    })
}
