//! Multi-version concurrency control (MVCC), snapshots, SSI write-skew tracking,
//! savepoints, vacuum reclamation, and the central transaction manager.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use scrudb_common::{DbError, Result};

use crate::clog::CommitLog;
pub use crate::clog::{Timestamp, TxnState};
use crate::lock_manager::{LockManager, LockMode, LockTarget};
use crate::page::RowId;
pub use crate::wal::TxnId;

/// Identifier of an individual tuple version inside an [`MvccStore`].
pub type VersionId = u64;

/// Logical key uniquely identifying a row within a table.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct RowKey {
    /// Table identifier.
    pub table_id: u64,
    /// Physical row slot identifier.
    pub row_id: RowId,
}

impl RowKey {
    /// Creates a new [`RowKey`].
    pub const fn new(table_id: u64, row_id: RowId) -> Self {
        Self { table_id, row_id }
    }
}

/// SQL transaction isolation level.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum IsolationLevel {
    /// Each statement sees data committed before that statement began.
    ReadCommitted,
    /// Entire transaction sees a consistent snapshot taken at `BEGIN` (repeatable read).
    #[default]
    SnapshotIsolation,
    /// Snapshot Isolation augmented with SSI `rw`-antidependency tracking to prevent write skew.
    Serializable,
}

/// MVCC visibility header stored with every tuple version.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VersionHeader {
    /// Transaction ID that created this version.
    pub xmin: TxnId,
    /// Transaction ID that deleted or superseded this version, if any.
    pub xmax: Option<TxnId>,
    /// Pointer to the immediately older version in the same row's version chain.
    pub prev_version: Option<VersionId>,
}

impl VersionHeader {
    /// Creates a live [`VersionHeader`] inserted by `xmin`.
    pub const fn new(xmin: TxnId, prev_version: Option<VersionId>) -> Self {
        Self {
            xmin,
            xmax: None,
            prev_version,
        }
    }
}

/// A single versioned tuple stored inside a [`VersionChain`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TupleVersion {
    /// Unique identifier of this version.
    pub id: VersionId,
    /// MVCC visibility metadata.
    pub header: VersionHeader,
    /// Serialized row payload bytes.
    pub data: Vec<u8>,
}

/// Head pointer of a row's singly-linked version chain (newest version first).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VersionChain {
    /// Newest version in the chain, or `None` if empty.
    pub head: Option<VersionId>,
}

/// Snapshot captured for lock-free MVCC visibility checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    /// Transaction owning this snapshot.
    pub txn_id: TxnId,
    /// Logical timestamp when this snapshot was taken.
    pub start_ts: Timestamp,
    /// Transactions that were still active when this snapshot was taken.
    pub active_txns: BTreeSet<TxnId>,
    /// Oldest active transaction timestamp (or `start_ts` if none were active).
    pub watermark: Timestamp,
    /// Isolation level under which the snapshot is evaluated.
    pub isolation: IsolationLevel,
}

impl Snapshot {
    /// Returns `true` if a tuple version with `header` is visible to this snapshot
    /// given the current [`CommitLog`].
    pub fn is_visible(&self, header: &VersionHeader, clog: &CommitLog) -> bool {
        // 1. Check creator visibility (xmin).
        let creator_visible = if header.xmin == self.txn_id {
            true
        } else {
            match clog.get_state(header.xmin) {
                TxnState::Committed(commit_ts) => {
                    commit_ts <= self.start_ts && !self.active_txns.contains(&header.xmin)
                }
                TxnState::Active | TxnState::Aborted => false,
            }
        };

        if !creator_visible {
            return false;
        }

        // 2. Check deleter/superseder visibility (xmax).
        match header.xmax {
            None => true,
            Some(xmax) if xmax == self.txn_id => false,
            Some(xmax) => match clog.get_state(xmax) {
                TxnState::Committed(commit_ts) => {
                    !(commit_ts <= self.start_ts && !self.active_txns.contains(&xmax))
                }
                TxnState::Active | TxnState::Aborted => true,
            },
        }
    }
}

/// Statistics reported by [`MvccStore::vacuum`] and [`TransactionManager::vacuum`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VacuumStats {
    /// Total tuple versions inspected during the sweep.
    pub versions_scanned: usize,
    /// Dead tuple versions reclaimed and freed.
    pub versions_reclaimed: usize,
    /// Empty row version chains removed from the directory.
    pub chains_removed: usize,
}

/// Multi-version row store organized as linked version chains per [`RowKey`].
#[derive(Debug, Default)]
pub struct MvccStore {
    next_version_id: VersionId,
    versions: HashMap<VersionId, TupleVersion>,
    chains: HashMap<RowKey, VersionChain>,
}

