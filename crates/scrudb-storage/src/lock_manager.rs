//! Multi-granularity lock manager with `NOWAIT`, `SKIP LOCKED`, and deadlock detection.

use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex};

use scrudb_common::{DbError, ErrorKind, Result, SqlState};

use crate::page::RowId;
use crate::wal::TxnId;

/// SQLSTATE code for `lock_not_available` (`55P03`) returned by `NOWAIT` conflicts.
pub const SQLSTATE_LOCK_NOT_AVAILABLE: SqlState = SqlState::new("55P03");

/// Multi-granularity lock mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LockMode {
    /// Intention shared lock on a coarse container (table).
    IS,
    /// Intention exclusive lock on a coarse container (table).
    IX,
    /// Shared (read) lock.
    S,
    /// Exclusive (write) lock.
    X,
}

impl LockMode {
    /// Returns `true` if two locks of modes `self` and `other` can be held simultaneously
    /// by different transactions on the same target.
    pub const fn is_compatible(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::IS, Self::IS | Self::IX | Self::S)
                | (Self::IX, Self::IS | Self::IX)
                | (Self::S, Self::IS | Self::S)
        )
    }

    /// Returns `true` if holding `self` already satisfies a request for `other`.
    pub const fn covers(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::X, _)
                | (Self::S, Self::IS | Self::S)
                | (Self::IX, Self::IS | Self::IX)
                | (Self::IS, Self::IS)
        )
    }

    /// Combines an already-held lock mode with a newly requested lock mode for the
    /// same transaction on the same target.
    pub const fn upgrade(self, requested: Self) -> Self {
        match (self, requested) {
            (Self::X, _) | (_, Self::X) => Self::X,
            (Self::S, Self::IX) | (Self::IX, Self::S) => Self::X,
            (Self::S, _) | (_, Self::S) => Self::S,
            (Self::IX, _) | (_, Self::IX) => Self::IX,
            (Self::IS, Self::IS) => Self::IS,
        }
    }
}

/// Lockable database resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum LockTarget {
    /// Table-level lock identified by `table_id`.
    Table(u64),
    /// Row-level lock identified by `(table_id, row_id)`.
    Row(u64, RowId),
}

/// Contention handling policy when a requested lock cannot be granted immediately.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum LockWaitPolicy {
    /// Block until granted or until a deadlock cycle is detected (`40P01`).
    #[default]
    Wait,
    /// Fail immediately with SQLSTATE `55P03` (`lock_not_available`).
    NoWait,
    /// Skip the contended resource and return [`LockOutcome::Skipped`].
    SkipLocked,
}

/// Result of attempting to acquire a lock under a [`LockWaitPolicy`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LockOutcome {
    /// Lock was acquired (or already covered by an existing lock).
    Granted,
    /// Lock was contended and skipped under [`LockWaitPolicy::SkipLocked`].
    Skipped,
}

#[derive(Default, Debug)]
struct LockState {
    /// Map from target to `{ txn_id -> held LockMode }`.
    granted: HashMap<LockTarget, HashMap<TxnId, LockMode>>,
    /// Reverse index from `txn_id` to all targets it holds locks on.
    txn_locks: HashMap<TxnId, HashSet<LockTarget>>,
    /// Directed wait-for graph: `waiter -> set of blockers it is waiting on`.
    wait_for: HashMap<TxnId, HashSet<TxnId>>,
}

