//! Paged commit log (CLOG) tracking 64-bit transaction states with disk persistence.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use scrudb_common::{DbError, Result, crc32c};

use crate::wal::TxnId;

/// Logical MVCC timestamp assigned at transaction start and commit.
pub type Timestamp = u64;

/// Number of transaction status entries stored in a single CLOG page.
pub const CLOG_ENTRIES_PER_PAGE: usize = 512;

/// Serialized size of a single CLOG entry in bytes.
///
/// Layout: `status (1B) + reserved (7B) + commit_ts (8B LE)`.
pub const CLOG_ENTRY_SIZE: usize = 16;

/// Size of the raw entry payload inside a single CLOG page (8 KiB).
pub const CLOG_PAGE_PAYLOAD_SIZE: usize = CLOG_ENTRIES_PER_PAGE * CLOG_ENTRY_SIZE;

/// Magic header bytes prefixing a persisted CLOG page file.
pub const CLOG_PAGE_MAGIC: [u8; 4] = *b"SCLG";

/// Serialized size of a persisted CLOG page file including header and CRC32C footer.
pub const CLOG_PAGE_FILE_SIZE: usize = 4 + 8 + CLOG_PAGE_PAYLOAD_SIZE + 4;

const STATUS_ACTIVE: u8 = 0;
const STATUS_COMMITTED: u8 = 1;
const STATUS_ABORTED: u8 = 2;

/// Lifecycle state of a transaction recorded in the [`CommitLog`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TxnState {
    /// Transaction is still in progress (or not yet finalized).
    #[default]
    Active,
    /// Transaction committed durably at the given commit timestamp.
    Committed(Timestamp),
    /// Transaction rolled back or was aborted by the engine.
    Aborted,
}

impl TxnState {
    /// Returns `true` if the transaction is still active.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    /// Returns `true` if the transaction has committed.
    pub const fn is_committed(self) -> bool {
        matches!(self, Self::Committed(_))
    }

    /// Returns `true` if the transaction has aborted.
    pub const fn is_aborted(self) -> bool {
        matches!(self, Self::Aborted)
    }

    /// Returns the commit timestamp if committed, otherwise `None`.
    pub const fn commit_ts(self) -> Option<Timestamp> {
        match self {
            Self::Committed(ts) => Some(ts),
            Self::Active | Self::Aborted => None,
        }
    }

