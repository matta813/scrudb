//! Integration tests for Milestone M4: MVCC, CLOG, SSI, Savepoints, LockManager, and Vacuum.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use scrudb_common::SqlState;
use scrudb_storage::{
    IsolationLevel, LockManager, LockMode, LockTarget, RowId, RowKey, TransactionManager, TxnState,
};

fn key(slot: u16) -> RowKey {
    RowKey::new(1, RowId::new(0, slot))
}

fn encode_i64(val: i64) -> Vec<u8> {
    val.to_le_bytes().to_vec()
}

fn decode_i64(bytes: &[u8]) -> i64 {
    let arr: [u8; 8] = bytes.try_into().expect("8-byte i64 payload");
    i64::from_le_bytes(arr)
}

#[test]
fn snapshot_isolation_repeatable_read_and_first_committer_wins() {
    let tm = TransactionManager::new();
    let k = key(0);

    // Seed initial row.
    let setup = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    tm.insert(setup, k, b"initial".to_vec()).unwrap();
    tm.commit(setup).unwrap();

    // T1 and T2 start concurrently under Snapshot Isolation.
    let t1 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    let t2 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();

    assert_eq!(
        tm.read(t1, k).unwrap().as_deref(),
        Some(b"initial".as_slice())
    );
    assert_eq!(
        tm.read(t2, k).unwrap().as_deref(),
        Some(b"initial".as_slice())
    );

    // T1 updates and commits first.
    tm.update(t1, k, b"from_t1".to_vec()).unwrap();
    tm.commit(t1).unwrap();

    // T2 still observes its original snapshot ("initial").
    assert_eq!(
        tm.read(t2, k).unwrap().as_deref(),
        Some(b"initial".as_slice())
    );

    // T2 attempting to update the same row must fail with 40001 (first-committer-wins).
    let err = tm
        .update(t2, k, b"from_t2".to_vec())
        .expect_err("concurrent write conflict should fail");
    assert_eq!(err.sql_state(), SqlState::SERIALIZATION_FAILURE);
    tm.abort(t2).unwrap();
    assert_eq!(tm.txn_state(t2).unwrap(), TxnState::Aborted);

    // A fresh transaction sees T1's committed value.
    let t3 = tm.begin(IsolationLevel::SnapshotIsolation, true).unwrap();
    assert_eq!(
        tm.read(t3, k).unwrap().as_deref(),
        Some(b"from_t1".as_slice())
    );
    tm.commit(t3).unwrap();
}

#[test]
fn ssi_detects_write_skew() {
    let tm = TransactionManager::new();
    let a = key(1);
    let b = key(2);

    // Setup two on-call doctors A=1, B=1.
    let setup = tm.begin(IsolationLevel::Serializable, false).unwrap();
    tm.insert(setup, a, b"on".to_vec()).unwrap();
    tm.insert(setup, b, b"on".to_vec()).unwrap();
    tm.commit(setup).unwrap();

    // Classic write-skew: T1 reads A and B, updates B; T2 reads A and B, updates A.
    let t1 = tm.begin(IsolationLevel::Serializable, false).unwrap();
    let t2 = tm.begin(IsolationLevel::Serializable, false).unwrap();

    assert_eq!(tm.read(t1, a).unwrap().as_deref(), Some(b"on".as_slice()));
    assert_eq!(tm.read(t1, b).unwrap().as_deref(), Some(b"on".as_slice()));
    assert_eq!(tm.read(t2, a).unwrap().as_deref(), Some(b"on".as_slice()));
    assert_eq!(tm.read(t2, b).unwrap().as_deref(), Some(b"on".as_slice()));

    tm.update(t1, b, b"off".to_vec()).unwrap();
    tm.update(t2, a, b"off".to_vec()).unwrap();

    let c1 = tm.commit(t1);
    let c2 = tm.commit(t2);

    // Exactly one must fail with 40001 to prevent write skew.
    match (c1, c2) {
        (Ok(_), Err(err)) | (Err(err), Ok(_)) => {
            assert_eq!(err.sql_state(), SqlState::SERIALIZATION_FAILURE);
        }
        (Ok(_), Ok(_)) => panic!("both write-skew transactions committed under SSI"),
        (Err(e1), Err(e2)) => {
            assert_eq!(e1.sql_state(), SqlState::SERIALIZATION_FAILURE);
            assert_eq!(e2.sql_state(), SqlState::SERIALIZATION_FAILURE);
        }
    }
}

