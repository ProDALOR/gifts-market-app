use crate::*;
use std::collections::{HashSet, VecDeque};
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
    pub fn append(&mut self, mut event: Activity) -> bool {
        self.trim();
        if let Some(key) = execution(&event) {
            if !self.executions.insert(key) {
                return false;
            }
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
        self.events.push_back(Arc::new(event));
        self.trim();
        true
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
        let mut events = Vec::new();
        let mut more = false;
        if after.is_some() {
            for event in self.events.range(start..end) {
                if !query.filters.matches(event) {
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
                if !query.filters.matches(event) {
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
