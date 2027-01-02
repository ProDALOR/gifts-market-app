//! Live slice and catalog computation; subscriber registration belongs to the actor.
use super::{DataUpdate, QueryFeed};
use crate::error::DataError;
use crate::{orderbooks::handle::OrderbooksHandle, runtime::ActorEnvironment};
use market_hub_protocol::wire as w;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Status;
struct Completion {
    sender: watch::Sender<DataUpdate>,
    stop: CancellationToken,
}
impl Completion {
    fn new(feed: &QueryFeed) -> Self {
        Self {
            sender: feed.sender.clone(),
            stop: feed.stop.clone(),
        }
    }
    fn finish(&mut self, error: DataError) {
        // A receiver can retry as soon as it sees the terminal update.
        self.stop.cancel();
        if !matches!(*self.sender.borrow(), DataUpdate::Error(_)) {
            self.sender.send_replace(DataUpdate::Error(error));
        }
    }
}
/// Coalesce data changes without retaining a producer after cancellation or receiver loss.
async fn wait_for_change(
    changed: &mut watch::Receiver<u64>,
    stop: &CancellationToken,
    sender: &watch::Sender<DataUpdate>,
) -> Result<bool, DataError> {
    tokio::select! { biased;
        _ = stop.cancelled() => return Ok(false),
        _ = sender.closed() => return Ok(false),
        result = changed.changed() => result.map_err(|_| Status::unavailable("Market updates stopped"))?,
    }
    tokio::select! { biased;
        _ = stop.cancelled() => Ok(false),
        _ = sender.closed() => Ok(false),
        _ = tokio::time::sleep(Duration::from_millis(100)) => Ok(true),
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        self.finish(Status::unavailable("Live subscription stopped").into());
    }
}
/// Catalog notifications use the replica's metadata clock, never order-price or freshness ticks.
pub(super) fn start_catalog(
    environment: &ActorEnvironment,
    feed: &QueryFeed,
    catalog: crate::catalog::handle::CatalogHandle,
    ids: Vec<market_gifts_hub::input::CollectionRef>,
    reader: market_replica::ReplicaReader,
) {
    let sender = feed.sender.clone();
    let stop = feed.stop.clone();
    let completion = Completion::new(feed);
    let work = async move {
        let mut completion = completion;
        let mut changed = reader.changes();
        let work = async {
            let mut previous = None;
            let mut revision = None;
            loop {
                if stop.is_cancelled() || sender.is_closed() {
                    return Ok(());
                }
                changed.borrow_and_update();
                let current = (
                    reader.metadata_revision(&[
                        w::EntityKind::ItemType,
                        w::EntityKind::AttributeOption,
                        w::EntityKind::Venue,
                        w::EntityKind::Currency,
                    ])?,
                    reader.directory_revision()?,
                );
                if revision != Some(current) {
                    let versions = tokio::select! { biased;
                        _ = stop.cancelled() => return Ok::<(), DataError>(()),
                        _ = sender.closed() => return Ok(()),
                        result = catalog.versions(ids.clone()) => result?,
                    };
                    if previous.as_ref() != Some(&versions) {
                        previous = Some(versions.clone());
                        sender.send_replace(DataUpdate::Catalog(versions));
                    }
                    revision = Some(current);
                }
                if !wait_for_change(&mut changed, &stop, &sender).await? {
                    return Ok(());
                }
            }
        };
        if let Err(error) = work.await {
            completion.finish(error);
        }
    };
    environment.jobs.spawn_on(work, &environment.runtime);
}

pub(super) fn start_orders(
    environment: &ActorEnvironment,
    feed: &QueryFeed,
    orders: OrderbooksHandle,
    request: crate::query::OrderQuery,
    read: market_replica::RangeRequest,
    reader: market_replica::ReplicaReader,
) {
    // Re-read from the requested start up to the original limit. The previous
    // page end is a continuation for clients, never a fence for future updates.
    let sender = feed.sender.clone();
    let stop = feed.stop.clone();
    let completion = Completion::new(feed);
    let work = async move {
        let mut completion = completion;
        let mut changed = reader.changes();
        let work = async {
            let periodic = request.history() && reader.history_updates_independently();
            let mut refresh = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                if stop.is_cancelled() || sender.is_closed() {
                    return Ok(());
                }
                changed.borrow_and_update();
                let current = orders.revision(&reader, &request)?;
                let published = match &*sender.borrow() {
                    DataUpdate::Orders { version, .. } => Some(*version),
                    DataUpdate::Connecting => None,
                    _ => return Ok(()),
                };
                let due = periodic && tokio::time::Instant::now() >= refresh;
                if due || published != Some(current) {
                    let next = tokio::select! {biased;
                        _ = stop.cancelled() => return Ok(()),
                        _ = sender.closed() => return Ok(()),
                        result = orders.range_wait(request.clone(), read.clone()) => result?,
                    };
                    refresh = tokio::time::Instant::now() + Duration::from_secs(60);
                    super::types::publish_orders(
                        &sender,
                        DataUpdate::Orders {
                            version: next.version,
                            observed: next.observed,
                            result: Arc::new(next.read.result),
                        },
                    );
                }
                tokio::select! {
                    result = wait_for_change(&mut changed, &stop, &sender) => if !result? { return Ok(()); },
                    _ = tokio::time::sleep_until(refresh), if periodic => {}
                }
            }
        };
        if let Err(error) = work.await {
            completion.finish(error);
        }
    };
    environment.jobs.spawn_on(work, &environment.runtime);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn a_panicking_producer_retires_its_feed_and_releases_capacity() {
        let (sender, updates) = watch::channel(DataUpdate::Connecting);
        let feed = QueryFeed {
            sender,
            stop: CancellationToken::new(),
        };
        let completion = Completion::new(&feed);
        assert!(
            tokio::spawn(async move {
                let _completion = completion;
                panic!("simulated producer failure");
            })
            .await
            .unwrap_err()
            .is_panic()
        );
        assert!(!feed.reusable());
        assert!(matches!(*updates.borrow(), DataUpdate::Error(_)));
    }
}
