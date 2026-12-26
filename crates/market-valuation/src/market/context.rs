//! Read access and bounded shared preparation; target/options belong to typed inputs.
use super::{ExecutionInput, execution::ExecutionStatistics};
use crate::{
    ValuationError,
    floors::{BookCache, Statistics},
    source::{BookScope, OrderRead, ValuationSnapshot},
};
use market_gifts::{CollectionId, CurrencyId, GiftOrder, OrderSource, ResolvedGiftOrderQuery};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
type ExecutionCache = VecDeque<(
    ExecutionInput,
    Result<Arc<ExecutionStatistics>, ValuationError>,
)>;
type MatchingFloorCache = Vec<(
    super::ResolvedTarget,
    Result<crate::FloorValuation, ValuationError>,
)>;
type PairFloorCache = BTreeMap<
    (
        CollectionId,
        market_gifts::ModelId,
        market_gifts::BackdropId,
    ),
    Result<crate::FloorValuation, ValuationError>,
>;
type BidCache = BTreeMap<CollectionId, Result<Arc<Vec<GiftOrder>>, ValuationError>>;
pub struct ValuationContext<'a> {
    snapshot: ValuationSnapshot,
    currency: CurrencyId,
    books: &'a BookCache,
    executions: RefCell<ExecutionCache>,
    failed_books: RefCell<BTreeMap<CollectionId, ValuationError>>,
    pairs: RefCell<PairFloorCache>,
    matching_floors: RefCell<MatchingFloorCache>,
    bids: RefCell<BidCache>,
    pub(super) reads: RefCell<super::read_set::Observations>,
}
impl<'a> ValuationContext<'a> {
    pub(crate) fn new(
        snapshot: &ValuationSnapshot,
        currency: &CurrencyId,
        books: &'a BookCache,
    ) -> Self {
        let mut reads = super::read_set::Observations::new();
        if snapshot.policy() != crate::SnapshotPolicy::Live {
            reads.deadline = reads.deadline.min(snapshot.refresh_after);
        }
        Self {
            snapshot: snapshot.clone(),
            currency: currency.clone(),
            books,
            executions: Default::default(),
            failed_books: Default::default(),
            pairs: Default::default(),
            matching_floors: Default::default(),
            bids: Default::default(),
            reads: RefCell::new(reads),
        }
    }
    pub(crate) fn require_periodic_refresh(&self) {
        self.reads
            .borrow_mut()
            .expires_at(self.snapshot.observed_at());
    }

    pub fn snapshot(&self) -> &ValuationSnapshot {
        &self.snapshot
    }
    pub fn currency(&self) -> &CurrencyId {
        &self.currency
    }
    pub(crate) fn floor_statistics(
        &self,
        collection: &CollectionId,
    ) -> Result<Arc<Statistics>, ValuationError> {
        self.snapshot.check_cancelled()?;
        if let Some(error) = self.failed_books.borrow().get(collection) {
            return Err(error.clone());
        }
        // This context already pins its observations. Do not revisit the bounded
        // global LRU (or rescan an evicted book) for another appearance in the same read.
        if let Some(stats) = self
            .reads
            .borrow()
            .statistics
            .iter()
            .find(|stats| &stats.scope.collection == collection && stats.traits_prepared())
        {
            return Ok(stats.clone());
        }
        let result = self.books.get(
            &self.snapshot,
            &BookScope {
                collection: collection.clone(),
                currency: self.currency.clone(),
            },
        );
        match result {
            Ok(stats) => {
                let statistics = stats.statistics.clone();
                self.reads.borrow_mut().statistics(stats)?;
                Ok(statistics)
            }
            Err(error) => {
                let read = OrderRead::new(&ResolvedGiftOrderQuery::new(
                    market_gifts::ResolvedGiftFilters::new(
                        collection.clone(),
                        self.currency.clone(),
                    ),
                ))?;
                self.reads
                    .borrow_mut()
                    .observe(&self.snapshot, &read.request)?;
                self.failed_books
                    .borrow_mut()
                    .insert(collection.clone(), error.clone());
                Err(error)
            }
        }
    }
    pub(crate) fn pair_floor(
        &self,
        collection: &CollectionId,
        model: &market_gifts::ModelId,
        backdrop: &market_gifts::BackdropId,
    ) -> Result<crate::FloorValuation, ValuationError> {
        self.snapshot.check_cancelled()?;
        let key = (collection.clone(), model.clone(), backdrop.clone());
        if let Some(value) = self.pairs.borrow().get(&key) {
            return value.clone();
        }
        let value = self
            .floor_statistics(collection)?
            .pair_floor(&self.snapshot, model, backdrop);
        self.pairs.borrow_mut().insert(key, value.clone());
        value
    }

