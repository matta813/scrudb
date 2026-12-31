//! Name resolution, lexical scoping, wildcard expansion, type inference, and view expansion.

use std::collections::HashMap;

use scrudb_common::{DbError, Result};
use scrudb_sql::Span;
use scrudb_sql::ast::{
    BinaryOp, Cte, DeleteStmt, Expr, FunctionArg, GroupByItem, InsertSource, InsertStmt, Join,
    JoinConstraint, JoinKind, LiteralValue, ObjectName, OrderByExpr, Query, QueryBody, Select,
    SelectItem, SetOp, Statement, TableAlias, TableFactor, TableRelation, UnaryOp, UpdateStmt,
};

use crate::catalog::{Catalog, ColumnType};
use crate::logical::{
    BoundAssignment, BoundExpr, BoundJoinType, BoundSetOp, BoundSortKey, ColumnRef, LogicalPlan,
    OutputColumn,
};

const AGGREGATE_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "BOOL_AND",
    "BOOL_OR",
    "EVERY",
    "STRING_AGG",
    "ARRAY_AGG",
];

#[derive(Clone, Debug)]
struct ScopeRelation {
    qualifier: String,
    columns: Vec<OutputColumn>,
}

#[derive(Clone, Debug, Default)]
struct Scope {
    relations: Vec<ScopeRelation>,
}

impl Scope {
    fn push_relation(&mut self, qualifier: impl Into<String>, columns: Vec<OutputColumn>) {
        self.relations.push(ScopeRelation {
            qualifier: qualifier.into(),
            columns,
        });
    }

    fn resolve_qualified(&self, qualifier: &str, col_name: &str) -> Result<Option<OutputColumn>> {
        let mut found: Option<OutputColumn> = None;
        for rel in &self.relations {
            if rel.qualifier.eq_ignore_ascii_case(qualifier) {
                for col in &rel.columns {
                    if col.name.eq_ignore_ascii_case(col_name) {
                        if found.is_some() {
                            return Err(DbError::ambiguous_column(format!(
                                "column reference `{qualifier}.{col_name}` is ambiguous"
                            )));
                        }
                        found = Some(col.clone());
                    }
                }
            }
        }
        Ok(found)
    }

    fn resolve_unqualified(&self, col_name: &str) -> Result<Option<OutputColumn>> {
        let mut matches: Vec<OutputColumn> = Vec::new();
        for rel in &self.relations {
            for col in &rel.columns {
                if col.name.eq_ignore_ascii_case(col_name) {
                    matches.push(col.clone());
                }
            }
        }
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches.remove(0))),
            _ => Err(DbError::ambiguous_column(format!(
                "column reference `{col_name}` is ambiguous"
            ))),
        }
    }

    fn expand_all(&self) -> Vec<OutputColumn> {
        let mut out = Vec::new();
        for rel in &self.relations {
            out.extend(rel.columns.clone());
        }
        out
    }

    fn expand_qualified(&self, qualifier: &str) -> Option<Vec<OutputColumn>> {
        let mut out = Vec::new();
        let mut matched = false;
        for rel in &self.relations {
            if rel.qualifier.eq_ignore_ascii_case(qualifier) {
                matched = true;
                out.extend(rel.columns.clone());
            }
        }
        matched.then_some(out)
    }
}

#[derive(Clone, Debug)]
struct CteEntry {
    columns: Vec<OutputColumn>,
    plan: LogicalPlan,
}

/// Resolves parsed SQL AST statements into typed [`LogicalPlan`] trees.
pub struct Binder<'a> {
    catalog: &'a dyn Catalog,
    scopes: Vec<Scope>,
    cte_scopes: Vec<HashMap<String, CteEntry>>,
    active_views: Vec<String>,
}

impl<'a> Binder<'a> {
    /// Creates a new [`Binder`] backed by `catalog`.
    pub fn new(catalog: &'a dyn Catalog) -> Self {
        Self {
            catalog,
            scopes: Vec::new(),
            cte_scopes: Vec::new(),
            active_views: Vec::new(),
        }
    }

    /// Binds a top-level SQL [`Statement`] into a [`LogicalPlan`].
    pub fn bind_statement(&mut self, stmt: &Statement) -> Result<LogicalPlan> {
        match stmt {
            Statement::Query(query) => self.bind_query(query),
            Statement::Insert(insert) => self.bind_insert(insert),
            Statement::Update(update) => self.bind_update(update),
            Statement::Delete(delete) => self.bind_delete(delete),
            Statement::Explain(explain) => {
                let inner = self.bind_statement(&explain.statement)?;
                Ok(LogicalPlan::Explain {
                    plan: Box::new(inner),
                    analyze: explain.analyze,
                    format: explain.format.clone(),
                })
            }
            other => Err(DbError::not_supported(format!(
                "statement kind is not supported by the planner: {other:?}"
            ))),
        }
    }

