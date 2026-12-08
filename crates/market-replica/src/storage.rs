use crate::{
    query::Filter,
    ranking::ExecutionRank,
    state::{self, State},
    types::{IndexKind, IndexTerm, Key, Leaf, OrderMode, Sort},
};
use market_hub_protocol::wire as w;
use prost::Message;
use redb::{
    Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition, TableError, TableHandle, WriteTransaction,
};
use std::ops::Bound::{self, Excluded, Included};
use std::time::{Duration, Instant};
use std::{collections::BTreeSet, path::Path, sync::Arc};
use tonic::Status;

mod day_hashes;
#[cfg(test)]
mod recovery_benchmark;
mod repair;
mod restore;
mod schema;
pub(crate) use repair::SnapshotRepair;
#[cfg(test)]
use restore::{RESTORE_SAMPLE_STRIDE, RestoreTimings};
use schema::Schema;

pub use crate::types::Position;
type Identity<'a> = (i32, &'a str, &'a str);
type TimeKey<'a> = (i64, &'a str, &'a str);
type IndexKey<'a> = (u8, &'a [u8], &'a [u8], TimeKey<'a>);
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
const CURRENT: TableDefinition<Identity<'static>, &[u8]> = TableDefinition::new("current");
const EXECUTIONS: TableDefinition<TimeKey<'static>, &[u8]> = TableDefinition::new("executions");
pub(super) const IDENTITIES: TableDefinition<(&str, &str), i64> =
    TableDefinition::new("identities");
const INDEX: TableDefinition<IndexKey<'static>, ()> = TableDefinition::new("index");
pub(crate) type RankedHistoryPage = (Vec<w::Entity>, Option<(String, Position)>);
type RankedExecution<'a> = (u8, &'a str, &'a str, &'a [u8], TimeKey<'a>);
const SORTED: TableDefinition<RankedExecution<'static>, ()> =
    TableDefinition::new(schema::RANKS_READY);
#[derive(Clone)]
pub struct Store(
    Arc<Database>,
    CommitMode,
    #[cfg(test)] Arc<std::sync::atomic::AtomicU8>,
);

