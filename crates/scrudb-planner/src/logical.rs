//! Logical plan intermediate representation (IR) and bound typed expressions.

use std::fmt;

use scrudb_sql::Span;
use scrudb_sql::ast::{BinaryOp, LiteralValue, UnaryOp};

use crate::catalog::{ColumnType, IndexKind};

/// Reference to a bound column with optional relation qualifier and ordinal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ColumnRef {
    /// Optional relation alias or table name qualifier.
    pub relation: Option<String>,
    /// Column name.
    pub name: String,
    /// Optional positional ordinal in the source relation.
    pub ordinal: Option<usize>,
}

impl ColumnRef {
    /// Creates a new [`ColumnRef`].
    pub fn new(relation: Option<impl Into<String>>, name: impl Into<String>) -> Self {
        Self {
            relation: relation.map(Into::into),
            name: name.into(),
            ordinal: None,
        }
    }

    /// Sets the positional ordinal.
    pub fn with_ordinal(mut self, ordinal: usize) -> Self {
        self.ordinal = Some(ordinal);
        self
    }

    /// Formats the column as `relation.name` or `name`.
    pub fn display_name(&self) -> String {
        match &self.relation {
            Some(rel) => format!("{rel}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

impl fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_name())
    }
}

/// Output column metadata produced by a [`LogicalPlan`] node.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OutputColumn {
    /// Optional source relation alias or table name.
    pub relation: Option<String>,
    /// Exposed column name.
    pub name: String,
    /// Resolved column data type.
    pub data_type: ColumnType,
    /// Whether values in this column may be `NULL`.
    pub nullable: bool,
}

impl OutputColumn {
    /// Creates a new [`OutputColumn`].
    pub fn new(
        relation: Option<impl Into<String>>,
        name: impl Into<String>,
        data_type: ColumnType,
        nullable: bool,
    ) -> Self {
        Self {
            relation: relation.map(Into::into),
            name: name.into(),
            data_type,
            nullable,
        }
    }
}

/// Physical index access decision attached to a [`LogicalPlan::Scan`].
#[derive(Clone, Debug, PartialEq)]
pub struct IndexChoice {
    /// Selected index name.
    pub index_name: String,
    /// Index access method.
    pub kind: IndexKind,
    /// `true` when all required columns are covered by the index (index-only scan).
    pub covering: bool,
    /// Ordered key columns of the index.
    pub key_columns: Vec<String>,
    /// Predicate pushed down to the index probe/range scan.
    pub index_predicate: Option<BoundExpr>,
    /// Remaining predicate evaluated after fetching tuples.
    pub residual_filter: Option<BoundExpr>,
}