    /// Binds a [`Query`] (including optional `WITH` CTEs, `ORDER BY`, `LIMIT`, `OFFSET`).
    pub fn bind_query(&mut self, query: &Query) -> Result<LogicalPlan> {
        let pushed_cte = if let Some(with) = &query.with {
            let mut map = HashMap::new();
            for cte in &with.ctes {
                let entry = self.bind_cte(cte)?;
                map.insert(cte.name.value.to_ascii_lowercase(), entry);
            }
            self.cte_scopes.push(map);
            true
        } else {
            false
        };

        let result = (|| {
            let mut plan = self.bind_query_body(&query.body)?;
            let out_schema = plan.output_schema();

            if !query.order_by.is_empty() {
                let mut order_scope = Scope::default();
                for col in &out_schema {
                    let qual = col.relation.clone().unwrap_or_default();
                    if let Some(rel) = order_scope
                        .relations
                        .iter_mut()
                        .find(|r| r.qualifier.eq_ignore_ascii_case(&qual))
                    {
                        rel.columns.push(col.clone());
                    } else {
                        order_scope.push_relation(qual, vec![col.clone()]);
                    }
                }

                // Allow ORDER BY to reference input columns not present in the SELECT list
                // (e.g. `SELECT id, name FROM users ORDER BY score DESC`).
                let hidden_candidates: Vec<OutputColumn> = match &plan {
                    LogicalPlan::Project {
                        input,
                        distinct: false,
                        ..
                    } => input
                        .output_schema()
                        .into_iter()
                        .filter(|c| {
                            !out_schema
                                .iter()
                                .any(|o| o.name.eq_ignore_ascii_case(&c.name))
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                for col in &hidden_candidates {
                    let qual = col.relation.clone().unwrap_or_default();
                    if let Some(rel) = order_scope
                        .relations
                        .iter_mut()
                        .find(|r| r.qualifier.eq_ignore_ascii_case(&qual))
                    {
                        rel.columns.push(col.clone());
                    } else {
                        order_scope.push_relation(qual, vec![col.clone()]);
                    }
                }

                self.scopes.push(order_scope);
                let bound_keys_res = self.bind_order_by(&query.order_by);
                self.scopes.pop();
                let bound_keys = bound_keys_res?;

                let mut extra_cols: Vec<OutputColumn> = Vec::new();
                for key in &bound_keys {
                    for cref in key.expr.referenced_columns() {
                        if let Some(hcol) = hidden_candidates.iter().find(|c| {
                            c.name.eq_ignore_ascii_case(&cref.name)
                                && !extra_cols
                                    .iter()
                                    .any(|e| e.name.eq_ignore_ascii_case(&c.name))
                        }) {
                            extra_cols.push(hcol.clone());
                        }
                    }
                }

                if !extra_cols.is_empty()
                    && let LogicalPlan::Project {
                        input,
                        mut exprs,
                        distinct,
                        estimated_rows,
                        cost,
                    } = plan
                {
                    for col in &extra_cols {
                        exprs.push((
                            BoundExpr::Column {
                                col: ColumnRef::new(col.relation.clone(), col.name.clone()),
                                data_type: col.data_type.clone(),
                                span: Span::new(0, 0),
                            },
                            col.clone(),
                        ));
                    }
                    let inner_proj = LogicalPlan::Project {
                        input,
                        exprs,
                        distinct,
                        estimated_rows,
                        cost,
                    };
                    let sorted = LogicalPlan::Sort {
                        input: Box::new(inner_proj),
                        order_by: bound_keys,
                        limit: None,
                        estimated_rows,
                        cost: 0.0,
                    };
                    let outer_exprs = out_schema
                        .iter()
                        .map(|col| {
                            (
                                BoundExpr::Column {
                                    col: ColumnRef::new(col.relation.clone(), col.name.clone()),
                                    data_type: col.data_type.clone(),
                                    span: Span::new(0, 0),
                                },
                                col.clone(),
                            )
                        })
                        .collect();
                    plan = LogicalPlan::Project {
                        input: Box::new(sorted),
                        exprs: outer_exprs,
                        distinct: false,
                        estimated_rows,
                        cost: 0.0,
                    };
                } else {
                    let est = plan.estimated_rows();
                    plan = LogicalPlan::Sort {
                        input: Box::new(plan),
                        order_by: bound_keys,
                        limit: None,
                        estimated_rows: est,
                        cost: 0.0,
                    };
                }
            }

            if query.limit.is_some() || query.offset.is_some() {
                let limit = query
                    .limit
                    .as_ref()
                    .map(|e| eval_non_negative_usize(e, "LIMIT"))
                    .transpose()?;
                let offset = query
                    .offset
                    .as_ref()
                    .map(|e| eval_non_negative_usize(e, "OFFSET"))
                    .transpose()?
                    .unwrap_or(0);
                let est = match limit {
                    Some(l) => plan.estimated_rows().min(l as f64),
                    None => (plan.estimated_rows() - offset as f64).max(0.0),
                };
                plan = LogicalPlan::Limit {
                    input: Box::new(plan),
                    limit,
                    offset,
                    estimated_rows: est,
                    cost: 0.0,
                };
            }

            Ok(plan)
        })();

        if pushed_cte {
            self.cte_scopes.pop();
        }
        result
    }

    /// Binds a standalone expression against the current lexical scope stack.
    pub fn bind_expr(&mut self, expr: &Expr) -> Result<BoundExpr> {
        match expr {
            Expr::Literal { value, span } => Ok(BoundExpr::Literal {
                value: value.clone(),
                data_type: infer_literal_type(value),
                span: *span,
            }),
            Expr::Identifier(ident) => self.resolve_identifier(&ident.value, ident.span),
            Expr::CompoundIdentifier(name) => self.resolve_compound_identifier(name),
            Expr::Placeholder { index, raw, span } => Ok(BoundExpr::Placeholder {
                index: *index,
                raw: raw.clone(),
                data_type: ColumnType::Unknown,
                span: *span,
            }),
            Expr::Binary {
                left,
                op,
                right,
                span,
            } => {
                let l = self.bind_expr(left)?;
                let r = self.bind_expr(right)?;
                let data_type = infer_binary_type(*op, &l.data_type(), &r.data_type(), *span)?;
                Ok(BoundExpr::Binary {
                    left: Box::new(l),
                    op: *op,
                    right: Box::new(r),
                    data_type,
                    span: *span,
                })
            }
            Expr::Unary { op, expr, span } => {
                let inner = self.bind_expr(expr)?;
                let data_type = match op {
                    UnaryOp::Not => ColumnType::Boolean,
                    UnaryOp::Plus | UnaryOp::Minus | UnaryOp::BitNot => inner.data_type(),
                };
                Ok(BoundExpr::Unary {
                    op: *op,
                    expr: Box::new(inner),
                    data_type,
                    span: *span,
                })
            }
            Expr::Function {
                name,
                distinct,
                args,
                filter,
                span,
            } => {
                let fn_name = name
                    .parts
                    .last()
                    .map(|i| i.value.to_ascii_uppercase())
                    .unwrap_or_default();
                let mut bound_args = Vec::with_capacity(args.len());
                let mut arg_types = Vec::with_capacity(args.len());
                for arg in args {
                    match arg {
                        FunctionArg::Wildcard(s) => {
                            bound_args.push(BoundExpr::Wildcard {
                                qualifier: None,
                                span: *s,
                            });
                            arg_types.push(ColumnType::Unknown);
                        }
                        FunctionArg::Expr(e) => {
                            let be = self.bind_expr(e)?;
                            arg_types.push(be.data_type());
                            bound_args.push(be);
                        }
                    }
                }
                let data_type = self
                    .catalog
                    .resolve_function(&fn_name, &arg_types)
                    .ok_or_else(|| {
                        DbError::invalid_input(format!(
                            "no matching overload for function `{fn_name}({})`",
                            arg_types
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    })?;
                let bound_filter = filter
                    .as_deref()
                    .map(|f| self.bind_expr(f).map(Box::new))
                    .transpose()?;
                let is_aggregate = AGGREGATE_FUNCTIONS.contains(&fn_name.as_str());
                Ok(BoundExpr::Function {
                    name: fn_name,
                    distinct: *distinct,
                    args: bound_args,
                    filter: bound_filter,
                    is_aggregate,
                    data_type,
                    span: *span,
                })
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
                span,
            } => {
                let op = operand
                    .as_deref()
                    .map(|e| self.bind_expr(e).map(Box::new))
                    .transpose()?;
                let mut branches = Vec::with_capacity(when_then.len());
                let mut result_type: Option<ColumnType> = None;
                for (w, t) in when_then {
                    let bw = self.bind_expr(w)?;
                    let bt = self.bind_expr(t)?;
                    let ty = bt.data_type();
                    result_type = Some(match result_type {
                        None => ty,
                        Some(prev) => prev.common_type(&ty).unwrap_or(ColumnType::Unknown),
                    });
                    branches.push((bw, bt));
                }
                let be = else_expr
                    .as_deref()
                    .map(|e| self.bind_expr(e).map(Box::new))
                    .transpose()?;
                if let Some(el) = &be {
                    let ty = el.data_type();
                    result_type = Some(match result_type {
                        None => ty,
                        Some(prev) => prev.common_type(&ty).unwrap_or(ColumnType::Unknown),
                    });
                }
                Ok(BoundExpr::Case {
                    operand: op,
                    when_then: branches,
                    else_expr: be,
                    data_type: result_type.unwrap_or(ColumnType::Null),
                    span: *span,
                })
            }
            Expr::Cast {
                expr,
                data_type,
                span,
            } => {
                let inner = self.bind_expr(expr)?;
                Ok(BoundExpr::Cast {
                    expr: Box::new(inner),
                    target_type: ColumnType::from_sql_type(data_type),
                    span: *span,
                })
            }
            Expr::IsNull {
                expr,
                negated,
                span,
            } => Ok(BoundExpr::IsNull {
                expr: Box::new(self.bind_expr(expr)?),
                negated: *negated,
                span: *span,
            }),
            Expr::IsBool {
                expr,
                value,
                negated,
                span,
            } => Ok(BoundExpr::IsBool {
                expr: Box::new(self.bind_expr(expr)?),
                value: *value,
                negated: *negated,
                span: *span,
            }),
            Expr::InList {
                expr,
                list,
                negated,
                span,
            } => {
                let target = self.bind_expr(expr)?;
                let bound_list = list
                    .iter()
                    .map(|e| self.bind_expr(e))
                    .collect::<Result<Vec<_>>>()?;
                Ok(BoundExpr::InList {
                    expr: Box::new(target),
                    list: bound_list,
                    negated: *negated,
                    span: *span,
                })
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
                span,
            } => {
                let target = self.bind_expr(expr)?;
                let sub = self.bind_query(subquery)?;
                Ok(BoundExpr::InSubquery {
                    expr: Box::new(target),
                    subquery: Box::new(sub),
                    negated: *negated,
                    span: *span,
                })
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
                span,
            } => Ok(BoundExpr::Between {
                expr: Box::new(self.bind_expr(expr)?),
                low: Box::new(self.bind_expr(low)?),
                high: Box::new(self.bind_expr(high)?),
                negated: *negated,
                span: *span,
            }),
            Expr::Like {
                expr,
                pattern,
                case_insensitive,
                negated,
                escape,
                span,
            } => Ok(BoundExpr::Like {
                expr: Box::new(self.bind_expr(expr)?),
                pattern: Box::new(self.bind_expr(pattern)?),
                case_insensitive: *case_insensitive,
                negated: *negated,
                escape: escape
                    .as_deref()
                    .map(|e| self.bind_expr(e).map(Box::new))
                    .transpose()?,
                span: *span,
            }),
            Expr::Exists {
                subquery,
                negated,
                span,
            } => {
                let sub = self.bind_query(subquery)?;
                Ok(BoundExpr::Exists {
                    subquery: Box::new(sub),
                    negated: *negated,
                    span: *span,
                })
            }
            Expr::Subquery { query, span } => {
                let sub = self.bind_query(query)?;
                let data_type = sub
                    .output_schema()
                    .first()
                    .map(|c| c.data_type.clone())
                    .unwrap_or(ColumnType::Unknown);
                Ok(BoundExpr::ScalarSubquery {
                    subquery: Box::new(sub),
                    data_type,
                    span: *span,
                })
            }
            Expr::Array { elements, span } => {
                let bound_els = elements
                    .iter()
                    .map(|e| self.bind_expr(e))
                    .collect::<Result<Vec<_>>>()?;
                let elem_type = bound_els
                    .first()
                    .map(BoundExpr::data_type)
                    .unwrap_or(ColumnType::Unknown);
                Ok(BoundExpr::Array {
                    elements: bound_els,
                    data_type: ColumnType::Array(Box::new(elem_type)),
                    span: *span,
                })
            }
            Expr::Window {
                function,
                spec,
                span,
            } => {
                let bound_fn = self.bind_expr(function)?;
                let data_type = bound_fn.data_type();
                let partition_by = spec
                    .partition_by
                    .iter()
                    .map(|e| self.bind_expr(e))
                    .collect::<Result<Vec<_>>>()?;
                let order_by = self.bind_order_by(&spec.order_by)?;
                Ok(BoundExpr::Window {
                    function: Box::new(bound_fn),
                    partition_by,
                    order_by,
                    data_type,
                    span: *span,
                })
            }
        }
    }

    fn bind_cte(&mut self, cte: &Cte) -> Result<CteEntry> {
        let plan = self.bind_query(&cte.query)?;
        let mut columns = plan.output_schema();
        if !cte.columns.is_empty() {
            if cte.columns.len() != columns.len() {
                return Err(DbError::invalid_input(format!(
                    "CTE `{}` specifies {} column names but query returns {}",
                    cte.name.value,
                    cte.columns.len(),
                    columns.len()
                )));
            }
            for (col, alias) in columns.iter_mut().zip(&cte.columns) {
                col.name = alias.value.clone();
                col.relation = Some(cte.name.value.clone());
            }
        } else {
            for col in &mut columns {
                col.relation = Some(cte.name.value.clone());
            }
        }
        Ok(CteEntry { columns, plan })
    }

    fn lookup_cte(&self, name: &str) -> Option<&CteEntry> {
        let key = name.to_ascii_lowercase();
        for scope in self.cte_scopes.iter().rev() {
            if let Some(entry) = scope.get(&key) {
                return Some(entry);
            }
        }
        None
    }

    fn bind_query_body(&mut self, body: &QueryBody) -> Result<LogicalPlan> {
        match body {
            QueryBody::Select(select) => self.bind_select(select),
            QueryBody::Query(query) => self.bind_query(query),
            QueryBody::Values(rows) => self.bind_values(rows),
            QueryBody::SetOperation {
                op,
                all,
                left,
                right,
                ..
            } => {
                let left_plan = self.bind_query_body(left)?;
                let right_plan = self.bind_query_body(right)?;
                let left_schema = left_plan.output_schema();
                let right_schema = right_plan.output_schema();
                if left_schema.len() != right_schema.len() {
                    return Err(DbError::invalid_input(format!(
                        "set operation column count mismatch: {} vs {}",
                        left_schema.len(),
                        right_schema.len()
                    )));
                }
                let bound_op = match op {
                    SetOp::Union => BoundSetOp::Union,
                    SetOp::Intersect => BoundSetOp::Intersect,
                    SetOp::Except => BoundSetOp::Except,
                };
                let est = match bound_op {
                    BoundSetOp::Union => left_plan.estimated_rows() + right_plan.estimated_rows(),
                    BoundSetOp::Intersect => {
                        left_plan.estimated_rows().min(right_plan.estimated_rows())
                    }
                    BoundSetOp::Except => left_plan.estimated_rows(),
                };
                Ok(LogicalPlan::SetOp {
                    op: bound_op,
                    all: *all,
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                    output: left_schema,
                    estimated_rows: est,
                    cost: 0.0,
                })
            }
        }
    }

    fn bind_values(&mut self, rows: &[Vec<Expr>]) -> Result<LogicalPlan> {
        if rows.is_empty() {
            return Ok(LogicalPlan::Empty {
                output: Vec::new(),
                reason: Some("empty VALUES clause".to_string()),
            });
        }
        let mut bound_rows = Vec::with_capacity(rows.len());
        let expected_len = rows[0].len();
        for row in rows {
            if row.len() != expected_len {
                return Err(DbError::invalid_input(format!(
                    "VALUES row length mismatch: expected {expected_len}, got {}",
                    row.len()
                )));
            }
            let bound = row
                .iter()
                .map(|e| self.bind_expr(e))
                .collect::<Result<Vec<_>>>()?;
            bound_rows.push(bound);
        }
        let output = bound_rows[0]
            .iter()
            .enumerate()
            .map(|(i, expr)| {
                OutputColumn::new(
                    Option::<String>::None,
                    format!("column{}", i + 1),
                    expr.data_type(),
                    true,
                )
            })
            .collect();
        let est = bound_rows.len() as f64;
        Ok(LogicalPlan::Values {
            rows: bound_rows,
            output,
            estimated_rows: est,
            cost: 0.0,
        })
    }

    fn bind_select(&mut self, select: &Select) -> Result<LogicalPlan> {
        let mut scope = Scope::default();
        let mut from_plan: Option<LogicalPlan> = None;

        for factor in &select.from {
            let factor_plan = self.bind_table_factor(factor, &mut scope)?;
            from_plan = Some(match from_plan {
                None => factor_plan,
                Some(left) => {
                    let est = left.estimated_rows() * factor_plan.estimated_rows();
                    LogicalPlan::Join {
                        left: Box::new(left),
                        right: Box::new(factor_plan),
                        join_type: BoundJoinType::Cross,
                        on: None,
                        estimated_rows: est,
                        cost: 0.0,
                    }
                }
            });
        }

        let mut plan = from_plan.unwrap_or_else(|| LogicalPlan::Values {
            rows: vec![Vec::new()],
            output: Vec::new(),
            estimated_rows: 1.0,
            cost: 0.0,
        });

        self.scopes.push(scope);
        let result = (|| {
            if let Some(sel_expr) = &select.selection {
                let predicate = self.bind_expr(sel_expr)?;
                let est = plan.estimated_rows() * 0.5;
                plan = LogicalPlan::Filter {
                    input: Box::new(plan),
                    predicate,
                    estimated_rows: est,
                    cost: 0.0,
                };
            }

            let mut group_by_exprs = Vec::new();
            for item in &select.group_by {
                match item {
                    GroupByItem::Expr(e) => group_by_exprs.push(self.bind_expr(e)?),
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                        for e in es {
                            group_by_exprs.push(self.bind_expr(e)?);
                        }
                    }
                    GroupByItem::GroupingSets(sets) => {
                        for set in sets {
                            for e in set {
                                group_by_exprs.push(self.bind_expr(e)?);
                            }
                        }
                    }
                }
            }

            let (proj_exprs, window_exprs, agg_exprs) =
                self.bind_select_projection(&select.projection)?;

            let needs_agg =
                !group_by_exprs.is_empty() || !agg_exprs.is_empty() || select.having.is_some();

            if needs_agg {
                let mut agg_output = Vec::new();
                for (idx, g) in group_by_exprs.iter().enumerate() {
                    let name = match g {
                        BoundExpr::Column { col, .. } => col.name.clone(),
                        _ => format!("group_{}", idx + 1),
                    };
                    agg_output.push(OutputColumn::new(
                        Option::<String>::None,
                        name,
                        g.data_type(),
                        true,
                    ));
                }
                for (_, out) in &agg_exprs {
                    agg_output.push(out.clone());
                }
                let est = if group_by_exprs.is_empty() {
                    1.0
                } else {
                    (plan.estimated_rows() * 0.25).max(1.0)
                };
                plan = LogicalPlan::Aggregate {
                    input: Box::new(plan),
                    group_by: group_by_exprs,
                    aggregates: agg_exprs,
                    output: agg_output,
                    estimated_rows: est,
                    cost: 0.0,
                };
            }

            if let Some(having_expr) = &select.having {
                let predicate = self.bind_expr(having_expr)?;
                let est = plan.estimated_rows() * 0.5;
                plan = LogicalPlan::Filter {
                    input: Box::new(plan),
                    predicate,
                    estimated_rows: est,
                    cost: 0.0,
                };
            }

            if !window_exprs.is_empty() {
                let mut win_output = plan.output_schema();
                for (_, out) in &window_exprs {
                    win_output.push(out.clone());
                }
                let est = plan.estimated_rows();
                plan = LogicalPlan::Window {
                    input: Box::new(plan),
                    window_exprs,
                    output: win_output,
                    estimated_rows: est,
                    cost: 0.0,
                };
            }

            let est = plan.estimated_rows();
            plan = LogicalPlan::Project {
                input: Box::new(plan),
                exprs: proj_exprs,
                distinct: select.distinct,
                estimated_rows: est,
                cost: 0.0,
            };

            Ok(plan)
        })();
        self.scopes.pop();
        result
    }

    #[allow(clippy::type_complexity)]
    fn bind_select_projection(
        &mut self,
        items: &[SelectItem],
    ) -> Result<(
        Vec<(BoundExpr, OutputColumn)>,
        Vec<(BoundExpr, OutputColumn)>,
        Vec<(BoundExpr, OutputColumn)>,
    )> {
        let mut proj = Vec::new();
        let mut windows = Vec::new();
        let mut aggs = Vec::new();

        for (idx, item) in items.iter().enumerate() {
            match item {
                SelectItem::Wildcard(span) => {
                    let cols = self
                        .scopes
                        .last()
                        .map(Scope::expand_all)
                        .unwrap_or_default();
                    for col in cols {
                        let expr = BoundExpr::Column {
                            col: ColumnRef::new(col.relation.clone(), col.name.clone()),
                            data_type: col.data_type.clone(),
                            span: *span,
                        };
                        proj.push((expr, col));
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, span } => {
                    let qual_name = qualifier
                        .parts
                        .last()
                        .map(|i| i.value.clone())
                        .unwrap_or_default();
                    let cols = self
                        .scopes
                        .last()
                        .and_then(|s| s.expand_qualified(&qual_name))
                        .ok_or_else(|| {
                            DbError::undefined_table(format!(
                                "missing FROM-clause entry for table `{qual_name}`"
                            ))
                        })?;
                    for col in cols {
                        let expr = BoundExpr::Column {
                            col: ColumnRef::new(col.relation.clone(), col.name.clone()),
                            data_type: col.data_type.clone(),
                            span: *span,
                        };
                        proj.push((expr, col));
                    }
                }
                SelectItem::Expr { expr, alias, .. } => {
                    let bound = self.bind_expr(expr)?;
                    let col_name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| default_expr_name(&bound, idx));
                    let relation = match &bound {
                        BoundExpr::Column { col, .. }
                            if alias.is_none()
                                || alias
                                    .as_ref()
                                    .is_some_and(|a| a.value.eq_ignore_ascii_case(&col.name)) =>
                        {
                            col.relation.clone()
                        }
                        _ => None,
                    };
                    let out_col = OutputColumn::new(relation, col_name, bound.data_type(), true);
                    let proj_expr = if matches!(bound, BoundExpr::Window { .. }) {
                        windows.push((bound.clone(), out_col.clone()));
                        BoundExpr::Column {
                            col: ColumnRef::new(out_col.relation.clone(), out_col.name.clone()),
                            data_type: out_col.data_type.clone(),
                            span: bound.span(),
                        }
                    } else if bound.contains_aggregate() {
                        aggs.push((bound.clone(), out_col.clone()));
                        BoundExpr::Column {
                            col: ColumnRef::new(out_col.relation.clone(), out_col.name.clone()),
                            data_type: out_col.data_type.clone(),
                            span: bound.span(),
                        }
                    } else {
                        bound
                    };
                    proj.push((proj_expr, out_col));
                }
            }
        }

        Ok((proj, windows, aggs))
    }

    fn bind_table_factor(
        &mut self,
        factor: &TableFactor,
        scope: &mut Scope,
    ) -> Result<LogicalPlan> {
        let mut plan = self.bind_table_relation(&factor.relation, scope)?;
        for join in &factor.joins {
            plan = self.bind_join(plan, join, scope)?;
        }
        Ok(plan)
    }

    fn bind_table_relation(
        &mut self,
        relation: &TableRelation,
        scope: &mut Scope,
    ) -> Result<LogicalPlan> {
        match relation {
            TableRelation::Table { name, alias, .. } => {
                let (schema_opt, table_name) = split_object_name(name);

                // 1. CTE lookup (only when unqualified)
                if schema_opt.is_none()
                    && let Some(cte) = self.lookup_cte(&table_name).cloned()
                {
                    let qualifier = alias
                        .as_ref()
                        .map(|a| a.name.value.clone())
                        .unwrap_or_else(|| table_name.clone());
                    let cols = apply_table_alias(cte.columns, alias.as_ref(), &qualifier);
                    scope.push_relation(qualifier, cols);
                    return Ok(cte.plan);
                }

                // 2. View lookup & circular view expansion
                if let Some(view) = self
                    .catalog
                    .get_view(schema_opt.as_deref(), &table_name)
                    .cloned()
                {
                    let view_key = format!("{}.{}", view.schema, view.name).to_ascii_lowercase();
                    if self.active_views.contains(&view_key) {
                        return Err(DbError::invalid_input(format!(
                            "circular view definition detected involving `{}`",
                            view_key
                        )));
                    }
                    self.active_views.push(view_key);
                    let expanded = self.bind_query(&view.query);
                    self.active_views.pop();
                    let plan = expanded?;

                    let qualifier = alias
                        .as_ref()
                        .map(|a| a.name.value.clone())
                        .unwrap_or_else(|| view.name.clone());
                    let mut cols = plan.output_schema();
                    if !view.columns.is_empty() {
                        for (col, vname) in cols.iter_mut().zip(&view.columns) {
                            col.name = vname.clone();
                        }
                    }
                    let cols = apply_table_alias(cols, alias.as_ref(), &qualifier);
                    scope.push_relation(qualifier, cols);
                    return Ok(plan);
                }

                // 3. Base table lookup
                let table = self
                    .catalog
                    .get_table(schema_opt.as_deref(), &table_name)
                    .ok_or_else(|| {
                        let display = match &schema_opt {
                            Some(s) => format!("{s}.{table_name}"),
                            None => table_name.clone(),
                        };
                        DbError::undefined_table(format!("relation `{display}` does not exist"))
                    })?;

                let qualifier = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .unwrap_or_else(|| table.name.clone());
                let raw_cols: Vec<OutputColumn> = table
                    .columns
                    .iter()
                    .map(|c| {
                        OutputColumn::new(
                            Some(qualifier.clone()),
                            c.name.clone(),
                            c.data_type.clone(),
                            c.nullable,
                        )
                    })
                    .collect();
                let cols = apply_table_alias(raw_cols, alias.as_ref(), &qualifier);
                scope.push_relation(qualifier.clone(), cols.clone());

                Ok(LogicalPlan::Scan {
                    schema: table.schema.clone(),
                    table: table.name.clone(),
                    alias: alias.as_ref().map(|a| a.name.value.clone()),
                    output: cols,
                    projected_columns: None,
                    filter: None,
                    index_choice: None,
                    pruned_partitions: Vec::new(),
                    total_partitions: table.partitions.len(),
                    estimated_rows: table.row_count,
                    cost: 0.0,
                })
            }
            TableRelation::Subquery { query, alias, .. } => {
                let sub = self.bind_query(query)?;
                let qualifier = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .unwrap_or_else(|| "subquery".to_string());
                let cols = apply_table_alias(sub.output_schema(), alias.as_ref(), &qualifier);
                scope.push_relation(qualifier, cols);
                Ok(sub)
            }
        }
    }

    fn bind_join(
        &mut self,
        left: LogicalPlan,
        join: &Join,
        scope: &mut Scope,
    ) -> Result<LogicalPlan> {
        let mut right_scope = Scope::default();
        let right = self.bind_table_relation(&join.relation, &mut right_scope)?;

        let left_cols = scope.expand_all();
        let right_cols = right_scope.expand_all();
        for rel in right_scope.relations {
            scope.relations.push(rel);
        }

        let join_type = match join.kind {
            JoinKind::Inner | JoinKind::Natural => BoundJoinType::Inner,
            JoinKind::Left => BoundJoinType::Left,
            JoinKind::Right => BoundJoinType::Right,
            JoinKind::Full => BoundJoinType::Full,
            JoinKind::Cross => BoundJoinType::Cross,
        };

        let on = match &join.constraint {
            JoinConstraint::On(expr) => {
                self.scopes.push(scope.clone());
                let bound = self.bind_expr(expr);
                self.scopes.pop();
                Some(bound?)
            }
            JoinConstraint::Using(cols) => {
                let mut combined: Option<BoundExpr> = None;
                for ident in cols {
                    let lcol = left_cols
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(&ident.value))
                        .ok_or_else(|| {
                            DbError::undefined_column(format!(
                                "column `{}` specified in USING clause does not exist in left table",
                                ident.value
                            ))
                        })?;
                    let rcol = right_cols
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(&ident.value))
                        .ok_or_else(|| {
                            DbError::undefined_column(format!(
                                "column `{}` specified in USING clause does not exist in right table",
                                ident.value
                            ))
                        })?;
                    let eq = BoundExpr::Binary {
                        left: Box::new(BoundExpr::Column {
                            col: ColumnRef::new(lcol.relation.clone(), lcol.name.clone()),
                            data_type: lcol.data_type.clone(),
                            span: ident.span,
                        }),
                        op: BinaryOp::Eq,
                        right: Box::new(BoundExpr::Column {
                            col: ColumnRef::new(rcol.relation.clone(), rcol.name.clone()),
                            data_type: rcol.data_type.clone(),
                            span: ident.span,
                        }),
                        data_type: ColumnType::Boolean,
                        span: ident.span,
                    };
                    combined = Some(match combined {
                        None => eq,
                        Some(prev) => BoundExpr::Binary {
                            left: Box::new(prev),
                            op: BinaryOp::And,
                            right: Box::new(eq),
                            data_type: ColumnType::Boolean,
                            span: ident.span,
                        },
                    });
                }
                combined
            }
            JoinConstraint::None => None,
        };

        let est = (left.estimated_rows() * right.estimated_rows()).max(1.0);
        Ok(LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            join_type,
            on,
            estimated_rows: est,
            cost: 0.0,
        })
    }

    fn bind_order_by(&mut self, items: &[OrderByExpr]) -> Result<Vec<BoundSortKey>> {
        let mut keys = Vec::with_capacity(items.len());
        for item in items {
            let expr = self.bind_expr(&item.expr)?;
            let asc = item.asc.unwrap_or(true);
            let nulls_first = item.nulls_first.unwrap_or(!asc);
            keys.push(BoundSortKey {
                expr,
                asc,
                nulls_first,
            });
        }
        Ok(keys)
    }

    fn bind_insert(&mut self, stmt: &InsertStmt) -> Result<LogicalPlan> {
        let (schema_opt, table_name) = split_object_name(&stmt.table);
        let table = self
            .catalog
            .get_table(schema_opt.as_deref(), &table_name)
            .ok_or_else(|| {
                DbError::undefined_table(format!("relation `{table_name}` does not exist"))
            })?;

        let columns = if stmt.columns.is_empty() {
            table.columns.iter().map(|c| c.name.clone()).collect()
        } else {
            for col in &stmt.columns {
                if table.column(&col.value).is_none() {
                    return Err(DbError::undefined_column(format!(
                        "column `{}` of relation `{table_name}` does not exist",
                        col.value
                    )));
                }
            }
            stmt.columns.iter().map(|c| c.value.clone()).collect()
        };

        let input = match &stmt.source {
            InsertSource::Values(rows) => self.bind_values(rows)?,
            InsertSource::Query(query) => self.bind_query(query)?,
            InsertSource::DefaultValues => LogicalPlan::Values {
                rows: vec![Vec::new()],
                output: Vec::new(),
                estimated_rows: 1.0,
                cost: 0.0,
            },
        };

        let returning = self.bind_returning(table, &stmt.returning)?;
        Ok(LogicalPlan::Insert {
            table: table.name.clone(),
            columns,
            input: Box::new(input),
            returning,
        })
    }

    fn bind_update(&mut self, stmt: &UpdateStmt) -> Result<LogicalPlan> {
        let (schema_opt, table_name) = split_object_name(&stmt.table);
        let table = self
            .catalog
            .get_table(schema_opt.as_deref(), &table_name)
            .ok_or_else(|| {
                DbError::undefined_table(format!("relation `{table_name}` does not exist"))
            })?;

        let qualifier = stmt
            .alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| table.name.clone());
        let cols: Vec<OutputColumn> = table
            .columns
            .iter()
            .map(|c| {
                OutputColumn::new(
                    Some(qualifier.clone()),
                    c.name.clone(),
                    c.data_type.clone(),
                    c.nullable,
                )
            })
            .collect();

        let scan = LogicalPlan::Scan {
            schema: table.schema.clone(),
            table: table.name.clone(),
            alias: stmt.alias.as_ref().map(|a| a.value.clone()),
            output: cols.clone(),
            projected_columns: None,
            filter: None,
            index_choice: None,
            pruned_partitions: Vec::new(),
            total_partitions: table.partitions.len(),
            estimated_rows: table.row_count,
            cost: 0.0,
        };

        let mut scope = Scope::default();
        scope.push_relation(qualifier, cols);
        self.scopes.push(scope);
        let result = (|| {
            let mut assignments = Vec::with_capacity(stmt.assignments.len());
            for a in &stmt.assignments {
                if table.column(&a.column.value).is_none() {
                    return Err(DbError::undefined_column(format!(
                        "column `{}` of relation `{table_name}` does not exist",
                        a.column.value
                    )));
                }
                assignments.push(BoundAssignment {
                    column: a.column.value.clone(),
                    value: self.bind_expr(&a.value)?,
                });
            }
            let filter = stmt
                .selection
                .as_ref()
                .map(|e| self.bind_expr(e))
                .transpose()?;
            let returning = self.bind_returning(table, &stmt.returning)?;
            Ok(LogicalPlan::Update {
                table: table.name.clone(),
                input: Box::new(scan),
                assignments,
                filter,
                returning,
            })
        })();
        self.scopes.pop();
        result
    }