impl MvccStore {
    /// Creates an empty [`MvccStore`].
    pub fn new() -> Self {
        Self {
            next_version_id: 1,
            versions: HashMap::new(),
            chains: HashMap::new(),
        }
    }

    /// Inserts a new head version for `key` owned by `xmin`, returning `(version_id, prev_head)`.
    pub fn insert_version(
        &mut self,
        key: RowKey,
        xmin: TxnId,
        data: Vec<u8>,
    ) -> (VersionId, Option<VersionId>) {
        let prev_head = self.chains.get(&key).and_then(|chain| chain.head);
        let id = self.next_version_id;
        self.next_version_id += 1;
        let version = TupleVersion {
            id,
            header: VersionHeader::new(xmin, prev_head),
            data,
        };
        self.versions.insert(id, version);
        self.chains.insert(key, VersionChain { head: Some(id) });
        (id, prev_head)
    }

    /// Looks up a tuple version by its [`VersionId`].
    pub fn get_version(&self, id: VersionId) -> Option<&TupleVersion> {
        self.versions.get(&id)
    }

    /// Looks up the current head [`VersionId`] of `key`.
    pub fn head_version_id(&self, key: RowKey) -> Option<VersionId> {
        self.chains.get(&key).and_then(|chain| chain.head)
    }

    /// Returns the version chain entry for `key`, if present.
    pub fn get_chain(&self, key: RowKey) -> Option<&VersionChain> {
        self.chains.get(&key)
    }

    /// Sets `xmax` on an existing version, returning its previous `xmax` value.
    pub fn set_xmax(
        &mut self,
        version_id: VersionId,
        xmax: Option<TxnId>,
    ) -> Option<Option<TxnId>> {
        let version = self.versions.get_mut(&version_id)?;
        let prev = version.header.xmax;
        version.header.xmax = xmax;
        Some(prev)
    }

    /// Reverts a previously inserted head version (used on abort and savepoint rollback).
    pub fn remove_version_and_restore_head(
        &mut self,
        key: RowKey,
        version_id: VersionId,
        prev_head: Option<VersionId>,
    ) {
        self.versions.remove(&version_id);
        if let Some(chain) = self.chains.get_mut(&key) {
            if chain.head == Some(version_id) {
                chain.head = prev_head;
            }
            if chain.head.is_none() {
                self.chains.remove(&key);
            }
        }
    }

    /// Walks the version chain for `key` and returns the newest version visible to `snapshot`.
    pub fn read_visible(
        &self,
        key: RowKey,
        snapshot: &Snapshot,
        clog: &CommitLog,
    ) -> Option<&TupleVersion> {
        let mut cursor = self.chains.get(&key).and_then(|c| c.head);
        while let Some(vid) = cursor {
            let version = self.versions.get(&vid)?;
            if snapshot.is_visible(&version.header, clog) {
                return Some(version);
            }
            cursor = version.header.prev_version;
        }
        None
    }

    /// Returns the total number of stored tuple versions (live + historical + dead).
    pub fn version_count(&self) -> usize {
        self.versions.len()
    }

    /// Returns the number of row keys currently tracked.
    pub fn chain_count(&self) -> usize {
        self.chains.len()
    }

    /// Reclaims aborted versions and versions deleted strictly before `oldest_active_ts`.
    pub fn vacuum(&mut self, oldest_active_ts: Timestamp, clog: &CommitLog) -> VacuumStats {
        let mut stats = VacuumStats::default();
        let keys: Vec<RowKey> = self.chains.keys().copied().collect();

        for key in keys {
            let mut cursor = self.chains.get(&key).and_then(|c| c.head);
            let mut surviving: Vec<VersionId> = Vec::new();
            let mut dead: Vec<VersionId> = Vec::new();

            while let Some(vid) = cursor {
                let Some(version) = self.versions.get(&vid) else {
                    break;
                };
                stats.versions_scanned += 1;
                let next = version.header.prev_version;
                let is_dead = is_version_reclaimable(&version.header, oldest_active_ts, clog);
                if is_dead {
                    dead.push(vid);
                } else {
                    surviving.push(vid);
                }
                cursor = next;
            }

            for vid in dead {
                self.versions.remove(&vid);
                stats.versions_reclaimed += 1;
            }

            if surviving.is_empty() {
                self.chains.remove(&key);
                stats.chains_removed += 1;
            } else {
                // Rebuild prev_version links across surviving versions (newest first).
                for idx in 0..surviving.len() {
                    let prev = surviving.get(idx + 1).copied();
                    if let Some(version) = self.versions.get_mut(&surviving[idx]) {
                        version.header.prev_version = prev;
                    }
                }
                self.chains.insert(
                    key,
                    VersionChain {
                        head: Some(surviving[0]),
                    },
                );
            }
        }

        stats
    }
}

