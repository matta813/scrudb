//! Rule-based and cost-based query optimizer.
//!
//! Pipeline stages:
//! 1. Constant folding & dead-branch simplification
//! 2. Subquery decorrelation (`EXISTS` / `NOT EXISTS` -> `Semi` / `Anti` joins)
//! 3. Predicate pushdown through projections and joins
//! 4. Projection pruning (column pushdown)
//! 5. Cost-based join reordering (DP for small join graphs, greedy fallback)
//! 6. Partition / BRIN chunk pruning
//! 7. Index selection & covering-index matching
//! 8. `LIMIT` / Top-N pushdown & redundant sort elimination
//! 9. Bottom-up cost & cardinality annotation

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Add;

use scrudb_sql::Span;
use scrudb_sql::ast::{BinaryOp, LiteralValue, UnaryOp};

use crate::catalog::{Catalog, ColumnType, IndexKind, IndexMeta, PartitionMeta, TableMeta};
use crate::logical::{BoundExpr, BoundJoinType, ColumnRef, IndexChoice, LogicalPlan};
use crate::stats::{
    StatValue, TableStats, estimate_join_cardinality, estimate_predicate_selectivity,
};

/// Multi-dimensional cost estimate for a physical plan operator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cost {
    /// CPU processing cost.
    pub cpu: f64,
    /// Storage I/O cost.
    pub io: f64,
    /// Working memory cost.
    pub memory: f64,
}

impl Default for Cost {
    fn default() -> Self {
        Self::zero()
    }
}

impl Cost {
    /// Zero cost.
    pub const fn zero() -> Self {
        Self {
            cpu: 0.0,
            io: 0.0,
            memory: 0.0,
        }
    }

    /// Returns the combined scalar cost used for plan comparison.
    pub fn total(&self) -> f64 {
        self.cpu + self.io + self.memory
    }
}

impl Add for Cost {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self {
            cpu: self.cpu + rhs.cpu,
            io: self.io + rhs.io,
            memory: self.memory + rhs.memory,
        }
    }
}

/// Tunable cost-model weights inspired by PostgreSQL planner constants.
#[derive(Clone, Debug, PartialEq)]
pub struct CostModel {
    /// Cost of reading one sequential 8 KiB page.
    pub seq_page_cost: f64,
    /// Cost of reading one random 8 KiB page.
    pub random_page_cost: f64,
    /// CPU cost to process one heap tuple.
    pub cpu_tuple_cost: f64,
    /// CPU cost to process one index tuple.
    pub cpu_index_tuple_cost: f64,
    /// CPU cost to evaluate one operator/predicate.
    pub cpu_operator_cost: f64,
    /// Assumed average tuples per 8 KiB page when exact stats are absent.
    pub tuples_per_page: f64,
}

impl Default for CostModel {
    fn default() -> Self {
        Self {
            seq_page_cost: 1.0,
            random_page_cost: 4.0,
            cpu_tuple_cost: 0.01,
            cpu_index_tuple_cost: 0.005,
            cpu_operator_cost: 0.0025,
            tuples_per_page: 100.0,
        }
    }
}

/// Maximum number of join leaves optimized by exact bitmask dynamic programming.
const MAX_DP_RELATIONS: usize = 8;

/// Cost-based query optimizer transforming a bound [`LogicalPlan`] into an annotated plan.
pub struct Optimizer<'a> {
    catalog: &'a dyn Catalog,
    cost_model: CostModel,
}

impl<'a> Optimizer<'a> {
    /// Creates a new [`Optimizer`] using default [`CostModel`] weights.
    pub fn new(catalog: &'a dyn Catalog) -> Self {
        Self {
            catalog,
            cost_model: CostModel::default(),
        }
    }

    /// Overrides the [`CostModel`] used for costing and join reordering.
    pub fn with_cost_model(mut self, model: CostModel) -> Self {
        self.cost_model = model;
        self
    }

    /// Runs the full optimization pipeline on `plan`.
    pub fn optimize(&self, plan: LogicalPlan) -> LogicalPlan {
        let mut current = self.fold_and_simplify(plan);
        current = self.decorrelate_subqueries(current);
        current = self.pushdown_predicates(current, Vec::new());
        current = self.fold_and_simplify(current);
        current = self.reorder_joins(current);
        current = self.prune_projections(current, None);
        current = self.prune_partitions(current);
        current = self.select_indexes(current);
        current = self.optimize_sort_and_limit(current);
        self.annotate_costs(current)
    }

