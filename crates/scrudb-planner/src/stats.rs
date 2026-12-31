//! Table and column statistics plus selectivity and join cardinality estimation.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use scrudb_sql::ast::{BinaryOp, LiteralValue, UnaryOp};

use crate::logical::BoundExpr;

/// Comparable scalar boundary value stored in column statistics and partition metadata.
#[derive(Clone, Debug, PartialEq)]
pub enum StatValue {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating-point number.
    Float(f64),
    /// Text string value.
    Text(String),
}

impl StatValue {
    /// Converts a SQL AST [`LiteralValue`] into a [`StatValue`] when representable.
    pub fn from_literal(lit: &LiteralValue) -> Option<Self> {
        match lit {
            LiteralValue::Null => Some(Self::Null),
            LiteralValue::Bool(b) => Some(Self::Bool(*b)),
            LiteralValue::Int(s) => s.replace('_', "").parse::<i64>().ok().map(Self::Int),
            LiteralValue::Float(s) => s.replace('_', "").parse::<f64>().ok().map(Self::Float),
            LiteralValue::String(s) => Some(Self::Text(s.clone())),
            LiteralValue::Hex(_) | LiteralValue::Bit(_) => None,
        }
    }

    /// Converts numeric values to `f64` for linear range interpolation.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) if f.is_finite() => Some(*f),
            _ => None,
        }
    }

    /// Compares two [`StatValue`] instances, promoting integers to floats when needed.
    pub fn partial_cmp_value(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Null, Self::Null) => Some(Ordering::Equal),
            (Self::Bool(a), Self::Bool(b)) => a.partial_cmp(b),
            (Self::Int(a), Self::Int(b)) => a.partial_cmp(b),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b),
            (Self::Int(a), Self::Float(b)) => (*a as f64).partial_cmp(b),
            (Self::Float(a), Self::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Self::Text(a), Self::Text(b)) => a.partial_cmp(b),
            _ => None,
        }
    }
}

impl fmt::Display for StatValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Text(s) => write!(f, "'{s}'"),
        }
    }
}

/// One bucket in an equi-depth column histogram.
#[derive(Clone, Debug, PartialEq)]
pub struct HistogramBucket {
    /// Inclusive lower boundary value.
    pub low: StatValue,
    /// Inclusive upper boundary value.
    pub high: StatValue,
    /// Estimated number of rows inside this bucket.
    pub row_count: f64,
    /// Estimated number of distinct values inside this bucket.
    pub ndv: f64,
}

impl HistogramBucket {
    /// Creates a new histogram bucket.
    pub fn new(low: StatValue, high: StatValue, row_count: f64, ndv: f64) -> Self {
        Self {
            low,
            high,
            row_count: row_count.max(0.0),
            ndv: ndv.max(1.0),
        }
    }
}

/// Statistical summary for a single table column.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnStats {
    /// Fraction of `NULL` values in `[0.0, 1.0]`.
    pub null_fraction: f64,
    /// Estimated number of distinct non-null values.
    pub ndv: f64,
    /// Optional observed minimum value.
    pub min: Option<StatValue>,
    /// Optional observed maximum value.
    pub max: Option<StatValue>,
    /// Optional equi-depth histogram buckets ordered by ascending bounds.
    pub histogram: Vec<HistogramBucket>,
}

impl Default for ColumnStats {
    fn default() -> Self {
        Self {
            null_fraction: 0.0,
            ndv: 100.0,
            min: None,
            max: None,
            histogram: Vec::new(),
        }
    }
}

impl ColumnStats {
    /// Creates column statistics with the given `null_fraction` and `ndv`.
    pub fn new(null_fraction: f64, ndv: f64) -> Self {
        Self {
            null_fraction: null_fraction.clamp(0.0, 1.0),
            ndv: ndv.max(1.0),
            min: None,
            max: None,
            histogram: Vec::new(),
        }
    }

