//! Selective block downloads from one authenticated, pinned hub view.
use super::*;
use market_hub_protocol::sync_blocks::{self, BLOCKS_PER_REQUEST, BlockId};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::Arc,
};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

impl HubClient {
    pub async fn open_snapshot(&self) -> Result<SnapshotSession, Status> {
        let session = tokio::time::timeout(
            Duration::from_secs(10),
            self.rpc().open_snapshot(self.request(w::Empty {})),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("snapshot session setup timed out"))??
        .into_inner();
        let pinned = SnapshotSession(Arc::new(PinnedSnapshot {
            hub: self.clone(),
            token: session.token,
            cursor: session.cursor,
        }));
        if pinned.0.cursor.is_empty() || pinned.0.token.is_empty() {
            return Err(Status::data_loss("invalid snapshot session"));
        }
        Ok(pinned)
    }
}

#[derive(Clone)]
pub struct SnapshotSession(Arc<PinnedSnapshot>);

struct PinnedSnapshot {
    hub: HubClient,
    token: String,
    cursor: String,
}
impl SnapshotSession {
    pub fn cursor(&self) -> &str {
        &self.0.cursor
    }

    pub async fn manifest(&self) -> Result<w::SnapshotManifest, Status> {
        let mut stream = timeout(
            Duration::from_secs(10),
            self.0
                .hub
                .history_rpc()
                .max_decoding_message_size(sync_blocks::MANIFEST_FRAME_BYTES)
                .get_snapshot_manifest(self.0.hub.request(w::SnapshotToken {
                    token: self.0.token.clone(),
                })),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("snapshot manifest setup timed out"))??
        .into_inner();
        let mut blocks = Vec::new();
        let mut previous = None;
        let mut complete = false;
        let mut wait = Duration::from_secs(180);
        while let Some(frame) = timeout(wait, stream.message())
            .await
            .map_err(|_| Status::deadline_exceeded("snapshot manifest frame timed out"))??
        {
            if complete {
                return Err(Status::data_loss("invalid snapshot manifest frames"));
            }
            if frame.cursor != self.0.cursor {
                return Err(Status::data_loss("snapshot manifest checkpoint changed"));
            }
            if frame.version != sync_blocks::VERSION {
                return Err(Status::failed_precondition(
                    "unsupported snapshot manifest version",
                ));
            }
            for block in frame.blocks {
                let id = block
                    .id
                    .as_ref()
                    .ok_or_else(|| Status::data_loss("missing snapshot block ID"))?;
                let id = BlockId::try_from(id).map_err(Status::data_loss)?;
                if previous.as_ref().is_some_and(|previous| previous >= &id) {
                    return Err(Status::data_loss(
                        "snapshot manifest blocks are out of order",
                    ));
                }
                previous = Some(id);
                blocks.push(block);
            }
            complete = frame.complete;
            wait = Duration::from_secs(10);
        }
        if !complete {
            return Err(Status::data_loss("snapshot manifest ended early"));
        }
        Ok(w::SnapshotManifest {
            cursor: self.0.cursor.clone(),
            version: sync_blocks::VERSION,
            blocks,
            complete,
        })
    }

    pub fn read(self, ids: Vec<BlockId>) -> Snapshot {
        self.read_resuming(ids, [])
    }

    pub fn read_resuming(
        self,
        mut ids: Vec<BlockId>,
        resume: impl IntoIterator<Item = (BlockId, w::SnapshotRowPosition)>,
    ) -> Snapshot {
        ids.sort_unstable();
        let (history, current) = ids
            .into_iter()
            .partition(|id| matches!(id, BlockId::Executions(_)));
        let mut snapshot = Snapshot {
            session: self,
            current: Lane::new(current, false),
            history: Lane::new(history, true),
            paused_at: None,
        };
        for (block, position) in resume {
            let lane = if matches!(block, BlockId::Executions(_)) {
                &mut snapshot.history
            } else {
                &mut snapshot.current
            };
            lane.retained_prefixes.insert(block, position);
        }
        snapshot
    }
}
impl Drop for PinnedSnapshot {
    fn drop(&mut self) {
        if !self.token.is_empty()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let hub = self.hub.clone();
            let token = std::mem::take(&mut self.token);
            runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    hub.rpc()
                        .close_snapshot(hub.request(w::SnapshotToken { token })),
                )
                .await;
            });
        }
    }
}

