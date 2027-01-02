use crate::{
    state::{self, State},
    types::{Key, OrderMode},
};
use market_hub_protocol::wire as w;
use prost::Message;
use redb::{
    Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition, TableError, WriteTransaction,
};
use std::time::{Duration, Instant};
use std::{collections::BTreeSet, path::Path, sync::Arc};
use tonic::Status;

#[cfg(test)]
mod recovery_benchmark;
mod repair;
mod restore;
mod schema;
mod sync_staging;
#[cfg(test)]
use restore::{RESTORE_SAMPLE_STRIDE, RestoreTimings};
use schema::Schema;

type Identity<'a> = (i32, &'a str, &'a str);
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
const CURRENT: TableDefinition<Identity<'static>, &[u8]> = TableDefinition::new("current");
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
}
#[derive(Clone, Copy, Default)]
pub(crate) struct WriteTimings {
    pub wait: Duration,
    pub write: Duration,
    pub commit: Duration,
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
            .map_err(|error| match &error {
                redb::DatabaseError::UpgradeRequired(_)
                | redb::DatabaseError::Storage(redb::StorageError::Corrupted(_)) => {
                    tracing::error!(%error, "replica database cannot be recovered in place");
                    Status::data_loss("invalid local replica database")
                }
                redb::DatabaseError::Storage(redb::StorageError::Io(io))
                    if io.kind() == std::io::ErrorKind::InvalidData =>
                {
                    tracing::error!(%error, "replica database has an invalid file format");
                    Status::data_loss("invalid local replica database")
                }
                _ => failure(error),
            })?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "replica database opened"
        );
        check()?;
        match schema::inspect(&database, source)? {
            Schema::Empty => schema::initialize(&database, source, commits, check)?,
            Schema::InterruptedRepair(id) => {
                repair::restore_savepoint(&database, commits, id)?;
                if schema::inspect(&database, source)? != Schema::Current {
                    return Err(Status::data_loss(
                        "replica repair did not restore a complete schema",
                    ));
                }
            }
            Schema::Current => {}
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

    pub(crate) fn is_empty_replica(&self) -> Result<bool, Status> {
        let snapshot = self.snapshot()?;
        Ok(snapshot.checkpoint()?.cursor.is_empty()
            && snapshot
                .read
                .open_table(CURRENT)
                .map_err(failure)?
                .is_empty()
                .map_err(failure)?)
    }
    pub fn snapshot(&self) -> Result<Snapshot, Status> {
        Ok(Snapshot {
            read: Arc::new(self.0.begin_read().map_err(failure)?),
            _store: self.clone(),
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
    ) -> Result<WriteTimings, ApplyError> {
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
        let mut changes = changes.into_iter().peekable();
        if changes.peek().is_some() {
            let mut current = tx.open_table(CURRENT).map_err(failure)?;
            let mut encoded = Vec::new();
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
                        current
                            .remove(Key::try_from(k)?.stored())
                            .map_err(failure)?;
                    }
                    w::change::Change::Upsert(entity) => {
                        let key = state::entity_key(entity)?;
                        if state::order(entity).is_some_and(|v| {
                            OrderMode::try_from(v.mode).ok() == Some(OrderMode::Executed)
                        }) {
                            current.remove(key.stored()).map_err(failure)?;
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
                            }
                        }
                    }
                }
            }
        }
        if let Some(cursor) = cursor {
            checkpoint(&tx, cursor)?;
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
        let write = writing.elapsed();
        let committing = Instant::now();
        tx.commit().map_err(|error| ApplyError {
            status: failure(error),
            commit_attempted: true,
        })?;
        let commit = committing.elapsed();
        #[cfg(test)]
        if fault == 2 {
            return Err(ApplyError {
                status: Status::unavailable("test uncertain commit"),
                commit_attempted: true,
            });
        }
        Ok(WriteTimings {
            wait,
            write,
            commit,
        })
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
        })
    }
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
}

#[cfg(test)]
#[path = "startup_benchmark.rs"]
mod startup_benchmark;

#[cfg(test)]
#[path = "startup_tests.rs"]
mod startup_tests;
