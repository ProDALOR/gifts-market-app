//! Selective block downloads from one authenticated, pinned hub view.
use super::*;
use market_hub_protocol::sync_blocks::{self, BLOCKS_PER_REQUEST, BlockId};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use tokio::time::{Instant, sleep_until, timeout};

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
                .snapshot_rpc()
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
        Snapshot {
            session: self,
            blocks: ids.into(),
            stream: None,
            request_remaining: 0,
            resume_after: None,
            retry_at: None,
            retries: 0,
            retained_prefixes: resume.into_iter().collect(),
        }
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
    blocks: VecDeque<BlockId>,
    stream: Option<tonic::Streaming<w::SnapshotRows>>,
    request_remaining: usize,
    resume_after: Option<w::SnapshotRowPosition>,
    retry_at: Option<Instant>,
    retries: u32,
    retained_prefixes: BTreeMap<BlockId, w::SnapshotRowPosition>,
}
impl Snapshot {
    pub async fn next(&mut self) -> Result<Option<w::SnapshotRows>, Status> {
        // Start each timeout on demand. Time spent staging a returned page
        // cannot consume the next read's deadline.
        let limit = Duration::from_secs(10);
        loop {
            if let Some(stream) = &mut self.stream {
                let page = timeout(limit, stream.message()).await.unwrap_or_else(|_| {
                    Err(Status::deadline_exceeded("snapshot block frame timed out"))
                });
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
                return Ok(None);
            }
            if let Some(at) = self.retry_at {
                sleep_until(at).await;
                self.retry_at = None;
            }
            let count = self.prepare_request();
            let session = &self.session.0;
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
            let stream = timeout(
                limit,
                session.hub.snapshot_rpc().read_snapshot_blocks(request),
            )
            .await
            .unwrap_or_else(|_| Err(Status::deadline_exceeded("snapshot block setup timed out")));
            match stream {
                Ok(stream) => {
                    self.stream = Some(stream.into_inner());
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

    #[tokio::test]
    async fn each_retained_prefix_starts_its_own_request_in_block_order() {
        let hub =
            HubClient::new("http://127.0.0.1:50051".into(), "test.private-token".into()).unwrap();
        let session = SnapshotSession(Arc::new(PinnedSnapshot {
            hub,
            token: String::new(),
            cursor: "pinned".into(),
        }));
        let mut snapshot = session.read((1..=5).map(BlockId::Executions).collect());
        for day in [2, 4] {
            snapshot.retained_prefixes.insert(
                BlockId::Executions(day),
                w::SnapshotRowPosition {
                    key: None,
                    executed_at_ms: Some(day * sync_blocks::DAY_MS),
                },
            );
        }
        assert_eq!(snapshot.prepare_request(), 1);
        assert!(snapshot.resume_after.is_none());
        snapshot.blocks.pop_front();
        assert_eq!(snapshot.prepare_request(), 2);
        assert_eq!(
            snapshot.resume_after.as_ref().unwrap().executed_at_ms,
            Some(2 * sync_blocks::DAY_MS)
        );
        snapshot.blocks.drain(..2);
        snapshot.resume_after = None;
        assert_eq!(snapshot.prepare_request(), 2);
        assert_eq!(
            snapshot.resume_after.as_ref().unwrap().executed_at_ms,
            Some(4 * sync_blocks::DAY_MS)
        );
    }
}
