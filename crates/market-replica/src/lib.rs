//! Protocol-native, disposable read replica. No hub implementation dependencies.
mod active_recovery;
pub mod archive;
mod entity_changes;
pub use entity_changes::{ChangeCheckpoint, EntityChange, EntityChanges};
mod book_index;
pub use book_index::OrderBookSnapshot;
mod limits;
mod query;
mod ranking;
mod read_options;
mod reader;
pub use limits::{READ_LIMITS, ReadLimits};
pub use read_options::{AttributeMatch, ReadOptions};
mod range;
#[cfg(test)]
mod range_tests;
mod read_key;
pub use range::{KeyRange, RangeRequest, ReadBatch, ReadEntry, ReadSnapshotLease};
pub use types::Sort;
mod revisions;
pub use revisions::{DirectoryRevision, MetadataDependencies, MetadataRevision, ReadRevision};
mod replication;
mod runtime;
mod snapshot_history;
pub use replication::ReplicationWorker;
pub use runtime::ReplicaRuntime;
pub use snapshot_history::{
    SnapshotError, SnapshotHistoryConfig, SnapshotHistoryTask, SnapshotIdentity, SnapshotPolicy,
    SnapshotRead,
};
mod pending_history;
mod persistence;
mod staging;
mod state;
mod storage;
#[cfg(test)]
mod test_support;
pub use staging::{PreparedSnapshot, SnapshotBuilder, SnapshotJournal};
mod types;
use market_hub_protocol::wire as w;
use serde::{Deserialize, Serialize};
use state::State;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, Weak},
    time::{Duration, Instant},
};
use storage::{Snapshot, Store};
use tokio::sync::watch;
use tonic::Status;

pub fn now() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    Starting,
    Syncing,
    Live,
    Stale,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    pub ready: bool,
    pub state: SyncState,
    pub updated_at: Option<i64>,
    /// Active orders can be live while execution history catches up.
    pub active_live: bool,
    pub archive: Option<ArchiveProgress>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveProgress {
    pub downloaded_rows: u64,
    pub total_rows: u64,
    pub earliest_available_at: Option<i64>,
}
#[derive(Clone)]
pub struct ReadResult {
    pub page: w::Page,
    pub sync: SyncStatus,
}
#[derive(Clone)]
struct ReplicaView {
    change_sequence: u64,
    revisions: revisions::Revisions,
    state: State,
    history: Option<Snapshot>,
    cursor: String,
    updated_at: Option<i64>,
}
impl ReplicaView {
    fn execution_snapshot(&self) -> Result<&Snapshot, Status> {
        self.history.as_ref().ok_or_else(|| {
            Status::failed_precondition("this snapshot includes only asks and catalog")
        })
    }
}
struct RetainedView {
    archive_fence: archive::Fence,
    view: Arc<ReplicaView>,
    until: Instant,
}
type SnapshotViews = Mutex<BTreeMap<String, RetainedView>>;

struct PinnedRead {
    view: Arc<ReplicaView>,
    status: SyncStatus,
    status_updates: std::sync::OnceLock<watch::Sender<SyncStatus>>,
    changed: std::sync::OnceLock<watch::Sender<u64>>,
    views: std::sync::OnceLock<Arc<SnapshotViews>>,
}

