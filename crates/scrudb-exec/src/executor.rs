//! High-level logical-to-physical plan compiler and end-to-end query executor.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use scrudb_common::{DbError, MemoryTracker, Result};
use scrudb_planner::{
    BoundJoinType, BoundSetOp, ColumnType, ExplainFormat, LogicalPlan, OutputColumn, explain_plan,
};

use crate::batch::{DEFAULT_BATCH_SIZE, DataChunk, ScalarValue, ValueKey, rows_to_batches};
use crate::expr::eval_scalar;
use crate::operators::{
    FilterExec, HashAggregateExec, HashJoinExec, InMemoryTableStore, NestedLoopJoinExec, Operator,
    ProjectExec, SeqScanExec, SortExec, TopNExec, WindowExec, collect_all, split_join_condition,
};
use crate::profile::OperatorStats;

/// Executes a [`LogicalPlan`] end-to-end against `store` and returns the materialized result
/// [`DataChunk`].
pub fn execute_plan(plan: &LogicalPlan, store: &mut InMemoryTableStore) -> Result<DataChunk> {
    let (chunk, _stats) = execute_plan_with_budget(plan, store, None)?;
    Ok(chunk)
}

/// Executes a [`LogicalPlan`] end-to-end and returns both the materialized [`DataChunk`] and the
/// root [`OperatorStats`] profiling tree.
pub fn execute_plan_profiled(
    plan: &LogicalPlan,
    store: &mut InMemoryTableStore,
) -> Result<(DataChunk, OperatorStats)> {
    execute_plan_with_budget(plan, store, None)
}