    pub(crate) fn collection_statistics(
        &self,
        collection: &CollectionId,
    ) -> Result<Arc<Statistics>, ValuationError> {
        self.snapshot.check_cancelled()?;
        if let Some(stats) = self
            .reads
            .borrow()
            .statistics
            .iter()
            .find(|stats| &stats.scope.collection == collection)
        {
            return Ok(stats.clone());
        }
        let stats = self.books.collection(
            &self.snapshot,
            &BookScope {
                collection: collection.clone(),
                currency: self.currency.clone(),
            },
        )?;
        let statistics = stats.statistics.clone();
        self.reads.borrow_mut().statistics(stats)?;
        Ok(statistics)
    }
    /// Scan a compiled query on the pinned view, recording its dependency once.
    pub(crate) fn scan_orders(
        &self,
        query: &ResolvedGiftOrderQuery,
        max_pages: Option<usize>,
        mut visit: impl FnMut(GiftOrder) -> Result<(), ValuationError>,
    ) -> Result<(), ValuationError> {
        let read = OrderRead::new(query)?;
        if read.source == OrderSource::History && self.snapshot.history_updates_independently() {
            // The archive can finish exporting older sales without a new Watch event.
            self.require_periodic_refresh();
        }
        self.reads
            .borrow_mut()
            .observe(&self.snapshot, &read.request)?;
        let mut budget = market_replica::catalog_read::ScanBudget::default();
        let mut token = String::new();
        let now = self.snapshot.observed_at();
        for _ in 0..max_pages.unwrap_or(usize::MAX) {
            budget.page()?;
            let page = self.snapshot.valuation_orders(&read, token)?;
            if read.source != OrderSource::History
                && let Some(expiry) = page
                    .data
                    .iter()
                    .filter_map(|order| order.expires_at)
                    .filter(|expiry| *expiry > now)
                    .min()
            {
                self.reads.borrow_mut().expires_at(expiry);
            }
            for order in page.data {
                self.snapshot.check_cancelled()?;
                visit(order)?;
            }
            if page.next_page_token.is_empty() {
                break;
            }
            token = page.next_page_token;
        }
        Ok(())
    }

    /// Batches and all reference scopes share one bounded bid projection per collection.
    /// It lives only for this admitted read; completed reports retain the small winning quotes.
    pub(crate) fn bid_orders(
        &self,
        collection: &CollectionId,
    ) -> Result<Arc<Vec<GiftOrder>>, ValuationError> {
        self.snapshot.check_cancelled()?;
        if let Some(result) = self.bids.borrow().get(collection) {
            return result.clone();
        }
        let result = (|| {
            let mut query = ResolvedGiftOrderQuery::new(market_gifts::ResolvedGiftFilters::new(
                collection.clone(),
                self.currency.clone(),
            ));
            query.source = OrderSource::Bids;
            query.limit = 500;
            let mut rows = Vec::new();
            let mut scanned = 0usize;
            let mut memberships = 0usize;
            let now = self.snapshot.observed_at();
            self.scan_orders(&query, None, |order| {
                scanned += 1;
                if scanned > super::execution::MAX_OBSERVATIONS {
                    return Err(ValuationError::capacity("bid observation budget exceeded"));
                }
                if let market_gifts::GiftTarget::Criteria { criteria } = &order.target {
                    memberships +=
                        criteria.models.len() + criteria.backdrops.len() + criteria.patterns.len();
                    if memberships > 200_000 {
                        return Err(ValuationError::capacity("bid condition budget exceeded"));
                    }
                }
                if order.quantity > 0
                    && order.price.decimal() > rust_decimal::Decimal::ZERO
                    && order.expires_at.is_none_or(|expiry| expiry > now)
                {
                    rows.push(order);
                }
                Ok(())
            })?;
            Ok(Arc::new(rows))
        })();
        self.bids
            .borrow_mut()
            .insert(collection.clone(), result.clone());
        result
    }