    fn bind_delete(&mut self, stmt: &DeleteStmt) -> Result<LogicalPlan> {
        let (schema_opt, table_name) = split_object_name(&stmt.table);
        let table = self
            .catalog
            .get_table(schema_opt.as_deref(), &table_name)
            .ok_or_else(|| {
                DbError::undefined_table(format!("relation `{table_name}` does not exist"))
            })?;

        let qualifier = stmt
            .alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| table.name.clone());
        let cols: Vec<OutputColumn> = table
            .columns
            .iter()
            .map(|c| {
                OutputColumn::new(
                    Some(qualifier.clone()),
                    c.name.clone(),
                    c.data_type.clone(),
                    c.nullable,
                )
            })
            .collect();

        let scan = LogicalPlan::Scan {
            schema: table.schema.clone(),
            table: table.name.clone(),
            alias: stmt.alias.as_ref().map(|a| a.value.clone()),
            output: cols.clone(),
            projected_columns: None,
            filter: None,
            index_choice: None,
            pruned_partitions: Vec::new(),
            total_partitions: table.partitions.len(),
            estimated_rows: table.row_count,
            cost: 0.0,
        };

        let mut scope = Scope::default();
        scope.push_relation(qualifier, cols);
        self.scopes.push(scope);
        let result = (|| {
            let filter = stmt
                .selection
                .as_ref()
                .map(|e| self.bind_expr(e))
                .transpose()?;
            let returning = self.bind_returning(table, &stmt.returning)?;
            Ok(LogicalPlan::Delete {
                table: table.name.clone(),
                input: Box::new(scan),
                filter,
                returning,
            })
        })();
        self.scopes.pop();
        result
    }

    fn bind_returning(
        &mut self,
        table: &crate::catalog::TableMeta,
        items: &[SelectItem],
    ) -> Result<Vec<OutputColumn>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut scope = Scope::default();
        let cols: Vec<OutputColumn> = table
            .columns
            .iter()
            .map(|c| {
                OutputColumn::new(
                    Some(table.name.clone()),
                    c.name.clone(),
                    c.data_type.clone(),
                    c.nullable,
                )
            })
            .collect();
        scope.push_relation(table.name.clone(), cols);
        self.scopes.push(scope);

        let result = (|| {
            let mut out = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                match item {
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => {
                        for c in &table.columns {
                            out.push(OutputColumn::new(
                                Some(table.name.clone()),
                                c.name.clone(),
                                c.data_type.clone(),
                                c.nullable,
                            ));
                        }
                    }
                    SelectItem::Expr { expr, alias, .. } => {
                        let bound = self.bind_expr(expr)?;
                        let name = alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .unwrap_or_else(|| default_expr_name(&bound, idx));
                        out.push(OutputColumn::new(
                            Option::<String>::None,
                            name,
                            bound.data_type(),
                            true,
                        ));
                    }
                }
            }
            Ok(out)
        })();
        self.scopes.pop();
        result
    }

    fn resolve_identifier(&self, name: &str, span: Span) -> Result<BoundExpr> {
        for scope in self.scopes.iter().rev() {
            if let Some(col) = scope.resolve_unqualified(name)? {
                return Ok(BoundExpr::Column {
                    col: ColumnRef::new(col.relation, col.name),
                    data_type: col.data_type,
                    span,
                });
            }
        }
        Err(DbError::undefined_column(format!(
            "column `{name}` does not exist"
        )))
    }

    fn resolve_compound_identifier(&self, name: &ObjectName) -> Result<BoundExpr> {
        let len = name.parts.len();
        if len < 2 {
            return self.resolve_identifier(&name.parts[0].value, name.span);
        }
        let col_name = &name.parts[len - 1].value;
        let qualifier = &name.parts[len - 2].value;

        for scope in self.scopes.iter().rev() {
            if let Some(col) = scope.resolve_qualified(qualifier, col_name)? {
                return Ok(BoundExpr::Column {
                    col: ColumnRef::new(col.relation, col.name),
                    data_type: col.data_type,
                    span: name.span,
                });
            }
        }
        Err(DbError::undefined_column(format!(
            "column `{qualifier}.{col_name}` does not exist"
        )))
    }
}

