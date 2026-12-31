//! Write-ahead log (WAL) records, CRC32C framing, group commit, rotation, and torn-tail recovery.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use scrudb_common::{Crc32cHasher, DbError, Result};

use crate::page::PageId;

/// Monotonically increasing log sequence number.
pub type Lsn = u64;

/// Logical transaction identifier recorded in WAL entries.
pub type TxnId = u64;

/// Magic signature prefixing every serialized WAL record frame.
pub const WAL_MAGIC: [u8; 4] = *b"SWAL";

/// Size of the fixed binary header preceding a WAL record payload.
pub const WAL_RECORD_HEADER_SIZE: usize = 48;

/// Size of the trailing CRC32C checksum appended to every WAL record frame.
pub const WAL_RECORD_CRC_SIZE: usize = 4;

/// Default maximum WAL segment file size before rotation (16 MiB).
pub const DEFAULT_WAL_SEGMENT_SIZE_BYTES: u64 = 16 * 1024 * 1024;

/// Default record batch threshold for [`WalSyncMode::Group`].
pub const DEFAULT_GROUP_COMMIT_MAX_RECORDS: usize = 32;

/// Default byte batch threshold for [`WalSyncMode::Group`].
pub const DEFAULT_GROUP_COMMIT_MAX_BYTES: usize = 256 * 1024;

/// Discriminant identifying the kind of a [`WalRecord`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum WalRecordType {
    /// Start of a transaction.
    Begin = 1,
    /// Durable commit marker for a transaction.
    Commit = 2,
    /// Explicit abort marker for a transaction.
    Abort = 3,
    /// Tuple insertion redo/undo entry.
    Insert = 4,
    /// Tuple update redo/undo entry.
    Update = 5,
    /// Tuple deletion redo/undo entry.
    Delete = 6,
    /// Compensation log record emitted during undo/recovery.
    Clr = 7,
    /// Fuzzy checkpoint snapshot record.
    Checkpoint = 8,
    /// Full-page image written before deltas after a checkpoint.
    FullPageWrite = 9,
}

impl WalRecordType {
    /// Converts a raw byte tag into a [`WalRecordType`].
    pub fn try_from_u8(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::Begin),
            2 => Ok(Self::Commit),
            3 => Ok(Self::Abort),
            4 => Ok(Self::Insert),
            5 => Ok(Self::Update),
            6 => Ok(Self::Delete),
            7 => Ok(Self::Clr),
            8 => Ok(Self::Checkpoint),
            9 => Ok(Self::FullPageWrite),
            other => Err(DbError::data_corrupted(format!(
                "invalid WAL record type tag: {other}"
            ))),
        }
    }

    /// Returns `true` for record types that mutate a data page.
    pub const fn is_page_modification(self) -> bool {
        matches!(
            self,
            Self::Insert | Self::Update | Self::Delete | Self::Clr | Self::FullPageWrite
        )
    }
}

/// Durability policy controlling when [`WalWriter`] flushes and fsyncs buffers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum WalSyncMode {
    /// Flush and `sync_all` after every appended record.
    #[default]
    Strict,
    /// Buffer records up to the configured record/byte watermark before syncing.
    Group,
    /// Buffer writes and defer `sync_all` until an explicit [`WalWriter::flush_and_sync`].
    Async,
}

impl WalSyncMode {
    /// Returns the lowercase name of the sync mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Group => "group",
            Self::Async => "async",
        }
    }
}

