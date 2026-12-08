//! Session-independent transfer data. A Watch journal belongs to one snapshot baseline.
use super::*;
use crate::storage::{InitialIndexBatch, InitialIndexCursor, InitialIndexWork, WriteTimings};
use market_hub_protocol::sync_blocks::{self, BlockDigest, BlockId, DayCacheRow, day_cache_row};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct SyncDownload {
    store: Store,
    file: Arc<StagingFile>,
    expected: BTreeMap<BlockId, w::SnapshotBlock>,
    complete: BTreeSet<BlockId>,
    partial: BTreeMap<BlockId, Prefix>,
    pending_indexes: BTreeSet<i64>,
    indexed: BTreeMap<i64, InitialIndexCursor>,
    timings: BuildTimings,
}

#[derive(Default)]
struct Prefix {
    digest: BlockDigest,
    position: Option<w::SnapshotRowPosition>,
}

impl SyncDownload {
    #[cfg(test)]
    pub(crate) fn indexed_rows(&self, day: i64) -> u64 {
        self.indexed.get(&day).map_or(0, |cursor| cursor.rows)
    }

    pub(crate) fn open(target: &Path, source: &str) -> Result<Self, Status> {
        let file = Arc::new(StagingFile::new(target, "stage"));
        let store = Store::open(&file.0, source)?;
        Ok(Self {
            file,
            store,
            expected: BTreeMap::new(),
            complete: BTreeSet::new(),
            partial: BTreeMap::new(),
            pending_indexes: BTreeSet::new(),
            indexed: BTreeMap::new(),
            timings: BuildTimings::default(),
        })
    }

