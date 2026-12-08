//! Validate the current local format and initialize empty replicas.
use super::*;

pub(super) const RANKS_READY: &str = "execution_ranks_v2";
const OLD_RANKS_TABLE: &str = "execution_ranks_v1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Schema {
    Empty,
    Current,
    InterruptedRepair(u64),
}

pub(super) fn inspect(database: &Database, source: &str) -> Result<Schema, Status> {
    let read = database.begin_read().map_err(failure)?;
    let meta = match read.open_table(META) {
        Ok(meta) => meta,
        Err(TableError::TableDoesNotExist(_)) => {
            if read.list_tables().map_err(failure)?.next().is_some()
                || read
                    .list_multimap_tables()
                    .map_err(failure)?
                    .next()
                    .is_some()
            {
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

    let current = meta
        .get(RANKS_READY)
        .map_err(failure)?
        .is_some_and(|row| row.value() == b"1");
    // An older binary may have added its own index and resumed writes while
    // leaving the current marker behind. Its current-format index can be stale.
    if !current
        || read
            .list_tables()
            .map_err(failure)?
            .any(|table| table.name() == OLD_RANKS_TABLE)
    {
        return Err(Status::failed_precondition(
            "unsupported replica storage format; move replica.redb aside and resync from the hub",
        ));
    }
    require_table(&read, CURRENT)?;
    require_table(&read, EXECUTIONS)?;
    require_table(&read, IDENTITIES)?;
    require_table(&read, INDEX)?;
    require_table(&read, SORTED)?;
    Ok(match repair::pending_savepoint(&meta)? {
        Some(id) => Schema::InterruptedRepair(id),
        None => Schema::Current,
    })
}

fn require_table<K: redb::Key + 'static, V: redb::Value + 'static>(
    read: &ReadTransaction,
    table: TableDefinition<K, V>,
) -> Result<(), Status> {
    match read.open_table(table) {
        Ok(_) => Ok(()),
        Err(TableError::TableDoesNotExist(name)) => Err(Status::data_loss(format!(
            "replica database is missing required table {name}",
        ))),
        Err(error) => Err(failure(error)),
    }
}

pub(super) fn initialize(
    database: &Database,
    source: &str,
    commits: CommitMode,
    check: &impl Fn() -> Result<(), Status>,
) -> Result<(), Status> {
    check()?;
    let started = Instant::now();
    let tx = commits.begin(database)?;
    {
        let mut meta = tx.open_table(META).map_err(failure)?;
        meta.insert("source", source.as_bytes()).map_err(failure)?;
        meta.insert(RANKS_READY, b"1".as_slice()).map_err(failure)?;
    }
    tx.open_table(CURRENT).map_err(failure)?;
    tx.open_table(EXECUTIONS).map_err(failure)?;
    tx.open_table(IDENTITIES).map_err(failure)?;
    tx.open_table(INDEX).map_err(failure)?;
    tx.open_table(SORTED).map_err(failure)?;
    check()?;
    tx.commit().map_err(failure)?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        "replica storage schema committed"
    );
    Ok(())
}