    /// Sets the minimum and maximum bounds.
    pub fn with_bounds(mut self, min: StatValue, max: StatValue) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self
    }

    /// Sets the equi-depth histogram buckets.
    pub fn with_histogram(mut self, histogram: Vec<HistogramBucket>) -> Self {
        self.histogram = histogram;
        self
    }

    /// Constructs reasonable fallback statistics for a table with `row_count` rows.
    pub fn default_for_rows(row_count: f64) -> Self {
        Self {
            null_fraction: 0.0,
            ndv: (row_count * 0.5).max(1.0),
            min: None,
            max: None,
            histogram: Vec::new(),
        }
    }

    /// Builds up to `bucket_count` equi-depth histogram buckets from sorted non-null values.
    pub fn build_equi_depth_histogram(
        sorted_values: &[StatValue],
        bucket_count: usize,
    ) -> Vec<HistogramBucket> {
        if sorted_values.is_empty() || bucket_count == 0 {
            return Vec::new();
        }
        let n = sorted_values.len();
        let actual_buckets = bucket_count.min(n);
        let base_size = n / actual_buckets;
        let remainder = n % actual_buckets;

        let mut buckets = Vec::with_capacity(actual_buckets);
        let mut start = 0;
        for i in 0..actual_buckets {
            let size = base_size + usize::from(i < remainder);
            let end = start + size;
            let slice = &sorted_values[start..end];
            let mut distinct = 1usize;
            for pair in slice.windows(2) {
                if pair[0].partial_cmp_value(&pair[1]) != Some(Ordering::Equal) {
                    distinct += 1;
                }
            }
            buckets.push(HistogramBucket::new(
                slice[0].clone(),
                slice[slice.len() - 1].clone(),
                size as f64,
                distinct as f64,
            ));
            start = end;
        }
        buckets
    }

    /// Total non-null row count implied by the histogram, if present.
    fn histogram_total_rows(&self) -> f64 {
        self.histogram.iter().map(|b| b.row_count).sum()
    }
}

/// Statistical summary for an entire table.
#[derive(Clone, Debug, PartialEq)]
pub struct TableStats {
    /// Estimated row count of the table.
    pub row_count: f64,
    /// Estimated average row width in bytes.
    pub avg_row_bytes: usize,
    /// Per-column statistics keyed by lowercase column name.
    pub columns: BTreeMap<String, ColumnStats>,
}

impl Default for TableStats {
    fn default() -> Self {
        Self::new(1000.0)
    }
}

impl TableStats {
    /// Creates table statistics with the given row count and default row width.
    pub fn new(row_count: f64) -> Self {
        Self {
            row_count: row_count.max(0.0),
            avg_row_bytes: 64,
            columns: BTreeMap::new(),
        }
    }

    /// Sets the average row width in bytes.
    pub fn with_avg_row_bytes(mut self, bytes: usize) -> Self {
        self.avg_row_bytes = bytes.max(1);
        self
    }

    /// Inserts or replaces statistics for `column`.
    pub fn insert_column(&mut self, column: impl Into<String>, stats: ColumnStats) {
        self.columns
            .insert(column.into().to_ascii_lowercase(), stats);
    }

    /// Looks up statistics for `column` (case-insensitive).
    pub fn column_stats(&self, column: &str) -> Option<&ColumnStats> {
        self.columns.get(&column.to_ascii_lowercase())
    }
}