/// Executes a [`LogicalPlan`] with an optional [`MemoryTracker`] budget for spilling sorts.
pub fn execute_plan_with_budget(
    plan: &LogicalPlan,
    store: &mut InMemoryTableStore,
    tracker: Option<MemoryTracker>,
) -> Result<(DataChunk, OperatorStats)> {
    let start = Instant::now();
    match plan {
        LogicalPlan::Insert {
            table,
            columns,
            input,
            returning,
        } => {
            let (src, child_stats) = execute_plan_with_budget(input, store, tracker)?;
            let table_schema = store
                .table_schema(table)
                .ok_or_else(|| DbError::undefined_table(format!("table '{table}' does not exist")))?
                .to_vec();

            let base_id = store.table_row_count(table).unwrap_or(0) as i64;
            let mut inserted_rows = Vec::new();
            for (row_offset, src_row) in src.to_rows().into_iter().enumerate() {
                let mut full_row = vec![ScalarValue::Null; table_schema.len()];
                if columns.is_empty() {
                    for (i, val) in src_row.into_iter().enumerate() {
                        if i < full_row.len() {
                            full_row[i] = val;
                        }
                    }
                } else {
                    for (src_idx, col_name) in columns.iter().enumerate() {
                        if let Some(dst_idx) = table_schema
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(col_name))
                        {
                            full_row[dst_idx] =
                                src_row.get(src_idx).cloned().unwrap_or(ScalarValue::Null);
                        } else {
                            return Err(DbError::undefined_column(format!(
                                "column '{col_name}' does not exist in table '{table}'"
                            )));
                        }
                    }
                }
                // Auto-populate integer `id` column when omitted / NULL (GENERATED IDENTITY).
                if let Some(id_idx) = table_schema.iter().position(|c| {
                    c.name.eq_ignore_ascii_case("id")
                        && matches!(c.data_type, ColumnType::Int | ColumnType::BigInt)
                }) && matches!(full_row[id_idx], ScalarValue::Null)
                {
                    full_row[id_idx] = ScalarValue::Int64(base_id + row_offset as i64 + 1);
                }
                inserted_rows.push(full_row);
            }

            let count = store.insert_rows(table, inserted_rows.clone())?;
            let out_chunk = if returning.is_empty() {
                DataChunk::empty(returning)
            } else {
                let projected_rows: Vec<Vec<ScalarValue>> = inserted_rows
                    .iter()
                    .map(|row| {
                        returning
                            .iter()
                            .map(|rc| {
                                table_schema
                                    .iter()
                                    .position(|tc| tc.name.eq_ignore_ascii_case(&rc.name))
                                    .and_then(|idx| row.get(idx).cloned())
                                    .unwrap_or(ScalarValue::Null)
                            })
                            .collect()
                    })
                    .collect();
                DataChunk::from_rows(returning, &projected_rows)?
            };

            let mut stats = OperatorStats::new("InsertExec");
            stats.record_input(count);
            stats.record_output(out_chunk.active_row_count(), 1);
            stats.add_child(child_stats);
            stats.record_elapsed(start.elapsed());
            Ok((out_chunk, stats))
        }
        LogicalPlan::Update {
            table,
            assignments,
            filter,
            returning,
            ..
        } => {
            let table_schema = store
                .table_schema(table)
                .ok_or_else(|| DbError::undefined_table(format!("table '{table}' does not exist")))?
                .to_vec();
            let existing = store.scan_rows(table)?.to_vec();
            let mut updated_rows = Vec::with_capacity(existing.len());
            let mut modified_rows = Vec::new();

            for row in existing {
                let matches = match filter {
                    Some(pred) => matches!(
                        eval_scalar(pred, &table_schema, &row)?,
                        ScalarValue::Bool(true)
                    ),
                    None => true,
                };
                if matches {
                    let mut new_row = row.clone();
                    for assign in assignments {
                        let dst_idx = table_schema
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(&assign.column))
                            .ok_or_else(|| {
                                DbError::undefined_column(format!(
                                    "column '{}' does not exist in table '{table}'",
                                    assign.column
                                ))
                            })?;
                        new_row[dst_idx] = eval_scalar(&assign.value, &table_schema, &row)?;
                    }
                    modified_rows.push(new_row.clone());
                    updated_rows.push(new_row);
                } else {
                    updated_rows.push(row);
                }
            }

            store.replace_rows(table, updated_rows)?;
            let out_chunk = if returning.is_empty() {
                DataChunk::empty(returning)
            } else {
                DataChunk::from_rows(&table_schema, &modified_rows)?
            };

            let mut stats = OperatorStats::new("UpdateExec");
            stats.record_input(modified_rows.len());
            stats.record_output(out_chunk.active_row_count(), 1);
            stats.record_elapsed(start.elapsed());
            Ok((out_chunk, stats))
        }
        LogicalPlan::Delete {
            table,
            filter,
            returning,
            ..
        } => {
            let table_schema = store
                .table_schema(table)
                .ok_or_else(|| DbError::undefined_table(format!("table '{table}' does not exist")))?
                .to_vec();
            let existing = store.scan_rows(table)?.to_vec();
            let mut kept = Vec::new();
            let mut deleted = Vec::new();

            for row in existing {
                let matches = match filter {
                    Some(pred) => matches!(
                        eval_scalar(pred, &table_schema, &row)?,
                        ScalarValue::Bool(true)
                    ),
                    None => true,
                };
                if matches {
                    deleted.push(row);
                } else {
                    kept.push(row);
                }
            }

            store.replace_rows(table, kept)?;
            let out_chunk = if returning.is_empty() {
                DataChunk::empty(returning)
            } else {
                DataChunk::from_rows(&table_schema, &deleted)?
            };

            let mut stats = OperatorStats::new("DeleteExec");
            stats.record_input(deleted.len());
            stats.record_output(out_chunk.active_row_count(), 1);
            stats.record_elapsed(start.elapsed());
            Ok((out_chunk, stats))
        }
        LogicalPlan::Explain {
            plan: inner,
            analyze,
            ..
        } => {
            let mut text = explain_plan(inner, ExplainFormat::Text);
            if *analyze {
                let (_chunk, inner_stats) = execute_plan_with_budget(inner, store, tracker)?;
                text.push_str("\n--- Execution Stats ---\n");
                text.push_str(&inner_stats.format_explain_analyze());
            }
            let out_schema = vec![OutputColumn::new(
                Option::<String>::None,
                "QUERY PLAN",
                ColumnType::Text,
                false,
            )];
            let rows: Vec<Vec<ScalarValue>> = text
                .lines()
                .map(|line| vec![ScalarValue::Text(line.to_string())])
                .collect();
            let chunk = DataChunk::from_rows(&out_schema, &rows)?;
            let mut stats = OperatorStats::new("ExplainExec");
            stats.record_output(chunk.active_row_count(), 1);
            stats.record_elapsed(start.elapsed());
            Ok((chunk, stats))
        }
        _ => {
            let mut op = build_operator(plan, store, tracker)?;
            let chunk = collect_all(op.as_mut())?;
            let stats = op.stats();
            Ok((chunk, stats))
        }
    }
}

