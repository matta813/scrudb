//! Compact Free Space Map (FSM) tracking approximate free bytes per heap page.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use scrudb_common::{DbError, Result};

use crate::page::PageId;

/// Resolution of each FSM bucket in bytes (`255 * 32 = 8160` bytes coverage).
pub const FSM_BUCKET_BYTES: usize = 32;

/// Magic header bytes for persisted FSM snapshots.
const FSM_MAGIC: [u8; 4] = *b"SFSM";

/// Current binary format version for persisted FSM snapshots.
const FSM_VERSION: u32 = 1;

/// Compact per-page free-space directory using 1 byte (`u8`) per page.
///
/// Each bucket stores `free_bytes / 32` rounded down so [`Self::find_page`] is
/// conservative and avoids false positives where a page has slightly less space
/// than requested.
#[derive(Clone, Debug, Default)]
pub struct FreeSpaceMap {
    buckets: Vec<u8>,
    hint: usize,
}

impl FreeSpaceMap {
    /// Creates an empty [`FreeSpaceMap`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`FreeSpaceMap`] preallocated for `capacity` pages.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buckets: Vec::with_capacity(capacity),
            hint: 0,
        }
    }

    /// Converts an exact `free_bytes` count into a conservative `u8` bucket.
    pub fn encode_bucket(free_bytes: usize) -> u8 {
        (free_bytes / FSM_BUCKET_BYTES).min(u8::MAX as usize) as u8
    }

    /// Converts a `u8` bucket back into its lower-bound byte count.
    pub fn decode_bucket(bucket: u8) -> usize {
        (bucket as usize) * FSM_BUCKET_BYTES
    }

    /// Returns the minimum bucket guaranteed to hold `min_bytes`.
    fn required_bucket(min_bytes: usize) -> u8 {
        min_bytes.div_ceil(FSM_BUCKET_BYTES).min(u8::MAX as usize) as u8
    }

    /// Records the approximate free space available on `page_id`.
    pub fn update(&mut self, page_id: PageId, free_bytes: usize) {
        let idx = page_id as usize;
        if idx >= self.buckets.len() {
            self.buckets.resize(idx + 1, 0);
        }
        self.buckets[idx] = Self::encode_bucket(free_bytes);
    }

    /// Returns the raw bucket value stored for `page_id` (0 if unknown).
    pub fn get_bucket(&self, page_id: PageId) -> u8 {
        self.buckets.get(page_id as usize).copied().unwrap_or(0)
    }

    /// Returns the conservative lower-bound free bytes stored for `page_id`.
    pub fn get(&self, page_id: PageId) -> usize {
        Self::decode_bucket(self.get_bucket(page_id))
    }

    /// Finds a page with at least `min_bytes` of free space, if one exists.
    pub fn find_page(&mut self, min_bytes: usize) -> Option<PageId> {
        let len = self.buckets.len();
        if len == 0 {
            return None;
        }
        let target = Self::required_bucket(min_bytes);
        let start = self.hint % len;

        for offset in 0..len {
            let idx = (start + offset) % len;
            if self.buckets[idx] >= target {
                self.hint = idx;
                return Some(idx as PageId);
            }
        }
        None
    }

    /// Returns the number of tracked pages.
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// Returns `true` if no pages are tracked.
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Serializes the FSM to a portable binary format.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.buckets.len());
        out.extend_from_slice(&FSM_MAGIC);
        out.extend_from_slice(&FSM_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.buckets.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.buckets);
        out
    }

    /// Deserializes an FSM from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            return Err(DbError::data_corrupted("FSM snapshot truncated"));
        }
        if bytes[..4] != FSM_MAGIC {
            return Err(DbError::data_corrupted("invalid FSM magic header"));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FSM_VERSION {
            return Err(DbError::data_corrupted(format!(
                "unsupported FSM version: {version}"
            )));
        }
        let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        if bytes.len() != 12 + count {
            return Err(DbError::data_corrupted("FSM payload length mismatch"));
        }
        Ok(Self {
            buckets: bytes[12..].to_vec(),
            hint: 0,
        })
    }

    /// Atomically persists the FSM snapshot to `path` via write + fsync + rename.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("fsm.tmp");
        let bytes = self.to_bytes();
        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Loads an FSM snapshot previously saved with [`Self::save_to_file`].
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_find_and_round_trip() {
        let mut fsm = FreeSpaceMap::new();
        fsm.update(0, 100);
        fsm.update(1, 2048);
        fsm.update(2, 64);

        assert_eq!(fsm.find_page(500), Some(1));
        assert_eq!(fsm.find_page(4096), None);
        assert_eq!(fsm.get(1), 2048);

        let encoded = fsm.to_bytes();
        let decoded = FreeSpaceMap::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded.get(0), fsm.get(0));
        assert_eq!(decoded.get(1), fsm.get(1));
        assert_eq!(decoded.get(2), fsm.get(2));
    }

    #[test]
    fn persist_and_load_file() {
        let path = std::env::temp_dir().join(format!("scrudb_fsm_test_{}.fsm", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut fsm = FreeSpaceMap::new();
        fsm.update(0, 4000);
        fsm.update(3, 128);
        fsm.save_to_file(&path).unwrap();

        let loaded = FreeSpaceMap::load_from_file(&path).unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(
            loaded.get(0),
            FreeSpaceMap::decode_bucket(FreeSpaceMap::encode_bucket(4000))
        );
        assert_eq!(loaded.get(2), 0);
        assert_eq!(loaded.get(3), 128);

        let _ = std::fs::remove_file(&path);
    }
}
