//! Time-travel queries, zero-copy branching, table diffing, and 3-way row merging.
//!
//! Covers Milestone M11 issues #131 (snapshot history / `AS OF`), #132 (copy-on-write
//! branching), and #133 (`diff_tables` and `three_way_merge` with conflict detection).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use scrudb_common::{DbError, Result};
use scrudb_planner::OutputColumn;

use crate::batch::{ScalarValue, ValueKey, cmp_scalar};

/// Immutable, versioned snapshot of a table tagged by timestamp and LSN.
#[derive(Clone, Debug)]
pub struct TableSnapshot {
    /// Table name.
    pub table: String,
    /// Snapshot creation timestamp in milliseconds since Unix epoch.
    pub timestamp_ms: u64,
    /// Monotonic log sequence number associated with this snapshot.
    pub lsn: u64,
    /// Table column schema at the time of the snapshot.
    pub schema: Vec<OutputColumn>,
    /// Shared immutable row data (cheap to clone across branches/readers).
    pub rows: Arc<Vec<Vec<ScalarValue>>>,
}

impl TableSnapshot {
    /// Returns the number of rows in this snapshot.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
}

/// Append-only history of versioned [`TableSnapshot`]s supporting `AS OF` queries.
#[derive(Clone, Debug, Default)]
pub struct SnapshotHistory {
    by_table: HashMap<String, Vec<TableSnapshot>>,
}

impl SnapshotHistory {
    /// Creates an empty [`SnapshotHistory`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a new snapshot for `table` tagged with `timestamp_ms` and `lsn`.
    pub fn record_snapshot(
        &mut self,
        table: impl Into<String>,
        timestamp_ms: u64,
        lsn: u64,
        schema: Vec<OutputColumn>,
        rows: Vec<Vec<ScalarValue>>,
    ) {
        self.record_shared(table, timestamp_ms, lsn, schema, Arc::new(rows));
    }

    /// Records a new snapshot reusing an existing shared row buffer without copying.
    pub fn record_shared(
        &mut self,
        table: impl Into<String>,
        timestamp_ms: u64,
        lsn: u64,
        schema: Vec<OutputColumn>,
        rows: Arc<Vec<Vec<ScalarValue>>>,
    ) {
        let name = table.into().to_ascii_lowercase();
        let entries = self.by_table.entry(name.clone()).or_default();
        entries.push(TableSnapshot {
            table: name,
            timestamp_ms,
            lsn,
            schema,
            rows,
        });
        entries.sort_by_key(|s| (s.lsn, s.timestamp_ms));
    }

    /// Returns the most recent snapshot of `table` with `timestamp_ms <= ts_ms`.
    pub fn as_of_timestamp(&self, table: &str, ts_ms: u64) -> Option<&TableSnapshot> {
        let key = table.to_ascii_lowercase();
        self.by_table
            .get(&key)?
            .iter()
            .filter(|s| s.timestamp_ms <= ts_ms)
            .max_by_key(|s| (s.timestamp_ms, s.lsn))
    }

    /// Returns the most recent snapshot of `table` with `lsn <= target_lsn`.
    pub fn as_of_lsn(&self, table: &str, target_lsn: u64) -> Option<&TableSnapshot> {
        let key = table.to_ascii_lowercase();
        self.by_table
            .get(&key)?
            .iter()
            .filter(|s| s.lsn <= target_lsn)
            .max_by_key(|s| (s.lsn, s.timestamp_ms))
    }

    /// Returns the latest recorded snapshot for `table`, if any.
    pub fn latest(&self, table: &str) -> Option<&TableSnapshot> {
        let key = table.to_ascii_lowercase();
        self.by_table.get(&key)?.last()
    }

    /// Returns all snapshots recorded for `table` in ascending `(lsn, timestamp_ms)` order.
    pub fn snapshots_for(&self, table: &str) -> Vec<&TableSnapshot> {
        let key = table.to_ascii_lowercase();
        self.by_table
            .get(&key)
            .map(|v| v.iter().collect())
            .unwrap_or_default()
    }

    /// Returns the total number of snapshots stored across all tables.
    pub fn len(&self) -> usize {
        self.by_table.values().map(Vec::len).sum()
    }