#[derive(Clone, Copy, Debug, Default)]
enum CommitMode {
    #[cfg(test)]
    Normal,
    #[default]
    QuickRepair,
}
impl CommitMode {
    fn begin(self, database: &Database) -> Result<WriteTransaction, Status> {
        let mut transaction = database.begin_write().map_err(failure)?;
        transaction.set_quick_repair(matches!(self, Self::QuickRepair));
        Ok(transaction)
    }
}
#[derive(Clone)]
pub struct Snapshot {
    pub read: Arc<ReadTransaction>,
    pub _store: Store,
    pub(super) pending: super::pending_history::Pending,
}
pub(crate) struct Applied {
    pub updated_at: Option<i64>,
    pub data_changed: bool,
    pub history_changed: bool,
    pub timings: WriteTimings,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct WriteTimings {
    pub wait: Duration,
    pub write: Duration,
    pub commit: Duration,
    pub history_payload: Duration,
    pub history_indexes: Duration,
}

#[derive(Debug)]
pub(crate) struct ApplyError {
    pub status: Status,
    pub commit_attempted: bool,
}
impl From<Status> for ApplyError {
    fn from(status: Status) -> Self {
        Self {
            status,
            commit_attempted: false,
        }
    }
}
impl From<ApplyError> for Status {
    fn from(error: ApplyError) -> Self {
        error.status
    }
}
pub(crate) struct Checkpoint {
    pub cursor: String,
    pub updated_at: Option<i64>,
}
pub fn failure(error: impl std::fmt::Display) -> Status {
    tracing::error!(%error,"replica storage failed");
    Status::unavailable("local market storage unavailable")
}
fn value(
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Vec<u8>, Status> {
    Ok(meta
        .get(key)
        .map_err(failure)?
        .map(|v| v.value().to_vec())
        .unwrap_or_default())
}
#[derive(Clone, Copy)]
enum IndexWrites {
    Sorted,
    Incremental,
    Omit,
}

impl Store {
    pub fn open(path: &Path, source: &str) -> Result<Self, Status> {
        Self::open_checked(path, source, &|| Ok(()))
    }
    pub(crate) fn open_checked(
        path: &Path,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        Self::open_with_commits(path, source, CommitMode::default(), check)
    }
    fn open_with_commits(
        path: &Path,
        source: &str,
        commits: CommitMode,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        check()?;
        if source.is_empty() {
            return Err(Status::invalid_argument("empty replica service identity"));
        }
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| failure("missing data directory"))?,
        )
        .map_err(failure)?;
        let started = Instant::now();
        tracing::info!(
            database_bytes = path.metadata().map_or(0, |metadata| metadata.len()),
            quick_repair = matches!(commits, CommitMode::QuickRepair),
            "opening replica database"
        );
        let database = Database::builder()
            .set_repair_callback(move |repair| {
                tracing::info!(
                    progress_percent = repair.progress() * 100.0,
                    elapsed_ms = started.elapsed().as_millis(),
                    "replica database repair progress"
                );
            })
            .create(path)
            .map_err(failure)?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "replica database opened"
        );
        check()?;
        let schema = schema::inspect(&database, source)?;
        let schema = if schema != Schema::Empty && repair::rollback_repair(&database, commits)? {
            schema::inspect(&database, source)?
        } else {
            schema
        };
        if schema != Schema::Current {
            schema::upgrade(&database, source, schema, commits, check)?;
        }
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "replica storage validated"
        );
        Ok(Self(
            Arc::new(database),
            commits,
            #[cfg(test)]
            Arc::default(),
        ))
    }

    fn begin_write(&self) -> Result<WriteTransaction, Status> {
        self.1.begin(&self.0)
    }

    pub fn snapshot(&self) -> Result<Snapshot, Status> {
        Ok(Snapshot {
            read: Arc::new(self.0.begin_read().map_err(failure)?),
            _store: self.clone(),
            pending: Default::default(),
        })
    }
    #[cfg(test)]
    pub fn fail_commit_once(&self, committed: bool) {
        self.2.store(
            if committed { 2 } else { 1 },
            std::sync::atomic::Ordering::SeqCst,
        );
    }
    #[cfg(test)]
    pub(crate) fn use_full_repair_for_test(&mut self) {
        self.1 = CommitMode::Normal;
    }
    pub fn cursor(&self) -> Result<String, Status> {
        Ok(self.snapshot()?.checkpoint()?.cursor)
    }
    #[cfg(test)]
    pub fn updated_at(&self) -> Result<Option<i64>, Status> {
        Ok(self.snapshot()?.checkpoint()?.updated_at)
    }
    #[cfg(test)]
    pub fn state(&self) -> Result<State, Status> {
        self.snapshot()?.state()
    }
    pub fn apply<'a>(
        &self,
        changes: impl IntoIterator<Item = &'a w::Change>,
        cursor: Option<&str>,
    ) -> Result<Applied, ApplyError> {
        self.apply_with_index_order(changes, cursor, cursor.is_none())
    }
    pub(crate) fn apply_with_index_order<'a>(
        &self,
        changes: impl IntoIterator<Item = &'a w::Change>,
        cursor: Option<&str>,
        bulk: bool,
    ) -> Result<Applied, ApplyError> {
        let indexes = if bulk {
            IndexWrites::Sorted
        } else {
            IndexWrites::Incremental
        };
        self.apply_indexed(changes, cursor, indexes)
    }
    pub(crate) fn stage_sync_rows(&self, changes: &[w::Change]) -> Result<Applied, ApplyError> {
        self.apply_indexed(changes, None, IndexWrites::Omit)
    }
    fn apply_indexed<'a>(
        &self,
        changes: impl IntoIterator<Item = &'a w::Change>,
        cursor: Option<&str>,
        indexes: IndexWrites,
    ) -> Result<Applied, ApplyError> {
        let waiting = Instant::now();
        let mut tx = if cursor.is_some() {
            self.begin_write()?
        } else {
            self.0.begin_write().map_err(failure)?
        };
        let wait = waiting.elapsed();
        let writing = Instant::now();
        tx.set_durability(if cursor.is_some() {
            Durability::Immediate
        } else {
            Durability::None
        })
        .map_err(failure)?;
        let mut applied = Applied {
            updated_at: None,
            data_changed: false,
            history_changed: false,
            timings: WriteTimings {
                wait,
                ..Default::default()
            },
        };
        let mut changes = changes.into_iter().peekable();
        if changes.peek().is_some() {
            let mut changed_days = BTreeSet::new();
            let mut current = tx.open_table(CURRENT).map_err(failure)?;
            let mut executions = tx.open_table(EXECUTIONS).map_err(failure)?;
            let mut identities = tx.open_table(IDENTITIES).map_err(failure)?;
            let mut index = tx.open_table(INDEX).map_err(failure)?;
            let mut ranked = tx.open_table(SORTED).map_err(failure)?;
            let mut encoded = Vec::new();
            let mut pending = matches!(indexes, IndexWrites::Sorted).then(HistoryIndexes::default);
            for change in changes {
                match change
                    .change
                    .as_ref()
                    .ok_or_else(|| Status::data_loss("empty change"))?
                {
                    w::change::Change::Remove(remove) => {
                        let k = remove
                            .key
                            .as_ref()
                            .ok_or_else(|| Status::data_loss("missing removal key"))?;
                        applied.data_changed |= current
                            .remove(Key::try_from(k)?.stored())
                            .map_err(failure)?
                            .is_some();
                    }
                    w::change::Change::Upsert(entity) => {
                        let key = state::entity_key(entity)?;
                        if let Some(order) = state::order(entity).filter(|v| {
                            OrderMode::try_from(v.mode).ok() == Some(OrderMode::Executed)
                        }) {
                            let payload_started = Instant::now();
                            let book = order
                                .book
                                .as_ref()
                                .ok_or_else(|| Status::data_loss("missing book"))?;
                            let venue = book.venue_id.as_str();
                            let id = order.id.as_str();
                            let time = order
                                .executed_at_ms
                                .ok_or_else(|| Status::data_loss("missing execution time"))?;
                            applied.data_changed |=
                                current.remove(key.stored()).map_err(failure)?.is_some();
                            if contains_execution(&identities, &executions, order, venue, id)? {
                                applied.timings.history_payload += payload_started.elapsed();
                                continue;
                            }
                            encoded.clear();
                            encoded.reserve(order.encoded_len());
                            order.encode(&mut encoded).map_err(failure)?;
                            executions
                                .insert((time, venue, id), encoded.as_slice())
                                .map_err(failure)?;
                            applied.data_changed = true;
                            applied.history_changed = true;
                            if !matches!(indexes, IndexWrites::Omit) {
                                changed_days.insert(market_hub_protocol::sync_blocks::day(time));
                            }
                            identities.insert((venue, id), time).map_err(failure)?;
                            applied.timings.history_payload += payload_started.elapsed();
                            let indexes_started = Instant::now();
                            if let Some(pending) = &mut pending {
                                pending.add(order)?;
                                if pending.bytes >= crate::limits::MAX_HISTORY_INDEX_BYTES {
                                    pending.flush(&mut ranked, &mut index)?;
                                }
                            } else if matches!(indexes, IndexWrites::Incremental) {
                                insert_ranks(&mut ranked, order)?;
                                for IndexTerm { kind, path, value } in execution_indexes(order)? {
                                    index
                                        .insert(
                                            (
                                                kind as u8,
                                                path.as_slice(),
                                                value.as_slice(),
                                                (time, venue, id),
                                            ),
                                            (),
                                        )
                                        .map_err(failure)?;
                                }
                            }
                            applied.timings.history_indexes += indexes_started.elapsed();
                        } else {
                            encoded.clear();
                            encoded.reserve(entity.encoded_len());
                            entity.encode(&mut encoded).map_err(failure)?;
                            let identical = current
                                .get(key.stored())
                                .map_err(failure)?
                                .is_some_and(|old| old.value() == encoded.as_slice());
                            if !identical {
                                current
                                    .insert(key.stored(), encoded.as_slice())
                                    .map_err(failure)?;
                                applied.data_changed = true;
                            }
                        }
                    }
                }
            }
            if let Some(pending) = &mut pending {
                let started = Instant::now();
                pending.flush(&mut ranked, &mut index)?;
                applied.timings.history_indexes += started.elapsed();
            }
            day_hashes::invalidate(&tx, changed_days)?;
        }
        if let Some(cursor) = cursor {
            applied.updated_at = Some(checkpoint(&tx, cursor)?);
        }
        #[cfg(test)]
        let fault = self.2.swap(0, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        if fault == 1 {
            return Err(ApplyError {
                status: Status::unavailable("test uncertain commit"),
                commit_attempted: true,
            });
        }
        applied.timings.write = writing.elapsed();
        let committing = Instant::now();
        tx.commit().map_err(|error| ApplyError {
            status: failure(error),
            commit_attempted: true,
        })?;
        applied.timings.commit = committing.elapsed();
        #[cfg(test)]
        if fault == 2 {
            return Err(ApplyError {
                status: Status::unavailable("test uncertain commit"),
                commit_attempted: true,
            });
        }
        Ok(applied)
    }
    #[cfg(test)]
    pub(crate) fn hold_write_for_test(&self) -> WriteTransaction {
        self.0.begin_write().unwrap()
    }
    pub(crate) fn finish(&self, cursor: &str) -> Result<WriteTimings, Status> {
        let waiting = Instant::now();
        let tx = self.begin_write()?;
        let wait = waiting.elapsed();
        let started = Instant::now();
        checkpoint(&tx, cursor)?;
        let write = started.elapsed();
        let committing = Instant::now();
        tx.commit().map_err(failure)?;
        Ok(WriteTimings {
            wait,
            write,
            commit: committing.elapsed(),
            ..Default::default()
        })
    }
}
fn history_position((time, venue, id): TimeKey<'_>) -> Position {
    Position {
        executed_at_ms: time,
        venue_id: venue.into(),
        order_id: id.into(),
    }
}

