//! Vectorized expression evaluator over [`DataChunk`] batches.
//!
//! Supports arithmetic, comparisons, SQL three-valued boolean logic (`TRUE`, `FALSE`, `NULL`),
//! string operations (`LIKE`/`ILIKE`, `||`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTRING`),
//! `IS NULL`, `IS TRUE`/`FALSE`, `CASE`, `CAST`, `IN`, `BETWEEN`, `COALESCE`, `NULLIF`, and
//! vector distance helpers (L2, cosine, dot product).

use scrudb_common::{DbError, Result, SqlState};
use scrudb_planner::{BoundExpr, ColumnRef, ColumnType, OutputColumn};
use scrudb_sql::ast::{BinaryOp, LiteralValue, UnaryOp};

use crate::batch::{ColumnVector, DataChunk, ScalarValue, SelectionVector};

/// Evaluates `expr` over every physical row in `chunk` without an explicit relation schema.
pub fn eval_expr(expr: &BoundExpr, chunk: &DataChunk) -> Result<ColumnVector> {
    eval_expr_with_schema(expr, chunk, &[])
}

/// Evaluates `expr` over every physical row in `chunk`, using `schema` to resolve qualified
/// column references (`alias.col`).
pub fn eval_expr_with_schema(
    expr: &BoundExpr,
    chunk: &DataChunk,
    schema: &[OutputColumn],
) -> Result<ColumnVector> {
    let row_count = chunk.num_rows();
    let mut out = Vec::with_capacity(row_count);
    for row_idx in 0..row_count {
        out.push(eval_expr_row(expr, chunk, schema, row_idx)?);
    }
    Ok(ColumnVector::from_scalars_typed(
        expr.to_sql_like(),
        &expr.data_type(),
        &out,
    ))
}

/// Evaluates a boolean predicate over `chunk` and returns a [`SelectionVector`] containing only
/// rows where the predicate evaluates to `TRUE` (`FALSE` and `NULL` are filtered out per 3VL).
pub fn eval_predicate(expr: &BoundExpr, chunk: &DataChunk) -> Result<SelectionVector> {
    eval_predicate_with_schema(expr, chunk, &[])
}

/// Evaluates a boolean predicate over `chunk` with an explicit relation `schema`, respecting any
/// pre-existing [`SelectionVector`] on `chunk`.
pub fn eval_predicate_with_schema(
    expr: &BoundExpr,
    chunk: &DataChunk,
    schema: &[OutputColumn],
) -> Result<SelectionVector> {
    let active_rows: Vec<usize> = match &chunk.selection {
        Some(sel) => sel.as_slice().to_vec(),
        None => (0..chunk.num_rows()).collect(),
    };
    let mut selected = Vec::new();
    for row_idx in active_rows {
        let val = eval_expr_row(expr, chunk, schema, row_idx)?;
        if matches!(val, ScalarValue::Bool(true)) {
            selected.push(row_idx);
        }
    }
    Ok(SelectionVector::new(selected))
}

/// Evaluates `expr` against a single row slice and schema.
pub fn eval_scalar(
    expr: &BoundExpr,
    schema: &[OutputColumn],
    row: &[ScalarValue],
) -> Result<ScalarValue> {
    let chunk = if schema.is_empty() {
        DataChunk::single_empty()
    } else {
        DataChunk::from_rows(schema, &[row.to_vec()])?
    };
    eval_expr_row(expr, &chunk, schema, 0)
}

