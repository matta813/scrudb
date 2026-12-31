//! Fuzzy checkpoint records and atomic master-record persistence.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use scrudb_common::{Crc32cHasher, DbError, Result};

use crate::page::PageId;
use crate::wal::{Lsn, TxnId, WalRecordType, WalWriter};

/// Magic signature identifying a serialized [`CheckpointRecord`].
pub const CHECKPOINT_MAGIC: [u8; 8] = *b"SCRUDBCP";

/// Magic signature identifying a persisted [`MasterRecord`].
pub const MASTER_RECORD_MAGIC: [u8; 8] = *b"SCRUDBMR";

/// Default filename for the master record storing the latest checkpoint LSN.
pub const MASTER_RECORD_FILENAME: &str = "wal_master.bin";

/// Entry in the active transaction table (ATT) captured by a checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActiveTxnEntry {
    /// Transaction identifier.
    pub txn_id: TxnId,
    /// Most recent LSN written by this transaction.
    pub last_lsn: Lsn,
}

/// Entry in the dirty page table (DPT) captured by a checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirtyPageEntry {
    /// Dirty page identifier.
    pub page_id: PageId,
    /// Earliest LSN that made this page dirty since its last flush (`recLSN`).
    pub rec_lsn: Lsn,
}

/// Snapshot of active transactions and dirty pages written during a fuzzy checkpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckpointRecord {
    /// LSN assigned to this checkpoint record.
    pub checkpoint_lsn: Lsn,
    /// Earliest LSN from which redo must start (minimum `rec_lsn` across dirty pages).
    pub redo_lsn: Lsn,
    /// Wall-clock timestamp in milliseconds since UNIX epoch.
    pub timestamp_ms: u64,
    /// Active (in-flight) transactions at checkpoint time.
    pub active_txns: Vec<ActiveTxnEntry>,
    /// Dirty pages in the buffer pool at checkpoint time.
    pub dirty_pages: Vec<DirtyPageEntry>,
}

impl CheckpointRecord {
    /// Serializes this checkpoint record into a CRC32C-protected byte buffer.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&CHECKPOINT_MAGIC);
        out.extend_from_slice(&self.checkpoint_lsn.to_le_bytes());
        out.extend_from_slice(&self.redo_lsn.to_le_bytes());
        out.extend_from_slice(&self.timestamp_ms.to_le_bytes());
        out.extend_from_slice(&(self.active_txns.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.dirty_pages.len() as u32).to_le_bytes());

        for txn in &self.active_txns {
            out.extend_from_slice(&txn.txn_id.to_le_bytes());
            out.extend_from_slice(&txn.last_lsn.to_le_bytes());
        }
        for page in &self.dirty_pages {
            out.extend_from_slice(&page.page_id.to_le_bytes());
            out.extend_from_slice(&page.rec_lsn.to_le_bytes());
        }

        let mut hasher = Crc32cHasher::new();
        hasher.update(&out);
        out.extend_from_slice(&hasher.finalize().to_le_bytes());
        out
    }

    /// Decodes and validates a [`CheckpointRecord`] from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 44 {
            return Err(DbError::data_corrupted("checkpoint record too short"));
        }
        let body_len = bytes.len() - 4;
        let (body, crc_bytes) = bytes.split_at(body_len);
        let expected_crc = read_u32_le(crc_bytes, 0)?;

        let mut hasher = Crc32cHasher::new();
        hasher.update(body);
        if hasher.finalize() != expected_crc {
            return Err(DbError::data_corrupted("checkpoint record CRC32C mismatch"));
        }

        let magic = body
            .get(0..8)
            .ok_or_else(|| DbError::data_corrupted("checkpoint missing magic"))?;
        if magic != CHECKPOINT_MAGIC {
            return Err(DbError::data_corrupted("checkpoint magic mismatch"));
        }

        let checkpoint_lsn = read_u64_le(body, 8)?;
        let redo_lsn = read_u64_le(body, 16)?;
        let timestamp_ms = read_u64_le(body, 24)?;
        let txn_count = read_u32_le(body, 32)? as usize;
        let page_count = read_u32_le(body, 36)? as usize;

        let mut offset = 40usize;
        let mut active_txns = Vec::with_capacity(txn_count);
        for _ in 0..txn_count {
            let txn_id = read_u64_le(body, offset)?;
            let last_lsn = read_u64_le(body, offset + 8)?;
            offset += 16;
            active_txns.push(ActiveTxnEntry { txn_id, last_lsn });
        }

        let mut dirty_pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            let page_id = read_u32_le(body, offset)?;
            let rec_lsn = read_u64_le(body, offset + 4)?;
            offset += 12;
            dirty_pages.push(DirtyPageEntry { page_id, rec_lsn });
        }

        if offset != body.len() {
            return Err(DbError::data_corrupted(
                "checkpoint record has unexpected trailing bytes",
            ));
        }

        Ok(Self {
            checkpoint_lsn,
            redo_lsn,
            timestamp_ms,
            active_txns,
            dirty_pages,
        })
    }
}