struct ReadState {
    published: RwLock<Published>,
    status: watch::Sender<SyncStatus>,
    changed: watch::Sender<u64>,
    views: Arc<SnapshotViews>,
}
#[derive(Default)]
struct ObservationChannels {
    archive: std::sync::OnceLock<Arc<dyn archive::ExecutionArchive>>,
    history: snapshot_history::History,
    entity_changes: entity_changes::ChangeStream,
}
#[derive(Clone)]
enum ReadSource {
    Live(Arc<ReadState>),
    Pinned(Arc<PinnedRead>),
}
#[derive(Default)]
struct Published {
    complete: Option<Arc<ReplicaView>>,
    active: Option<Arc<ReplicaView>>,
}
impl Published {
    fn visible(&self) -> Option<&Arc<ReplicaView>> {
        self.active.as_ref().or(self.complete.as_ref())
    }
}
#[derive(Default)]
enum PublicationState {
    #[default]
    Current,
    Repairing,
    Uncertain,
    UncertainCheckpoint,
    Prepared {
        view: Arc<ReplicaView>,
        data_changed: bool,
        changes: Option<EntityChanges>,
    },
}
#[derive(Default, PartialEq, Eq)]
enum ActivityObservation {
    #[default]
    Live,
    CatchingUp,
    ResetPending,
}
/// Read-only access to immutable views published by synchronization.
#[derive(Clone)]
pub struct ReplicaReader {
    archive_fence: archive::Fence,
    source: ReadSource,
    cancelled: tokio_util::sync::CancellationToken,
    observations: Arc<ObservationChannels>,
}
/// Exclusive, non-cloneable mutation engine, owned by synchronization.
/// Cloning a `ReplicaReader` never grants this capability.
pub struct ReplicaWriter {
    path: PathBuf,
    source: String,
    staging: Weak<()>,
    owner: Arc<()>,
    store: Store,
    reader: ReplicaReader,
    publication: PublicationState,
    activity_observation: ActivityObservation,
    sync_manifest: Option<CachedManifest>,
    sync_download: Option<staging::SyncDownload>,
    pending_directory_sync: Option<std::fs::File>,
    persistence: Option<persistence::Persistence>,
    #[cfg(test)]
    fail_publish_once: bool,
    #[cfg(test)]
    small_index_batches: bool,
    // Keep this last: release writer admission after database/publication handles.
    // The lock file itself is never renamed or deleted with a database generation.
    _directory_lock: std::fs::File,
}
struct CachedManifest {
    change_sequence: Option<u64>,
    blocks: ManifestBlocks,
}
enum ManifestBlocks {
    Current(Vec<w::SnapshotBlock>),
    Complete(Arc<[w::SnapshotBlock]>),
}
impl ReplicaWriter {
    pub fn open(directory: &Path, source: &str) -> Result<Self, Status> {
        Self::open_checked(directory, source, &|| Ok(()))
    }
    fn open_checked(
        directory: &Path,
        source: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<Self, Status> {
        check()?;
        std::fs::create_dir_all(directory).map_err(storage::failure)?;
        let directory_lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("replica.lock"))
            .map_err(storage::failure)?;
        directory_lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                Status::failed_precondition("replica data directory already has a writer")
            }
            std::fs::TryLockError::Error(error) => storage::failure(error),
        })?;
        let path = directory.join("replica.redb");
        check()?;
        let store = Store::open_checked(&path, source, check)?;
        check()?;
        staging::discard_interrupted(directory, check)?;
        let history = store.snapshot()?;
        let storage::Checkpoint { cursor, updated_at } = history.checkpoint()?;
        let mut sync_manifest = None;
        let published = if cursor.is_empty() {
            None
        } else {
            let restored = history.restore_with_manifest(check)?;
            let state = restored.state;
            sync_manifest = restored.current_blocks.map(|blocks| CachedManifest {
                change_sequence: Some(0),
                blocks: ManifestBlocks::Current(blocks),
            });
            let started = std::time::Instant::now();
            tracing::info!("rebuilding replica revision indexes");
            let revisions = revisions::Revisions::replaced_checked(None, &state, check)?;
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis(),
                "replica revision indexes restored"
            );
            Some(Arc::new(ReplicaView {
                change_sequence: 0,
                revisions,
                state,
                history: Some(history),
                cursor,
                updated_at,
            }))
        };
        check()?;
        let ready = published.is_some();
        let (status, _) = watch::channel(SyncStatus {
            ready,
            state: if ready {
                SyncState::Stale
            } else {
                SyncState::Starting
            },
            updated_at,
            active_live: false,
            archive: None,
        });
        let (changed, _) = watch::channel(0);
        let replica = ReplicaReader {
            archive_fence: Default::default(),
            source: ReadSource::Live(Arc::new(ReadState {
                published: RwLock::new(Published {
                    complete: published,
                    active: None,
                }),
                status,
                changed,
                views: Default::default(),
            })),
            cancelled: tokio_util::sync::CancellationToken::new(),
            observations: Default::default(),
        };
        Ok(Self {
            path,
            source: source.into(),
            staging: Weak::new(),
            owner: Arc::new(()),
            store,
            reader: replica,
            publication: PublicationState::Current,
            activity_observation: ActivityObservation::Live,
            sync_manifest,
            sync_download: None,
            pending_directory_sync: None,
            persistence: None,
            #[cfg(test)]
            fail_publish_once: false,
            #[cfg(test)]
            small_index_batches: false,
            _directory_lock: directory_lock,
        })
    }
}
impl ReplicaReader {
    /// Attach request cancellation without changing the live or pinned view.
    pub fn with_cancellation(&self, cancelled: tokio_util::sync::CancellationToken) -> Self {
        Self {
            cancelled,
            ..self.clone()
        }
    }
    pub(crate) fn cancellation_token(&self) -> &tokio_util::sync::CancellationToken {
        &self.cancelled
    }
    pub fn check_cancelled(&self) -> Result<(), Status> {
        if self.cancelled.is_cancelled() {
            Err(Status::cancelled("Market read cancelled"))
        } else {
            Ok(())
        }
    }
    /// Pin one published view for a short, compound read without blocking synchronization.
    pub fn snapshot(&self) -> Result<Self, Status> {
        self.snapshot_if_published()?
            .ok_or_else(|| Status::unavailable("market replica is loading"))
    }