fn is_version_reclaimable(
    header: &VersionHeader,
    oldest_active_ts: Timestamp,
    clog: &CommitLog,
) -> bool {
    if clog.get_state(header.xmin).is_aborted() {
        return true;
    }
    if let Some(xmax) = header.xmax
        && let TxnState::Committed(del_ts) = clog.get_state(xmax)
        && del_ts < oldest_active_ts
    {
        return true;
    }
    false
}

/// Serializable Snapshot Isolation (SSI) conflict tracker.
///
/// Tracks `rw`-antidependency edges (`reader -rw-> writer`) between transactions.
/// Any transaction that becomes a pivot with both an incoming (`in_conflict`) and an
/// outgoing (`out_conflict`) `rw`-antidependency edge forms a dangerous structure and
/// must be aborted with [`scrudb_common::SqlState::SERIALIZATION_FAILURE`] (`40001`).
#[derive(Debug, Default)]
pub struct SsiTracker {
    reads_by_txn: HashMap<TxnId, HashSet<RowKey>>,
    writes_by_txn: HashMap<TxnId, HashSet<RowKey>>,
    readers_by_key: HashMap<RowKey, HashSet<TxnId>>,
    writers_by_key: HashMap<RowKey, HashSet<TxnId>>,
    in_conflicts: HashMap<TxnId, HashSet<TxnId>>,
    out_conflicts: HashMap<TxnId, HashSet<TxnId>>,
    start_ts_by_txn: HashMap<TxnId, Timestamp>,
    commit_ts_by_txn: HashMap<TxnId, Timestamp>,
}

impl SsiTracker {
    /// Creates an empty [`SsiTracker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a `SERIALIZABLE` transaction with its snapshot start timestamp.
    pub fn register_txn(&mut self, txn_id: TxnId, start_ts: Timestamp) {
        self.start_ts_by_txn.insert(txn_id, start_ts);
    }

    /// Records that `txn_id` read `key` and establishes any `rw` edges to concurrent writers.
    pub fn record_read(&mut self, txn_id: TxnId, key: RowKey) {
        self.reads_by_txn.entry(txn_id).or_default().insert(key);
        self.readers_by_key.entry(key).or_default().insert(txn_id);

        let reader_start = self.start_ts_by_txn.get(&txn_id).copied().unwrap_or(0);
        if let Some(writers) = self.writers_by_key.get(&key) {
            let concurrent_writers: Vec<TxnId> = writers
                .iter()
                .copied()
                .filter(|&w| {
                    if w == txn_id {
                        return false;
                    }
                    match self.commit_ts_by_txn.get(&w) {
                        None => true,
                        Some(&commit_ts) => commit_ts > reader_start,
                    }
                })
                .collect();
            for writer in concurrent_writers {
                self.record_rw_conflict(txn_id, writer);
            }
        }
    }

    /// Records that `txn_id` wrote `key` and establishes any `rw` edges from concurrent readers.
    pub fn record_write(&mut self, txn_id: TxnId, key: RowKey) {
        self.writes_by_txn.entry(txn_id).or_default().insert(key);
        self.writers_by_key
            .entry(key)
            .or_default()
            .insert(key_to_txn(txn_id));

        let writer_start = self.start_ts_by_txn.get(&txn_id).copied().unwrap_or(0);
        if let Some(readers) = self.readers_by_key.get(&key) {
            let concurrent_readers: Vec<TxnId> = readers
                .iter()
                .copied()
                .filter(|&r| {
                    if r == txn_id {
                        return false;
                    }
                    match self.commit_ts_by_txn.get(&r) {
                        None => true,
                        Some(&commit_ts) => commit_ts > writer_start,
                    }
                })
                .collect();
            for reader in concurrent_readers {
                self.record_rw_conflict(reader, txn_id);
            }
        }
    }

    /// Records a directed `rw`-antidependency edge `reader -rw-> writer`.
    pub fn record_rw_conflict(&mut self, reader: TxnId, writer: TxnId) {
        if reader == writer {
            return;
        }
        self.out_conflicts.entry(reader).or_default().insert(writer);
        self.in_conflicts.entry(writer).or_default().insert(reader);
    }

