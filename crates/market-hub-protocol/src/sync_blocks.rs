//! Shared block identities and fingerprints for the hub and replica.
use crate::wire as w;
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const VERSION: u32 = 1;
pub const DAY_MS: i64 = 86_400_000;
pub const MANIFEST_FRAME_BYTES: usize = 512 * 1024;
pub const BLOCKS_PER_REQUEST: usize = 256;

pub fn day(time_ms: i64) -> i64 {
    time_ms.div_euclid(DAY_MS)
}

pub fn row_position(row: &w::Entity) -> Result<w::SnapshotRowPosition, &'static str> {
    use w::entity::Entity;
    let (kind, id, venue, executed_at_ms) = match row.entity.as_ref().ok_or("empty snapshot row")? {
        Entity::Venue(value) => (w::EntityKind::Venue, &value.id, "", None),
        Entity::Currency(value) => (w::EntityKind::Currency, &value.id, "", None),
        Entity::ItemType(value) => (w::EntityKind::ItemType, &value.id, "", None),
        Entity::Attribute(value) => (w::EntityKind::Attribute, &value.id, "", None),
        Entity::AttributeOption(value) => (w::EntityKind::AttributeOption, &value.id, "", None),
        Entity::Feed(value) => (w::EntityKind::Feed, &value.id, "", None),
        Entity::Order(order) => {
            let book = order.book.as_ref().ok_or("snapshot order has no book")?;
            (
                w::EntityKind::Order,
                &order.id,
                book.venue_id.as_str(),
                order.executed_at_ms,
            )
        }
    };
    Ok(w::SnapshotRowPosition {
        key: Some(w::Key {
            kind: kind as i32,
            id: id.clone(),
            venue_id: venue.into(),
        }),
        executed_at_ms,
    })
}

pub fn row_order(position: &w::SnapshotRowPosition) -> (Option<i64>, i32, &str, &str) {
    let key = position
        .key
        .as_ref()
        .expect("position generated from a row");
    (position.executed_at_ms, key.kind, &key.venue_id, &key.id)
}

/// Persisted generation, row count, byte count and hash. Zero rows marks an invalidated day.
pub type DayCacheRow = (u128, u64, u64, [u8; 32]);

pub fn cached_day(
    day: i64,
    (generation, rows, bytes, digest): DayCacheRow,
    expected: u128,
) -> Option<w::SnapshotBlock> {
    (generation == expected && rows > 0 && bytes >= rows).then(|| w::SnapshotBlock {
        id: Some(BlockId::Executions(day).into()),
        rows,
        bytes,
        digest: digest.to_vec(),
    })
}