    /// Returns `true` if no snapshots have been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug)]
struct BranchTable {
    schema: Vec<OutputColumn>,
    rows: Arc<Vec<Vec<ScalarValue>>>,
}

/// Manages zero-copy copy-on-write database branches.
///
/// Creating a branch clones only [`Arc`] pointers to each table's row buffer.
/// Mutations call [`Arc::make_mut`], so row data is copied lazily only when a
/// branch diverges on a specific table.
#[derive(Clone, Debug)]
pub struct BranchManager {
    branches: BTreeMap<String, HashMap<String, BranchTable>>,
    current: String,
}

impl Default for BranchManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BranchManager {
    /// Creates a new [`BranchManager`] with an empty `"main"` branch checked out.
    pub fn new() -> Self {
        let mut branches = BTreeMap::new();
        branches.insert("main".to_string(), HashMap::new());
        Self {
            branches,
            current: "main".to_string(),
        }
    }

    /// Returns the name of the currently checked-out branch.
    pub fn current_branch(&self) -> &str {
        &self.current
    }

    /// Creates a new zero-copy branch from the currently checked-out branch.
    pub fn create_branch(&mut self, name: impl Into<String>) -> Result<()> {
        let base = self.current.clone();
        self.create_branch_from(name, &base)
    }

    /// Creates a new zero-copy branch from `base_branch`.
    pub fn create_branch_from(&mut self, name: impl Into<String>, base_branch: &str) -> Result<()> {
        let branch_name = name.into();
        if branch_name.is_empty() {
            return Err(DbError::invalid_input("branch name cannot be empty"));
        }
        if self.branches.contains_key(&branch_name) {
            return Err(DbError::config_error(format!(
                "branch '{branch_name}' already exists"
            )));
        }
        let source = self
            .branches
            .get(base_branch)
            .ok_or_else(|| DbError::config_error(format!("branch '{base_branch}' not found")))?;
        // Cloning HashMap<String, BranchTable> only bumps Arc refcounts (zero row copies).
        let forked = source.clone();
        self.branches.insert(branch_name, forked);
        Ok(())
    }

    /// Switches the active branch to `name`.
    pub fn checkout(&mut self, name: &str) -> Result<()> {
        if !self.branches.contains_key(name) {
            return Err(DbError::config_error(format!("branch '{name}' not found")));
        }
        self.current = name.to_string();
        Ok(())
    }

    /// Deletes a non-active, non-`main` branch.
    pub fn delete_branch(&mut self, name: &str) -> Result<()> {
        if name == "main" {
            return Err(DbError::config_error("cannot delete the 'main' branch"));
        }
        if name == self.current {
            return Err(DbError::config_error(format!(
                "cannot delete active branch '{name}'"
            )));
        }
        if self.branches.remove(name).is_none() {
            return Err(DbError::config_error(format!("branch '{name}' not found")));
        }
        Ok(())
    }

    /// Lists all branch names in sorted order.
    pub fn list_branches(&self) -> Vec<String> {
        self.branches.keys().cloned().collect()
    }

    /// Replaces or creates `table` on the active branch.
    pub fn set_table(
        &mut self,
        table: impl Into<String>,
        schema: Vec<OutputColumn>,
        rows: Vec<Vec<ScalarValue>>,
    ) {
        let key = table.into().to_ascii_lowercase();
        let tables = self
            .branches
            .get_mut(&self.current)
            .expect("active branch always exists");
        tables.insert(
            key,
            BranchTable {
                schema,
                rows: Arc::new(rows),
            },
        );
    }

    /// Returns a slice of rows for `table` on the active branch.
    pub fn get_table(&self, table: &str) -> Option<&[Vec<ScalarValue>]> {
        self.branch_table_on(&self.current, table)
    }

    /// Returns the shared [`Arc`] row buffer for `table` on `branch` (useful for
    /// verifying zero-copy sharing via [`Arc::ptr_eq`]).
    pub fn get_table_arc(&self, branch: &str, table: &str) -> Option<&Arc<Vec<Vec<ScalarValue>>>> {
        let key = table.to_ascii_lowercase();
        self.branches.get(branch)?.get(&key).map(|t| &t.rows)
    }

