//! Publish the verified staging file as the first canonical generation.
use super::*;
use std::fs::{File, rename};

impl ReplicaWriter {
    pub(crate) fn can_install_initial(&self) -> Result<bool, Status> {
        // This path relies on replacing an open file while existing readers
        // keep access to its old inode and on syncing the parent directory.
        if !cfg!(unix) || self.reader.complete_view()?.is_some() {
            return Ok(false);
        }
        self.store.is_empty_replica()
    }

    pub(crate) fn project_initial_books(
        &self,
        staged: &Snapshot,
        cursor: String,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(State, active_recovery::ActiveRecovery), Status> {
        let state = staged.restore_state(check)?;
        let active = active_recovery::ActiveRecovery::new(
            self.reader(),
            None,
            state.clone(),
            self.store.snapshot()?,
            cursor,
            check,
        )?;
        Ok((state, active))
    }

    pub(crate) fn install_initial_snapshot(
        &mut self,
        snapshot: &PreparedSnapshot,
        cursor: &str,
        state: Option<State>,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.validate_snapshot_owner(snapshot)?;
        self.finish_persistence()?;
        if !self.can_install_initial()? {
            return Err(Status::failed_precondition(
                "initial install requires an empty replica",
            ));
        }
        if !snapshot.initial_indexed {
            #[cfg(test)]
            snapshot.store.index_initial_history(check)?;
            #[cfg(not(test))]
            return Err(Status::data_loss(
                "initial snapshot is missing execution indexes",
            ));
        }
        let state = match state {
            Some(state) => state,
            None => snapshot.store.snapshot()?.restore_state(check)?,
        };
        check()?;
        snapshot
            .store
            .finish_initial(cursor, &snapshot.verified_days)?;
        let history = snapshot.store.snapshot()?;
        let checkpoint = history.checkpoint()?;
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
        self.install_state(history, state, checkpoint, self.watch_availability())?;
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