impl fmt::Display for WalSyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for opening a [`WalWriter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalConfig {
    /// Directory containing WAL segment files.
    pub dir: PathBuf,
    /// Maximum size of a single WAL segment before rotating to a new file.
    pub segment_size_bytes: u64,
    /// Flush/sync durability mode.
    pub sync_mode: WalSyncMode,
    /// Maximum buffered records before flushing in [`WalSyncMode::Group`].
    pub group_commit_max_records: usize,
    /// Maximum buffered bytes before flushing in [`WalSyncMode::Group`].
    pub group_commit_max_bytes: usize,
}

impl WalConfig {
    /// Creates a new [`WalConfig`] rooted at `dir` with default sizing and [`WalSyncMode::Strict`].
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            segment_size_bytes: DEFAULT_WAL_SEGMENT_SIZE_BYTES,
            sync_mode: WalSyncMode::Strict,
            group_commit_max_records: DEFAULT_GROUP_COMMIT_MAX_RECORDS,
            group_commit_max_bytes: DEFAULT_GROUP_COMMIT_MAX_BYTES,
        }
    }

    /// Sets the segment rotation size in bytes.
    pub fn with_segment_size_bytes(mut self, bytes: u64) -> Self {
        self.segment_size_bytes = bytes;
        self
    }

    /// Sets the durability sync mode.
    pub fn with_sync_mode(mut self, mode: WalSyncMode) -> Self {
        self.sync_mode = mode;
        self
    }

    /// Sets the group-commit batch thresholds.
    pub fn with_group_thresholds(mut self, max_records: usize, max_bytes: usize) -> Self {
        self.group_commit_max_records = max_records;
        self.group_commit_max_bytes = max_bytes;
        self
    }
}

/// A single write-ahead log record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalRecord {
    /// Unique monotonically increasing sequence number of this record.
    pub lsn: Lsn,
    /// Previous LSN written by the same transaction (`0` if none).
    pub prev_lsn: Lsn,
    /// Transaction identifier owning this record (`0` for system records).
    pub txn_id: TxnId,
    /// Record kind.
    pub record_type: WalRecordType,
    /// Wall-clock timestamp in milliseconds since UNIX epoch.
    pub timestamp_ms: u64,
    /// Target page identifier (`0` if not page-scoped).
    pub page_id: PageId,
    /// Record-specific binary payload.
    pub payload: Vec<u8>,
}

impl WalRecord {
    /// Returns the total serialized byte length of this record including header and CRC32C.
    pub fn encoded_len(&self) -> usize {
        WAL_RECORD_HEADER_SIZE + self.payload.len() + WAL_RECORD_CRC_SIZE
    }

    /// Encodes this record into a CRC32C-protected binary frame.
    pub fn encode(&self) -> Vec<u8> {
        let payload_len = self.payload.len() as u32;
        let mut out = Vec::with_capacity(self.encoded_len());
        out.extend_from_slice(&WAL_MAGIC);
        out.push(self.record_type as u8);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.lsn.to_le_bytes());
        out.extend_from_slice(&self.prev_lsn.to_le_bytes());
        out.extend_from_slice(&self.txn_id.to_le_bytes());
        out.extend_from_slice(&self.timestamp_ms.to_le_bytes());
        out.extend_from_slice(&self.page_id.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        out.extend_from_slice(&self.payload);

        let mut hasher = Crc32cHasher::new();
        hasher.update(&out);
        let crc = hasher.finalize();
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes a single WAL record from the start of `bytes`.
    ///
    /// Returns the decoded record and the number of bytes consumed. All slicing is
    /// strictly bounds-checked and will not panic on truncated or corrupted input.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize)> {
        let header = bytes
            .get(..WAL_RECORD_HEADER_SIZE)
            .ok_or_else(|| DbError::data_corrupted("WAL record truncated in header"))?;

        let magic = header
            .get(0..4)
            .ok_or_else(|| DbError::data_corrupted("WAL record missing magic"))?;
        if magic != WAL_MAGIC {
            return Err(DbError::data_corrupted("WAL record magic mismatch"));
        }

        let record_type_tag = *header
            .get(4)
            .ok_or_else(|| DbError::data_corrupted("WAL record missing type tag"))?;
        let record_type = WalRecordType::try_from_u8(record_type_tag)?;

        let lsn = read_u64_le(header, 8)?;
        let prev_lsn = read_u64_le(header, 16)?;
        let txn_id = read_u64_le(header, 24)?;
        let timestamp_ms = read_u64_le(header, 32)?;
        let page_id = read_u32_le(header, 40)?;
        let payload_len = read_u32_le(header, 44)? as usize;

        let body_end = WAL_RECORD_HEADER_SIZE
            .checked_add(payload_len)
            .ok_or_else(|| DbError::data_corrupted("WAL payload length overflow"))?;
        let frame_end = body_end
            .checked_add(WAL_RECORD_CRC_SIZE)
            .ok_or_else(|| DbError::data_corrupted("WAL frame length overflow"))?;

        let frame = bytes
            .get(..frame_end)
            .ok_or_else(|| DbError::data_corrupted("WAL record truncated in payload/crc"))?;
        let covered = frame
            .get(..body_end)
            .ok_or_else(|| DbError::data_corrupted("WAL record body out of bounds"))?;
        let crc_bytes = frame
            .get(body_end..frame_end)
            .ok_or_else(|| DbError::data_corrupted("WAL record CRC out of bounds"))?;
        let expected_crc = read_u32_le(crc_bytes, 0)?;

        let mut hasher = Crc32cHasher::new();
        hasher.update(covered);
        let actual_crc = hasher.finalize();
        if actual_crc != expected_crc {
            return Err(DbError::data_corrupted(format!(
                "WAL record CRC32C mismatch at lsn={lsn}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let payload = frame
            .get(WAL_RECORD_HEADER_SIZE..body_end)
            .ok_or_else(|| DbError::data_corrupted("WAL payload slice out of bounds"))?
            .to_vec();

        Ok((
            Self {
                lsn,
                prev_lsn,
                txn_id,
                record_type,
                timestamp_ms,
                page_id,
                payload,
            },
            frame_end,
        ))
    }
}

/// Output of tolerant WAL scanning when handling torn or corrupted tails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TolerantReadResult {
    /// Successfully decoded prefix of WAL records.
    pub records: Vec<WalRecord>,
    /// Byte offset immediately after the last valid record.
    pub valid_len: usize,
    /// Number of trailing bytes rejected after `valid_len`.
    pub truncated_bytes: usize,
    /// Whether scanning stopped early due to a partial or corrupted tail.
    pub had_corrupt_tail: bool,
}

/// Reads WAL records from `bytes`, stopping cleanly at the first torn or corrupted record.
pub fn read_records_tolerant(bytes: &[u8]) -> TolerantReadResult {
    let mut records = Vec::new();
    let mut offset = 0usize;

    while offset < bytes.len() {
        let remaining = &bytes[offset..];
        match WalRecord::decode(remaining) {
            Ok((record, consumed)) => {
                if consumed == 0 {
                    break;
                }
                offset = offset.saturating_add(consumed);
                records.push(record);
            }
            Err(_) => {
                return TolerantReadResult {
                    records,
                    valid_len: offset,
                    truncated_bytes: bytes.len().saturating_sub(offset),
                    had_corrupt_tail: true,
                };
            }
        }
    }

    TolerantReadResult {
        records,
        valid_len: offset,
        truncated_bytes: 0,
        had_corrupt_tail: false,
    }
}

/// Scans a WAL segment file tolerantly and truncates any torn or corrupted tail bytes in place.
pub fn truncate_corrupt_tail(path: &Path) -> Result<TolerantReadResult> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;

    let result = read_records_tolerant(&bytes);
    if result.had_corrupt_tail {
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(result.valid_len as u64)?;
        file.sync_all()?;
    }

    Ok(result)
}

/// Metadata tracked for each WAL segment file.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SegmentInfo {
    id: u64,
    path: PathBuf,
    min_lsn: Option<Lsn>,
    max_lsn: Option<Lsn>,
    size_bytes: u64,
}

/// Durable append-only WAL writer with monotonic LSN allocation, group commit, and rotation.
pub struct WalWriter {
    config: WalConfig,
    next_lsn: Lsn,
    flushed_lsn: Lsn,
    active_segment_id: u64,
    active_segment_len: u64,
    active_file: File,
    segments: Vec<SegmentInfo>,
    buffered_frames: Vec<(Lsn, Vec<u8>)>,
    buffered_bytes_len: usize,
}

impl WalWriter {
    /// Opens (or initializes) a WAL writer in `config.dir`.
    ///
    /// Existing segments are scanned tolerantly; any torn tail in the latest segment
    /// is truncated before new records are appended.
    pub fn open(config: WalConfig) -> Result<Self> {
        fs::create_dir_all(&config.dir)?;

        let mut segment_ids = discover_segments(&config.dir)?;
        segment_ids.sort_unstable();

        let mut segments = Vec::new();
        let mut highest_lsn: Lsn = 0;

        for (idx, &seg_id) in segment_ids.iter().enumerate() {
            let path = segment_path(&config.dir, seg_id);
            let is_last = idx + 1 == segment_ids.len();
            let scan = if is_last {
                truncate_corrupt_tail(&path)?
            } else {
                let mut bytes = Vec::new();
                File::open(&path)?.read_to_end(&mut bytes)?;
                read_records_tolerant(&bytes)
            };

            let min_lsn = scan.records.first().map(|r| r.lsn);
            let max_lsn = scan.records.last().map(|r| r.lsn);
            if let Some(m) = max_lsn {
                highest_lsn = highest_lsn.max(m);
            }
            segments.push(SegmentInfo {
                id: seg_id,
                path,
                min_lsn,
                max_lsn,
                size_bytes: scan.valid_len as u64,
            });
        }

        let (active_segment_id, active_segment_len, active_file) =
            if let Some(last) = segments.last() {
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&last.path)?;
                (last.id, last.size_bytes, file)
            } else {
                let id = 1u64;
                let path = segment_path(&config.dir, id);
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .read(true)
                    .open(&path)?;
                segments.push(SegmentInfo {
                    id,
                    path,
                    min_lsn: None,
                    max_lsn: None,
                    size_bytes: 0,
                });
                (id, 0, file)
            };

        Ok(Self {
            config,
            next_lsn: highest_lsn.saturating_add(1),
            flushed_lsn: highest_lsn,
            active_segment_id,
            active_segment_len,
            active_file,
            segments,
            buffered_frames: Vec::new(),
            buffered_bytes_len: 0,
        })
    }

    /// Appends a new record with a freshly allocated monotonic LSN.
    ///
    /// Depending on [`WalConfig::sync_mode`], the record may be synced immediately
    /// (`Strict`), batched until a threshold is reached (`Group`), or buffered until
    /// [`Self::flush_and_sync`] (`Async`).
    pub fn append(
        &mut self,
        record_type: WalRecordType,
        txn_id: TxnId,
        prev_lsn: Lsn,
        page_id: PageId,
        timestamp_ms: u64,
        payload: Vec<u8>,
    ) -> Result<Lsn> {
        let lsn = self.next_lsn;
        self.next_lsn = self
            .next_lsn
            .checked_add(1)
            .ok_or_else(|| DbError::internal("WAL LSN space exhausted"))?;

        let record = WalRecord {
            lsn,
            prev_lsn,
            txn_id,
            record_type,
            timestamp_ms,
            page_id,
            payload,
        };
        let frame = record.encode();
        self.buffered_bytes_len = self.buffered_bytes_len.saturating_add(frame.len());
        self.buffered_frames.push((lsn, frame));

        let should_flush = match self.config.sync_mode {
            WalSyncMode::Strict => true,
            WalSyncMode::Group => {
                self.buffered_frames.len() >= self.config.group_commit_max_records
                    || self.buffered_bytes_len >= self.config.group_commit_max_bytes
            }
            WalSyncMode::Async => false,
        };

        if should_flush {
            self.flush_and_sync()?;
        }

        Ok(lsn)
    }

    /// Writes all buffered records to segment files (rotating as needed), fsyncs, and advances
    /// the durable [`Self::flushed_lsn`] watermark.
    pub fn flush_and_sync(&mut self) -> Result<Lsn> {
        if self.buffered_frames.is_empty() {
            self.active_file.sync_all()?;
            return Ok(self.flushed_lsn);
        }

        let frames = std::mem::take(&mut self.buffered_frames);
        self.buffered_bytes_len = 0;

        let mut last_written_lsn = self.flushed_lsn;
        for (lsn, frame) in frames {
            let frame_len = frame.len() as u64;
            if self.active_segment_len > 0
                && self.config.segment_size_bytes > 0
                && self.active_segment_len.saturating_add(frame_len)
                    > self.config.segment_size_bytes
            {
                self.active_file.sync_all()?;
                self.rotate_segment()?;
            }

            self.active_file.write_all(&frame)?;
            self.active_segment_len = self.active_segment_len.saturating_add(frame_len);
            last_written_lsn = lsn;

            if let Some(seg) = self.segments.last_mut() {
                if seg.min_lsn.is_none() {
                    seg.min_lsn = Some(lsn);
                }
                seg.max_lsn = Some(lsn);
                seg.size_bytes = self.active_segment_len;
            }
        }

        self.active_file.flush()?;
        self.active_file.sync_all()?;
        self.flushed_lsn = last_written_lsn;
        Ok(self.flushed_lsn)
    }

    /// Returns the highest LSN known to be durably flushed and synced to disk.
    pub const fn flushed_lsn(&self) -> Lsn {
        self.flushed_lsn
    }

    /// Returns the next LSN that will be allocated on [`Self::append`].
    pub const fn next_lsn(&self) -> Lsn {
        self.next_lsn
    }

    /// Returns the number of records currently buffered in memory and not yet synced.
    pub fn buffered_record_count(&self) -> usize {
        self.buffered_frames.len()
    }

    /// Returns the ID of the currently active WAL segment.
    pub const fn active_segment_id(&self) -> u64 {
        self.active_segment_id
    }

    /// Returns the WAL directory path.
    pub fn dir(&self) -> &Path {
        &self.config.dir
    }

    /// Returns the ordered list of segment file paths currently tracked by this writer.
    pub fn segment_paths(&self) -> Vec<PathBuf> {
        self.segments.iter().map(|s| s.path.clone()).collect()
    }

    /// Returns metadata tuples `(path, min_lsn, max_lsn)` for all non-empty segments.
    pub fn segment_lsn_ranges(&self) -> Vec<(PathBuf, Lsn, Lsn)> {
        self.segments
            .iter()
            .filter_map(|s| match (s.min_lsn, s.max_lsn) {
                (Some(min_lsn), Some(max_lsn)) => Some((s.path.clone(), min_lsn, max_lsn)),
                _ => None,
            })
            .collect()
    }

    /// Reads all valid WAL records across all segments in order.
    pub fn read_all_records(&self) -> Result<Vec<WalRecord>> {
        let mut all = Vec::new();
        for seg in &self.segments {
            if !seg.path.exists() {
                continue;
            }
            let mut bytes = Vec::new();
            File::open(&seg.path)?.read_to_end(&mut bytes)?;
            let parsed = read_records_tolerant(&bytes);
            all.extend(parsed.records);
        }
        Ok(all)
    }

    /// Removes closed segment files whose highest LSN is strictly less than `min_lsn`.
    ///
    /// The currently active segment is never removed.
    pub fn prune_before(&mut self, min_lsn: Lsn) -> Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        let active_id = self.active_segment_id;

        let mut retained = Vec::with_capacity(self.segments.len());
        for seg in self.segments.drain(..) {
            let can_prune =
                seg.id != active_id && seg.max_lsn.is_some_and(|max_lsn| max_lsn < min_lsn);
            if can_prune {
                if seg.path.exists() {
                    fs::remove_file(&seg.path)?;
                }
                removed.push(seg.path);
            } else {
                retained.push(seg);
            }
        }
        self.segments = retained;

        Ok(removed)
    }

    fn rotate_segment(&mut self) -> Result<()> {
        let next_id = self.active_segment_id.saturating_add(1);
        let path = segment_path(&self.config.dir, next_id);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;

        self.active_segment_id = next_id;
        self.active_segment_len = 0;
        self.active_file = file;
        self.segments.push(SegmentInfo {
            id: next_id,
            path,
            min_lsn: None,
            max_lsn: None,
            size_bytes: 0,
        });
        Ok(())
    }
}

/// Formats the filename for a given WAL segment ID.
pub fn segment_filename(segment_id: u64) -> String {
    format!("wal_{segment_id:016x}.seg")
}

/// Returns the full path for a given WAL segment ID inside `dir`.
pub fn segment_path(dir: &Path, segment_id: u64) -> PathBuf {
    dir.join(segment_filename(segment_id))
}

fn discover_segments(dir: &Path) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(hex) = name_str
            .strip_prefix("wal_")
            .and_then(|rest| rest.strip_suffix(".seg"))
            && let Ok(id) = u64::from_str_radix(hex, 16)
        {
            ids.push(id);
        }
    }
    Ok(ids)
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

    fn temp_wal_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "scrudb_wal_test_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wal_record_roundtrip_and_crc_validation() {
        let rec = WalRecord {
            lsn: 42,
            prev_lsn: 41,
            txn_id: 7,
            record_type: WalRecordType::Insert,
            timestamp_ms: 1_700_000_000_000,
            page_id: 9,
            payload: b"hello-wal".to_vec(),
        };
        let encoded = rec.encode();
        let (decoded, consumed) = WalRecord::decode(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, rec);

        let mut corrupted = encoded.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xFF;
        assert!(WalRecord::decode(&corrupted).is_err());

        for cut in 0..encoded.len() {
            assert!(WalRecord::decode(&encoded[..cut]).is_err());
        }
    }

    #[test]
    fn group_commit_and_watermark() {
        let dir = temp_wal_dir("group");
        let cfg = WalConfig::new(&dir)
            .with_sync_mode(WalSyncMode::Group)
            .with_group_thresholds(3, 1024 * 1024);
        let mut writer = WalWriter::open(cfg).unwrap();

        let lsn1 = writer
            .append(WalRecordType::Begin, 1, 0, 0, 10, Vec::new())
            .unwrap();
        assert_eq!(lsn1, 1);
        assert_eq!(writer.flushed_lsn(), 0);
        assert_eq!(writer.buffered_record_count(), 1);

        let lsn2 = writer
            .append(WalRecordType::Insert, 1, lsn1, 2, 11, b"row".to_vec())
            .unwrap();
        assert_eq!(lsn2, 2);
        assert_eq!(writer.flushed_lsn(), 0);

        let lsn3 = writer
            .append(WalRecordType::Commit, 1, lsn2, 0, 12, Vec::new())
            .unwrap();
        assert_eq!(lsn3, 3);
        assert_eq!(writer.flushed_lsn(), 3);
        assert_eq!(writer.buffered_record_count(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn segment_rotation_and_pruning() {
        let dir = temp_wal_dir("rotate");
        let cfg = WalConfig::new(&dir)
            .with_sync_mode(WalSyncMode::Strict)
            .with_segment_size_bytes(100);
        let mut writer = WalWriter::open(cfg).unwrap();

        for i in 0..6u64 {
            writer
                .append(
                    WalRecordType::Insert,
                    i + 1,
                    0,
                    i as u32,
                    100 + i,
                    vec![0xAB; 40],
                )
                .unwrap();
        }
        assert!(writer.segment_paths().len() >= 3);
        let before = writer.segment_paths().len();
        let removed = writer.prune_before(4).unwrap();
        assert!(!removed.is_empty());
        assert!(writer.segment_paths().len() < before);

        let _ = fs::remove_dir_all(&dir);
    }
}
