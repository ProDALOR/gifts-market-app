//! Publish the verified staging file as the first canonical generation.
use super::*;
use std::fs::{File, rename};

impl ReplicaWriter {
    pub(crate) fn can_install_initial(&self) -> Result<bool, Status> {
        // This path relies on replacing an open file while existing readers
        // keep access to its old inode and on syncing the parent directory.
        if !cfg!(unix) || self.reader.published_view()?.is_some() {
            return Ok(false);
        }
        self.store.is_empty_replica()
    }

    pub(crate) fn install_initial_snapshot(
        &mut self,
        snapshot: &PreparedSnapshot,
        cursor: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.validate_snapshot_owner(snapshot)?;
        self.finish_persistence()?;
        if !self.can_install_initial()? {
            return Err(Status::failed_precondition(
                "initial install requires an empty replica",
            ));
        }
        let state = snapshot.store.snapshot()?.restore_state(check)?;
        check()?;
        snapshot.store.finish(cursor)?;
        let checkpoint = snapshot.store.snapshot()?.checkpoint()?;
        let directory =
            File::open(self.path.parent().expect("replica directory")).map_err(storage::failure)?;

        check()?;
        rename(snapshot.file_path(), &self.path).map_err(storage::failure)?;
        // The pathname now selects the new database, even if directory sync
        // or in-memory publication fails. Resume must use the same handle.
        self.pending_directory_sync = Some(directory);
        self.publication = PublicationState::Uncertain;
        self.sync_manifest = None;
        self.sync_download = None;
        let old_store = std::mem::replace(&mut self.store, snapshot.store.clone());
        self.sync_promoted_directory()?;
        drop(old_store);

        check()?;
        self.install_state(
            snapshot.sales.clone(),
            state,
            checkpoint,
            self.watch_availability(),
        )?;
        tracing::info!("initial replica database promoted");
        Ok(())
    }

    pub(crate) fn sync_promoted_directory(&mut self) -> Result<(), Status> {
        if let Some(directory) = &self.pending_directory_sync {
            directory.sync_all().map_err(storage::failure)?;
            self.pending_directory_sync = None;
        }
        Ok(())
    }
}
