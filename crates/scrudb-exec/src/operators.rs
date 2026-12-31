//! Physical vectorized execution operators and in-memory table storage.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::time::Instant;

use scrudb_common::{DbError, MemoryTracker, Result};
use scrudb_planner::{BoundExpr, BoundJoinType, BoundSortKey, OutputColumn};
use scrudb_sql::ast::BinaryOp;

use crate::batch::{
    DEFAULT_BATCH_SIZE, DataChunk, ScalarValue, ValueKey, cmp_scalar, rows_to_batches,
};
use crate::expr::{eval_expr_with_schema, eval_predicate_with_schema, eval_scalar};
use crate::profile::OperatorStats;
use crate::spill::{ExternalSorter, compare_sort_keys, compute_sort_keys, sort_rows_in_place};

/// Pull-based vectorized operator trait emitting [`DataChunk`] batches.
pub trait Operator {
    /// Returns the output schema produced by this operator.
    fn schema(&self) -> &[OutputColumn];

    /// Advances the operator and returns the next output batch, or `Ok(None)` on EOF.
    fn next_batch(&mut self) -> Result<Option<DataChunk>>;

    /// Returns a snapshot of execution statistics collected so far.
    fn stats(&self) -> OperatorStats;
}

/// Drains all batches from an operator into a single materialized [`DataChunk`].
pub fn collect_all(op: &mut dyn Operator) -> Result<DataChunk> {
    let schema = op.schema().to_vec();
    let mut chunks = Vec::new();
    while let Some(batch) = op.next_batch()? {
        if !batch.is_empty() {
            chunks.push(batch);
        }
    }
    DataChunk::concat(&chunks, &schema)
}

#[derive(Clone, Debug)]
struct TableData {
    schema: Vec<OutputColumn>,
    rows: Vec<Vec<ScalarValue>>,
}

/// Simple in-memory relational table store supporting immediate execution of `CREATE TABLE`,
/// `INSERT`, `SELECT`, `UPDATE`, and `DELETE`.
#[derive(Clone, Debug, Default)]
pub struct InMemoryTableStore {
    tables: HashMap<String, TableData>,
}

impl InMemoryTableStore {
    /// Creates an empty [`InMemoryTableStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a table with the given name and column schema.
    pub fn create_table(
        &mut self,
        name: impl Into<String>,
        schema: Vec<OutputColumn>,
    ) -> Result<()> {
        let key = name.into().to_ascii_lowercase();
        if self.tables.contains_key(&key) {
            return Err(DbError::duplicate_table(format!(
                "table '{key}' already exists"
            )));
        }
        self.tables.insert(
            key,
            TableData {
                schema,
                rows: Vec::new(),
            },
        );
        Ok(())
    }

    /// Drops a table by name. Returns `true` if the table existed.
    pub fn drop_table(&mut self, name: &str) -> bool {
        self.tables.remove(&name.to_ascii_lowercase()).is_some()
    }

    /// Returns `true` if the named table exists.
    pub fn has_table(&self, name: &str) -> bool {
        self.tables.contains_key(&name.to_ascii_lowercase())
    }

    /// Returns the schema of the named table.
    pub fn table_schema(&self, name: &str) -> Option<&[OutputColumn]> {
        self.tables
            .get(&name.to_ascii_lowercase())
            .map(|t| t.schema.as_slice())
    }

    /// Inserts row-oriented tuples into the named table.
    pub fn insert_rows(&mut self, name: &str, rows: Vec<Vec<ScalarValue>>) -> Result<usize> {
        let key = name.to_ascii_lowercase();
        let table = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::undefined_table(format!("table '{name}' does not exist")))?;
        let count = rows.len();
        table.rows.extend(rows);
        Ok(count)
    }

    /// Inserts all active rows from a [`DataChunk`] into the named table.
    pub fn insert_chunk(&mut self, name: &str, chunk: &DataChunk) -> Result<usize> {
        self.insert_rows(name, chunk.to_rows())
    }

    /// Returns all stored rows for `name` as a slice.
    pub fn scan_rows(&self, name: &str) -> Result<&[Vec<ScalarValue>]> {
        let key = name.to_ascii_lowercase();
        let table = self
            .tables
            .get(&key)
            .ok_or_else(|| DbError::undefined_table(format!("table '{name}' does not exist")))?;
        Ok(&table.rows)
    }

    /// Scans the named table into vectorized [`DataChunk`] batches of `batch_size`.
    pub fn scan_table(&self, name: &str, batch_size: usize) -> Result<Vec<DataChunk>> {
        let key = name.to_ascii_lowercase();
        let table = self
            .tables
            .get(&key)
            .ok_or_else(|| DbError::undefined_table(format!("table '{name}' does not exist")))?;
        rows_to_batches(&table.schema, &table.rows, batch_size)
    }

    /// Replaces all rows of the named table (used by `UPDATE` / `DELETE`).
    pub fn replace_rows(&mut self, name: &str, rows: Vec<Vec<ScalarValue>>) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let table = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::undefined_table(format!("table '{name}' does not exist")))?;
        table.rows = rows;
        Ok(())
    }

    /// Returns the number of rows currently stored in `name`.
    pub fn table_row_count(&self, name: &str) -> Result<usize> {
        Ok(self.scan_rows(name)?.len())
    }
}

/// Sequential scan operator with optional pushed-down filter predicate and column projection.
pub struct SeqScanExec {
    schema: Vec<OutputColumn>,
    batches: Vec<DataChunk>,
    cursor: usize,
    filter: Option<BoundExpr>,
    stats: OperatorStats,
}

impl SeqScanExec {
    /// Creates a sequential scan over pre-loaded columnar `batches`.
    pub fn new(
        schema: Vec<OutputColumn>,
        batches: Vec<DataChunk>,
        filter: Option<BoundExpr>,
    ) -> Self {
        Self {
            schema,
            batches,
            cursor: 0,
            filter,
            stats: OperatorStats::new("SeqScanExec"),
        }
    }