fn split_object_name(name: &ObjectName) -> (Option<String>, String) {
    match name.parts.len() {
        0 => (None, String::new()),
        1 => (None, name.parts[0].value.clone()),
        n => (
            Some(name.parts[n - 2].value.clone()),
            name.parts[n - 1].value.clone(),
        ),
    }
}

fn apply_table_alias(
    mut cols: Vec<OutputColumn>,
    alias: Option<&TableAlias>,
    qualifier: &str,
) -> Vec<OutputColumn> {
    if let Some(alias) = alias
        && !alias.columns.is_empty()
    {
        for (col, renamed) in cols.iter_mut().zip(&alias.columns) {
            col.name = renamed.value.clone();
        }
    }
    for col in &mut cols {
        col.relation = Some(qualifier.to_string());
    }
    cols
}

fn infer_literal_type(value: &LiteralValue) -> ColumnType {
    match value {
        LiteralValue::Int(s) => {
            if s.replace('_', "").parse::<i32>().is_ok() {
                ColumnType::Int
            } else {
                ColumnType::BigInt
            }
        }
        LiteralValue::Float(_) => ColumnType::Float,
        LiteralValue::String(_) => ColumnType::Text,
        LiteralValue::Bool(_) => ColumnType::Boolean,
        LiteralValue::Null => ColumnType::Null,
        LiteralValue::Hex(_) | LiteralValue::Bit(_) => ColumnType::Bytes,
    }
}