pub(super) fn history_bounds<K>(
    sort: Sort,
    after: Option<K>,
    end: Option<K>,
    first: K,
    last: K,
) -> (Bound<K>, Bound<K>) {
    if sort.descending() {
        (
            Included(end.unwrap_or(first)),
            after.map_or(Included(last), Excluded),
        )
    } else {
        (
            after.map_or(Included(first), Excluded),
            Included(end.unwrap_or(last)),
        )
    }
}

fn contains_execution(
    identities: &impl ReadableTable<(&'static str, &'static str), i64>,
    executions: &impl ReadableTable<TimeKey<'static>, &'static [u8]>,
    order: &w::Order,
    venue: &str,
    id: &str,
) -> Result<bool, Status> {
    let Some(time) = identities.get((venue, id)).map_err(failure)? else {
        return Ok(false);
    };
    let payload = executions
        .get((time.value(), venue, id))
        .map_err(failure)?
        .ok_or_else(|| Status::data_loss("missing indexed execution"))?;
    let mut existing = w::Order::decode(payload.value()).map_err(failure)?;
    existing.observed_at_ms = order.observed_at_ms;
    if existing != *order {
        return Err(Status::data_loss("executed identity changed contents"));
    }
    Ok(true)
}
fn checkpoint(tx: &WriteTransaction, cursor: &str) -> Result<i64, Status> {
    if cursor.is_empty() {
        return Err(Status::data_loss("empty durable checkpoint"));
    }
    let mut meta = tx.open_table(META).map_err(failure)?;
    meta.insert("cursor", cursor.as_bytes()).map_err(failure)?;
    let updated_at = crate::now();
    meta.insert("updated_at", updated_at.to_string().as_bytes())
        .map_err(failure)?;
    Ok(updated_at)
}
pub(super) const HISTORY_SORTS: [Sort; 3] = [Sort::PriceAsc, Sort::TimeAsc, Sort::NumberAsc];
const DURABLE_HISTORY_RANKS: [Sort; 2] = [Sort::PriceAsc, Sort::NumberAsc];
type OwnedRank<'a> = (Sort, &'a str, &'a str, ExecutionRank, TimeKey<'a>);
type OwnedFilter<'a> = (u8, Vec<u8>, Vec<u8>, TimeKey<'a>);
#[derive(Default)]
struct HistoryIndexes<'a> {
    ranks: Vec<OwnedRank<'a>>,
    filters: Vec<OwnedFilter<'a>>,
    bytes: usize,
}
impl<'a> HistoryIndexes<'a> {
    fn add(&mut self, order: &'a w::Order) -> Result<(), Status> {
        let book = order
            .book
            .as_ref()
            .ok_or_else(|| Status::data_loss("missing book"))?;
        let time = order
            .executed_at_ms
            .ok_or_else(|| Status::data_loss("missing execution time"))?;
        let key = (time, book.venue_id.as_str(), order.id.as_str());
        for sort in DURABLE_HISTORY_RANKS {
            let rank = ExecutionRank::new(sort, sort.rank(order, true)?);
            self.bytes += std::mem::size_of::<OwnedRank<'a>>();
            self.ranks.push((
                sort,
                book.item_type_id.as_str(),
                book.currency_id.as_str(),
                rank,
                key,
            ));
        }
        execution_terms(order, &mut |IndexTerm { kind, path, value }| {
            self.bytes += std::mem::size_of::<OwnedFilter<'a>>() + path.len() + value.len();
            self.filters.push((kind as u8, path, value, key));
        })?;
        Ok(())
    }
    fn flush(
        &mut self,
        ranked: &mut redb::Table<'_, RankedExecution<'static>, ()>,
        index: &mut redb::Table<'_, IndexKey<'static>, ()>,
    ) -> Result<(), Status> {
        // Staging is private: reorder derived writes within the same transaction,
        // while payload/identity validation remains in original delivery order.
        self.ranks.sort_unstable_by(|a, b| {
            (a.0.criterion(), a.1, a.2, &a.3, a.4).cmp(&(b.0.criterion(), b.1, b.2, &b.3, b.4))
        });
        self.filters.sort_unstable();
        self.filters.dedup();
        for (sort, item_type, currency, rank, key) in self.ranks.drain(..) {
            ranked
                .insert(
                    (sort.criterion(), item_type, currency, rank.as_bytes(), key),
                    (),
                )
                .map_err(failure)?;
        }
        for (kind, path, value, key) in self.filters.drain(..) {
            index
                .insert((kind, path.as_slice(), value.as_slice(), key), ())
                .map_err(failure)?;
        }
        self.bytes = 0;
        Ok(())
    }
}
fn insert_ranks(
    table: &mut redb::Table<'_, RankedExecution<'static>, ()>,
    order: &w::Order,
) -> Result<(), Status> {
    let book = order
        .book
        .as_ref()
        .ok_or_else(|| Status::data_loss("missing book"))?;
    let time = order
        .executed_at_ms
        .ok_or_else(|| Status::data_loss("missing execution time"))?;
    for sort in DURABLE_HISTORY_RANKS {
        let rank = ExecutionRank::new(sort, sort.rank(order, true)?);
        table
            .insert(
                (
                    sort.criterion(),
                    book.item_type_id.as_str(),
                    book.currency_id.as_str(),
                    rank.as_bytes(),
                    (time, book.venue_id.as_str(), order.id.as_str()),
                ),
                (),
            )
            .map_err(failure)?;
    }
    Ok(())
}
pub fn leaves(
    path: &mut Vec<String>,
    value: &w::AttributeValue,
    out: &mut BTreeSet<Leaf>,
) -> Result<(), Status> {
    use w::attribute_value::Value as V;
    match value
        .value
        .as_ref()
        .ok_or_else(|| Status::data_loss("empty attribute"))?
    {
        V::List(values) => {
            for value in &values.values {
                leaves(path, value, out)?;
            }
        }
        V::Object(fields) => {
            for (key, value) in &fields.fields {
                path.push(key.clone());
                leaves(path, value, out)?;
                path.pop();
            }
        }
        _ => {
            let mut value = value.clone();
            if let Some(V::Decimal(v)) = &mut value.value {
                *v = state::decimal(v)?.to_string();
            }
            out.insert(Leaf {
                path: serde_json::to_vec(path).map_err(failure)?,
                value: value.encode_to_vec(),
            });
        }
    }
    Ok(())
}
fn execution_indexes(order: &w::Order) -> Result<BTreeSet<IndexTerm>, Status> {
    let mut rows = BTreeSet::new();
    execution_terms(order, &mut |term| {
        rows.insert(term);
    })?;
    Ok(rows)
}
fn execution_terms(order: &w::Order, emit: &mut impl FnMut(IndexTerm)) -> Result<(), Status> {
    let book = order
        .book
        .as_ref()
        .ok_or_else(|| Status::data_loss("missing book"))?;
    for term in [
        IndexTerm {
            kind: IndexKind::Venue,
            path: vec![],
            value: book.venue_id.as_bytes().to_vec(),
        },
        IndexTerm {
            kind: IndexKind::ItemType,
            path: vec![],
            value: book.item_type_id.as_bytes().to_vec(),
        },
        IndexTerm {
            kind: IndexKind::Book,
            path: book.item_type_id.as_bytes().to_vec(),
            value: book.currency_id.as_bytes().to_vec(),
        },
    ] {
        emit(term);
    }
    fn visit<'a>(
        path: &mut Vec<&'a str>,
        value: &'a w::AttributeValue,
        emit: &mut impl FnMut(IndexTerm),
    ) -> Result<(), Status> {
        use w::attribute_value::Value as V;
        match value
            .value
            .as_ref()
            .ok_or_else(|| Status::data_loss("empty attribute"))?
        {
            V::List(values) => {
                for value in &values.values {
                    visit(path, value, emit)?;
                }
            }
            V::Object(fields) => {
                for (key, value) in &fields.fields {
                    path.push(key);
                    visit(path, value, emit)?;
                    path.pop();
                }
            }
            scalar => {
                let normalized;
                let value = if let V::Decimal(decimal) = scalar {
                    normalized = w::AttributeValue {
                        value: Some(V::Decimal(state::decimal(decimal)?.to_string())),
                    };
                    &normalized
                } else {
                    value
                };
                emit(IndexTerm {
                    kind: IndexKind::Attribute,
                    path: serde_json::to_vec(path).map_err(failure)?,
                    value: value.encode_to_vec(),
                });
            }
        }
        Ok(())
    }
    let mut path = Vec::new();
    for (id, predicate) in &order.attributes {
        if let Some(w::attribute_predicate::Predicate::Eq(value)) = &predicate.predicate {
            path.clear();
            path.push(id.as_str());
            visit(&mut path, value, emit)?;
        }
    }
    Ok(())
}

