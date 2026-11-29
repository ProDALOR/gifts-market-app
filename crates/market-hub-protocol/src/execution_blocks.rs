//! Versioned fingerprints of chronological execution blocks.
use crate::wire::ExecutionBlock;
use sha2::{Digest, Sha256};

pub const VERSION: u32 = 1;
pub const DAY_MS: i64 = 86_400_000;
pub const MAX_DAYS: usize = 8192;

pub fn day(time_ms: i64) -> i64 {
    time_ms.div_euclid(DAY_MS)
}

/// Feed deterministic protobuf Order bytes in (time, venue, ID) order.
pub struct BlockDigest {
    utc_day: i64,
    hash: Sha256,
    rows: u64,
    bytes: u64,
}
impl BlockDigest {
    pub fn new(utc_day: i64) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"market-execution-day-v1");
        hash.update(utc_day.to_be_bytes());
        Self {
            utc_day,
            hash,
            rows: 0,
            bytes: 0,
        }
    }
    pub fn push(&mut self, payload: &[u8]) {
        self.hash.update((payload.len() as u64).to_be_bytes());
        self.hash.update(payload);
        self.rows += 1;
        self.bytes += payload.len() as u64;
    }
    pub fn finish(self) -> ExecutionBlock {
        ExecutionBlock {
            utc_day: self.utc_day,
            rows: self.rows,
            bytes: self.bytes,
            digest: self.hash.finalize().to_vec(),
        }
    }
}

/// Collect ascending UTC days without holding their rows.
#[derive(Default)]
pub struct ManifestBuilder {
    blocks: Vec<ExecutionBlock>,
    current: Option<BlockDigest>,
}
impl ManifestBuilder {
    pub fn push(&mut self, time_ms: i64, payload: &[u8]) -> bool {
        let utc_day = day(time_ms);
        if self
            .current
            .as_ref()
            .is_some_and(|block| block.utc_day != utc_day)
        {
            if self.blocks.len() + 1 >= MAX_DAYS {
                return false;
            }
            self.blocks.push(self.current.take().unwrap().finish());
        }
        self.current
            .get_or_insert_with(|| BlockDigest::new(utc_day))
            .push(payload);
        true
    }
    pub fn finish(mut self) -> Vec<ExecutionBlock> {
        if let Some(block) = self.current {
            self.blocks.push(block.finish());
        }
        self.blocks
    }
}