/// Incremental builder for fuzzy checkpoints tracking ATT and DPT state.
#[derive(Clone, Debug, Default)]
pub struct FuzzyCheckpointBuilder {
    active_txns: BTreeMap<TxnId, Lsn>,
    dirty_pages: BTreeMap<PageId, Lsn>,
}

impl FuzzyCheckpointBuilder {
    /// Creates an empty [`FuzzyCheckpointBuilder`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks a transaction as active at `lsn`.
    pub fn record_begin(&mut self, txn_id: TxnId, lsn: Lsn) {
        self.active_txns.insert(txn_id, lsn);
    }

    /// Updates the latest LSN observed for an active transaction.
    pub fn record_txn_lsn(&mut self, txn_id: TxnId, lsn: Lsn) {
        self.active_txns
            .entry(txn_id)
            .and_modify(|prev| *prev = (*prev).max(lsn))
            .or_insert(lsn);
    }

    /// Removes a committed transaction from the active transaction table.
    pub fn record_commit(&mut self, txn_id: TxnId) {
        self.active_txns.remove(&txn_id);
    }

    /// Removes an aborted transaction from the active transaction table.
    pub fn record_abort(&mut self, txn_id: TxnId) {
        self.active_txns.remove(&txn_id);
    }

    /// Marks `page_id` as dirty at `lsn`, preserving its earliest `rec_lsn`.
    pub fn record_dirty_page(&mut self, page_id: PageId, lsn: Lsn) {
        self.dirty_pages.entry(page_id).or_insert(lsn);
    }

    /// Removes a page from the dirty page table after it has been flushed to storage.
    pub fn mark_page_flushed(&mut self, page_id: PageId) {
        self.dirty_pages.remove(&page_id);
    }

    /// Builds a [`CheckpointRecord`] snapshot for the given `checkpoint_lsn` and timestamp.
    pub fn build(&self, checkpoint_lsn: Lsn, timestamp_ms: u64) -> CheckpointRecord {
        let active_txns: Vec<ActiveTxnEntry> = self
            .active_txns
            .iter()
            .map(|(&txn_id, &last_lsn)| ActiveTxnEntry { txn_id, last_lsn })
            .collect();
        let dirty_pages: Vec<DirtyPageEntry> = self
            .dirty_pages
            .iter()
            .map(|(&page_id, &rec_lsn)| DirtyPageEntry { page_id, rec_lsn })
            .collect();
        let redo_lsn = dirty_pages
            .iter()
            .map(|d| d.rec_lsn)
            .min()
            .unwrap_or(checkpoint_lsn);

        CheckpointRecord {
            checkpoint_lsn,
            redo_lsn,
            timestamp_ms,
            active_txns,
            dirty_pages,
        }
    }

    /// Appends a [`WalRecordType::Checkpoint`] entry to `writer`, flushes it, and returns the record.
    pub fn write_to_wal(
        &self,
        writer: &mut WalWriter,
        timestamp_ms: u64,
    ) -> Result<CheckpointRecord> {
        let checkpoint_lsn = writer.next_lsn();
        let record = self.build(checkpoint_lsn, timestamp_ms);
        let payload = record.encode();
        let assigned_lsn =
            writer.append(WalRecordType::Checkpoint, 0, 0, 0, timestamp_ms, payload)?;
        writer.flush_and_sync()?;
        debug_assert_eq!(assigned_lsn, checkpoint_lsn);
        Ok(record)
    }
}

/// Persistent pointer to the most recent completed checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MasterRecord {
    /// LSN of the last completed checkpoint record.
    pub last_checkpoint_lsn: Lsn,
    /// Minimum redo LSN from that checkpoint.
    pub redo_lsn: Lsn,
    /// Wall-clock timestamp in milliseconds when the checkpoint completed.
    pub timestamp_ms: u64,
}