    /// Pin the visible view, including an active Watch projection during archive repair.
    pub fn snapshot_if_published(&self) -> Result<Option<Self>, Status> {
        match self.source {
            ReadSource::Pinned(_) => {
                self.check_cancelled()?;
                Ok(Some(self.clone()))
            }
            ReadSource::Live(_) => Ok(self.published_view()?.map(|view| self.pin(view))),
        }
    }

    fn live_state(&self) -> &ReadState {
        match &self.source {
            ReadSource::Live(state) => state,
            ReadSource::Pinned(_) => unreachable!("publication requires a live reader"),
        }
    }
    /// Retain active partitions for one collection/currency, without the full replica view.
    pub fn order_book_snapshot(
        &self,
        collection: &str,
        currency: &str,
        mode: w::OrderMode,
    ) -> Result<OrderBookSnapshot, Status> {
        self.check_cancelled()?;
        if collection.is_empty()
            || currency.is_empty()
            || !matches!(mode, w::OrderMode::Ask | w::OrderMode::Bid)
        {
            return Err(Status::invalid_argument("active book scope required"));
        }
        let scope = query::Scope::try_from(w::Scope {
            item_type_id: Some(collection.into()),
            currency_id: Some(currency.into()),
            modes: vec![mode as i32],
            ..Default::default()
        })?;
        let view = self.view()?;
        if mode == w::OrderMode::Bid && view.history.is_none() {
            return Err(Status::failed_precondition(
                "this snapshot does not include bids",
            ));
        }
        Ok(OrderBookSnapshot::new(view.state.books(), scope))
    }
    fn pin(&self, view: Arc<ReplicaView>) -> Self {
        if let ReadSource::Pinned(pinned) = &self.source
            && Arc::ptr_eq(&pinned.view, &view)
        {
            return self.clone();
        }
        let status = self.status_for(&view);
        Self {
            archive_fence: Default::default(),
            source: ReadSource::Pinned(Arc::new(PinnedRead {
                view,
                status,
                status_updates: Default::default(),
                changed: Default::default(),
                views: Default::default(),
            })),
            cancelled: self.cancelled.clone(),
            observations: self.observations.clone(),
        }
    }

    pub fn status(&self) -> SyncStatus {
        match &self.source {
            ReadSource::Pinned(pinned) => pinned.status.clone(),
            ReadSource::Live(state) => state.status.borrow().clone(),
        }
    }
    fn update_archive_progress(&self, archive: Option<ArchiveProgress>) {
        self.live_state().status.send_if_modified(|status| {
            if status.archive == archive {
                return false;
            }
            status.archive = archive;
            true
        });
    }
    fn status_for(&self, view: &ReplicaView) -> SyncStatus {
        let mut status = self.status();
        status.ready = true;
        status.updated_at = view.updated_at;
        status
    }
    /// Monotonic data generation within this replica reader's lifetime.
    /// A pinned reader retains its sequence across updates and dataset replacement.
    pub fn generation(&self) -> Result<u64, Status> {
        Ok(self.view()?.revisions.sequence)
    }
    pub fn changes(&self) -> watch::Receiver<u64> {
        match &self.source {
            ReadSource::Pinned(pinned) => pinned
                .changed
                .get_or_init(|| watch::channel(0).0)
                .subscribe(),
            ReadSource::Live(state) => state.changed.subscribe(),
        }
    }
    fn view(&self) -> Result<Arc<ReplicaView>, Status> {
        self.published_view()?
            .ok_or_else(|| Status::unavailable("market replica is loading"))
    }
    fn published_view(&self) -> Result<Option<Arc<ReplicaView>>, Status> {
        self.check_cancelled()?;
        if let ReadSource::Pinned(pinned) = &self.source {
            return Ok(Some(pinned.view.clone()));
        }
        Ok(self
            .live_state()
            .published
            .read()
            .map_err(storage::failure)?
            .visible()
            .cloned())
    }
    fn complete_view(&self) -> Result<Option<Arc<ReplicaView>>, Status> {
        self.check_cancelled()?;
        if let ReadSource::Pinned(pinned) = &self.source {
            return Ok(Some(pinned.view.clone()));
        }
        Ok(self
            .live_state()
            .published
            .read()
            .map_err(storage::failure)?
            .complete
            .clone())
    }
    fn notify_changed(&self) {
        self.live_state()
            .changed
            .send_modify(|value| *value = value.wrapping_add(1));
    }
    fn snapshot_views(&self) -> &Arc<SnapshotViews> {
        match &self.source {
            ReadSource::Pinned(pinned) => pinned.views.get_or_init(Default::default),
            ReadSource::Live(state) => &state.views,
        }
    }

