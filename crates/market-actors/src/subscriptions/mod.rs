//! Per-caller subscription leases and deduplicated live orderbook feeds.
pub(crate) mod messages;
mod producer;
mod types;
use crate::{
    catalog::handle::CatalogHandle,
    orderbooks::handle::OrderbooksHandle,
    runtime::{ActorEnvironment, capacity},
};
use actix::prelude::*;
use messages::{SubscribeCatalog, WatchOrders};

use crate::error::DataError;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::watch;
use tonic::Status;
pub use types::{DataSubscription, DataUpdate, DataWatch};
use types::{FeedSpec, OrdersFeed, QueryFeed, QueryKey};

pub(crate) struct MarketSubscriptionsActor {
    environment: ActorEnvironment,
    orders: OrderbooksHandle,
    catalog: CatalogHandle,
    reader: market_replica::ReplicaReader,
    limit: usize,
    feeds: HashMap<QueryKey, Weak<QueryFeed>>,
}
impl MarketSubscriptionsActor {
    pub fn new(
        environment: ActorEnvironment,
        orders: OrderbooksHandle,
        catalog: CatalogHandle,
        reader: market_replica::ReplicaReader,
        limit: usize,
    ) -> Self {
        Self {
            environment,
            orders,
            catalog,
            reader,
            limit,
            feeds: HashMap::new(),
        }
    }
}
impl Actor for MarketSubscriptionsActor {
    type Context = Context<Self>;
    fn started(&mut self, ctx: &mut Self::Context) {
        self.environment.started(ctx);
    }
}
impl Drop for MarketSubscriptionsActor {
    fn drop(&mut self) {
        self.environment.stopped();
    }
}
impl Handler<WatchOrders> for MarketSubscriptionsActor {
    type Result = ResponseFuture<Result<DataWatch, DataError>>;
    fn handle(&mut self, message: WatchOrders, _: &mut Self::Context) -> Self::Result {
        let WatchOrders {
            request,
            read,
            cancel,
        } = message;
        if cancel.is_cancelled() {
            return Box::pin(async { Err(DataError::unavailable("Watch cancelled")) });
        }
        let reader = self.reader.clone();
        let orders = self.orders.clone();
        let stop = self.environment.stop.clone();
        // Admit once, before starting any reads. Every caller owns its own receiver and lease.
        let pending = self.register(FeedSpec::Orders(Box::new(OrdersFeed {
            request: request.clone(),
            read,
        })));
        Box::pin(async move {
            let mut watch = pending?;
            let mut changes = reader.changes();
            let minimum = reader.generation()?;
            loop {
                changes.borrow_and_update();
                let initial = watch.updates.borrow_and_update().clone();
                match &initial {
                    DataUpdate::Error(error) => return Err(error.clone()),
                    DataUpdate::Orders {
                        version, observed, ..
                    } if *observed >= minimum
                        || *version == orders.revision(&reader, &request)? =>
                    {
                        watch.initial = initial;
                        return Ok(watch);
                    }
                    _ => {}
                }
                // A busy book can advance again during a read. A baseline taken after
                // joining is sufficient. An empty book can also revert to its old revision.
                tokio::select! { biased;
                    _ = stop.cancelled() => return Err(DataError::unavailable("Market subscriptions are stopping")),
                    _ = cancel.cancelled() => return Err(DataError::unavailable("Watch cancelled")),
                    result = watch.updates.changed() => result.map_err(|_| DataError::unavailable("Watch initialization stopped"))?,
                    result = changes.changed(), if matches!(initial,DataUpdate::Orders{..}) => result.map_err(|_| DataError::unavailable("Market updates stopped"))?,
                }
            }
        })
    }
}
impl Handler<SubscribeCatalog> for MarketSubscriptionsActor {
    type Result = Result<DataWatch, Status>;
    fn handle(&mut self, mut message: SubscribeCatalog, _: &mut Self::Context) -> Self::Result {
        if message.0.len() > 8 {
            return Err(Status::invalid_argument("Watch at most eight collections"));
        }
        message.0.sort();
        message.0.dedup();
        self.register(FeedSpec::Catalog(message.0))
    }
}
impl MarketSubscriptionsActor {
    fn register(&mut self, spec: FeedSpec) -> Result<DataWatch, Status> {
        if self.environment.stop.is_cancelled() {
            return Err(Status::unavailable("Market subscriptions are stopping"));
        }
        let key = match &spec {
            FeedSpec::Catalog(ids) => QueryKey::Catalog(ids.clone()),
            FeedSpec::Orders(selection) => range_key(&selection.request, &selection.read),
        };
        if let Some(feed) = self
            .feeds
            .get(&key)
            .and_then(Weak::upgrade)
            .filter(|feed| feed.reusable())
        {
            return Ok(DataWatch::new(feed));
        }
        // Shared joins stay O(1); new producers prune weak entries before admission.
        self.feeds
            .retain(|_, entry| entry.upgrade().is_some_and(|feed| feed.reusable()));
        if self.feeds.len() >= self.limit {
            return Err(capacity());
        }
        let (sender, _updates) = watch::channel(DataUpdate::Connecting);
        let feed = Arc::new(QueryFeed {
            sender,
            stop: self.environment.stop.child_token(),
        });
        // The initial receiver exists before the producer can observe channel closure.
        match spec {
            FeedSpec::Orders(selection) => producer::start_orders(
                &self.environment,
                &feed,
                self.orders.clone(),
                selection.request,
                selection.read,
                self.reader.clone(),
            ),
            FeedSpec::Catalog(ids) => producer::start_catalog(
                &self.environment,
                &feed,
                self.catalog.clone(),
                ids,
                self.reader.clone(),
            ),
        }
        self.feeds.insert(key, Arc::downgrade(&feed));
        Ok(DataWatch::new(feed))
    }
}

fn range_key(request: &crate::query::OrderQuery, read: &market_replica::RangeRequest) -> QueryKey {
    QueryKey::Range {
        selection: request.selection_key(),
        read: Box::new(read.clone()),
    }
}

#[cfg(test)]
mod tests;