    fn encode(self, out: &mut [u8]) {
        debug_assert_eq!(out.len(), CLOG_ENTRY_SIZE);
        out.fill(0);
        match self {
            Self::Active => {
                out[0] = STATUS_ACTIVE;
            }
            Self::Committed(ts) => {
                out[0] = STATUS_COMMITTED;
                out[8..16].copy_from_slice(&ts.to_le_bytes());
            }
            Self::Aborted => {
                out[0] = STATUS_ABORTED;
            }
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != CLOG_ENTRY_SIZE {
            return Err(DbError::data_corrupted(format!(
                "invalid CLOG entry length: expected {CLOG_ENTRY_SIZE}, got {}",
                bytes.len()
            )));
        }
        match bytes[0] {
            STATUS_ACTIVE => Ok(Self::Active),
            STATUS_COMMITTED => {
                let ts_bytes: [u8; 8] = bytes[8..16]
                    .try_into()
                    .map_err(|_| DbError::data_corrupted("truncated CLOG commit timestamp"))?;
                Ok(Self::Committed(u64::from_le_bytes(ts_bytes)))
            }
            STATUS_ABORTED => Ok(Self::Aborted),
            other => Err(DbError::data_corrupted(format!(
                "invalid CLOG status tag: {other}"
            ))),
        }
    }
}

/// A single in-memory CLOG page covering `CLOG_ENTRIES_PER_PAGE` consecutive transaction IDs.
#[derive(Clone, Debug)]
struct ClogPage {
    page_id: u64,
    entries: Vec<TxnState>,
    dirty: bool,
}

impl ClogPage {
    fn new(page_id: u64) -> Self {
        Self {
            page_id,
            entries: vec![TxnState::Active; CLOG_ENTRIES_PER_PAGE],
            dirty: false,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(CLOG_PAGE_FILE_SIZE);
        buf.extend_from_slice(&CLOG_PAGE_MAGIC);
        buf.extend_from_slice(&self.page_id.to_le_bytes());
        let mut slot = [0u8; CLOG_ENTRY_SIZE];
        for &state in &self.entries {
            state.encode(&mut slot);
            buf.extend_from_slice(&slot);
        }
        let checksum = crc32c(&buf);
        buf.extend_from_slice(&checksum.to_le_bytes());
        buf
    }

    fn decode(expected_page_id: u64, bytes: &[u8]) -> Result<Self> {
        if bytes.len() != CLOG_PAGE_FILE_SIZE {
            return Err(DbError::data_corrupted(format!(
                "invalid CLOG page file length: expected {CLOG_PAGE_FILE_SIZE}, got {}",
                bytes.len()
            )));
        }
        if bytes[0..4] != CLOG_PAGE_MAGIC {
            return Err(DbError::data_corrupted("invalid CLOG page magic header"));
        }
        let crc_offset = CLOG_PAGE_FILE_SIZE - 4;
        let expected_crc = u32::from_le_bytes(
            bytes[crc_offset..CLOG_PAGE_FILE_SIZE]
                .try_into()
                .map_err(|_| DbError::data_corrupted("truncated CLOG page checksum"))?,
        );
        let actual_crc = crc32c(&bytes[..crc_offset]);
        if expected_crc != actual_crc {
            return Err(DbError::data_corrupted(format!(
                "CLOG page {expected_page_id} checksum mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }
        let file_page_id = u64::from_le_bytes(
            bytes[4..12]
                .try_into()
                .map_err(|_| DbError::data_corrupted("truncated CLOG page id"))?,
        );
        if file_page_id != expected_page_id {
            return Err(DbError::data_corrupted(format!(
                "CLOG page id mismatch: expected {expected_page_id}, got {file_page_id}"
            )));
        }
        let mut entries = Vec::with_capacity(CLOG_ENTRIES_PER_PAGE);
        let mut offset = 12;
        for _ in 0..CLOG_ENTRIES_PER_PAGE {
            entries.push(TxnState::decode(&bytes[offset..offset + CLOG_ENTRY_SIZE])?);
            offset += CLOG_ENTRY_SIZE;
        }
        Ok(Self {
            page_id: file_page_id,
            entries,
            dirty: false,
        })
    }
}

/// Paged commit log tracking the state of every 64-bit [`TxnId`].
///
/// Pages are cached in memory and optionally persisted to a directory on disk
/// using CRC32C-protected page files.
#[derive(Debug)]
pub struct CommitLog {
    pages: BTreeMap<u64, ClogPage>,
    dir: Option<PathBuf>,
}

impl Default for CommitLog {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitLog {
    /// Creates an in-memory-only [`CommitLog`].
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            dir: None,
        }
    }

    /// Opens or initializes a disk-backed [`CommitLog`] rooted at `dir`.
    ///
    /// Existing page files in `dir` are loaded eagerly into the in-memory cache.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir_path = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir_path)?;

        let mut pages = BTreeMap::new();
        for entry in fs::read_dir(&dir_path)? {
            let entry = entry?;
            let path = entry.path();
            if let Some(page_id) = parse_page_filename(&path) {
                let mut file = File::open(&path)?;
                let mut buf = Vec::with_capacity(CLOG_PAGE_FILE_SIZE);
                file.read_to_end(&mut buf)?;
                let page = ClogPage::decode(page_id, &buf)?;
                pages.insert(page_id, page);
            }
        }

        Ok(Self {
            pages,
            dir: Some(dir_path),
        })
    }

    /// Returns the directory backing this commit log, if disk persistence is enabled.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Computes the `(page_id, slot_index)` for a given transaction ID.
    #[inline]
    pub const fn page_and_slot(txn_id: TxnId) -> (u64, usize) {
        let per_page = CLOG_ENTRIES_PER_PAGE as u64;
        (txn_id / per_page, (txn_id % per_page) as usize)
    }

    /// Records `state` for `txn_id` and marks its page dirty.
    pub fn set_state(&mut self, txn_id: TxnId, state: TxnState) {
        let (page_id, slot) = Self::page_and_slot(txn_id);
        let page = self
            .pages
            .entry(page_id)
            .or_insert_with(|| ClogPage::new(page_id));
        if page.entries[slot] != state {
            page.entries[slot] = state;
            page.dirty = true;
        }
    }

    /// Marks `txn_id` as [`TxnState::Active`].
    pub fn mark_active(&mut self, txn_id: TxnId) {
        self.set_state(txn_id, TxnState::Active);
    }

    /// Marks `txn_id` as [`TxnState::Committed`] at `commit_ts`.
    pub fn mark_committed(&mut self, txn_id: TxnId, commit_ts: Timestamp) {
        self.set_state(txn_id, TxnState::Committed(commit_ts));
    }

    /// Marks `txn_id` as [`TxnState::Aborted`].
    pub fn mark_aborted(&mut self, txn_id: TxnId) {
        self.set_state(txn_id, TxnState::Aborted);
    }

    /// Returns the recorded state for `txn_id`.
    ///
    /// Transactions not yet present in the cache default to [`TxnState::Active`].
    pub fn get_state(&self, txn_id: TxnId) -> TxnState {
        let (page_id, slot) = Self::page_and_slot(txn_id);
        self.pages
            .get(&page_id)
            .map(|page| page.entries[slot])
            .unwrap_or(TxnState::Active)
    }

    /// Returns the number of cached pages currently held in memory.
    pub fn cached_page_count(&self) -> usize {
        self.pages.len()
    }

    /// Returns the number of dirty pages awaiting flush to disk.
    pub fn dirty_page_count(&self) -> usize {
        self.pages.values().filter(|page| page.dirty).count()
    }

    /// Flushes a single page to disk if it is dirty and persistence is configured.
    ///
    /// Returns `Ok(true)` if the page was written, or `Ok(false)` if clean or absent.
    pub fn flush_page(&mut self, page_id: u64) -> Result<bool> {
        let Some(dir) = self.dir.clone() else {
            return Ok(false);
        };
        let Some(page) = self.pages.get_mut(&page_id) else {
            return Ok(false);
        };
        if !page.dirty {
            return Ok(false);
        }
        persist_page_atomic(&dir, page)?;
        page.dirty = false;
        Ok(true)
    }

    /// Flushes all dirty pages to disk using atomic temp-file writes and `sync_all`.
    ///
    /// Returns the number of pages flushed. For in-memory commit logs this is a no-op
    /// returning `Ok(0)`.
    pub fn flush(&mut self) -> Result<usize> {
        let Some(dir) = self.dir.clone() else {
            return Ok(0);
        };
        let mut flushed = 0usize;
        for page in self.pages.values_mut() {
            if page.dirty {
                persist_page_atomic(&dir, page)?;
                page.dirty = false;
                flushed += 1;
            }
        }
        Ok(flushed)
    }

    /// Removes cached pages (and their backing files, if any) strictly older than
    /// the page containing `min_txn_id`.
    ///
    /// Returns the number of pages removed.
    pub fn truncate_before(&mut self, min_txn_id: TxnId) -> Result<usize> {
        let (min_page_id, _) = Self::page_and_slot(min_txn_id);
        let to_remove: Vec<u64> = self
            .pages
            .keys()
            .copied()
            .filter(|&pid| pid < min_page_id)
            .collect();
        let count = to_remove.len();
        for pid in to_remove {
            self.pages.remove(&pid);
            if let Some(dir) = &self.dir {
                let path = clog_page_path(dir, pid);
                if path.exists() {
                    fs::remove_file(path)?;
                }
            }
        }
        Ok(count)
    }
}

/// Returns the filesystem path for a persisted CLOG page.
pub fn clog_page_path(dir: &Path, page_id: u64) -> PathBuf {
    dir.join(format!("clog_{page_id:08}.pg"))
}

fn parse_page_filename(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix("clog_")?.strip_suffix(".pg")?;
    rest.parse::<u64>().ok()
}

fn persist_page_atomic(dir: &Path, page: &ClogPage) -> Result<()> {
    let target = clog_page_path(dir, page.page_id);
    let tmp = dir.join(format!("clog_{:08}.pg.tmp", page.page_id));
    let encoded = page.encode();
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clog_tracks_states_across_pages() {
        let mut clog = CommitLog::new();
        assert_eq!(clog.get_state(1), TxnState::Active);

        clog.mark_committed(1, 10);
        clog.mark_aborted(2);
        let far_txn = (CLOG_ENTRIES_PER_PAGE as u64) * 3 + 7;
        clog.mark_committed(far_txn, 42);

        assert_eq!(clog.get_state(1), TxnState::Committed(10));
        assert_eq!(clog.get_state(2), TxnState::Aborted);
        assert_eq!(clog.get_state(3), TxnState::Active);
        assert_eq!(clog.get_state(far_txn), TxnState::Committed(42));
        assert_eq!(clog.cached_page_count(), 2);
        assert_eq!(clog.dirty_page_count(), 2);
    }

    #[test]
    fn clog_disk_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "scrudb_clog_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);

        {
            let mut clog = CommitLog::open(&dir).expect("open clog");
            clog.mark_committed(1, 100);
            clog.mark_aborted(2);
            clog.mark_committed(CLOG_ENTRIES_PER_PAGE as u64 + 5, 250);
            let flushed = clog.flush().expect("flush clog");
            assert_eq!(flushed, 2);
            assert_eq!(clog.dirty_page_count(), 0);
        }

        {
            let clog = CommitLog::open(&dir).expect("reopen clog");
            assert_eq!(clog.get_state(1), TxnState::Committed(100));
            assert_eq!(clog.get_state(2), TxnState::Aborted);
            assert_eq!(
                clog.get_state(CLOG_ENTRIES_PER_PAGE as u64 + 5),
                TxnState::Committed(250)
            );
            assert_eq!(clog.get_state(99), TxnState::Active);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
