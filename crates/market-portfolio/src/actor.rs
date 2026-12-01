use crate::{
    service::{Action, Request},
    *,
};
use actix::prelude::*;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
struct View {
    tx: watch::Sender<Arc<PortfolioState>>,
    report: Option<Arc<InventoryValuation>>,
    version: Option<PortfolioVersion>,
    inventory: Option<Arc<InventorySnapshot>>,
    progress: usize,
    error: Option<String>,
    job: Option<SpawnHandle>,
    next_valuation: Option<NextValuation>,
    attempt: u64,
}
enum NextValuation {
    Cooldown(Instant),
    Retry(Instant),
}
impl View {
    fn due(&self) -> bool {
        self.job.is_none()
            && self.next_valuation.as_ref().is_none_or(|next| match next {
                NextValuation::Cooldown(at) | NextValuation::Retry(at) => Instant::now() >= *at,
            })
    }
}
#[derive(Default)]
struct Entry {
    inventory: Option<Arc<InventorySnapshot>>,
    inventory_id: u64,
    refresh_id: u64,
    refreshing: bool,
    last_check_finished: Option<Instant>,
    refresh_after: Option<jiff::Timestamp>,
    progress: PortfolioProgress,
    error: Option<String>,
    views: BTreeMap<market_gifts::CurrencyId, View>,
    used: u64,
}
impl Entry {
    fn evictable(&self, interval: Duration) -> bool {
        !self.refreshing
            && self
                .last_check_finished
                .is_none_or(|t| t.elapsed() >= interval)
            && self
                .views
                .values()
                .all(|v| v.tx.receiver_count() == 0 && v.due())
    }
    fn retained_gifts(&self, replacement: Option<usize>) -> usize {
        // Old reports pin their inventory until atomic valuation replacement.
        // Count each shared gift vector once, including retained generations.
        let mut seen = Vec::with_capacity(self.views.len() + 1);
        let retained = self
            .inventory
            .iter()
            .filter(|_| replacement.is_none())
            .chain(
                self.views
                    .values()
                    .filter_map(|view| view.inventory.as_ref()),
            );
        let mut count = replacement.unwrap_or(0);
        for inventory in retained {
            let key = Arc::as_ptr(&inventory.gifts);
            if !seen.contains(&key) {
                seen.push(key);
                count += inventory.gifts.len();
            }
        }
        count
    }
}
struct PortfolioActor<P, V> {
    provider: Arc<P>,
    valuation: Arc<V>,
    config: PortfolioConfig,
    invocations: market_invocations::Handle,
    entries: BTreeMap<UserId, Entry>,
    clock: u64,
    next: u64,
    stop: CancellationToken,
    closed: CancellationToken,
    fetch_slots: Arc<Semaphore>,
}
#[derive(Message)]
#[rtype(result = "()")]
struct Progress {
    user: UserId,
    refresh: u64,
    checked: usize,
    total: Option<usize>,
}
#[derive(Message)]
#[rtype(result = "()")]
struct Valued {
    user: UserId,
    currency: market_gifts::CurrencyId,
    generation: u64,
    attempt: u64,
    count: usize,
}