fn build_operator(
    plan: &LogicalPlan,
    store: &InMemoryTableStore,
    tracker: Option<MemoryTracker>,
) -> Result<Box<dyn Operator>> {
    match plan {
        LogicalPlan::Scan {
            table,
            alias,
            output,
            filter,
            ..
        } => {
            let effective_schema: Vec<OutputColumn> = output
                .iter()
                .map(|c| {
                    let mut col = c.clone();
                    if col.relation.is_none() {
                        col.relation = alias.clone().or_else(|| Some(table.clone()));
                    }
                    col
                })
                .collect();
            let scan = SeqScanExec::from_store(
                store,
                table,
                effective_schema,
                filter.clone(),
                DEFAULT_BATCH_SIZE,
            )?;
            Ok(Box::new(scan))
        }
        LogicalPlan::Filter {
            input, predicate, ..
        } => {
            let child = build_operator(input, store, tracker)?;
            Ok(Box::new(FilterExec::new(child, predicate.clone())))
        }
        LogicalPlan::Project {
            input,
            exprs,
            distinct,
            ..
        } => {
            let child = build_operator(input, store, tracker)?;
            Ok(Box::new(ProjectExec::new(child, exprs.clone(), *distinct)))
        }
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
            ..
        } => {
            let left_op = build_operator(left, store, tracker.clone())?;
            let right_op = build_operator(right, store, tracker)?;
            let (left_keys, right_keys, residual) =
                split_join_condition(on.as_ref(), left_op.schema(), right_op.schema());
            if !left_keys.is_empty() && *join_type != BoundJoinType::Cross {
                Ok(Box::new(HashJoinExec::new(
                    left_op, right_op, *join_type, left_keys, right_keys, residual,
                )))
            } else {
                Ok(Box::new(NestedLoopJoinExec::new(
                    left_op,
                    right_op,
                    *join_type,
                    on.clone(),
                )))
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
            output,
            ..
        } => {
            let child = build_operator(input, store, tracker)?;
            Ok(Box::new(HashAggregateExec::new(
                child,
                group_by.clone(),
                aggregates.clone(),
                output.clone(),
            )))
        }
        LogicalPlan::Sort {
            input,
            order_by,
            limit,
            ..
        } => {
            let child = build_operator(input, store, tracker.clone())?;
            if let Some(k) = limit {
                Ok(Box::new(TopNExec::new(child, order_by.clone(), *k)))
            } else {
                Ok(Box::new(SortExec::new(child, order_by.clone(), tracker)))
            }
        }
        LogicalPlan::Limit {
            input,
            limit,
            offset,
            ..
        } => {
            let child = build_operator(input, store, tracker)?;
            Ok(Box::new(LimitExec::new(child, *limit, *offset)))
        }
        LogicalPlan::Window {
            input,
            window_exprs,
            output,
            ..
        } => {
            let child = build_operator(input, store, tracker)?;
            Ok(Box::new(WindowExec::new(
                child,
                window_exprs.clone(),
                output.clone(),
            )))
        }
        LogicalPlan::SetOp {
            op,
            all,
            left,
            right,
            output,
            ..
        } => {
            let left_op = build_operator(left, store, tracker.clone())?;
            let right_op = build_operator(right, store, tracker)?;
            Ok(Box::new(SetOpExec::new(
                left_op,
                right_op,
                *op,
                *all,
                output.clone(),
            )))
        }
        LogicalPlan::Values { rows, output, .. } => {
            let mut materialized = Vec::with_capacity(rows.len());
            for row_exprs in rows {
                let mut row = Vec::with_capacity(row_exprs.len());
                for expr in row_exprs {
                    row.push(eval_scalar(expr, &[], &[])?);
                }
                materialized.push(row);
            }
            let batches = rows_to_batches(output, &materialized, DEFAULT_BATCH_SIZE)?;
            Ok(Box::new(SeqScanExec::new(output.clone(), batches, None)))
        }
        LogicalPlan::Empty { output, .. } => {
            Ok(Box::new(SeqScanExec::new(output.clone(), Vec::new(), None)))
        }
        LogicalPlan::Insert { .. }
        | LogicalPlan::Update { .. }
        | LogicalPlan::Delete { .. }
        | LogicalPlan::Explain { .. } => Err(DbError::internal(
            "DML/Explain plan must be executed via execute_plan_with_budget",
        )),
    }
}

struct LimitExec {
    input: Box<dyn Operator>,
    limit: Option<usize>,
    offset: usize,
    skipped: usize,
    emitted: usize,
    schema: Vec<OutputColumn>,
    stats: OperatorStats,
}

impl LimitExec {
    fn new(input: Box<dyn Operator>, limit: Option<usize>, offset: usize) -> Self {
        let schema = input.schema().to_vec();
        Self {
            input,
            limit,
            offset,
            skipped: 0,
            emitted: 0,
            schema,
            stats: OperatorStats::new("LimitExec"),
        }
    }
}

