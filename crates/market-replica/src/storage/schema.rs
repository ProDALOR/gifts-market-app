//! Validate the current local format and initialize empty replicas.
use super::*;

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

    read.open_table(CURRENT).map_err(|error| match error {
        TableError::TableDoesNotExist(name) => {
            Status::data_loss(format!("replica database is missing required table {name}"))
        }
        error => failure(error),
    })?;
    Ok(match repair::pending_savepoint(&meta)? {
        Some(id) => Schema::InterruptedRepair(id),
        None => Schema::Current,
    })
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
    }
    tx.open_table(CURRENT).map_err(failure)?;
    check()?;
    tx.commit().map_err(failure)?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        "replica storage schema committed"
    );
    Ok(())
}
