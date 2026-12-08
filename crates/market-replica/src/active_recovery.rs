//! Serve verified catalog and books while the canonical execution archive is repaired.
use super::*;

// The journal is authoritative. Bound the execution tail retained for partial reads.
const HISTORY_TAIL_BYTES: u128 = 32 * 1024 * 1024;

pub(crate) struct ActiveRecovery {
    reader: ReplicaReader,
    view: Arc<ReplicaView>,
    history_paused: bool,
    history_ready: bool,
}

impl ActiveRecovery {
    pub(crate) fn new(
        reader: ReplicaReader,
        previous: Option<&ReplicaView>,
        state: State,
        history: Snapshot,
        cursor: String,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let mut revisions = revisions::Revisions::replaced_checked(previous, &state, check)?;
        // Cancellation can expose the previous dataset again. Keep projected
        // cache keys distinct even if private and public revisions overlap.
        revisions.instance = uuid::Uuid::new_v4();
        Ok(Self {
            view: Arc::new(ReplicaView {
                change_sequence: previous.map_or(0, |view| view.change_sequence),
                revisions,
                state,
                history: Some(history),
                cursor,
                updated_at: Some(now()),
            }),
            history_paused: false,
            history_ready: false,
            reader,
        })
    }

    pub(crate) fn replace_history(&mut self, mut history: Snapshot) -> Result<(), Status> {
        // Retain the Watch tail and cursor. A database snapshot adds older
        // observations while incremental updates continue through the journal.
        history.pending = self.view.execution_snapshot()?.pending.clone();
        self.view = Arc::new(ReplicaView {
            history: Some(history),
            revisions: self.view.revisions.archive_repaired(),
            ..self.view.as_ref().clone()
        });
        self.history_ready = true;
        self.publish(true, None)
    }

    pub(crate) fn activate(&mut self) -> Result<(), Status> {
        let sequence = self
            .view
            .change_sequence
            .checked_add(1)
            .ok_or_else(|| Status::out_of_range("change sequence exhausted"))?;
        Arc::make_mut(&mut self.view).change_sequence = sequence;
        let changes = self.observe().then(|| EntityChanges::baseline(&self.view));
        self.publish(true, changes)
    }

    pub(crate) fn replay(&mut self, batches: &[w::Batch]) -> Result<(), Status> {
        self.advance(batches, false).map(|_| ())
    }

    pub(crate) fn apply_live(&mut self, batches: &[w::Batch]) -> Result<(), Status> {
        if let Some((changed, changes)) = self.advance(batches, self.observe())? {
            self.publish(changed, changes)?;
        }
        Ok(())
    }

    fn observe(&self) -> bool {
        self.reader.observations.entity_changes.0.receiver_count() > 0
    }

    fn advance(
        &mut self,
        batches: &[w::Batch],
        observe: bool,
    ) -> Result<Option<(bool, Option<EntityChanges>)>, Status> {
        let Some(last) = batches.last() else {
            return Ok(None);
        };
        let changes = || batches.iter().flat_map(|batch| &batch.changes);
        if last.cursor == self.view.cursor && changes().next().is_none() {
            return Ok(None);
        }
        let mut state = self.view.state.clone();
        let mut transitions = observe.then(entity_changes::Changes::default);
        if let Some(transitions) = transitions.as_mut() {
            for change in changes() {
                transitions.apply(&mut state, change)?;
            }
        } else {
            state.apply(changes())?;
        }
        let (history, history_changed) = self.stage_history(changes())?;
        let revisions =
            self.view
                .revisions
                .updated(&self.view.state, &state, changes(), history_changed)?;
        let changed = revisions.sequence != self.view.revisions.sequence;
        self.view = Arc::new(ReplicaView {
            change_sequence: self
                .view
                .change_sequence
                .checked_add(1)
                .ok_or_else(|| Status::out_of_range("change sequence exhausted"))?,
            revisions,
            state,
            history: Some(history),
            cursor: last.cursor.clone(),
            updated_at: Some(now()),
        });
        let changes = transitions.and_then(|changes| changes.finish(self.view.change_checkpoint()));
        if matches!(changes, Some(EntityChanges::Reset { .. })) {
            entity_changes::warn_overflow();
        }
        Ok(Some((changed, changes)))
    }