/// Resolves a [`ColumnRef`] to a column index in `chunk` (and optional `schema`).
pub fn resolve_column_index(
    col: &ColumnRef,
    chunk: &DataChunk,
    schema: &[OutputColumn],
) -> Result<usize> {
    if !schema.is_empty() {
        if let Some(rel) = &col.relation
            && let Some(idx) = schema.iter().position(|c| {
                c.relation
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(rel))
                    && c.name.eq_ignore_ascii_case(&col.name)
            })
        {
            return Ok(idx);
        }
        if let Some(ord) = col.ordinal
            && let Some(sc) = schema.get(ord)
            && sc.name.eq_ignore_ascii_case(&col.name)
            && ord < chunk.num_columns()
        {
            return Ok(ord);
        }
        if let Some(idx) = schema
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&col.name))
        {
            return Ok(idx);
        }
    }

    if let Some(ord) = col.ordinal
        && let Some(c) = chunk.column(ord)
        && c.name.eq_ignore_ascii_case(&col.name)
    {
        return Ok(ord);
    }

    if let Some(idx) = chunk.column_index(&col.name) {
        return Ok(idx);
    }

    Err(DbError::undefined_column(format!(
        "column '{}' not found in execution chunk",
        col.display_name()
    )))
}

fn eval_expr_row(
    expr: &BoundExpr,
    chunk: &DataChunk,
    schema: &[OutputColumn],
    row_idx: usize,
) -> Result<ScalarValue> {
    match expr {
        BoundExpr::Literal { value, .. } => eval_literal(value),
        BoundExpr::Column { col, .. } => {
            let idx = resolve_column_index(col, chunk, schema)?;
            Ok(chunk
                .column(idx)
                .map_or(ScalarValue::Null, |c| c.get(row_idx)))
        }
        BoundExpr::Placeholder { raw, .. } => Err(DbError::not_supported(format!(
            "unbound parameter placeholder '{raw}'"
        ))),
        BoundExpr::Binary {
            left, op, right, ..
        } => {
            let l = eval_expr_row(left, chunk, schema, row_idx)?;
            let r = eval_expr_row(right, chunk, schema, row_idx)?;
            eval_binary(*op, l, r)
        }
        BoundExpr::Unary {
            op, expr: inner, ..
        } => {
            let val = eval_expr_row(inner, chunk, schema, row_idx)?;
            eval_unary(*op, val)
        }
        BoundExpr::IsNull {
            expr: inner,
            negated,
            ..
        } => {
            let is_null = eval_expr_row(inner, chunk, schema, row_idx)?.is_null();
            Ok(ScalarValue::Bool(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::IsBool {
            expr: inner,
            value,
            negated,
            ..
        } => {
            let val = eval_expr_row(inner, chunk, schema, row_idx)?;
            let matches = matches!(val, ScalarValue::Bool(b) if b == *value);
            Ok(ScalarValue::Bool(if *negated { !matches } else { matches }))
        }
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
            ..
        } => {
            let op_val = match operand {
                Some(op_e) => Some(eval_expr_row(op_e, chunk, schema, row_idx)?),
                None => None,
            };
            for (cond, res) in when_then {
                let cond_val = eval_expr_row(cond, chunk, schema, row_idx)?;
                let matched = match &op_val {
                    Some(lhs) => {
                        matches!(
                            eval_binary(BinaryOp::Eq, lhs.clone(), cond_val)?,
                            ScalarValue::Bool(true)
                        )
                    }
                    None => matches!(cond_val, ScalarValue::Bool(true)),
                };
                if matched {
                    return eval_expr_row(res, chunk, schema, row_idx);
                }
            }
            match else_expr {
                Some(e) => eval_expr_row(e, chunk, schema, row_idx),
                None => Ok(ScalarValue::Null),
            }
        }
        BoundExpr::Cast {
            expr: inner,
            target_type,
            ..
        } => {
            let val = eval_expr_row(inner, chunk, schema, row_idx)?;
            eval_cast(val, target_type)
        }
        BoundExpr::InList {
            expr: inner,
            list,
            negated,
            ..
        } => {
            let needle = eval_expr_row(inner, chunk, schema, row_idx)?;
            if needle.is_null() {
                return Ok(ScalarValue::Null);
            }
            let mut saw_null = false;
            let mut found = false;
            for item in list {
                let candidate = eval_expr_row(item, chunk, schema, row_idx)?;
                match eval_binary(BinaryOp::Eq, needle.clone(), candidate)? {
                    ScalarValue::Bool(true) => {
                        found = true;
                        break;
                    }
                    ScalarValue::Null => saw_null = true,
                    _ => {}
                }
            }
            let result = if found {
                ScalarValue::Bool(true)
            } else if saw_null {
                ScalarValue::Null
            } else {
                ScalarValue::Bool(false)
            };
            if *negated {
                eval_unary(UnaryOp::Not, result)
            } else {
                Ok(result)
            }
        }
        BoundExpr::Between {
            expr: inner,
            low,
            high,
            negated,
            ..
        } => {
            let val = eval_expr_row(inner, chunk, schema, row_idx)?;
            let lo = eval_expr_row(low, chunk, schema, row_idx)?;
            let hi = eval_expr_row(high, chunk, schema, row_idx)?;
            let ge = eval_binary(BinaryOp::GtEq, val.clone(), lo)?;
            let le = eval_binary(BinaryOp::LtEq, val, hi)?;
            let in_range = eval_binary(BinaryOp::And, ge, le)?;
            if *negated {
                eval_unary(UnaryOp::Not, in_range)
            } else {
                Ok(in_range)
            }
        }
        BoundExpr::Like {
            expr: inner,
            pattern,
            case_insensitive,
            negated,
            escape,
            ..
        } => {
            let val = eval_expr_row(inner, chunk, schema, row_idx)?;
            let pat = eval_expr_row(pattern, chunk, schema, row_idx)?;
            let esc = match escape {
                Some(e) => match eval_expr_row(e, chunk, schema, row_idx)? {
                    ScalarValue::Null => return Ok(ScalarValue::Null),
                    other => other.to_display_string().chars().next(),
                },
                None => None,
            };
            match (val, pat) {
                (ScalarValue::Null, _) | (_, ScalarValue::Null) => Ok(ScalarValue::Null),
                (v, p) => {
                    let matched = like_match(
                        &v.to_display_string(),
                        &p.to_display_string(),
                        *case_insensitive,
                        esc,
                    );
                    Ok(ScalarValue::Bool(if *negated { !matched } else { matched }))
                }
            }
        }
        BoundExpr::Function { name, args, .. } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_expr_row(a, chunk, schema, row_idx)?);
            }
            eval_scalar_function(name, &vals)
        }
        BoundExpr::Array { elements, .. } => {
            let mut parts = Vec::with_capacity(elements.len());
            for el in elements {
                parts.push(eval_expr_row(el, chunk, schema, row_idx)?.to_display_string());
            }
            Ok(ScalarValue::Text(format!("[{}]", parts.join(","))))
        }
        BoundExpr::Wildcard { .. } => Ok(ScalarValue::Int64(1)),
        BoundExpr::Exists { .. }
        | BoundExpr::InSubquery { .. }
        | BoundExpr::ScalarSubquery { .. }
        | BoundExpr::Window { .. } => Err(DbError::not_supported(
            "subquery/window expression must be evaluated by its dedicated operator",
        )),
    }
}