    /// Returns `true` if `txn_id` has at least one incoming `rw`-antidependency edge.
    pub fn has_in_conflict(&self, txn_id: TxnId) -> bool {
        self.in_conflicts
            .get(&txn_id)
            .is_some_and(|s| !s.is_empty())
    }

    /// Returns `true` if `txn_id` has at least one outgoing `rw`-antidependency edge.
    pub fn has_out_conflict(&self, txn_id: TxnId) -> bool {
        self.out_conflicts
            .get(&txn_id)
            .is_some_and(|s| !s.is_empty())
    }

    /// Returns `true` if `txn_id` is part of a dangerous `in + out` conflict structure.
    pub fn is_dangerous_pivot(&self, txn_id: TxnId) -> bool {
        self.has_in_conflict(txn_id) && self.has_out_conflict(txn_id)
    }

    /// Verifies that committing `txn_id` does not materialize a dangerous SSI structure.
    pub fn check_commit(&self, txn_id: TxnId) -> Result<()> {
        if self.is_dangerous_pivot(txn_id) {
            return Err(DbError::serialization_failure(format!(
                "could not serialize access due to read/write dependencies among transactions (txn {txn_id})"
            )));
        }
        Ok(())
    }

    /// Marks `txn_id` as committed so subsequent concurrent writers still detect `rw` edges.
    pub fn mark_committed(&mut self, txn_id: TxnId, commit_ts: Timestamp) {
        self.commit_ts_by_txn.insert(txn_id, commit_ts);
    }

    /// Removes all tracking state for an aborted or obsolete transaction.
    pub fn remove_txn(&mut self, txn_id: TxnId) {
        if let Some(reads) = self.reads_by_txn.remove(&txn_id) {
            for key in reads {
                if let Some(set) = self.readers_by_key.get_mut(&key) {
                    set.remove(&txn_id);
                    if set.is_empty() {
                        self.readers_by_key.remove(&key);
                    }
                }
            }
        }
        if let Some(writes) = self.writes_by_txn.remove(&txn_id) {
            for key in writes {
                if let Some(set) = self.writers_by_key.get_mut(&key) {
                    set.remove(&txn_id);
                    if set.is_empty() {
                        self.writers_by_key.remove(&key);
                    }
                }
            }
        }
        if let Some(ins) = self.in_conflicts.remove(&txn_id) {
            for other in ins {
                if let Some(outs) = self.out_conflicts.get_mut(&other) {
                    outs.remove(&txn_id);
                    if outs.is_empty() {
                        self.out_conflicts.remove(&other);
                    }
                }
            }
        }
        if let Some(outs) = self.out_conflicts.remove(&txn_id) {
            for other in outs {
                if let Some(ins) = self.in_conflicts.get_mut(&other) {
                    ins.remove(&txn_id);
                    if ins.is_empty() {
                        self.in_conflicts.remove(&other);
                    }
                }
            }
        }
        self.start_ts_by_txn.remove(&txn_id);
        self.commit_ts_by_txn.remove(&txn_id);
    }

    /// Garbage-collects committed transactions whose `commit_ts < oldest_active_ts`.
    pub fn gc_before(&mut self, oldest_active_ts: Timestamp) {
        let stale: Vec<TxnId> = self
            .commit_ts_by_txn
            .iter()
            .filter_map(|(&txn_id, &commit_ts)| {
                if commit_ts < oldest_active_ts {
                    Some(txn_id)
                } else {
                    None
                }
            })
            .collect();
        for txn_id in stale {
            self.remove_txn(txn_id);
        }
    }
}

#[inline]
const fn key_to_txn(txn_id: TxnId) -> TxnId {
    txn_id
}

#[derive(Clone, Debug)]
enum UndoOp {
    InsertVersion {
        key: RowKey,
        version_id: VersionId,
        prev_head: Option<VersionId>,
    },
    SetXmax {
        version_id: VersionId,
        prev_xmax: Option<TxnId>,
    },
}

#[derive(Clone, Debug)]
struct Savepoint {
    name: String,
    undo_len: usize,
    write_set_len: usize,
}

#[derive(Debug)]
struct ActiveTxn {
    txn_id: TxnId,
    isolation: IsolationLevel,
    read_only: bool,
    snapshot: Snapshot,
    write_keys: Vec<RowKey>,
    write_set: HashSet<RowKey>,
    undo_log: Vec<UndoOp>,
    savepoints: Vec<Savepoint>,
}

#[derive(Debug)]
struct TxnManagerInner {
    next_txn_id: TxnId,
    next_ts: Timestamp,
    active_txns: HashMap<TxnId, ActiveTxn>,
    committed_writes: HashMap<RowKey, Timestamp>,
    clog: CommitLog,
    store: MvccStore,
    ssi: SsiTracker,
}