pub struct Snapshot {
    session: SnapshotSession,
    current: Lane,
    history: Lane,
    paused_at: Option<Instant>,
}
impl Snapshot {
    pub async fn next(&mut self) -> Result<Option<w::SnapshotRows>, Status> {
        self.resume_deadlines(Instant::now());
        while !self.current.ended || !self.history.ended {
            let page = tokio::select! {
                page = self.current.next(&self.session.0), if !self.current.ended => page?,
                page = self.history.next(&self.session.0), if !self.history.ended => page?,
            };
            if page.is_some() {
                self.paused_at = Some(Instant::now());
                return Ok(page);
            }
        }
        Ok(None)
    }

    fn resume_deadlines(&mut self, now: Instant) {
        if let Some(paused_at) = self.paused_at.take() {
            let paused = now.saturating_duration_since(paused_at);
            for lane in [&mut self.current, &mut self.history] {
                if let Some(deadline) = &mut lane.deadline {
                    *deadline += paused;
                }
            }
        }
    }
}

type BlockStream = tonic::Streaming<w::SnapshotRows>;
type OpenStream = Pin<Box<dyn Future<Output = Result<BlockStream, Status>> + Send>>;

struct Lane {
    blocks: VecDeque<BlockId>,
    opening: Option<OpenStream>,
    stream: Option<BlockStream>,
    request_remaining: usize,
    resume_after: Option<w::SnapshotRowPosition>,
    deadline: Option<Instant>,
    retry_at: Option<Instant>,
    retries: u32,
    ended: bool,
    history: bool,
    retained_prefixes: BTreeMap<BlockId, w::SnapshotRowPosition>,
}
impl Lane {
    fn new(blocks: VecDeque<BlockId>, history: bool) -> Self {
        Self {
            opening: None,
            stream: None,
            request_remaining: 0,
            resume_after: None,
            deadline: None,
            retry_at: None,
            retries: 0,
            ended: blocks.is_empty(),
            blocks,
            history,
            retained_prefixes: BTreeMap::new(),
        }
    }

    async fn next(&mut self, session: &PinnedSnapshot) -> Result<Option<w::SnapshotRows>, Status> {
        loop {
            if let Some(stream) = &mut self.stream {
                let deadline = *self
                    .deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
                let page = timeout_at(deadline, stream.message())
                    .await
                    .unwrap_or_else(|_| {
                        Err(Status::deadline_exceeded("snapshot block frame timed out"))
                    });
                self.deadline = None;
                match page {
                    Ok(Some(page)) => {
                        self.accept_page(&page)?;
                        if !page.entities.is_empty() || page.complete {
                            return Ok(Some(page));
                        }
                    }
                    Ok(None) if self.request_remaining != 0 => {
                        return Err(Status::data_loss("snapshot block stream ended early"));
                    }
                    Ok(None) => self.stream = None,
                    Err(error) => self.retry(error)?,
                }
                continue;
            }
            if self.blocks.is_empty() {
                self.ended = true;
                return Ok(None);
            }
            if let Some(at) = self.retry_at {
                sleep_until(at).await;
                self.retry_at = None;
            }
            let count = self.prepare_request();
            // A ready frame on the other connection can interrupt this poll.
            // Keep the pending RPC so the next poll resumes the same request.
            let opening = self.opening.get_or_insert_with(|| {
                let request = session.hub.request(w::SnapshotBlocksRequest {
                    token: session.token.clone(),
                    blocks: self
                        .blocks
                        .iter()
                        .take(count)
                        .cloned()
                        .map(Into::into)
                        .collect(),
                    resume_after: self.resume_after.clone(),
                });
                let mut rpc = if self.history {
                    session.hub.history_rpc()
                } else {
                    session.hub.current_rpc()
                };
                Box::pin(async move {
                    rpc.read_snapshot_blocks(request)
                        .await
                        .map(tonic::Response::into_inner)
                })
            });
            let deadline = *self
                .deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
            let stream = timeout_at(deadline, opening).await.unwrap_or_else(|_| {
                Err(Status::deadline_exceeded("snapshot block setup timed out"))
            });
            self.deadline = None;
            self.opening = None;
            match stream {
                Ok(stream) => {
                    self.stream = Some(stream);
                    self.request_remaining = count;
                }
                Err(error) => self.retry(error)?,
            }
        }
    }