/// Estimates predicate selectivity in `[0.0, 1.0]` for a single-column filter expression
/// using the supplied [`ColumnStats`].
pub fn estimate_selectivity(expr: &BoundExpr, stats: &ColumnStats) -> f64 {
    let non_null = (1.0 - stats.null_fraction).clamp(0.0, 1.0);
    let sel = match expr {
        BoundExpr::Literal {
            value: LiteralValue::Bool(b),
            ..
        } => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        BoundExpr::Literal {
            value: LiteralValue::Null,
            ..
        } => 0.0,
        BoundExpr::Unary {
            op: UnaryOp::Not,
            expr: inner,
            ..
        } => 1.0 - estimate_selectivity(inner, stats),
        BoundExpr::IsNull { negated, .. } => {
            if *negated {
                non_null
            } else {
                stats.null_fraction
            }
        }
        BoundExpr::IsBool { negated, .. } => {
            let base = 0.5;
            if *negated {
                1.0 - base * non_null
            } else {
                base * non_null
            }
        }
        BoundExpr::Binary {
            left, op, right, ..
        } => match op {
            BinaryOp::And => estimate_selectivity(left, stats) * estimate_selectivity(right, stats),
            BinaryOp::Or => {
                let l = estimate_selectivity(left, stats);
                let r = estimate_selectivity(right, stats);
                l + r - l * r
            }
            BinaryOp::Eq => {
                if let Some(val) = extract_literal_side(left, right) {
                    estimate_eq_selectivity(&val, stats)
                } else {
                    non_null / stats.ndv.max(1.0)
                }
            }
            BinaryOp::NotEq => {
                let eq = if let Some(val) = extract_literal_side(left, right) {
                    estimate_eq_selectivity(&val, stats)
                } else {
                    non_null / stats.ndv.max(1.0)
                };
                (non_null - eq).max(0.0)
            }
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                if let Some((effective_op, val)) = extract_range_side(left, *op, right) {
                    estimate_range_selectivity(effective_op, &val, stats)
                } else {
                    0.33 * non_null
                }
            }
            _ => 0.5,
        },
        BoundExpr::Between {
            low, high, negated, ..
        } => {
            let range = match (extract_stat_literal(low), extract_stat_literal(high)) {
                (Some(lo), Some(hi)) => {
                    if lo.partial_cmp_value(&hi) == Some(Ordering::Greater) {
                        0.0
                    } else {
                        let le_hi = estimate_range_selectivity(BinaryOp::LtEq, &hi, stats);
                        let lt_lo = estimate_range_selectivity(BinaryOp::Lt, &lo, stats);
                        (le_hi - lt_lo).max(0.0)
                    }
                }
                _ => 0.25 * non_null,
            };
            if *negated {
                (non_null - range).max(0.0)
            } else {
                range
            }
        }
        BoundExpr::InList { list, negated, .. } => {
            let n = list.len();
            let sel_in = if n == 0 {
                0.0
            } else {
                let single = (1.0 / stats.ndv.max(1.0)).clamp(0.0, 1.0);
                non_null * (1.0 - (1.0 - single).powi(n.min(i32::MAX as usize) as i32))
            };
            if *negated {
                (non_null - sel_in).max(0.0)
            } else {
                sel_in
            }
        }
        BoundExpr::Like {
            pattern, negated, ..
        } => {
            let base = match pattern.as_ref() {
                BoundExpr::Literal {
                    value: LiteralValue::String(pat),
                    ..
                } => {
                    if !pat.contains('%') && !pat.contains('_') {
                        non_null / stats.ndv.max(1.0)
                    } else if !pat.starts_with('%') && !pat.starts_with('_') {
                        0.15 * non_null
                    } else {
                        0.10 * non_null
                    }
                }
                _ => 0.10 * non_null,
            };
            if *negated {
                (non_null - base).max(0.0)
            } else {
                base
            }
        }
        _ => 0.5,
    };

    sel.clamp(0.0, 1.0)
}

/// Estimates predicate selectivity across a full table using per-column [`TableStats`].
pub fn estimate_predicate_selectivity(expr: &BoundExpr, table_stats: &TableStats) -> f64 {
    match expr {
        BoundExpr::Binary {
            left,
            op: BinaryOp::And,
            right,
            ..
        } => {
            estimate_predicate_selectivity(left, table_stats)
                * estimate_predicate_selectivity(right, table_stats)
        }
        BoundExpr::Binary {
            left,
            op: BinaryOp::Or,
            right,
            ..
        } => {
            let l = estimate_predicate_selectivity(left, table_stats);
            let r = estimate_predicate_selectivity(right, table_stats);
            (l + r - l * r).clamp(0.0, 1.0)
        }
        BoundExpr::Unary {
            op: UnaryOp::Not,
            expr: inner,
            ..
        } => (1.0 - estimate_predicate_selectivity(inner, table_stats)).clamp(0.0, 1.0),
        _ => {
            let cols = expr.referenced_columns();
            if cols.len() == 1
                && let Some(col_stats) = table_stats.column_stats(&cols[0].name)
            {
                return estimate_selectivity(expr, col_stats);
            }
            let fallback = ColumnStats::default_for_rows(table_stats.row_count);
            estimate_selectivity(expr, &fallback)
        }
    }
}