fn infer_binary_type(
    op: BinaryOp,
    left: &ColumnType,
    right: &ColumnType,
    _span: Span,
) -> Result<ColumnType> {
    match op {
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq
        | BinaryOp::Contains
        | BinaryOp::ContainedBy => Ok(ColumnType::Boolean),
        BinaryOp::And | BinaryOp::Or => Ok(ColumnType::Boolean),
        BinaryOp::Concat => Ok(ColumnType::Text),
        BinaryOp::Arrow => Ok(ColumnType::Json),
        BinaryOp::LongArrow => Ok(ColumnType::Text),
        BinaryOp::DistanceL2 | BinaryOp::DistanceCosine | BinaryOp::DistanceInnerProduct => {
            Ok(ColumnType::Float)
        }
        BinaryOp::Plus
        | BinaryOp::Minus
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Modulo
        | BinaryOp::Power
        | BinaryOp::BitAnd
        | BinaryOp::BitOr
        | BinaryOp::BitXor => {
            if let Some(common) = left.common_type(right) {
                Ok(common)
            } else {
                Err(DbError::invalid_input(format!(
                    "operator `{op:?}` cannot be applied to types `{left}` and `{right}`"
                )))
            }
        }
    }
}

fn eval_non_negative_usize(expr: &Expr, clause: &str) -> Result<usize> {
    match expr {
        Expr::Literal {
            value: LiteralValue::Int(s),
            ..
        } => s.replace('_', "").parse::<usize>().map_err(|_| {
            DbError::invalid_input(format!("{clause} must be a non-negative integer"))
        }),
        _ => Err(DbError::invalid_input(format!(
            "{clause} must be a constant non-negative integer literal"
        ))),
    }
}

fn default_expr_name(expr: &BoundExpr, idx: usize) -> String {
    match expr {
        BoundExpr::Column { col, .. } => col.name.clone(),
        BoundExpr::Function { name, .. } => name.to_ascii_lowercase(),
        _ => format!("?column{}?", idx + 1),
    }
}