    fn expire(&self) {
        let views = match &self.source {
            ReadSource::Pinned(pinned) => pinned.views.get(),
            ReadSource::Live(state) => Some(&state.views),
        };
        if let Some(views) = views
            && let Ok(mut views) = views.lock()
        {
            views.retain(|_, v| v.until > Instant::now());
        }
    }
    pub fn books(&self, after: Option<w::BookKey>, limit: usize) -> Result<w::BooksPage, Status> {
        if limit == 0 || limit > 500 {
            return Err(Status::invalid_argument("invalid page size"));
        }
        Ok(self.view()?.state.books().page(after, limit))
    }
}

impl ReplicaWriter {
    pub fn reader(&self) -> ReplicaReader {
        self.reader.clone()
    }
    pub fn cursor(&self) -> Result<String, Status> {
        self.store.cursor()
    }
    fn resume_cursor(&mut self) -> Result<String, Status> {
        self.sync_promoted_directory()?;
        if let Err(error) = self.finish_persistence() {
            tracing::warn!(%error, "recovering replica from its durable checkpoint");
            self.publication = PublicationState::Uncertain;
        }
        if let PublicationState::Prepared { view, .. } = &self.publication {
            let cursor = view.cursor.clone();
            let availability = self.reader.status().state;
            self.publish_prepared(availability)?;
            return Ok(cursor);
        }
        if matches!(
            self.publication,
            PublicationState::Uncertain | PublicationState::Repairing
        ) {
            self.store.recover_repair()?;
            if matches!(self.publication, PublicationState::Repairing) {
                self.publication = PublicationState::Current;
            }
        }
        let history = self.store.snapshot()?;
        let checkpoint = history.checkpoint()?;
        let previous = self.reader.complete_view()?;
        if previous.is_none() && checkpoint.cursor.is_empty() {
            self.publication = PublicationState::Current;
            return Ok(checkpoint.cursor);
        }
        if matches!(self.publication, PublicationState::UncertainCheckpoint) {
            let cursor = checkpoint.cursor.clone();
            if previous.as_ref().is_some_and(|view| {
                view.cursor == checkpoint.cursor && view.updated_at == checkpoint.updated_at
            }) {
                self.publication = PublicationState::Current;
            } else {
                let availability = self.reader.status().state;
                self.publish_sync_checkpoint(history, checkpoint, previous, availability)?;
            }
            return Ok(cursor);
        }
        if matches!(self.publication, PublicationState::Uncertain)
            || previous
                .as_ref()
                .is_none_or(|previous| previous.cursor != checkpoint.cursor)
        {
            let cursor = checkpoint.cursor.clone();
            let state = history.state()?;
            let availability = self.reader.status().state;
            self.install_state(history, state, checkpoint, availability)?;
            return Ok(cursor);
        }
        Ok(checkpoint.cursor)
    }
    pub fn expire_views(&self) {
        self.reader.expire();
    }
    /// Build a local fixture through the same snapshot installation code.
    #[doc(hidden)]
    pub fn begin_snapshot(&mut self) -> Result<SnapshotBuilder, Status> {
        let lease = self.begin_sync_journal()?;
        SnapshotBuilder::open(&self.path, &self.source, self.owner.clone(), lease)
    }
    fn begin_sync_journal(&mut self) -> Result<staging::SnapshotLease, Status> {
        if self.staging.upgrade().is_some() {
            return Err(Status::failed_precondition(
                "a replica snapshot is already being built",
            ));
        }
        if !matches!(self.publication, PublicationState::Current) {
            self.resume_cursor()?;
        }
        let token = Arc::new(());
        let lease = staging::SnapshotLease::open(&self.path, token.clone())?;
        self.staging = Arc::downgrade(&token);
        Ok(lease)
    }

    fn discard_sync_download(&mut self) {
        self.sync_download = None;
        if let Err(error) = staging::SyncDownload::discard(&self.path) {
            tracing::warn!(%error, "could not remove completed replica staging database");
        }
    }

