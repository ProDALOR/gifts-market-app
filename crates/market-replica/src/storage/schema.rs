//! Validate clean opens and upgrade the replica's local format atomically.
use super::*;
use std::ops::Bound::Unbounded;

pub(super) const OLD_RANKS: TableDefinition<RankedExecution<'static>, ()> =
    TableDefinition::new("execution_ranks_v1");
pub(super) const OBSOLETE_JOURNAL: TableDefinition<u64, &[u8]> =
    TableDefinition::new("bootstrap_journal");
pub(super) const RANKS_READY: &str = "execution_ranks_v2";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Schema {
    Empty,
    Upgrade { copy_legacy_ranks: bool },
    Current,
}

pub(super) fn inspect(database: &Database, source: &str) -> Result<Schema, Status> {
    let read = database.begin_read().map_err(failure)?;
    let meta = match read.open_table(META) {
        Ok(meta) => meta,
        Err(TableError::TableDoesNotExist(_)) => {
            if read.list_tables().map_err(failure)?.next().is_some() {
                return Err(Status::data_loss(
                    "replica database is missing its service identity",
                ));
            }
            return Ok(Schema::Empty);
        }
        Err(error) => return Err(failure(error)),
    };
    let stored = meta.get("source").map_err(failure)?;
    let stored = stored
        .as_ref()
        .map(|value| value.value())
        .unwrap_or_default();
    if stored.is_empty() {
        return Err(Status::data_loss(
            "replica database is missing its service identity",
        ));
    }
    if stored != source.as_bytes() {
        return Err(Status::failed_precondition(
            "data directory belongs to another hub or service identity",
        ));
    }
    macro_rules! exists {
        ($table:expr) => {
            match read.open_table($table) {
                Ok(_) => true,
                Err(TableError::TableDoesNotExist(_)) => false,
                Err(error) => return Err(failure(error)),
            }
        };
    }
    for (present, name) in [
        (exists!(CURRENT), CURRENT.name()),
        (exists!(EXECUTIONS), EXECUTIONS.name()),
        (exists!(IDENTITIES), IDENTITIES.name()),
        (exists!(INDEX), INDEX.name()),
    ] {
        if !present {
            return Err(Status::data_loss(format!(
                "replica database is missing required table {name}"
            )));
        }
    }

    let has_legacy_ranks = exists!(OLD_RANKS);
    let ready = exists!(SORTED) && marked_ready(&meta, RANKS_READY)?;
    if ready && !has_legacy_ranks {
        return Ok(Schema::Current);
    }
    Ok(Schema::Upgrade {
        copy_legacy_ranks: has_legacy_ranks && marked_ready(&meta, OLD_RANKS.name())?,
    })
}

fn marked_ready(
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
    marker: &str,
) -> Result<bool, Status> {
    Ok(meta
        .get(marker)
        .map_err(failure)?
        .is_some_and(|row| row.value() == b"1"))
}

pub(super) fn upgrade(
    database: &Database,
    source: &str,
    schema: Schema,
    commits: CommitMode,
    check: &impl Fn() -> Result<(), Status>,
) -> Result<(), Status> {
    check()?;
    let started = Instant::now();
    let tx = commits.begin(database)?;
    let mut meta = tx.open_table(META).map_err(failure)?;
    tx.open_table(CURRENT).map_err(failure)?;
    tx.open_table(EXECUTIONS).map_err(failure)?;
    tx.open_table(IDENTITIES).map_err(failure)?;
    tx.open_table(INDEX).map_err(failure)?;
    if let Schema::Upgrade { copy_legacy_ranks } = schema {
        tracing::info!("upgrading replica storage");
        tx.delete_table(SORTED).map_err(failure)?;
        let mut ranked = tx.open_table(SORTED).map_err(failure)?;
        let executions = tx.open_table(EXECUTIONS).map_err(failure)?;
        let rows = executions.len().map_err(failure)?;
        let mut progress = Progress::new(started);
        if copy_legacy_ranks {
            let old = tx.open_table(OLD_RANKS).map_err(failure)?;
            if old.len().map_err(failure)? == rows.saturating_mul(HISTORY_SORTS.len() as u64) {
                let mut copied = 0;
                for sort in DURABLE_HISTORY_RANKS {
                    let first = |kind| (kind, "", "", b"".as_slice(), (i64::MIN, "", ""));
                    let kind = sort.criterion();
                    for row in old
                        .range((Included(first(kind)), Excluded(first(kind + 1))))
                        .map_err(failure)?
                    {
                        check()?;
                        let (key, _) = row.map_err(failure)?;
                        let (_, _, _, rank, _) = key.value();
                        ExecutionRank::from_bytes(rank)?;
                        ranked.insert(key.value(), ()).map_err(failure)?;
                        copied += 1;
                        progress.log("copying execution ranks", copied);
                    }
                }
                if copied as u64 != rows.saturating_mul(DURABLE_HISTORY_RANKS.len() as u64) {
                    return Err(Status::data_loss("incomplete legacy execution ranks"));
                }
            } else {
                rebuild_ranks(&executions, &mut ranked, check, &mut progress)?;
            }
        } else {
            rebuild_ranks(&executions, &mut ranked, check, &mut progress)?;
        }
        drop((ranked, executions));
        let migrated = migrate_current_executions(database, &tx, check, &mut progress)?;
        tx.delete_table(OLD_RANKS).map_err(failure)?;
        tx.delete_table(OBSOLETE_JOURNAL).map_err(failure)?;
        meta.remove(OLD_RANKS.name()).map_err(failure)?;
        tracing::info!(
            rows,
            legacy_execution_rows = migrated,
            "replica storage upgrade prepared"
        );
    } else {
        tx.open_table(SORTED).map_err(failure)?;
        meta.insert("source", source.as_bytes()).map_err(failure)?;
    }
    meta.insert(RANKS_READY, b"1".as_slice()).map_err(failure)?;
    drop(meta);
    check()?;
    tx.commit().map_err(failure)?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        "replica storage schema committed"
    );
    Ok(())
}