impl TxnManagerInner {
    fn new(clog: CommitLog) -> Self {
        Self {
            next_txn_id: 1,
            next_ts: 1,
            active_txns: HashMap::new(),
            committed_writes: HashMap::new(),
            clog,
            store: MvccStore::new(),
            ssi: SsiTracker::new(),
        }
    }

    fn take_snapshot(
        &self,
        txn_id: TxnId,
        start_ts: Timestamp,
        isolation: IsolationLevel,
    ) -> Snapshot {
        let active_txns: BTreeSet<TxnId> = self
            .active_txns
            .keys()
            .copied()
            .filter(|&id| id != txn_id)
            .collect();
        let watermark = self
            .active_txns
            .values()
            .filter(|t| t.txn_id != txn_id)
            .map(|t| t.snapshot.start_ts)
            .min()
            .unwrap_or(start_ts);
        Snapshot {
            txn_id,
            start_ts,
            active_txns,
            watermark,
            isolation,
        }
    }

    fn oldest_active_ts(&self) -> Timestamp {
        self.active_txns
            .values()
            .map(|t| t.snapshot.start_ts)
            .min()
            .unwrap_or(self.next_ts)
    }

    fn apply_undo(store: &mut MvccStore, undo_log: &mut Vec<UndoOp>, target_len: usize) {
        while undo_log.len() > target_len {
            if let Some(op) = undo_log.pop() {
                match op {
                    UndoOp::InsertVersion {
                        key,
                        version_id,
                        prev_head,
                    } => {
                        store.remove_version_and_restore_head(key, version_id, prev_head);
                    }
                    UndoOp::SetXmax {
                        version_id,
                        prev_xmax,
                    } => {
                        store.set_xmax(version_id, prev_xmax);
                    }
                }
            }
        }
    }

    fn abort_inner(&mut self, txn_id: TxnId) -> Result<()> {
        let mut txn = self.active_txns.remove(&txn_id).ok_or_else(|| {
            DbError::invalid_input(format!("unknown active transaction {txn_id}"))
        })?;
        Self::apply_undo(&mut self.store, &mut txn.undo_log, 0);
        self.clog.mark_aborted(txn_id);
        self.ssi.remove_txn(txn_id);
        Ok(())
    }
}

/// Thread-safe coordinator for MVCC transactions, snapshots, savepoints, SSI, locking, and vacuum.
#[derive(Debug)]
pub struct TransactionManager {
    inner: Mutex<TxnManagerInner>,
    lock_manager: LockManager,
}

impl Default for TransactionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionManager {
    /// Creates a new [`TransactionManager`] with an in-memory [`CommitLog`].
    pub fn new() -> Self {
        Self::with_clog(CommitLog::new())
    }

    /// Creates a new [`TransactionManager`] backed by the provided [`CommitLog`].
    pub fn with_clog(clog: CommitLog) -> Self {
        Self {
            inner: Mutex::new(TxnManagerInner::new(clog)),
            lock_manager: LockManager::new(),
        }
    }

    /// Returns a reference to the integrated [`LockManager`].
    pub fn lock_manager(&self) -> &LockManager {
        &self.lock_manager
    }

    /// Begins a new transaction with the given [`IsolationLevel`] and `read_only` flag.
    pub fn begin(&self, isolation: IsolationLevel, read_only: bool) -> Result<TxnId> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let txn_id = guard.next_txn_id;
        guard.next_txn_id += 1;
        let start_ts = guard.next_ts;
        guard.next_ts += 1;