fn eval_literal(lit: &LiteralValue) -> Result<ScalarValue> {
    match lit {
        LiteralValue::Null => Ok(ScalarValue::Null),
        LiteralValue::Bool(b) => Ok(ScalarValue::Bool(*b)),
        LiteralValue::Int(s) => s
            .replace('_', "")
            .parse::<i64>()
            .map(ScalarValue::Int64)
            .map_err(|e| DbError::invalid_input(format!("invalid integer literal '{s}': {e}"))),
        LiteralValue::Float(s) => s
            .replace('_', "")
            .parse::<f64>()
            .map(ScalarValue::Float64)
            .map_err(|e| DbError::invalid_input(format!("invalid float literal '{s}': {e}"))),
        LiteralValue::String(s) | LiteralValue::Hex(s) | LiteralValue::Bit(s) => {
            Ok(ScalarValue::Text(s.clone()))
        }
    }
}

/// Evaluates a unary operator using SQL 3VL semantics.
pub fn eval_unary(op: UnaryOp, val: ScalarValue) -> Result<ScalarValue> {
    if val.is_null() {
        return Ok(ScalarValue::Null);
    }
    match op {
        UnaryOp::Plus => Ok(val),
        UnaryOp::Minus => match val {
            ScalarValue::Int64(i) => Ok(ScalarValue::Int64(i.wrapping_neg())),
            ScalarValue::Float64(f) => Ok(ScalarValue::Float64(-f)),
            _ => Err(DbError::invalid_input("unary '-' requires numeric operand")),
        },
        UnaryOp::Not => match val {
            ScalarValue::Bool(b) => Ok(ScalarValue::Bool(!b)),
            _ => Err(DbError::invalid_input("NOT requires boolean operand")),
        },
        UnaryOp::BitNot => match val {
            ScalarValue::Int64(i) => Ok(ScalarValue::Int64(!i)),
            _ => Err(DbError::invalid_input(
                "bitwise '~' requires integer operand",
            )),
        },
    }
}

