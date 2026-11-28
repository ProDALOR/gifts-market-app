//! One internal owner for observed dependencies and the minimum refresh deadline.
use super::*;
use crate::{
    floors::{REFRESH_INTERVAL, Statistics, StatisticsRead},
    source::{BookScope, OrderDependency, ReadDependencies, ValuationSnapshot},
};
use market_gifts::{CollectionId, CurrencyId, ResolvedGiftOrderQuery};
use std::sync::Arc;
use tokio::time::Instant;
#[derive(Clone)]
pub(super) struct ReadSet {
    dataset: Option<market_replica::SnapshotIdentity>,
    delayed: Vec<(
        crate::SnapshotPolicy,
        market_replica::SnapshotIdentity,
        ReadSet,
    )>,
    missing_history: bool,
    metadata: Option<ReadDependencies>,
    aliases: Option<market_replica::MetadataRevision>,
    pub(super) statistics: Vec<Arc<Statistics>>,
    observations: Vec<OrderDependency>,
    expires_at: Option<jiff::Timestamp>,
    pub(super) deadline: Instant,
}
impl ReadSet {
    pub fn new() -> Self {
        Self {
            dataset: None,
            delayed: vec![],
            missing_history: false,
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
        query: &ResolvedGiftOrderQuery,
    ) -> Result<(), ValuationError> {
        let dependency = snapshot.order_dependency(query)?;
        if !self
            .observations
            .iter()
            .any(|previous| previous.same_query(&dependency))
        {
            if self.observations.len() >= 128 {
                return Err(ValuationError::capacity(
                    "valuation observation dependency budget exceeded",
                ));
            }
            self.observations.push(dependency);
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
        let keys = self
            .metadata
            .as_ref()
            .map_or(1, ReadDependencies::key_count)
            + self
                .statistics
                .iter()
                .map(|stats| stats.metadata_keys().saturating_sub(1))
                .sum::<usize>();
        if keys > crate::source::METADATA_KEY_LIMIT {
            return Err(ValuationError::capacity("read dependency budget exceeded"));
        }
        Ok(())
    }
    pub fn renew(&mut self) {
        self.deadline = Instant::now() + REFRESH_INTERVAL;
    }
    pub fn delayed(
        &mut self,
        policy: crate::SnapshotPolicy,
        identity: market_replica::SnapshotIdentity,
        reads: Self,
    ) {
        self.deadline = self.deadline.min(reads.deadline);
        self.delayed.push((policy, identity, reads));
    }
    pub fn missing_history(&mut self) {
        self.missing_history = true;
        self.deadline = self
            .deadline
            .min(Instant::now() + std::time::Duration::from_secs(5));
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
        if self.missing_history {
            return Ok(false);
        }
        for (policy, identity, reads) in &self.delayed {
            let selected = match snapshot.select(*policy) {
                Ok(selected) => selected,
                Err(error) if error.code() == ValuationErrorCode::NotEnoughData => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            if selected.identity()? != *identity || !reads.current(&selected)? {
                return Ok(false);
            }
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