impl Snapshot {
    pub fn checkpoint(&self) -> Result<Checkpoint, Status> {
        let meta = self.read.open_table(META).map_err(failure)?;
        let cursor = String::from_utf8(value(&meta, "cursor")?).map_err(failure)?;
        let raw = meta.get("updated_at").map_err(failure)?;
        let updated_at = match raw {
            Some(raw) if !raw.value().is_empty() => Some(
                std::str::from_utf8(raw.value())
                    .map_err(failure)?
                    .parse()
                    .map_err(failure)?,
            ),
            _ => None,
        };
        Ok(Checkpoint { cursor, updated_at })
    }
    pub fn ranked_history(
        &self,
        filter: &Filter,
        after: Option<(String, Position)>,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
    ) -> Result<RankedHistoryPage, Status> {
        self.ranked_history_between(filter, after, None, limit, include)
    }
    pub fn execution(&self, position: &Position) -> Result<Option<w::Entity>, Status> {
        let table = self.read.open_table(EXECUTIONS).map_err(failure)?;
        Ok(self.order_from(&table, position)?.map(|order| w::Entity {
            entity: Some(w::entity::Entity::Order(order)),
        }))
    }
    fn order_from(
        &self,
        table: &impl ReadableTable<TimeKey<'static>, &'static [u8]>,
        position: &Position,
    ) -> Result<Option<w::Order>, Status> {
        if let Some(order) = self.pending.order(position) {
            return Ok(Some(order.as_ref().clone()));
        }
        table
            .get(position.stored())
            .map_err(failure)?
            .map(|raw| {
                let order = w::Order::decode(raw.value()).map_err(failure)?;
                Ok(order)
            })
            .transpose()
    }
    /// Scan an indexed, closed upper boundary in the requested ordering direction.
    pub fn ranked_history_between(
        &self,
        filter: &Filter,
        after: Option<(String, Position)>,
        end: Option<(String, Position)>,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
    ) -> Result<RankedHistoryPage, Status> {
        let mut scanned = 0;
        self.ranked_history_scoped(filter, after, end, limit, include, &mut scanned)
    }
    fn ranked_history_scoped(
        &self,
        filter: &Filter,
        after: Option<(String, Position)>,
        end: Option<(String, Position)>,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
        scanned: &mut usize,
    ) -> Result<RankedHistoryPage, Status> {
        if filter
            .scope
            .as_ref()
            .is_some_and(|s| s.item_type_id.is_none())
        {
            return self.ranked_history_collections(filter, after, end, limit, include, scanned);
        }
        let scope = filter
            .scope
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing ranked scope"))?;
        let item = scope
            .item_type_id
            .as_deref()
            .ok_or_else(|| Status::invalid_argument("missing item"))?;
        let currency = scope
            .currency_id
            .as_deref()
            .ok_or_else(|| Status::invalid_argument("missing currency"))?;
        let executions = self.read.open_table(EXECUTIONS).map_err(failure)?;
        let sort = filter.sort;
        let after_rank = after
            .as_ref()
            .map(|(value, _)| state::decimal(value))
            .transpose()?;
        let end_rank = end
            .as_ref()
            .map(|(value, _)| state::decimal(value))
            .transpose()?;
        let start_position = (i64::MIN, "", "");
        let end_position = (i64::MAX, "\u{10ffff}", "\u{10ffff}");
        let rows: Box<dyn Iterator<Item = Result<_, Status>>> = if sort.is_time() {
            // The existing book filter index is already ordered by execution time.
            let table = self.read.open_table(INDEX).map_err(failure)?;
            let key = |position| {
                (
                    IndexKind::Book as u8,
                    item.as_bytes(),
                    currency.as_bytes(),
                    position,
                )
            };
            let bounds = history_bounds(
                sort,
                after.as_ref().map(|(_, position)| key(position.stored())),
                end.as_ref().map(|(_, position)| key(position.stored())),
                key(start_position),
                key(end_position),
            );
            let range = table.range(bounds).map_err(failure)?;
            let rows = range.map(|row| {
                let (key, _) = row.map_err(failure)?;
                Ok((ExecutionRank::MIN, history_position(key.value().3)))
            });
            if sort.descending() {
                Box::new(rows.rev())
            } else {
                Box::new(rows)
            }
        } else {
            let table = self.read.open_table(SORTED).map_err(failure)?;
            let key = |rank, position| (sort.criterion(), item, currency, rank, position);
            let after_key = after_rank.map(|rank| ExecutionRank::new(sort, rank));
            let end_key = end_rank.map(|rank| ExecutionRank::new(sort, rank));
            let bounds = history_bounds(
                sort,
                after_key
                    .as_ref()
                    .zip(after.as_ref())
                    .map(|(rank, (_, position))| key(rank.as_bytes(), position.stored())),
                end_key
                    .as_ref()
                    .zip(end.as_ref())
                    .map(|(rank, (_, position))| key(rank.as_bytes(), position.stored())),
                key(ExecutionRank::MIN.as_bytes(), start_position),
                key(ExecutionRank::MAX.as_bytes(), end_position),
            );
            let range = table.range(bounds).map_err(failure)?;
            let rows = range.map(|row| {
                let (key, _) = row.map_err(failure)?;
                let (_, _, _, rank, position) = key.value();
                Ok((ExecutionRank::from_bytes(rank)?, history_position(position)))
            });
            if sort.descending() {
                Box::new(rows.rev())
            } else {
                Box::new(rows)
            }
        };
        let pending = self.pending.ranked(filter, after.as_ref(), end.as_ref())?;
        let mut rows = super::pending_history::merge(rows, pending, filter.sort.descending());
        let mut data = Vec::new();
        let mut bytes = 0;
        let mut position = after_rank.zip(after.map(|(_, position)| position));
        loop {
            let Some(row) = rows.next() else {
                return Ok((data, None));
            };
            if *scanned >= crate::READ_LIMITS.max_scan_candidates {
                break;
            }
            *scanned += 1;
            let (_, row) = row?;
            let order = self
                .order_from(&executions, &row)?
                .ok_or_else(|| failure("missing indexed execution"))?;
            let rank = sort.rank(&order, true)?;
            let matches = filter.matches_order(&order)?;
            let entity = w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            };
            if matches && include(&entity)? {
                if data.len() == limit {
                    break;
                }
                let size = entity.encoded_len() + 8;
                if bytes + size > crate::READ_LIMITS.max_read_bytes {
                    if data.is_empty() {
                        return Err(Status::resource_exhausted("order exceeds page budget"));
                    }
                    break;
                }
                bytes += size;
                data.push(entity);
            }
            position = Some((rank, row));
        }
        Ok((
            data,
            position.map(|(rank, position)| (rank.to_string(), position)),
        ))
    }
    /// Merge one bounded head per collection; do not allocate a full page for every book.
    fn ranked_history_collections(
        &self,
        filter: &Filter,
        after: Option<(String, Position)>,
        end: Option<(String, Position)>,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
        scanned: &mut usize,
    ) -> Result<RankedHistoryPage, Status> {
        use std::collections::BTreeMap;
        let scope = filter.scope.as_ref().unwrap();
        let collections = scope
            .collection_attributes
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing collection scopes"))?;
        let mut heads = BTreeMap::new();
        let mut retained = 0usize;
        for (id, attributes) in collections.iter() {
            let mut scoped = filter.clone();
            let target = scoped.scope.as_mut().unwrap();
            target.item_type_id = Some(id.clone());
            target.attributes = attributes.clone();
            target.collection_attributes = None;
            let (mut rows, next) = self.ranked_history_scoped(
                &scoped,
                after.clone(),
                end.clone(),
                1,
                include,
                scanned,
            )?;
            if let Some(entity) = rows.pop() {
                retained += entity.encoded_len() + 8;
                if retained > crate::READ_LIMITS.max_read_bytes {
                    return Err(Status::resource_exhausted(
                        "history merge exceeds byte budget",
                    ));
                }
                let order = state::order(&entity).ok_or_else(|| failure("expected execution"))?;
                let point = Position {
                    executed_at_ms: order
                        .executed_at_ms
                        .ok_or_else(|| failure("missing execution time"))?,
                    venue_id: order
                        .book
                        .as_ref()
                        .ok_or_else(|| failure("missing book"))?
                        .venue_id
                        .clone(),
                    order_id: order.id.clone(),
                };
                heads.insert((filter.sort.rank(order, true)?, point), (entity, scoped));
            } else if next.is_some() {
                return Err(Status::resource_exhausted(
                    "history merge exceeds scan budget",
                ));
            }
        }
        let mut rows = Vec::new();
        let mut bytes = 0;
        while let Some(((rank, point), (entity, scoped))) = if filter.sort.descending() {
            heads.pop_last()
        } else {
            heads.pop_first()
        } {
            let size = entity.encoded_len() + 8;
            if rows.len() >= limit || bytes + size > crate::READ_LIMITS.max_read_bytes {
                // A continuation is only safe after an emitted global ordering position.
                return Err(Status::resource_exhausted(
                    "history merge exceeds page budget",
                ));
            }
            bytes += size;
            retained -= size;
            rows.push(entity);
            let cursor = Some((rank.to_string(), point.clone()));
            let (mut next, continuation) = self.ranked_history_scoped(
                &scoped,
                cursor.clone(),
                end.clone(),
                1,
                include,
                scanned,
            )?;
            if let Some(entity) = next.pop() {
                retained += entity.encoded_len() + 8;
                if retained + bytes > crate::READ_LIMITS.max_read_bytes {
                    return Err(Status::resource_exhausted(
                        "history merge exceeds byte budget",
                    ));
                }
                let order = state::order(&entity).unwrap();
                let point = Position {
                    executed_at_ms: order.executed_at_ms.unwrap(),
                    venue_id: order.book.as_ref().unwrap().venue_id.clone(),
                    order_id: order.id.clone(),
                };
                heads.insert((filter.sort.rank(order, true)?, point), (entity, scoped));
            } else if continuation.is_some() {
                return Err(Status::resource_exhausted(
                    "history merge exceeds scan budget",
                ));
            }
            if rows.len() == limit {
                return Ok((
                    rows,
                    (!heads.is_empty()).then_some((rank.to_string(), point)),
                ));
            }
        }
        Ok((rows, None))
    }
    /// Scan a necessary index in chronological order, checking the full predicate afterwards.
    pub fn history(
        &self,
        filter: &Filter,
        after: Option<&Position>,
        limit: usize,
        include: &dyn Fn(&w::Entity) -> Result<bool, Status>,
    ) -> Result<(Vec<w::Entity>, Option<Position>), Status> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let from = filter
            .period
            .as_ref()
            .and_then(|p| p.from_ms)
            .unwrap_or(i64::MIN);
        let until = filter.period.as_ref().and_then(|p| p.until_ms);
        let start = after
            .filter(|p| p.executed_at_ms >= from)
            .map_or(Included((from, "", "")), |p| Excluded(p.stored()));
        if until
            .is_some_and(|until| from >= until || after.is_some_and(|p| p.executed_at_ms >= until))
        {
            return Ok((Vec::new(), None));
        }
        let end = until.map_or(Unbounded, |time| Excluded((time, "", "")));
        let executions = self.read.open_table(EXECUTIONS).map_err(failure)?;
        let index = self.read.open_table(INDEX).map_err(failure)?;
        let candidate = filter.index()?;
        let rows: Box<dyn Iterator<Item = Result<Position, Status>> + '_> =
            if let Some(IndexTerm { kind, path, value }) = &candidate {
                let lo = match start {
                    Included(t) => Included((*kind as u8, path.as_slice(), value.as_slice(), t)),
                    Excluded(t) => Excluded((*kind as u8, path.as_slice(), value.as_slice(), t)),
                    Unbounded => unreachable!(),
                };
                let hi = until.map_or(
                    Included((
                        *kind as u8,
                        path.as_slice(),
                        value.as_slice(),
                        (i64::MAX, "\u{10ffff}", "\u{10ffff}"),
                    )),
                    |time| {
                        Excluded((
                            *kind as u8,
                            path.as_slice(),
                            value.as_slice(),
                            (time, "", ""),
                        ))
                    },
                );
                Box::new(index.range((lo, hi)).map_err(failure)?.map(|row| {
                    let (key, _) = row.map_err(failure)?;
                    let (_, _, _, (t, v, id)) = key.value();
                    Ok(Position {
                        executed_at_ms: t,
                        venue_id: v.into(),
                        order_id: id.into(),
                    })
                }))
            } else {
                Box::new(executions.range((start, end)).map_err(failure)?.map(|row| {
                    let (key, _) = row.map_err(failure)?;
                    let (t, v, id) = key.value();
                    Ok(Position {
                        executed_at_ms: t,
                        venue_id: v.into(),
                        order_id: id.into(),
                    })
                }))
            };
        let pending = self.pending.chronological(after, from, until);
        let rows = super::pending_history::merge(rows, pending, false);
        let mut data = Vec::new();
        let mut position = after.cloned();
        let mut bytes = 0;
        for (count, row) in rows.enumerate() {
            let row = row?;
            if count == crate::READ_LIMITS.max_scan_candidates {
                return Ok((data, position));
            }
            let order = self
                .order_from(&executions, &row)?
                .ok_or_else(|| failure("index points to missing execution"))?;
            let matches = filter.matches_order(&order)?;
            let entity = w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            };
            if matches && include(&entity)? {
                if data.len() == limit {
                    return Ok((data, position));
                }
                let size = entity.encoded_len() + 8;
                if bytes + size > crate::READ_LIMITS.max_read_bytes {
                    if data.is_empty() {
                        return Err(Status::resource_exhausted("order exceeds page budget"));
                    }
                    return Ok((data, position));
                }
                bytes += size;
                data.push(entity);
            }
            position = Some(row);
        }
        Ok((data, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_staging_indexes_match_incremental_indexes_including_duplicate_executions() {
        let mut rows = crate::benchmarks::fixture(1000);
        for (i, row) in rows.iter_mut().enumerate() {
            if let Some(w::change::Change::Upsert(w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            })) = &mut row.change
                && i % 2 == 0
            {
                order.mode = w::OrderMode::Executed as i32;
                order.executed_at_ms = Some(i as i64 + 1);
            }
        }
        let duplicate = rows.iter().find(|row| matches!(&row.change, Some(w::change::Change::Upsert(w::Entity { entity: Some(w::entity::Entity::Order(order)) })) if order.mode == w::OrderMode::Executed as i32)).unwrap().clone();
        rows.push(duplicate);
        let mut expected = None;
        for bulk in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(&directory.path().join("replica.redb"), "test").unwrap();
            store.apply_with_index_order(&rows, None, bulk).unwrap();
            let snapshot = store.snapshot().unwrap();
            let filters = snapshot
                .read
                .open_table(INDEX)
                .unwrap()
                .iter()
                .unwrap()
                .map(|row| {
                    let (key, _) = row.unwrap();
                    let (kind, path, value, (time, venue, id)) = key.value();
                    (
                        kind,
                        path.to_vec(),
                        value.to_vec(),
                        time,
                        venue.to_owned(),
                        id.to_owned(),
                    )
                })
                .collect::<Vec<_>>();
            let ranks = snapshot
                .read
                .open_table(SORTED)
                .unwrap()
                .iter()
                .unwrap()
                .map(|row| {
                    let (key, _) = row.unwrap();
                    let (kind, item, currency, value, (time, venue, id)) = key.value();
                    (
                        kind,
                        item.to_owned(),
                        currency.to_owned(),
                        value.to_vec(),
                        time,
                        venue.to_owned(),
                        id.to_owned(),
                    )
                })
                .collect::<Vec<_>>();
            let result = (filters, ranks);
            if let Some(expected) = &expected {
                assert_eq!(&result, expected);
            } else {
                expected = Some(result);
            }
        }
    }

    #[test]
    fn direct_execution_terms_preserve_nested_paths_decimal_normalization_and_set_semantics() {
        use w::attribute_value::Value as V;
        let decimal = |s: &str| w::AttributeValue {
            value: Some(V::Decimal(s.into())),
        };
        let value = w::AttributeValue {
            value: Some(V::Object(w::AttributeObject {
                fields: [(
                    "nested".into(),
                    w::AttributeValue {
                        value: Some(V::List(w::AttributeValues {
                            values: vec![decimal("1.0"), decimal("1.00"), decimal("2.5")],
                        })),
                    },
                )]
                .into(),
            })),
        };
        let mut order = crate::test_support::order("nested", "1", Some(1));
        order.attributes.clear();
        order.attributes.insert(
            "trait".into(),
            w::AttributePredicate {
                predicate: Some(w::attribute_predicate::Predicate::Eq(value.clone())),
            },
        );
        let mut expected = BTreeSet::new();
        leaves(&mut vec!["trait".into()], &value, &mut expected).unwrap();
        let actual = execution_indexes(&order)
            .unwrap()
            .into_iter()
            .filter(|term| term.kind == IndexKind::Attribute)
            .map(|term| Leaf {
                path: term.path,
                value: term.value,
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
    }
    #[cfg(feature = "profile-allocations")]
    #[test]
    #[ignore = "manual scalar index allocation regression; use --test-threads=1"]
    fn execution_index_scalar_allocation_regression() {
        let mut order = crate::test_support::order("large-index", "1", Some(1));
        order.attributes.insert(
            "large".into(),
            w::AttributePredicate {
                predicate: Some(w::attribute_predicate::Predicate::Eq(w::AttributeValue {
                    value: Some(w::attribute_value::Value::Text("x".repeat(2 * 1024 * 1024))),
                })),
            },
        );
        let region = stats_alloc::Region::new(&stats_alloc::INSTRUMENTED_SYSTEM);
        let terms = execution_indexes(&order).unwrap();
        let stats = region.change();
        assert!(
            stats.bytes_allocated < 3 * 1024 * 1024,
            "large scalar must be encoded without cloning its payload: {stats:?}"
        );
        assert!(!terms.is_empty());
        println!("2 MiB execution index scalar: {stats:?}");
    }
    #[test]
    #[ignore = "manual sorted history indexing benchmark; use --test-threads=1"]
    fn history_index_batching_benchmark() {
        let mut rows = crate::benchmarks::fixture(120_000);
        for (i, row) in rows.iter_mut().enumerate() {
            if let Some(w::change::Change::Upsert(w::Entity {
                entity: Some(w::entity::Entity::Order(order)),
            })) = &mut row.change
            {
                order.mode = w::OrderMode::Executed as i32;
                order.executed_at_ms = Some(i as i64 + 1);
                for (name, options) in [("tg.backdrop", 64), ("tg.pattern", 128)] {
                    order.attributes.insert(
                        name.into(),
                        w::AttributePredicate {
                            predicate: Some(w::attribute_predicate::Predicate::Eq(
                                w::AttributeValue {
                                    value: Some(w::attribute_value::Value::OptionId(format!(
                                        "option{}",
                                        i % options
                                    ))),
                                },
                            )),
                        },
                    );
                }
            }
        }
        let mut expected = None;
        for mode in ["incremental", "sorted_batch"] {
            let mut samples = Vec::new();
            for _ in 0..3 {
                let directory = tempfile::tempdir().unwrap();
                let store =
                    Store::open(&directory.path().join("history.redb"), "benchmark").unwrap();
                let started = Instant::now();
                let mut indexes = Duration::ZERO;
                let mut payload = Duration::ZERO;
                for batch in rows.chunks(4000) {
                    let applied = store
                        .apply_with_index_order(batch, None, mode == "sorted_batch")
                        .unwrap();
                    indexes += applied.timings.history_indexes;
                    payload += applied.timings.history_payload;
                }
                store.finish("benchmark").unwrap();
                samples.push(started.elapsed());
                let snapshot = store.snapshot().unwrap();
                let counts = (
                    snapshot.read.open_table(EXECUTIONS).unwrap().len().unwrap(),
                    snapshot.read.open_table(INDEX).unwrap().len().unwrap(),
                    snapshot.read.open_table(SORTED).unwrap().len().unwrap(),
                );
                assert_eq!(counts.0, 120_000);
                assert_eq!(counts.2, 240_000);
                assert_eq!(*expected.get_or_insert(counts), counts);
                println!(
                    "history mode={mode}; indexes={indexes:?}; payload={payload:?}; counts={counts:?}"
                );
            }
            samples.sort();
            println!(
                "history mode={mode}; 120,000 executions; median={:?}; samples={samples:?}",
                samples[1]
            );
        }
    }

    #[test]
    fn legacy_database_tuple_keys_remain_readable_and_writable() {
        let directory = tempfile::tempdir().unwrap();
        let book = w::BookKey {
            venue_id: "venue".into(),
            item_type_id: "gift".into(),
            currency_id: "GRAM".into(),
        };
        let active = w::Order {
            id: "active".into(),
            book: Some(book.clone()),
            mode: 1,
            price: "1.25".into(),
            quantity: "1".into(),
            ..Default::default()
        };
        let executed = w::Order {
            id: "old".into(),
            mode: 3,
            executed_at_ms: Some(10),
            ..active.clone()
        };
        // Write the old persisted representation directly, independently of typed key conversion.
        {
            let database = Database::create(directory.path().join("replica.redb")).unwrap();
            let tx = database.begin_write().unwrap();
            {
                let mut meta = tx.open_table(META).unwrap();
                meta.insert("source", b"legacy-source".as_slice()).unwrap();
                meta.insert("cursor", b"legacy-checkpoint".as_slice())
                    .unwrap();
                let mut current = tx.open_table(CURRENT).unwrap();
                for (kind, id, venue, entity) in [
                    (
                        1,
                        "venue",
                        "",
                        w::entity::Entity::Venue(w::Venue {
                            id: "venue".into(),
                            name: "Venue".into(),
                        }),
                    ),
                    (
                        2,
                        "GRAM",
                        "",
                        w::entity::Entity::Currency(w::Currency {
                            id: "GRAM".into(),
                            name: "Gram".into(),
                            decimals: 9,
                        }),
                    ),
                    (
                        3,
                        "gift",
                        "",
                        w::entity::Entity::ItemType(w::ItemType {
                            id: "gift".into(),
                            name: "Gift".into(),
                            quantity_step: "1".into(),
                            ..Default::default()
                        }),
                    ),
                    (
                        7,
                        "active",
                        "venue",
                        w::entity::Entity::Order(active.clone()),
                    ),
                ] {
                    current
                        .insert(
                            (kind, venue, id),
                            w::Entity {
                                entity: Some(entity),
                            }
                            .encode_to_vec()
                            .as_slice(),
                        )
                        .unwrap();
                }
                tx.open_table(EXECUTIONS)
                    .unwrap()
                    .insert((10, "venue", "old"), executed.encode_to_vec().as_slice())
                    .unwrap();
                tx.open_table(IDENTITIES)
                    .unwrap()
                    .insert(("venue", "old"), 10)
                    .unwrap();
                tx.open_table(INDEX)
                    .unwrap()
                    .insert(
                        (
                            2,
                            b"gift".as_slice(),
                            b"GRAM".as_slice(),
                            (10, "venue", "old"),
                        ),
                        (),
                    )
                    .unwrap();
                tx.open_table(schema::OBSOLETE_JOURNAL).unwrap();
            }
            tx.commit().unwrap();
        }
        let mut writer = crate::ReplicaWriter::open(directory.path(), "legacy-source").unwrap();
        let replica = writer.reader.clone();
        let query = |mode, sort| w::ReadRequest {
            selection: Some(w::Selection {
                source: Some(w::selection::Source::Scope(w::Scope {
                    item_type_id: Some("gift".into()),
                    currency_id: Some("GRAM".into()),
                    modes: vec![mode],
                    ..Default::default()
                })),
                ..Default::default()
            }),
            sort,
            ..Default::default()
        };
        assert_eq!(
            state::order(&replica.read(query(1, 1)).unwrap().page.entities[0])
                .unwrap()
                .id,
            "active"
        );
        assert_eq!(
            state::order(&replica.read(query(3, 0)).unwrap().page.entities[0])
                .unwrap()
                .id,
            "old"
        );
        for sort in [1, 2, 3, 4, 5, 6] {
            assert_eq!(
                state::order(
                    &replica
                        .read_with_options(
                            query(3, 0),
                            crate::ReadOptions {
                                sort: Some(crate::Sort::try_from(sort).unwrap()),
                                ..Default::default()
                            }
                        )
                        .unwrap()
                        .page
                        .entities[0]
                )
                .unwrap()
                .id,
                "old",
                "legacy history index backfill, sort {sort}"
            );
        }
        writer
            .apply(w::Batch {
                cursor: "typed-checkpoint".into(),
                changes: vec![w::Change {
                    change: Some(w::change::Change::Upsert(w::Entity {
                        entity: Some(w::entity::Entity::Order(w::Order {
                            mode: 3,
                            executed_at_ms: Some(20),
                            ..active
                        })),
                    })),
                }],
            })
            .unwrap();
        assert!(replica.read(query(1, 1)).unwrap().page.entities.is_empty());
        assert_eq!(replica.read(query(3, 0)).unwrap().page.entities.len(), 2);
    }
}

#[cfg(test)]
#[path = "startup_benchmark.rs"]
mod startup_benchmark;

#[cfg(test)]
#[path = "startup_tests.rs"]
mod startup_tests;