/// Evaluates a binary operator using SQL three-valued logic for `AND`/`OR` and NULL propagation.
pub fn eval_binary(op: BinaryOp, left: ScalarValue, right: ScalarValue) -> Result<ScalarValue> {
    // Boolean 3VL short-circuit semantics for AND / OR.
    if op == BinaryOp::And {
        return Ok(match (left, right) {
            (ScalarValue::Bool(false), _) | (_, ScalarValue::Bool(false)) => {
                ScalarValue::Bool(false)
            }
            (ScalarValue::Bool(true), ScalarValue::Bool(true)) => ScalarValue::Bool(true),
            _ => ScalarValue::Null,
        });
    }
    if op == BinaryOp::Or {
        return Ok(match (left, right) {
            (ScalarValue::Bool(true), _) | (_, ScalarValue::Bool(true)) => ScalarValue::Bool(true),
            (ScalarValue::Bool(false), ScalarValue::Bool(false)) => ScalarValue::Bool(false),
            _ => ScalarValue::Null,
        });
    }

    if left.is_null() || right.is_null() {
        return Ok(ScalarValue::Null);
    }

    match op {
        BinaryOp::Plus => eval_arith_add(left, right),
        BinaryOp::Minus => eval_arith_sub(left, right),
        BinaryOp::Multiply => eval_arith_mul(left, right),
        BinaryOp::Divide => eval_arith_div(left, right),
        BinaryOp::Modulo => eval_arith_mod(left, right),
        BinaryOp::Power => {
            let l = left
                .as_f64()
                .ok_or_else(|| DbError::invalid_input("power requires numeric operands"))?;
            let r = right
                .as_f64()
                .ok_or_else(|| DbError::invalid_input("power requires numeric operands"))?;
            Ok(ScalarValue::Float64(l.powf(r)))
        }
        BinaryOp::Eq => Ok(ScalarValue::Bool(
            left.sql_cmp(&right) == Some(std::cmp::Ordering::Equal),
        )),
        BinaryOp::NotEq => Ok(ScalarValue::Bool(
            left.sql_cmp(&right)
                .is_some_and(|o| o != std::cmp::Ordering::Equal),
        )),
        BinaryOp::Lt => Ok(ScalarValue::Bool(
            left.sql_cmp(&right) == Some(std::cmp::Ordering::Less),
        )),
        BinaryOp::LtEq => Ok(ScalarValue::Bool(
            left.sql_cmp(&right)
                .is_some_and(|o| o != std::cmp::Ordering::Greater),
        )),
        BinaryOp::Gt => Ok(ScalarValue::Bool(
            left.sql_cmp(&right) == Some(std::cmp::Ordering::Greater),
        )),
        BinaryOp::GtEq => Ok(ScalarValue::Bool(
            left.sql_cmp(&right)
                .is_some_and(|o| o != std::cmp::Ordering::Less),
        )),
        BinaryOp::Concat => Ok(ScalarValue::Text(format!(
            "{}{}",
            left.to_display_string(),
            right.to_display_string()
        ))),
        BinaryOp::BitAnd => match (left.as_i64(), right.as_i64()) {
            (Some(a), Some(b)) => Ok(ScalarValue::Int64(a & b)),
            _ => Err(DbError::invalid_input("bitwise '&' requires integers")),
        },
        BinaryOp::BitOr => match (left.as_i64(), right.as_i64()) {
            (Some(a), Some(b)) => Ok(ScalarValue::Int64(a | b)),
            _ => Err(DbError::invalid_input("bitwise '|' requires integers")),
        },
        BinaryOp::BitXor => match (left.as_i64(), right.as_i64()) {
            (Some(a), Some(b)) => Ok(ScalarValue::Int64(a ^ b)),
            _ => Err(DbError::invalid_input("bitwise '#' requires integers")),
        },
        BinaryOp::DistanceL2 => {
            let a = parse_vector_text(&left.to_display_string())?;
            let b = parse_vector_text(&right.to_display_string())?;
            Ok(ScalarValue::Float64(vector_l2_distance(&a, &b)?))
        }
        BinaryOp::DistanceCosine => {
            let a = parse_vector_text(&left.to_display_string())?;
            let b = parse_vector_text(&right.to_display_string())?;
            Ok(ScalarValue::Float64(vector_cosine_distance(&a, &b)?))
        }
        BinaryOp::DistanceInnerProduct => {
            let a = parse_vector_text(&left.to_display_string())?;
            let b = parse_vector_text(&right.to_display_string())?;
            Ok(ScalarValue::Float64(-vector_dot_product(&a, &b)?))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!(),
        BinaryOp::Arrow | BinaryOp::LongArrow | BinaryOp::Contains | BinaryOp::ContainedBy => {
            Err(DbError::not_supported(format!(
                "operator {op:?} is not yet implemented in vectorized evaluator"
            )))
        }
    }
}

fn eval_arith_add(l: ScalarValue, r: ScalarValue) -> Result<ScalarValue> {
    match (l, r) {
        (ScalarValue::Int64(a), ScalarValue::Int64(b)) => Ok(ScalarValue::Int64(a.wrapping_add(b))),
        (a, b) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => Ok(ScalarValue::Float64(x + y)),
            _ => Err(DbError::invalid_input("'+' requires numeric operands")),
        },
    }
}

