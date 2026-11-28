//! Best-effort committed transitions. Bounded independently of replication and snapshot history.
use crate::{ReplicaReader, SnapshotIdentity, state::State};
use market_hub_protocol::wire as w;
use prost::Message;
use std::sync::Arc;
use tokio::sync::broadcast;

const CAPACITY: usize = 16;
const MAX_CHANGES: usize = 2048;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct EntityChange {
    pub before: Option<Arc<w::Entity>>,
    /// Executions are included here even though they no longer occupy active state.
    pub after: Option<Arc<w::Entity>>,
}
/// Process-local publication position, distinct from scoped data revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeCheckpoint {
    pub identity: SnapshotIdentity,
    pub sequence: u64,
}
impl crate::ReplicaView {
    pub(crate) fn change_checkpoint(&self) -> ChangeCheckpoint {
        ChangeCheckpoint {
            identity: self.identity(),
            sequence: self.change_sequence,
        }
    }
}
#[derive(Clone, Debug)]
pub enum EntityChanges {
    /// A replacement or an oversized publication starts a new observation baseline.
    Reset { checkpoint: ChangeCheckpoint },
    Batch {
        checkpoint: ChangeCheckpoint,
        observed_at: tokio::time::Instant,
        observed_at_ms: i64,
        changes: Arc<[EntityChange]>,
    },
}
pub(crate) struct ChangeStream(pub broadcast::Sender<EntityChanges>);
impl Default for ChangeStream {
    fn default() -> Self {
        Self(broadcast::channel(CAPACITY).0)
    }
}
impl ReplicaReader {
    /// Pin first when reading this checkpoint alongside catalog or order data.
    pub fn change_checkpoint(&self) -> Result<ChangeCheckpoint, tonic::Status> {
        Ok(self.view()?.change_checkpoint())
    }
    /// Subscribe before starting replication. Lag is explicit; reestablish a baseline after a gap.
    /// Publication never waits for these consumers, and bootstrap rows are never replayed as events.
    pub fn entity_changes(&self) -> broadcast::Receiver<EntityChanges> {
        self.0.entity_changes.0.subscribe()
    }
}
#[derive(Default)]
pub(crate) struct Changes {
    rows: Vec<EntityChange>,
    bytes: usize,
    overflow: bool,
}
impl Changes {
    pub fn apply(&mut self, state: &mut State, change: &w::Change) -> Result<(), tonic::Status> {
        if !self.overflow
            && (self.rows.len() >= MAX_CHANGES
                || matches!(&change.change, Some(w::change::Change::Upsert(entity)) if entity.encoded_len() > MAX_BYTES.saturating_sub(self.bytes)))
        {
            self.rows.clear();
            self.overflow = true;
        }
        if self.overflow {
            return state.apply(std::iter::once(change));
        }
        let key = match &change.change {
            Some(w::change::Change::Upsert(entity)) => crate::state::entity_key(entity)?,
            Some(w::change::Change::Remove(remove)) => crate::state::Key::try_from(
                remove
                    .key
                    .as_ref()
                    .ok_or_else(|| tonic::Status::data_loss("missing removal key"))?,
            )?,
            None => return Err(tonic::Status::data_loss("empty change")),
        };
        let before = state.entity(&key).cloned();
        state.apply(std::iter::once(change))?;
        let after = state.entity(&key).cloned().or_else(|| {
            // Only terminal orders live outside active State. Metadata/removal misses stay empty.
            match &change.change {
                Some(w::change::Change::Upsert(entity))
                    if crate::state::order(entity)
                        .is_some_and(|order| order.mode == w::OrderMode::Executed as i32) =>
                {
                    Some(Arc::new(entity.clone()))
                }
                _ => None,
            }
        });
        if before == after {
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(
            before
                .iter()
                .chain(after.iter())
                .map(|row| row.encoded_len())
                .sum::<usize>(),
        );
        if self.rows.len() >= MAX_CHANGES || self.bytes > MAX_BYTES {
            self.rows.clear();
            self.overflow = true;
        } else {
            self.rows.push(EntityChange { before, after });
        }
        Ok(())
    }
    pub fn finish(self, checkpoint: ChangeCheckpoint) -> Option<EntityChanges> {
        if self.overflow {
            tracing::warn!(
                max_changes = MAX_CHANGES,
                max_encoded_bytes = MAX_BYTES,
                "entity change observation budget exceeded; resetting consumers"
            );
            Some(EntityChanges::Reset { checkpoint })
        } else if self.rows.is_empty() {
            None
        } else {
            Some(EntityChanges::Batch {
                checkpoint,
                observed_at: tokio::time::Instant::now(),
                observed_at_ms: crate::now(),
                changes: self.rows.into(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ReplicaWriter,
        test_support::{catalog, entity, order, upsert},
    };
    fn setup() -> (tempfile::TempDir, ReplicaWriter) {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = ReplicaWriter::open(dir.path(), "changes").unwrap();
        let mut snapshot = writer.begin_snapshot().unwrap();
        snapshot.append(&catalog()).unwrap();
        writer
            .install_snapshot(snapshot.finish("initial").unwrap())
            .unwrap();
        (dir, writer)
    }
    #[test]
    fn publication_positions_preserve_round_trips_without_invalidating_scoped_data() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut changes = reader.entity_changes();
        let row = |price| upsert(entity(w::entity::Entity::Order(order("one", price, None))));
        writer
            .apply(w::Batch {
                cursor: "initial-order".into(),
                changes: vec![row("1")],
            })
            .unwrap();
        changes.try_recv().unwrap();
        let data = reader.snapshot_identity().unwrap();
        let before = reader.change_checkpoint().unwrap();
        writer
            .apply(w::Batch {
                cursor: "round-trip".into(),
                changes: vec![row("2"), row("1")],
            })
            .unwrap();
        assert_eq!(
            reader.snapshot_identity().unwrap(),
            data,
            "scoped data is unchanged"
        );
        let EntityChanges::Batch {
            checkpoint,
            changes: rows,
            ..
        } = changes.try_recv().unwrap()
        else {
            panic!()
        };
        assert!(checkpoint.sequence > before.sequence);
        assert_eq!(checkpoint, reader.change_checkpoint().unwrap());
        assert_eq!(rows.len(), 2);
    }
    #[test]
    fn replacement_reset_survives_directory_and_publication_failures_without_duplicates() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut changes = reader.entity_changes();
        let snapshot = writer
            .begin_snapshot()
            .unwrap()
            .finish("new-dataset")
            .unwrap();
        writer.fail_directory_sync_once = true;
        assert!(writer.install_snapshot(snapshot).is_err());
        assert!(changes.try_recv().is_err());
        writer.fail_publish_once = true;
        assert!(writer.resume_cursor().is_err());
        assert!(changes.try_recv().is_err());
        writer.resume_cursor().unwrap();
        let EntityChanges::Reset { checkpoint } = changes.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(checkpoint, reader.change_checkpoint().unwrap());
        writer.resume_cursor().unwrap();
        writer.finish_persistence().unwrap();
        assert!(changes.try_recv().is_err());
    }
    #[test]
    fn transitions_share_state_rows_preserve_batch_order_and_only_publish_once_after_recovery() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut changes = reader.entity_changes();
        let row = |price| upsert(entity(w::entity::Entity::Order(order("one", price, None))));
        writer.fail_publish_once = true;
        assert!(
            writer
                .apply(w::Batch {
                    cursor: "first".into(),
                    changes: vec![row("1"), row("2")]
                })
                .is_err()
        );
        assert!(changes.try_recv().is_err());
        writer.resume_cursor().unwrap();
        let EntityChanges::Batch { changes: rows, .. } = changes.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(rows.len(), 2);
        assert!(rows[0].before.is_none());
        assert!(Arc::ptr_eq(
            rows[0].after.as_ref().unwrap(),
            rows[1].before.as_ref().unwrap()
        ));
        let key = crate::state::entity_key(rows[1].after.as_ref().unwrap()).unwrap();
        assert!(Arc::ptr_eq(
            rows[1].after.as_ref().unwrap(),
            reader.view().unwrap().state.entity(&key).unwrap()
        ));
        writer.resume_cursor().unwrap();
        assert!(changes.try_recv().is_err());
        writer
            .apply(w::Batch {
                cursor: "same".into(),
                changes: vec![row("2")],
            })
            .unwrap();
        assert!(changes.try_recv().is_err());
        assert!(
            writer
                .apply(w::Batch {
                    cursor: "invalid".into(),
                    changes: vec![row("3"), w::Change::default()]
                })
                .is_err()
        );
        assert!(changes.try_recv().is_err());
    }
    #[test]
    fn bootstrap_and_oversized_publications_emit_resets_and_lag_never_blocks_replication() {
        let (_dir, mut writer) = setup();
        let mut changes = writer.reader().entity_changes();
        let snapshot = writer
            .begin_snapshot()
            .unwrap()
            .finish("replacement")
            .unwrap();
        writer.install_snapshot(snapshot).unwrap();
        assert!(matches!(
            changes.try_recv().unwrap(),
            EntityChanges::Reset { .. }
        ));
        writer
            .apply(w::Batch {
                cursor: "large".into(),
                changes: (0..=MAX_CHANGES)
                    .map(|n| {
                        upsert(entity(w::entity::Entity::Order(order(
                            &n.to_string(),
                            "1",
                            None,
                        ))))
                    })
                    .collect(),
            })
            .unwrap();
        assert!(matches!(
            changes.try_recv().unwrap(),
            EntityChanges::Reset { .. }
        ));
        for n in 0..CAPACITY + 2 {
            writer
                .apply(w::Batch {
                    cursor: format!("{n}"),
                    changes: vec![upsert(entity(w::entity::Entity::Order(order(
                        "one",
                        &n.to_string(),
                        None,
                    ))))],
                })
                .unwrap();
        }
        assert!(matches!(
            changes.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        assert_eq!(
            writer.reader().view().unwrap().cursor,
            (CAPACITY + 1).to_string()
        );
    }
}
