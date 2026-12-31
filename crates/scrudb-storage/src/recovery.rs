//! ARIES-style crash recovery (Analysis, Redo, Undo), PITR bounds, and full-page writes.

use std::collections::{BTreeMap, BTreeSet};

use scrudb_common::{Crc32cHasher, DbError, Result};

use crate::checkpoint::{ActiveTxnEntry, CheckpointRecord, DirtyPageEntry};
use crate::page::PageId;
use crate::wal::{Lsn, TxnId, WalRecord, WalRecordType};

/// Magic signature identifying a serialized [`FullPageImage`] payload.
pub const FULL_PAGE_MAGIC: [u8; 4] = *b"FPWI";

/// Full-page image stored in a [`WalRecordType::FullPageWrite`] record payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FullPageImage {
    /// Page identifier captured by this image.
    pub page_id: PageId,
    /// Page LSN at the moment the full-page image was recorded.
    pub page_lsn: Lsn,
    /// Raw page bytes.
    pub data: Vec<u8>,
}

impl FullPageImage {
    /// Encodes this full-page image with a trailing CRC32C checksum.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.data.len());
        out.extend_from_slice(&FULL_PAGE_MAGIC);
        out.extend_from_slice(&self.page_id.to_le_bytes());
        out.extend_from_slice(&self.page_lsn.to_le_bytes());
        out.extend_from_slice(&(self.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.data);

        let mut hasher = Crc32cHasher::new();
        hasher.update(&out);
        out.extend_from_slice(&hasher.finalize().to_le_bytes());
        out
    }

    /// Decodes and verifies a [`FullPageImage`] produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 24 {
            return Err(DbError::data_corrupted("full-page image too short"));
        }
        let body_len = bytes.len() - 4;
        let (body, crc_bytes) = bytes.split_at(body_len);
        let expected_crc = read_u32_le(crc_bytes, 0)?;
        let mut hasher = Crc32cHasher::new();
        hasher.update(body);
        if hasher.finalize() != expected_crc {
            return Err(DbError::data_corrupted("full-page image CRC32C mismatch"));
        }
        if &body[0..4] != FULL_PAGE_MAGIC.as_slice() {
            return Err(DbError::data_corrupted("full-page image magic mismatch"));
        }

        let page_id = read_u32_le(body, 4)?;
        let page_lsn = read_u64_le(body, 8)?;
        let data_len = read_u32_le(body, 16)? as usize;
        let data = body
            .get(20..20 + data_len)
            .ok_or_else(|| DbError::data_corrupted("full-page image length mismatch"))?;
        if 20 + data_len != body.len() {
            return Err(DbError::data_corrupted(
                "full-page image has unexpected trailing bytes",
            ));
        }

        Ok(Self {
            page_id,
            page_lsn,
            data: data.to_vec(),
        })
    }
}

/// Output of the ARIES Analysis pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnalysisResult {
    /// Transactions that durably committed within the recovery window.
    pub committed_txns: Vec<TxnId>,
    /// Transactions that explicitly aborted within the recovery window.
    pub aborted_txns: Vec<TxnId>,
    /// Uncommitted (loser) transactions that must be undone.
    pub active_txns: BTreeMap<TxnId, ActiveTxnEntry>,
    /// Dirty page table reconstructed from checkpoint + WAL scan.
    pub dirty_pages: BTreeMap<PageId, DirtyPageEntry>,
    /// Lowest LSN where the Redo pass should begin.
    pub redo_start_lsn: Lsn,
}

/// Ordered, idempotent redo action produced by recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedoAction {
    /// LSN of the WAL record to redo.
    pub lsn: Lsn,
    /// Owning transaction identifier.
    pub txn_id: TxnId,
    /// Target page identifier.
    pub page_id: PageId,
    /// Record kind to replay.
    pub record_type: WalRecordType,
    /// Serialized payload for this redo step.
    pub payload: Vec<u8>,
    /// `true` if this action is a full-page image to restore before deltas.
    pub is_full_page_write: bool,
}

/// Compensation log record (CLR) action emitted during the Undo pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UndoClr {
    /// Original LSN being undone.
    pub original_lsn: Lsn,
    /// Next older LSN for this transaction (`prev_lsn` of the undone record).
    pub undo_next_lsn: Lsn,
    /// Uncommitted transaction identifier.
    pub txn_id: TxnId,
    /// Target page identifier.
    pub page_id: PageId,
    /// Kind of original record being compensated.
    pub original_type: WalRecordType,
    /// Payload of the original record for inverse application.
    pub payload: Vec<u8>,
}

