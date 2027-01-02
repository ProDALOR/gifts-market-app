//! Best-effort committed order and collection transitions used by activity consumers.
use crate::{ReplicaReader, SnapshotIdentity, state::State, types::EntityKind};
use market_hub_protocol::wire as w;
use prost::Message;
use std::sync::Arc;
use tokio::sync::broadcast;

const CAPACITY: usize = 16;
const MAX_CHANGES: usize = 2048;
const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn warn_overflow() {
    tracing::warn!(
        max_changes = MAX_CHANGES,
        max_encoded_bytes = MAX_BYTES,
        "entity change observation budget exceeded; resetting consumers"
    );
}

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
    /// Exact catalog at Watch attachment, so buffered live changes can follow it in order.
    Baseline {
        checkpoint: ChangeCheckpoint,
        collections: Arc<[Arc<w::Entity>]>,
    },
    Batch {
        checkpoint: ChangeCheckpoint,
        observed_at: tokio::time::Instant,
        observed_at_ms: i64,
        changes: Arc<[EntityChange]>,
    },
}
impl EntityChanges {
    pub(crate) fn baseline(view: &crate::ReplicaView) -> Self {
        Self::Baseline {
            checkpoint: view.change_checkpoint(),
            collections: view
                .state
                .range(None, Some(EntityKind::ItemType))
                .map(|(_, entity)| entity.clone())
                .collect(),
        }
    }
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
        self.observations.entity_changes.0.subscribe()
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
        if !matches!(key.kind, EntityKind::Order | EntityKind::ItemType) {
            return state.apply(std::iter::once(change));
        }
        let before = state.entity(&key);
        let unchanged = match &change.change {
            Some(w::change::Change::Upsert(entity)) => before.is_some_and(|old| {
                let orders = crate::state::order(old).zip(crate::state::order(entity));
                orders.map_or_else(
                    || old.as_ref() == entity,
                    |(old, new)| same_active_order(old, new),
                )
            }),
            Some(w::change::Change::Remove(_)) => before.is_none(),
            None => false,
        };
        if unchanged {
            return state.apply(std::iter::once(change));
        }
        let before = before.cloned();
        state.apply(std::iter::once(change))?;
        let current = state.entity(&key);
        let after = current.map(|row| row.as_ref()).or_else(|| {
            // Only terminal orders live outside active State. Metadata/removal misses stay empty.
            match &change.change {
                Some(w::change::Change::Upsert(entity))
                    if crate::state::order(entity)
                        .is_some_and(|order| order.mode == w::OrderMode::Executed as i32) =>
                {
                    Some(entity)
                }
                _ => None,
            }
        });
        self.bytes = self.bytes.saturating_add(
            before
                .as_deref()
                .into_iter()
                .chain(after)
                .map(|row| row.encoded_len())
                .sum::<usize>(),
        );
        if self.rows.len() >= MAX_CHANGES || self.bytes > MAX_BYTES {
            self.rows.clear();
            self.overflow = true;
        } else {
            let after = current
                .cloned()
                .or_else(|| after.map(|row| Arc::new(row.clone())));
            self.rows.push(EntityChange { before, after });
        }
        Ok(())
    }
    pub fn finish(self, checkpoint: ChangeCheckpoint) -> Option<EntityChanges> {
        if self.overflow {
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

/// Observation timestamps and link metadata can refresh without an activity event.
fn same_active_order(old: &w::Order, new: &w::Order) -> bool {
    old.mode != w::OrderMode::Executed as i32
        && old.mode == new.mode
        && old.id == new.id
        && old.book == new.book
        && old.price == new.price
        && old.quantity == new.quantity
        && old.item_id == new.item_id
        && old.attributes == new.attributes
        && old.expires_at_ms == new.expires_at_ms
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
    fn repair_baseline_survives_publication_failures_without_duplicates() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut changes = reader.entity_changes();
        let snapshot = writer
            .begin_snapshot()
            .unwrap()
            .finish("new-dataset")
            .unwrap();
        writer.fail_publish_once = true;
        assert!(writer.install_snapshot(snapshot).is_err());
        assert!(changes.try_recv().is_err());
        writer.fail_publish_once = true;
        assert!(writer.resume_cursor().is_err());
        assert!(changes.try_recv().is_err());
        writer.resume_cursor().unwrap();
        let EntityChanges::Baseline { checkpoint, .. } = changes.try_recv().unwrap() else {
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
    fn timestamp_and_metadata_refreshes_leave_room_for_real_activity() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut offer = order("one", "1", None);
        writer
            .apply(w::Batch {
                cursor: "listing".into(),
                changes: vec![upsert(entity(w::entity::Entity::Order(offer.clone())))],
            })
            .unwrap();
        let mut observed = reader.entity_changes();
        let mut changes: Vec<_> = (0..MAX_CHANGES + 1)
            .map(|index| {
                offer.observed_at_ms += 1;
                offer
                    .meta
                    .insert("link".into(), format!("https://example.com/{index}"));
                upsert(entity(w::entity::Entity::Order(offer.clone())))
            })
            .collect();
        changes.push(upsert(entity(w::entity::Entity::Venue(w::Venue {
            id: "venue".into(),
            name: "x".repeat(MAX_BYTES),
        }))));
        offer.price = "2".into();
        changes.push(upsert(entity(w::entity::Entity::Order(offer))));
        writer
            .apply(w::Batch {
                cursor: "refreshed".into(),
                changes,
            })
            .unwrap();
        let EntityChanges::Batch { changes, .. } = observed.try_recv().unwrap() else {
            panic!("refreshes must not reset the feed")
        };
        assert_eq!(changes.len(), 1);
        let after = changes[0].after.as_ref().unwrap();
        assert_eq!(crate::state::order(after).unwrap().price, "2");
        assert!(observed.try_recv().is_err());
        assert_eq!(reader.cursor().unwrap(), "refreshed");
    }
    #[test]
    fn bootstrap_emits_a_baseline_and_oversized_publications_reset_without_blocking() {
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
            EntityChanges::Baseline { .. }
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

    fn catch_up_batch(cursor: &str, price: &str, count: usize) -> w::Batch {
        w::Batch {
            cursor: cursor.into(),
            changes: (0..count)
                .map(|n| {
                    upsert(entity(w::entity::Entity::Order(order(
                        &n.to_string(),
                        price,
                        None,
                    ))))
                })
                .collect(),
        }
    }

    #[test]
    fn watch_catch_up_coalesces_overflow_without_holding_back_market_updates() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut activity = reader.entity_changes();
        writer.begin_watch_catch_up();
        writer
            .apply_upstream(vec![catch_up_batch("small", "1", 1)])
            .unwrap();
        writer.finish_watch_catch_up().unwrap();
        assert!(matches!(
            activity.try_recv().unwrap(),
            EntityChanges::Batch { .. }
        ));
        assert!(activity.try_recv().is_err());

        writer.begin_watch_catch_up();
        for (cursor, price) in [
            ("first-overflow", "2"),
            ("second-overflow", "3"),
            ("third-overflow", "4"),
        ] {
            writer
                .apply_upstream(vec![catch_up_batch(cursor, price, MAX_CHANGES + 1)])
                .unwrap();
            assert_eq!(reader.cursor().unwrap(), cursor);
            assert!(activity.try_recv().is_err());
        }
        writer
            .apply_upstream(vec![catch_up_batch("tail", "5", 1)])
            .unwrap();
        writer.finish_persistence().unwrap();
        assert_eq!(writer.cursor().unwrap(), "tail");
        assert!(activity.try_recv().is_err());
        writer.finish_watch_catch_up().unwrap();
        let EntityChanges::Reset { checkpoint } = activity.try_recv().unwrap() else {
            panic!("expected one deferred reset")
        };
        assert_eq!(checkpoint, reader.change_checkpoint().unwrap());
        writer.finish_watch_catch_up().unwrap();
        assert!(activity.try_recv().is_err());

        writer
            .apply_upstream(vec![catch_up_batch("live", "6", 1)])
            .unwrap();
        let EntityChanges::Batch { changes, .. } = activity.try_recv().unwrap() else {
            panic!("expected live observations")
        };
        assert_eq!(
            crate::state::order(changes[0].before.as_deref().unwrap())
                .unwrap()
                .price,
            "5"
        );
    }

    #[test]
    fn interrupted_watch_catch_up_resets_after_pending_publication_is_reconciled() {
        let (_dir, mut writer) = setup();
        let reader = writer.reader();
        let mut activity = reader.entity_changes();
        writer.begin_watch_catch_up();
        writer.fail_publish_once = true;
        assert!(
            writer
                .apply_upstream(vec![catch_up_batch("accepted", "1", MAX_CHANGES + 1)])
                .is_err()
        );
        assert!(activity.try_recv().is_err());
        assert_eq!(writer.resume_cursor().unwrap(), "accepted");
        assert!(activity.try_recv().is_err());
        writer.finish_watch_catch_up().unwrap();
        let EntityChanges::Reset { checkpoint } = activity.try_recv().unwrap() else {
            panic!("expected reconciled reset")
        };
        assert_eq!(checkpoint, reader.change_checkpoint().unwrap());
        assert!(activity.try_recv().is_err());
    }
}