    /// Pass 1: Constant folding & dead-branch simplification.
    fn fold_and_simplify(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Filter {
                input, predicate, ..
            } => {
                let input = self.fold_and_simplify(*input);
                let predicate = fold_expr(predicate);

                if matches!(input, LogicalPlan::Empty { .. }) {
                    return LogicalPlan::Empty {
                        output: input.output_schema(),
                        reason: Some("empty input".to_string()),
                    };
                }

                match &predicate {
                    BoundExpr::Literal {
                        value: LiteralValue::Bool(true),
                        ..
                    } => input,
                    BoundExpr::Literal {
                        value: LiteralValue::Bool(false) | LiteralValue::Null,
                        ..
                    } => LogicalPlan::Empty {
                        output: input.output_schema(),
                        reason: Some("constant false predicate".to_string()),
                    },
                    _ => LogicalPlan::Filter {
                        input: Box::new(input),
                        predicate,
                        estimated_rows: 0.0,
                        cost: 0.0,
                    },
                }
            }
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => {
                let input = self.fold_and_simplify(*input);
                let exprs = exprs
                    .into_iter()
                    .map(|(e, col)| (fold_expr(e), col))
                    .collect();
                LogicalPlan::Project {
                    input: Box::new(input),
                    exprs,
                    distinct,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => {
                let left = self.fold_and_simplify(*left);
                let right = self.fold_and_simplify(*right);
                let on = on.map(fold_expr);

                let left_empty = matches!(left, LogicalPlan::Empty { .. });
                let right_empty = matches!(right, LogicalPlan::Empty { .. });
                let on_false = matches!(
                    &on,
                    Some(BoundExpr::Literal {
                        value: LiteralValue::Bool(false) | LiteralValue::Null,
                        ..
                    })
                );

                if (left_empty
                    && matches!(
                        join_type,
                        BoundJoinType::Inner
                            | BoundJoinType::Cross
                            | BoundJoinType::Left
                            | BoundJoinType::Semi
                            | BoundJoinType::Anti
                    ))
                    || (right_empty
                        && matches!(
                            join_type,
                            BoundJoinType::Inner
                                | BoundJoinType::Cross
                                | BoundJoinType::Right
                                | BoundJoinType::Semi
                        ))
                    || (on_false && matches!(join_type, BoundJoinType::Inner | BoundJoinType::Semi))
                {
                    let mut output = left.output_schema();
                    if !matches!(join_type, BoundJoinType::Semi | BoundJoinType::Anti) {
                        output.extend(right.output_schema());
                    }
                    return LogicalPlan::Empty {
                        output,
                        reason: Some("dead join branch".to_string()),
                    };
                }

                LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    join_type,
                    on,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => LogicalPlan::Aggregate {
                input: Box::new(self.fold_and_simplify(*input)),
                group_by: group_by.into_iter().map(fold_expr).collect(),
                aggregates: aggregates
                    .into_iter()
                    .map(|(e, c)| (fold_expr(e), c))
                    .collect(),
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.fold_and_simplify(*input)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => {
                let input = self.fold_and_simplify(*input);
                if limit == Some(0) {
                    return LogicalPlan::Empty {
                        output: input.output_schema(),
                        reason: Some("LIMIT 0".to_string()),
                    };
                }
                LogicalPlan::Limit {
                    input: Box::new(input),
                    limit,
                    offset,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => LogicalPlan::Window {
                input: Box::new(self.fold_and_simplify(*input)),
                window_exprs,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::SetOp {
                op,
                all,
                left,
                right,
                output,
                ..
            } => LogicalPlan::SetOp {
                op,
                all,
                left: Box::new(self.fold_and_simplify(*left)),
                right: Box::new(self.fold_and_simplify(*right)),
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                projected_columns,
                filter,
                index_choice,
                pruned_partitions,
                total_partitions,
                estimated_rows,
                cost,
            } => {
                let filter = filter.map(fold_expr);
                if matches!(
                    &filter,
                    Some(BoundExpr::Literal {
                        value: LiteralValue::Bool(false) | LiteralValue::Null,
                        ..
                    })
                ) {
                    return LogicalPlan::Empty {
                        output,
                        reason: Some("constant false scan filter".to_string()),
                    };
                }
                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter: filter.filter(|f| {
                        !matches!(
                            f,
                            BoundExpr::Literal {
                                value: LiteralValue::Bool(true),
                                ..
                            }
                        )
                    }),
                    index_choice,
                    pruned_partitions,
                    total_partitions,
                    estimated_rows,
                    cost,
                }
            }
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.fold_and_simplify(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    /// Pass 2: Rewrites `EXISTS` / `NOT EXISTS` filter conjuncts into `Semi` / `Anti` joins.
    fn decorrelate_subqueries(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Filter {
                input, predicate, ..
            } => {
                let mut current = self.decorrelate_subqueries(*input);
                let conjuncts = split_conjuncts(predicate);
                let mut remaining = Vec::new();

                for cond in conjuncts {
                    match cond {
                        BoundExpr::Exists {
                            subquery, negated, ..
                        } => {
                            let right = self.decorrelate_subqueries(*subquery);
                            let join_type = if negated {
                                BoundJoinType::Anti
                            } else {
                                BoundJoinType::Semi
                            };
                            current = LogicalPlan::Join {
                                left: Box::new(current),
                                right: Box::new(right),
                                join_type,
                                on: None,
                                estimated_rows: 0.0,
                                cost: 0.0,
                            };
                        }
                        other => remaining.push(other),
                    }
                }

                if let Some(pred) = combine_conjuncts(remaining) {
                    LogicalPlan::Filter {
                        input: Box::new(current),
                        predicate: pred,
                        estimated_rows: 0.0,
                        cost: 0.0,
                    }
                } else {
                    current
                }
            }
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => LogicalPlan::Project {
                input: Box::new(self.decorrelate_subqueries(*input)),
                exprs,
                distinct,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => LogicalPlan::Join {
                left: Box::new(self.decorrelate_subqueries(*left)),
                right: Box::new(self.decorrelate_subqueries(*right)),
                join_type,
                on,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => LogicalPlan::Aggregate {
                input: Box::new(self.decorrelate_subqueries(*input)),
                group_by,
                aggregates,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.decorrelate_subqueries(*input)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => LogicalPlan::Limit {
                input: Box::new(self.decorrelate_subqueries(*input)),
                limit,
                offset,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => LogicalPlan::Window {
                input: Box::new(self.decorrelate_subqueries(*input)),
                window_exprs,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::SetOp {
                op,
                all,
                left,
                right,
                output,
                ..
            } => LogicalPlan::SetOp {
                op,
                all,
                left: Box::new(self.decorrelate_subqueries(*left)),
                right: Box::new(self.decorrelate_subqueries(*right)),
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.decorrelate_subqueries(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    /// Pass 3: Predicate pushdown through `Filter`, `Project`, `Join`, and into `Scan.filter`.
    fn pushdown_predicates(&self, plan: LogicalPlan, mut pushed: Vec<BoundExpr>) -> LogicalPlan {
        match plan {
            LogicalPlan::Filter {
                input, predicate, ..
            } => {
                pushed.extend(split_conjuncts(predicate));
                self.pushdown_predicates(*input, pushed)
            }
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => {
                let mut subst: HashMap<String, BoundExpr> = HashMap::new();
                for (expr, col) in &exprs {
                    subst.insert(col.name.to_ascii_lowercase(), expr.clone());
                }

                let mut push_below = Vec::new();
                let mut keep_above = Vec::new();

                for pred in pushed {
                    if let Some(rewritten) = substitute_projection(&pred, &subst) {
                        if !rewritten.contains_aggregate() {
                            push_below.push(rewritten);
                        } else {
                            keep_above.push(pred);
                        }
                    } else {
                        keep_above.push(pred);
                    }
                }

                let child = self.pushdown_predicates(*input, push_below);
                let proj = LogicalPlan::Project {
                    input: Box::new(child),
                    exprs,
                    distinct,
                    estimated_rows: 0.0,
                    cost: 0.0,
                };
                wrap_filter(proj, keep_above)
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => {
                let left_rels = collect_relation_keys(&left);
                let right_rels = collect_relation_keys(&right);
                let left_cols = collect_column_names(&left);
                let right_cols = collect_column_names(&right);

                let mut to_left = Vec::new();
                let mut to_right = Vec::new();
                let mut join_on = Vec::new();
                let mut keep_above = Vec::new();

                let mut all_preds = pushed;
                if matches!(join_type, BoundJoinType::Inner | BoundJoinType::Cross)
                    && let Some(on_expr) = on
                {
                    all_preds.extend(split_conjuncts(on_expr));
                } else if let Some(on_expr) = on {
                    join_on.extend(split_conjuncts(on_expr));
                }

                for pred in all_preds {
                    let refs = pred.referenced_columns();
                    if refs.is_empty() {
                        if matches!(join_type, BoundJoinType::Inner | BoundJoinType::Cross) {
                            to_left.push(pred);
                        } else {
                            keep_above.push(pred);
                        }
                        continue;
                    }
                    let only_left =
                        refs_belong_to(&refs, &left_rels, &left_cols, &right_rels, &right_cols);
                    let only_right =
                        refs_belong_to(&refs, &right_rels, &right_cols, &left_rels, &left_cols);

                    match join_type {
                        BoundJoinType::Inner | BoundJoinType::Cross => {
                            if only_left && !only_right {
                                to_left.push(pred);
                            } else if only_right && !only_left {
                                to_right.push(pred);
                            } else {
                                join_on.push(pred);
                            }
                        }
                        BoundJoinType::Left | BoundJoinType::Semi | BoundJoinType::Anti => {
                            if only_left && !only_right {
                                to_left.push(pred);
                            } else {
                                keep_above.push(pred);
                            }
                        }
                        BoundJoinType::Right => {
                            if only_right && !only_left {
                                to_right.push(pred);
                            } else {
                                keep_above.push(pred);
                            }
                        }
                        BoundJoinType::Full => keep_above.push(pred),
                    }
                }

                let left = self.pushdown_predicates(*left, to_left);
                let right = self.pushdown_predicates(*right, to_right);
                let effective_type = if join_type == BoundJoinType::Cross && !join_on.is_empty() {
                    BoundJoinType::Inner
                } else {
                    join_type
                };
                let join_plan = LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    join_type: effective_type,
                    on: combine_conjuncts(join_on),
                    estimated_rows: 0.0,
                    cost: 0.0,
                };
                wrap_filter(join_plan, keep_above)
            }
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                projected_columns,
                filter,
                index_choice,
                pruned_partitions,
                total_partitions,
                estimated_rows,
                cost,
            } => {
                let mut combined = Vec::new();
                if let Some(existing) = filter {
                    combined.extend(split_conjuncts(existing));
                }
                combined.extend(pushed);
                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter: combine_conjuncts(combined),
                    index_choice,
                    pruned_partitions,
                    total_partitions,
                    estimated_rows,
                    cost,
                }
            }
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.pushdown_predicates(*input, pushed)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => {
                let child = self.pushdown_predicates(*input, Vec::new());
                let lim = LogicalPlan::Limit {
                    input: Box::new(child),
                    limit,
                    offset,
                    estimated_rows: 0.0,
                    cost: 0.0,
                };
                wrap_filter(lim, pushed)
            }
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => {
                let child = self.pushdown_predicates(*input, Vec::new());
                let agg = LogicalPlan::Aggregate {
                    input: Box::new(child),
                    group_by,
                    aggregates,
                    output,
                    estimated_rows: 0.0,
                    cost: 0.0,
                };
                wrap_filter(agg, pushed)
            }
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => {
                let child = self.pushdown_predicates(*input, Vec::new());
                let win = LogicalPlan::Window {
                    input: Box::new(child),
                    window_exprs,
                    output,
                    estimated_rows: 0.0,
                    cost: 0.0,
                };
                wrap_filter(win, pushed)
            }
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.pushdown_predicates(*plan, Vec::new())),
                analyze,
                format,
            },
            other => wrap_filter(other, pushed),
        }
    }

    /// Pass 4: Projection pruning (column pushdown into `Scan.projected_columns`).
    fn prune_projections(
        &self,
        plan: LogicalPlan,
        required: Option<BTreeSet<String>>,
    ) -> LogicalPlan {
        match plan {
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => {
                let mut child_req = BTreeSet::new();
                for (expr, _) in &exprs {
                    for col in expr.referenced_columns() {
                        child_req.insert(col.name.to_ascii_lowercase());
                    }
                }
                let input = self.prune_projections(*input, Some(child_req));
                LogicalPlan::Project {
                    input: Box::new(input),
                    exprs,
                    distinct,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Filter {
                input, predicate, ..
            } => {
                let mut child_req = required.unwrap_or_default();
                for col in predicate.referenced_columns() {
                    child_req.insert(col.name.to_ascii_lowercase());
                }
                LogicalPlan::Filter {
                    input: Box::new(self.prune_projections(*input, Some(child_req))),
                    predicate,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => {
                let mut combined_req = required.unwrap_or_default();
                if let Some(expr) = &on {
                    for col in expr.referenced_columns() {
                        combined_req.insert(col.name.to_ascii_lowercase());
                    }
                }
                let left_cols = collect_column_names(&left);
                let right_cols = collect_column_names(&right);
                let left_req: BTreeSet<String> =
                    combined_req.intersection(&left_cols).cloned().collect();
                let right_req: BTreeSet<String> =
                    combined_req.intersection(&right_cols).cloned().collect();
                LogicalPlan::Join {
                    left: Box::new(self.prune_projections(*left, Some(left_req))),
                    right: Box::new(self.prune_projections(*right, Some(right_req))),
                    join_type,
                    on,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => {
                let mut child_req = required.unwrap_or_default();
                for key in &order_by {
                    for col in key.expr.referenced_columns() {
                        child_req.insert(col.name.to_ascii_lowercase());
                    }
                }
                LogicalPlan::Sort {
                    input: Box::new(self.prune_projections(*input, Some(child_req))),
                    order_by,
                    limit,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => LogicalPlan::Limit {
                input: Box::new(self.prune_projections(*input, required)),
                limit,
                offset,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => {
                let mut child_req = BTreeSet::new();
                for g in &group_by {
                    for col in g.referenced_columns() {
                        child_req.insert(col.name.to_ascii_lowercase());
                    }
                }
                for (expr, _) in &aggregates {
                    for col in expr.referenced_columns() {
                        child_req.insert(col.name.to_ascii_lowercase());
                    }
                }
                LogicalPlan::Aggregate {
                    input: Box::new(self.prune_projections(*input, Some(child_req))),
                    group_by,
                    aggregates,
                    output,
                    estimated_rows: 0.0,
                    cost: 0.0,
                }
            }
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                filter,
                index_choice,
                pruned_partitions,
                total_partitions,
                estimated_rows,
                cost,
                ..
            } => {
                let projected_columns = required.map(|mut req| {
                    if let Some(f) = &filter {
                        for col in f.referenced_columns() {
                            req.insert(col.name.to_ascii_lowercase());
                        }
                    }
                    output
                        .iter()
                        .filter(|c| req.contains(&c.name.to_ascii_lowercase()))
                        .map(|c| c.name.clone())
                        .collect()
                });
                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter,
                    index_choice,
                    pruned_partitions,
                    total_partitions,
                    estimated_rows,
                    cost,
                }
            }
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.prune_projections(*plan, None)),
                analyze,
                format,
            },
            other => other,
        }
    }

    /// Pass 5: Cost-based join reordering using DP for small graphs and greedy fallback otherwise.
    fn reorder_joins(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Join {
                join_type: BoundJoinType::Inner | BoundJoinType::Cross,
                ..
            } => {
                let mut leaves = Vec::new();
                let mut predicates = Vec::new();
                collect_inner_join_graph(plan, &mut leaves, &mut predicates);
                if leaves.len() <= 1 {
                    return leaves.pop().unwrap_or(LogicalPlan::Empty {
                        output: Vec::new(),
                        reason: None,
                    });
                }
                let optimized_leaves: Vec<LogicalPlan> =
                    leaves.into_iter().map(|l| self.reorder_joins(l)).collect();
                if optimized_leaves.len() <= MAX_DP_RELATIONS {
                    self.dp_reorder_joins(optimized_leaves, predicates)
                } else {
                    self.greedy_reorder_joins(optimized_leaves, predicates)
                }
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => LogicalPlan::Join {
                left: Box::new(self.reorder_joins(*left)),
                right: Box::new(self.reorder_joins(*right)),
                join_type,
                on,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Filter {
                input, predicate, ..
            } => LogicalPlan::Filter {
                input: Box::new(self.reorder_joins(*input)),
                predicate,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => LogicalPlan::Project {
                input: Box::new(self.reorder_joins(*input)),
                exprs,
                distinct,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => LogicalPlan::Aggregate {
                input: Box::new(self.reorder_joins(*input)),
                group_by,
                aggregates,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.reorder_joins(*input)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => LogicalPlan::Limit {
                input: Box::new(self.reorder_joins(*input)),
                limit,
                offset,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => LogicalPlan::Window {
                input: Box::new(self.reorder_joins(*input)),
                window_exprs,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.reorder_joins(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    fn dp_reorder_joins(
        &self,
        leaves: Vec<LogicalPlan>,
        predicates: Vec<BoundExpr>,
    ) -> LogicalPlan {
        let n = leaves.len();
        let leaf_rels: Vec<HashSet<String>> = leaves.iter().map(collect_relation_keys).collect();
        let leaf_cols: Vec<BTreeSet<String>> = leaves.iter().map(collect_column_names).collect();

        let total_masks = 1usize << n;
        let mut dp: Vec<Option<(LogicalPlan, f64, f64)>> = vec![None; total_masks];

        for (i, leaf) in leaves.into_iter().enumerate() {
            let annotated = self.annotate_costs(leaf);
            let rows = annotated.estimated_rows().max(1.0);
            let cost = annotated.cost();
            dp[1 << i] = Some((annotated, rows, cost));
        }

        for mask in 1..total_masks {
            if mask.count_ones() <= 1 {
                continue;
            }
            let mut best: Option<(LogicalPlan, f64, f64)> = None;
            let mut sub = (mask - 1) & mask;
            while sub > 0 {
                let other = mask ^ sub;
                if sub < other
                    && let (Some((l_plan, l_rows, l_cost)), Some((r_plan, r_rows, r_cost))) =
                        (&dp[sub], &dp[other])
                {
                    let applicable =
                        find_connecting_predicates(&predicates, sub, other, &leaf_rels, &leaf_cols);
                    let join_type = if applicable.is_empty() {
                        BoundJoinType::Cross
                    } else {
                        BoundJoinType::Inner
                    };
                    let est_rows = if applicable.is_empty() {
                        l_rows * r_rows
                    } else {
                        estimate_join_cardinality(
                            *l_rows,
                            *r_rows,
                            (*l_rows).min(1000.0),
                            (*r_rows).min(1000.0),
                        )
                    };
                    let join_cost = l_cost
                        + r_cost
                        + self.join_operator_cost(*l_rows, *r_rows, est_rows, join_type);

                    let replace = best
                        .as_ref()
                        .is_none_or(|(_, _, best_cost)| join_cost < *best_cost);
                    if replace {
                        let candidate = LogicalPlan::Join {
                            left: Box::new(l_plan.clone()),
                            right: Box::new(r_plan.clone()),
                            join_type,
                            on: combine_conjuncts(applicable),
                            estimated_rows: est_rows,
                            cost: join_cost,
                        };
                        best = Some((candidate, est_rows, join_cost));
                    }
                }
                sub = (sub - 1) & mask;
            }
            dp[mask] = best;
        }

        dp[total_masks - 1]
            .take()
            .map(|(plan, _, _)| plan)
            .unwrap_or(LogicalPlan::Empty {
                output: Vec::new(),
                reason: None,
            })
    }

    fn greedy_reorder_joins(
        &self,
        mut plans: Vec<LogicalPlan>,
        mut remaining_preds: Vec<BoundExpr>,
    ) -> LogicalPlan {
        // Annotate initial leaf sizes.
        for p in &mut plans {
            *p = self.annotate_costs(p.clone());
        }
        // Sort smallest first to build a low-cost left-deep tree.
        plans.sort_by(|a, b| {
            a.estimated_rows()
                .partial_cmp(&b.estimated_rows())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut acc = plans.remove(0);
        while !plans.is_empty() {
            let acc_rels = collect_relation_keys(&acc);
            let acc_cols = collect_column_names(&acc);

            let mut best_idx = 0usize;
            let mut best_cost = f64::INFINITY;
            for (i, cand) in plans.iter().enumerate() {
                let c_rels = collect_relation_keys(cand);
                let c_cols = collect_column_names(cand);
                let has_pred = remaining_preds
                    .iter()
                    .any(|p| pred_connects(p, &acc_rels, &acc_cols, &c_rels, &c_cols));
                let est = if has_pred {
                    estimate_join_cardinality(
                        acc.estimated_rows(),
                        cand.estimated_rows(),
                        acc.estimated_rows().min(1000.0),
                        cand.estimated_rows().min(1000.0),
                    )
                } else {
                    acc.estimated_rows() * cand.estimated_rows()
                };
                if est < best_cost {
                    best_cost = est;
                    best_idx = i;
                }
            }

            let right = plans.remove(best_idx);
            let r_rels = collect_relation_keys(&right);
            let r_cols = collect_column_names(&right);
            let mut join_preds = Vec::new();
            let mut still_left = Vec::new();
            for p in remaining_preds {
                if pred_connects(&p, &acc_rels, &acc_cols, &r_rels, &r_cols) {
                    join_preds.push(p);
                } else {
                    still_left.push(p);
                }
            }
            remaining_preds = still_left;
            let join_type = if join_preds.is_empty() {
                BoundJoinType::Cross
            } else {
                BoundJoinType::Inner
            };
            acc = LogicalPlan::Join {
                left: Box::new(acc),
                right: Box::new(right),
                join_type,
                on: combine_conjuncts(join_preds),
                estimated_rows: best_cost,
                cost: 0.0,
            };
        }
        wrap_filter(acc, remaining_preds)
    }

    /// Pass 6: Partition and BRIN chunk pruning based on pushed-down scan predicates.
    fn prune_partitions(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                projected_columns,
                filter,
                index_choice,
                estimated_rows,
                cost,
                ..
            } => {
                let Some(meta) = self.catalog.get_table(Some(&schema), &table) else {
                    return LogicalPlan::Scan {
                        schema,
                        table,
                        alias,
                        output,
                        projected_columns,
                        filter,
                        index_choice,
                        pruned_partitions: Vec::new(),
                        total_partitions: 0,
                        estimated_rows,
                        cost,
                    };
                };
                let total_partitions = meta.partitions.len();
                let mut pruned = Vec::new();
                if total_partitions > 0
                    && let Some(ref f) = filter
                {
                    let conjuncts = split_conjuncts(f.clone());
                    for part in &meta.partitions {
                        if !partition_may_match(part, &conjuncts) {
                            pruned.push(part.name.clone());
                        }
                    }
                    if pruned.len() == total_partitions {
                        return LogicalPlan::Empty {
                            output,
                            reason: Some(format!("all {total_partitions} partitions pruned")),
                        };
                    }
                }
                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter,
                    index_choice,
                    pruned_partitions: pruned,
                    total_partitions,
                    estimated_rows,
                    cost,
                }
            }
            LogicalPlan::Filter {
                input, predicate, ..
            } => LogicalPlan::Filter {
                input: Box::new(self.prune_partitions(*input)),
                predicate,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => LogicalPlan::Project {
                input: Box::new(self.prune_partitions(*input)),
                exprs,
                distinct,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => LogicalPlan::Join {
                left: Box::new(self.prune_partitions(*left)),
                right: Box::new(self.prune_partitions(*right)),
                join_type,
                on,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => LogicalPlan::Aggregate {
                input: Box::new(self.prune_partitions(*input)),
                group_by,
                aggregates,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.prune_partitions(*input)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => LogicalPlan::Limit {
                input: Box::new(self.prune_partitions(*input)),
                limit,
                offset,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => LogicalPlan::Window {
                input: Box::new(self.prune_partitions(*input)),
                window_exprs,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.prune_partitions(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    /// Pass 7: Cost-based index selection and covering-index matching.
    fn select_indexes(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                projected_columns,
                filter,
                pruned_partitions,
                total_partitions,
                estimated_rows,
                cost,
                ..
            } => {
                let index_choice = self
                    .catalog
                    .get_table(Some(&schema), &table)
                    .and_then(|meta| {
                        let filter_ref = filter.as_ref()?;
                        let req_cols = projected_columns
                            .clone()
                            .unwrap_or_else(|| output.iter().map(|c| c.name.clone()).collect());
                        self.choose_best_index(meta, filter_ref, &req_cols)
                            .map(Box::new)
                    });

                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter,
                    index_choice,
                    pruned_partitions,
                    total_partitions,
                    estimated_rows,
                    cost,
                }
            }
            LogicalPlan::Filter {
                input, predicate, ..
            } => LogicalPlan::Filter {
                input: Box::new(self.select_indexes(*input)),
                predicate,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => LogicalPlan::Project {
                input: Box::new(self.select_indexes(*input)),
                exprs,
                distinct,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => LogicalPlan::Join {
                left: Box::new(self.select_indexes(*left)),
                right: Box::new(self.select_indexes(*right)),
                join_type,
                on,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => LogicalPlan::Aggregate {
                input: Box::new(self.select_indexes(*input)),
                group_by,
                aggregates,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => LogicalPlan::Sort {
                input: Box::new(self.select_indexes(*input)),
                order_by,
                limit,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => LogicalPlan::Limit {
                input: Box::new(self.select_indexes(*input)),
                limit,
                offset,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => LogicalPlan::Window {
                input: Box::new(self.select_indexes(*input)),
                window_exprs,
                output,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.select_indexes(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    fn choose_best_index(
        &self,
        meta: &TableMeta,
        filter: &BoundExpr,
        required_cols: &[String],
    ) -> Option<IndexChoice> {
        if meta.indexes.is_empty() {
            return None;
        }
        let seq_cost = self.seq_scan_cost(meta.row_count).total();
        let conjuncts = split_conjuncts(filter.clone());

        let mut best: Option<(f64, IndexChoice)> = None;
        for idx in &meta.indexes {
            let (matched, residual): (Vec<_>, Vec<_>) = conjuncts
                .iter()
                .cloned()
                .partition(|c| predicate_matches_index(c, idx));
            if matched.is_empty() {
                continue;
            }
            let idx_pred = combine_conjuncts(matched).unwrap();
            let sel = estimate_predicate_selectivity(&idx_pred, &meta.stats);
            let matching_rows = (meta.row_count * sel).max(1.0);
            let covering = idx.is_covering_for(required_cols);
            let idx_cost = self.index_scan_cost(meta.row_count, matching_rows, covering, idx.kind);

            if idx_cost < seq_cost && best.as_ref().is_none_or(|(bc, _)| idx_cost < *bc) {
                best = Some((
                    idx_cost,
                    IndexChoice {
                        index_name: idx.name.clone(),
                        kind: idx.kind,
                        covering,
                        key_columns: idx.columns.clone(),
                        index_predicate: Some(idx_pred),
                        residual_filter: combine_conjuncts(residual),
                    },
                ));
            }
        }
        best.map(|(_, choice)| choice)
    }

    /// Pass 8: `LIMIT` / Top-N fusion and redundant sort elimination.
    fn optimize_sort_and_limit(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => {
                let child = self.optimize_sort_and_limit(*input);
                match child {
                    LogicalPlan::Sort {
                        input: sort_in,
                        order_by,
                        limit: existing_lim,
                        ..
                    } => {
                        let fused_limit = limit.map(|l| l.saturating_add(offset));
                        let effective = match (existing_lim, fused_limit) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        };
                        let sort = LogicalPlan::Sort {
                            input: sort_in,
                            order_by,
                            limit: effective,
                            estimated_rows: 0.0,
                            cost: 0.0,
                        };
                        LogicalPlan::Limit {
                            input: Box::new(sort),
                            limit,
                            offset,
                            estimated_rows: 0.0,
                            cost: 0.0,
                        }
                    }
                    other => LogicalPlan::Limit {
                        input: Box::new(other),
                        limit,
                        offset,
                        estimated_rows: 0.0,
                        cost: 0.0,
                    },
                }
            }
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => {
                let child = self.optimize_sort_and_limit(*input);
                match child {
                    // Eliminate redundant inner sort.
                    LogicalPlan::Sort { input: inner, .. } => LogicalPlan::Sort {
                        input: inner,
                        order_by,
                        limit,
                        estimated_rows: 0.0,
                        cost: 0.0,
                    },
                    LogicalPlan::Empty { output, reason } => LogicalPlan::Empty { output, reason },
                    LogicalPlan::Values {
                        rows,
                        output,
                        estimated_rows,
                        cost,
                    } if rows.len() <= 1 => LogicalPlan::Values {
                        rows,
                        output,
                        estimated_rows,
                        cost,
                    },
                    other => LogicalPlan::Sort {
                        input: Box::new(other),
                        order_by,
                        limit,
                        estimated_rows: 0.0,
                        cost: 0.0,
                    },
                }
            }
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => LogicalPlan::Project {
                input: Box::new(self.optimize_sort_and_limit(*input)),
                exprs,
                distinct,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Filter {
                input, predicate, ..
            } => LogicalPlan::Filter {
                input: Box::new(self.optimize_sort_and_limit(*input)),
                predicate,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => LogicalPlan::Join {
                left: Box::new(self.optimize_sort_and_limit(*left)),
                right: Box::new(self.optimize_sort_and_limit(*right)),
                join_type,
                on,
                estimated_rows: 0.0,
                cost: 0.0,
            },
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.optimize_sort_and_limit(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    /// Pass 9: Bottom-up cost and cardinality annotation.
    fn annotate_costs(&self, plan: LogicalPlan) -> LogicalPlan {
        match plan {
            LogicalPlan::Scan {
                schema,
                table,
                alias,
                output,
                projected_columns,
                filter,
                index_choice,
                pruned_partitions,
                total_partitions,
                ..
            } => {
                let (base_rows, stats) = self
                    .catalog
                    .get_table(Some(&schema), &table)
                    .map(|m| (m.row_count, m.stats.clone()))
                    .unwrap_or_else(|| (1000.0, TableStats::new(1000.0)));

                let partition_frac = if total_partitions > 0 {
                    ((total_partitions - pruned_partitions.len()) as f64 / total_partitions as f64)
                        .clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let scanned_rows = base_rows * partition_frac;
                let sel = filter
                    .as_ref()
                    .map(|f| estimate_predicate_selectivity(f, &stats))
                    .unwrap_or(1.0);
                let est_rows = (scanned_rows * sel).max(if scanned_rows > 0.0 { 1.0 } else { 0.0 });

                let cost = match &index_choice {
                    Some(ic) => {
                        self.index_scan_cost(scanned_rows.max(1.0), est_rows, ic.covering, ic.kind)
                    }
                    None => self.seq_scan_cost(scanned_rows).total(),
                };

                LogicalPlan::Scan {
                    schema,
                    table,
                    alias,
                    output,
                    projected_columns,
                    filter,
                    index_choice,
                    pruned_partitions,
                    total_partitions,
                    estimated_rows: est_rows,
                    cost,
                }
            }
            LogicalPlan::Filter {
                input, predicate, ..
            } => {
                let input = self.annotate_costs(*input);
                let est = (input.estimated_rows() * 0.5).max(0.0);
                let cost =
                    input.cost() + input.estimated_rows() * self.cost_model.cpu_operator_cost;
                LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Project {
                input,
                exprs,
                distinct,
                ..
            } => {
                let input = self.annotate_costs(*input);
                let rows = input.estimated_rows();
                let est = if distinct {
                    (rows * 0.7).max(if rows > 0.0 { 1.0 } else { 0.0 })
                } else {
                    rows
                };
                let proj_cost =
                    rows * (exprs.len().max(1) as f64) * self.cost_model.cpu_operator_cost;
                let cost = input.cost() + proj_cost;
                LogicalPlan::Project {
                    input: Box::new(input),
                    exprs,
                    distinct,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Join {
                left,
                right,
                join_type,
                on,
                ..
            } => {
                let left = self.annotate_costs(*left);
                let right = self.annotate_costs(*right);
                let lr = left.estimated_rows();
                let rr = right.estimated_rows();
                let est = match join_type {
                    BoundJoinType::Cross => lr * rr,
                    BoundJoinType::Semi | BoundJoinType::Anti => (lr * 0.5).max(0.0),
                    _ => estimate_join_cardinality(lr, rr, lr.min(1000.0), rr.min(1000.0)),
                };
                let cost =
                    left.cost() + right.cost() + self.join_operator_cost(lr, rr, est, join_type);
                LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    join_type,
                    on,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
                output,
                ..
            } => {
                let input = self.annotate_costs(*input);
                let rows = input.estimated_rows();
                let est = if group_by.is_empty() {
                    1.0
                } else {
                    (rows * 0.25).max(1.0)
                };
                let cost = input.cost() + rows * self.cost_model.cpu_tuple_cost * 1.5;
                LogicalPlan::Aggregate {
                    input: Box::new(input),
                    group_by,
                    aggregates,
                    output,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Sort {
                input,
                order_by,
                limit,
                ..
            } => {
                let input = self.annotate_costs(*input);
                let rows = input.estimated_rows().max(1.0);
                let sort_factor = match limit {
                    Some(k) if (k as f64) < rows => (k as f64).max(2.0).log2(),
                    _ => rows.max(2.0).log2(),
                };
                let cost = input.cost() + rows * sort_factor * self.cost_model.cpu_operator_cost;
                let est = match limit {
                    Some(k) => input.estimated_rows().min(k as f64),
                    None => input.estimated_rows(),
                };
                LogicalPlan::Sort {
                    input: Box::new(input),
                    order_by,
                    limit,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Limit {
                input,
                limit,
                offset,
                ..
            } => {
                let input = self.annotate_costs(*input);
                let after_offset = (input.estimated_rows() - offset as f64).max(0.0);
                let est = match limit {
                    Some(l) => after_offset.min(l as f64),
                    None => after_offset,
                };
                let cost = input.cost() + est * self.cost_model.cpu_tuple_cost;
                LogicalPlan::Limit {
                    input: Box::new(input),
                    limit,
                    offset,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Window {
                input,
                window_exprs,
                output,
                ..
            } => {
                let input = self.annotate_costs(*input);
                let rows = input.estimated_rows();
                let cost =
                    input.cost() + rows * rows.max(2.0).log2() * self.cost_model.cpu_operator_cost;
                LogicalPlan::Window {
                    input: Box::new(input),
                    window_exprs,
                    output,
                    estimated_rows: rows,
                    cost,
                }
            }
            LogicalPlan::SetOp {
                op,
                all,
                left,
                right,
                output,
                ..
            } => {
                let left = self.annotate_costs(*left);
                let right = self.annotate_costs(*right);
                let est = left.estimated_rows() + right.estimated_rows();
                let cost = left.cost() + right.cost() + est * self.cost_model.cpu_tuple_cost;
                LogicalPlan::SetOp {
                    op,
                    all,
                    left: Box::new(left),
                    right: Box::new(right),
                    output,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Values { rows, output, .. } => {
                let est = rows.len() as f64;
                let cost = est * self.cost_model.cpu_tuple_cost;
                LogicalPlan::Values {
                    rows,
                    output,
                    estimated_rows: est,
                    cost,
                }
            }
            LogicalPlan::Explain {
                plan,
                analyze,
                format,
            } => LogicalPlan::Explain {
                plan: Box::new(self.annotate_costs(*plan)),
                analyze,
                format,
            },
            other => other,
        }
    }

    fn seq_scan_cost(&self, rows: f64) -> Cost {
        let pages = (rows / self.cost_model.tuples_per_page).ceil().max(1.0);
        Cost {
            cpu: rows * self.cost_model.cpu_tuple_cost,
            io: pages * self.cost_model.seq_page_cost,
            memory: 0.0,
        }
    }

    fn index_scan_cost(
        &self,
        total_rows: f64,
        matching_rows: f64,
        covering: bool,
        kind: IndexKind,
    ) -> f64 {
        let tree_height = total_rows.max(2.0).log2() * 0.25;
        let idx_io = match kind {
            IndexKind::Hash => 1.0,
            IndexKind::Brin => (total_rows / self.cost_model.tuples_per_page / 128.0).max(1.0),
            IndexKind::BTree | IndexKind::Gin | IndexKind::Hnsw => {
                tree_height + (matching_rows / self.cost_model.tuples_per_page).ceil()
            }
        };
        let heap_io = if covering {
            0.0
        } else {
            let pages = (total_rows / self.cost_model.tuples_per_page).max(1.0);
            matching_rows.min(pages) * self.cost_model.random_page_cost
        };
        let cpu = matching_rows * self.cost_model.cpu_index_tuple_cost
            + if covering {
                0.0
            } else {
                matching_rows * self.cost_model.cpu_tuple_cost
            };
        idx_io * self.cost_model.random_page_cost * 0.5 + heap_io + cpu
    }

    fn join_operator_cost(
        &self,
        left_rows: f64,
        right_rows: f64,
        output_rows: f64,
        join_type: BoundJoinType,
    ) -> f64 {
        match join_type {
            BoundJoinType::Cross => left_rows * right_rows * self.cost_model.cpu_tuple_cost,
            _ => {
                // Hash join model: build on smaller side, probe with larger side.
                let (build, probe) = if left_rows < right_rows {
                    (left_rows, right_rows)
                } else {
                    (right_rows, left_rows)
                };
                build * self.cost_model.cpu_tuple_cost * 2.0
                    + probe * self.cost_model.cpu_tuple_cost
                    + output_rows * self.cost_model.cpu_operator_cost
            }
        }
    }
}

/// Folds constant subexpressions and applies algebraic boolean simplifications.
pub fn fold_expr(expr: BoundExpr) -> BoundExpr {
    match expr {
        BoundExpr::Unary {
            op,
            expr: inner,
            data_type,
            span,
        } => {
            let inner = fold_expr(*inner);
            match (&op, &inner) {
                (
                    UnaryOp::Not,
                    BoundExpr::Literal {
                        value: LiteralValue::Bool(b),
                        ..
                    },
                ) => BoundExpr::Literal {
                    value: LiteralValue::Bool(!b),
                    data_type: ColumnType::Boolean,
                    span,
                },
                (
                    UnaryOp::Not,
                    BoundExpr::Literal {
                        value: LiteralValue::Null,
                        ..
                    },
                ) => BoundExpr::Literal {
                    value: LiteralValue::Null,
                    data_type: ColumnType::Boolean,
                    span,
                },
                (
                    UnaryOp::Minus,
                    BoundExpr::Literal {
                        value: LiteralValue::Int(s),
                        ..
                    },
                ) => {
                    if let Ok(v) = s.replace('_', "").parse::<i64>() {
                        return BoundExpr::Literal {
                            value: LiteralValue::Int((-v).to_string()),
                            data_type,
                            span,
                        };
                    }
                    BoundExpr::Unary {
                        op,
                        expr: Box::new(inner),
                        data_type,
                        span,
                    }
                }
                _ => BoundExpr::Unary {
                    op,
                    expr: Box::new(inner),
                    data_type,
                    span,
                },
            }
        }
        BoundExpr::IsNull {
            expr: inner,
            negated,
            span,
        } => {
            let inner = fold_expr(*inner);
            if let BoundExpr::Literal { value, .. } = &inner {
                let is_null = matches!(value, LiteralValue::Null);
                let result = if negated { !is_null } else { is_null };
                return BoundExpr::Literal {
                    value: LiteralValue::Bool(result),
                    data_type: ColumnType::Boolean,
                    span,
                };
            }
            BoundExpr::IsNull {
                expr: Box::new(inner),
                negated,
                span,
            }
        }
        BoundExpr::Binary {
            left,
            op,
            right,
            data_type,
            span,
        } => {
            let l = fold_expr(*left);
            let r = fold_expr(*right);

            // Boolean identity & annihilator simplification.
            match op {
                BinaryOp::And => {
                    if is_bool_lit(&l, true) {
                        return r;
                    }
                    if is_bool_lit(&r, true) {
                        return l;
                    }
                    if is_bool_lit(&l, false) || is_bool_lit(&r, false) {
                        return bool_lit(false, span);
                    }
                }
                BinaryOp::Or => {
                    if is_bool_lit(&l, false) {
                        return r;
                    }
                    if is_bool_lit(&r, false) {
                        return l;
                    }
                    if is_bool_lit(&l, true) || is_bool_lit(&r, true) {
                        return bool_lit(true, span);
                    }
                }
                _ => {}
            }

            // Constant literal folding.
            if let (BoundExpr::Literal { value: lv, .. }, BoundExpr::Literal { value: rv, .. }) =
                (&l, &r)
                && let Some(folded) = fold_binary_literals(lv, op, rv, &data_type, span)
            {
                return folded;
            }

            BoundExpr::Binary {
                left: Box::new(l),
                op,
                right: Box::new(r),
                data_type,
                span,
            }
        }
        other => other,
    }
}

fn fold_binary_literals(
    left: &LiteralValue,
    op: BinaryOp,
    right: &LiteralValue,
    data_type: &ColumnType,
    span: Span,
) -> Option<BoundExpr> {
    if matches!(left, LiteralValue::Int(_)) && matches!(right, LiteralValue::Int(_)) {
        let (LiteralValue::Int(ls), LiteralValue::Int(rs)) = (left, right) else {
            return None;
        };
        let a = ls.replace('_', "").parse::<i64>().ok()?;
        let b = rs.replace('_', "").parse::<i64>().ok()?;
        return match op {
            BinaryOp::Plus => Some(int_lit(a.checked_add(b)?, data_type.clone(), span)),
            BinaryOp::Minus => Some(int_lit(a.checked_sub(b)?, data_type.clone(), span)),
            BinaryOp::Multiply => Some(int_lit(a.checked_mul(b)?, data_type.clone(), span)),
            BinaryOp::Divide if b != 0 => Some(int_lit(a / b, data_type.clone(), span)),
            BinaryOp::Modulo if b != 0 => Some(int_lit(a % b, data_type.clone(), span)),
            BinaryOp::Eq => Some(bool_lit(a == b, span)),
            BinaryOp::NotEq => Some(bool_lit(a != b, span)),
            BinaryOp::Lt => Some(bool_lit(a < b, span)),
            BinaryOp::LtEq => Some(bool_lit(a <= b, span)),
            BinaryOp::Gt => Some(bool_lit(a > b, span)),
            BinaryOp::GtEq => Some(bool_lit(a >= b, span)),
            _ => None,
        };
    }

    if let (LiteralValue::Bool(a), LiteralValue::Bool(b)) = (left, right) {
        return match op {
            BinaryOp::Eq => Some(bool_lit(a == b, span)),
            BinaryOp::NotEq => Some(bool_lit(a != b, span)),
            BinaryOp::And => Some(bool_lit(*a && *b, span)),
            BinaryOp::Or => Some(bool_lit(*a || *b, span)),
            _ => None,
        };
    }

    if let (LiteralValue::String(a), LiteralValue::String(b)) = (left, right) {
        return match op {
            BinaryOp::Eq => Some(bool_lit(a == b, span)),
            BinaryOp::NotEq => Some(bool_lit(a != b, span)),
            BinaryOp::Concat => Some(BoundExpr::Literal {
                value: LiteralValue::String(format!("{a}{b}")),
                data_type: ColumnType::Text,
                span,
            }),
            _ => None,
        };
    }

    None
}

fn is_bool_lit(expr: &BoundExpr, expected: bool) -> bool {
    matches!(
        expr,
        BoundExpr::Literal {
            value: LiteralValue::Bool(b),
            ..
        } if *b == expected
    )
}

fn bool_lit(value: bool, span: Span) -> BoundExpr {
    BoundExpr::Literal {
        value: LiteralValue::Bool(value),
        data_type: ColumnType::Boolean,
        span,
    }
}

fn int_lit(value: i64, data_type: ColumnType, span: Span) -> BoundExpr {
    BoundExpr::Literal {
        value: LiteralValue::Int(value.to_string()),
        data_type,
        span,
    }
}

fn split_conjuncts(expr: BoundExpr) -> Vec<BoundExpr> {
    let mut out = Vec::new();
    collect_conjuncts(expr, &mut out);
    out
}

fn collect_conjuncts(expr: BoundExpr, out: &mut Vec<BoundExpr>) {
    match expr {
        BoundExpr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => {
            collect_conjuncts(*left, out);
            collect_conjuncts(*right, out);
        }
        other => out.push(other),
    }
}

fn combine_conjuncts(mut exprs: Vec<BoundExpr>) -> Option<BoundExpr> {
    if exprs.is_empty() {
        return None;
    }
    let mut acc = exprs.remove(0);
    for expr in exprs {
        let span = acc.span().merge(expr.span());
        acc = BoundExpr::Binary {
            left: Box::new(acc),
            op: BinaryOp::And,
            right: Box::new(expr),
            data_type: ColumnType::Boolean,
            span,
        };
    }
    Some(acc)
}

fn wrap_filter(plan: LogicalPlan, preds: Vec<BoundExpr>) -> LogicalPlan {
    match combine_conjuncts(preds) {
        Some(predicate) => LogicalPlan::Filter {
            input: Box::new(plan),
            predicate,
            estimated_rows: 0.0,
            cost: 0.0,
        },
        None => plan,
    }
}

fn substitute_projection(
    expr: &BoundExpr,
    subst: &HashMap<String, BoundExpr>,
) -> Option<BoundExpr> {
    match expr {
        BoundExpr::Column { col, .. } => {
            let key = col.name.to_ascii_lowercase();
            subst.get(&key).cloned()
        }
        BoundExpr::Binary {
            left,
            op,
            right,
            data_type,
            span,
        } => Some(BoundExpr::Binary {
            left: Box::new(substitute_projection(left, subst)?),
            op: *op,
            right: Box::new(substitute_projection(right, subst)?),
            data_type: data_type.clone(),
            span: *span,
        }),
        BoundExpr::Unary {
            op,
            expr: inner,
            data_type,
            span,
        } => Some(BoundExpr::Unary {
            op: *op,
            expr: Box::new(substitute_projection(inner, subst)?),
            data_type: data_type.clone(),
            span: *span,
        }),
        BoundExpr::IsNull {
            expr: inner,
            negated,
            span,
        } => Some(BoundExpr::IsNull {
            expr: Box::new(substitute_projection(inner, subst)?),
            negated: *negated,
            span: *span,
        }),
        BoundExpr::Literal { .. } | BoundExpr::Placeholder { .. } => Some(expr.clone()),
        _ => None,
    }
}

fn collect_relation_keys(plan: &LogicalPlan) -> HashSet<String> {
    let mut out = HashSet::new();
    match plan {
        LogicalPlan::Scan { table, alias, .. } => {
            if let Some(a) = alias {
                out.insert(a.to_ascii_lowercase());
            } else {
                out.insert(table.to_ascii_lowercase());
            }
        }
        _ => {
            for col in plan.output_schema() {
                if let Some(rel) = col.relation {
                    out.insert(rel.to_ascii_lowercase());
                }
            }
        }
    }
    out
}

fn collect_column_names(plan: &LogicalPlan) -> BTreeSet<String> {
    plan.output_schema()
        .into_iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect()
}

fn refs_belong_to(
    refs: &[ColumnRef],
    target_rels: &HashSet<String>,
    target_cols: &BTreeSet<String>,
    other_rels: &HashSet<String>,
    other_cols: &BTreeSet<String>,
) -> bool {
    refs.iter().all(|r| {
        if let Some(rel) = &r.relation {
            let key = rel.to_ascii_lowercase();
            target_rels.contains(&key) && !other_rels.contains(&key)
        } else {
            let col_key = r.name.to_ascii_lowercase();
            target_cols.contains(&col_key) && !other_cols.contains(&col_key)
        }
    })
}

fn collect_inner_join_graph(
    plan: LogicalPlan,
    leaves: &mut Vec<LogicalPlan>,
    predicates: &mut Vec<BoundExpr>,
) {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type: BoundJoinType::Inner | BoundJoinType::Cross,
            on,
            ..
        } => {
            if let Some(expr) = on {
                predicates.extend(split_conjuncts(expr));
            }
            collect_inner_join_graph(*left, leaves, predicates);
            collect_inner_join_graph(*right, leaves, predicates);
        }
        other => leaves.push(other),
    }
}

fn find_connecting_predicates(
    predicates: &[BoundExpr],
    mask_a: usize,
    mask_b: usize,
    leaf_rels: &[HashSet<String>],
    leaf_cols: &[BTreeSet<String>],
) -> Vec<BoundExpr> {
    let mut rels_a = HashSet::new();
    let mut cols_a = BTreeSet::new();
    let mut rels_b = HashSet::new();
    let mut cols_b = BTreeSet::new();

    for (i, (r, c)) in leaf_rels.iter().zip(leaf_cols.iter()).enumerate() {
        if (mask_a & (1 << i)) != 0 {
            rels_a.extend(r.iter().cloned());
            cols_a.extend(c.iter().cloned());
        } else if (mask_b & (1 << i)) != 0 {
            rels_b.extend(r.iter().cloned());
            cols_b.extend(c.iter().cloned());
        }
    }

    predicates
        .iter()
        .filter(|p| pred_connects(p, &rels_a, &cols_a, &rels_b, &cols_b))
        .cloned()
        .collect()
}

fn pred_connects(
    pred: &BoundExpr,
    rels_a: &HashSet<String>,
    cols_a: &BTreeSet<String>,
    rels_b: &HashSet<String>,
    cols_b: &BTreeSet<String>,
) -> bool {
    let refs = pred.referenced_columns();
    if refs.len() < 2 {
        return false;
    }
    let touches_a = refs.iter().any(|r| match &r.relation {
        Some(rel) => rels_a.contains(&rel.to_ascii_lowercase()),
        None => cols_a.contains(&r.name.to_ascii_lowercase()),
    });
    let touches_b = refs.iter().any(|r| match &r.relation {
        Some(rel) => rels_b.contains(&rel.to_ascii_lowercase()),
        None => cols_b.contains(&r.name.to_ascii_lowercase()),
    });
    let all_in_union = refs.iter().all(|r| match &r.relation {
        Some(rel) => {
            let k = rel.to_ascii_lowercase();
            rels_a.contains(&k) || rels_b.contains(&k)
        }
        None => {
            let k = r.name.to_ascii_lowercase();
            cols_a.contains(&k) || cols_b.contains(&k)
        }
    });
    touches_a && touches_b && all_in_union
}

fn partition_may_match(part: &PartitionMeta, conjuncts: &[BoundExpr]) -> bool {
    for expr in conjuncts {
        if let BoundExpr::Binary {
            left, op, right, ..
        } = expr
        {
            let (col_name, eff_op, val) = match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column { col, .. }, BoundExpr::Literal { value, .. }) => {
                    (col.name.as_str(), *op, StatValue::from_literal(value))
                }
                (BoundExpr::Literal { value, .. }, BoundExpr::Column { col, .. }) => {
                    let flipped = match op {
                        BinaryOp::Lt => BinaryOp::Gt,
                        BinaryOp::LtEq => BinaryOp::GtEq,
                        BinaryOp::Gt => BinaryOp::Lt,
                        BinaryOp::GtEq => BinaryOp::LtEq,
                        other => *other,
                    };
                    (col.name.as_str(), flipped, StatValue::from_literal(value))
                }
                _ => continue,
            };

            if !col_name.eq_ignore_ascii_case(&part.column) {
                continue;
            }
            let Some(val) = val else {
                continue;
            };
            let matches = match eff_op {
                BinaryOp::Eq => part.may_match_eq(&val),
                BinaryOp::Gt => part.may_match_range(Some(&val), false, None, true),
                BinaryOp::GtEq => part.may_match_range(Some(&val), true, None, true),
                BinaryOp::Lt => part.may_match_range(None, true, Some(&val), false),
                BinaryOp::LtEq => part.may_match_range(None, true, Some(&val), true),
                _ => true,
            };
            if !matches {
                return false;
            }
        } else if let BoundExpr::Between {
            expr: target,
            low,
            high,
            negated: false,
            ..
        } = expr
            && let BoundExpr::Column { col, .. } = target.as_ref()
            && col.name.eq_ignore_ascii_case(&part.column)
            && let (BoundExpr::Literal { value: lo, .. }, BoundExpr::Literal { value: hi, .. }) =
                (low.as_ref(), high.as_ref())
            && let (Some(lo_v), Some(hi_v)) =
                (StatValue::from_literal(lo), StatValue::from_literal(hi))
            && !part.may_match_range(Some(&lo_v), true, Some(&hi_v), true)
        {
            return false;
        }
    }
    true
}

fn predicate_matches_index(expr: &BoundExpr, idx: &IndexMeta) -> bool {
    let Some(lead) = idx.columns.first() else {
        return false;
    };
    match expr {
        BoundExpr::Binary {
            left, op, right, ..
        } => {
            let touches_lead = match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column { col, .. }, r) if r.is_literal() => {
                    col.name.eq_ignore_ascii_case(lead)
                }
                (l, BoundExpr::Column { col, .. }) if l.is_literal() => {
                    col.name.eq_ignore_ascii_case(lead)
                }
                _ => false,
            };
            if !touches_lead {
                return false;
            }
            match idx.kind {
                IndexKind::BTree => matches!(
                    op,
                    BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
                ),
                IndexKind::Hash => matches!(op, BinaryOp::Eq),
                IndexKind::Gin => matches!(op, BinaryOp::Contains | BinaryOp::ContainedBy),
                IndexKind::Hnsw => matches!(
                    op,
                    BinaryOp::DistanceL2
                        | BinaryOp::DistanceCosine
                        | BinaryOp::DistanceInnerProduct
                ),
                IndexKind::Brin => matches!(
                    op,
                    BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
                ),
            }
        }
        BoundExpr::Between { expr: target, .. } => {
            matches!(idx.kind, IndexKind::BTree | IndexKind::Brin)
                && matches!(target.as_ref(), BoundExpr::Column { col, .. } if col.name.eq_ignore_ascii_case(lead))
        }
        BoundExpr::InList {
            expr: target,
            negated: false,
            ..
        } => {
            matches!(idx.kind, IndexKind::BTree | IndexKind::Hash)
                && matches!(target.as_ref(), BoundExpr::Column { col, .. } if col.name.eq_ignore_ascii_case(lead))
        }
        _ => false,
    }
}