pub fn day_cache_row(generation: u128, block: &w::SnapshotBlock) -> DayCacheRow {
    (
        generation,
        block.rows,
        block.bytes,
        block.digest.as_slice().try_into().expect("SHA-256 digest"),
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum BlockId {
    Catalog,
    Book {
        venue: String,
        collection: String,
        currency: String,
        side: w::OrderMode,
    },
    Executions(i64),
}

impl BlockId {
    pub fn contains(&self, entity: &w::Entity) -> bool {
        match (self, &entity.entity) {
            (Self::Catalog, Some(row)) => !matches!(row, w::entity::Entity::Order(_)),
            (
                Self::Book {
                    venue,
                    collection,
                    currency,
                    side,
                },
                Some(w::entity::Entity::Order(order)),
            ) => {
                order.mode == *side as i32
                    && order.book.as_ref().is_some_and(|book| {
                        book.venue_id == *venue
                            && book.item_type_id == *collection
                            && book.currency_id == *currency
                    })
            }
            (Self::Executions(expected), Some(w::entity::Entity::Order(order))) => {
                order.mode == w::OrderMode::Executed as i32
                    && order
                        .executed_at_ms
                        .is_some_and(|time| time >= 0 && day(time) == *expected)
            }
            _ => false,
        }
    }

    pub fn of_entity(entity: &w::Entity) -> Result<Self, &'static str> {
        match entity.entity.as_ref().ok_or("empty snapshot row")? {
            w::entity::Entity::Order(order) => match w::OrderMode::try_from(order.mode) {
                Ok(w::OrderMode::Executed) => order
                    .executed_at_ms
                    .filter(|time| *time >= 0)
                    .map(|time| Self::Executions(day(time)))
                    .ok_or("invalid execution timestamp"),
                Ok(side @ (w::OrderMode::Ask | w::OrderMode::Bid)) => {
                    let book = order.book.as_ref().ok_or("snapshot order has no book")?;
                    Ok(Self::book(book, side))
                }
                _ => Err("invalid snapshot order side"),
            },
            _ => Ok(Self::Catalog),
        }
    }

    fn book(book: &w::BookKey, side: w::OrderMode) -> Self {
        Self::Book {
            venue: book.venue_id.clone(),
            collection: book.item_type_id.clone(),
            currency: book.currency_id.clone(),
            side,
        }
    }
}

impl TryFrom<&w::SnapshotBlockId> for BlockId {
    type Error = &'static str;

    fn try_from(id: &w::SnapshotBlockId) -> Result<Self, Self::Error> {
        use w::snapshot_block_id::Kind;
        match id.kind.as_ref().ok_or("missing snapshot block kind")? {
            Kind::Catalog(_) => Ok(Self::Catalog),
            Kind::BookSide(book) => match w::OrderMode::try_from(book.side) {
                Ok(side @ (w::OrderMode::Ask | w::OrderMode::Bid)) => {
                    let book = book.book.as_ref().ok_or("missing snapshot book")?;
                    if book.venue_id.is_empty()
                        || book.item_type_id.is_empty()
                        || book.currency_id.is_empty()
                    {
                        return Err("incomplete snapshot book");
                    }
                    Ok(Self::book(book, side))
                }
                _ => Err("invalid snapshot book side"),
            },
            Kind::ExecutionDay(day)
                if *day >= 0
                    && day
                        .checked_add(1)
                        .and_then(|end| end.checked_mul(DAY_MS))
                        .is_some() =>
            {
                Ok(Self::Executions(*day))
            }
            Kind::ExecutionDay(_) => Err("invalid snapshot UTC day"),
        }
    }
}

impl From<BlockId> for w::SnapshotBlockId {
    fn from(id: BlockId) -> Self {
        use w::snapshot_block_id::Kind;
        let kind = match id {
            BlockId::Catalog => Kind::Catalog(w::Empty {}),
            BlockId::Executions(day) => Kind::ExecutionDay(day),
            BlockId::Book {
                venue,
                collection,
                currency,
                side,
            } => Kind::BookSide(w::SnapshotBookSide {
                side: side as i32,
                book: Some(w::BookKey {
                    venue_id: venue,
                    item_type_id: collection,
                    currency_id: currency,
                }),
            }),
        };
        Self { kind: Some(kind) }
    }
}

pub struct BlockDigest {
    hash: Sha256,
    rows: u64,
    bytes: u64,
}
impl Default for BlockDigest {
    fn default() -> Self {
        let mut hash = Sha256::new();
        hash.update(b"market-snapshot-block-v1");
        Self {
            hash,
            rows: 0,
            bytes: 0,
        }
    }
}
impl BlockDigest {
    pub fn size(&self) -> (u64, u64) {
        (self.rows, self.bytes)
    }

    /// Hash canonical protobuf payloads in primary-key order.
    pub fn push(&mut self, payload: &[u8]) {
        self.hash.update((payload.len() as u64).to_be_bytes());
        self.hash.update(payload);
        self.rows += 1;
        self.bytes += payload.len() as u64;
    }
    pub fn finish(self, id: BlockId) -> w::SnapshotBlock {
        w::SnapshotBlock {
            id: Some(id.into()),
            rows: self.rows,
            bytes: self.bytes,
            digest: self.hash.finalize().to_vec(),
        }
    }
}

#[derive(Default)]
pub struct ManifestBuilder(BTreeMap<BlockId, BlockDigest>);
impl ManifestBuilder {
    pub fn push(&mut self, id: BlockId, payload: &[u8]) {
        self.0.entry(id).or_default().push(payload);
    }
    pub fn push_entity(
        &mut self,
        row: &w::Entity,
        buffer: &mut Vec<u8>,
    ) -> Result<(), &'static str> {
        let id = BlockId::of_entity(row)?;
        buffer.clear();
        let encoded = match row.entity.as_ref() {
            Some(w::entity::Entity::Order(order)) if matches!(id, BlockId::Executions(_)) => {
                order.encode(buffer)
            }
            _ => row.encode(buffer),
        };
        encoded.map_err(|_| "cannot encode snapshot row")?;
        self.push(id, buffer);
        Ok(())
    }
    pub fn finish(self) -> Vec<w::SnapshotBlock> {
        self.0
            .into_iter()
            .map(|(id, digest)| digest.finish(id))
            .collect()
    }
}