    fn stage_history<'a>(
        &mut self,
        changes: impl Iterator<Item = &'a w::Change> + Clone,
    ) -> Result<(Snapshot, bool), Status> {
        let history = self.view.execution_snapshot()?;
        if !self.history_paused {
            let mut sales = changes.filter_map(|change| {
                let Some(w::change::Change::Upsert(entity)) = &change.change else {
                    return None;
                };
                state::order(entity).filter(|order| order.mode == w::OrderMode::Executed as i32)
            });
            let remaining = HISTORY_TAIL_BYTES.saturating_sub(history.pending.tail_allocation());
            let mut bytes = 0;
            let within_budget = sales.clone().all(|order| {
                bytes += pending_history::tail_charge(order);
                bytes <= remaining
            });
            if bytes == 0 {
                return Ok((history.clone(), false));
            }
            if within_budget {
                // Reuse the ordinary execution tail. A conflict with old archive rows
                // pauses partial sales; the canonical repair and replay validate them.
                match history.stage_orders(0, &mut sales) {
                    Ok(result) => return Ok(result),
                    Err(error) => tracing::debug!(%error, "partial execution tail paused"),
                }
            }
            self.history_paused = true;
        }
        Ok((history.clone(), false))
    }

    fn publish(&self, changed: bool, changes: Option<EntityChanges>) -> Result<(), Status> {
        let old = self
            .reader
            .live_state()
            .published
            .write()
            .map_err(storage::failure)?
            .active
            .replace(self.view.clone());
        let activated = self.reader.live_state().status.send_if_modified(|status| {
            let ready = status.ready || self.history_ready;
            if status.active_live && ready == status.ready {
                return false;
            }
            status.active_live = true;
            status.ready = ready;
            true
        });
        if changed || activated {
            self.reader.notify_changed();
        }
        if let Some(changes) = changes {
            let _ = self.reader.observations.entity_changes.0.send(changes);
        }
        drop(old);
        Ok(())
    }
}

impl ReplicaWriter {
    /// Called after both consumers apply the last journal delivery, before direct Watch.
    pub(crate) fn promote_active_recovery(&mut self) -> Result<(), Status> {
        let retired = {
            let mut published = self
                .reader
                .live_state()
                .published
                .write()
                .map_err(storage::failure)?;
            let Some(active) = &published.active else {
                return Ok(());
            };
            let complete = published
                .complete
                .as_ref()
                .ok_or_else(|| Status::data_loss("missing repaired replica"))?;
            if complete.cursor != active.cursor {
                return Err(Status::data_loss(
                    "active and archive journals ended at different checkpoints",
                ));
            }
            let complete = Arc::new(ReplicaView {
                // Replay was hidden by the active projection. Keep the
                // visible Watch stream's watermark and dataset identity.
                change_sequence: active.change_sequence,
                revisions: active.revisions.archive_repaired(),
                ..complete.as_ref().clone()
            });
            let old = published.complete.replace(complete.clone());
            let active = published.active.take();
            (complete, active, old)
        };
        let complete = &retired.0;
        self.reader.live_state().status.send_replace(SyncStatus {
            ready: true,
            state: SyncState::Live,
            updated_at: complete.updated_at,
            active_live: false,
            archive: None,
        });
        self.reader.notify_changed();
        drop(retired);
        tracing::info!("replica execution archive caught up");
        Ok(())
    }

    pub(crate) fn abort_active_recovery(&self) -> Result<bool, Status> {
        let (retired, complete, status, sequence) = {
            let mut published = self
                .reader
                .live_state()
                .published
                .write()
                .map_err(storage::failure)?;
            let Some(active) = published.active.as_ref() else {
                return Ok(false);
            };
            let sequence = active
                .change_sequence
                .checked_add(1)
                .ok_or_else(|| Status::out_of_range("change sequence exhausted"))?;
            let active = published.active.take().expect("active projection");
            let status = SyncStatus {
                ready: published.complete.is_some(),
                state: SyncState::Stale,
                updated_at: published.complete.as_ref().and_then(|view| view.updated_at),
                active_live: false,
                archive: self.reader.status().archive.map(|mut archive| {
                    archive.earliest_available_at = None;
                    archive
                }),
            };
            if let Some(complete) = published.complete.as_mut() {
                Arc::make_mut(complete).change_sequence = sequence;
            }
            (active, published.complete.clone(), status, sequence)
        };
        self.reader.live_state().status.send_replace(status);
        self.reader.notify_changed();
        if self.reader.observations.entity_changes.0.receiver_count() > 0 {
            let changes = complete.map_or_else(
                || EntityChanges::Reset {
                    checkpoint: ChangeCheckpoint {
                        sequence,
                        ..retired.change_checkpoint()
                    },
                },
                |complete| EntityChanges::baseline(&complete),
            );
            let _ = self.reader.observations.entity_changes.0.send(changes);
        }
        drop(retired);
        Ok(true)
    }
}
