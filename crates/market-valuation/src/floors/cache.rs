//! One owner per collection/currency: summary, optional traits, and one refresh deadline.
use super::{Preparation, REFRESH_INTERVAL, Statistics};
use crate::{
    ValuationError,
    source::{BookScope, ValuationSnapshot},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::time::Instant;

const TRAIT_CACHE_LIMIT: usize = 8;
const COLLECTION_CACHE_LIMIT: usize = 512;
#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    policy: crate::SnapshotPolicy,
    scope: BookScope,
    observation: Option<(market_replica::SnapshotIdentity, Instant)>,
}
#[cfg(test)]
fn live_key(scope: BookScope) -> CacheKey {
    CacheKey {
        policy: crate::SnapshotPolicy::Live,
        scope,
        observation: None,
    }
}

pub(crate) struct StatisticsRead {
    pub statistics: Arc<Statistics>,
    /// Capture the deadline when reading the cache; later hits cannot move a report's timer.
    pub refresh_after: Instant,
}
#[derive(Clone)]
struct CachedTraits {
    statistics: Arc<Statistics>,
    used: u64,
}
#[derive(Clone)]
struct CachedBook {
    identity: market_replica::SnapshotIdentity,
    observed_at: Instant,
    summary: Arc<Statistics>,
    traits: Option<CachedTraits>,
    refresh_after: Instant,
    used: u64,
}
impl CachedBook {
    fn read(&self, preparation: Preparation) -> Option<StatisticsRead> {
        let statistics = match preparation {
            Preparation::Collection => &self.summary,
            Preparation::Traits => &self.traits.as_ref()?.statistics,
        };
        Some(StatisticsRead {
            statistics: statistics.clone(),
            refresh_after: self.refresh_after,
        })
    }
    fn prepared(&self) -> &Statistics {
        self.traits
            .as_ref()
            .map_or(&self.summary, |traits| &traits.statistics)
    }
}
#[derive(Default)]
struct Index {
    books: HashMap<CacheKey, CachedBook>,
    clock: u64,
    gates: HashMap<CacheKey, Weak<Mutex<()>>>,
}
impl Index {
    fn active(&self, scope: &CacheKey) -> bool {
        self.gates
            .get(scope)
            .is_some_and(|gate| gate.strong_count() > 0)
    }
    fn gate(&mut self, scope: &CacheKey) -> Arc<Mutex<()>> {
        if self.gates.len() > COLLECTION_CACHE_LIMIT {
            self.gates.retain(|_, gate| gate.strong_count() > 0);
        }
        if let Some(gate) = self.gates.get(scope).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(Mutex::new(()));
        self.gates.insert(scope.clone(), Arc::downgrade(&gate));
        gate
    }

