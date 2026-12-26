//! Immutable execution tail: reads never wait for the durable writer.
use crate::{
    query::Filter,
    ranking::ExecutionRank,
    state,
    storage::{HISTORY_SORTS, Snapshot, failure, history_bounds},
    types::Position,
};
use market_hub_protocol::wire as w;
use prost::Message;
use std::{
    ops::Bound::{Excluded, Included},
    sync::Arc,
};
use tonic::Status;

// Include the execution payload and the copied index paths in the repair budget.
pub(crate) fn tail_charge(order: &w::Order) -> u128 {
    order.encoded_len().saturating_mul(4).saturating_add(1024) as u128 + 32 * 1024
}

type Rank = (u8, String, String, ExecutionRank, Position);
type Ranked = (ExecutionRank, Position);
#[derive(Clone, PartialEq)]
struct Execution {
    sequence: u64,
    order: Arc<w::Order>,
}
#[derive(Clone, Default)]
pub(super) struct Pending {
    recent: im::Vector<Arc<w::Order>>,
    recent_bytes: usize,
    orders: im::OrdMap<Position, Execution>,
    identities: im::OrdMap<(String, String), Position>,
    ranks: im::OrdMap<Rank, ()>,
    tail_allocation: u128,
}
impl Snapshot {
    /// Bridge the Hub's asynchronous export. This tail is part of the pinned
    /// view, independent of when local checkpoint writes complete.
    pub(crate) fn with_recent<'a>(
        &self,
        changes: impl Iterator<Item = &'a w::Change>,
    ) -> (Self, bool) {
        let mut next = self.clone();
        let tail = &mut next.pending;
        let mut changed = false;
        for change in changes {
            let Some(w::change::Change::Upsert(entity)) = &change.change else {
                continue;
            };
            let Some(order) =
                state::order(entity).filter(|o| o.mode == w::OrderMode::Executed as i32)
            else {
                continue;
            };
            changed = true;
            tail.recent_bytes += order.encoded_len();
            tail.recent.push_back(Arc::new(order.clone()));
            while tail.recent.len() > 2048 || tail.recent_bytes > 4 * 1024 * 1024 {
                tail.recent_bytes -= tail
                    .recent
                    .pop_front()
                    .expect("nonempty sale tail")
                    .encoded_len();
            }
        }
        (next, changed)
    }
    pub(crate) fn recent(&self) -> impl Iterator<Item = &w::Order> {
        self.pending.recent.iter().map(Arc::as_ref)
    }
    pub(crate) fn stage<'a>(
        &self,
        sequence: u64,
        changes: impl Iterator<Item = &'a w::Change>,
    ) -> Result<(Self, bool), Status> {
        self.stage_orders(
            sequence,
            changes.filter_map(|change| {
                let Some(w::change::Change::Upsert(entity)) = &change.change else {
                    return None;
                };
                state::order(entity).filter(|order| order.mode == w::OrderMode::Executed as i32)
            }),
        )
    }
    pub(crate) fn stage_orders<'a>(
        &self,
        sequence: u64,
        orders: impl Iterator<Item = &'a w::Order>,
    ) -> Result<(Self, bool), Status> {
        let mut next = self.clone();
        let mut changed = false;
        for order in orders {
            let book = order
                .book
                .as_ref()
                .ok_or_else(|| Status::data_loss("missing execution book"))?;
            let identity = (book.venue_id.clone(), order.id.clone());
            let position = Position {
                executed_at_ms: order
                    .executed_at_ms
                    .ok_or_else(|| Status::data_loss("missing execution time"))?,
                venue_id: book.venue_id.clone(),
                order_id: order.id.clone(),
            };
            let existing = if let Some(position) = next.pending.identities.get(&identity) {
                Some(
                    next.pending
                        .orders
                        .get(position)
                        .expect("pending identity")
                        .order
                        .as_ref()
                        .clone(),
                )
            } else {
                let identities = self
                    .read
                    .open_table(crate::storage::IDENTITIES)
                    .map_err(failure)?;
                match identities
                    .get((book.venue_id.as_str(), order.id.as_str()))
                    .map_err(failure)?
                {
                    Some(time) => self
                        .execution(&Position {
                            executed_at_ms: time.value(),
                            ..position.clone()
                        })?
                        .and_then(|entity| match entity.entity {
                            Some(w::entity::Entity::Order(order)) => Some(order),
                            _ => None,
                        }),
                    None => None,
                }
            };
            if let Some(mut existing) = existing {
                existing.observed_at_ms = order.observed_at_ms;
                if existing != *order {
                    return Err(Status::data_loss("executed identity changed contents"));
                }
                continue;
            }
            for sort in HISTORY_SORTS {
                next.pending.ranks.insert(
                    (
                        sort.criterion(),
                        book.item_type_id.clone(),
                        book.currency_id.clone(),
                        ExecutionRank::new(sort, sort.rank(order, true)?),
                        position.clone(),
                    ),
                    (),
                );
            }
            next.pending.identities.insert(identity, position.clone());
            next.pending.tail_allocation = next
                .pending
                .tail_allocation
                .saturating_add(tail_charge(order));
            next.pending.orders.insert(
                position,
                Execution {
                    sequence,
                    order: Arc::new(order.clone()),
                },
            );
            changed = true;
        }
        Ok((next, changed))
    }
    pub(crate) fn persisted(&self, base: &Self, sequence: u64) -> Result<Self, Status> {
        let mut pending = self.pending.clone();
        for (position, entry) in &self.pending.orders {
            if entry.sequence <= sequence {
                pending.tail_allocation = pending
                    .tail_allocation
                    .saturating_sub(tail_charge(&entry.order));
                pending.orders.remove(position);
                pending
                    .identities
                    .remove(&(position.venue_id.clone(), position.order_id.clone()));
                let book = entry.order.book.as_ref().expect("validated book");
                for sort in HISTORY_SORTS {
                    pending.ranks.remove(&(
                        sort.criterion(),
                        book.item_type_id.clone(),
                        book.currency_id.clone(),
                        ExecutionRank::new(sort, sort.rank(&entry.order, true)?),
                        position.clone(),
                    ));
                }
            }
        }
        Ok(Self {
            read: base.read.clone(),
            _store: base._store.clone(),
            pending,
        })
    }
}
impl Pending {
    pub(crate) fn tail_allocation(&self) -> u128 {
        self.tail_allocation
    }
    pub fn order(&self, position: &Position) -> Option<&Arc<w::Order>> {
        self.orders.get(position).map(|entry| &entry.order)
    }
    pub fn chronological<'a>(
        &'a self,
        after: Option<&'a Position>,
        from: i64,
        until: Option<i64>,
    ) -> impl Iterator<Item = Result<Position, Status>> + 'a {
        let start = after.cloned().map(Excluded).unwrap_or_else(|| {
            Included(Position {
                executed_at_ms: from,
                venue_id: String::new(),
                order_id: String::new(),
            })
        });
        let end = until
            .map(|time| {
                Excluded(Position {
                    executed_at_ms: time,
                    venue_id: String::new(),
                    order_id: String::new(),
                })
            })
            .unwrap_or(std::ops::Bound::Unbounded);
        self.orders
            .range((start, end))
            .filter(move |(position, _)| position.executed_at_ms >= from)
            .map(|(position, _)| Ok(position.clone()))
    }
    pub fn ranked<'a>(
        &'a self,
        filter: &Filter,
        after: Option<&(String, Position)>,
        end: Option<&(String, Position)>,
    ) -> Result<Box<dyn Iterator<Item = Result<Ranked, Status>> + 'a>, Status> {
        let scope = filter
            .scope
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing ranked scope"))?;
        let item = scope
            .item_type_id
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing item"))?;
        let currency = scope
            .currency_id
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing currency"))?;
        let key = |rank, position| {
            (
                filter.sort.criterion(),
                item.clone(),
                currency.clone(),
                rank,
                position,
            )
        };
        let boundary = |value: &(String, Position)| {
            Ok::<_, Status>(key(
                ExecutionRank::new(filter.sort, state::decimal(&value.0)?),
                value.1.clone(),
            ))
        };
        let after = after.map(boundary).transpose()?;
        let end = end.map(boundary).transpose()?;
        let minimum = key(
            ExecutionRank::MIN,
            Position {
                executed_at_ms: i64::MIN,
                venue_id: String::new(),
                order_id: String::new(),
            },
        );
        let maximum = key(
            ExecutionRank::MAX,
            Position {
                executed_at_ms: i64::MAX,
                venue_id: "\u{10ffff}".into(),
                order_id: "\u{10ffff}".into(),
            },
        );
        let (lower, upper) = history_bounds(filter.sort, after, end, minimum, maximum);
        let rows = self.ranks.range((lower, upper));
        let rows: Box<dyn Iterator<Item = _>> = if filter.sort.descending() {
            Box::new(rows.rev())
        } else {
            Box::new(rows)
        };
        Ok(Box::new(rows.map(|((_, _, _, rank, position), _)| {
            Ok((*rank, position.clone()))
        })))
    }
}
pub(super) fn merge<T: Ord>(
    stored: impl Iterator<Item = Result<T, Status>>,
    pending: impl Iterator<Item = Result<T, Status>>,
    descending: bool,
) -> impl Iterator<Item = Result<T, Status>> {
    let mut stored = stored.peekable();
    let mut pending = pending.peekable();
    std::iter::from_fn(move || match (stored.peek(), pending.peek()) {
        (None, _) => pending.next(),
        (_, None) | (Some(Err(_)), _) => stored.next(),
        (_, Some(Err(_))) => pending.next(),
        (Some(Ok(left)), Some(Ok(right))) => {
            let order = left.cmp(right);
            if order.is_eq() {
                stored.next();
                return pending.next();
            }
            if order.is_lt() != descending {
                stored.next()
            } else {
                pending.next()
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        storage::Store,
        test_support::{entity, order, upsert},
    };

    #[test]
    fn completing_persistence_releases_only_committed_execution_tail_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("replica.redb"), "tail-test").unwrap();
        let first = order("first", "2", Some(100));
        let second = order("second", "3", Some(200));
        let base = store.snapshot().unwrap();
        let (view, _) = base.stage_orders(1, [&first].into_iter()).unwrap();
        let (view, _) = view.stage_orders(2, [&second].into_iter()).unwrap();
        assert_eq!(
            view.pending.tail_allocation(),
            tail_charge(&first) + tail_charge(&second)
        );

        store
            .apply(
                &[upsert(entity(w::entity::Entity::Order(first)))],
                Some("first"),
            )
            .unwrap();
        let persisted = view.persisted(&store.snapshot().unwrap(), 1).unwrap();
        assert_eq!(persisted.pending.tail_allocation(), tail_charge(&second));
        assert_eq!(persisted.pending.orders.len(), 1);
        assert_eq!(view.pending.orders.len(), 2);
    }
}