#[test]
fn savepoint_rollback_and_release() {
    let tm = TransactionManager::new();
    let k1 = key(10);
    let k2 = key(11);

    let txn = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    tm.insert(txn, k1, b"keep".to_vec()).unwrap();

    tm.savepoint(txn, "sp1").unwrap();
    tm.update(txn, k1, b"reverted_update".to_vec()).unwrap();
    tm.insert(txn, k2, b"reverted_insert".to_vec()).unwrap();
    assert_eq!(
        tm.read(txn, k1).unwrap().as_deref(),
        Some(b"reverted_update".as_slice())
    );
    assert_eq!(
        tm.read(txn, k2).unwrap().as_deref(),
        Some(b"reverted_insert".as_slice())
    );

    tm.rollback_to_savepoint(txn, "sp1").unwrap();
    assert_eq!(
        tm.read(txn, k1).unwrap().as_deref(),
        Some(b"keep".as_slice())
    );
    assert_eq!(tm.read(txn, k2).unwrap(), None);

    // Savepoint remains usable after rollback.
    tm.insert(txn, k2, b"final".to_vec()).unwrap();
    tm.release_savepoint(txn, "sp1").unwrap();
    tm.commit(txn).unwrap();

    let reader = tm.begin(IsolationLevel::SnapshotIsolation, true).unwrap();
    assert_eq!(
        tm.read(reader, k1).unwrap().as_deref(),
        Some(b"keep".as_slice())
    );
    assert_eq!(
        tm.read(reader, k2).unwrap().as_deref(),
        Some(b"final".as_slice())
    );
    tm.commit(reader).unwrap();
}

#[test]
fn read_only_transaction_rejects_writes() {
    let tm = TransactionManager::new();
    let k = key(20);

    let ro = tm.begin(IsolationLevel::SnapshotIsolation, true).unwrap();
    let ins_err = tm
        .insert(ro, k, b"nope".to_vec())
        .expect_err("INSERT denied");
    assert_eq!(ins_err.sql_state(), SqlState::READ_ONLY_SQL_TRANSACTION);

    let upd_err = tm
        .update(ro, k, b"nope".to_vec())
        .expect_err("UPDATE denied");
    assert_eq!(upd_err.sql_state(), SqlState::READ_ONLY_SQL_TRANSACTION);

    let del_err = tm.delete(ro, k).expect_err("DELETE denied");
    assert_eq!(del_err.sql_state(), SqlState::READ_ONLY_SQL_TRANSACTION);

    tm.commit(ro).unwrap();
}

#[test]
fn deadlock_cycle_detection() {
    let lm = Arc::new(LockManager::new());
    let target_a = LockTarget::Row(1, RowId::new(0, 1));
    let target_b = LockTarget::Row(1, RowId::new(0, 2));
    let barrier = Arc::new(Barrier::new(2));

    let lm1 = Arc::clone(&lm);
    let b1 = Arc::clone(&barrier);
    let t1 = thread::spawn(move || {
        lm1.acquire(1, target_a, LockMode::X).unwrap();
        b1.wait();
        // Slight delay so T2 enters wait-for state or races directly into cycle.
        thread::sleep(Duration::from_millis(10));
        let res = lm1.acquire(1, target_b, LockMode::X);
        lm1.release_all(1);
        res
    });

    let lm2 = Arc::clone(&lm);
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        lm2.acquire(2, target_b, LockMode::X).unwrap();
        b2.wait();
        let res = lm2.acquire(2, target_a, LockMode::X);
        lm2.release_all(2);
        res
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    match (r1, r2) {
        (Ok(()), Err(err)) | (Err(err), Ok(())) => {
            assert_eq!(err.sql_state(), SqlState::DEADLOCK_DETECTED);
        }
        (Ok(()), Ok(())) => panic!("deadlock cycle was not detected"),
        (Err(e1), Err(e2)) => {
            assert_eq!(e1.sql_state(), SqlState::DEADLOCK_DETECTED);
            assert_eq!(e2.sql_state(), SqlState::DEADLOCK_DETECTED);
        }
    }
    assert_eq!(lm.lock_count(), 0);
    assert_eq!(lm.waiter_count(), 0);
}