fn eval_arith_sub(l: ScalarValue, r: ScalarValue) -> Result<ScalarValue> {
    match (l, r) {
        (ScalarValue::Int64(a), ScalarValue::Int64(b)) => Ok(ScalarValue::Int64(a.wrapping_sub(b))),
        (a, b) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => Ok(ScalarValue::Float64(x - y)),
            _ => Err(DbError::invalid_input("'-' requires numeric operands")),
        },
    }
}

fn eval_arith_mul(l: ScalarValue, r: ScalarValue) -> Result<ScalarValue> {
    match (l, r) {
        (ScalarValue::Int64(a), ScalarValue::Int64(b)) => Ok(ScalarValue::Int64(a.wrapping_mul(b))),
        (a, b) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => Ok(ScalarValue::Float64(x * y)),
            _ => Err(DbError::invalid_input("'*' requires numeric operands")),
        },
    }
}

fn eval_arith_div(l: ScalarValue, r: ScalarValue) -> Result<ScalarValue> {
    match (l, r) {
        (ScalarValue::Int64(a), ScalarValue::Int64(b)) => {
            if b == 0 {
                return Err(DbError::invalid_input("division by zero")
                    .with_sql_state(SqlState::DIVISION_BY_ZERO));
            }
            Ok(ScalarValue::Int64(a / b))
        }
        (a, b) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => {
                if y == 0.0 {
                    return Err(DbError::invalid_input("division by zero")
                        .with_sql_state(SqlState::DIVISION_BY_ZERO));
                }
                Ok(ScalarValue::Float64(x / y))
            }
            _ => Err(DbError::invalid_input("'/' requires numeric operands")),
        },
    }
}

