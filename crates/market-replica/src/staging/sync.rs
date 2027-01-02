//! Session-independent transfer data. A Watch journal belongs to one snapshot baseline.
use super::*;
use market_hub_protocol::sync_blocks::{self, BlockDigest, BlockId};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const STAGING_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

pub(crate) struct SyncDownload {
    store: Store,
    file: Arc<StagingFile>,
    expected: BTreeMap<BlockId, w::SnapshotBlock>,
    complete: BTreeSet<BlockId>,
    partial: BTreeMap<BlockId, Prefix>,
    timings: BuildTimings,
    last_flush: Instant,
}

#[derive(Default)]
struct Prefix {
    digest: BlockDigest,
    position: Option<w::SnapshotRowPosition>,
}

impl SyncDownload {
    fn path(target: &Path) -> PathBuf {
        target.with_file_name("replica-staging.redb")
    }

    pub(crate) fn discard(target: &Path) -> Result<(), Status> {
        match std::fs::remove_file(Self::path(target)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage::failure(error)),
        }
    }

    pub(crate) fn open(
        target: &Path,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let path = Self::path(target);
        let existed = path.try_exists().map_err(storage::failure)?;
        let file = Arc::new(StagingFile(path, false));
        let result = match Self::load(file.clone(), source, check) {
            Err(error)
                if existed
                    && matches!(
                        error.code(),
                        tonic::Code::DataLoss | tonic::Code::FailedPrecondition
                    ) =>
            {
                tracing::warn!(%error, "discarding unusable replica staging database");
                Self::discard(target)?;
                Self::load(file, source, check)
            }
            result => result,
        }?;
        #[cfg(unix)]
        std::fs::File::open(target.parent().expect("replica directory"))
            .and_then(|dir| dir.sync_all())
            .map_err(storage::failure)?;
        Ok(result)
    }

    fn load(
        file: Arc<StagingFile>,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        let store = Store::open_checked(&file.0, source, check)?;
        store.init_sync_stage()?;
        let progress = store.sync_progress()?;
        // A streaming digest is session-local. Restart at a block boundary
        // while retaining verified blocks.
        store.discard_sync_blocks(&progress.incomplete, check)?;
        let complete = progress.complete.keys().cloned().collect();
        Ok(Self {
            file,
            store,
            expected: progress.complete,
            complete,
            partial: BTreeMap::new(),
            timings: BuildTimings::default(),
            last_flush: Instant::now(),
        })
    }

    pub(crate) fn has_blocks(&self) -> bool {
        !self.complete.is_empty() || !self.partial.is_empty()
    }

    pub(crate) fn flush(&mut self) -> Result<(), Status> {
        self.store.flush_sync_stage()?;
        self.last_flush = Instant::now();
        Ok(())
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
        let durable = self.last_flush.elapsed() >= STAGING_FLUSH_INTERVAL;
        let timing = self.store.write_sync_rows_with(durable, |tables| {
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
                if !page.complete && !self.partial.contains_key(&id) {
                    tables.record_block(expected, false)?;
                }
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
                    tables.record_block(expected, true)?;
                    self.complete.insert(id);
                } else if let Some(last) = page.entities.last() {
                    prefix.position =
                        Some(sync_blocks::row_position(last).map_err(Status::data_loss)?);
                }
            }
            Ok(())
        })?;
        if durable {
            self.last_flush = Instant::now();
        }
        self.timings.record_write(timing);
        Ok(self.timings)
    }

    pub(crate) fn verify(&self, ids: impl Iterator<Item = BlockId>) -> Result<(), Status> {
        if ids.into_iter().any(|id| !self.complete.contains(&id)) {
            return Err(Status::data_loss("missing complete snapshot block"));
        }
        Ok(())
    }

    pub(crate) fn prepare(
        &self,
        owner: Arc<()>,
        lease: SnapshotLease,
    ) -> Result<PreparedSnapshot, Status> {
        self.verify(self.expected.keys().cloned())?;
        Ok(PreparedSnapshot {
            sales: Default::default(),
            store: self.store.clone(),
            _file: self.file.clone(),
            owner,
            #[cfg(test)]
            timings: self.timings,
            lease: Some(lease),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{entity, order};

    fn listing(id: &str, price: &str, venue: i64) -> w::Entity {
        let mut listing = order(id, price, None);
        listing.book.as_mut().unwrap().venue_id = venue.to_string();
        entity(w::entity::Entity::Order(listing))
    }
    fn book(venue: i64) -> BlockId {
        BlockId::of_entity(&listing("listing", "1", venue)).unwrap()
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

    fn restart_fixture() -> (Vec<w::Entity>, Vec<w::Entity>) {
        let verified = (0..=crate::limits::MAX_SNAPSHOT_ROWS)
            .map(|n| listing(&format!("sale-{n:05}"), "1", 1))
            .collect();
        let interrupted = vec![listing("a", "2", 2), listing("b", "2", 2)];
        (verified, interrupted)
    }

    #[test]
    #[ignore = "subprocess for staging crash recovery"]
    fn stage_crash_child() {
        let path = PathBuf::from(std::env::var_os("MARKET_TEST_STAGE_CRASH_DB").unwrap());
        let (verified, interrupted) = restart_fixture();
        let mut stage = SyncDownload::open(&path, "restart", &|| Ok(())).unwrap();
        let mut expected = descriptors(&verified);
        expected.extend(descriptors(&interrupted));
        stage.rebase(expected, &|| Ok(())).unwrap();
        stage
            .append(&[
                page(book(1), verified, true),
                page(book(2), interrupted[..1].to_vec(), false),
            ])
            .unwrap();
        stage.flush().unwrap();
        std::process::exit(77);
    }

    #[test]
    fn crash_reuses_verified_books_and_discards_incomplete_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "staging::sync::tests::stage_crash_child",
            ])
            .env("MARKET_TEST_STAGE_CRASH_DB", &path)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(77), "{:?}", child);
        assert!(!path.exists(), "crash must not install a checkpoint");
        let (verified, interrupted) = restart_fixture();
        let mut stage = SyncDownload::open(&path, "restart", &|| Ok(())).unwrap();
        let mut expected = descriptors(&verified);
        expected.extend(descriptors(&interrupted));
        assert_eq!(
            stage.rebase(expected, &|| Ok(())).unwrap(),
            (1, verified.len() as u64)
        );
        let (missing, cursors) = stage.request([book(1), book(2)].into_iter());
        assert_eq!(missing, [book(2)]);
        assert!(cursors.is_empty());
        // The old unverified prefix was discarded, so starting at the first row is safe.
        stage.append(&[page(book(2), interrupted, true)]).unwrap();
    }

    #[test]
    fn a_busy_staging_database_is_preserved_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replica.redb");
        let stage = SyncDownload::open(&path, "retry", &|| Ok(())).unwrap();
        let pinned = stage.store.snapshot().unwrap();
        drop(stage);
        assert!(SyncDownload::open(&path, "retry", &|| Ok(())).is_err());
        assert!(SyncDownload::path(&path).exists());
        drop(pinned);
        assert!(SyncDownload::open(&path, "retry", &|| Ok(())).is_ok());
    }

    #[test]
    fn changed_prefix_is_removed_and_unchanged_prefix_can_finish_with_an_empty_frame() {
        let dir = tempfile::tempdir().unwrap();
        let mut staged =
            SyncDownload::open(&dir.path().join("replica.redb"), "retry", &|| Ok(())).unwrap();
        let old = listing("a", "1", 1);
        let changed = listing("a", "2", 1);
        let kept = listing("b", "1", 2);
        let first_book = book(1);
        let second_book = book(2);
        staged
            .rebase(descriptors(&[old.clone(), kept.clone()]), &|| Ok(()))
            .unwrap();
        staged
            .append(&[
                page(first_book.clone(), vec![old], false),
                page(second_book.clone(), vec![kept.clone()], false),
            ])
            .unwrap();

        let current = descriptors(&[changed.clone(), kept.clone()]);
        assert_eq!(staged.rebase(current.clone(), &|| Ok(())).unwrap(), (0, 1));
        let (_, resume) = staged.request([first_book.clone(), second_book.clone()].into_iter());
        assert_eq!(
            resume,
            [(
                second_book.clone(),
                sync_blocks::row_position(&kept).unwrap()
            )]
        );
        staged
            .append(&[
                page(second_book, Vec::new(), true),
                page(first_book, vec![changed], true),
            ])
            .unwrap();
        staged.verify(current.keys().cloned()).unwrap();
        assert_eq!(
            staged
                .store
                .snapshot()
                .unwrap()
                .current_manifest(None, || Ok(()))
                .unwrap(),
            current.into_values().collect::<Vec<_>>()
        );
    }
}