/// Estimates output row count for an equi-join using the standard containment assumption:
/// `(|L| * |R|) / max(NDV(L), NDV(R), 1)`.
pub fn estimate_join_cardinality(
    left_rows: f64,
    right_rows: f64,
    left_ndv: f64,
    right_ndv: f64,
) -> f64 {
    if left_rows <= 0.0 || right_rows <= 0.0 {
        return 0.0;
    }
    let denom = left_ndv.max(right_ndv).max(1.0);
    ((left_rows * right_rows) / denom).max(1.0)
}

fn extract_stat_literal(expr: &BoundExpr) -> Option<StatValue> {
    match expr {
        BoundExpr::Literal { value, .. } => StatValue::from_literal(value),
        _ => None,
    }
}

fn extract_literal_side(left: &BoundExpr, right: &BoundExpr) -> Option<StatValue> {
    if matches!(left, BoundExpr::Column { .. }) {
        extract_stat_literal(right)
    } else if matches!(right, BoundExpr::Column { .. }) {
        extract_stat_literal(left)
    } else {
        None
    }
}

fn extract_range_side(
    left: &BoundExpr,
    op: BinaryOp,
    right: &BoundExpr,
) -> Option<(BinaryOp, StatValue)> {
    if matches!(left, BoundExpr::Column { .. }) {
        extract_stat_literal(right).map(|v| (op, v))
    } else if matches!(right, BoundExpr::Column { .. }) {
        let flipped = match op {
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::LtEq => BinaryOp::GtEq,
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::GtEq => BinaryOp::LtEq,
            other => other,
        };
        extract_stat_literal(left).map(|v| (flipped, v))
    } else {
        None
    }
}

fn estimate_eq_selectivity(val: &StatValue, stats: &ColumnStats) -> f64 {
    if matches!(val, StatValue::Null) {
        return 0.0;
    }
    let non_null = (1.0 - stats.null_fraction).clamp(0.0, 1.0);
    if let (Some(min), Some(max)) = (&stats.min, &stats.max)
        && (val.partial_cmp_value(min) == Some(Ordering::Less)
            || val.partial_cmp_value(max) == Some(Ordering::Greater))
    {
        return 0.0;
    }
    if !stats.histogram.is_empty() {
        let total = stats.histogram_total_rows();
        if total > 0.0 {
            for bucket in &stats.histogram {
                let ge_low = matches!(
                    val.partial_cmp_value(&bucket.low),
                    Some(Ordering::Greater | Ordering::Equal)
                );
                let le_high = matches!(
                    val.partial_cmp_value(&bucket.high),
                    Some(Ordering::Less | Ordering::Equal)
                );
                if ge_low && le_high {
                    let bucket_frac = bucket.row_count / total;
                    return (non_null * bucket_frac / bucket.ndv.max(1.0)).clamp(0.0, 1.0);
                }
            }
            return 0.0;
        }
    }
    (non_null / stats.ndv.max(1.0)).clamp(0.0, 1.0)
}

fn estimate_range_selectivity(op: BinaryOp, val: &StatValue, stats: &ColumnStats) -> f64 {
    if matches!(val, StatValue::Null) {
        return 0.0;
    }
    let non_null = (1.0 - stats.null_fraction).clamp(0.0, 1.0);
    let le_frac = if !stats.histogram.is_empty() {
        histogram_cdf(val, stats, matches!(op, BinaryOp::LtEq | BinaryOp::Gt))
    } else if let (Some(min), Some(max)) = (&stats.min, &stats.max) {
        bounds_cdf(val, min, max)
    } else {
        return (0.33 * non_null).clamp(0.0, 1.0);
    };

    let raw = match op {
        BinaryOp::Lt | BinaryOp::LtEq => le_frac,
        BinaryOp::Gt | BinaryOp::GtEq => 1.0 - le_frac,
        _ => 0.33,
    };
    (non_null * raw).clamp(0.0, 1.0)
}