    fn flush_sync_download(&mut self) -> Result<(), Status> {
        let result = self
            .sync_download
            .as_mut()
            .map_or(Ok(()), |stage| stage.flush());
        if result.is_err() {
            // Reopen at the last committed transaction after an uncertain flush.
            self.sync_download = None;
        }
        result
    }
    fn local_sync_manifest(
        &mut self,
        check: impl Fn() -> Result<(), Status>,
    ) -> Result<Arc<[w::SnapshotBlock]>, Status> {
        let view = self.reader.complete_view()?;
        let change_sequence = view.as_ref().map(|view| view.change_sequence);
        let cached = self
            .sync_manifest
            .as_ref()
            .filter(|cached| cached.change_sequence == change_sequence);
        let blocks: Arc<[w::SnapshotBlock]> = match cached.map(|cached| &cached.blocks) {
            Some(ManifestBlocks::Complete(blocks)) => return Ok(blocks.clone()),
            Some(ManifestBlocks::Current(blocks)) => {
                let mut blocks = blocks.clone();
                if self.reader.archive().is_none() {
                    blocks.extend(self.store.snapshot()?.execution_blocks(true, check)?);
                }
                blocks.into()
            }
            None if self.reader.archive().is_some() => self
                .store
                .snapshot()?
                .current_manifest(view.as_deref().map(|view| &view.state), check)?
                .into(),
            None => self
                .store
                .snapshot()?
                .blocks_with_state(view.as_deref().map(|view| &view.state), check)?
                .into(),
        };
        self.sync_manifest = Some(CachedManifest {
            change_sequence,
            blocks: ManifestBlocks::Complete(blocks.clone()),
        });
        Ok(blocks)
    }
    fn advance_sync_checkpoint(
        &mut self,
        cursor: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.finish_persistence()?;
        let previous = self.reader.complete_view()?;
        check()?;
        if let Err(error) = self.store.apply(std::iter::empty(), Some(cursor)) {
            if error.commit_attempted {
                self.publication = PublicationState::UncertainCheckpoint;
            }
            return Err(error.status);
        }
        self.publication = PublicationState::UncertainCheckpoint;
        let history = self.store.snapshot()?;
        let checkpoint = history.checkpoint()?;
        self.publish_sync_checkpoint(history, checkpoint, previous, self.watch_availability())
    }
    fn publish_sync_checkpoint(
        &mut self,
        history: Snapshot,
        checkpoint: storage::Checkpoint,
        previous: Option<Arc<ReplicaView>>,
        availability: SyncState,
    ) -> Result<(), Status> {
        let Some(previous) = previous else {
            return self.install_state(history, State::default(), checkpoint, availability);
        };
        self.reader.expire();
        let view = Arc::new(ReplicaView {
            state: previous.state.clone(),
            revisions: previous.revisions.reset_dataset(),
            change_sequence: previous
                .change_sequence
                .checked_add(1)
                .expect("change sequence exhausted"),
            history: Some(history),
            cursor: checkpoint.cursor,
            updated_at: checkpoint.updated_at,
        });
        self.publish(view, availability, true)
    }
    fn repair_base(&self) -> Result<State, Status> {
        Ok(self
            .reader
            .complete_view()?
            .map(|base| base.state.clone())
            .unwrap_or_default())
    }
    fn publish_repair(&mut self, state: State) -> Result<(), Status> {
        let history = self.store.snapshot()?;
        let checkpoint = history.checkpoint()?;
        self.install_state(history, state, checkpoint, self.watch_availability())
    }
    fn begin_active_repair(
        &mut self,
        staged: &Snapshot,
        replace: &std::collections::BTreeSet<market_hub_protocol::sync_blocks::BlockId>,
        cursor: String,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(storage::SnapshotRepair, active_recovery::ActiveRecovery), Status> {
        self.finish_persistence()?;
        let previous = self.reader.complete_view()?;
        let base = previous
            .as_ref()
            .map_or_else(State::default, |view| view.state.clone());
        self.publication = PublicationState::Repairing;
        let repair = self
            .store
            .begin_snapshot_repair(staged, replace, base, check)?;
        let active = active_recovery::ActiveRecovery::new(
            self.reader(),
            previous.as_deref(),
            repair.state.clone(),
            repair.previous.clone(),
            cursor,
            check,
        )?;
        Ok((repair, active))
    }
    fn finish_active_repair(
        &mut self,
        repair: storage::SnapshotRepair,
        snapshot: &PreparedSnapshot,
        replace: &std::collections::BTreeSet<market_hub_protocol::sync_blocks::BlockId>,
        cursor: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.validate_snapshot_owner(snapshot)?;
        let staged = snapshot.store.snapshot()?;
        self.publication = PublicationState::Uncertain;
        let state = self.store.finish_snapshot_repair(
            repair,
            &staged,
            replace,
            cursor,
            &snapshot.verified_days,
            check,
        )?;
        self.publish_repair(state)
    }
    fn repair_snapshot(
        &mut self,
        snapshot: &mut PreparedSnapshot,
        replace: &std::collections::BTreeSet<market_hub_protocol::sync_blocks::BlockId>,
        cursor: &str,
        check: &impl Fn() -> Result<(), Status>,
    ) -> Result<(), Status> {
        self.validate_snapshot_owner(snapshot)?;
        self.finish_persistence()?;
        let staged = snapshot.store.snapshot()?;
        // A failed commit may have changed the durable checkpoint. Resume
        // reconciles it before issuing another Watch request.
        self.publication = PublicationState::Uncertain;
        let base = self.repair_base()?;
        let state = self.store.repair_snapshot(
            &staged,
            replace,
            cursor,
            base,
            &snapshot.verified_days,
            check,
        )?;
        self.publish_repair(state)
    }

    fn validate_snapshot_owner(&self, snapshot: &PreparedSnapshot) -> Result<(), Status> {
        if !Arc::ptr_eq(&snapshot.owner, &self.owner) {
            return Err(Status::failed_precondition(
                "snapshot belongs to another replica or source",
            ));
        }
        Ok(())
    }

    /// Install a complete local fixture through the same canonical repair transaction.
    #[doc(hidden)]
    pub fn install_snapshot(&mut self, mut snapshot: PreparedSnapshot) -> Result<(), Status> {
        self.validate_snapshot_owner(&snapshot)?;
        self.resume_cursor()?;
        let cursor = snapshot.store.cursor()?;
        let base = self.repair_base()?;
        let replace = self
            .store
            .snapshot()?
            .blocks_with_state(Some(&base), || Ok(()))?
            .into_iter()
            .map(|block| {
                market_hub_protocol::sync_blocks::BlockId::try_from(
                    block.id.as_ref().expect("generated block ID"),
                )
                .map_err(Status::data_loss)
            })
            .collect::<Result<_, _>>()?;
        self.repair_snapshot(&mut snapshot, &replace, &cursor, &|| Ok(()))
    }
}

impl ReplicaWriter {
    pub fn mark(&self, state: SyncState) {
        if self.reader.live_state().status.send_if_modified(|status| {
            if status.active_live && state == SyncState::Live {
                return false;
            }
            let clear_archive = state == SyncState::Live && status.archive.is_some();
            if status.state == state && !clear_archive {
                return false;
            }
            if clear_archive {
                status.archive = None;
            }
            status.state = state;
            true
        }) {
            self.notify_changed();
        }
    }
    fn notify_changed(&self) {
        self.reader.notify_changed();
    }
    #[cfg(test)]
    fn install(&mut self, store: Store) -> Result<(), Status> {
        let history = store.snapshot()?;
        let checkpoint = history.checkpoint()?;
        let state = history.state()?;
        self.install_state(history, state, checkpoint, SyncState::Live)
    }
    fn install_state(
        &mut self,
        history: Snapshot,
        state: State,
        checkpoint: storage::Checkpoint,
        availability: SyncState,
    ) -> Result<(), Status> {
        let view = self.replacement_view(history, state, checkpoint);
        self.publish(view, availability, true)
    }
    fn replacement_view(
        &self,
        history: Snapshot,
        state: State,
        checkpoint: storage::Checkpoint,
    ) -> Arc<ReplicaView> {
        self.reader.expire();
        let previous = self.reader.complete_view().ok().flatten();
        let revisions = revisions::Revisions::replaced(previous.as_deref(), &state);
        Arc::new(ReplicaView {
            change_sequence: previous.map_or(0, |previous| {
                previous
                    .change_sequence
                    .checked_add(1)
                    .expect("change sequence exhausted")
            }),
            revisions,
            state,
            history: Some(history),
            cursor: checkpoint.cursor,
            updated_at: checkpoint.updated_at,
        })
    }
    pub fn apply(&mut self, batch: w::Batch) -> Result<(), Status> {
        self.apply_batches(std::borrow::Cow::Owned(vec![batch]), false)
    }
    #[cfg(test)]
    fn apply_deliveries(&mut self, batches: &[w::Batch]) -> Result<(), Status> {
        self.apply_batches(std::borrow::Cow::Borrowed(batches), false)
    }
    /// Called on the replica storage worker. The current delivery stays owned
    /// while admitted writes drain, independently of Watch intake and journaling.
    fn apply_upstream(&mut self, batches: Vec<w::Batch>) -> Result<(), Status> {
        self.apply_batches(std::borrow::Cow::Owned(batches), true)
    }
    fn begin_watch_catch_up(&mut self) {
        self.activity_observation = ActivityObservation::CatchingUp;
    }
    fn watch_availability(&self) -> SyncState {
        if self.activity_observation == ActivityObservation::Live {
            SyncState::Live
        } else {
            SyncState::Syncing
        }
    }
    fn finish_watch_catch_up(&mut self) -> Result<(), Status> {
        if self.activity_observation == ActivityObservation::ResetPending {
            let checkpoint = self.reader.view()?.change_checkpoint();
            let _ = self
                .reader
                .observations
                .entity_changes
                .0
                .send(EntityChanges::Reset { checkpoint });
            tracing::info!(
                sequence = checkpoint.sequence,
                "activity reset coalesced during Watch catch-up"
            );
        }
        self.activity_observation = ActivityObservation::Live;
        Ok(())
    }
    fn apply_batches(
        &mut self,
        batches: std::borrow::Cow<'_, [w::Batch]>,
        wait_for_persistence: bool,
    ) -> Result<(), Status> {
        self.poll_persistence()?;
        let last = batches
            .last()
            .ok_or_else(|| Status::data_loss("missing replication delivery"))?;
        if batches.iter().any(|batch| batch.cursor.is_empty()) {
            return Err(Status::data_loss("empty replication checkpoint"));
        }
        if !matches!(self.publication, PublicationState::Current) {
            self.resume_cursor()?;
        }
        self.reader.expire();
        let previous = self.complete_view()?;
        if last.cursor == previous.cursor && batches.iter().all(|batch| batch.changes.is_empty()) {
            self.mark(self.watch_availability());
            return Ok(());
        }
        let weight = persistence::Persistence::weight(&batches)?;
        let previous = if wait_for_persistence
            && self
                .persistence
                .as_ref()
                .is_some_and(|persistence| !persistence.has_capacity(weight))
        {
            self.wait_for_persistence_capacity(weight)?;
            // Waiting can merge a durable base into the same logical view.
            self.complete_view()?
        } else {
            previous
        };
        let changes = || batches.iter().flat_map(|batch| &batch.changes);
        let mut state = previous.state.clone();
        let mut transitions = (!self.reader.live_state().status.borrow().active_live
            && self.activity_observation != ActivityObservation::ResetPending
            && self.reader.observations.entity_changes.0.receiver_count() > 0)
            .then(entity_changes::Changes::default);
        if let Some(transitions) = &mut transitions {
            for change in changes() {
                transitions.apply(&mut state, change)?;
            }
        } else {
            state.apply(changes())?;
        }
        if self.persistence.is_none() {
            self.persistence = Some(persistence::Persistence::new(self.store.clone())?);
        }
        let sequence = self
            .persistence
            .as_ref()
            .expect("persistence")
            .next_sequence()?;
        let external = self.reader.archive().is_some();
        let (history, history_changed) = if external {
            previous.execution_snapshot()?.with_recent(changes())
        } else {
            previous.execution_snapshot()?.stage(sequence, changes())?
        };
        let revisions =
            previous
                .revisions
                .updated(&previous.state, &state, changes(), history_changed)?;
        let data_changed = revisions.sequence != previous.revisions.sequence;
        let view = Arc::new(ReplicaView {
            change_sequence: previous
                .change_sequence
                .checked_add(1)
                .ok_or_else(|| Status::out_of_range("change sequence exhausted"))?,
            revisions,
            state,
            history: Some(history),
            cursor: last.cursor.clone(),
            updated_at: Some(now()),
        });
        let mut batches = batches.into_owned();
        if external && history_changed {
            archive::keep_active_mutations(&mut batches)?;
        }
        self.persistence
            .as_mut()
            .expect("persistence")
            .submit(batches, weight)?;
        let mut transitions =
            transitions.and_then(|changes| changes.finish(view.change_checkpoint()));
        if matches!(transitions, Some(EntityChanges::Reset { .. })) {
            if self.activity_observation == ActivityObservation::CatchingUp {
                self.activity_observation = ActivityObservation::ResetPending;
                transitions = None;
            } else {
                entity_changes::warn_overflow();
            }
        }
        self.publish_changes(view, self.watch_availability(), data_changed, transitions)
    }
    fn wait_for_persistence_capacity(&mut self, weight: u32) -> Result<(), Status> {
        let started = std::time::Instant::now();
        while !self
            .persistence
            .as_ref()
            .expect("persistence")
            .has_capacity(weight)
        {
            let completion = self
                .persistence
                .as_ref()
                .expect("persistence")
                .wait_completed();
            let completion = completion.inspect_err(|_| {
                self.publication = PublicationState::Uncertain;
                self.mark(SyncState::Stale);
            })?;
            self.storage_completed(completion)?;
        }
        let waiting = started.elapsed();
        if waiting >= std::time::Duration::from_secs(1) {
            tracing::info!(
                wait_ms = waiting.as_millis(),
                delivery_bytes = weight,
                "replica upstream application waited for persistence"
            );
        }
        Ok(())
    }