/// A resolved, type-annotated SQL expression with source span.
#[derive(Clone, Debug, PartialEq)]
pub enum BoundExpr {
    /// Scalar literal value.
    Literal {
        /// Literal value.
        value: LiteralValue,
        /// Inferred type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Resolved column reference.
    Column {
        /// Column reference.
        col: ColumnRef,
        /// Column data type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Positional parameter placeholder (`$1`, `?`).
    Placeholder {
        /// 1-based parameter index.
        index: usize,
        /// Raw placeholder token.
        raw: String,
        /// Inferred or unknown type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Binary operator expression.
    Binary {
        /// Left operand.
        left: Box<BoundExpr>,
        /// Operator.
        op: BinaryOp,
        /// Right operand.
        right: Box<BoundExpr>,
        /// Result type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Unary prefix operator expression.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        expr: Box<BoundExpr>,
        /// Result type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Function call (scalar or aggregate).
    Function {
        /// Uppercase function name.
        name: String,
        /// Whether `DISTINCT` was specified.
        distinct: bool,
        /// Bound argument expressions.
        args: Vec<BoundExpr>,
        /// Optional `FILTER (WHERE ...)` predicate.
        filter: Option<Box<BoundExpr>>,
        /// Whether this function is an aggregate.
        is_aggregate: bool,
        /// Resolved return type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Optional simple `CASE` operand.
        operand: Option<Box<BoundExpr>>,
        /// `(condition, result)` branches.
        when_then: Vec<(BoundExpr, BoundExpr)>,
        /// Optional `ELSE` result.
        else_expr: Option<Box<BoundExpr>>,
        /// Common result type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Explicit `CAST(expr AS type)`.
    Cast {
        /// Inner expression.
        expr: Box<BoundExpr>,
        /// Target type.
        target_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// `true` for `IS NOT NULL`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr IS [NOT] TRUE|FALSE`.
    IsBool {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// Expected boolean value.
        value: bool,
        /// `true` for `IS NOT`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] IN (e1, e2, ...)`.
    InList {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// Candidate expressions.
        list: Vec<BoundExpr>,
        /// `true` for `NOT IN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// Lower bound.
        low: Box<BoundExpr>,
        /// Upper bound.
        high: Box<BoundExpr>,
        /// `true` for `NOT BETWEEN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] (LIKE | ILIKE) pattern [ESCAPE escape]`.
    Like {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// Pattern expression.
        pattern: Box<BoundExpr>,
        /// `true` for `ILIKE`.
        case_insensitive: bool,
        /// `true` for `NOT LIKE` / `NOT ILIKE`.
        negated: bool,
        /// Optional escape expression.
        escape: Option<Box<BoundExpr>>,
        /// Source byte span.
        span: Span,
    },
    /// `[NOT] EXISTS (subquery)`.
    Exists {
        /// Bound inner query plan.
        subquery: Box<LogicalPlan>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] IN (subquery)`.
    InSubquery {
        /// Tested expression.
        expr: Box<BoundExpr>,
        /// Bound inner query plan.
        subquery: Box<LogicalPlan>,
        /// `true` for `NOT IN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// Scalar subquery `(SELECT ...)`.
    ScalarSubquery {
        /// Bound inner query plan.
        subquery: Box<LogicalPlan>,
        /// Inferred scalar result type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Array literal `ARRAY[e1, e2, ...]`.
    Array {
        /// Element expressions.
        elements: Vec<BoundExpr>,
        /// Array result type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Window expression `fn(...) OVER (PARTITION BY ... ORDER BY ...)`.
    Window {
        /// Underlying function call.
        function: Box<BoundExpr>,
        /// `PARTITION BY` keys.
        partition_by: Vec<BoundExpr>,
        /// `ORDER BY` keys.
        order_by: Vec<BoundSortKey>,
        /// Return type.
        data_type: ColumnType,
        /// Source byte span.
        span: Span,
    },
    /// Wildcard argument used inside `COUNT(*)`.
    Wildcard {
        /// Optional relation qualifier.
        qualifier: Option<String>,
        /// Source byte span.
        span: Span,
    },
}

impl BoundExpr {
    /// Returns the inferred [`ColumnType`] of this expression.
    pub fn data_type(&self) -> ColumnType {
        match self {
            Self::Literal { data_type, .. }
            | Self::Column { data_type, .. }
            | Self::Placeholder { data_type, .. }
            | Self::Binary { data_type, .. }
            | Self::Unary { data_type, .. }
            | Self::Function { data_type, .. }
            | Self::Case { data_type, .. }
            | Self::ScalarSubquery { data_type, .. }
            | Self::Array { data_type, .. }
            | Self::Window { data_type, .. } => data_type.clone(),
            Self::Cast { target_type, .. } => target_type.clone(),
            Self::IsNull { .. }
            | Self::IsBool { .. }
            | Self::InList { .. }
            | Self::Between { .. }
            | Self::Like { .. }
            | Self::Exists { .. }
            | Self::InSubquery { .. } => ColumnType::Boolean,
            Self::Wildcard { .. } => ColumnType::Unknown,
        }
    }

    /// Returns the source byte span of this expression.
    pub fn span(&self) -> Span {
        match self {
            Self::Literal { span, .. }
            | Self::Column { span, .. }
            | Self::Placeholder { span, .. }
            | Self::Binary { span, .. }
            | Self::Unary { span, .. }
            | Self::Function { span, .. }
            | Self::Case { span, .. }
            | Self::Cast { span, .. }
            | Self::IsNull { span, .. }
            | Self::IsBool { span, .. }
            | Self::InList { span, .. }
            | Self::Between { span, .. }
            | Self::Like { span, .. }
            | Self::Exists { span, .. }
            | Self::InSubquery { span, .. }
            | Self::ScalarSubquery { span, .. }
            | Self::Array { span, .. }
            | Self::Window { span, .. }
            | Self::Wildcard { span, .. } => *span,
        }
    }

    /// Returns `true` if this expression is a literal constant.
    pub fn is_literal(&self) -> bool {
        matches!(self, Self::Literal { .. })
    }

    /// Returns `true` if this expression contains an aggregate function call.
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Self::Function {
                is_aggregate,
                args,
                filter,
                ..
            } => {
                *is_aggregate
                    || args.iter().any(Self::contains_aggregate)
                    || filter.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::Binary { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Self::Unary { expr, .. }
            | Self::Cast { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. } => expr.contains_aggregate(),
            Self::Case {
                operand,
                when_then,
                else_expr,
                ..
            } => {
                operand.as_deref().is_some_and(Self::contains_aggregate)
                    || when_then
                        .iter()
                        .any(|(w, t)| w.contains_aggregate() || t.contains_aggregate())
                    || else_expr.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::InList { expr, list, .. } => {
                expr.contains_aggregate() || list.iter().any(Self::contains_aggregate)
            }
            Self::Between {
                expr, low, high, ..
            } => expr.contains_aggregate() || low.contains_aggregate() || high.contains_aggregate(),
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.contains_aggregate()
                    || pattern.contains_aggregate()
                    || escape.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::Array { elements, .. } => elements.iter().any(Self::contains_aggregate),
            _ => false,
        }
    }

    /// Collects all column references appearing in this expression (excluding subqueries).
    pub fn referenced_columns(&self) -> Vec<ColumnRef> {
        let mut out = Vec::new();
        self.collect_columns(&mut out);
        out
    }

    fn collect_columns(&self, out: &mut Vec<ColumnRef>) {
        match self {
            Self::Column { col, .. } => out.push(col.clone()),
            Self::Binary { left, right, .. } => {
                left.collect_columns(out);
                right.collect_columns(out);
            }
            Self::Unary { expr, .. }
            | Self::Cast { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. } => expr.collect_columns(out),
            Self::Function { args, filter, .. } => {
                for a in args {
                    a.collect_columns(out);
                }
                if let Some(f) = filter {
                    f.collect_columns(out);
                }
            }
            Self::Case {
                operand,
                when_then,
                else_expr,
                ..
            } => {
                if let Some(op) = operand {
                    op.collect_columns(out);
                }
                for (w, t) in when_then {
                    w.collect_columns(out);
                    t.collect_columns(out);
                }
                if let Some(e) = else_expr {
                    e.collect_columns(out);
                }
            }
            Self::InList { expr, list, .. } => {
                expr.collect_columns(out);
                for item in list {
                    item.collect_columns(out);
                }
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_columns(out);
                low.collect_columns(out);
                high.collect_columns(out);
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_columns(out);
                pattern.collect_columns(out);
                if let Some(esc) = escape {
                    esc.collect_columns(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_columns(out),
            Self::Array { elements, .. } => {
                for el in elements {
                    el.collect_columns(out);
                }
            }
            Self::Window {
                function,
                partition_by,
                order_by,
                ..
            } => {
                function.collect_columns(out);
                for p in partition_by {
                    p.collect_columns(out);
                }
                for o in order_by {
                    o.expr.collect_columns(out);
                }
            }
            Self::Literal { .. }
            | Self::Placeholder { .. }
            | Self::Exists { .. }
            | Self::ScalarSubquery { .. }
            | Self::Wildcard { .. } => {}
        }
    }

    /// Renders the expression into a concise SQL-like string for `EXPLAIN`.
    pub fn to_sql_like(&self) -> String {
        match self {
            Self::Literal { value, .. } => match value {
                LiteralValue::Int(s) | LiteralValue::Float(s) | LiteralValue::Hex(s) => s.clone(),
                LiteralValue::Bit(s) => format!("B'{s}'"),
                LiteralValue::String(s) => format!("'{s}'"),
                LiteralValue::Bool(b) => b.to_string(),
                LiteralValue::Null => "NULL".to_string(),
            },
            Self::Column { col, .. } => col.display_name(),
            Self::Placeholder { raw, .. } => raw.clone(),
            Self::Binary {
                left, op, right, ..
            } => {
                let op_str = match op {
                    BinaryOp::Plus => "+",
                    BinaryOp::Minus => "-",
                    BinaryOp::Multiply => "*",
                    BinaryOp::Divide => "/",
                    BinaryOp::Modulo => "%",
                    BinaryOp::Power => "^",
                    BinaryOp::Eq => "=",
                    BinaryOp::NotEq => "<>",
                    BinaryOp::Lt => "<",
                    BinaryOp::LtEq => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::GtEq => ">=",
                    BinaryOp::And => "AND",
                    BinaryOp::Or => "OR",
                    BinaryOp::Concat => "||",
                    BinaryOp::Arrow => "->",
                    BinaryOp::LongArrow => "->>",
                    BinaryOp::Contains => "@>",
                    BinaryOp::ContainedBy => "<@",
                    BinaryOp::DistanceL2 => "<->",
                    BinaryOp::DistanceCosine => "<=>",
                    BinaryOp::DistanceInnerProduct => "<#>",
                    BinaryOp::BitAnd => "&",
                    BinaryOp::BitOr => "|",
                    BinaryOp::BitXor => "#",
                };
                format!("({} {op_str} {})", left.to_sql_like(), right.to_sql_like())
            }
            Self::Unary { op, expr, .. } => {
                let op_str = match op {
                    UnaryOp::Plus => "+",
                    UnaryOp::Minus => "-",
                    UnaryOp::Not => "NOT ",
                    UnaryOp::BitNot => "~",
                };
                format!("{op_str}{}", expr.to_sql_like())
            }
            Self::Function {
                name,
                distinct,
                args,
                ..
            } => {
                let distinct_kw = if *distinct { "DISTINCT " } else { "" };
                let rendered_args: Vec<String> = args.iter().map(Self::to_sql_like).collect();
                format!("{name}({distinct_kw}{})", rendered_args.join(", "))
            }
            Self::Case {
                operand,
                when_then,
                else_expr,
                ..
            } => {
                let mut s = String::from("CASE");
                if let Some(op) = operand {
                    s.push(' ');
                    s.push_str(&op.to_sql_like());
                }
                for (w, t) in when_then {
                    s.push_str(&format!(
                        " WHEN {} THEN {}",
                        w.to_sql_like(),
                        t.to_sql_like()
                    ));
                }
                if let Some(e) = else_expr {
                    s.push_str(&format!(" ELSE {}", e.to_sql_like()));
                }
                s.push_str(" END");
                s
            }
            Self::Cast {
                expr, target_type, ..
            } => format!("CAST({} AS {target_type})", expr.to_sql_like()),
            Self::IsNull { expr, negated, .. } => {
                if *negated {
                    format!("{} IS NOT NULL", expr.to_sql_like())
                } else {
                    format!("{} IS NULL", expr.to_sql_like())
                }
            }
            Self::IsBool {
                expr,
                value,
                negated,
                ..
            } => {
                let not = if *negated { "NOT " } else { "" };
                format!("{} IS {not}{value}", expr.to_sql_like())
            }
            Self::InList {
                expr,
                list,
                negated,
                ..
            } => {
                let not = if *negated { "NOT " } else { "" };
                let vals: Vec<String> = list.iter().map(Self::to_sql_like).collect();
                format!("{} {not}IN ({})", expr.to_sql_like(), vals.join(", "))
            }
            Self::Between {
                expr,
                low,
                high,
                negated,
                ..
            } => {
                let not = if *negated { "NOT " } else { "" };
                format!(
                    "{} {not}BETWEEN {} AND {}",
                    expr.to_sql_like(),
                    low.to_sql_like(),
                    high.to_sql_like()
                )
            }
            Self::Like {
                expr,
                pattern,
                case_insensitive,
                negated,
                ..
            } => {
                let not = if *negated { "NOT " } else { "" };
                let kw = if *case_insensitive { "ILIKE" } else { "LIKE" };
                format!("{} {not}{kw} {}", expr.to_sql_like(), pattern.to_sql_like())
            }
            Self::Exists { negated, .. } => {
                if *negated {
                    "NOT EXISTS (<subquery>)".to_string()
                } else {
                    "EXISTS (<subquery>)".to_string()
                }
            }
            Self::InSubquery { expr, negated, .. } => {
                let not = if *negated { "NOT " } else { "" };
                format!("{} {not}IN (<subquery>)", expr.to_sql_like())
            }
            Self::ScalarSubquery { .. } => "(<subquery>)".to_string(),
            Self::Array { elements, .. } => {
                let vals: Vec<String> = elements.iter().map(Self::to_sql_like).collect();
                format!("ARRAY[{}]", vals.join(", "))
            }
            Self::Window {
                function,
                partition_by,
                order_by,
                ..
            } => {
                let mut parts = Vec::new();
                if !partition_by.is_empty() {
                    let p: Vec<String> = partition_by.iter().map(Self::to_sql_like).collect();
                    parts.push(format!("PARTITION BY {}", p.join(", ")));
                }
                if !order_by.is_empty() {
                    let o: Vec<String> = order_by
                        .iter()
                        .map(|k| {
                            format!(
                                "{} {}",
                                k.expr.to_sql_like(),
                                if k.asc { "ASC" } else { "DESC" }
                            )
                        })
                        .collect();
                    parts.push(format!("ORDER BY {}", o.join(", ")));
                }
                format!("{} OVER ({})", function.to_sql_like(), parts.join(" "))
            }
            Self::Wildcard { qualifier, .. } => match qualifier {
                Some(q) => format!("{q}.*"),
                None => "*".to_string(),
            },
        }
    }
}

/// Bound `ORDER BY` key.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundSortKey {
    /// Sort expression.
    pub expr: BoundExpr,
    /// `true` for `ASC`, `false` for `DESC`.
    pub asc: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub nulls_first: bool,
}

/// Logical join types including decorrelated semi/anti joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundJoinType {
    /// `INNER JOIN`
    Inner,
    /// `LEFT OUTER JOIN`
    Left,
    /// `RIGHT OUTER JOIN`
    Right,
    /// `FULL OUTER JOIN`
    Full,
    /// `CROSS JOIN`
    Cross,
    /// Decorrelated `EXISTS` semi-join.
    Semi,
    /// Decorrelated `NOT EXISTS` anti-join.
    Anti,
}

impl BoundJoinType {
    /// Returns a human-readable label for EXPLAIN output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inner => "INNER",
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
            Self::Full => "FULL",
            Self::Cross => "CROSS",
            Self::Semi => "SEMI",
            Self::Anti => "ANTI",
        }
    }
}

impl fmt::Display for BoundJoinType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Logical set operation kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundSetOp {
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

impl BoundSetOp {
    /// Returns a human-readable label for EXPLAIN output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Union => "UNION",
            Self::Intersect => "INTERSECT",
            Self::Except => "EXCEPT",
        }
    }
}

/// Bound `SET col = expr` assignment in `UPDATE`.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundAssignment {
    /// Target column name.
    pub column: String,
    /// Bound replacement expression.
    pub value: BoundExpr,
}

/// Logical (and cost-annotated) query execution plan node.
#[derive(Clone, Debug, PartialEq)]
pub enum LogicalPlan {
    /// Base table scan (sequential, index, or covering index-only scan).
    Scan {
        /// Schema name.
        schema: String,
        /// Table name.
        table: String,
        /// Optional alias used in the query.
        alias: Option<String>,
        /// Full table output schema.
        output: Vec<OutputColumn>,
        /// Optional pruned list of required column names (column pushdown).
        projected_columns: Option<Vec<String>>,
        /// Optional pushed-down filter predicate.
        filter: Option<BoundExpr>,
        /// Selected index access path, if cheaper than sequential scan.
        index_choice: Option<Box<IndexChoice>>,
        /// Names of partitions / BRIN chunks pruned by the optimizer.
        pruned_partitions: Vec<String>,
        /// Total number of partitions / BRIN chunks on the table.
        total_partitions: usize,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Row filter (`WHERE` / `HAVING`).
    Filter {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// Boolean filter predicate.
        predicate: BoundExpr,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Projection (`SELECT exprs`) with optional `DISTINCT`.
    Project {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// `(expression, output_column)` pairs.
        exprs: Vec<(BoundExpr, OutputColumn)>,
        /// Whether `DISTINCT` deduplication is applied.
        distinct: bool,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Binary join between two plans.
    Join {
        /// Left input.
        left: Box<LogicalPlan>,
        /// Right input.
        right: Box<LogicalPlan>,
        /// Join kind.
        join_type: BoundJoinType,
        /// Optional join condition.
        on: Option<BoundExpr>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Grouping and aggregation.
    Aggregate {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// `GROUP BY` expressions.
        group_by: Vec<BoundExpr>,
        /// Aggregate output expressions.
        aggregates: Vec<(BoundExpr, OutputColumn)>,
        /// Combined output schema (`group_by` + `aggregates`).
        output: Vec<OutputColumn>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Sorting (`ORDER BY`), optionally fused with a `LIMIT` for Top-N execution.
    Sort {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// Sort keys in priority order.
        order_by: Vec<BoundSortKey>,
        /// Optional Top-N fetch limit pushed into the sort operator.
        limit: Option<usize>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Row limiting and offset slicing.
    Limit {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// Maximum number of rows to emit.
        limit: Option<usize>,
        /// Number of leading rows to skip.
        offset: usize,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Window function evaluation.
    Window {
        /// Child plan.
        input: Box<LogicalPlan>,
        /// Window expressions to append.
        window_exprs: Vec<(BoundExpr, OutputColumn)>,
        /// Output schema after appending window columns.
        output: Vec<OutputColumn>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Set operation (`UNION`, `INTERSECT`, `EXCEPT`).
    SetOp {
        /// Set operator.
        op: BoundSetOp,
        /// Whether `ALL` semantics apply.
        all: bool,
        /// Left input.
        left: Box<LogicalPlan>,
        /// Right input.
        right: Box<LogicalPlan>,
        /// Output schema.
        output: Vec<OutputColumn>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Inline `VALUES (...), (...)` relation.
    Values {
        /// Row expressions.
        rows: Vec<Vec<BoundExpr>>,
        /// Output schema.
        output: Vec<OutputColumn>,
        /// Estimated output cardinality.
        estimated_rows: f64,
        /// Estimated cumulative execution cost.
        cost: f64,
    },
    /// Empty relation produced by constant-false folding or complete partition pruning.
    Empty {
        /// Preserved output schema.
        output: Vec<OutputColumn>,
        /// Optional diagnostic reason displayed in `EXPLAIN`.
        reason: Option<String>,
    },
    /// `INSERT` DML plan.
    Insert {
        /// Target table name.
        table: String,
        /// Target column list.
        columns: Vec<String>,
        /// Source row plan.
        input: Box<LogicalPlan>,
        /// Optional `RETURNING` output schema.
        returning: Vec<OutputColumn>,
    },
    /// `UPDATE` DML plan.
    Update {
        /// Target table name.
        table: String,
        /// Source row plan.
        input: Box<LogicalPlan>,
        /// Column assignments.
        assignments: Vec<BoundAssignment>,
        /// Optional `WHERE` predicate.
        filter: Option<BoundExpr>,
        /// Optional `RETURNING` output schema.
        returning: Vec<OutputColumn>,
    },
    /// `DELETE` DML plan.
    Delete {
        /// Target table name.
        table: String,
        /// Source row plan.
        input: Box<LogicalPlan>,
        /// Optional `WHERE` predicate.
        filter: Option<BoundExpr>,
        /// Optional `RETURNING` output schema.
        returning: Vec<OutputColumn>,
    },
    /// `EXPLAIN` wrapper around an inner plan.
    Explain {
        /// Inner plan to explain.
        plan: Box<LogicalPlan>,
        /// Whether `ANALYZE` was requested.
        analyze: bool,
        /// Optional requested format string.
        format: Option<String>,
    },
}

impl LogicalPlan {
    /// Returns the output schema produced by this plan node.
    pub fn output_schema(&self) -> Vec<OutputColumn> {
        match self {
            Self::Scan { output, .. }
            | Self::Aggregate { output, .. }
            | Self::Window { output, .. }
            | Self::SetOp { output, .. }
            | Self::Values { output, .. }
            | Self::Empty { output, .. } => output.clone(),
            Self::Filter { input, .. } | Self::Sort { input, .. } | Self::Limit { input, .. } => {
                input.output_schema()
            }
            Self::Project { exprs, .. } => exprs.iter().map(|(_, col)| col.clone()).collect(),
            Self::Join {
                left,
                right,
                join_type,
                ..
            } => match join_type {
                BoundJoinType::Semi | BoundJoinType::Anti => left.output_schema(),
                _ => {
                    let mut out = left.output_schema();
                    out.extend(right.output_schema());
                    out
                }
            },
            Self::Insert { returning, .. }
            | Self::Update { returning, .. }
            | Self::Delete { returning, .. } => returning.clone(),
            Self::Explain { .. } => vec![OutputColumn::new(
                Option::<String>::None,
                "QUERY PLAN",
                ColumnType::Text,
                false,
            )],
        }
    }

    /// Returns the estimated output row count of this node.
    pub fn estimated_rows(&self) -> f64 {
        match self {
            Self::Scan { estimated_rows, .. }
            | Self::Filter { estimated_rows, .. }
            | Self::Project { estimated_rows, .. }
            | Self::Join { estimated_rows, .. }
            | Self::Aggregate { estimated_rows, .. }
            | Self::Sort { estimated_rows, .. }
            | Self::Limit { estimated_rows, .. }
            | Self::Window { estimated_rows, .. }
            | Self::SetOp { estimated_rows, .. }
            | Self::Values { estimated_rows, .. } => *estimated_rows,
            Self::Empty { .. } => 0.0,
            Self::Insert { input, .. }
            | Self::Update { input, .. }
            | Self::Delete { input, .. } => input.estimated_rows(),
            Self::Explain { .. } => 1.0,
        }
    }

    /// Returns the estimated cumulative execution cost of this node.
    pub fn cost(&self) -> f64 {
        match self {
            Self::Scan { cost, .. }
            | Self::Filter { cost, .. }
            | Self::Project { cost, .. }
            | Self::Join { cost, .. }
            | Self::Aggregate { cost, .. }
            | Self::Sort { cost, .. }
            | Self::Limit { cost, .. }
            | Self::Window { cost, .. }
            | Self::SetOp { cost, .. }
            | Self::Values { cost, .. } => *cost,
            Self::Empty { .. } => 0.0,
            Self::Insert { input, .. }
            | Self::Update { input, .. }
            | Self::Delete { input, .. } => input.cost(),
            Self::Explain { plan, .. } => plan.cost(),
        }
    }

    /// Returns references to direct child plan nodes.
    pub fn children(&self) -> Vec<&LogicalPlan> {
        match self {
            Self::Scan { .. } | Self::Values { .. } | Self::Empty { .. } => Vec::new(),
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. }
            | Self::Window { input, .. }
            | Self::Insert { input, .. }
            | Self::Update { input, .. }
            | Self::Delete { input, .. } => vec![input],
            Self::Join { left, right, .. } | Self::SetOp { left, right, .. } => {
                vec![left, right]
            }
            Self::Explain { plan, .. } => vec![plan],
        }
    }
}
