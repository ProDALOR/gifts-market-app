use crate::*;
use std::collections::{HashSet, VecDeque};

const MAX_SALE_AGE_MS: i64 = 60 * 60 * 1000;
const INTERESTING_CANDIDATES: usize = 400;

/// Use execution time for age, then let it advance with the observer's monotonic clock.
pub(super) fn recent(event: &Activity, now: tokio::time::Instant) -> bool {
    if event.kind != ActivityKind::Sold {
        return true;
    }
    let Some(executed) = event.order.executed_at else {
        return false;
    };
    let elapsed = i64::try_from(
        now.saturating_duration_since(event.observation.1)
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let age = event
        .observed_at
        .as_millisecond()
        .saturating_sub(executed.as_millisecond())
        .saturating_add(elapsed);
    (0..=MAX_SALE_AGE_MS).contains(&age)
}
type Execution = (
    market_gifts::VenueId,
    market_gifts::OrderId,
    jiff::Timestamp,
);
fn execution(event: &Activity) -> Option<Execution> {
    (event.kind == ActivityKind::Sold).then(|| {
        (
            event.order.book.venue_id.clone(),
            event.order.id.clone(),
            event.order.executed_at.expect("checked execution"),
        )
    })
}

pub(crate) struct History {
    epoch: uuid::Uuid,
    sequence: u64,
    floor: u64,
    bytes: usize,
    events: VecDeque<Arc<Activity>>,
    config: FeedConfig,
    executions: HashSet<Execution>,
    quotes: quotes::Quotes,
}
impl History {
    pub fn new(config: FeedConfig) -> Self {
        Self {
            epoch: uuid::Uuid::new_v4(),
            sequence: 0,
            floor: 0,
            bytes: 0,
            events: VecDeque::new(),
            config,
            executions: HashSet::new(),
            quotes: Default::default(),
        }
    }
    /// Return old ownership so the caller can release it outside the history lock.
    pub fn reset(&mut self) -> Self {
        std::mem::replace(self, Self::new(self.config))
    }
    fn trim(&mut self) {
        while self.events.front().is_some_and(|event| {
            self.events.len() > self.config.max_events
                || self.bytes > self.config.max_bytes
                || event.inserted.elapsed() >= self.config.retention
        }) {
            let event = self.events.pop_front().unwrap();
            if let Some(key) = execution(&event) {
                self.executions.remove(&key);
            }
            self.bytes = self.bytes.saturating_sub(event.bytes);
            self.floor = event.id.sequence;
        }
    }
    #[cfg(test)]
    pub fn append(&mut self, event: Activity) -> bool {
        self.record(event).is_some()
    }
    pub fn record(&mut self, mut event: Activity) -> Option<Arc<Activity>> {
        self.trim();
        if !recent(&event, tokio::time::Instant::now()) {
            return None;
        }
        if let Some(key) = execution(&event)
            && !self.executions.insert(key)
        {
            return None;
        }
        if !self.quotes.should_publish(&mut event) {
            return None;
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("feed sequence exhausted");
        event.id = FeedCursor {
            epoch: self.epoch,
            sequence: self.sequence,
        };
        self.bytes = self.bytes.saturating_add(event.bytes);
        let event = Arc::new(event);
        self.events.push_back(event.clone());
        self.trim();
        Some(event)
    }
    pub(super) fn validate(&self, cursor: FeedCursor) -> Result<(), FeedError> {
        if cursor.epoch != self.epoch
            || cursor.sequence < self.floor
            || cursor.sequence > self.sequence
        {
            Err(FeedError::Restart)
        } else {
            Ok(())
        }
    }
    pub(super) fn at_head(&self, cursor: FeedCursor) -> bool {
        cursor.epoch == self.epoch && cursor.sequence == self.sequence
    }

    pub(super) fn validate_current(&mut self, cursor: FeedCursor) -> Result<(), FeedError> {
        self.trim();
        self.validate(cursor)
    }
    #[cfg(test)]
    pub fn query(&mut self, query: &FeedQuery) -> Result<FeedPage, FeedError> {
        self.query_after(query, query.after)
    }
    pub fn query_after(
        &mut self,
        query: &FeedQuery,
        after: Option<FeedCursor>,
    ) -> Result<FeedPage, FeedError> {
        self.trim();
        if let Some(cursor) = after.or(query.before) {
            self.validate(cursor)?;
        }
        // Seek directly to the unread interval; empty/nonmatching reads allocate no row vector.
        let start = after.map_or(0, |after| {
            self.events
                .partition_point(|event| event.id.sequence <= after.sequence)
        });
        let end = query.before.map_or(self.events.len(), |before| {
            self.events
                .partition_point(|event| event.id.sequence < before.sequence)
        });
        let now = tokio::time::Instant::now();
        let matches = |event: &Activity| recent(event, now) && query.filters.matches(event);
        if query.filters.interesting_only {
            let mut seen = HashSet::new();
            let mut candidates = Vec::new();
            for event in self.events.iter().rev() {
                if !matches(event) {
                    continue;
                }
                let order = &event.order;
                if event.kind != ActivityKind::Sold
                    && (!seen.insert((&order.book.venue_id, &order.id))
                        || matches!(event.kind, ActivityKind::Removed | ActivityKind::BidRemoved))
                {
                    continue;
                }
                if !valuation::comparable(event, true) {
                    continue;
                }
                candidates.push(event.clone());
                if candidates.len() == INTERESTING_CANDIDATES {
                    break;
                }
            }
            candidates.reverse();
            return Ok(FeedPage {
                include_valuation: true,
                events: candidates,
                cursor: FeedCursor {
                    epoch: self.epoch,
                    sequence: self.sequence,
                },
                more: false,
            });
        }
        let mut events = Vec::new();
        let mut more = false;
        if after.is_some() {
            for event in self.events.range(start..end) {
                if !matches(event) {
                    continue;
                }
                if events.len() == query.limit as usize {
                    more = true;
                    break;
                }
                events.push(event.clone());
            }
        } else {
            for event in self.events.range(start..end).rev() {
                if !matches(event) {
                    continue;
                }
                if events.len() == query.limit as usize {
                    more = true;
                    break;
                }
                events.push(event.clone());
            }
            events.reverse();
        }
        let cursor = if after.is_some() && more {
            events.last().unwrap().id
        } else {
            FeedCursor {
                epoch: self.epoch,
                sequence: self.sequence,
            }
        };
        Ok(FeedPage {
            include_valuation: query.include_valuation,
            events,
            cursor,
            more,
        })
    }
}