    fn touch(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn insert(&mut self, scope: CacheKey, entry: CachedBook) {
        let has_traits = entry.traits.is_some();
        self.books.insert(scope, entry);
        while has_traits
            && self
                .books
                .values()
                .filter(|book| book.traits.is_some())
                .count()
                > TRAIT_CACHE_LIMIT
        {
            let oldest = self
                .books
                .iter()
                .filter(|(scope, _)| !self.active(scope))
                .filter_map(|(scope, book)| book.traits.as_ref().map(|traits| (scope, traits.used)))
                .min_by_key(|(_, used)| *used)
                .map(|(scope, _)| scope.clone())
                .expect("cached traits");
            self.books.get_mut(&oldest).expect("cached book").traits = None;
        }
        // Trait-bearing entries are protected from summary sweeps. Dropping a trait
        // projection leaves its small summary available in this same entry.
        while self.books.len() > COLLECTION_CACHE_LIMIT {
            let oldest = self
                .books
                .iter()
                .filter(|(scope, book)| book.traits.is_none() && !self.active(scope))
                .min_by_key(|(_, book)| book.used)
                .map(|(scope, _)| scope.clone())
                .expect("evictable summary");
            self.books.remove(&oldest);
        }
    }
}
#[derive(Default)]
pub(crate) struct BookCache {
    index: Mutex<Index>,
    #[cfg(test)]
    pub(crate) preparations: std::sync::atomic::AtomicUsize,
}
impl BookCache {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Index>, ValuationError> {
        self.index
            .lock()
            .map_err(|_| ValuationError::unavailable("Valuation cache is unavailable"))
    }
    pub fn get(
        &self,
        snapshot: &ValuationSnapshot,
        scope: &BookScope,
    ) -> Result<StatisticsRead, ValuationError> {
        self.prepare(snapshot, scope, Preparation::Traits)
    }
    pub fn collection(
        &self,
        snapshot: &ValuationSnapshot,
        scope: &BookScope,
    ) -> Result<StatisticsRead, ValuationError> {
        self.prepare(snapshot, scope, Preparation::Collection)
    }
    fn prepare(
        &self,
        snapshot: &ValuationSnapshot,
        scope: &BookScope,
        requested: Preparation,
    ) -> Result<StatisticsRead, ValuationError> {
        let key = CacheKey {
            policy: snapshot.policy(),
            scope: scope.clone(),
            observation: if snapshot.fixed_reference() {
                Some((snapshot.identity()?, snapshot.observed()))
            } else {
                None
            },
        };
        let gate = self.lock()?.gate(&key);
        let _preparation = gate
            .lock()
            .map_err(|_| ValuationError::unavailable("Valuation preparation failed"))?;
        snapshot.check_cancelled()?;
        let identity = snapshot.identity()?;
        let previous = {
            let mut index = self.lock()?;
            let used = index.touch();
            index.books.get_mut(&key).map(|entry| {
                entry.used = used;
                if requested == Preparation::Traits
                    && let Some(traits) = &mut entry.traits
                {
                    traits.used = used;
                }
                entry.clone()
            })
        };
        // Admission pins before this per-book gate. An older queued view may still
        // finish, but must never replace or revalidate a newer cached generation.
        let publish = previous.as_ref().is_none_or(|entry| {
            entry.identity.generation() <= identity.generation()
                && (!entry.identity.same_dataset(identity)
                    || snapshot.policy() == crate::SnapshotPolicy::Live
                    || entry.observed_at <= snapshot.observed())
        });
        let previous = previous.filter(|entry| publish && entry.identity.same_dataset(identity));
        if let Some(entry) = &previous
            && let Some(mut read) = entry.read(requested)
        {
            if key.observation.is_some() {
                // The key includes the exact immutable capture and its expiry clock.
                read.refresh_after = snapshot.refresh_after;
                return Ok(read);
            }
            let now = Instant::now();
            let live = snapshot.policy() == crate::SnapshotPolicy::Live;
            let refresh_after = if live {
                now + REFRESH_INTERVAL
            } else {
                snapshot.refresh_after
            };
            let reusable = if live {
                now < entry.refresh_after
            } else {
                entry.observed_at == snapshot.observed()
            };
            if reusable || entry.prepared().data_current(snapshot)? {
                if !reusable || (!live && entry.refresh_after != refresh_after) {
                    snapshot.check_cancelled()?;
                    read.refresh_after = refresh_after;
                    let mut index = self.lock()?;
                    let entry = index.books.get_mut(&key).expect("validated book");
                    entry.refresh_after = refresh_after;
                    entry.identity = identity;
                    entry.observed_at = snapshot.observed();
                }
                return Ok(read);
            }
        }
        let preparation = if requested == Preparation::Traits
            || previous
                .as_ref()
                .is_some_and(|entry| entry.traits.is_some())
        {
            Preparation::Traits
        } else {
            Preparation::Collection
        };
        // Per-book coalescing allows independent collections to prepare in parallel.
        // Scans stay outside the global index lock; active books cannot be evicted.
        #[cfg(test)]
        self.preparations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let statistics = Arc::new(Statistics::read(snapshot, scope, preparation)?);
        let summary = if preparation == Preparation::Traits {
            match &previous {
                Some(entry) if entry.summary.data_current(snapshot)? => entry.summary.clone(),
                _ => Arc::new(statistics.collection_only(snapshot)?),
            }
        } else {
            statistics.clone()
        };
        snapshot.check_cancelled()?;
        let mut index = self.lock()?;
        let used = index.touch();
        let traits = (preparation == Preparation::Traits).then(|| CachedTraits {
            statistics,
            used: if requested == Preparation::Traits {
                used
            } else {
                previous
                    .as_ref()
                    .and_then(|entry| entry.traits.as_ref())
                    .expect("prepared traits")
                    .used
            },
        });
        let entry = CachedBook {
            identity,
            observed_at: snapshot.observed(),
            summary,
            traits,
            refresh_after: if snapshot.policy() == crate::SnapshotPolicy::Live {
                Instant::now() + REFRESH_INTERVAL
            } else {
                snapshot.refresh_after
            },
            used,
        };
        let read = entry.read(requested).expect("prepared projection");
        if publish {
            index.insert(key, entry);
        }
        Ok(read)
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