fn eval_arith_mod(l: ScalarValue, r: ScalarValue) -> Result<ScalarValue> {
    match (l, r) {
        (ScalarValue::Int64(a), ScalarValue::Int64(b)) => {
            if b == 0 {
                return Err(DbError::invalid_input("division by zero")
                    .with_sql_state(SqlState::DIVISION_BY_ZERO));
            }
            Ok(ScalarValue::Int64(a % b))
        }
        (a, b) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => {
                if y == 0.0 {
                    return Err(DbError::invalid_input("division by zero")
                        .with_sql_state(SqlState::DIVISION_BY_ZERO));
                }
                Ok(ScalarValue::Float64(x % y))
            }
            _ => Err(DbError::invalid_input("'%' requires numeric operands")),
        },
    }
}

fn eval_cast(val: ScalarValue, target: &ColumnType) -> Result<ScalarValue> {
    if val.is_null() {
        return Ok(ScalarValue::Null);
    }
    match target {
        ColumnType::Boolean => match val {
            ScalarValue::Bool(b) => Ok(ScalarValue::Bool(b)),
            ScalarValue::Int64(i) => Ok(ScalarValue::Bool(i != 0)),
            ScalarValue::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Ok(ScalarValue::Bool(true)),
                "false" | "f" | "0" | "no" => Ok(ScalarValue::Bool(false)),
                _ => Err(DbError::invalid_input(format!(
                    "cannot cast '{s}' to BOOLEAN"
                ))),
            },
            other => Err(DbError::invalid_input(format!(
                "cannot cast {other:?} to BOOLEAN"
            ))),
        },
        ColumnType::Int | ColumnType::BigInt => val
            .as_i64()
            .map(ScalarValue::Int64)
            .ok_or_else(|| DbError::invalid_input(format!("cannot cast {val:?} to INTEGER"))),
        ColumnType::Float | ColumnType::Numeric => val
            .as_f64()
            .map(ScalarValue::Float64)
            .ok_or_else(|| DbError::invalid_input(format!("cannot cast {val:?} to FLOAT"))),
        ColumnType::Text => Ok(ScalarValue::Text(val.to_display_string())),
        ColumnType::Bytes => match val {
            ScalarValue::Bytes(b) => Ok(ScalarValue::Bytes(b)),
            other => Ok(ScalarValue::Bytes(other.to_display_string().into_bytes())),
        },
        _ => Ok(val),
    }
}