    fn prepare_request(&mut self) -> usize {
        let Some(first) = self.blocks.front() else {
            return 0;
        };
        if let Some(prefix) = self.retained_prefixes.remove(first) {
            self.resume_after = Some(prefix);
        }
        // The wire cursor applies only to the first block. Open another
        // request before a later block with its own retained prefix.
        1 + self
            .blocks
            .iter()
            .skip(1)
            .take(BLOCKS_PER_REQUEST - 1)
            .take_while(|id| !self.retained_prefixes.contains_key(*id))
            .count()
    }

    fn accept_page(&mut self, page: &w::SnapshotRows) -> Result<(), Status> {
        let id = page
            .block
            .as_ref()
            .ok_or_else(|| Status::data_loss("snapshot frame has no block ID"))?;
        let id = BlockId::try_from(id).map_err(Status::data_loss)?;
        if self.request_remaining == 0 || self.blocks.front() != Some(&id) {
            return Err(Status::data_loss(
                "snapshot frame is outside its requested block",
            ));
        }
        if let (Some(after), Some(first)) = (&self.resume_after, page.entities.first()) {
            let first = sync_blocks::row_position(first).map_err(Status::data_loss)?;
            if sync_blocks::row_order(&first) <= sync_blocks::row_order(after) {
                return Err(Status::data_loss("snapshot block repeated an accepted row"));
            }
        }
        if page.complete {
            self.blocks.pop_front();
            self.request_remaining -= 1;
            self.resume_after = None;
            self.retries = 0;
        } else if let Some(last) = page.entities.last() {
            self.resume_after = Some(sync_blocks::row_position(last).map_err(Status::data_loss)?);
        }
        Ok(())
    }

    fn retry(&mut self, error: Status) -> Result<(), Status> {
        if !matches!(
            error.code(),
            tonic::Code::Unavailable
                | tonic::Code::DeadlineExceeded
                | tonic::Code::ResourceExhausted
        ) || self.retries >= 3
        {
            return Err(error);
        }
        self.stream = None;
        self.retries += 1;
        self.retry_at = Some(Instant::now() + Duration::from_millis(250 * u64::from(self.retries)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_retained_prefix_starts_its_own_request_in_block_order() {
        let blocks = (1..=5).map(BlockId::Executions).collect();
        let mut lane = Lane::new(blocks, true);
        for day in [2, 4] {
            lane.retained_prefixes.insert(
                BlockId::Executions(day),
                w::SnapshotRowPosition {
                    key: None,
                    executed_at_ms: Some(day * sync_blocks::DAY_MS),
                },
            );
        }
        assert_eq!(lane.prepare_request(), 1);
        assert!(lane.resume_after.is_none());
        lane.blocks.pop_front();
        assert_eq!(lane.prepare_request(), 2);
        assert_eq!(
            lane.resume_after.as_ref().unwrap().executed_at_ms,
            Some(2 * sync_blocks::DAY_MS)
        );
        lane.blocks.drain(..2);
        lane.resume_after = None;
        assert_eq!(lane.prepare_request(), 2);
        assert_eq!(
            lane.resume_after.as_ref().unwrap().executed_at_ms,
            Some(4 * sync_blocks::DAY_MS)
        );
    }

    #[tokio::test]
    async fn staging_backpressure_pauses_read_deadlines_but_not_retry_backoff() {
        let hub =
            HubClient::new("http://127.0.0.1:50051".into(), "test.private-token".into()).unwrap();
        let session = SnapshotSession(Arc::new(PinnedSnapshot {
            hub,
            token: String::new(),
            cursor: "pinned".into(),
        }));
        let mut snapshot = session.read(vec![BlockId::Catalog, BlockId::Executions(1)]);
        let paused_at = Instant::now();
        let pending_deadline = paused_at + Duration::from_secs(1);
        snapshot.paused_at = Some(paused_at);
        snapshot.history.deadline = Some(pending_deadline);
        snapshot.current.retry_at = Some(pending_deadline);
        let resumed = paused_at + Duration::from_secs(60);
        snapshot.resume_deadlines(resumed);
        assert_eq!(
            snapshot.history.deadline,
            Some(resumed + Duration::from_secs(1))
        );
        assert_eq!(snapshot.current.retry_at, Some(pending_deadline));
    }
}