    fn storage_completed(&mut self, completed: persistence::Completed) -> Result<(), Status> {
        let base = match &completed.snapshot {
            Ok(base) => base,
            Err(error) => {
                self.publication = PublicationState::Uncertain;
                self.mark(SyncState::Stale);
                tracing::error!(%error,"replica background persistence failed");
                return Err(error.clone());
            }
        };
        if let PublicationState::Prepared { view, .. } = &mut self.publication {
            *view = Arc::new(ReplicaView {
                history: Some(
                    view.execution_snapshot()?
                        .persisted(base, completed.sequence)?,
                ),
                ..view.as_ref().clone()
            });
        } else if matches!(self.publication, PublicationState::Current) {
            let previous = self.complete_view()?;
            let view = Arc::new(ReplicaView {
                history: Some(
                    previous
                        .execution_snapshot()?
                        .persisted(base, completed.sequence)?,
                ),
                ..previous.as_ref().clone()
            });
            let old = self
                .reader
                .live_state()
                .published
                .write()
                .map_err(storage::failure)?
                .complete
                .replace(view);
            drop(old);
        }
        Ok(())
    }
    fn poll_persistence(&mut self) -> Result<(), Status> {
        while let Some(completed) = self
            .persistence
            .as_ref()
            .map(|persistence| persistence.completed())
            .transpose()
            .inspect_err(|_| {
                self.publication = PublicationState::Uncertain;
                self.mark(SyncState::Stale);
            })?
            .flatten()
        {
            self.storage_completed(completed)?;
        }
        Ok(())
    }
    fn finish_persistence(&mut self) -> Result<(), Status> {
        if let Some(persistence) = &mut self.persistence {
            persistence.finish();
        }
        let result = self.poll_persistence();
        self.persistence.take();
        result
    }
    fn publish(
        &mut self,
        view: Arc<ReplicaView>,
        availability: SyncState,
        data_changed: bool,
    ) -> Result<(), Status> {
        // Arc retention does not copy state. Retry this exact view and its scoped
        // revisions if publication fails, instead of rebuilding the dataset.
        // With external sales there is no intermediate active projection.
        // Pin the catalog here so Feed cannot skip journal events while rebasing.
        let changes = Some(
            if self.reader.archive().is_some()
                && self.reader.observations.entity_changes.0.receiver_count() > 0
            {
                EntityChanges::baseline(&view)
            } else {
                EntityChanges::Reset {
                    checkpoint: view.change_checkpoint(),
                }
            },
        );
        self.publish_changes(view, availability, data_changed, changes)
    }
    fn publish_changes(
        &mut self,
        view: Arc<ReplicaView>,
        availability: SyncState,
        data_changed: bool,
        changes: Option<EntityChanges>,
    ) -> Result<(), Status> {
        self.publication = PublicationState::Prepared {
            view,
            data_changed,
            changes,
        };
        self.publish_prepared(availability)
    }
    fn publish_prepared(&mut self, availability: SyncState) -> Result<(), Status> {
        let PublicationState::Prepared {
            view,
            data_changed,
            changes,
        } = &mut self.publication
        else {
            return Err(Status::failed_precondition("no prepared publication"));
        };
        let view = view.clone();
        let data_changed = *data_changed;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_publish_once) {
            return Err(Status::unavailable("test publication failure"));
        }
        let updated_at = view.updated_at;
        let (old, projected) = {
            let mut published = self
                .reader
                .live_state()
                .published
                .write()
                .map_err(storage::failure)?;
            (published.complete.replace(view), published.active.is_some())
        };
        let changes = changes.take();
        self.publication = PublicationState::Current;
        self.sync_manifest = None;
        if projected {
            return Ok(());
        }
        let mut availability_changed = false;
        self.reader.live_state().status.send_if_modified(|old| {
            let status = SyncStatus {
                ready: true,
                archive: if availability == SyncState::Live {
                    None
                } else {
                    old.archive
                },
                state: availability,
                updated_at,
                active_live: false,
            };
            availability_changed = old.ready != status.ready || old.state != status.state;
            if *old == status {
                return false;
            }
            *old = status;
            true
        });
        if data_changed || availability_changed {
            self.notify_changed();
        }
        if let Some(changes) = changes {
            if matches!(
                changes,
                EntityChanges::Reset { .. } | EntityChanges::Baseline { .. }
            ) && self.activity_observation == ActivityObservation::ResetPending
            {
                // A reconciled replacement already establishes the new baseline.
                self.activity_observation = ActivityObservation::CatchingUp;
            }
            // A failed publication retains this exact batch. Successful retries emit once.
            let _ = self.reader.observations.entity_changes.0.send(changes);
        }
        // Readers must not wait on the retirement of the previous roots.
        drop(old);
        Ok(())
    }
    fn complete_view(&self) -> Result<Arc<ReplicaView>, Status> {
        self.reader
            .complete_view()?
            .ok_or_else(|| Status::unavailable("market replica is loading"))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod benchmarks;

mod blocking;
mod execution;
mod initial_install;
pub use execution::{ReadBudget, ReadExecutor, ReadPermit, ReadRuntime};
pub mod catalog_read;

#[cfg(test)]
mod query_benchmark;

pub use read_key::{ReadPosition, SnapshotId};

impl ReplicaReader {
    pub fn status_updates(&self) -> watch::Receiver<SyncStatus> {
        match &self.source {
            ReadSource::Pinned(pinned) => pinned
                .status_updates
                .get_or_init(|| watch::channel(pinned.status.clone()).0)
                .subscribe(),
            ReadSource::Live(state) => state.status.subscribe(),
        }
    }
}

#[cfg(test)]
mod bootstrap_benchmark;

#[cfg(test)]
mod live_update_benchmark;

#[cfg(test)]
mod snapshot_recovery_tests;

impl Drop for ReplicaWriter {
    fn drop(&mut self) {
        if let Err(error) = self.finish_persistence() {
            tracing::warn!(%error, "replica persistence shutdown failed");
        }
    }
}