    /// Creates a sequential scan over a table inside `store`, optionally applying a pushed-down
    /// filter predicate and alias-qualified output schema.
    pub fn from_store(
        store: &InMemoryTableStore,
        table: &str,
        output_schema: Vec<OutputColumn>,
        filter: Option<BoundExpr>,
        batch_size: usize,
    ) -> Result<Self> {
        let rows = store.scan_rows(table)?;
        let batches = rows_to_batches(&output_schema, rows, batch_size)?;
        Ok(Self::new(output_schema, batches, filter))
    }
}

impl Operator for SeqScanExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        while self.cursor < self.batches.len() {
            let batch = self.batches[self.cursor].clone();
            self.cursor += 1;
            let in_rows = batch.active_row_count();
            self.stats.record_input(in_rows);

            let result = match &self.filter {
                Some(pred) => {
                    let sel = eval_predicate_with_schema(pred, &batch, &self.schema)?;
                    if sel.is_empty() {
                        continue;
                    }
                    batch.with_selection(sel)
                }
                None => batch,
            };

            let out_rows = result.active_row_count();
            self.stats.record_output(out_rows, 1);
            self.stats.record_elapsed(start.elapsed());
            return Ok(Some(result));
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(None)
    }

    fn stats(&self) -> OperatorStats {
        self.stats.clone()
    }
}

/// Filter operator using late-materialization [`crate::batch::SelectionVector`]s.
pub struct FilterExec {
    input: Box<dyn Operator>,
    predicate: BoundExpr,
    schema: Vec<OutputColumn>,
    stats: OperatorStats,
}

impl FilterExec {
    /// Creates a new [`FilterExec`] wrapping `input`.
    pub fn new(input: Box<dyn Operator>, predicate: BoundExpr) -> Self {
        let schema = input.schema().to_vec();
        Self {
            input,
            predicate,
            schema,
            stats: OperatorStats::new("FilterExec"),
        }
    }
}

