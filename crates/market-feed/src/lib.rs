//! Bounded observed activity. Ingestion is independent of query enrichment and replication.
mod history;
mod interesting;
mod project;
mod quotes;
mod types;
mod valuation;
use market_hub_protocol::wire as w;
use market_replica::{EntityChanges, ReplicaReader};
use std::collections::HashSet;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
pub use types::*;

#[derive(Debug, Clone, Copy)]
pub struct FeedConfig {
    pub max_events: usize,
    pub max_bytes: usize,
    pub retention: Duration,
    pub max_watches: usize,
}
impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            max_events: 4096,
            max_bytes: 16 * 1024 * 1024,
            retention: Duration::from_secs(30 * 60),
            max_watches: 32,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedError {
    Invalid(&'static str),
    Restart,
    Capacity,
    Stopped,
}
impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(message) => message,
            Self::Restart => "Activity history changed or expired; restart the feed",
            Self::Capacity => "Feed capacity reached",
            Self::Stopped => "Activity service stopped",
        })
    }
}
impl std::error::Error for FeedError {}
struct Shared {
    reader: ReplicaReader,
    history: Mutex<history::History>,
    interesting: interesting::InterestingWatches,
    changed: watch::Sender<bool>,
    stopped: CancellationToken,
    watches: Arc<Semaphore>,
    valued: watch::Sender<()>,
    valuation: market_valuation::ValuationHandle,
}
#[derive(Clone)]
pub struct FeedHandle(Arc<Shared>);
pub struct FeedTask {
    handle: FeedHandle,
    changes: broadcast::Receiver<EntityChanges>,
    reader: ReplicaReader,
    initial_view: Option<ReplicaReader>,
    collections: HashSet<String>,
    baseline: Option<market_replica::ChangeCheckpoint>,
}
pub struct FeedService {
    pub handle: FeedHandle,
    pub task: FeedTask,
}
impl FeedService {
    /// Construct once outside HTTP workers, before replication starts.
    pub fn new(
        reader: ReplicaReader,
        valuation: market_valuation::ValuationHandle,
        config: FeedConfig,
    ) -> Result<Self, FeedError> {
        if config.max_events == 0
            || config.max_bytes == 0
            || config.retention.is_zero()
            || config.max_watches == 0
        {
            return Err(FeedError::Invalid("Feed limits must be positive"));
        }
        let changes = reader.entity_changes();
        // Capture the startup watermark before Watch starts. The task may be
        // scheduled after the active baseline and its first updates are queued.
        let initial_view = reader.snapshot_if_published().map_err(|error| {
            tracing::error!(%error,"activity startup view failed");
            FeedError::Stopped
        })?;
        let handle = FeedHandle(Arc::new(Shared {
            reader: reader.clone(),
            history: Mutex::new(history::History::new(config)),
            interesting: Default::default(),
            changed: watch::channel(false).0,
            stopped: CancellationToken::new(),
            watches: Arc::new(Semaphore::new(config.max_watches)),
            valued: watch::channel(()).0,
            valuation,
        }));
        Ok(Self {
            task: FeedTask {
                handle: handle.clone(),
                changes,
                reader,
                initial_view,
                collections: HashSet::new(),
                baseline: None,
            },
            handle,
        })
    }
}
impl Drop for FeedTask {
    fn drop(&mut self) {
        self.handle.0.stopped.cancel();
        self.handle.0.watches.close();
    }
}
impl FeedTask {
    pub async fn run(mut self, stop: CancellationToken) -> Result<(), FeedError> {
        let (queue, pending) = mpsc::channel(4);
        let handle = self.handle.clone();
        tokio::select! { biased;
            result = self.ingest(&stop, queue) => result,
            () = handle.value_pending(pending, &stop) => Ok(()),
        }
    }
    async fn ingest(
        &mut self,
        stop: &CancellationToken,
        queue: mpsc::Sender<valuation::Pending>,
    ) -> Result<(), FeedError> {
        let initial_view = self.initial_view.take();
        self.read_baseline(stop, initial_view).await?;
        let mut valuation_epoch = stop.child_token();
        loop {
            let change = tokio::select! {biased;
                _=stop.cancelled()=>return Ok(()),
                change=self.changes.recv()=>change,
            };
            match change {
                Ok(EntityChanges::Baseline {
                    checkpoint,
                    collections,
                }) => {
                    if self
                        .baseline
                        .is_some_and(|baseline| checkpoint.sequence <= baseline.sequence)
                    {
                        continue;
                    }
                    if self.baseline.is_some() {
                        valuation_epoch.cancel();
                        valuation_epoch = stop.child_token();
                        self.reset_history()?;
                    }
                    self.collections = collections
                        .iter()
                        .filter_map(|entity| match entity.entity.as_ref()? {
                            w::entity::Entity::ItemType(item)
                                if market_gifts_hub::is_gift(item) =>
                            {
                                Some(item.id.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    // Keep the buffered Watch deliveries after this exact catalog checkpoint.
                    self.baseline = Some(checkpoint);
                    self.handle.0.changed.send_replace(true);
                }
                Ok(EntityChanges::Reset { checkpoint }) => {
                    if self
                        .baseline
                        .is_some_and(|baseline| checkpoint.sequence <= baseline.sequence)
                    {
                        continue;
                    }
                    valuation_epoch.cancel();
                    valuation_epoch = stop.child_token();
                    self.rebaseline(stop).await?;
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "activity source lagged; resetting bounded feed history"
                    );
                    valuation_epoch.cancel();
                    valuation_epoch = stop.child_token();
                    self.rebaseline(stop).await?;
                }
                Err(broadcast::error::RecvError::Closed) => return Err(FeedError::Stopped),
                Ok(EntityChanges::Batch {
                    checkpoint,
                    observed_at,
                    observed_at_ms,
                    changes,
                }) => {
                    let Some(baseline) = self.baseline else {
                        self.rebaseline(stop).await?;
                        continue;
                    };
                    // The pinned baseline may already cover buffered changes, including older datasets.
                    if checkpoint.sequence <= baseline.sequence {
                        continue;
                    }
                    if !baseline.identity.same_dataset(checkpoint.identity) {
                        valuation_epoch.cancel();
                        valuation_epoch = stop.child_token();
                        self.rebaseline(stop).await?;
                        continue;
                    }
                    let identity = checkpoint.identity;
                    // Catalog transitions update the domain boundary without scanning orders.
                    let mut removed = HashSet::new();
                    for change in changes.iter() {
                        if let Some(w::entity::Entity::ItemType(item)) =
                            change.before.as_ref().and_then(|row| row.entity.as_ref())
                            && self.collections.remove(&item.id)
                        {
                            removed.insert(item.id.clone());
                        }
                        if let Some(w::entity::Entity::ItemType(item)) =
                            change.after.as_ref().and_then(|row| row.entity.as_ref())
                            && market_gifts_hub::is_gift(item)
                        {
                            self.collections.insert(item.id.clone());
                        }
                    }
                    // Project outside the history lock. No media or valuation in ingestion.
                    let events: Vec<_> = changes
                        .iter()
                        .filter(|change| {
                            let entity = change.after.as_ref().or(change.before.as_ref());
                            match entity.and_then(|row| row.entity.as_ref()) {
                                Some(w::entity::Entity::Order(order)) => {
                                    order.book.as_ref().is_some_and(|book| {
                                        self.collections.contains(&book.item_type_id)
                                            || removed.contains(&book.item_type_id)
                                    })
                                }
                                _ => false,
                            }
                        })
                        .filter_map(|change| {
                            project::activity(change, identity, observed_at, observed_at_ms)
                        })
                        .collect();
                    if stop.is_cancelled() {
                        return Ok(());
                    }
                    let mut history = self
                        .handle
                        .0
                        .history
                        .lock()
                        .map_err(|_| FeedError::Stopped)?;
                    self.baseline = Some(checkpoint);
                    let events: Vec<_> = events
                        .into_iter()
                        .filter_map(|event| history.record(event))
                        .collect();
                    drop(history);
                    if !events.is_empty() {
                        for event in events
                            .iter()
                            .filter(|event| event.kind == ActivityKind::Sold)
                        {
                            self.handle.0.valuation.observe_sale(&event.order);
                        }
                        self.handle
                            .queue_valuations(&queue, events, &valuation_epoch);
                        self.handle.0.changed.send_replace(true);
                    }
                }
            }
        }
    }
    fn reset_history(&self) -> Result<(), FeedError> {
        let retired = {
            let mut history = self
                .handle
                .0
                .history
                .lock()
                .map_err(|_| FeedError::Stopped)?;
            self.handle.0.changed.send_replace(false);
            history.reset()
        };
        drop(retired);
        Ok(())
    }

    async fn rebaseline(&mut self, stop: &CancellationToken) -> Result<(), FeedError> {
        self.reset_history()?;
        self.changes = self.reader.entity_changes();
        let view = self.reader.snapshot_if_published().map_err(|error| {
            tracing::error!(%error,"activity catalog baseline failed");
            FeedError::Stopped
        })?;
        self.read_baseline(stop, view).await
    }

    async fn read_baseline(
        &mut self,
        stop: &CancellationToken,
        view: Option<ReplicaReader>,
    ) -> Result<(), FeedError> {
        if stop.is_cancelled() {
            return Ok(());
        }
        let baseline = if let Some(view) = view {
            let reader = view.with_cancellation(stop.clone());
            let result =
                tokio::task::spawn_blocking(move || -> Result<_, market_replica::SnapshotError> {
                    Ok((
                        reader.change_checkpoint()?,
                        market_replica::catalog_read::entities(
                            &reader,
                            w::EntityKind::ItemType,
                            None,
                        )?,
                    ))
                })
                .await
                .map_err(|_| FeedError::Stopped)?;
            if stop.is_cancelled() {
                return Ok(());
            }
            Some(result.map_err(|error| {
                tracing::error!(%error,"activity catalog baseline failed");
                FeedError::Stopped
            })?)
        } else {
            None
        };
        self.baseline = baseline.as_ref().map(|(identity, _)| *identity);
        self.collections = baseline
            .into_iter()
            .flat_map(|(_, items)| items)
            .filter_map(|entity| match entity {
                w::entity::Entity::ItemType(item) if market_gifts_hub::is_gift(&item) => {
                    Some(item.id)
                }
                _ => None,
            })
            .collect();
        self.handle.0.changed.send_replace(true);
        Ok(())
    }
}
impl FeedHandle {
    pub async fn query(&self, query: FeedQuery) -> Result<FeedPage, FeedError> {
        query.validate_resolved()?;
        if query.filters.interesting_only {
            let refresh = self.0.interesting.join(&query)?;
            let (page, _) = refresh.read(self, &query, true).await?;
            return Ok(page.as_ref().clone());
        }
        self.read(&query, query.after).await
    }
    async fn ready(&self) -> Result<(), FeedError> {
        if self.0.stopped.is_cancelled() {
            return Err(FeedError::Stopped);
        }
        if *self.0.changed.borrow() {
            return Ok(());
        }
        let mut ready = self.0.changed.subscribe();
        loop {
            if self.0.stopped.is_cancelled() {
                return Err(FeedError::Stopped);
            }
            if *ready.borrow_and_update() {
                return Ok(());
            }
            tokio::select! {biased;
                _=self.0.stopped.cancelled()=>return Err(FeedError::Stopped),
                result=ready.changed()=>result.map_err(|_|FeedError::Stopped)?,
            }
        }
    }
    async fn page(
        &self,
        query: &FeedQuery,
        after: Option<FeedCursor>,
    ) -> Result<FeedPage, FeedError> {
        self.ready().await?;
        self.0
            .history
            .lock()
            .map_err(|_| FeedError::Stopped)?
            .query_after(query, after)
    }

    async fn wait_for_page_values(
        &self,
        events: &[Arc<Activity>],
        include_bids: bool,
        deadline: tokio::time::Instant,
    ) -> Result<(), FeedError> {
        // Wait briefly for already queued results. Query clients never start valuation work.
        tokio::select! { biased;
            _ = self.0.stopped.cancelled() => Err(FeedError::Stopped),
            _ = tokio::time::timeout_at(deadline, self.wait_for_valuations(events, include_bids)) => Ok(()),
        }
    }

    fn validate_page(&self, cursor: FeedCursor) -> Result<(), FeedError> {
        if self.0.stopped.is_cancelled() {
            return Err(FeedError::Stopped);
        }
        self.0
            .history
            .lock()
            .map_err(|_| FeedError::Stopped)?
            .validate_current(cursor)
    }

    async fn read(
        &self,
        query: &FeedQuery,
        after: Option<FeedCursor>,
    ) -> Result<FeedPage, FeedError> {
        let page = self.page(query, after).await?;
        if query.include_valuation {
            self.wait_for_page_values(
                &page.events,
                false,
                tokio::time::Instant::now() + valuation::VALUATION_BUDGET,
            )
            .await?;
        }
        self.validate_page(page.cursor)?;
        Ok(page)
    }

    pub async fn watch(&self, query: FeedQuery) -> Result<FeedWatch, FeedError> {
        if self.0.stopped.is_cancelled() {
            return Err(FeedError::Stopped);
        }
        query.validate_resolved()?;
        if query.before.is_some() {
            return Err(FeedError::Invalid(
                "Watch supports forward resume, not before",
            ));
        }
        let permit = self
            .0
            .watches
            .clone()
            .try_acquire_owned()
            .map_err(|_| FeedError::Capacity)?;
        // Subscribe before the first read so changes during query/enrichment remain observable.
        let changed = self.0.changed.subscribe();
        let (current, interesting) = if query.filters.interesting_only {
            let refresh = self.0.interesting.join(&query)?;
            let (page, next) = refresh.read(self, &query, false).await?;
            (page, Some((refresh, next)))
        } else {
            (Arc::new(self.page(&query, query.after).await?), None)
        };
        Ok(FeedWatch {
            handle: self.clone(),
            interesting,
            // On the initial page "more" points backwards. Only a forward
            // resume can have unread events at the head.
            pending_read: query.after.is_some() && current.more,
            query,
            current,
            changed,
            _permit: permit,
        })
    }
}
pub struct FeedWatch {
    handle: FeedHandle,
    query: FeedQuery,
    current: Arc<FeedPage>,
    pending_read: bool,
    interesting: Option<(Arc<interesting::InterestingRefresh>, tokio::time::Instant)>,
    changed: watch::Receiver<bool>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}
impl FeedWatch {
    pub fn current(&self) -> &FeedPage {
        &self.current
    }
    pub fn shared_page(&self) -> Arc<FeedPage> {
        self.current.clone()
    }
    async fn coalesce(&self) -> Result<(), FeedError> {
        tokio::select! {biased;
            _=self.handle.0.stopped.cancelled()=>Err(FeedError::Stopped),
            _=tokio::time::sleep(Duration::from_millis(100))=>Ok(()),
        }
    }
    pub async fn changed(&mut self) -> Result<&FeedPage, FeedError> {
        if let Some((refresh, next)) = &mut self.interesting {
            loop {
                tokio::select! {biased;
                    _=self.handle.0.stopped.cancelled()=>return Err(FeedError::Stopped),
                    _=tokio::time::sleep_until(*next)=>{},
                }
                let (page, next_refresh) = refresh.read(&self.handle, &self.query, false).await?;
                *next = next_refresh;
                if page.cursor.epoch != self.current.cursor.epoch
                    || !page.events.iter().map(|e| e.id).eq(self
                        .current
                        .events
                        .iter()
                        .map(|e| e.id))
                {
                    self.current = page;
                    return Ok(&self.current);
                }
            }
        }
        loop {
            if !self.pending_read {
                tokio::select! { biased;
                    _ = self.handle.0.stopped.cancelled() => return Err(FeedError::Stopped),
                    result = self.changed.changed() => result.map_err(|_| FeedError::Stopped)?,
                }
                // changed() acknowledges the notification. Cancellation during
                // coalescing or readiness must leave the read owed to our caller.
                self.pending_read = true;
                self.coalesce().await?;
            }
            self.changed.borrow_and_update();
            let page = self
                .handle
                .page(&self.query, Some(self.current.cursor))
                .await?;
            self.pending_read = page.more;
            if page.cursor != self.current.cursor || !page.events.is_empty() {
                self.current = Arc::new(page);
                return Ok(&self.current);
            }
        }
    }
}
#[cfg(test)]
mod tests;