/// Complete structured recovery plan produced by [`recover_from_wal`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryPlan {
    /// Results of the Analysis pass.
    pub analysis: AnalysisResult,
    /// Ordered idempotent Redo actions (full-page images ordered before subsequent deltas).
    pub redo_actions: Vec<RedoAction>,
    /// Reverse-LSN CLR actions undoing all uncommitted transactions.
    pub undo_clrs: Vec<UndoClr>,
    /// Number of [`WalRecordType::FullPageWrite`] actions included in `redo_actions`.
    pub applied_full_page_writes: usize,
    /// Highest LSN included in recovery after applying optional PITR bounds.
    pub highest_lsn: Lsn,
    /// Optional point-in-time recovery upper LSN bound used.
    pub target_lsn: Option<Lsn>,
    /// Optional point-in-time recovery upper timestamp bound used (ms since epoch).
    pub target_ts: Option<u64>,
}

/// Runs ARIES-style Analysis, Redo, and Undo planning over `records`.
///
/// If `target_lsn` and/or `target_ts` are provided, records beyond those PITR bounds
/// are ignored before planning.
pub fn recover_from_wal(
    records: &[WalRecord],
    checkpoint: Option<&CheckpointRecord>,
    target_lsn: Option<Lsn>,
    target_ts: Option<u64>,
) -> RecoveryPlan {
    let mut scoped: Vec<&WalRecord> = records
        .iter()
        .filter(|r| {
            let lsn_ok = target_lsn.is_none_or(|max_lsn| r.lsn <= max_lsn);
            let ts_ok = target_ts.is_none_or(|max_ts| r.timestamp_ms <= max_ts);
            lsn_ok && ts_ok
        })
        .collect();
    scoped.sort_by_key(|r| r.lsn);

    let highest_lsn = scoped.last().map_or(0, |r| r.lsn);

    // Phase 1: Analysis
    let mut active_txns: BTreeMap<TxnId, ActiveTxnEntry> = BTreeMap::new();
    let mut dirty_pages: BTreeMap<PageId, DirtyPageEntry> = BTreeMap::new();
    let mut committed_set: BTreeSet<TxnId> = BTreeSet::new();
    let mut aborted_set: BTreeSet<TxnId> = BTreeSet::new();

    if let Some(cp) = checkpoint {
        for entry in &cp.active_txns {
            active_txns.insert(entry.txn_id, *entry);
        }
        for page in &cp.dirty_pages {
            dirty_pages.insert(page.page_id, *page);
        }
    }

    for &rec in &scoped {
        match rec.record_type {
            WalRecordType::Begin => {
                if rec.txn_id != 0 {
                    active_txns.insert(
                        rec.txn_id,
                        ActiveTxnEntry {
                            txn_id: rec.txn_id,
                            last_lsn: rec.lsn,
                        },
                    );
                }
            }
            WalRecordType::Commit => {
                active_txns.remove(&rec.txn_id);
                if rec.txn_id != 0 {
                    committed_set.insert(rec.txn_id);
                }
            }
            WalRecordType::Abort => {
                active_txns.remove(&rec.txn_id);
                if rec.txn_id != 0 {
                    aborted_set.insert(rec.txn_id);
                }
            }
            WalRecordType::Insert
            | WalRecordType::Update
            | WalRecordType::Delete
            | WalRecordType::Clr
            | WalRecordType::FullPageWrite => {
                if rec.txn_id != 0 {
                    active_txns
                        .entry(rec.txn_id)
                        .and_modify(|e| e.last_lsn = e.last_lsn.max(rec.lsn))
                        .or_insert(ActiveTxnEntry {
                            txn_id: rec.txn_id,
                            last_lsn: rec.lsn,
                        });
                }
                dirty_pages.entry(rec.page_id).or_insert(DirtyPageEntry {
                    page_id: rec.page_id,
                    rec_lsn: rec.lsn,
                });
            }
            WalRecordType::Checkpoint => {}
        }
    }

    let redo_start_lsn = dirty_pages
        .values()
        .map(|d| d.rec_lsn)
        .min()
        .or_else(|| checkpoint.map(|cp| cp.redo_lsn))
        .unwrap_or(0);

    // Phase 2: Redo (idempotent forward scan from redo_start_lsn)
    // Ensure any full-page writes are placed before subsequent deltas for that page.
    let mut fpw_actions = Vec::new();
    let mut delta_actions = Vec::new();
    let mut fpw_seen: BTreeMap<PageId, Lsn> = BTreeMap::new();

    for &rec in &scoped {
        if rec.lsn < redo_start_lsn || !rec.record_type.is_page_modification() {
            continue;
        }
        let is_fpw = rec.record_type == WalRecordType::FullPageWrite;
        let action = RedoAction {
            lsn: rec.lsn,
            txn_id: rec.txn_id,
            page_id: rec.page_id,
            record_type: rec.record_type,
            payload: rec.payload.clone(),
            is_full_page_write: is_fpw,
        };
        if is_fpw {
            fpw_seen.insert(rec.page_id, rec.lsn);
            fpw_actions.push(action);
        } else {
            delta_actions.push(action);
        }
    }

    let applied_full_page_writes = fpw_actions.len();
    let mut redo_actions = Vec::with_capacity(fpw_actions.len() + delta_actions.len());
    redo_actions.extend(fpw_actions);
    redo_actions.extend(delta_actions);

    // Phase 3: Undo (reverse-LSN CLRs for uncommitted loser transactions)
    let mut undo_clrs = Vec::new();
    for &rec in scoped.iter().rev() {
        if !active_txns.contains_key(&rec.txn_id) {
            continue;
        }
        if matches!(
            rec.record_type,
            WalRecordType::Insert | WalRecordType::Update | WalRecordType::Delete
        ) {
            undo_clrs.push(UndoClr {
                original_lsn: rec.lsn,
                undo_next_lsn: rec.prev_lsn,
                txn_id: rec.txn_id,
                page_id: rec.page_id,
                original_type: rec.record_type,
                payload: rec.payload.clone(),
            });
        }
    }

    RecoveryPlan {
        analysis: AnalysisResult {
            committed_txns: committed_set.into_iter().collect(),
            aborted_txns: aborted_set.into_iter().collect(),
            active_txns,
            dirty_pages,
            redo_start_lsn,
        },
        redo_actions,
        undo_clrs,
        applied_full_page_writes,
        highest_lsn,
        target_lsn,
        target_ts,
    }
}

