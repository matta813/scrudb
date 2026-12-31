//! Integration tests simulating power-loss crashes, torn WAL tails, checkpoints, and backups.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use scrudb_storage::{
    CheckpointRecord, FullPageImage, FuzzyCheckpointBuilder, LocalArchiveHook, MasterRecord,
    RecoveryPlan, WalArchiver, WalConfig, WalRecordType, WalSyncMode, WalWriter,
    apply_full_page_writes, create_backup, load_master_record, read_records_tolerant,
    recover_from_wal, restore_backup, save_master_record, truncate_corrupt_tail,
};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scrudb_wal_recovery_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Applies a recovery plan to an in-memory key-value projection keyed by `(txn_id, lsn)`.
fn apply_plan_to_state(plan: &RecoveryPlan) -> BTreeSet<u64> {
    let mut visible_txns = BTreeSet::new();
    let mut applied_lsns = BTreeSet::new();

    for action in &plan.redo_actions {
        if applied_lsns.insert(action.lsn) && action.txn_id != 0 {
            visible_txns.insert(action.txn_id);
        }
    }

    // Undo removes every uncommitted loser transaction's changes.
    for clr in &plan.undo_clrs {
        visible_txns.remove(&clr.txn_id);
    }

    visible_txns
}

#[test]
fn power_loss_crash_with_mid_record_truncation_at_multiple_offsets() {
    let dir = temp_dir("truncation");
    let cfg = WalConfig::new(&dir).with_sync_mode(WalSyncMode::Strict);
    let mut writer = WalWriter::open(cfg.clone()).unwrap();

    // Txn 1: committed
    let t1_b = writer
        .append(WalRecordType::Begin, 1, 0, 0, 100, Vec::new())
        .unwrap();
    let t1_i = writer
        .append(WalRecordType::Insert, 1, t1_b, 1, 101, b"txn1-row".to_vec())
        .unwrap();
    let t1_c = writer
        .append(WalRecordType::Commit, 1, t1_i, 0, 102, Vec::new())
        .unwrap();

    // Txn 2: committed
    let t2_b = writer
        .append(WalRecordType::Begin, 2, 0, 0, 103, Vec::new())
        .unwrap();
    let t2_u = writer
        .append(WalRecordType::Update, 2, t2_b, 1, 104, b"txn2-row".to_vec())
        .unwrap();
    writer
        .append(WalRecordType::Commit, 2, t2_u, 0, 105, Vec::new())
        .unwrap();

    let acked_len = fs::read(&writer.segment_paths()[0]).unwrap().len();
    let seg_path = writer.segment_paths()[0].clone();

    // Txn 3: uncommitted in-flight transaction written after the last acked COMMIT.
    let t3_b = writer
        .append(WalRecordType::Begin, 3, 0, 0, 106, Vec::new())
        .unwrap();
    writer
        .append(
            WalRecordType::Insert,
            3,
            t3_b,
            2,
            107,
            b"txn3-uncommitted-payload".to_vec(),
        )
        .unwrap();
    drop(writer);

    let full_bytes = fs::read(&seg_path).unwrap();
    assert!(full_bytes.len() > acked_len);

    // Truncate at every byte offset within the uncommitted tail region.
    for cut in acked_len..full_bytes.len() {
        let scan = read_records_tolerant(&full_bytes[..cut]);
        let plan = recover_from_wal(&scan.records, None, None, None);

        // Every acknowledged COMMIT survives.
        assert!(
            plan.analysis.committed_txns.contains(&1),
            "txn 1 lost at cut={cut}"
        );
        assert!(
            plan.analysis.committed_txns.contains(&2),
            "txn 2 lost at cut={cut}"
        );
        // Zero uncommitted txns survive.
        let surviving = apply_plan_to_state(&plan);
        assert!(
            !surviving.contains(&3),
            "uncommitted txn 3 survived at cut={cut}"
        );
        assert!(surviving.contains(&1));
        assert!(surviving.contains(&2));

        // Recovery is idempotent: planning twice yields the exact same result.
        let plan_again = recover_from_wal(&scan.records, None, None, None);
        assert_eq!(plan, plan_again);
    }

    // Simulate torn bytes appended right after acked commits and recover on disk.
    let mut torn = full_bytes[..acked_len].to_vec();
    torn.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03]);
    fs::write(&seg_path, &torn).unwrap();

    let truncated = truncate_corrupt_tail(&seg_path).unwrap();
    assert!(truncated.had_corrupt_tail);
    assert_eq!(truncated.valid_len, acked_len);
    assert_eq!(truncated.truncated_bytes, 7);

    // Reopening WAL resumes cleanly at t1_c+... monotonic LSN.
    let reopened = WalWriter::open(cfg).unwrap();
    assert!(reopened.flushed_lsn() >= t1_c);
    let recovered = reopened.read_all_records().unwrap();
    let plan = recover_from_wal(&recovered, None, None, None);
    assert_eq!(plan.analysis.committed_txns, vec![1, 2]);
    assert!(plan.analysis.active_txns.is_empty());
    assert!(plan.undo_clrs.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn async_unsynced_tail_dropped_on_crash_preserves_flushed_commits() {
    let dir = temp_dir("unsynced");
    let cfg = WalConfig::new(&dir).with_sync_mode(WalSyncMode::Async);
    let mut writer = WalWriter::open(cfg.clone()).unwrap();

    // Commit txn 10 and explicitly sync.
    let b10 = writer
        .append(WalRecordType::Begin, 10, 0, 0, 200, Vec::new())
        .unwrap();
    let i10 = writer
        .append(WalRecordType::Insert, 10, b10, 3, 201, b"durable".to_vec())
        .unwrap();
    let c10 = writer
        .append(WalRecordType::Commit, 10, i10, 0, 202, Vec::new())
        .unwrap();
    let synced_lsn = writer.flush_and_sync().unwrap();
    assert_eq!(synced_lsn, c10);

    // Txn 11 is buffered in memory (never synced) when power is lost.
    let b11 = writer
        .append(WalRecordType::Begin, 11, 0, 0, 203, Vec::new())
        .unwrap();
    let i11 = writer
        .append(WalRecordType::Insert, 11, b11, 3, 204, b"lost".to_vec())
        .unwrap();
    writer
        .append(WalRecordType::Commit, 11, i11, 0, 205, Vec::new())
        .unwrap();
    assert_eq!(writer.flushed_lsn(), c10);
    assert_eq!(writer.buffered_record_count(), 3);

    // Simulate hard crash dropping all unsynced buffers.
    drop(writer);

    let reopened = WalWriter::open(cfg).unwrap();
    assert_eq!(reopened.flushed_lsn(), c10);
    let records = reopened.read_all_records().unwrap();
    let plan = recover_from_wal(&records, None, None, None);
    assert_eq!(plan.analysis.committed_txns, vec![10]);
    assert!(!plan.analysis.committed_txns.contains(&11));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fuzzy_checkpoint_full_page_write_archive_and_backup_roundtrip() {
    let data_dir = temp_dir("cp_data");
    let archive_dir = temp_dir("cp_archive");
    let backup_dir = temp_dir("cp_backup");
    let restore_dir = temp_dir("cp_restore");

    let cfg = WalConfig::new(&data_dir)
        .with_sync_mode(WalSyncMode::Strict)
        .with_segment_size_bytes(256);
    let mut writer = WalWriter::open(cfg).unwrap();
    let mut cp_builder = FuzzyCheckpointBuilder::new();

    // Full-page write for page 7 before subsequent delta.
    let fpw_payload = FullPageImage {
        page_id: 7,
        page_lsn: 1,
        data: vec![0x77; 64],
    }
    .encode();
    let lsn_fpw = writer
        .append(WalRecordType::FullPageWrite, 20, 0, 7, 300, fpw_payload)
        .unwrap();
    cp_builder.record_begin(20, lsn_fpw);
    cp_builder.record_dirty_page(7, lsn_fpw);

    let lsn_ins = writer
        .append(
            WalRecordType::Insert,
            20,
            lsn_fpw,
            7,
            301,
            b"delta".to_vec(),
        )
        .unwrap();
    cp_builder.record_txn_lsn(20, lsn_ins);

    // Emit fuzzy checkpoint while txn 20 is active.
    let cp = cp_builder.write_to_wal(&mut writer, 302).unwrap();
    let master = MasterRecord::from_checkpoint(&cp);
    save_master_record(&data_dir, &master).unwrap();
    assert_eq!(load_master_record(&data_dir).unwrap(), Some(master));

    // Commit txn 20 after checkpoint.
    writer
        .append(WalRecordType::Commit, 20, lsn_ins, 0, 303, Vec::new())
        .unwrap();

    // Archive segments through LocalArchiveHook.
    let mut archiver = LocalArchiveHook::new(&archive_dir).unwrap();
    for (path, first_lsn, last_lsn) in writer.segment_lsn_ranges() {
        archiver
            .archive_segment(&path, first_lsn, last_lsn)
            .unwrap();
    }
    assert!(archiver.archived_count() >= 1);
    assert_eq!(archiver.archive_lag(writer.flushed_lsn()), 0);

    // Create checksummed backup and restore into fresh directory.
    let manifest = create_backup(&data_dir, &backup_dir).unwrap();
    assert!(!manifest.files.is_empty());
    restore_backup(&backup_dir, &restore_dir).unwrap();

    // Verify recovery from restored backup and checkpoint record.
    let restored_writer =
        WalWriter::open(WalConfig::new(&restore_dir).with_sync_mode(WalSyncMode::Strict)).unwrap();
    let records = restored_writer.read_all_records().unwrap();
    let cp_from_wal = records
        .iter()
        .find(|r| r.record_type == WalRecordType::Checkpoint)
        .map(|r| CheckpointRecord::decode(&r.payload).unwrap())
        .unwrap();
    assert_eq!(cp_from_wal, cp);

    let plan = recover_from_wal(&records, Some(&cp_from_wal), None, None);
    assert_eq!(plan.analysis.committed_txns, vec![20]);
    assert_eq!(plan.applied_full_page_writes, 1);
    assert!(plan.redo_actions[0].is_full_page_write);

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
    assert_eq!(pages.get(&7).unwrap().as_slice(), [0x77u8; 64].as_slice());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&archive_dir);
    let _ = fs::remove_dir_all(&backup_dir);
    let _ = fs::remove_dir_all(&restore_dir);
}