impl Operator for LimitExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if let Some(lim) = self.limit
            && self.emitted >= lim
        {
            self.stats.record_elapsed(start.elapsed());
            return Ok(None);
        }

        while let Some(batch) = self.input.next_batch()? {
            let dense = batch.materialize();
            let n = dense.num_rows();
            self.stats.record_input(n);

            if self.skipped < self.offset {
                let remaining_skip = self.offset - self.skipped;
                if n <= remaining_skip {
                    self.skipped += n;
                    continue;
                }
                let start_idx = remaining_skip;
                self.skipped = self.offset;
                let available = n - start_idx;
                let take = self
                    .limit
                    .map_or(available, |l| available.min(l - self.emitted));
                if take == 0 {
                    self.stats.record_elapsed(start.elapsed());
                    return Ok(None);
                }
                self.emitted += take;
                let out = dense.slice(start_idx, take);
                self.stats.record_output(take, 1);
                self.stats.record_elapsed(start.elapsed());
                return Ok(Some(out));
            }

            let take = self.limit.map_or(n, |l| n.min(l - self.emitted));
            if take == 0 {
                self.stats.record_elapsed(start.elapsed());
                return Ok(None);
            }
            self.emitted += take;
            let out = if take == n {
                dense
            } else {
                dense.slice(0, take)
            };
            self.stats.record_output(take, 1);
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

struct SetOpExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    op: BoundSetOp,
    all: bool,
    output: Vec<OutputColumn>,
    batches: Option<Vec<DataChunk>>,
    cursor: usize,
    stats: OperatorStats,
}

impl SetOpExec {
    fn new(
        left: Box<dyn Operator>,
        right: Box<dyn Operator>,
        op: BoundSetOp,
        all: bool,
        output: Vec<OutputColumn>,
    ) -> Self {
        Self {
            left,
            right,
            op,
            all,
            output,
            batches: None,
            cursor: 0,
            stats: OperatorStats::new("SetOpExec"),
        }
    }

    fn execute(&mut self) -> Result<Vec<DataChunk>> {
        let left_rows = collect_all(self.left.as_mut())?.to_rows();
        let right_rows = collect_all(self.right.as_mut())?.to_rows();
        self.stats.record_input(left_rows.len() + right_rows.len());

        let mut out_rows = Vec::new();
        match self.op {
            BoundSetOp::Union => {
                if self.all {
                    out_rows.extend(left_rows);
                    out_rows.extend(right_rows);
                } else {
                    let mut seen: HashSet<Vec<ValueKey>> = HashSet::new();
                    for row in left_rows.into_iter().chain(right_rows) {
                        let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                        if seen.insert(key) {
                            out_rows.push(row);
                        }
                    }
                }
            }
            BoundSetOp::Intersect => {
                let mut counts: HashMap<Vec<ValueKey>, usize> = HashMap::new();
                for row in right_rows {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    *counts.entry(key).or_insert(0) += 1;
                }
                let mut emitted: HashSet<Vec<ValueKey>> = HashSet::new();
                for row in left_rows {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    if let Some(c) = counts.get_mut(&key)
                        && *c > 0
                        && (self.all || emitted.insert(key))
                    {
                        *c -= 1;
                        out_rows.push(row);
                    }
                }
            }
            BoundSetOp::Except => {
                let mut counts: HashMap<Vec<ValueKey>, usize> = HashMap::new();
                for row in right_rows {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    *counts.entry(key).or_insert(0) += 1;
                }
                let mut emitted: HashSet<Vec<ValueKey>> = HashSet::new();
                for row in left_rows {
                    let key: Vec<ValueKey> = row.iter().map(ScalarValue::to_key).collect();
                    if let Some(c) = counts.get_mut(&key)
                        && *c > 0
                    {
                        *c -= 1;
                        continue;
                    }
                    if self.all || emitted.insert(key) {
                        out_rows.push(row);
                    }
                }
            }
        }

        rows_to_batches(&self.output, &out_rows, DEFAULT_BATCH_SIZE)
    }
}

impl Operator for SetOpExec {
    fn schema(&self) -> &[OutputColumn] {
        &self.output
    }

    fn next_batch(&mut self) -> Result<Option<DataChunk>> {
        let start = Instant::now();
        if self.batches.is_none() {
            let batches = self.execute()?;
            self.batches = Some(batches);
        }
        let next = self
            .batches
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