#[test]
fn vacuum_reclaims_obsolete_versions() {
    let tm = TransactionManager::new();
    let k = key(30);

    let t1 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    tm.insert(t1, k, b"v1".to_vec()).unwrap();
    tm.commit(t1).unwrap();

    let t2 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    tm.update(t2, k, b"v2".to_vec()).unwrap();
    tm.commit(t2).unwrap();

    let t3 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    tm.update(t3, k, b"v3".to_vec()).unwrap();
    tm.commit(t3).unwrap();

    assert_eq!(tm.version_count().unwrap(), 3);

    // Hold an old snapshot? No active txns -> oldest_active_ts is strictly past t3.
    let oldest = tm.oldest_active_ts().unwrap();
    let stats = tm.vacuum(oldest).unwrap();
    assert_eq!(stats.versions_scanned, 3);
    assert_eq!(stats.versions_reclaimed, 2);
    assert_eq!(stats.chains_removed, 0);
    assert_eq!(tm.version_count().unwrap(), 1);

    // Delete the final version and vacuum completely.
    let t4 = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    assert!(tm.delete(t4, k).unwrap());
    tm.commit(t4).unwrap();

    let oldest2 = tm.oldest_active_ts().unwrap();
    let stats2 = tm.vacuum(oldest2).unwrap();
    assert_eq!(stats2.versions_reclaimed, 1);
    assert_eq!(stats2.chains_removed, 1);
    assert_eq!(tm.version_count().unwrap(), 0);
}

#[test]
fn multithreaded_bank_transfer_conservation_invariant() {
    const ACCOUNTS: usize = 6;
    const INITIAL_BALANCE: i64 = 1_000;
    const THREADS: usize = 4;
    const TRANSFERS_PER_THREAD: usize = 60;
    const EXPECTED_TOTAL: i64 = (ACCOUNTS as i64) * INITIAL_BALANCE;

    let tm = Arc::new(TransactionManager::new());

    // Initialize accounts.
    let setup = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();
    for i in 0..ACCOUNTS {
        tm.insert(setup, key(i as u16), encode_i64(INITIAL_BALANCE))
            .unwrap();
    }
    tm.commit(setup).unwrap();

    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let tm = Arc::clone(&tm);
        handles.push(thread::spawn(move || {
            let mut seed: u64 = (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut committed = 0usize;
            while committed < TRANSFERS_PER_THREAD {
                // Deterministic pseudo-random pair and amount.
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let from = ((seed >> 16) as usize) % ACCOUNTS;
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let mut to = ((seed >> 16) as usize) % ACCOUNTS;
                if to == from {
                    to = (to + 1) % ACCOUNTS;
                }
                let amount = ((seed >> 32) as i64).abs() % 50 + 1;

                let (first, second) = if from < to { (from, to) } else { (to, from) };
                let txn = tm.begin(IsolationLevel::SnapshotIsolation, false).unwrap();

                // Lock in canonical order to avoid deadlocks.
                tm.acquire_lock(
                    txn,
                    LockTarget::Row(1, RowId::new(0, first as u16)),
                    LockMode::X,
                )
                .unwrap();
                tm.acquire_lock(
                    txn,
                    LockTarget::Row(1, RowId::new(0, second as u16)),
                    LockMode::X,
                )
                .unwrap();

                let bal_from = decode_i64(&tm.read(txn, key(from as u16)).unwrap().unwrap());
                let bal_to = decode_i64(&tm.read(txn, key(to as u16)).unwrap().unwrap());

                let u1 = tm.update(txn, key(from as u16), encode_i64(bal_from - amount));
                let u2 =
                    u1.and_then(|_| tm.update(txn, key(to as u16), encode_i64(bal_to + amount)));

                match u2.and_then(|_| tm.commit(txn)) {
                    Ok(_) => committed += 1,
                    Err(err) if err.is_retryable() => {
                        let _ = tm.abort(txn);
                    }
                    Err(err) => panic!("unexpected transfer error: {err}"),
                }
            }
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }

    // Verify total balance conservation invariant.
    let audit = tm.begin(IsolationLevel::SnapshotIsolation, true).unwrap();
    let mut total = 0i64;
    for i in 0..ACCOUNTS {
        let bal = decode_i64(&tm.read(audit, key(i as u16)).unwrap().unwrap());
        total += bal;
    }
    tm.commit(audit).unwrap();
    assert_eq!(total, EXPECTED_TOTAL);
}