fn rebuild_ranks(
    executions: &redb::Table<'_, TimeKey<'static>, &'static [u8]>,
    ranks: &mut redb::Table<'_, RankedExecution<'static>, ()>,
    check: &impl Fn() -> Result<(), Status>,
    progress: &mut Progress,
) -> Result<(), Status> {
    for (index, row) in executions.iter().map_err(failure)?.enumerate() {
        check()?;
        let (stored, raw) = row.map_err(failure)?;
        let order = w::Order::decode(raw.value()).map_err(failure)?;
        if execution_key(&order)? != stored.value() {
            return Err(Status::data_loss(
                "stored execution identity does not match payload",
            ));
        }
        insert_ranks(ranks, &order)?;
        progress.log("rebuilding execution ranks", index + 1);
    }
    Ok(())
}

fn execution_key(order: &w::Order) -> Result<TimeKey<'_>, Status> {
    order
        .book
        .as_ref()
        .zip(order.executed_at_ms)
        .filter(|_| order.mode == w::OrderMode::Executed as i32)
        .map(|(book, time)| (time, book.venue_id.as_str(), order.id.as_str()))
        .ok_or_else(|| Status::data_loss("invalid stored execution"))
}

fn migrate_current_executions(
    database: &Database,
    tx: &WriteTransaction,
    check: &impl Fn() -> Result<(), Status>,
    progress: &mut Progress,
) -> Result<usize, Status> {
    let previous = database.begin_read().map_err(failure)?;
    let rows = previous.open_table(CURRENT).map_err(failure)?;
    let mut current = tx.open_table(CURRENT).map_err(failure)?;
    let mut history = repair::ExecutionTables::open(tx)?;
    let mut changed_days = BTreeSet::new();
    let mut migrated = 0;
    let lower = (crate::types::EntityKind::Order as i32, "", "");
    for (index, row) in rows
        .range((Included(lower), Unbounded))
        .map_err(failure)?
        .enumerate()
    {
        check()?;
        let (stored, raw) = row.map_err(failure)?;
        let entity = w::Entity::decode(raw.value()).map_err(failure)?;
        progress.log("checking legacy current orders", index + 1);
        let Some(order) = state::order(&entity) else {
            return Err(Status::data_loss(
                "current order key has a non-order payload",
            ));
        };
        if order.mode != w::OrderMode::Executed as i32 {
            continue;
        }
        if state::entity_key(&entity)?.stored() != stored.value() {
            return Err(Status::data_loss(
                "legacy execution identity does not match payload",
            ));
        }
        let (time, venue, id) = execution_key(order)?;
        if !history.contains(order, venue, id)? {
            history.insert((time, venue, id), &order.encode_to_vec())?;
            changed_days.insert(market_hub_protocol::sync_blocks::day(time));
        }
        current.remove(stored.value()).map_err(failure)?;
        migrated += 1;
    }
    day_hashes::invalidate(tx, changed_days)?;
    Ok(migrated)
}

struct Progress {
    started: Instant,
    logged: Instant,
}
impl Progress {
    fn new(started: Instant) -> Self {
        Self {
            started,
            logged: started,
        }
    }

    fn log(&mut self, stage: &'static str, rows: usize) {
        if rows.is_multiple_of(10_000) && self.logged.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                stage,
                rows,
                elapsed_ms = self.started.elapsed().as_millis(),
                "replica schema upgrade progress"
            );
            self.logged = Instant::now();
        }
    }
}