impl MasterRecord {
    /// Creates a [`MasterRecord`] referencing the given [`CheckpointRecord`].
    pub const fn from_checkpoint(cp: &CheckpointRecord) -> Self {
        Self {
            last_checkpoint_lsn: cp.checkpoint_lsn,
            redo_lsn: cp.redo_lsn,
            timestamp_ms: cp.timestamp_ms,
        }
    }

    /// Serializes this master record with a trailing CRC32C checksum.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(36);
        out.extend_from_slice(&MASTER_RECORD_MAGIC);
        out.extend_from_slice(&self.last_checkpoint_lsn.to_le_bytes());
        out.extend_from_slice(&self.redo_lsn.to_le_bytes());
        out.extend_from_slice(&self.timestamp_ms.to_le_bytes());
        let mut hasher = Crc32cHasher::new();
        hasher.update(&out);
        out.extend_from_slice(&hasher.finalize().to_le_bytes());
        out
    }

    /// Decodes and verifies a [`MasterRecord`] produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 36 {
            return Err(DbError::data_corrupted("master record invalid length"));
        }
        let (body, crc_bytes) = bytes.split_at(32);
        let expected_crc = read_u32_le(crc_bytes, 0)?;
        let mut hasher = Crc32cHasher::new();
        hasher.update(body);
        if hasher.finalize() != expected_crc {
            return Err(DbError::data_corrupted("master record CRC32C mismatch"));
        }
        if &body[0..8] != MASTER_RECORD_MAGIC.as_slice() {
            return Err(DbError::data_corrupted("master record magic mismatch"));
        }
        Ok(Self {
            last_checkpoint_lsn: read_u64_le(body, 8)?,
            redo_lsn: read_u64_le(body, 16)?,
            timestamp_ms: read_u64_le(body, 24)?,
        })
    }
}

/// Atomically persists a [`MasterRecord`] to `dir/wal_master.bin` via write-sync-rename.
pub fn save_master_record(dir: &Path, record: &MasterRecord) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let target = dir.join(MASTER_RECORD_FILENAME);
    let tmp = dir.join(format!("{MASTER_RECORD_FILENAME}.tmp"));

    let mut file = File::create(&tmp)?;
    file.write_all(&record.encode())?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp, &target)?;
    if let Ok(dir_file) = File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(target)
}

/// Loads `dir/wal_master.bin` if present, returning `Ok(None)` if no master record exists yet.
pub fn load_master_record(dir: &Path) -> Result<Option<MasterRecord>> {
    let target = dir.join(MASTER_RECORD_FILENAME);
    if !target.exists() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(&target)?.read_to_end(&mut bytes)?;
    Ok(Some(MasterRecord::decode(&bytes)?))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| DbError::data_corrupted("unexpected EOF reading u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| DbError::data_corrupted("unexpected EOF reading u64"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_roundtrip_and_redo_lsn() {
        let mut builder = FuzzyCheckpointBuilder::new();
        builder.record_begin(10, 5);
        builder.record_dirty_page(2, 6);
        builder.record_dirty_page(2, 9); // must preserve earlier rec_lsn = 6
        builder.record_dirty_page(4, 8);
        builder.record_begin(11, 7);
        builder.record_commit(10);

        let cp = builder.build(12, 1_000);
        assert_eq!(cp.redo_lsn, 6);
        assert_eq!(
            cp.active_txns,
            vec![ActiveTxnEntry {
                txn_id: 11,
                last_lsn: 7
            }]
        );
        assert_eq!(cp.dirty_pages.len(), 2);

        let encoded = cp.encode();
        let decoded = CheckpointRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, cp);

        let mut bad = encoded;
        bad[0] ^= 0x01;
        assert!(CheckpointRecord::decode(&bad).is_err());
    }

    #[test]
    fn master_record_atomic_persistence() {
        let dir = std::env::temp_dir().join(format!("scrudb_master_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(load_master_record(&dir).unwrap(), None);
        let master = MasterRecord {
            last_checkpoint_lsn: 55,
            redo_lsn: 40,
            timestamp_ms: 9_999,
        };
        save_master_record(&dir, &master).unwrap();
        assert_eq!(load_master_record(&dir).unwrap(), Some(master));

        let _ = fs::remove_dir_all(&dir);
    }
}