        let snapshot = guard.take_snapshot(txn_id, start_ts, isolation);
        guard.clog.mark_active(txn_id);
        if isolation == IsolationLevel::Serializable {
            guard.ssi.register_txn(txn_id, start_ts);
        }
        guard.active_txns.insert(
            txn_id,
            ActiveTxn {
                txn_id,
                isolation,
                read_only,
                snapshot,
                write_keys: Vec::new(),
                write_set: HashSet::new(),
                undo_log: Vec::new(),
                savepoints: Vec::new(),
            },
        );
        Ok(txn_id)
    }

    /// Returns a copy of the transaction's current [`Snapshot`].
    pub fn snapshot(&self, txn_id: TxnId) -> Result<Snapshot> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        guard
            .active_txns
            .get(&txn_id)
            .map(|t| t.snapshot.clone())
            .ok_or_else(|| DbError::invalid_input(format!("unknown active transaction {txn_id}")))
    }

    /// Returns the lifecycle [`TxnState`] of `txn_id` from the [`CommitLog`].
    pub fn txn_state(&self, txn_id: TxnId) -> Result<TxnState> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        Ok(guard.clog.get_state(txn_id))
    }

    /// Returns the oldest active snapshot start timestamp (or next timestamp if none active).
    pub fn oldest_active_ts(&self) -> Result<Timestamp> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        Ok(guard.oldest_active_ts())
    }

    /// Reads the visible version of `key` for `txn_id` without acquiring row locks.
    ///
    /// For [`IsolationLevel::ReadCommitted`], a fresh statement snapshot is taken automatically.
    /// For [`IsolationLevel::Serializable`], the read is recorded with [`SsiTracker`].
    pub fn read(&self, txn_id: TxnId, key: RowKey) -> Result<Option<Vec<u8>>> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let (isolation, snapshot) = {
            let txn = guard.active_txns.get(&txn_id).ok_or_else(|| {
                DbError::invalid_input(format!("unknown active transaction {txn_id}"))
            })?;
            (txn.isolation, txn.snapshot.clone())
        };

        let effective_snapshot = if isolation == IsolationLevel::ReadCommitted {
            let stmt_ts = guard.next_ts;
            guard.take_snapshot(txn_id, stmt_ts, isolation)
        } else {
            snapshot
        };

        if isolation == IsolationLevel::Serializable {
            guard.ssi.record_read(txn_id, key);
        }

        Ok(guard
            .store
            .read_visible(key, &effective_snapshot, &guard.clog)
            .map(|v| v.data.clone()))
    }

    /// Inserts a new row version at `key` on behalf of `txn_id`.
    ///
    /// Rejects `READ ONLY` transactions with `25006`.
    pub fn insert(&self, txn_id: TxnId, key: RowKey, data: Vec<u8>) -> Result<VersionId> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let (read_only, isolation) = {
            let txn = guard.active_txns.get(&txn_id).ok_or_else(|| {
                DbError::invalid_input(format!("unknown active transaction {txn_id}"))
            })?;
            (txn.read_only, txn.isolation)
        };
        if read_only {
            return Err(DbError::read_only_sql_transaction(format!(
                "cannot execute INSERT in a read-only transaction (txn {txn_id})"
            )));
        }

        let (version_id, prev_head) = guard.store.insert_version(key, txn_id, data);
        if isolation == IsolationLevel::Serializable {
            guard.ssi.record_write(txn_id, key);
        }
        if let Some(txn) = guard.active_txns.get_mut(&txn_id) {
            txn.undo_log.push(UndoOp::InsertVersion {
                key,
                version_id,
                prev_head,
            });
            txn.write_keys.push(key);
            txn.write_set.insert(key);
        }
        Ok(version_id)
    }

    /// Updates the currently visible version at `key` with `new_data` on behalf of `txn_id`.
    ///
    /// Enforces `READ ONLY` (`25006`) and first-committer-wins conflict detection (`40001`).
    pub fn update(&self, txn_id: TxnId, key: RowKey, new_data: Vec<u8>) -> Result<VersionId> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let (read_only, isolation, start_ts, snapshot) = {
            let txn = guard.active_txns.get(&txn_id).ok_or_else(|| {
                DbError::invalid_input(format!("unknown active transaction {txn_id}"))
            })?;
            (
                txn.read_only,
                txn.isolation,
                txn.snapshot.start_ts,
                txn.snapshot.clone(),
            )
        };
        if read_only {
            return Err(DbError::read_only_sql_transaction(format!(
                "cannot execute UPDATE in a read-only transaction (txn {txn_id})"
            )));
        }

        // First-committer-wins check for snapshot/serializable transactions.
        if matches!(
            isolation,
            IsolationLevel::SnapshotIsolation | IsolationLevel::Serializable
        ) && let Some(&last_commit_ts) = guard.committed_writes.get(&key)
            && last_commit_ts > start_ts
        {
            return Err(DbError::serialization_failure(format!(
                "could not serialize access due to concurrent update on {key:?} (txn {txn_id})"
            )));
        }

        let visible_id = guard
            .store
            .read_visible(key, &snapshot, &guard.clog)
            .map(|v| v.id);

        if let Some(old_id) = visible_id {
            let prev_xmax = guard.store.set_xmax(old_id, Some(txn_id)).flatten();
            if let Some(txn) = guard.active_txns.get_mut(&txn_id) {
                txn.undo_log.push(UndoOp::SetXmax {
                    version_id: old_id,
                    prev_xmax,
                });
            }
        }

        let (version_id, prev_head) = guard.store.insert_version(key, txn_id, new_data);
        if isolation == IsolationLevel::Serializable {
            guard.ssi.record_write(txn_id, key);
        }
        if let Some(txn) = guard.active_txns.get_mut(&txn_id) {
            txn.undo_log.push(UndoOp::InsertVersion {
                key,
                version_id,
                prev_head,
            });
            txn.write_keys.push(key);
            txn.write_set.insert(key);
        }
        Ok(version_id)
    }

    /// Marks the currently visible version at `key` as deleted on behalf of `txn_id`.
    ///
    /// Rejects `READ ONLY` transactions with `25006`.
    pub fn delete(&self, txn_id: TxnId, key: RowKey) -> Result<bool> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let (read_only, isolation, start_ts, snapshot) = {
            let txn = guard.active_txns.get(&txn_id).ok_or_else(|| {
                DbError::invalid_input(format!("unknown active transaction {txn_id}"))
            })?;
            (
                txn.read_only,
                txn.isolation,
                txn.snapshot.start_ts,
                txn.snapshot.clone(),
            )
        };
        if read_only {
            return Err(DbError::read_only_sql_transaction(format!(
                "cannot execute DELETE in a read-only transaction (txn {txn_id})"
            )));
        }

        if matches!(
            isolation,
            IsolationLevel::SnapshotIsolation | IsolationLevel::Serializable
        ) && let Some(&last_commit_ts) = guard.committed_writes.get(&key)
            && last_commit_ts > start_ts
        {
            return Err(DbError::serialization_failure(format!(
                "could not serialize access due to concurrent delete on {key:?} (txn {txn_id})"
            )));
        }

        let Some(old_id) = guard
            .store
            .read_visible(key, &snapshot, &guard.clog)
            .map(|v| v.id)
        else {
            return Ok(false);
        };

        let prev_xmax = guard.store.set_xmax(old_id, Some(txn_id)).flatten();
        if isolation == IsolationLevel::Serializable {
            guard.ssi.record_write(txn_id, key);
        }
        if let Some(txn) = guard.active_txns.get_mut(&txn_id) {
            txn.undo_log.push(UndoOp::SetXmax {
                version_id: old_id,
                prev_xmax,
            });
            txn.write_keys.push(key);
            txn.write_set.insert(key);
        }
        Ok(true)
    }

    /// Creates a named savepoint within `txn_id`.
    pub fn savepoint(&self, txn_id: TxnId, name: impl Into<String>) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let txn = guard.active_txns.get_mut(&txn_id).ok_or_else(|| {
            DbError::invalid_input(format!("unknown active transaction {txn_id}"))
        })?;
        let sp = Savepoint {
            name: name.into(),
            undo_len: txn.undo_log.len(),
            write_set_len: txn.write_keys.len(),
        };
        txn.savepoints.push(sp);
        Ok(())
    }

    /// Rolls back all changes made by `txn_id` after the named savepoint.
    ///
    /// The savepoint itself remains active (PostgreSQL semantics).
    pub fn rollback_to_savepoint(&self, txn_id: TxnId, name: &str) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let target_undo_len = {
            let txn = guard.active_txns.get_mut(&txn_id).ok_or_else(|| {
                DbError::invalid_input(format!("unknown active transaction {txn_id}"))
            })?;
            let pos = txn
                .savepoints
                .iter()
                .rposition(|sp| sp.name == name)
                .ok_or_else(|| {
                    DbError::invalid_input(format!(
                        "savepoint '{name}' does not exist in txn {txn_id}"
                    ))
                })?;
            let sp = txn.savepoints[pos].clone();
            txn.savepoints.truncate(pos + 1);
            txn.write_keys.truncate(sp.write_set_len);
            txn.write_set = txn.write_keys.iter().copied().collect();
            sp.undo_len
        };

        let mut undo_log = guard
            .active_txns
            .get_mut(&txn_id)
            .map(|t| std::mem::take(&mut t.undo_log))
            .unwrap_or_default();
        TxnManagerInner::apply_undo(&mut guard.store, &mut undo_log, target_undo_len);
        if let Some(txn) = guard.active_txns.get_mut(&txn_id) {
            txn.undo_log = undo_log;
        }
        Ok(())
    }

    /// Releases (discards) the named savepoint and any savepoints created after it.
    pub fn release_savepoint(&self, txn_id: TxnId, name: &str) -> Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let txn = guard.active_txns.get_mut(&txn_id).ok_or_else(|| {
            DbError::invalid_input(format!("unknown active transaction {txn_id}"))
        })?;
        let pos = txn
            .savepoints
            .iter()
            .rposition(|sp| sp.name == name)
            .ok_or_else(|| {
                DbError::invalid_input(format!("savepoint '{name}' does not exist in txn {txn_id}"))
            })?;
        txn.savepoints.truncate(pos);
        Ok(())
    }

    /// Acquires a lock on `target` via the integrated [`LockManager`].
    pub fn acquire_lock(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> Result<()> {
        self.lock_manager.acquire(txn_id, target, mode)
    }

    /// Commits `txn_id`, returning its assigned commit timestamp.
    ///
    /// Performs first-committer-wins write-write conflict detection and SSI dangerous-structure
    /// checking, aborting the transaction and returning `40001` on conflict.
    pub fn commit(&self, txn_id: TxnId) -> Result<Timestamp> {
        let result = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;

            let (isolation, start_ts, write_set) = {
                let txn = guard.active_txns.get(&txn_id).ok_or_else(|| {
                    DbError::invalid_input(format!("unknown active transaction {txn_id}"))
                })?;
                (txn.isolation, txn.snapshot.start_ts, txn.write_set.clone())
            };

            // First-committer-wins write-write conflict check.
            let mut conflict_err: Option<DbError> = None;
            if matches!(
                isolation,
                IsolationLevel::SnapshotIsolation | IsolationLevel::Serializable
            ) {
                for &key in &write_set {
                    if let Some(&last_commit_ts) = guard.committed_writes.get(&key)
                        && last_commit_ts > start_ts
                    {
                        conflict_err = Some(DbError::serialization_failure(format!(
                            "write-write conflict on {key:?} (txn {txn_id})"
                        )));
                        break;
                    }
                }
            }

            if let Some(err) = conflict_err {
                guard.abort_inner(txn_id)?;
                Err(err)
            } else if isolation == IsolationLevel::Serializable
                && let Err(err) = guard.ssi.check_commit(txn_id)
            {
                // SSI write-skew dangerous-structure check.
                guard.abort_inner(txn_id)?;
                Err(err)
            } else {
                let commit_ts = guard.next_ts;
                guard.next_ts += 1;

                guard.active_txns.remove(&txn_id);
                for key in write_set {
                    guard.committed_writes.insert(key, commit_ts);
                }
                guard.clog.mark_committed(txn_id, commit_ts);
                if isolation == IsolationLevel::Serializable {
                    guard.ssi.mark_committed(txn_id, commit_ts);
                }
                Ok(commit_ts)
            }
        };

        self.lock_manager.release_all(txn_id);
        result
    }

    /// Aborts `txn_id`, rolling back all of its version modifications and releasing all locks.
    pub fn abort(&self, txn_id: TxnId) -> Result<()> {
        let res = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
            guard.abort_inner(txn_id)
        };
        self.lock_manager.release_all(txn_id);
        res
    }

    /// Reclaims dead versions older than `oldest_active_ts` and trims obsolete SSI state.
    pub fn vacuum(&self, oldest_active_ts: Timestamp) -> Result<VacuumStats> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        let stats = {
            let inner = &mut *guard;
            inner.store.vacuum(oldest_active_ts, &inner.clog)
        };
        guard.ssi.gc_before(oldest_active_ts);
        guard
            .committed_writes
            .retain(|_, &mut ts| ts >= oldest_active_ts);
        Ok(stats)
    }

    /// Returns the total number of tuple versions currently held in the MVCC store.
    pub fn version_count(&self) -> Result<usize> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        Ok(guard.store.version_count())
    }

    /// Flushes any dirty pages in the underlying [`CommitLog`] to disk.
    pub fn flush_clog(&self) -> Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| DbError::internal("transaction manager mutex poisoned"))?;
        guard.clog.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_visibility_basic() {
        let mut clog = CommitLog::new();
        let mut store = MvccStore::new();
        let key = RowKey::new(1, RowId::new(0, 0));

        clog.mark_committed(1, 5);
        store.insert_version(key, 1, b"v1".to_vec());

        let snap = Snapshot {
            txn_id: 2,
            start_ts: 10,
            active_txns: BTreeSet::new(),
            watermark: 10,
            isolation: IsolationLevel::SnapshotIsolation,
        };
        let visible = store.read_visible(key, &snap, &clog).expect("visible v1");
        assert_eq!(visible.data, b"v1");

        // Uncommitted version from txn 3 must be invisible to snap.
        clog.mark_active(3);
        let v1_id = visible.id;
        store.set_xmax(v1_id, Some(3));
        store.insert_version(key, 3, b"v2".to_vec());

        let visible_again = store
            .read_visible(key, &snap, &clog)
            .expect("v1 still visible");
        assert_eq!(visible_again.data, b"v1");
    }
}