    pub(super) fn matching_floor(
        &self,
        target: &super::ResolvedTarget,
    ) -> Result<crate::FloorValuation, ValuationError> {
        self.snapshot.check_cancelled()?;
        if let Some((_, result)) = self
            .matching_floors
            .borrow()
            .iter()
            .find(|(key, _)| key == target)
        {
            return result.clone();
        }
        let result = super::strategies::matching_ask_floor(self, target);
        self.matching_floors
            .borrow_mut()
            .push((target.clone(), result.clone()));
        result
    }

    pub(super) fn executions(
        &self,
        input: &ExecutionInput,
    ) -> Result<Arc<ExecutionStatistics>, ValuationError> {
        self.snapshot.check_cancelled()?;
        {
            let mut cache = self.executions.borrow_mut();
            if let Some(index) = cache.iter().position(|(key, _)| key == input) {
                let entry = cache.remove(index).expect("located execution input");
                let result = entry.1.clone();
                cache.push_back(entry);
                return result;
            }
        }
        // Batches can alternate selections and periods. Bound retained samples across
        // inputs to one full scan's budget, rather than retaining a full scan per query.
        let result = ExecutionStatistics::read(self, input).map(Arc::new);
        let mut cache = self.executions.borrow_mut();
        let samples = |result: &Result<Arc<ExecutionStatistics>, ValuationError>| {
            result
                .as_ref()
                .map_or(0, |v| v.evidence.executions as usize)
        };
        let incoming = samples(&result);
        while cache.len() >= super::MAX_VALUATION_BATCH
            || cache.iter().map(|(_, v)| samples(v)).sum::<usize>() + incoming
                > super::execution::MAX_OBSERVATIONS
        {
            cache.pop_front();
        }
        cache.push_back((input.clone(), result.clone()));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExecutionPeriod;
    use crate::{
        ResolvedTarget, StrategyInput, gift_floor::tests::book, market::tests::execution,
        source::ValuationSource,
    };
    use market_gifts::Period;
    use market_hub_protocol::wire as w;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn sales_reference_and_gift_floor_share_the_delayed_context() {
        use crate::{GiftFloor, SalesMark, Strategy};
        let (_dir, writer) = book();
        let data = crate::test_support::MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let snapshot = data.reader.snapshot().unwrap();
        let books = BookCache::default();
        let currency = "GRAM".into();
        let target = Arc::new(ResolvedTarget::GiftAttributes(crate::GiftAttributes {
            collection_id: "gift".into(),
            traits: market_gifts::GiftTraits {
                model: Some("m".into()),
                backdrop: Some("b".into()),
                pattern: None,
            },
            number: None,
        }));
        let mut session = ValuationSession::new(&snapshot, &books);
        session
            .evaluate(
                crate::strategy::registration(SalesMark::ID).unwrap(),
                target.clone(),
                None,
                &currency,
            )
            .unwrap();
        let reference = session
            .context_index(GiftFloor::SNAPSHOT, &currency)
            .unwrap();
        let context = session.frames[reference].context.as_ref().unwrap();
        assert_eq!(context.pairs.borrow().len(), 1);
        let key = ("gift".into(), "m".into(), "b".into());
        let sentinel = ValuationError::invalid("reused pair observation");
        context.pairs.borrow_mut().insert(key, Err(sentinel));
        let result = session.evaluate(
            crate::strategy::registration(GiftFloor::ID).unwrap(),
            target,
            None,
            &currency,
        );
        assert_eq!(result.unwrap_err().to_string(), "reused pair observation");
        let observations = session.into_reads(&["gift".into()]).unwrap();
        assert_eq!(observations.statistics().count(), 1);
        let stop = CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
    #[tokio::test]
    async fn execution_cache_is_shared_for_equal_inputs_and_scoped_to_selection_and_period() {
        let (_dir, mut writer) = book();
        writer
            .apply(w::Batch {
                cursor: "executions".into(),
                changes: (0..3)
                    .map(|i| execution(i, "10", "2026-01-10T00:00:00Z"))
                    .collect(),
            })
            .unwrap();
        let reads =
            market_replica::ReadRuntime::new(writer.reader(), 2, CancellationToken::new()).unwrap();
        let source = ValuationSource::new(reads.handle());
        source
            .prepare(move |snapshot| -> Result<(), ValuationError> {
                let books = BookCache::default();
                let currency = "GRAM".into();
                let context = ValuationContext::new(&snapshot, &currency, &books);
                let target = Arc::new(ResolvedTarget::Selection {
                    collection_id: "gift".into(),
                    criteria: market_gifts::GiftCriteria::default(),
                });
                let january = Period {
                    from: Some("2026-01-01T00:00:00Z".parse().unwrap()),
                    until: Some("2026-02-01T00:00:00Z".parse().unwrap()),
                };
                let input = ExecutionInput::resolve(
                    target.clone(),
                    Some(ExecutionPeriod::resolve(Some(&january))?),
                )?;
                let first = context.executions(&input)?;
                let second = context.executions(&input.clone())?;
                assert!(Arc::ptr_eq(&first, &second));
                assert_eq!(first.evidence.executions, 3);
                assert_eq!(first.mean().value().unwrap().as_str(), "10");
                let february = Period {
                    from: january.until,
                    until: Some("2026-03-01T00:00:00Z".parse().unwrap()),
                };
                let other_period = ExecutionInput::resolve(
                    target,
                    Some(ExecutionPeriod::resolve(Some(&february))?),
                )?;
                let later = context.executions(&other_period)?;
                assert!(!Arc::ptr_eq(&first, &later));
                assert_eq!(later.evidence.executions, 0);
                let other_target = Arc::new(ResolvedTarget::Selection {
                    collection_id: "gift".into(),
                    criteria: market_gifts::GiftCriteria {
                        models: vec!["otherm".into()],
                        ..Default::default()
                    },
                });
                let other_selection = ExecutionInput::resolve(
                    other_target,
                    Some(ExecutionPeriod::resolve(Some(&january))?),
                )?;
                let other = context.executions(&other_selection)?;
                assert_eq!(other.evidence.executions, 0);
                assert!(
                    Arc::ptr_eq(&first, &context.executions(&input)?),
                    "alternating batch inputs reuse their earlier scan"
                );
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        reads.shutdown().await;
    }
}

/// One flat owner for selected observations, failures and per-group calculation state.
struct Frame<'a> {
    policy: crate::SnapshotPolicy,
    snapshot: Result<ValuationSnapshot, ValuationError>,
    context: Option<ValuationContext<'a>>,
}
pub(crate) struct ValuationSession<'a> {
    snapshot: &'a ValuationSnapshot,
    books: &'a BookCache,
    frames: Vec<Frame<'a>>,
}
impl<'a> ValuationSession<'a> {
    pub fn new(snapshot: &'a ValuationSnapshot, books: &'a BookCache) -> Self {
        Self {
            snapshot,
            books,
            frames: Vec::new(),
        }
    }
    pub fn snapshot(&self) -> &'a ValuationSnapshot {
        self.snapshot
    }
    fn frame(&mut self, policy: crate::SnapshotPolicy) -> usize {
        if let Some(index) = self.frames.iter().position(|frame| frame.policy == policy) {
            return index;
        }
        self.frames.push(Frame {
            policy,
            snapshot: self.snapshot.select(policy),
            context: None,
        });
        self.frames.len() - 1
    }
    pub fn selected(
        &mut self,
        policy: crate::SnapshotPolicy,
    ) -> Result<&ValuationSnapshot, ValuationError> {
        let index = self.frame(policy);
        self.frames[index].snapshot.as_ref().map_err(Clone::clone)
    }
    pub fn clear_group(&mut self) {
        for frame in &mut self.frames {
            frame.context = None;
        }
    }
    pub fn evaluate(
        &mut self,
        entry: &crate::strategy::Registration,
        target: Arc<super::ResolvedTarget>,
        period: Option<crate::ExecutionPeriod>,
        currency: &CurrencyId,
    ) -> Result<crate::StrategyValuation, ValuationError> {
        // Reject unsupported inputs before asking for potentially warming history.
        if !entry.metadata().input.targets().contains(&target.kind()) {
            return Err(ValuationError::unsupported_target(
                "Strategy does not support this target",
            ));
        }
        let policy = if self.snapshot.fixed_reference() {
            <crate::GiftFloor as crate::Strategy>::SNAPSHOT
        } else {
            entry.metadata().snapshot
        };
        let primary = self.context_index(policy, currency)?;
        let reference = entry
            .metadata()
            .reference
            .map(|policy| self.context_index(policy, currency));
        let context = |index: usize| {
            self.frames[index]
                .context
                .as_ref()
                .expect("prepared context")
        };
        entry.evaluate(
            target,
            period,
            crate::StrategyReads {
                primary: context(primary),
                reference: reference.map(|reference| reference.map(context)),
            },
        )
    }
    pub(crate) fn estimate(
        &mut self,
        target: &super::ResolvedTarget,
        currency: &CurrencyId,
    ) -> Result<crate::ValuationMetric, ValuationError> {
        use crate::{AskFloor, GiftFloor, Strategy};
        let index = self.context_index(GiftFloor::SNAPSHOT, currency)?;
        let context = self.frames[index]
            .context
            .as_ref()
            .expect("prepared context");
        match target {
            super::ResolvedTarget::GiftAttributes(gift) => GiftFloor::estimate(gift, context),
            super::ResolvedTarget::Selection { .. } => {
                AskFloor::for_target(target, context).map(|floor| floor.price)
            }
            _ => Err(ValuationError::unsupported_target(
                "Unsupported estimate target",
            )),
        }
    }
    fn context_index(
        &mut self,
        policy: crate::SnapshotPolicy,
        currency: &CurrencyId,
    ) -> Result<usize, ValuationError> {
        let index = self.frame(policy);
        let frame = &mut self.frames[index];
        let selected = frame.snapshot.as_ref().map_err(Clone::clone)?;
        if frame
            .context
            .as_ref()
            .is_some_and(|context| context.currency() != currency)
        {
            frame.context = None;
        }
        frame
            .context
            .get_or_insert_with(|| ValuationContext::new(selected, currency, self.books));
        Ok(index)
    }
    pub(super) fn into_reads(
        self,
        collections: &[CollectionId],
    ) -> Result<super::read_set::ReadSet, ValuationError> {
        let mut reads = super::read_set::ReadSet::new();
        for frame in self.frames {
            match (frame.snapshot, frame.context) {
                (Err(error), _) => reads.failure(&error),
                (Ok(snapshot), Some(context)) => {
                    let mut observations = context.reads.into_inner();
                    if frame.policy != crate::SnapshotPolicy::Live {
                        observations.finish(
                            &snapshot,
                            collections.to_vec(),
                            &context.currency,
                            None,
                        )?;
                    }
                    reads.add(frame.policy, &snapshot, observations)?;
                }
                _ => {}
            }
        }
        Ok(reads)
    }
}