    /// Returns a slice of rows for `table` on the specified `branch`.
    pub fn branch_table_on(&self, branch: &str, table: &str) -> Option<&[Vec<ScalarValue>]> {
        let key = table.to_ascii_lowercase();
        self.branches
            .get(branch)?
            .get(&key)
            .map(|t| t.rows.as_slice())
    }

    /// Returns the schema of `table` on the active branch.
    pub fn get_schema(&self, table: &str) -> Option<&[OutputColumn]> {
        let key = table.to_ascii_lowercase();
        self.branches
            .get(&self.current)?
            .get(&key)
            .map(|t| t.schema.as_slice())
    }

    /// Mutates rows of `table` on the active branch using copy-on-write ([`Arc::make_mut`]).
    ///
    /// If the row buffer is currently shared with another branch, only this table's
    /// rows are cloned prior to invoking `f`.
    pub fn mutate_rows<F, R>(&mut self, table: &str, f: F) -> Result<R>
    where
        F: FnOnce(&mut Vec<Vec<ScalarValue>>) -> R,
    {
        let key = table.to_ascii_lowercase();
        let tables = self
            .branches
            .get_mut(&self.current)
            .expect("active branch always exists");
        let entry = tables
            .get_mut(&key)
            .ok_or_else(|| DbError::undefined_table(format!("table '{table}' not found")))?;
        let rows_mut = Arc::make_mut(&mut entry.rows);
        Ok(f(rows_mut))
    }
}

/// Difference classification between two versions of a row keyed by primary key.
#[derive(Clone, Debug, PartialEq)]
pub enum RowDiff {
    /// Row exists in `target` but not in `base`.
    Added {
        /// Primary key of the added row.
        key: ValueKey,
        /// Row contents in `target`.
        row: Vec<ScalarValue>,
    },
    /// Row exists in both `base` and `target`, with different column values.
    Modified {
        /// Primary key of the modified row.
        key: ValueKey,
        /// Row contents in `base`.
        before: Vec<ScalarValue>,
        /// Row contents in `target`.
        after: Vec<ScalarValue>,
    },
    /// Row exists in `base` but not in `target`.
    Deleted {
        /// Primary key of the deleted row.
        key: ValueKey,
        /// Row contents in `base`.
        row: Vec<ScalarValue>,
    },
}

impl RowDiff {
    /// Returns the primary key affected by this diff entry.
    pub fn key(&self) -> &ValueKey {
        match self {
            Self::Added { key, .. } | Self::Modified { key, .. } | Self::Deleted { key, .. } => key,
        }
    }
}

/// Row-level merge conflict detected during [`three_way_merge`].
#[derive(Clone, Debug, PartialEq)]
pub struct MergeConflict {
    /// Primary key of the conflicting row.
    pub key: ValueKey,
    /// Value in the common ancestor (`base`), if present.
    pub base: Option<Vec<ScalarValue>>,
    /// Value in the `ours` branch, if present.
    pub ours: Option<Vec<ScalarValue>>,
    /// Value in the `theirs` branch, if present.
    pub theirs: Option<Vec<ScalarValue>>,
}

/// Output of a three-way table merge.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeResult {
    /// Non-conflicting merged rows in deterministic primary-key order.
    pub merged: Vec<Vec<ScalarValue>>,
    /// Conflicts requiring explicit resolution (excluded from `merged`).
    pub conflicts: Vec<MergeConflict>,
}

impl MergeResult {
    /// Returns `true` if the merge completed with zero conflicts.
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

fn index_rows_by_key(
    rows: &[Vec<ScalarValue>],
    pk_col: usize,
) -> Result<HashMap<ValueKey, (ScalarValue, Vec<ScalarValue>)>> {
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let cell = row.get(pk_col).ok_or_else(|| {
            DbError::invalid_input(format!(
                "primary key column index {pk_col} out of bounds for row of length {}",
                row.len()
            ))
        })?;
        map.insert(cell.to_key(), (cell.clone(), row.clone()));
    }
    Ok(map)
}

