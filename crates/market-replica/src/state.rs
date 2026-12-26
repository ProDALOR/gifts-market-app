use crate::book_index::{BookIndex, BookPartition};
pub use crate::types::Key;
use crate::types::{EntityKind, OrderMode};
use im::OrdMap;
use market_hub_protocol::wire as w;
use rust_decimal::Decimal;
use std::{
    borrow::Cow,
    ops::Bound::{Excluded, Included, Unbounded},
    sync::Arc,
};
use tonic::Status;

pub fn entity_key(entity: &w::Entity) -> Result<Key, Status> {
    use w::entity::Entity as E;
    let (kind, id, venue) = match entity
        .entity
        .as_ref()
        .ok_or_else(|| Status::data_loss("empty entity"))?
    {
        E::Venue(v) => (EntityKind::Venue, &v.id, ""),
        E::Currency(v) => (EntityKind::Currency, &v.id, ""),
        E::ItemType(v) => (EntityKind::ItemType, &v.id, ""),
        E::Attribute(v) => (EntityKind::Attribute, &v.id, ""),
        E::AttributeOption(v) => (EntityKind::AttributeOption, &v.id, ""),
        E::Feed(v) => (EntityKind::Feed, &v.id, ""),
        E::Order(v) => (
            EntityKind::Order,
            &v.id,
            v.book
                .as_ref()
                .ok_or_else(|| Status::data_loss("missing order book"))?
                .venue_id
                .as_str(),
        ),
    };
    Ok(Key {
        kind,
        venue_id: venue.into(),
        id: id.clone(),
    })
}
pub fn order(entity: &w::Entity) -> Option<&w::Order> {
    match entity.entity.as_ref()? {
        w::entity::Entity::Order(order) => Some(order),
        _ => None,
    }
}
pub fn decimal(value: &str) -> Result<Decimal, Status> {
    if value.len() > 128 {
        return Err(Status::invalid_argument("decimal too long"));
    }
    Decimal::from_str_exact(value)
        .map(|v| v.normalize())
        .map_err(|_| Status::invalid_argument("invalid exact decimal"))
}
#[derive(Clone, Default)]
pub struct State {
    metadata: OrdMap<Key, Arc<w::Entity>>,
    books: BookIndex,
}
impl State {
    pub(crate) fn ask_snapshot(&self) -> Self {
        Self {
            metadata: self.metadata.clone(),
            books: self.books.ask_snapshot(),
        }
    }
    pub fn apply<'a>(
        &mut self,
        changes: impl IntoIterator<Item = &'a w::Change>,
    ) -> Result<(), Status> {
        for change in changes {
            match &change.change {
                Some(w::change::Change::Upsert(entity)) => {
                    self.upsert_entity(Cow::Borrowed(entity))?
                }
                Some(w::change::Change::Remove(remove)) => self.remove(&Key::try_from(
                    remove
                        .key
                        .as_ref()
                        .ok_or_else(|| Status::data_loss("missing removal key"))?,
                )?)?,
                None => return Err(Status::data_loss("empty change")),
            }
        }
        Ok(())
    }
    pub fn books(&self) -> &BookIndex {
        &self.books
    }
    pub(crate) fn books_for_restore(&mut self) -> &mut BookIndex {
        &mut self.books
    }
    pub(crate) fn current_count(&self) -> usize {
        self.metadata.len() + self.books.order_count()
    }
    pub(crate) fn catalog_rows(&self) -> impl Iterator<Item = &w::Entity> {
        self.metadata.values().map(Arc::as_ref)
    }
    pub(crate) fn current_locations(&self) -> impl Iterator<Item = (&Key, Option<&BookPartition>)> {
        self.metadata.keys().map(|key| (key, None)).chain(
            self.books
                .locations()
                .map(|(key, partition)| (key, Some(partition))),
        )
    }
    pub fn entity(&self, key: &Key) -> Option<&Arc<w::Entity>> {
        if key.kind == EntityKind::Order {
            self.books.get(key)
        } else {
            self.metadata.get(key)
        }
    }
    /// Preserve the legacy (kind, venue, ID) order across metadata and active orders.
    pub fn range(
        &self,
        after: Option<&Key>,
        kind: Option<EntityKind>,
    ) -> impl Iterator<Item = (&Key, &Arc<w::Entity>)> + use<'_> {
        let low = after.cloned().map(Excluded).unwrap_or_else(|| {
            kind.map(|kind| Included(Key::first(kind)))
                .unwrap_or(Unbounded)
        });
        let high = kind
            .and_then(EntityKind::next)
            .map(|kind| Excluded(Key::first(kind)))
            .unwrap_or(Unbounded);
        let metadata = (kind != Some(EntityKind::Order))
            .then(|| self.metadata.range((low.clone(), high.clone())))
            .into_iter()
            .flatten();
        // Order is the last entity kind in the persisted and continuation ordering.
        let orders = kind
            .is_none_or(|kind| kind == EntityKind::Order)
            .then(|| self.books.range((low, high)))
            .into_iter()
            .flatten();
        metadata.chain(orders)
    }
    pub fn get(&self, kind: EntityKind, id: &str) -> Option<&w::entity::Entity> {
        self.entity(&Key {
            kind,
            venue_id: String::new(),
            id: id.into(),
        })?
        .entity
        .as_ref()
    }
    pub(crate) fn upsert(&mut self, entity: w::Entity) -> Result<(), Status> {
        self.upsert_entity(Cow::Owned(entity))
    }
    /// Restore unique, checked storage identities into a fresh state without replacement lookups.
    pub(crate) fn insert_restored(&mut self, key: Key, entity: w::Entity) -> Result<(), Status> {
        let entity = Arc::new(entity);
        if key.kind == EntityKind::Order {
            return self.books.insert_restored(key, &entity);
        }
        if let Some(w::entity::Entity::Feed(feed)) = &entity.entity {
            self.books.upsert_feed(&key, feed);
        }
        self.metadata.insert(key, entity);
        Ok(())
    }
    fn upsert_entity(&mut self, entity: Cow<'_, w::Entity>) -> Result<(), Status> {
        let key = entity_key(&entity)?;
        let mode = order(&entity)
            .map(|order| OrderMode::try_from(order.mode))
            .transpose()?;
        if mode == Some(OrderMode::Executed) {
            return self.remove(&key);
        }
        let previous = self.entity(&key);
        if previous.is_some_and(|old| old.as_ref() == entity.as_ref()) {
            return Ok(());
        }
        let entity = Arc::new(entity.into_owned());
        if key.kind == EntityKind::Order {
            return self.books.upsert_order(key, &entity);
        }
        if let Some(w::entity::Entity::Feed(feed)) = &entity.entity {
            self.books.upsert_feed(&key, feed);
        }
        self.metadata.insert(key, entity);
        Ok(())
    }
    pub fn remove(&mut self, key: &Key) -> Result<(), Status> {
        if key.kind == EntityKind::Order {
            return self.books.remove(key);
        }
        if key.kind == EntityKind::Feed {
            self.books.remove_feed(key);
        }
        self.metadata.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
