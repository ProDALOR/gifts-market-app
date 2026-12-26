//! One internal owner for observed dependencies and the minimum refresh deadline.
use super::*;
use crate::{
    floors::{REFRESH_INTERVAL, Statistics, StatisticsRead},
    source::{BookScope, OrderDependency, ReadDependencies, ValuationSnapshot},
};
use market_gifts::{CollectionId, CurrencyId};
use market_hub_protocol::wire as w;
use std::sync::Arc;
use tokio::time::Instant;
#[derive(Clone)]
pub(super) struct Observations {
    dataset: Option<market_replica::SnapshotIdentity>,
    metadata: Option<ReadDependencies>,
    aliases: Option<market_replica::MetadataRevision>,
    pub(super) statistics: Vec<Arc<Statistics>>,
    observations: Vec<OrderDependency>,
    expires_at: Option<jiff::Timestamp>,
    pub(super) deadline: Instant,
}
impl Observations {
    pub fn new() -> Self {
        Self {
            dataset: None,
            metadata: None,
            aliases: None,
            statistics: vec![],
            observations: vec![],
            expires_at: None,
            deadline: Instant::now() + REFRESH_INTERVAL,
        }
    }
    pub fn statistics(&mut self, read: StatisticsRead) -> Result<(), ValuationError> {
        self.deadline = self.deadline.min(read.refresh_after);
        let stats = read.statistics;
        if let Some(previous) = self
            .statistics
            .iter_mut()
            .find(|entry| entry.scope == stats.scope)
        {
            if stats.traits_prepared() || !previous.traits_prepared() {
                *previous = stats;
            }
        } else {
            self.statistics.push(stats);
        }
        self.check_metadata_budget()
    }
    pub fn observe(
        &mut self,
        snapshot: &ValuationSnapshot,
        request: &w::ReadRequest,
    ) -> Result<(), ValuationError> {
        if !self
            .observations
            .iter()
            .any(|previous| previous.matches(request))
        {
            if self.observations.len() >= 128 {
                return Err(ValuationError::capacity(
                    "valuation observation dependency budget exceeded",
                ));
            }
            self.observations.push(snapshot.order_dependency(request)?);
        }
        Ok(())
    }
    pub fn finish(
        &mut self,
        snapshot: &ValuationSnapshot,
        collections: Vec<CollectionId>,
        currency: &CurrencyId,
        lookup: Option<&market_gifts_hub::input::GiftLookupInput>,
    ) -> Result<(), ValuationError> {
        self.dataset = Some(snapshot.identity()?);
        if lookup.is_some() && snapshot.history_updates_independently() {
            self.expires_at(snapshot.observed_at());
        }
        if snapshot.used_aliases() {
            self.aliases = Some(snapshot.alias_revision()?);
        }
        // Successful statistics already cover these books, their currency and catalog choices.
        let uncovered = collections
            .iter()
            .filter(|collection| {
                !self.statistics.iter().any(|stats| {
                    &stats.scope.collection == *collection && &stats.scope.currency == currency
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if !uncovered.is_empty() || lookup.is_some() {
            self.metadata = Some(
                snapshot.target_dependencies(
                    (if lookup.is_some() {
                        collections
                    } else {
                        uncovered
                    })
                    .into_iter()
                    .map(|collection| BookScope {
                        collection,
                        currency: currency.clone(),
                    }),
                    currency,
                    lookup,
                )?,
            );
        }
        self.check_metadata_budget()
    }
    fn check_metadata_budget(&self) -> Result<(), ValuationError> {
        // Keep the total metadata work limit, without rereading covered choices.
        if self.key_count() > crate::source::METADATA_KEY_LIMIT {
            return Err(ValuationError::capacity("read dependency budget exceeded"));
        }
        Ok(())
    }
    fn key_count(&self) -> usize {
        self.metadata
            .as_ref()
            .map_or(1, ReadDependencies::key_count)
            + self
                .statistics
                .iter()
                .map(|stats| stats.metadata_keys().saturating_sub(1))
                .sum::<usize>()
    }
    pub fn expires_at(&mut self, at: jiff::Timestamp) {
        self.expires_at = Some(self.expires_at.map_or(at, |previous| previous.min(at)));
    }
    pub fn current(&self, snapshot: &ValuationSnapshot) -> Result<bool, ValuationError> {
        snapshot.check_cancelled()?;
        let identity = snapshot.identity()?;
        if self
            .dataset
            .is_some_and(|dataset| !dataset.same_dataset(identity))
        {
            return Ok(false);
        }
        // Changes and expirations are intentionally sampled at most once a minute.
        if Instant::now() < self.deadline {
            return Ok(true);
        }
        if let Some(previous) = self.aliases
            && snapshot.alias_revision()? != previous
        {
            return Ok(false);
        }
        if self
            .expires_at
            .is_some_and(|at| at <= snapshot.observed_at())
        {
            return Ok(false);
        }
        if let Some(metadata) = &self.metadata
            && !snapshot.dependencies_data_current(metadata)?
        {
            return Ok(false);
        }
        for stats in &self.statistics {
            if !stats.data_current(snapshot)? {
                return Ok(false);
            }
        }
        for read in &self.observations {
            if !read.current(snapshot)? {
                return Ok(false);
            }
        }
        snapshot.check_cancelled()?;
        Ok(true)
    }
}

/// Completed query dependencies are flat: one input/live group and one per delayed policy.
#[derive(Clone)]
pub(super) struct ReadSet {
    pub(super) live: Observations,
    frames: Vec<(
        crate::SnapshotPolicy,
        market_replica::SnapshotIdentity,
        Instant,
        Observations,
    )>,
    failed: bool,
    pub(super) deadline: Instant,
}
impl ReadSet {
    pub fn new() -> Self {
        Self {
            live: Observations::new(),
            frames: vec![],
            failed: false,
            deadline: Instant::now() + REFRESH_INTERVAL,
        }
    }
    pub fn add(
        &mut self,
        policy: crate::SnapshotPolicy,
        snapshot: &ValuationSnapshot,
        observations: Observations,
    ) -> Result<(), ValuationError> {
        self.deadline = self.deadline.min(observations.deadline);
        if policy == crate::SnapshotPolicy::Live {
            self.live = observations;
        } else {
            self.frames.push((
                policy,
                snapshot.identity()?,
                snapshot.observed(),
                observations,
            ));
        }
        Ok(())
    }
    pub fn failure(&mut self, error: &ValuationError) {
        self.failed = true;
        if let Some(after) = error.retry_after() {
            self.deadline = self.deadline.min(Instant::now() + after);
        }
    }
    #[cfg(test)]
    pub fn statistics(&self) -> impl Iterator<Item = &Arc<Statistics>> {
        self.live.statistics.iter().chain(
            self.frames
                .iter()
                .flat_map(|(_, _, _, reads)| reads.statistics.iter()),
        )
    }
    pub fn finish(
        &mut self,
        snapshot: &ValuationSnapshot,
        collections: Vec<CollectionId>,
        currency: &CurrencyId,
        lookup: Option<&market_gifts_hub::input::GiftLookupInput>,
    ) -> Result<(), ValuationError> {
        self.live.finish(snapshot, collections, currency, lookup)?;
        let keys = self.live.key_count()
            + self
                .frames
                .iter()
                .map(|(_, _, _, reads)| reads.key_count())
                .sum::<usize>();
        let observations = self.live.observations.len()
            + self
                .frames
                .iter()
                .map(|(_, _, _, reads)| reads.observations.len())
                .sum::<usize>();
        if keys > crate::source::METADATA_KEY_LIMIT || observations > 128 {
            return Err(ValuationError::capacity("read dependency budget exceeded"));
        }
        Ok(())
    }
    pub fn renew(&mut self, deadline: Instant) {
        self.deadline = deadline;
        self.live.deadline = deadline;
        for (_, _, _, reads) in &mut self.frames {
            reads.deadline = deadline;
        }
    }
    /// Validate once and retain the earliest shared reference deadline on renewal.
    pub fn current(&self, snapshot: &ValuationSnapshot) -> Result<Option<Instant>, ValuationError> {
        if !self.live.current(snapshot)? {
            return Ok(None);
        }
        if Instant::now() < self.deadline {
            if self.frames.iter().any(|(policy, identity, at, _)| {
                snapshot.select(*policy).is_ok_and(|selected| {
                    selected.observed() != *at
                        || selected.identity().is_ok_and(|now| now != *identity)
                })
            }) {
                return Ok(None);
            }
            return Ok(Some(self.deadline));
        }
        if self.failed {
            return Ok(None);
        }
        let mut deadline = Instant::now() + REFRESH_INTERVAL;
        for (policy, identity, at, reads) in &self.frames {
            let selected = match snapshot.select(*policy) {
                Ok(selected) => selected,
                Err(_) => {
                    snapshot.check_cancelled()?;
                    return Ok(None);
                }
            };
            if selected.identity()? != *identity
                || selected.observed() != *at
                || !reads.current(&selected)?
            {
                return Ok(None);
            }
            deadline = deadline.min(selected.refresh_after);
        }
        Ok(Some(deadline))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn early_live_validation_cannot_extend_the_shared_delayed_reference_deadline() {
        let (_dir, writer) = crate::gift_floor::tests::book();
        let data = crate::test_support::MarketDataService::start(writer.reader(), 2, 1)
            .await
            .unwrap();
        let snapshot = data.reader.snapshot().unwrap();
        let selected = snapshot.select(crate::GiftFloor::SNAPSHOT).unwrap();
        let currency = "GRAM".into();
        let mut observations = Observations::new();
        observations
            .finish(&selected, vec![], &currency, None)
            .unwrap();
        let mut reads = ReadSet::new();
        reads
            .add(crate::GiftFloor::SNAPSHOT, &selected, observations)
            .unwrap();
        reads.finish(&snapshot, vec![], &currency, None).unwrap();
        // A live dependency may become due before the shared delayed reference.
        reads.deadline = Instant::now();
        reads.live.deadline = Instant::now();
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        tokio::time::resume();
        let snapshot = data.reader.snapshot().unwrap();
        let deadline = reads.current(&snapshot).unwrap().unwrap();
        assert_eq!(deadline, selected.refresh_after);
        assert!(deadline < Instant::now() + REFRESH_INTERVAL);
        reads.renew(deadline);
        assert_eq!(reads.deadline, selected.refresh_after);
        let stop = tokio_util::sync::CancellationToken::new();
        stop.cancel();
        data.task.run(stop).await.unwrap();
    }
}