pub(crate) fn start<P: InventoryProvider, V: ValuationProvider>(
    provider: P,
    valuation: V,
    config: PortfolioConfig,
    invocations: market_invocations::Handle,
    stop: CancellationToken,
    closed: CancellationToken,
) -> PortfolioHandle {
    let mut context = Context::new();
    context.set_mailbox_capacity(config.max_requests);
    let slots = Arc::new(Semaphore::new(config.max_requests));
    let actor = PortfolioActor {
        provider: Arc::new(provider),
        valuation: Arc::new(valuation),
        config,
        invocations,
        entries: BTreeMap::new(),
        clock: 0,
        next: 0,
        stop: stop.clone(),
        closed: closed.clone(),
        fetch_slots: Arc::new(Semaphore::new(2)),
    };
    let address = context.run(actor);
    PortfolioHandle {
        address: address.recipient(),
        slots,
        stop,
        closed,
    }
}
impl<P: InventoryProvider, V: ValuationProvider> Actor for PortfolioActor<P, V> {
    type Context = Context<Self>;
    fn started(&mut self, ctx: &mut Self::Context) {
        ctx.spawn(
            self.stop
                .clone()
                .cancelled_owned()
                .into_actor(self)
                .map(|_, _, ctx| ctx.stop()),
        );
        ctx.spawn(
            {
                let calls = self.invocations.clone();
                async move { calls.closed().await }
            }
            .into_actor(self)
            .map(|_, _, ctx| ctx.stop()),
        );
        ctx.run_interval(Duration::from_secs(1), |actor, ctx| {
            let active: Vec<_> = actor
                .entries
                .iter()
                .filter(|(_, e)| !e.refreshing && e.error.is_none() && e.inventory.is_some())
                .flat_map(|(user, e)| {
                    e.views
                        .iter()
                        .filter(|(_, v)| v.tx.receiver_count() > 0 && v.due())
                        .map(|(c, _)| (*user, c.clone()))
                })
                .collect();
            for (user, currency) in active {
                actor.value(user, currency, ctx);
                actor.publish(user);
            }
        });
    }
    fn stopped(&mut self, _: &mut Self::Context) {
        self.closed.cancel();
    }
}
impl<P, V> Drop for PortfolioActor<P, V> {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}
impl<P: InventoryProvider, V: ValuationProvider> Handler<Request> for PortfolioActor<P, V> {
    type Result = ();
    fn handle(&mut self, request: Request, ctx: &mut Context<Self>) {
        if request.reply.is_closed() {
            return;
        }
        let result = self.request(&request.query, request.action, ctx);
        let _ = request.reply.send(result);
    }
}
impl<P: InventoryProvider, V: ValuationProvider> Handler<Progress> for PortfolioActor<P, V> {
    type Result = ();
    fn handle(&mut self, p: Progress, _: &mut Context<Self>) {
        if let Some(e) = self.entries.get_mut(&p.user)
            && e.refreshing
            && e.refresh_id == p.refresh
        {
            e.progress.stage = PortfolioStage::LoadingInventory;
            e.progress.checked = p.checked;
            e.progress.total = p.total;
            self.publish(p.user);
        }
    }
}
impl<P: InventoryProvider, V: ValuationProvider> Handler<Valued> for PortfolioActor<P, V> {
    type Result = ();
    fn handle(&mut self, p: Valued, _: &mut Context<Self>) {
        if let Some(e) = self.entries.get_mut(&p.user)
            && e.inventory_id == p.generation
            && !e.refreshing
            && let Some(v) = e.views.get_mut(&p.currency)
            && v.job.is_some()
            && v.attempt == p.attempt
        {
            v.progress = p.count;
            self.publish(p.user);
        }
    }
}
impl<P: InventoryProvider, V: ValuationProvider> PortfolioActor<P, V> {
    fn state(user: UserId, e: &Entry, v: &View) -> Arc<PortfolioState> {
        let mut progress = e.progress.clone();
        if !e.refreshing {
            progress.stage = if v.job.is_some() {
                PortfolioStage::Valuing
            } else if e.error.is_some() || v.error.is_some() {
                PortfolioStage::Failed
            } else if matches!(v.next_valuation, Some(NextValuation::Retry(_))) {
                PortfolioStage::Valuing
            } else if v.report.is_some() {
                PortfolioStage::Ready
            } else {
                PortfolioStage::Idle
            };
            progress.valued = v.progress;
            progress.collectibles = e.inventory.as_ref().map_or(0, |i| i.gifts.len());
        }
        let inventory = v.inventory.as_ref().map(|i| InventorySummary {
            checked_at: i.fetched_at,
            count: i.gifts.len(),
            scanned: i.gifts_scanned,
            regular: i.regular_gifts,
            skipped: i.skipped_count(),
            complete: i.completion == InventoryCompletion::Complete,
        });
        Arc::new(PortfolioState {
            user_id: user,
            refresh_id: e.refresh_id,
            progress,
            inventory,
            valuation: v.report.clone(),
            version: v.version.clone(),
            refresh_after: e.refresh_after,
            error: e.error.clone().or_else(|| v.error.clone()),
        })
    }
    fn publish(&self, user: UserId) {
        if let Some(e) = self.entries.get(&user) {
            for v in e.views.values() {
                let next = Self::state(user, e, v);
                v.tx.send_if_modified(|current| {
                    let same_report = match (&current.valuation, &next.valuation) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    };
                    if same_report
                        && current.refresh_id == next.refresh_id
                        && current.progress == next.progress
                        && current.inventory == next.inventory
                        && current.refresh_after == next.refresh_after
                        && current.error == next.error
                    {
                        return false;
                    }
                    *current = next;
                    true
                });
            }
        }
    }
    fn request(
        &mut self,
        q: &PortfolioQuery,
        action: Action,
        ctx: &mut Context<Self>,
    ) -> Result<watch::Receiver<Arc<PortfolioState>>, PortfolioError> {
        if self.stop.is_cancelled() {
            return Err(PortfolioError::Stopped);
        }
        if matches!(action, Action::Cached) {
            let entry = self
                .entries
                .get_mut(&q.user_id)
                .ok_or(PortfolioError::NotChecked)?;
            let view = entry
                .views
                .get(&q.currency_id)
                .ok_or(PortfolioError::NotChecked)?;
            self.clock = self.clock.saturating_add(1);
            entry.used = self.clock;
            return Ok(view.tx.subscribe());
        }
        if !self.entries.contains_key(&q.user_id) {
            if self.entries.len() >= self.config.cached_users {
                let oldest = self
                    .entries
                    .iter()
                    .filter(|(_, e)| e.evictable(self.config.refresh_interval))
                    .min_by_key(|(_, e)| e.used)
                    .map(|(u, _)| *u)
                    .ok_or(PortfolioError::Busy)?;
                self.entries.remove(&oldest);
            }
            self.entries.insert(q.user_id, Entry::default());
        }
        self.clock = self.clock.saturating_add(1);
        let e = self.entries.get_mut(&q.user_id).unwrap();
        e.used = self.clock;
        if !e.views.contains_key(&q.currency_id) {
            if e.views.len() >= 8 {
                let old = e
                    .views
                    .iter()
                    .find(|(_, v)| v.due() && v.tx.receiver_count() == 0)
                    .map(|(c, _)| c.clone())
                    .ok_or(PortfolioError::Busy)?;
                e.views.remove(&old);
            }
            let empty = Arc::new(PortfolioState {
                user_id: q.user_id,
                refresh_id: e.refresh_id,
                progress: Default::default(),
                inventory: None,
                valuation: None,
                version: None,
                refresh_after: None,
                error: None,
            });
            let (tx, _) = watch::channel(empty);
            e.views.insert(
                q.currency_id.clone(),
                View {
                    tx,
                    report: None,
                    version: None,
                    inventory: None,
                    progress: 0,
                    error: None,
                    job: None,
                    next_valuation: None,
                    attempt: 0,
                },
            );
        }
        let initial = matches!(action, Action::Watch) && e.last_check_finished.is_none();
        let receiver = e.views[&q.currency_id].tx.subscribe();
        if matches!(action, Action::Refresh) || initial {
            self.refresh(q.user_id, ctx)?;
        }
        self.value(q.user_id, q.currency_id.clone(), ctx);
        self.publish(q.user_id);
        Ok(receiver)
    }
    fn refresh(&mut self, user: UserId, ctx: &mut Context<Self>) -> Result<(), PortfolioError> {
        let e = self.entries.get_mut(&user).unwrap();
        if e.refreshing {
            return Ok(());
        }
        if let Some(t) = e.last_check_finished
            && t.elapsed() < self.config.refresh_interval
        {
            return Err(PortfolioError::Cooldown(
                self.config
                    .refresh_interval
                    .saturating_sub(t.elapsed())
                    .as_secs()
                    + 1,
            ));
        }
        self.next = self.next.checked_add(1).ok_or(PortfolioError::Busy)?;
        let refresh = self.next;
        e.refresh_id = refresh;
        e.refreshing = true;
        e.refresh_after = None;
        e.error = None;
        // Rechecking inventory supersedes its old valuation immediately, not only
        // after all Telegram pages arrive. Keep the last published report intact.
        for view in e.views.values_mut() {
            if let Some(job) = view.job.take() {
                ctx.cancel_future(job);
                // Cancellation is not a completed pass. Preserve the existing deadline
                // so an inventory refresh cannot turn a short warmup retry into minutes.
            }
        }
        e.progress = PortfolioProgress {
            stage: PortfolioStage::Queued,
            ..Default::default()
        };
        let provider = self.provider.clone();
        let calls = self.invocations.clone();
        let config = self.config.clone();
        let address = ctx.address();
        let stop = self.stop.clone();
        let slots = self.fetch_slots.clone();
        ctx.spawn(
            async move {
                let work = async {
                    let _permit = slots
                        .acquire_owned()
                        .await
                        .map_err(|_| PortfolioError::Stopped)?;
                    let mut builder = crate::inventory::InventoryBuilder::default();
                    let mut next_progress = Instant::now();
                    loop {
                        let limit = config.page_size.min(config.max_gifts - builder.scanned);
                        let ticket = calls
                            .submit(
                                provider.page(InventoryPageRequest {
                                    user,
                                    cursor: builder.cursor.clone(),
                                    limit,
                                }),
                                market_invocations::Options {
                                    priority: market_invocations::Priority::Interactive,
                                    timeout: config.request_timeout,
                                    cancellation: stop.clone(),
                                },
                            )
                            .map_err(|_| PortfolioError::Busy)?;
                        let page = match ticket.await {
                            Ok(page) => page,
                            Err(market_invocations::Error::Operation(error)) => {
                                if builder.pages > 0
                                    && !matches!(
                                        error,
                                        InventoryError::Forbidden | InventoryError::Authorization
                                    )
                                {
                                    return Ok(builder.snapshot(InventoryCompletion::Partial(
                                        PartialReason::ReadFailed(error),
                                    )));
                                }
                                return Err(PortfolioError::Inventory(error));
                            }
                            Err(_) => return Err(PortfolioError::TimedOut),
                        };
                        let completion = builder
                            .merge(page, limit, &config)
                            .map_err(PortfolioError::Inventory)?;
                        if let Some(completion) = completion {
                            return Ok(builder.snapshot(completion));
                        }
                        if Instant::now() >= next_progress {
                            address.do_send(Progress {
                                user,
                                refresh,
                                checked: builder.scanned,
                                total: builder.total,
                            });
                            next_progress = Instant::now() + PROGRESS_INTERVAL;
                        }
                    }
                };
                tokio::time::timeout(config.request_timeout, work)
                    .await
                    .unwrap_or(Err(PortfolioError::TimedOut))
            }
            .into_actor(self)
            .map(move |result, actor, ctx| {
                let fits = result
                    .as_ref()
                    .is_ok_and(|i| actor.fit_inventory(user, i.gifts.len()));
                let e = actor.entries.get_mut(&user).unwrap();
                if e.refresh_id != refresh {
                    return;
                }
                e.refreshing = false;
                e.last_check_finished = Some(Instant::now());
                e.refresh_after = Some(
                    jiff::Timestamp::from_millisecond(
                        jiff::Timestamp::now().as_millisecond()
                            + actor.config.refresh_interval.as_millis() as i64,
                    )
                    .expect("bounded refresh interval"),
                );
                let mut updated = false;
                match result {
                    Ok(_) if !fits => {
                        e.error = Some(
                            "Portfolio cache capacity reached; previous inventory retained".into(),
                        );
                    }
                    Ok(inventory) => {
                        let complete = inventory.completion == InventoryCompletion::Complete;
                        if !complete
                            && e.inventory
                                .as_ref()
                                .is_some_and(|i| i.completion == InventoryCompletion::Complete)
                        {
                            e.error = Some(
                                "Refresh was partial; the previous complete inventory is retained"
                                    .into(),
                            );
                        } else {
                            e.inventory_id = refresh;
                            e.progress.checked = inventory.gifts_scanned;
                            e.progress.total = inventory.reported_total;
                            e.inventory = Some(Arc::new(inventory));
                            updated = true;
                        }
                    }
                    Err(error) => e.error = Some(error.to_string()),
                }
                if updated {
                    let currencies: Vec<_> = e.views.keys().cloned().collect();
                    for currency in currencies {
                        actor.value(user, currency, ctx);
                    }
                }
                actor.publish(user);
            }),
        );
        Ok(())
    }
    fn fit_inventory(&mut self, user: UserId, incoming: usize) -> bool {
        loop {
            let used: usize = self
                .entries
                .iter()
                .map(|(u, e)| e.retained_gifts((*u == user).then_some(incoming)))
                .sum();
            if used <= 50000 {
                return true;
            }
            let old = self
                .entries
                .iter()
                .filter(|(u, e)| **u != user && e.evictable(self.config.refresh_interval))
                .min_by_key(|(_, e)| e.used)
                .map(|(u, _)| *u);
            if let Some(old) = old {
                self.entries.remove(&old);
            } else {
                return false;
            }
        }
    }
    fn value(&mut self, user: UserId, currency: market_gifts::CurrencyId, ctx: &mut Context<Self>) {
        let e = self.entries.get_mut(&user).unwrap();
        let Some(inventory) = &e.inventory else {
            return;
        };
        let v = e.views.get_mut(&currency).unwrap();
        if e.refreshing || e.error.is_some() || !v.due() {
            return;
        }
        v.progress = 0;
        v.error = None;
        let valued_inventory = inventory.clone();
        let gifts = inventory.gifts.clone();
        v.attempt = v
            .attempt
            .checked_add(1)
            .expect("valuation attempt exhausted");
        let attempt = v.attempt;
        let generation = e.inventory_id;
        let provider = self.valuation.clone();
        let idle_timeout = self.config.valuation_idle_timeout;
        let (progress, mut received) = watch::channel(0usize);
        let addr = ctx.address();
        let progress_currency = currency.clone();
        let result_currency = currency.clone();
        let request_currency = currency.clone();
        let handle = ctx.spawn(
            async move {
                let work = provider.value(gifts, request_currency, progress);
                tokio::pin!(work);
                let stalled = tokio::time::sleep(idle_timeout);
                tokio::pin!(stalled);
                let mut completed = 0;
                let mut published = 0;
                let mut receiving = true;
                let mut updates = tokio::time::interval(PROGRESS_INTERVAL);
                updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                updates.reset();
                loop {
                    tokio::select! {
                        biased;
                        result = &mut work => break result,
                        update = received.changed(), if receiving => {
                            if update.is_err() {
                                receiving = false;
                                continue;
                            }
                            let count = *received.borrow_and_update();
                            if count > completed {
                                completed = count;
                                stalled.as_mut().reset(Instant::now() + idle_timeout);
                            }
                        }
                        _ = &mut stalled => break Err(market_valuation::ValuationError::timed_out(
                            "Portfolio valuation made no progress",
                        )),
                        _ = updates.tick() => {
                            if completed > published {
                                published = completed;
                                addr.do_send(Valued { user, currency: progress_currency.clone(), generation, attempt, count: completed });
                            }
                        },
                    }
                }
            }
            .into_actor(self)
            .map(move |result, actor, _| {
                let e = actor.entries.get_mut(&user).unwrap();
                if e.inventory_id != generation {
                    return;
                }
                let v = e.views.get_mut(&result_currency).unwrap();
                if v.attempt != attempt || e.refreshing {
                    return;
                }
                v.job = None;
                let retry_after = result.as_ref().err()
                    .and_then(market_valuation::ValuationError::retry_after);
                let now = Instant::now();
                v.next_valuation = Some(match retry_after {
                    Some(delay) => NextValuation::Retry(now + delay),
                    None => NextValuation::Cooldown(now + actor.config.refresh_interval),
                });
                match result {
                    Ok(report) => {
                        if v.report.as_ref().is_none_or(|old| old.items != report.items) {
                            v.version = Some(PortfolioVersion::new());
                        }
                        v.progress = report.items.len();
                        v.report = Some(report);
                        v.inventory = Some(valued_inventory);
                        v.error = None;
                    }
                    Err(error) if retry_after.is_none() => v.error = Some(error.to_string()),
                    Err(_) => v.progress = 0,
                }
                actor.publish(user);
            }),
        );
        self.entries
            .get_mut(&user)
            .unwrap()
            .views
            .get_mut(&currency)
            .unwrap()
            .job = Some(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_budget_counts_retained_generations_once_across_currency_views() {
        let inventory = |ids: &[&str]| {
            let mut builder = crate::inventory::InventoryBuilder::default();
            builder
                .merge(
                    crate::tests::page(ids, None, ids.len()),
                    100,
                    &PortfolioConfig::default(),
                )
                .unwrap();
            Arc::new(builder.snapshot(InventoryCompletion::Complete))
        };
        let older = inventory(&["1", "2"]);
        let current = inventory(&["3"]);
        let state = Arc::new(PortfolioState {
            user_id: UserId::new(7).unwrap(),
            refresh_id: 0,
            progress: Default::default(),
            inventory: None,
            valuation: None,
            version: None,
            refresh_after: None,
            error: None,
        });
        let view = |snapshot| View {
            tx: watch::channel(state.clone()).0,
            report: None,
            version: None,
            inventory: Some(snapshot),
            progress: 0,
            error: None,
            job: None,
            next_valuation: None,
            attempt: 0,
        };
        let mut entry = Entry {
            inventory: Some(current.clone()),
            ..Default::default()
        };
        entry.views.insert("GRAM".into(), view(older.clone()));
        // Separate summaries can still share the same immutable gift vector.
        entry
            .views
            .insert("XTR".into(), view(Arc::new((*older).clone())));
        assert_eq!(
            entry.retained_gifts(None),
            3,
            "current and retained older inventories count once"
        );
        assert_eq!(
            entry.retained_gifts(Some(5)),
            7,
            "replacement keeps the older report's inventory alive"
        );
        entry.views.insert("other".into(), view(current));
        assert_eq!(entry.retained_gifts(None), 3);
        assert_eq!(
            entry.retained_gifts(Some(5)),
            8,
            "an old currency can also pin the current generation"
        );
        entry.views.clear();
        assert_eq!(entry.retained_gifts(Some(5)), 5);
    }
}