fn eval_scalar_function(name: &str, args: &[ScalarValue]) -> Result<ScalarValue> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "COALESCE" => Ok(args
            .iter()
            .find(|v| !v.is_null())
            .cloned()
            .unwrap_or(ScalarValue::Null)),
        "NULLIF" => {
            if args.len() != 2 {
                return Err(DbError::invalid_input("NULLIF expects 2 arguments"));
            }
            if !args[0].is_null()
                && !args[1].is_null()
                && args[0].sql_cmp(&args[1]) == Some(std::cmp::Ordering::Equal)
            {
                Ok(ScalarValue::Null)
            } else {
                Ok(args[0].clone())
            }
        }
        "LOWER" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => Ok(ScalarValue::Text(v.to_display_string().to_lowercase())),
        },
        "GREATEST" => {
            let mut best: Option<ScalarValue> = None;
            for v in args {
                if matches!(v, ScalarValue::Null) {
                    continue;
                }
                match &best {
                    None => best = Some(v.clone()),
                    Some(cur) => {
                        if v.to_display_string() > cur.to_display_string() {
                            best = Some(v.clone());
                        }
                    }
                }
            }
            Ok(best.unwrap_or(ScalarValue::Null))
        }
        "LEAST" => {
            let mut best: Option<ScalarValue> = None;
            for v in args {
                if matches!(v, ScalarValue::Null) {
                    continue;
                }
                match &best {
                    None => best = Some(v.clone()),
                    Some(cur) => {
                        if v.to_display_string() < cur.to_display_string() {
                            best = Some(v.clone());
                        }
                    }
                }
            }
            Ok(best.unwrap_or(ScalarValue::Null))
        }
        "SET_CONFIG" => Ok(args.get(1).cloned().unwrap_or(ScalarValue::Null)),
        "CURRENT_SETTING" => Ok(ScalarValue::Text("UTC".to_string())),
        "VERSION" => Ok(ScalarValue::Text(
            "PostgreSQL 16.0 (scrudb 0.1.0)".to_string(),
        )),
        "CURRENT_DATABASE" => Ok(ScalarValue::Text("scrudb".to_string())),
        "CURRENT_SCHEMA" => Ok(ScalarValue::Text("public".to_string())),
        "PG_BACKEND_PID" => Ok(ScalarValue::Int64(1)),
        "PG_TABLE_IS_VISIBLE" => Ok(ScalarValue::Bool(true)),
        "OBJ_DESCRIPTION"
        | "COL_DESCRIPTION"
        | "PG_GET_EXPR"
        | "PG_GET_CONSTRAINTDEF"
        | "PG_GET_INDEXDEF" => Ok(ScalarValue::Null),
        "FORMAT_TYPE" => Ok(ScalarValue::Text("text".to_string())),
        "UPPER" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => Ok(ScalarValue::Text(v.to_display_string().to_uppercase())),
        },
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => Ok(ScalarValue::Int64(
                v.to_display_string().chars().count() as i64
            )),
        },
        "TRIM" | "BTRIM" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => Ok(ScalarValue::Text(v.to_display_string().trim().to_string())),
        },
        "SUBSTRING" | "SUBSTR" => {
            if args.len() < 2 {
                return Err(DbError::invalid_input(
                    "SUBSTRING expects at least 2 arguments",
                ));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(ScalarValue::Null);
            }
            let s: Vec<char> = args[0].to_display_string().chars().collect();
            let start = args[1].as_i64().unwrap_or(1).max(1) as usize - 1;
            let len = args
                .get(2)
                .and_then(ScalarValue::as_i64)
                .map(|n| n.max(0) as usize);
            let slice = if start >= s.len() {
                &s[0..0]
            } else if let Some(l) = len {
                let end = (start + l).min(s.len());
                &s[start..end]
            } else {
                &s[start..]
            };
            Ok(ScalarValue::Text(slice.iter().collect()))
        }
        "ABS" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(ScalarValue::Int64(i)) => Ok(ScalarValue::Int64(i.abs())),
            Some(ScalarValue::Float64(f)) => Ok(ScalarValue::Float64(f.abs())),
            Some(other) => Err(DbError::invalid_input(format!(
                "ABS requires numeric argument, got {other:?}"
            ))),
        },
        "FLOOR" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => v
                .as_f64()
                .map(|f| ScalarValue::Float64(f.floor()))
                .ok_or_else(|| DbError::invalid_input("FLOOR requires numeric argument")),
        },
        "CEIL" | "CEILING" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => v
                .as_f64()
                .map(|f| ScalarValue::Float64(f.ceil()))
                .ok_or_else(|| DbError::invalid_input("CEIL requires numeric argument")),
        },
        "ROUND" => match args.first() {
            Some(ScalarValue::Null) | None => Ok(ScalarValue::Null),
            Some(v) => {
                let f = v
                    .as_f64()
                    .ok_or_else(|| DbError::invalid_input("ROUND requires numeric argument"))?;
                let scale = args.get(1).and_then(ScalarValue::as_i64).unwrap_or(0) as i32;
                let factor = 10_f64.powi(scale);
                Ok(ScalarValue::Float64((f * factor).round() / factor))
            }
        },
        "L2_DISTANCE" => {
            if args.len() != 2 {
                return Err(DbError::invalid_input("L2_DISTANCE expects 2 arguments"));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(ScalarValue::Null);
            }
            let a = parse_vector_text(&args[0].to_display_string())?;
            let b = parse_vector_text(&args[1].to_display_string())?;
            Ok(ScalarValue::Float64(vector_l2_distance(&a, &b)?))
        }
        "COSINE_DISTANCE" => {
            if args.len() != 2 {
                return Err(DbError::invalid_input(
                    "COSINE_DISTANCE expects 2 arguments",
                ));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(ScalarValue::Null);
            }
            let a = parse_vector_text(&args[0].to_display_string())?;
            let b = parse_vector_text(&args[1].to_display_string())?;
            Ok(ScalarValue::Float64(vector_cosine_distance(&a, &b)?))
        }
        "DOT_PRODUCT" | "INNER_PRODUCT" => {
            if args.len() != 2 {
                return Err(DbError::invalid_input("DOT_PRODUCT expects 2 arguments"));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(ScalarValue::Null);
            }
            let a = parse_vector_text(&args[0].to_display_string())?;
            let b = parse_vector_text(&args[1].to_display_string())?;
            Ok(ScalarValue::Float64(vector_dot_product(&a, &b)?))
        }
        _ => Err(DbError::not_supported(format!(
            "scalar function '{name}' is not supported"
        ))),
    }
}

