//! Session-independent transfer data. A Watch journal belongs to one snapshot baseline.
use super::*;
use market_hub_protocol::sync_blocks::{self, BlockDigest, BlockId, DayCacheRow, day_cache_row};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct SyncDownload {
    store: Store,
    file: Arc<StagingFile>,
    expected: BTreeMap<BlockId, w::SnapshotBlock>,
    complete: BTreeSet<BlockId>,
    partial: BTreeMap<BlockId, Prefix>,
    timings: BuildTimings,
}

#[derive(Default)]
struct Prefix {
    digest: BlockDigest,
    position: Option<w::SnapshotRowPosition>,
}

impl SyncDownload {
    pub(crate) fn open(target: &Path, source: &str) -> Result<Self, Status> {
        let file = Arc::new(StagingFile::new(target, "stage"));
        let store = Store::open(&file.0, source)?;
        Ok(Self {
            file,
            store,
            expected: BTreeMap::new(),
            complete: BTreeSet::new(),
            partial: BTreeMap::new(),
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
        self.store.discard_sync_blocks(&discard, check)?;
        self.complete.retain(|id| !discard.contains(id));
        self.partial.retain(|id, _| !discard.contains(id));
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

    pub(crate) fn append(&mut self, pages: &[w::SnapshotRows]) -> Result<BuildTimings, Status> {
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
        Ok(self.timings)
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