impl Operator for FilterExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        while let Some(batch) = self.input.next_batch()? {
            let in_rows = batch.active_row_count();
            self.stats.record_input(in_rows);
            let sel = eval_predicate_with_schema(&self.predicate, &batch, &self.schema)?;
            if sel.is_empty() {
                continue;
            }
            let out = batch.with_selection(sel);
            self.stats.record_output(out.active_row_count(), 1);
            self.stats.record_elapsed(start.elapsed());
            return Ok(Some(out));
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(None)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

/// Projection operator evaluating bound expressions with optional `DISTINCT` deduplication.
pub struct ProjectExec {
    input: Box<dyn Operator>,
    exprs: Vec<(BoundExpr, OutputColumn)>,
    schema: Vec<OutputColumn>,
    distinct: bool,
    seen: HashSet<Vec<ValueKey>>,
    stats: OperatorStats,
}

impl ProjectExec {
    /// Creates a new [`ProjectExec`].
    pub fn new(
        input: Box<dyn Operator>,
        exprs: Vec<(BoundExpr, OutputColumn)>,
        distinct: bool,
    ) -> Self {
        let schema = exprs.iter().map(|(_, col)| col.clone()).collect();
        Self {
            input,
            exprs,
            schema,
            distinct,
            seen: HashSet::new(),
            stats: OperatorStats::new("ProjectExec"),
        }
    }
}

impl Operator for ProjectExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        let input_schema = self.input.schema().to_vec();
        while let Some(batch) = self.input.next_batch()? {
            let dense = batch.materialize();
            self.stats.record_input(dense.num_rows());
            if dense.is_empty() {
                continue;
            }

            let mut cols = Vec::with_capacity(self.exprs.len());
            for (expr, out_col) in &self.exprs {
                let mut vec = eval_expr_with_schema(expr, &dense, &input_schema)?;
                vec.name = out_col.name.clone();
                cols.push(vec);
            }
            let chunk = DataChunk::new(cols)?;

            let out = if self.distinct {
                let mut unique_rows = Vec::new();
                for row in chunk.to_rows() {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    if self.seen.insert(key) {
                        unique_rows.push(row);
                    }
                }
                if unique_rows.is_empty() {
                    continue;
                }
                DataChunk::from_rows(&self.schema, &unique_rows)?
            } else {
                chunk
            };

            self.stats.record_output(out.active_row_count(), 1);
            self.stats.record_elapsed(start.elapsed());
            return Ok(Some(out));
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(None)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

/// Hash join operator supporting `Inner`, `Left`, `Right`, `Full`, `Cross`, `Semi`, and `Anti`
/// joins.
pub struct HashJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    join_type: BoundJoinType,
    left_keys: Vec<BoundExpr>,
    right_keys: Vec<BoundExpr>,
    residual: Option<BoundExpr>,
    schema: Vec<OutputColumn>,
    left_schema: Vec<OutputColumn>,
    right_schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl HashJoinExec {
    /// Creates a new [`HashJoinExec`] with explicit equi-join key expressions and optional
    /// residual non-equi predicate.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        left: Box<dyn Operator>,
        right: Box<dyn Operator>,
        join_type: BoundJoinType,
        left_keys: Vec<BoundExpr>,
        right_keys: Vec<BoundExpr>,
        residual: Option<BoundExpr>,
    ) -> Self {
        let left_schema = left.schema().to_vec();
        let right_schema = right.schema().to_vec();
        let schema = join_output_schema(&left_schema, &right_schema, join_type);
        Self {
            left,
            right,
            join_type,
            left_keys,
            right_keys,
            residual,
            schema,
            left_schema,
            right_schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("HashJoinExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let left_rows = collect_all(self.left.as_mut())?.to_rows();
        let right_rows = collect_all(self.right.as_mut())?.to_rows();
        self.stats.record_input(left_rows.len() + right_rows.len());

        let mut full_schema = self.left_schema.clone();
        full_schema.extend(self.right_schema.clone());

        // Build hash table on right side.
        let mut table: HashMap<Vec<ValueKey>, Vec<usize>> = HashMap::new();
        for (r_idx, r_row) in right_rows.iter().enumerate() {
            let mut key = Vec::with_capacity(self.right_keys.len());
            let mut has_null = false;
            for expr in &self.right_keys {
                let v = eval_scalar(expr, &self.right_schema, r_row)?;
                if v.is_null() {
                    has_null = true;
                }
                key.push(v.to_key());
            }
            if !has_null || self.left_keys.is_empty() {
                table.entry(key).or_default().push(r_idx);
            }
        }

        let mut right_matched = vec![false; right_rows.len()];
        let mut out_rows = Vec::new();
        let null_right = vec![ScalarValue::Null; self.right_schema.len()];
        let null_left = vec![ScalarValue::Null; self.left_schema.len()];

        for l_row in &left_rows {
            let mut l_key = Vec::with_capacity(self.left_keys.len());
            let mut has_null = false;
            for expr in &self.left_keys {
                let v = eval_scalar(expr, &self.left_schema, l_row)?;
                if v.is_null() {
                    has_null = true;
                }
                l_key.push(v.to_key());
            }

            let candidates = if has_null && !self.left_keys.is_empty() {
                None
            } else {
                table.get(&l_key)
            };

            let mut matched = false;
            if let Some(indices) = candidates {
                for &r_idx in indices {
                    let mut combined = l_row.clone();
                    combined.extend(right_rows[r_idx].clone());
                    let pass = match &self.residual {
                        Some(pred) => matches!(
                            eval_scalar(pred, &full_schema, &combined)?,
                            ScalarValue::Bool(true)
                        ),
                        None => true,
                    };
                    if pass {
                        matched = true;
                        right_matched[r_idx] = true;
                        match self.join_type {
                            BoundJoinType::Semi => {
                                out_rows.push(l_row.clone());
                                break;
                            }
                            BoundJoinType::Anti => {
                                // Skip matched rows for anti-join.
                            }
                            _ => out_rows.push(combined),
                        }
                    }
                }
            }

            if !matched {
                match self.join_type {
                    BoundJoinType::Left | BoundJoinType::Full => {
                        let mut combined = l_row.clone();
                        combined.extend(null_right.clone());
                        out_rows.push(combined);
                    }
                    BoundJoinType::Anti => out_rows.push(l_row.clone()),
                    _ => {}
                }
            }
        }

        if matches!(self.join_type, BoundJoinType::Right | BoundJoinType::Full) {
            for (r_idx, &was_matched) in right_matched.iter().enumerate() {
                if !was_matched {
                    let mut combined = null_left.clone();
                    combined.extend(right_rows[r_idx].clone());
                    out_rows.push(combined);
                }
            }
        }

        rows_to_batches(&self.schema, &out_rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for HashJoinExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.left.stats());
        s.add_child(self.right.stats());
        s
    }
}

/// Nested-loop join operator supporting arbitrary join predicates and all [`BoundJoinType`]s.
pub struct NestedLoopJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    join_type: BoundJoinType,
    condition: Option<BoundExpr>,
    schema: Vec<OutputColumn>,
    left_schema: Vec<OutputColumn>,
    right_schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl NestedLoopJoinExec {
    /// Creates a new [`NestedLoopJoinExec`].
    pub fn new(
        left: Box<dyn Operator>,
        right: Box<dyn Operator>,
        join_type: BoundJoinType,
        condition: Option<BoundExpr>,
    ) -> Self {
        let left_schema = left.schema().to_vec();
        let right_schema = right.schema().to_vec();
        let schema = join_output_schema(&left_schema, &right_schema, join_type);
        Self {
            left,
            right,
            join_type,
            condition,
            schema,
            left_schema,
            right_schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("NestedLoopJoinExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let left_rows = collect_all(self.left.as_mut())?.to_rows();
        let right_rows = collect_all(self.right.as_mut())?.to_rows();
        self.stats.record_input(left_rows.len() + right_rows.len());

        let mut full_schema = self.left_schema.clone();
        full_schema.extend(self.right_schema.clone());

        let mut right_matched = vec![false; right_rows.len()];
        let mut out_rows = Vec::new();
        let null_right = vec![ScalarValue::Null; self.right_schema.len()];
        let null_left = vec![ScalarValue::Null; self.left_schema.len()];

        for l_row in &left_rows {
            let mut matched = false;
            for (r_idx, r_row) in right_rows.iter().enumerate() {
                let mut combined = l_row.clone();
                combined.extend(r_row.clone());
                let pass = match &self.condition {
                    Some(cond) => matches!(
                        eval_scalar(cond, &full_schema, &combined)?,
                        ScalarValue::Bool(true)
                    ),
                    None => true,
                };
                if pass {
                    matched = true;
                    right_matched[r_idx] = true;
                    match self.join_type {
                        BoundJoinType::Semi => {
                            out_rows.push(l_row.clone());
                            break;
                        }
                        BoundJoinType::Anti => {}
                        _ => out_rows.push(combined),
                    }
                }
            }
            if !matched {
                match self.join_type {
                    BoundJoinType::Left | BoundJoinType::Full => {
                        let mut combined = l_row.clone();
                        combined.extend(null_right.clone());
                        out_rows.push(combined);
                    }
                    BoundJoinType::Anti => out_rows.push(l_row.clone()),
                    _ => {}
                }
            }
        }

        if matches!(self.join_type, BoundJoinType::Right | BoundJoinType::Full) {
            for (r_idx, &was_matched) in right_matched.iter().enumerate() {
                if !was_matched {
                    let mut combined = null_left.clone();
                    combined.extend(right_rows[r_idx].clone());
                    out_rows.push(combined);
                }
            }
        }

        rows_to_batches(&self.schema, &out_rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for NestedLoopJoinExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.left.stats());
        s.add_child(self.right.stats());
        s
    }
}

/// Sort-merge equi-join operator supporting `Inner`, `Left`, `Right`, `Full`, `Semi`, and `Anti`.
pub struct MergeJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    join_type: BoundJoinType,
    left_key_idx: usize,
    right_key_idx: usize,
    schema: Vec<OutputColumn>,
    left_schema: Vec<OutputColumn>,
    right_schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl MergeJoinExec {
    /// Creates a new [`MergeJoinExec`] joining on column indices `left_key_idx` and `right_key_idx`.
    pub fn new(
        left: Box<dyn Operator>,
        right: Box<dyn Operator>,
        join_type: BoundJoinType,
        left_key_idx: usize,
        right_key_idx: usize,
    ) -> Self {
        let left_schema = left.schema().to_vec();
        let right_schema = right.schema().to_vec();
        let schema = join_output_schema(&left_schema, &right_schema, join_type);
        Self {
            left,
            right,
            join_type,
            left_key_idx,
            right_key_idx,
            schema,
            left_schema,
            right_schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("MergeJoinExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let mut left_rows = collect_all(self.left.as_mut())?.to_rows();
        let mut right_rows = collect_all(self.right.as_mut())?.to_rows();
        self.stats.record_input(left_rows.len() + right_rows.len());

        let lk = self.left_key_idx;
        let rk = self.right_key_idx;
        left_rows.sort_by(|a, b| cmp_scalar(&a[lk], &b[lk], false));
        right_rows.sort_by(|a, b| cmp_scalar(&a[rk], &b[rk], false));

        let null_right = vec![ScalarValue::Null; self.right_schema.len()];
        let null_left = vec![ScalarValue::Null; self.left_schema.len()];
        let mut out_rows = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);

        while i < left_rows.len() && j < right_rows.len() {
            let lv = &left_rows[i][lk];
            let rv = &right_rows[j][rk];
            if lv.is_null() {
                if matches!(self.join_type, BoundJoinType::Left | BoundJoinType::Full) {
                    let mut c = left_rows[i].clone();
                    c.extend(null_right.clone());
                    out_rows.push(c);
                } else if self.join_type == BoundJoinType::Anti {
                    out_rows.push(left_rows[i].clone());
                }
                i += 1;
                continue;
            }
            if rv.is_null() {
                if matches!(self.join_type, BoundJoinType::Right | BoundJoinType::Full) {
                    let mut c = null_left.clone();
                    c.extend(right_rows[j].clone());
                    out_rows.push(c);
                }
                j += 1;
                continue;
            }

            match cmp_scalar(lv, rv, false) {
                Ordering::Less => {
                    if matches!(self.join_type, BoundJoinType::Left | BoundJoinType::Full) {
                        let mut c = left_rows[i].clone();
                        c.extend(null_right.clone());
                        out_rows.push(c);
                    } else if self.join_type == BoundJoinType::Anti {
                        out_rows.push(left_rows[i].clone());
                    }
                    i += 1;
                }
                Ordering::Greater => {
                    if matches!(self.join_type, BoundJoinType::Right | BoundJoinType::Full) {
                        let mut c = null_left.clone();
                        c.extend(right_rows[j].clone());
                        out_rows.push(c);
                    }
                    j += 1;
                }
                Ordering::Equal => {
                    let mut i_end = i;
                    while i_end < left_rows.len()
                        && cmp_scalar(&left_rows[i_end][lk], lv, false) == Ordering::Equal
                    {
                        i_end += 1;
                    }
                    let mut j_end = j;
                    while j_end < right_rows.len()
                        && cmp_scalar(&right_rows[j_end][rk], rv, false) == Ordering::Equal
                    {
                        j_end += 1;
                    }
                    match self.join_type {
                        BoundJoinType::Semi => {
                            for l_row in &left_rows[i..i_end] {
                                out_rows.push(l_row.clone());
                            }
                        }
                        BoundJoinType::Anti => {}
                        _ => {
                            for l_row in &left_rows[i..i_end] {
                                for r_row in &right_rows[j..j_end] {
                                    let mut c = l_row.clone();
                                    c.extend(r_row.clone());
                                    out_rows.push(c);
                                }
                            }
                        }
                    }
                    i = i_end;
                    j = j_end;
                }
            }
        }

        while i < left_rows.len() {
            if matches!(self.join_type, BoundJoinType::Left | BoundJoinType::Full) {
                let mut c = left_rows[i].clone();
                c.extend(null_right.clone());
                out_rows.push(c);
            } else if self.join_type == BoundJoinType::Anti {
                out_rows.push(left_rows[i].clone());
            }
            i += 1;
        }
        while j < right_rows.len() {
            if matches!(self.join_type, BoundJoinType::Right | BoundJoinType::Full) {
                let mut c = null_left.clone();
                c.extend(right_rows[j].clone());
                out_rows.push(c);
            }
            j += 1;
        }

        rows_to_batches(&self.schema, &out_rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for MergeJoinExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.left.stats());
        s.add_child(self.right.stats());
        s
    }
}

/// Extracts equi-join `(left_keys, right_keys, residual)` pairs from a join `ON` predicate.
pub fn split_join_condition(
    on: Option<&BoundExpr>,
    left_schema: &[OutputColumn],
    right_schema: &[OutputColumn],
) -> (Vec<BoundExpr>, Vec<BoundExpr>, Option<BoundExpr>) {
    let Some(expr) = on else {
        return (Vec::new(), Vec::new(), None);
    };
    let mut conjuncts = Vec::new();
    flatten_and(expr, &mut conjuncts);

    let mut left_keys = Vec::new();
    let mut right_keys = Vec::new();
    let mut residuals = Vec::new();

    for c in conjuncts {
        if let BoundExpr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
            ..
        } = c
        {
            if expr_belongs_to(left, left_schema) && expr_belongs_to(right, right_schema) {
                left_keys.push((**left).clone());
                right_keys.push((**right).clone());
                continue;
            }
            if expr_belongs_to(left, right_schema) && expr_belongs_to(right, left_schema) {
                left_keys.push((**right).clone());
                right_keys.push((**left).clone());
                continue;
            }
        }
        residuals.push(c.clone());
    }

    let residual = residuals.into_iter().reduce(|acc, e| {
        let span = acc.span();
        BoundExpr::Binary {
            left: Box::new(acc),
            op: BinaryOp::And,
            right: Box::new(e),
            data_type: scrudb_planner::ColumnType::Boolean,
            span,
        }
    });

    (left_keys, right_keys, residual)
}

fn flatten_and<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    if let BoundExpr::Binary {
        left,
        op: BinaryOp::And,
        right,
        ..
    } = expr
    {
        flatten_and(left, out);
        flatten_and(right, out);
    } else {
        out.push(expr);
    }
}

fn expr_belongs_to(expr: &BoundExpr, schema: &[OutputColumn]) -> bool {
    let refs = expr.referenced_columns();
    if refs.is_empty() {
        return false;
    }
    refs.iter().all(|col| {
        if let Some(rel) = &col.relation {
            schema.iter().any(|sc| {
                sc.relation
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(rel))
                    && sc.name.eq_ignore_ascii_case(&col.name)
            })
        } else {
            schema
                .iter()
                .any(|sc| sc.name.eq_ignore_ascii_case(&col.name))
        }
    })
}

fn join_output_schema(
    left: &[OutputColumn],
    right: &[OutputColumn],
    join_type: BoundJoinType,
) -> Vec<OutputColumn> {
    match join_type {
        BoundJoinType::Semi | BoundJoinType::Anti => left.to_vec(),
        _ => {
            let mut out = left.to_vec();
            out.extend(right.iter().cloned());
            out
        }
    }
}

/// Accumulator state for a single aggregate function inside [`HashAggregateExec`].
#[derive(Clone, Debug)]
enum AggState {
    Count {
        count: i64,
        distinct: bool,
        seen: HashSet<ValueKey>,
    },
    Sum {
        sum: f64,
        has_float: bool,
        int_sum: i64,
        count: i64,
        distinct: bool,
        seen: HashSet<ValueKey>,
    },
    Avg {
        sum: f64,
        count: i64,
        distinct: bool,
        seen: HashSet<ValueKey>,
    },
    Min {
        current: Option<ScalarValue>,
    },
    Max {
        current: Option<ScalarValue>,
    },
}

impl AggState {
    fn from_name(name: &str, distinct: bool) -> Result<Self> {
        match name.to_ascii_uppercase().as_str() {
            "COUNT" => Ok(Self::Count {
                count: 0,
                distinct,
                seen: HashSet::new(),
            }),
            "SUM" => Ok(Self::Sum {
                sum: 0.0,
                has_float: false,
                int_sum: 0,
                count: 0,
                distinct,
                seen: HashSet::new(),
            }),
            "AVG" => Ok(Self::Avg {
                sum: 0.0,
                count: 0,
                distinct,
                seen: HashSet::new(),
            }),
            "MIN" => Ok(Self::Min { current: None }),
            "MAX" => Ok(Self::Max { current: None }),
            other => Err(DbError::not_supported(format!(
                "aggregate function '{other}' is not supported"
            ))),
        }
    }

    fn update(&mut self, val: &ScalarValue, is_wildcard: bool) {
        if !is_wildcard && val.is_null() {
            return;
        }
        match self {
            Self::Count {
                count,
                distinct,
                seen,
            } => {
                if *distinct && !is_wildcard {
                    if seen.insert(val.to_key()) {
                        *count += 1;
                    }
                } else {
                    *count += 1;
                }
            }
            Self::Sum {
                sum,
                has_float,
                int_sum,
                count,
                distinct,
                seen,
            } => {
                if *distinct && !seen.insert(val.to_key()) {
                    return;
                }
                match val {
                    ScalarValue::Int64(i) => {
                        *int_sum = int_sum.wrapping_add(*i);
                        *sum += *i as f64;
                        *count += 1;
                    }
                    other => {
                        if let Some(f) = other.as_f64() {
                            *has_float = true;
                            *sum += f;
                            *count += 1;
                        }
                    }
                }
            }
            Self::Avg {
                sum,
                count,
                distinct,
                seen,
            } => {
                if *distinct && !seen.insert(val.to_key()) {
                    return;
                }
                if let Some(f) = val.as_f64() {
                    *sum += f;
                    *count += 1;
                }
            }
            Self::Min { current } => {
                let replace = match current {
                    None => true,
                    Some(prev) => cmp_scalar(val, prev, false) == Ordering::Less,
                };
                if replace {
                    *current = Some(val.clone());
                }
            }
            Self::Max { current } => {
                let replace = match current {
                    None => true,
                    Some(prev) => cmp_scalar(val, prev, false) == Ordering::Greater,
                };
                if replace {
                    *current = Some(val.clone());
                }
            }
        }
    }

    fn finalize(&self) -> ScalarValue {
        match self {
            Self::Count { count, .. } => ScalarValue::Int64(*count),
            Self::Sum {
                sum,
                has_float,
                int_sum,
                count,
                ..
            } => {
                if *count == 0 {
                    ScalarValue::Null
                } else if *has_float {
                    ScalarValue::Float64(*sum)
                } else {
                    ScalarValue::Int64(*int_sum)
                }
            }
            Self::Avg { sum, count, .. } => {
                if *count == 0 {
                    ScalarValue::Null
                } else {
                    ScalarValue::Float64(*sum / *count as f64)
                }
            }
            Self::Min { current } | Self::Max { current } => {
                current.clone().unwrap_or(ScalarValue::Null)
            }
        }
    }
}

/// Hash aggregation operator supporting `GROUP BY`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`,
/// `DISTINCT`, and `FILTER (WHERE ...)`.
pub struct HashAggregateExec {
    input: Box<dyn Operator>,
    group_by: Vec<BoundExpr>,
    aggregates: Vec<(BoundExpr, OutputColumn)>,
    output_schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl HashAggregateExec {
    /// Creates a new [`HashAggregateExec`].
    pub fn new(
        input: Box<dyn Operator>,
        group_by: Vec<BoundExpr>,
        aggregates: Vec<(BoundExpr, OutputColumn)>,
        output_schema: Vec<OutputColumn>,
    ) -> Self {
        Self {
            input,
            group_by,
            aggregates,
            output_schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("HashAggregateExec"),
        }
    }

    fn new_states(&self) -> Result<Vec<AggState>> {
        let mut states = Vec::with_capacity(self.aggregates.len());
        for (expr, _) in &self.aggregates {
            match expr {
                BoundExpr::Function { name, distinct, .. } => {
                    states.push(AggState::from_name(name, *distinct)?);
                }
                other => {
                    return Err(DbError::invalid_input(format!(
                        "expected aggregate function, got {}",
                        other.to_sql_like()
                    )));
                }
            }
        }
        Ok(states)
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let input_schema = self.input.schema().to_vec();
        let rows = collect_all(self.input.as_mut())?.to_rows();
        self.stats.record_input(rows.len());

        let mut groups: HashMap<Vec<ValueKey>, (Vec<ScalarValue>, Vec<AggState>)> = HashMap::new();
        let mut order: Vec<Vec<ValueKey>> = Vec::new();

        for row in &rows {
            let mut key_vals = Vec::with_capacity(self.group_by.len());
            let mut key = Vec::with_capacity(self.group_by.len());
            for g in &self.group_by {
                let v = eval_scalar(g, &input_schema, row)?;
                key.push(v.to_key());
                key_vals.push(v);
            }

            if !groups.contains_key(&key) {
                order.push(key.clone());
                groups.insert(key.clone(), (key_vals, self.new_states()?));
            }
            let (_, states) = groups.get_mut(&key).unwrap();

            for (state, (agg_expr, _)) in states.iter_mut().zip(self.aggregates.iter()) {
                if let BoundExpr::Function { args, filter, .. } = agg_expr {
                    if let Some(f) = filter
                        && !matches!(eval_scalar(f, &input_schema, row)?, ScalarValue::Bool(true))
                    {
                        continue;
                    }
                    let is_wildcard =
                        args.is_empty() || matches!(args.first(), Some(BoundExpr::Wildcard { .. }));
                    let val = if is_wildcard {
                        ScalarValue::Int64(1)
                    } else {
                        eval_scalar(&args[0], &input_schema, row)?
                    };
                    state.update(&val, is_wildcard);
                }
            }
        }

        // Scalar aggregation with empty input still emits one row.
        if order.is_empty() && self.group_by.is_empty() {
            let states = self.new_states()?;
            let out_row: Vec<ScalarValue> = states.iter().map(AggState::finalize).collect();
            return rows_to_batches(&self.output_schema, &[out_row], DEFAULT_BATCH_SIZE);
        }

        let mut out_rows = Vec::with_capacity(order.len());
        for key in order {
            let (mut group_vals, states) = groups.remove(&key).unwrap();
            for st in states {
                group_vals.push(st.finalize());
            }
            out_rows.push(group_vals);
        }

        rows_to_batches(&self.output_schema, &out_rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for HashAggregateExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.output_schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

/// Sort operator (`ORDER BY` with `ASC`/`DESC`, `NULLS FIRST`/`LAST`) with optional
/// [`MemoryTracker`]-backed external temp-file spilling.
pub struct SortExec {
    input: Box<dyn Operator>,
    order_by: Vec<BoundSortKey>,
    schema: Vec<OutputColumn>,
    tracker: Option<MemoryTracker>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl SortExec {
    /// Creates a new [`SortExec`].
    pub fn new(
        input: Box<dyn Operator>,
        order_by: Vec<BoundSortKey>,
        tracker: Option<MemoryTracker>,
    ) -> Self {
        let schema = input.schema().to_vec();
        Self {
            input,
            order_by,
            schema,
            tracker,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("SortExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let mut sorter = ExternalSorter::new(
            self.schema.clone(),
            self.order_by.clone(),
            self.tracker.clone(),
        );
        let mut in_rows = 0;
        while let Some(batch) = self.input.next_batch()? {
            for row in batch.to_rows() {
                in_rows += 1;
                sorter.push_row(row)?;
            }
        }
        self.stats.record_input(in_rows);
        let (sorted_chunk, spill_bytes) = sorter.finish()?;
        self.stats.record_spill(spill_bytes);
        Ok(sorted_chunk.split_batches(DEFAULT_BATCH_SIZE))
    }
}

impl Operator for SortExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

struct TopNEntry {
    keys: Vec<ScalarValue>,
    order_by: Vec<BoundSortKey>,
    row: Vec<ScalarValue>,
}

impl PartialEq for TopNEntry {
    fn eq(&self, other: &Self) -> bool {
        compare_sort_keys(&self.keys, &other.keys, &self.order_by) == Ordering::Equal
    }
}

impl Eq for TopNEntry {}

impl PartialOrd for TopNEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopNEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap on sort keys so we can evict the worst element in O(log k).
        compare_sort_keys(&self.keys, &other.keys, &self.order_by)
    }
}

/// Bounded Top-N sort operator (`ORDER BY ... LIMIT k`) maintaining a max-heap of size `limit`.
pub struct TopNExec {
    input: Box<dyn Operator>,
    order_by: Vec<BoundSortKey>,
    limit: usize,
    schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl TopNExec {
    /// Creates a new [`TopNExec`] keeping at most `limit` sorted rows.
    pub fn new(input: Box<dyn Operator>, order_by: Vec<BoundSortKey>, limit: usize) -> Self {
        let schema = input.schema().to_vec();
        Self {
            input,
            order_by,
            limit,
            schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("TopNExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        if self.limit == 0 {
            return Ok(Vec::new());
        }
        let mut heap: BinaryHeap<TopNEntry> = BinaryHeap::with_capacity(self.limit + 1);
        let mut in_rows = 0;

        while let Some(batch) = self.input.next_batch()? {
            for row in batch.to_rows() {
                in_rows += 1;
                let keys = compute_sort_keys(&self.schema, &self.order_by, &row)?;
                let entry = TopNEntry {
                    keys,
                    order_by: self.order_by.clone(),
                    row,
                };
                if heap.len() < self.limit {
                    heap.push(entry);
                } else if let Some(worst) = heap.peek()
                    && entry.cmp(worst) == Ordering::Less
                {
                    heap.pop();
                    heap.push(entry);
                }
            }
        }
        self.stats.record_input(in_rows);

        let mut items: Vec<TopNEntry> = heap.into_vec();
        items.sort();
        let rows: Vec<Vec<ScalarValue>> = items.into_iter().map(|e| e.row).collect();
        rows_to_batches(&self.schema, &rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for TopNExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

/// Window operator supporting `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, and running
/// `SUM` / `COUNT`.
pub struct WindowExec {
    input: Box<dyn Operator>,
    window_exprs: Vec<(BoundExpr, OutputColumn)>,
    output_schema: Vec<OutputColumn>,
    result_batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl WindowExec {
    /// Creates a new [`WindowExec`].
    pub fn new(
        input: Box<dyn Operator>,
        window_exprs: Vec<(BoundExpr, OutputColumn)>,
        output_schema: Vec<OutputColumn>,
    ) -> Self {
        Self {
            input,
            window_exprs,
            output_schema,
            result_batches: None,
            cursor: 0,
            stats: OperatorStats::new("WindowExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let input_schema = self.input.schema().to_vec();
        let mut rows = collect_all(self.input.as_mut())?.to_rows();
        self.stats.record_input(rows.len());

        let base_count = rows.len();
        let mut appended: Vec<Vec<ScalarValue>> =
            vec![Vec::with_capacity(self.window_exprs.len()); base_count];

        for (win_expr, _) in &self.window_exprs {
            let BoundExpr::Window {
                function,
                partition_by,
                order_by,
                ..
            } = win_expr
            else {
                return Err(DbError::invalid_input("expected window expression"));
            };

            let (fn_name, fn_args) = match function.as_ref() {
                BoundExpr::Function { name, args, .. } => {
                    (name.to_ascii_uppercase(), args.as_slice())
                }
                _ => {
                    return Err(DbError::invalid_input(
                        "window function must be a function call",
                    ));
                }
            };

            // Group row indices by partition key.
            let mut partitions: HashMap<Vec<ValueKey>, Vec<usize>> = HashMap::new();
            let mut part_order: Vec<Vec<ValueKey>> = Vec::new();
            for (idx, row) in rows.iter().enumerate() {
                let mut key = Vec::with_capacity(partition_by.len());
                for p in partition_by {
                    key.push(eval_scalar(p, &input_schema, row)?.to_key());
                }
                if !partitions.contains_key(&key) {
                    part_order.push(key.clone());
                }
                partitions.entry(key).or_default().push(idx);
            }

            let mut results = vec![ScalarValue::Null; base_count];
            for pkey in part_order {
                let mut indices = partitions.remove(&pkey).unwrap();
                if !order_by.is_empty() {
                    let mut keyed = Vec::with_capacity(indices.len());
                    for &ri in &indices {
                        let keys = compute_sort_keys(&input_schema, order_by, &rows[ri])?;
                        keyed.push((keys, ri));
                    }
                    keyed.sort_by(|a, b| compare_sort_keys(&a.0, &b.0, order_by));
                    indices = keyed.into_iter().map(|(_, ri)| ri).collect();
                }

                // Precompute order keys for RANK / DENSE_RANK tie detection.
                let mut order_keys: Vec<Vec<ScalarValue>> = Vec::with_capacity(indices.len());
                for &ri in &indices {
                    order_keys.push(compute_sort_keys(&input_schema, order_by, &rows[ri])?);
                }

                let mut running_sum = 0.0_f64;
                let mut running_int_sum = 0_i64;
                let mut running_has_float = false;
                let mut running_count = 0_i64;
                let mut rank = 1_i64;
                let mut dense_rank = 1_i64;

                for (pos, &ri) in indices.iter().enumerate() {
                    if pos > 0 && !order_by.is_empty() {
                        let is_tie =
                            compare_sort_keys(&order_keys[pos], &order_keys[pos - 1], order_by)
                                == Ordering::Equal;
                        if !is_tie {
                            rank = (pos + 1) as i64;
                            dense_rank += 1;
                        }
                    }

                    let val = match fn_name.as_str() {
                        "ROW_NUMBER" => ScalarValue::Int64((pos + 1) as i64),
                        "RANK" => ScalarValue::Int64(rank),
                        "DENSE_RANK" => ScalarValue::Int64(dense_rank),
                        "LAG" => {
                            let offset = fn_args
                                .get(1)
                                .map(|e| eval_scalar(e, &input_schema, &rows[ri]))
                                .transpose()?
                                .and_then(|v| v.as_i64())
                                .unwrap_or(1)
                                .max(0) as usize;
                            if pos >= offset {
                                let prev_ri = indices[pos - offset];
                                eval_scalar(&fn_args[0], &input_schema, &rows[prev_ri])?
                            } else if let Some(default_expr) = fn_args.get(2) {
                                eval_scalar(default_expr, &input_schema, &rows[ri])?
                            } else {
                                ScalarValue::Null
                            }
                        }
                        "LEAD" => {
                            let offset = fn_args
                                .get(1)
                                .map(|e| eval_scalar(e, &input_schema, &rows[ri]))
                                .transpose()?
                                .and_then(|v| v.as_i64())
                                .unwrap_or(1)
                                .max(0) as usize;
                            if pos + offset < indices.len() {
                                let next_ri = indices[pos + offset];
                                eval_scalar(&fn_args[0], &input_schema, &rows[next_ri])?
                            } else if let Some(default_expr) = fn_args.get(2) {
                                eval_scalar(default_expr, &input_schema, &rows[ri])?
                            } else {
                                ScalarValue::Null
                            }
                        }
                        "SUM" => {
                            let v = eval_scalar(&fn_args[0], &input_schema, &rows[ri])?;
                            match v {
                                ScalarValue::Int64(n) => {
                                    running_int_sum = running_int_sum.wrapping_add(n);
                                    running_sum += n as f64;
                                }
                                ScalarValue::Float64(f) => {
                                    running_has_float = true;
                                    running_sum += f;
                                }
                                _ => {}
                            }
                            if running_has_float {
                                ScalarValue::Float64(running_sum)
                            } else {
                                ScalarValue::Int64(running_int_sum)
                            }
                        }
                        "COUNT" => {
                            let is_wildcard = fn_args.is_empty()
                                || matches!(fn_args.first(), Some(BoundExpr::Wildcard { .. }));
                            if is_wildcard
                                || !eval_scalar(&fn_args[0], &input_schema, &rows[ri])?.is_null()
                            {
                                running_count += 1;
                            }
                            ScalarValue::Int64(running_count)
                        }
                        other => {
                            return Err(DbError::not_supported(format!(
                                "window function '{other}' is not supported"
                            )));
                        }
                    };
                    results[ri] = val;
                }
            }

            for (idx, val) in results.into_iter().enumerate() {
                appended[idx].push(val);
            }
        }

        for (row, extra) in rows.iter_mut().zip(appended) {
            row.extend(extra);
        }

        rows_to_batches(&self.output_schema, &rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for WindowExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.output_schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.result_batches.is_none() {
            let batches = self.execute()?;
            self.result_batches = Some(batches);
        }
        let next = self
            .result_batches
            .as_ref()
            .and_then(|b| b.get(self.cursor).cloned());
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        let mut s = self.stats.clone();
        s.add_child(self.input.stats());
        s
    }
}

/// Materialized CTE and iterative `WITH RECURSIVE` execution helper with depth & cycle guards.
pub struct CteExec {
    schema: Vec<OutputColumn>,
    batches: Vec<DataChunk>,
    cursor: usize,
    stats: OperatorStats,
}

impl CteExec {
    /// Materializes a non-recursive CTE from an input operator.
    pub fn materialized(mut input: Box<dyn Operator>) -> Result<Self> {
        let start = Instant::now();
        let schema = input.schema().to_vec();
        let chunk = collect_all(input.as_mut())?;
        let mut stats = OperatorStats::new("CteExec(Materialized)");
        stats.record_input(chunk.active_row_count());
        let batches = chunk.split_batches(DEFAULT_BATCH_SIZE);
        stats.record_elapsed(start.elapsed());
        Ok(Self {
            schema,
            batches,
            cursor: 0,
            stats,
        })
    }

    /// Executes an iterative `WITH RECURSIVE` CTE starting from `anchor` rows and repeatedly
    /// applying `step(working_table) -> Result<DataChunk>`.
    ///
    /// Guards against runaway recursion with `max_depth` and, when `union_all` is `false`,
    /// deduplicates rows using a cycle-detecting `HashSet`.
    pub fn recursive<F>(
        schema: Vec<OutputColumn>,
        anchor: DataChunk,
        union_all: bool,
        max_depth: usize,
        mut step: F,
    ) -> Result<Self>
    where
        F: FnMut(&DataChunk) -> Result<DataChunk>,
    {
        let start = Instant::now();
        let mut all_rows: Vec<Vec<ScalarValue>> = Vec::new();
        let mut seen: HashSet<Vec<ValueKey>> = HashSet::new();
        let mut working_rows: Vec<Vec<ScalarValue>> = Vec::new();

        for row in anchor.to_rows() {
            if union_all {
                all_rows.push(row.clone());
                working_rows.push(row);
            } else {
                let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                if seen.insert(key) {
                    all_rows.push(row.clone());
                    working_rows.push(row);
                }
            }
        }

        let mut depth = 0usize;
        while !working_rows.is_empty() {
            if depth >= max_depth {
                return Err(DbError::query_canceled(format!(
                    "recursive CTE exceeded maximum depth of {max_depth}"
                )));
            }
            depth += 1;

            let working_chunk = DataChunk::from_rows(&schema, &working_rows)?;
            let next_chunk = step(&working_chunk)?;
            let mut next_working = Vec::new();

            for row in next_chunk.to_rows() {
                if union_all {
                    all_rows.push(row.clone());
                    next_working.push(row);
                } else {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    if seen.insert(key) {
                        all_rows.push(row.clone());
                        next_working.push(row);
                    }
                }
            }
            working_rows = next_working;
        }

        let mut stats = OperatorStats::new("CteExec(Recursive)");
        stats.record_input(anchor.active_row_count());
        let batches = rows_to_batches(&schema, &all_rows, DEFAULT_BATCH_SIZE)?;
        stats.record_elapsed(start.elapsed());

        Ok(Self {
            schema,
            batches,
            cursor: 0,
            stats,
        })
    }
}

impl Operator for CteExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        let next = self.batches.get(self.cursor).cloned();
        if let Some(ref chunk) = next {
            self.cursor += 1;
            self.stats.record_output(chunk.active_row_count(), 1);
        }
        self.stats.record_elapsed(start.elapsed());
        Ok(next)
    }

    fn stats(&self) -> OperatorStats {
        self.stats.clone()
    }
}

/// Helper to sort rows in memory using the same rules as [`SortExec`].
pub fn sort_chunk(
    chunk: &DataChunk,
    schema: &[OutputColumn],
    order_by: &[BoundSortKey],
) -> Result<DataChunk> {
    let mut rows = chunk.to_rows();
    sort_rows_in_place(&mut rows, schema, order_by)?;
    DataChunk::from_rows(schema, &rows)
}