    pub(crate) fn rebase(
        &mut self,
        expected: BTreeMap<BlockId, w::SnapshotBlock>,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(usize, u64), Status> {
        let discard: BTreeSet<_> = self
            .complete
            .iter()
            .chain(self.partial.keys())
            .filter(|id| expected.get(*id) != self.expected.get(*id))
            .cloned()
            .collect();
        self.store
            .discard_sync_blocks(&discard, &self.indexed, check)?;
        self.complete.retain(|id| !discard.contains(id));
        self.partial.retain(|id, _| !discard.contains(id));
        self.pending_indexes
            .retain(|day| !discard.contains(&BlockId::Executions(*day)));
        self.indexed
            .retain(|day, _| !discard.contains(&BlockId::Executions(*day)));
        self.expected = expected;
        self.timings = BuildTimings::default();
        let rows = self
            .complete
            .iter()
            .map(|id| self.expected[id].rows)
            .sum::<u64>()
            + self
                .partial
                .values()
                .map(|prefix| prefix.digest.size().0)
                .sum::<u64>();
        Ok((self.complete.len(), rows))
    }

    pub(crate) fn request(
        &self,
        ids: impl Iterator<Item = BlockId>,
    ) -> (Vec<BlockId>, Vec<(BlockId, w::SnapshotRowPosition)>) {
        let missing: Vec<_> = ids.filter(|id| !self.complete.contains(id)).collect();
        let resume = missing
            .iter()
            .filter_map(|id| {
                let position = self.partial.get(id)?.position.clone()?;
                Some((id.clone(), position))
            })
            .collect();
        (missing, resume)
    }

    pub(crate) fn append(
        &mut self,
        pages: &[w::SnapshotRows],
    ) -> Result<(BuildTimings, bool), Status> {
        let mut history_verified = false;
        let timing = self.store.write_sync_rows(|tables| {
            for page in pages {
                let id = page
                    .block
                    .as_ref()
                    .ok_or_else(|| Status::data_loss("missing snapshot page block"))?;
                let id = BlockId::try_from(id).map_err(Status::data_loss)?;
                let expected = self
                    .expected
                    .get(&id)
                    .filter(|_| !self.complete.contains(&id))
                    .ok_or_else(|| Status::data_loss("unexpected snapshot block"))?;
                let prefix = self.partial.entry(id.clone()).or_default();
                for entity in &page.entities {
                    if !id.contains(entity) {
                        return Err(Status::data_loss(
                            "snapshot row is outside its declared block",
                        ));
                    }
                    prefix.digest.push(tables.insert(entity)?);
                    let (rows, bytes) = prefix.digest.size();
                    if rows > expected.rows || bytes > expected.bytes {
                        return Err(Status::data_loss("snapshot block exceeds declared size"));
                    }
                }
                if page.complete {
                    let actual = self
                        .partial
                        .remove(&id)
                        .expect("staged prefix")
                        .digest
                        .finish(id.clone());
                    if actual != *expected {
                        return Err(Status::data_loss(
                            "downloaded rows differ from snapshot manifest",
                        ));
                    }
                    if let BlockId::Executions(day) = id {
                        self.pending_indexes.insert(day);
                        history_verified = true;
                    }
                    self.complete.insert(id);
                } else if let Some(last) = page.entities.last() {
                    prefix.position =
                        Some(sync_blocks::row_position(last).map_err(Status::data_loss)?);
                }
            }
            Ok(())
        })?;
        self.timings.transactions += 1;
        self.timings.db_wait += timing.wait;
        self.timings.db_write += timing.write;
        self.timings.db_commit += timing.commit;
        if pages.iter().all(|page| {
            page.block.as_ref().is_some_and(|id| {
                matches!(id.kind, Some(w::snapshot_block_id::Kind::ExecutionDay(_)))
            })
        }) {
            self.timings.history_payload += timing.write;
        }
        Ok((self.timings, history_verified))
    }

    pub(crate) fn index_work(&self, lane: i64, lanes: i64) -> Option<(Store, InitialIndexWork)> {
        let &day = self
            .pending_indexes
            .iter()
            .find(|day| day.rem_euclid(lanes) == lane)?;
        Some((
            self.store.clone(),
            InitialIndexWork {
                day,
                total: self.expected[&BlockId::Executions(day)].rows,
                previous: self.indexed.get(&day).cloned(),
            },
        ))
    }

    pub(crate) fn write_indexes(
        &mut self,
        work: InitialIndexWork,
        batch: InitialIndexBatch,
    ) -> Result<WriteTimings, Status> {
        if !self.pending_indexes.contains(&work.day)
            || self.indexed.get(&work.day) != work.previous.as_ref()
        {
            return Err(Status::data_loss(
                "execution index work no longer matches staging",
            ));
        }
        let cursor = batch.next.clone();
        let timing = self.store.write_initial_indexes(batch)?;
        if cursor.rows == work.total {
            self.pending_indexes.remove(&work.day);
        }
        self.indexed.insert(work.day, cursor);
        Ok(timing)
    }

    pub(crate) fn verify(&self, ids: impl Iterator<Item = BlockId>) -> Result<(), Status> {
        if ids.into_iter().any(|id| !self.complete.contains(&id)) {
            return Err(Status::data_loss("missing complete snapshot block"));
        }
        Ok(())
    }

    pub(crate) fn staged(&self) -> Result<storage::Snapshot, Status> {
        self.store.snapshot()
    }

    pub(crate) fn indexed_history(&self) -> Result<Option<storage::Snapshot>, Status> {
        // A retry can retain a prefix in an older group. Never open a public
        // read transaction containing those still-unverified executions.
        if self.indexed.is_empty()
            || !self.pending_indexes.is_empty()
            || self
                .partial
                .keys()
                .any(|id| matches!(id, BlockId::Executions(_)))
        {
            return Ok(None);
        }
        self.staged().map(Some)
    }

    pub(crate) fn prepare(
        &self,
        owner: Arc<()>,
        lease: SnapshotLease,
    ) -> Result<PreparedSnapshot, Status> {
        self.verify(self.expected.keys().cloned())?;
        let verified_days: Vec<(i64, DayCacheRow)> = self
            .expected
            .iter()
            .filter_map(|(id, block)| match id {
                BlockId::Executions(day) => Some((*day, day_cache_row(0, block))),
                _ => None,
            })
            .collect();
        Ok(PreparedSnapshot {
            store: self.store.clone(),
            _file: self.file.clone(),
            owner,
            #[cfg(test)]
            timings: self.timings,
            verified_days,
            initial_indexed: self.pending_indexes.is_empty(),
            lease: Some(lease),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{entity, order};

    fn sale(id: &str, price: &str, day: i64) -> w::Entity {
        entity(w::entity::Entity::Order(order(
            id,
            price,
            Some(day * sync_blocks::DAY_MS),
        )))
    }

    fn page(id: BlockId, entities: Vec<w::Entity>, complete: bool) -> w::SnapshotRows {
        w::SnapshotRows {
            block: Some(id.into()),
            entities,
            complete,
        }
    }

    fn descriptors(rows: &[w::Entity]) -> BTreeMap<BlockId, w::SnapshotBlock> {
        let mut manifest = sync_blocks::ManifestBuilder::default();
        let mut buffer = Vec::new();
        for row in rows {
            manifest.push_entity(row, &mut buffer).unwrap();
        }
        manifest
            .finish()
            .into_iter()
            .map(|block| {
                (
                    BlockId::try_from(block.id.as_ref().unwrap()).unwrap(),
                    block,
                )
            })
            .collect()
    }

    #[test]
    fn rebase_discards_only_indexes_for_changed_days_including_partial_index_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged = SyncDownload::open(&dir.path().join("replica.redb"), "retry").unwrap();
        let rows: Vec<_> = (0..=crate::limits::MAX_SNAPSHOT_ROWS)
            .map(|n| sale(&format!("sale-{n:05}"), "1", 1))
            .collect();
        let kept = sale("kept", "2", 2);
        let day_one = BlockId::Executions(1);
        let day_two = BlockId::Executions(2);
        let mut expected = descriptors(&rows);
        expected.extend(descriptors(std::slice::from_ref(&kept)));
        staged.rebase(expected, &|| Ok(())).unwrap();
        let (prefix, tail) = rows.split_at(crate::limits::MAX_SNAPSHOT_ROWS);
        staged
            .append(&[page(day_one.clone(), prefix.to_vec(), false)])
            .unwrap();
        assert!(staged.index_work(1, 2).is_none());
        staged
            .append(&[
                page(day_one.clone(), tail.to_vec(), true),
                page(day_two, vec![kept.clone()], true),
            ])
            .unwrap();
        for lane in [0, 1] {
            let (store, work) = staged.index_work(lane, 2).unwrap();
            let batch = store.prepare_initial_indexes(&work, &|| Ok(())).unwrap();
            staged.write_indexes(work, batch).unwrap();
        }
        assert!(
            staged.index_work(1, 2).is_some(),
            "day one still has an unindexed suffix"
        );
        let changed = sale("sale-00000", "3", 1);
        staged
            .rebase(descriptors(&[changed.clone(), kept]), &|| Ok(()))
            .unwrap();
        assert_eq!(staged.staged().unwrap().history_index_counts(), (3, 2));
        assert_eq!(staged.indexed_rows(1), 0);
        assert_eq!(staged.indexed_rows(2), 1);
        assert!(staged.index_work(0, 2).is_none());

        staged
            .append(&[page(day_one, vec![changed], true)])
            .unwrap();
        let (store, work) = staged.index_work(1, 2).unwrap();
        let batch = store.prepare_initial_indexes(&work, &|| Ok(())).unwrap();
        staged.write_indexes(work, batch).unwrap();
        assert_eq!(staged.staged().unwrap().history_index_counts(), (6, 4));
    }

    #[test]
    fn changed_prefix_is_removed_and_unchanged_prefix_can_finish_with_an_empty_frame() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged = SyncDownload::open(&dir.path().join("replica.redb"), "retry").unwrap();
        let old = sale("a", "1", 1);
        let changed = sale("a", "2", 1);
        let kept = sale("b", "1", 2);
        let day_one = BlockId::Executions(1);
        let day_two = BlockId::Executions(2);
        staged
            .rebase(descriptors(&[old.clone(), kept.clone()]), &|| Ok(()))
            .unwrap();
        staged
            .append(&[
                page(day_one.clone(), vec![old], false),
                page(day_two.clone(), vec![kept.clone()], false),
            ])
            .unwrap();

        let current = descriptors(&[changed.clone(), kept.clone()]);
        assert_eq!(staged.rebase(current.clone(), &|| Ok(())).unwrap(), (0, 1));
        let (_, resume) = staged.request([day_one.clone(), day_two.clone()].into_iter());
        assert_eq!(
            resume,
            [(day_two.clone(), sync_blocks::row_position(&kept).unwrap())]
        );
        staged
            .append(&[
                page(day_two, Vec::new(), true),
                page(day_one, vec![changed], true),
            ])
            .unwrap();
        staged.verify(current.keys().cloned()).unwrap();
        assert_eq!(
            staged.staged().unwrap().blocks(|| Ok(())).unwrap(),
            current.into_values().collect::<Vec<_>>()
        );
    }
}
