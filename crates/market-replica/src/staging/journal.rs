//! A temporary database with its own writer/cache; it never contends with snapshot tables.
use super::*;
use prost::Message;
use redb::{Database, Durability, ReadableDatabase, TableDefinition};
const RECORDS: TableDefinition<u64, &[u8]> = TableDefinition::new("deliveries");
pub(super) struct JournalStore {
    database: Option<Database>,
    path: PathBuf,
    #[cfg(test)]
    fail_commit: std::sync::atomic::AtomicU8,
}
impl JournalStore {
    pub fn open(target: &Path) -> Result<Self, Status> {
        let path = target.with_file_name(format!("building-journal-{}.redb", uuid::Uuid::new_v4()));
        let database = Database::builder()
            .set_cache_size(8 * 1024 * 1024)
            .create(&path)
            .map_err(storage::failure)?;
        let tx = database.begin_write().map_err(storage::failure)?;
        tx.open_table(RECORDS).map_err(storage::failure)?;
        tx.commit().map_err(storage::failure)?;
        Ok(Self {
            database: Some(database),
            path,
            #[cfg(test)]
            fail_commit: std::sync::atomic::AtomicU8::new(0),
        })
    }
    fn db(&self) -> &Database {
        self.database.as_ref().expect("open journal")
    }
    pub fn append(
        &self,
        start: u64,
        batches: &[w::Batch],
        buffer: &mut Vec<u8>,
    ) -> Result<usize, Status> {
        let mut tx = self.db().begin_write().map_err(storage::failure)?;
        tx.set_durability(Durability::None)
            .map_err(storage::failure)?;
        let mut bytes = 0;
        {
            let mut table = tx.open_table(RECORDS).map_err(storage::failure)?;
            for (offset, batch) in batches.iter().enumerate() {
                buffer.clear();
                buffer.reserve(batch.encoded_len());
                batch.encode(&mut *buffer).map_err(storage::failure)?;
                bytes += buffer.len();
                table
                    .insert(start + offset as u64, buffer.as_slice())
                    .map_err(storage::failure)?;
            }
        }
        #[cfg(test)]
        let fault = self.fail_commit.swap(0, Ordering::SeqCst);
        #[cfg(test)]
        if fault == 1 {
            return Err(Status::unavailable("injected journal commit failure"));
        }
        tx.commit().map_err(storage::failure)?;
        #[cfg(test)]
        if fault == 2 {
            return Err(Status::unavailable("injected uncertain journal commit"));
        }
        Ok(bytes)
    }
    pub fn discard(&self, from: u64, until: u64) -> Result<u64, Status> {
        let mut tx = self.db().begin_write().map_err(storage::failure)?;
        tx.set_durability(Durability::None)
            .map_err(storage::failure)?;
        let mut bytes = 0;
        {
            let mut table = tx.open_table(RECORDS).map_err(storage::failure)?;
            for row in table
                .extract_from_if(from..until, |_, _| true)
                .map_err(storage::failure)?
            {
                let (_, payload) = row.map_err(storage::failure)?;
                bytes += payload.value().len() as u64;
            }
        }
        tx.commit().map_err(storage::failure)?;
        Ok(bytes)
    }
    pub fn range(
        &self,
        position: u64,
        max_batches: usize,
        max_bytes: usize,
    ) -> Result<Vec<w::Batch>, Status> {
        if max_batches == 0 {
            return Ok(Vec::new());
        }
        let tx = self.db().begin_read().map_err(storage::failure)?;
        let table = tx.open_table(RECORDS).map_err(storage::failure)?;
        let mut batches = Vec::new();
        let mut bytes = 0usize;
        for row in table.range(position..).map_err(storage::failure)? {
            let (key, raw) = row.map_err(storage::failure)?;
            if batches.len() == max_batches
                || (!batches.is_empty() && raw.value().len() > max_bytes.saturating_sub(bytes))
            {
                break;
            }
            if key.value() != position + batches.len() as u64 {
                return Err(Status::data_loss("snapshot journal has a gap"));
            }
            if raw.value().len() > max_bytes.saturating_sub(bytes) {
                return Err(Status::resource_exhausted(
                    "snapshot journal delivery exceeds replay budget",
                ));
            }
            bytes += raw.value().len();
            batches.push(w::Batch::decode(raw.value()).map_err(storage::failure)?);
        }
        Ok(batches)
    }
    #[cfg(test)]
    pub fn fail_commit_once(&self, committed: bool) {
        self.fail_commit
            .store(if committed { 2 } else { 1 }, Ordering::SeqCst);
    }
    #[cfg(test)]
    pub fn hold_write(&self) -> redb::WriteTransaction {
        self.db().begin_write().unwrap()
    }
}
impl Drop for JournalStore {
    fn drop(&mut self) {
        drop(self.database.take());
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "cannot remove abandoned snapshot journal");
        }
    }
}
pub(crate) fn discard_interrupted(
    directory: &Path,
    check: &impl Fn() -> Result<(), Status>,
) -> Result<(), Status> {
    for entry in std::fs::read_dir(directory).map_err(storage::failure)? {
        check()?;
        let entry = entry.map_err(storage::failure)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix("building-journal-")
            .and_then(|s| s.strip_suffix(".redb"))
            .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
        {
            std::fs::remove_file(entry.path()).map_err(storage::failure)?;
            tracing::info!("discarded interrupted snapshot journal");
        }
    }
    Ok(())
}