fn histogram_cdf(val: &StatValue, stats: &ColumnStats, inclusive: bool) -> f64 {
    let total = stats.histogram_total_rows();
    if total <= 0.0 {
        return 0.5;
    }
    let mut accum = 0.0;
    for bucket in &stats.histogram {
        match val.partial_cmp_value(&bucket.low) {
            Some(Ordering::Less) => return (accum / total).clamp(0.0, 1.0),
            Some(Ordering::Equal) if !inclusive => return (accum / total).clamp(0.0, 1.0),
            _ => {}
        }
        match val.partial_cmp_value(&bucket.high) {
            Some(Ordering::Greater) => {
                accum += bucket.row_count;
            }
            Some(Ordering::Equal) if inclusive => {
                accum += bucket.row_count;
                return (accum / total).clamp(0.0, 1.0);
            }
            _ => {
                let frac = bounds_cdf(val, &bucket.low, &bucket.high);
                accum += bucket.row_count * frac;
                return (accum / total).clamp(0.0, 1.0);
            }
        }
    }
    1.0
}

fn bounds_cdf(val: &StatValue, min: &StatValue, max: &StatValue) -> f64 {
    if val.partial_cmp_value(min) == Some(Ordering::Less) {
        return 0.0;
    }
    if val.partial_cmp_value(max) == Some(Ordering::Greater) {
        return 1.0;
    }
    match (val.as_f64(), min.as_f64(), max.as_f64()) {
        (Some(v), Some(lo), Some(hi)) => {
            let span = hi - lo;
            if span.abs() <= f64::EPSILON {
                0.5
            } else {
                ((v - lo) / span).clamp(0.0, 1.0)
            }
        }
        _ => 0.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnType;
    use crate::logical::ColumnRef;
    use scrudb_sql::Span;

    fn col_expr(name: &str) -> BoundExpr {
        BoundExpr::Column {
            col: ColumnRef::new(Option::<String>::None, name),
            data_type: ColumnType::Int,
            span: Span::empty(0),
        }
    }

    fn int_lit(v: i64) -> BoundExpr {
        BoundExpr::Literal {
            value: LiteralValue::Int(v.to_string()),
            data_type: ColumnType::Int,
            span: Span::empty(0),
        }
    }

    #[test]
    fn selectivity_eq_and_out_of_bounds() {
        let stats =
            ColumnStats::new(0.1, 100.0).with_bounds(StatValue::Int(1), StatValue::Int(100));
        let eq_in = BoundExpr::Binary {
            left: Box::new(col_expr("x")),
            op: BinaryOp::Eq,
            right: Box::new(int_lit(50)),
            data_type: ColumnType::Boolean,
            span: Span::empty(0),
        };
        assert!((estimate_selectivity(&eq_in, &stats) - 0.009).abs() < 1e-6);

        let eq_out = BoundExpr::Binary {
            left: Box::new(col_expr("x")),
            op: BinaryOp::Eq,
            right: Box::new(int_lit(250)),
            data_type: ColumnType::Boolean,
            span: Span::empty(0),
        };
        assert_eq!(estimate_selectivity(&eq_out, &stats), 0.0);
    }

    #[test]
    fn histogram_range_selectivity() {
        let values: Vec<StatValue> = (1..=100).map(StatValue::Int).collect();
        let buckets = ColumnStats::build_equi_depth_histogram(&values, 4);
        assert_eq!(buckets.len(), 4);
        let stats = ColumnStats::new(0.0, 100.0)
            .with_bounds(StatValue::Int(1), StatValue::Int(100))
            .with_histogram(buckets);

        let lt_26 = BoundExpr::Binary {
            left: Box::new(col_expr("x")),
            op: BinaryOp::LtEq,
            right: Box::new(int_lit(25)),
            data_type: ColumnType::Boolean,
            span: Span::empty(0),
        };
        assert!((estimate_selectivity(&lt_26, &stats) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn join_cardinality_formula() {
        assert!((estimate_join_cardinality(1000.0, 500.0, 100.0, 500.0) - 1000.0).abs() < 1e-6);
        assert_eq!(estimate_join_cardinality(0.0, 500.0, 10.0, 10.0), 0.0);
    }
}