/// Applies all [`WalRecordType::FullPageWrite`] images in `plan` to `pages` idempotently.
///
/// Pages whose recorded `page_lsns` entry is already `>=` the action's LSN are skipped.
/// Returns the number of full-page images applied.
pub fn apply_full_page_writes(
    plan: &RecoveryPlan,
    pages: &mut BTreeMap<PageId, Vec<u8>>,
    page_lsns: &mut BTreeMap<PageId, Lsn>,
) -> Result<usize> {
    let mut applied = 0usize;
    for action in &plan.redo_actions {
        if !action.is_full_page_write {
            continue;
        }
        let image = FullPageImage::decode(&action.payload)?;
        let current_lsn = page_lsns.get(&image.page_id).copied().unwrap_or(0);
        if current_lsn >= action.lsn {
            continue;
        }
        pages.insert(image.page_id, image.data);
        page_lsns.insert(image.page_id, action.lsn);
        applied += 1;
    }
    Ok(applied)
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
    fn full_page_image_roundtrip_and_idempotent_apply() {
        let img = FullPageImage {
            page_id: 5,
            page_lsn: 10,
            data: vec![0x42; 64],
        };
        let encoded = img.encode();
        assert_eq!(FullPageImage::decode(&encoded).unwrap(), img);

        let rec = WalRecord {
            lsn: 10,
            prev_lsn: 0,
            txn_id: 1,
            record_type: WalRecordType::FullPageWrite,
            timestamp_ms: 100,
            page_id: 5,
            payload: encoded,
        };
        let plan = recover_from_wal(&[rec], None, None, None);
        assert_eq!(plan.applied_full_page_writes, 1);

        let mut pages = BTreeMap::new();
        let mut page_lsns = BTreeMap::new();
        assert_eq!(
            apply_full_page_writes(&plan, &mut pages, &mut page_lsns).unwrap(),
            1
        );
        assert_eq!(
            apply_full_page_writes(&plan, &mut pages, &mut page_lsns).unwrap(),
            0
        );
        assert_eq!(pages.get(&5).unwrap().as_slice(), [0x42u8; 64].as_slice());
    }

    #[test]
    fn pitr_bounds_filter_recovery_window() {
        let records = vec![
            WalRecord {
                lsn: 1,
                prev_lsn: 0,
                txn_id: 1,
                record_type: WalRecordType::Begin,
                timestamp_ms: 100,
                page_id: 0,
                payload: Vec::new(),
            },
            WalRecord {
                lsn: 2,
                prev_lsn: 1,
                txn_id: 1,
                record_type: WalRecordType::Insert,
                timestamp_ms: 110,
                page_id: 1,
                payload: b"a".to_vec(),
            },
            WalRecord {
                lsn: 3,
                prev_lsn: 2,
                txn_id: 1,
                record_type: WalRecordType::Commit,
                timestamp_ms: 200,
                page_id: 0,
                payload: Vec::new(),
            },
        ];

        // Recovering at ts=150 leaves txn 1 uncommitted and scheduled for undo.
        let plan = recover_from_wal(&records, None, None, Some(150));
        assert!(plan.analysis.committed_txns.is_empty());
        assert!(plan.analysis.active_txns.contains_key(&1));
        assert_eq!(plan.undo_clrs.len(), 1);
        assert_eq!(plan.undo_clrs[0].original_lsn, 2);

        // Recovering at lsn=3 commits txn 1 with no undo work.
        let plan_full = recover_from_wal(&records, None, Some(3), None);
        assert_eq!(plan_full.analysis.committed_txns, vec![1]);
        assert!(plan_full.undo_clrs.is_empty());
    }
}