/// Computes added, modified, and deleted [`RowDiff`] entries between `base` and `target`
/// using column `0` as the primary key.
pub fn diff_tables(base: &[Vec<ScalarValue>], target: &[Vec<ScalarValue>]) -> Result<Vec<RowDiff>> {
    diff_tables_by_key(base, target, 0)
}

/// Computes added, modified, and deleted [`RowDiff`] entries between `base` and `target`
/// using column `pk_col` as the primary key.
pub fn diff_tables_by_key(
    base: &[Vec<ScalarValue>],
    target: &[Vec<ScalarValue>],
    pk_col: usize,
) -> Result<Vec<RowDiff>> {
    let base_map = index_rows_by_key(base, pk_col)?;
    let target_map = index_rows_by_key(target, pk_col)?;

    let mut diffs: Vec<(ScalarValue, RowDiff)> = Vec::new();
    for (key, (pk_val, base_row)) in &base_map {
        match target_map.get(key) {
            None => diffs.push((
                pk_val.clone(),
                RowDiff::Deleted {
                    key: key.clone(),
                    row: base_row.clone(),
                },
            )),
            Some((_, target_row)) if target_row != base_row => diffs.push((
                pk_val.clone(),
                RowDiff::Modified {
                    key: key.clone(),
                    before: base_row.clone(),
                    after: target_row.clone(),
                },
            )),
            Some(_) => {}
        }
    }
    for (key, (pk_val, target_row)) in target_map {
        if !base_map.contains_key(&key) {
            diffs.push((
                pk_val,
                RowDiff::Added {
                    key,
                    row: target_row,
                },
            ));
        }
    }

    diffs.sort_by(|(a, _), (b, _)| cmp_scalar(a, b, true));
    Ok(diffs.into_iter().map(|(_, d)| d).collect())
}

/// Performs a three-way row-level merge of `ours` and `theirs` against `base`
/// using column `0` as the primary key.
pub fn three_way_merge(
    base: &[Vec<ScalarValue>],
    ours: &[Vec<ScalarValue>],
    theirs: &[Vec<ScalarValue>],
) -> Result<MergeResult> {
    three_way_merge_by_key(base, ours, theirs, 0)
}

/// Performs a three-way row-level merge of `ours` and `theirs` against `base`
/// using column `pk_col` as the primary key.
pub fn three_way_merge_by_key(
    base: &[Vec<ScalarValue>],
    ours: &[Vec<ScalarValue>],
    theirs: &[Vec<ScalarValue>],
    pk_col: usize,
) -> Result<MergeResult> {
    let base_map = index_rows_by_key(base, pk_col)?;
    let ours_map = index_rows_by_key(ours, pk_col)?;
    let theirs_map = index_rows_by_key(theirs, pk_col)?;

    let mut all_keys: HashMap<ValueKey, ScalarValue> = HashMap::new();
    for (k, (pk, _)) in base_map
        .iter()
        .chain(ours_map.iter())
        .chain(theirs_map.iter())
    {
        all_keys.entry(k.clone()).or_insert_with(|| pk.clone());
    }

    let mut ordered_keys: Vec<(ValueKey, ScalarValue)> = all_keys.into_iter().collect();
    ordered_keys.sort_by(|(_, a), (_, b)| cmp_scalar(a, b, true));

    let mut merged = Vec::new();
    let mut conflicts = Vec::new();

    for (key, _) in ordered_keys {
        let b = base_map.get(&key).map(|(_, r)| r);
        let o = ours_map.get(&key).map(|(_, r)| r);
        let t = theirs_map.get(&key).map(|(_, r)| r);

        if o == t {
            // Identical result on both branches (convergent edit, unchanged, or both deleted).
            if let Some(row) = o {
                merged.push(row.clone());
            }
        } else if o == b {
            // Only `theirs` changed.
            if let Some(row) = t {
                merged.push(row.clone());
            }
        } else if t == b {
            // Only `ours` changed.
            if let Some(row) = o {
                merged.push(row.clone());
            }
        } else {
            // Divergent concurrent modifications (including modify/delete conflicts).
            conflicts.push(MergeConflict {
                key,
                base: b.cloned(),
                ours: o.cloned(),
                theirs: t.cloned(),
            });
        }
    }

    Ok(MergeResult { merged, conflicts })
}