impl LockState {
    fn can_grant(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> bool {
        let Some(holders) = self.granted.get(&target) else {
            return true;
        };
        holders
            .iter()
            .all(|(&holder, &held_mode)| holder == txn_id || mode.is_compatible(held_mode))
    }

    fn conflicts_with(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> HashSet<TxnId> {
        let Some(holders) = self.granted.get(&target) else {
            return HashSet::new();
        };
        holders
            .iter()
            .filter_map(|(&holder, &held_mode)| {
                if holder != txn_id && !mode.is_compatible(held_mode) {
                    Some(holder)
                } else {
                    None
                }
            })
            .collect()
    }

    fn grant(&mut self, txn_id: TxnId, target: LockTarget, mode: LockMode) {
        let holders = self.granted.entry(target).or_default();
        holders
            .entry(txn_id)
            .and_modify(|existing| *existing = existing.upgrade(mode))
            .or_insert(mode);
        self.txn_locks.entry(txn_id).or_default().insert(target);
        self.wait_for.remove(&txn_id);
    }

    fn remove_lock(&mut self, txn_id: TxnId, target: LockTarget) {
        if let Some(holders) = self.granted.get_mut(&target) {
            holders.remove(&txn_id);
            if holders.is_empty() {
                self.granted.remove(&target);
            }
        }
        if let Some(targets) = self.txn_locks.get_mut(&txn_id) {
            targets.remove(&target);
            if targets.is_empty() {
                self.txn_locks.remove(&txn_id);
            }
        }
    }

    /// Checks whether adding wait edges `waiter -> blockers` introduces a cycle
    /// containing `waiter`.
    fn would_deadlock(&self, waiter: TxnId, blockers: &HashSet<TxnId>) -> bool {
        let mut stack: Vec<TxnId> = blockers.iter().copied().collect();
        let mut visited: HashSet<TxnId> = HashSet::new();

        while let Some(node) = stack.pop() {
            if node == waiter {
                return true;
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(next_nodes) = self.wait_for.get(&node) {
                for &next in next_nodes {
                    stack.push(next);
                }
            }
        }
        false
    }

    fn find_cycle(&self) -> Option<Vec<TxnId>> {
        let mut global_visited: HashSet<TxnId> = HashSet::new();
        let mut on_stack: HashSet<TxnId> = HashSet::new();
        let mut path: Vec<TxnId> = Vec::new();

        for &start in self.wait_for.keys() {
            if global_visited.contains(&start) {
                continue;
            }
            if let Some(cycle) =
                self.dfs_cycle(start, &mut global_visited, &mut on_stack, &mut path)
            {
                return Some(cycle);
            }
        }
        None
    }

    fn dfs_cycle(
        &self,
        node: TxnId,
        global_visited: &mut HashSet<TxnId>,
        on_stack: &mut HashSet<TxnId>,
        path: &mut Vec<TxnId>,
    ) -> Option<Vec<TxnId>> {
        global_visited.insert(node);
        on_stack.insert(node);
        path.push(node);

        if let Some(neighbors) = self.wait_for.get(&node) {
            for &next in neighbors {
                if !global_visited.contains(&next) {
                    if let Some(cycle) = self.dfs_cycle(next, global_visited, on_stack, path) {
                        return Some(cycle);
                    }
                } else if on_stack.contains(&next)
                    && let Some(pos) = path.iter().position(|&id| id == next)
                {
                    let mut cycle = path[pos..].to_vec();
                    cycle.push(next);
                    return Some(cycle);
                }
            }
        }

        path.pop();
        on_stack.remove(&node);
        None
    }
}

/// Thread-safe multi-granularity lock manager with cycle-based deadlock detection.
#[derive(Debug, Default)]
pub struct LockManager {
    state: Mutex<LockState>,
    cv: Condvar,
}

impl LockManager {
    /// Creates an empty [`LockManager`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires `mode` on `target` for `txn_id`, blocking until granted or deadlock (`40P01`).
    pub fn acquire(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> Result<()> {
        let _ = self.acquire_with_policy(txn_id, target, mode, LockWaitPolicy::Wait)?;
        Ok(())
    }

    /// Acquires `mode` on `target` for `txn_id` with `NOWAIT` semantics.
    pub fn acquire_nowait(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> Result<()> {
        let _ = self.acquire_with_policy(txn_id, target, mode, LockWaitPolicy::NoWait)?;
        Ok(())
    }

    /// Attempts to acquire `mode` on `target` for `txn_id` with `SKIP LOCKED` semantics.
    ///
    /// Returns `Ok(true)` if the lock was acquired, or `Ok(false)` if skipped due to contention.
    pub fn acquire_skip_locked(
        &self,
        txn_id: TxnId,
        target: LockTarget,
        mode: LockMode,
    ) -> Result<bool> {
        let outcome = self.acquire_with_policy(txn_id, target, mode, LockWaitPolicy::SkipLocked)?;
        Ok(outcome == LockOutcome::Granted)
    }

    /// Acquires `mode` on `target` for `txn_id` using the specified [`LockWaitPolicy`].
    pub fn acquire_with_policy(
        &self,
        txn_id: TxnId,
        target: LockTarget,
        mode: LockMode,
        policy: LockWaitPolicy,
    ) -> Result<LockOutcome> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DbError::internal("lock manager mutex poisoned"))?;

        // Fast path: already covered by an existing lock.
        if let Some(held) = guard.granted.get(&target).and_then(|h| h.get(&txn_id))
            && held.covers(mode)
        {
            return Ok(LockOutcome::Granted);
        }

        // Compute effective mode if upgrading an existing lock.
        let effective_mode = guard
            .granted
            .get(&target)
            .and_then(|h| h.get(&txn_id))
            .map_or(mode, |held| held.upgrade(mode));

        loop {
            if guard.can_grant(txn_id, target, effective_mode) {
                guard.grant(txn_id, target, effective_mode);
                return Ok(LockOutcome::Granted);
            }

            match policy {
                LockWaitPolicy::NoWait => {
                    return Err(DbError::new(
                        ErrorKind::SerializationFailure,
                        format!("could not obtain {effective_mode:?} lock on {target:?} (NOWAIT)"),
                    )
                    .with_sql_state(SQLSTATE_LOCK_NOT_AVAILABLE));
                }
                LockWaitPolicy::SkipLocked => {
                    return Ok(LockOutcome::Skipped);
                }
                LockWaitPolicy::Wait => {
                    let blockers = guard.conflicts_with(txn_id, target, effective_mode);
                    if guard.would_deadlock(txn_id, &blockers) {
                        guard.wait_for.remove(&txn_id);
                        return Err(DbError::deadlock_detected(format!(
                            "deadlock detected while txn {txn_id} waited for {effective_mode:?} lock on {target:?}"
                        )));
                    }
                    guard.wait_for.insert(txn_id, blockers);
                    guard = self
                        .cv
                        .wait(guard)
                        .map_err(|_| DbError::internal("lock manager mutex poisoned"))?;
                }
            }
        }
    }

    /// Releases `txn_id`'s lock on `target` and wakes any waiting transactions.
    pub fn release(&self, txn_id: TxnId, target: LockTarget) {
        if let Ok(mut guard) = self.state.lock() {
            guard.remove_lock(txn_id, target);
            guard.wait_for.remove(&txn_id);
            self.cv.notify_all();
        }
    }

    /// Releases all locks held by `txn_id` and removes it from the wait-for graph.
    pub fn release_all(&self, txn_id: TxnId) {
        if let Ok(mut guard) = self.state.lock() {
            let targets: Vec<LockTarget> = guard
                .txn_locks
                .remove(&txn_id)
                .map(|s| s.into_iter().collect())
                .unwrap_or_default();
            for target in targets {
                if let Some(holders) = guard.granted.get_mut(&target) {
                    holders.remove(&txn_id);
                    if holders.is_empty() {
                        guard.granted.remove(&target);
                    }
                }
            }
            guard.wait_for.remove(&txn_id);
            for blockers in guard.wait_for.values_mut() {
                blockers.remove(&txn_id);
            }
            guard.wait_for.retain(|_, blockers| !blockers.is_empty());
            self.cv.notify_all();
        }
    }

    /// Returns `true` if `txn_id` currently holds a lock on `target` covering `mode`.
    pub fn has_lock(&self, txn_id: TxnId, target: LockTarget, mode: LockMode) -> bool {
        let Ok(guard) = self.state.lock() else {
            return false;
        };
        guard
            .granted
            .get(&target)
            .and_then(|h| h.get(&txn_id))
            .is_some_and(|held| held.covers(mode))
    }

    /// Returns all locks currently held by `txn_id`.
    pub fn held_locks(&self, txn_id: TxnId) -> Vec<(LockTarget, LockMode)> {
        let Ok(guard) = self.state.lock() else {
            return Vec::new();
        };
        let Some(targets) = guard.txn_locks.get(&txn_id) else {
            return Vec::new();
        };
        targets
            .iter()
            .filter_map(|&target| {
                guard
                    .granted
                    .get(&target)
                    .and_then(|h| h.get(&txn_id))
                    .map(|&mode| (target, mode))
            })
            .collect()
    }

    /// Returns the total number of granted lock entries across all targets.
    pub fn lock_count(&self) -> usize {
        self.state
            .lock()
            .map(|g| g.granted.values().map(HashMap::len).sum())
            .unwrap_or(0)
    }

    /// Returns the number of transactions currently blocked waiting for a lock.
    pub fn waiter_count(&self) -> usize {
        self.state.lock().map(|g| g.wait_for.len()).unwrap_or(0)
    }

    /// Inspects the wait-for graph and returns a cycle path if one exists.
    pub fn detect_deadlock(&self) -> Option<Vec<TxnId>> {
        self.state.lock().ok().and_then(|g| g.find_cycle())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_matrix() {
        assert!(LockMode::IS.is_compatible(LockMode::IS));
        assert!(LockMode::IS.is_compatible(LockMode::IX));
        assert!(LockMode::IS.is_compatible(LockMode::S));
        assert!(!LockMode::IS.is_compatible(LockMode::X));

        assert!(LockMode::IX.is_compatible(LockMode::IS));
        assert!(LockMode::IX.is_compatible(LockMode::IX));
        assert!(!LockMode::IX.is_compatible(LockMode::S));
        assert!(!LockMode::IX.is_compatible(LockMode::X));

        assert!(LockMode::S.is_compatible(LockMode::IS));
        assert!(LockMode::S.is_compatible(LockMode::S));
        assert!(!LockMode::S.is_compatible(LockMode::IX));
        assert!(!LockMode::S.is_compatible(LockMode::X));

        assert!(!LockMode::X.is_compatible(LockMode::IS));
        assert!(!LockMode::X.is_compatible(LockMode::IX));
        assert!(!LockMode::X.is_compatible(LockMode::S));
        assert!(!LockMode::X.is_compatible(LockMode::X));
    }

    #[test]
    fn nowait_and_skip_locked() {
        let lm = LockManager::new();
        let target = LockTarget::Row(1, RowId::new(0, 0));
        lm.acquire(1, target, LockMode::X).expect("txn 1 X lock");

        let err = lm
            .acquire_nowait(2, target, LockMode::S)
            .expect_err("NOWAIT must fail");
        assert_eq!(err.sql_state(), SQLSTATE_LOCK_NOT_AVAILABLE);

        let skipped = lm
            .acquire_skip_locked(2, target, LockMode::X)
            .expect("SKIP LOCKED should not error");
        assert!(!skipped);

        lm.release_all(1);
        let acquired = lm
            .acquire_skip_locked(2, target, LockMode::X)
            .expect("should acquire after release");
        assert!(acquired);
    }
}