/// Parses a vector literal text such as `"[1.0, 2.0, 3.0]"` or `"1, 2, 3"`.
pub fn parse_vector_text(text: &str) -> Result<Vec<f64>> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        let v = part.trim().parse::<f64>().map_err(|e| {
            DbError::invalid_input(format!("invalid vector component '{part}': {e}"))
        })?;
        out.push(v);
    }
    Ok(out)
}

/// Computes Euclidean (L2) distance between two vectors of equal dimensionality.
pub fn vector_l2_distance(a: &[f64], b: &[f64]) -> Result<f64> {
    if a.len() != b.len() {
        return Err(DbError::invalid_input(format!(
            "vector dimension mismatch: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    let sum_sq: f64 = a.iter().zip(b.iter()).map(|(x, y)| (x - y) * (x - y)).sum();
    Ok(sum_sq.sqrt())
}

/// Computes cosine distance (`1 - cosine_similarity`) between two vectors.
pub fn vector_cosine_distance(a: &[f64], b: &[f64]) -> Result<f64> {
    if a.len() != b.len() {
        return Err(DbError::invalid_input(format!(
            "vector dimension mismatch: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    let dot = vector_dot_product(a, b)?;
    let norm_a: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let norm_b: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return Ok(1.0);
    }
    Ok(1.0 - (dot / (norm_a * norm_b)))
}

/// Computes the dot (inner) product of two vectors of equal dimensionality.
pub fn vector_dot_product(a: &[f64], b: &[f64]) -> Result<f64> {
    if a.len() != b.len() {
        return Err(DbError::invalid_input(format!(
            "vector dimension mismatch: {} vs {}",
            a.len(),
            b.len()
        )));
    }
    Ok(a.iter().zip(b.iter()).map(|(x, y)| x * y).sum())
}

/// Matches `text` against a SQL `LIKE`/`ILIKE` pattern (`%` wildcard, `_` single-char wildcard).
pub fn like_match(text: &str, pattern: &str, case_insensitive: bool, escape: Option<char>) -> bool {
    let t: Vec<char> = if case_insensitive {
        text.chars().flat_map(char::to_lowercase).collect()
    } else {
        text.chars().collect()
    };
    let p: Vec<char> = if case_insensitive {
        pattern.chars().flat_map(char::to_lowercase).collect()
    } else {
        pattern.chars().collect()
    };

    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() {
            if let Some(esc) = escape
                && p[pi] == esc
                && pi + 1 < p.len()
            {
                if t[ti] == p[pi + 1] {
                    ti += 1;
                    pi += 2;
                    continue;
                }
                if let Some(sp) = star_pi {
                    pi = sp;
                    star_ti += 1;
                    ti = star_ti;
                    continue;
                }
                return false;
            }
            if p[pi] == '%' {
                star_pi = Some(pi + 1);
                star_ti = ti;
                pi += 1;
                continue;
            }
            if p[pi] == '_' || p[pi] == t[ti] {
                ti += 1;
                pi += 1;
                continue;
            }
        }
        if let Some(sp) = star_pi {
            pi = sp;
            star_ti += 1;
            ti = star_ti;
            continue;
        }
        return false;
    }

    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}
