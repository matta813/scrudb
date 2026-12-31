//! Columnar batch representation (`DataChunk`), validity bitmasks, and late-materialization
//! selection vectors for the vectorized execution engine.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use scrudb_common::{DbError, Result};
use scrudb_planner::{ColumnType, OutputColumn};

/// Default target number of rows per vectorized [`DataChunk`].
pub const DEFAULT_BATCH_SIZE: usize = 1024;

/// A single dynamically typed SQL scalar value.
#[derive(Clone, Debug, PartialEq)]
pub enum ScalarValue {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int64(i64),
    /// 64-bit floating-point number.
    Float64(f64),
    /// UTF-8 text string.
    Text(String),
    /// Arbitrary byte slice.
    Bytes(Vec<u8>),
}

impl ScalarValue {
    /// Returns `true` if this value is SQL `NULL`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Attempts to view the value as a `bool`.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Attempts to convert the value to an `i64`.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int64(i) => Some(*i),
            Self::Float64(f) => Some(*f as i64),
            Self::Bool(b) => Some(i64::from(*b)),
            Self::Text(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    /// Attempts to convert the value to an `f64`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int64(i) => Some(*i as f64),
            Self::Float64(f) => Some(*f),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Text(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    /// Attempts to view the value as a UTF-8 string slice.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Converts the value to a human-readable string representation.
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null => "NULL".to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Int64(i) => i.to_string(),
            Self::Float64(f) => f.to_string(),
            Self::Text(s) => s.clone(),
            Self::Bytes(b) => format!("\\x{}", bytes_to_hex(b)),
        }
    }

    /// Returns a rough heap+stack byte estimate for memory budget accounting.
    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::Null => 8,
            Self::Bool(_) => 8,
            Self::Int64(_) | Self::Float64(_) => 16,
            Self::Text(s) => 24 + s.len(),
            Self::Bytes(b) => 24 + b.len(),
        }
    }

    /// Converts this value into a hashable/comparable [`ValueKey`].
    pub fn to_key(&self) -> ValueKey {
        match self {
            Self::Null => ValueKey::Null,
            Self::Bool(b) => ValueKey::Bool(*b),
            Self::Int64(i) => ValueKey::Int64(*i),
            Self::Float64(f) => {
                let normalized = if *f == 0.0 {
                    0.0_f64.to_bits()
                } else if f.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    f.to_bits()
                };
                ValueKey::Float64(normalized)
            }
            Self::Text(s) => ValueKey::Text(s.clone()),
            Self::Bytes(b) => ValueKey::Bytes(b.clone()),
        }
    }

    /// Compares two non-null scalar values according to SQL comparison semantics.
    ///
    /// Returns `None` if either operand is `NULL` or if the types are incomparable.
    pub fn sql_cmp(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::Bool(a), Self::Bool(b)) => Some(a.cmp(b)),
            (Self::Int64(a), Self::Int64(b)) => Some(a.cmp(b)),
            (Self::Float64(a), Self::Float64(b)) => a.partial_cmp(b),
            (Self::Int64(a), Self::Float64(b)) => (*a as f64).partial_cmp(b),
            (Self::Float64(a), Self::Int64(b)) => a.partial_cmp(&(*b as f64)),
            (Self::Text(a), Self::Text(b)) => Some(a.cmp(b)),
            (Self::Bytes(a), Self::Bytes(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

/// Compares two [`ScalarValue`]s with total ordering for `ORDER BY` sorting.
pub fn cmp_scalar(a: &ScalarValue, b: &ScalarValue, nulls_first: bool) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => a.sql_cmp(b).unwrap_or_else(|| {
            // Stable fallback order across mismatched types.
            type_rank(a)
                .cmp(&type_rank(b))
                .then_with(|| a.to_display_string().cmp(&b.to_display_string()))
        }),
    }
}

fn type_rank(v: &ScalarValue) -> u8 {
    match v {
        ScalarValue::Null => 0,
        ScalarValue::Bool(_) => 1,
        ScalarValue::Int64(_) => 2,
        ScalarValue::Float64(_) => 3,
        ScalarValue::Text(_) => 4,
        ScalarValue::Bytes(_) => 5,
    }
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Hashable, `Eq`-implementing key wrapper for [`ScalarValue`].
#[derive(Clone, Debug)]
pub enum ValueKey {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int64(i64),
    /// Canonicalized `f64` bit pattern (`-0.0` normalized to `+0.0`, NaNs unified).
    Float64(u64),
    /// UTF-8 string.
    Text(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
}

impl PartialEq for ValueKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::Float64(a), Self::Float64(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for ValueKey {}

impl Hash for ValueKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Null => {}
            Self::Bool(b) => b.hash(state),
            Self::Int64(i) => i.hash(state),
            Self::Float64(bits) => bits.hash(state),
            Self::Text(s) => s.hash(state),
            Self::Bytes(b) => b.hash(state),
        }
    }
}

/// Compact validity bitmask (`1` = valid/non-null, `0` = `NULL`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidityMask {
    bits: Vec<u64>,
    len: usize,
}

impl ValidityMask {
    /// Creates an empty validity mask.
    pub fn new_empty() -> Self {
        Self {
            bits: Vec::new(),
            len: 0,
        }
    }

    /// Creates a validity mask with `len` entries all marked valid.
    pub fn all_valid(len: usize) -> Self {
        let words = len.div_ceil(64);
        let mut bits = vec![u64::MAX; words];
        let rem = len % 64;
        if rem != 0 && words > 0 {
            bits[words - 1] = (1u64 << rem) - 1;
        }
        Self { bits, len }
    }

    /// Creates a validity mask with `len` entries all marked `NULL`.
    pub fn all_null(len: usize) -> Self {
        let words = len.div_ceil(64);
        Self {
            bits: vec![0u64; words],
            len,
        }
    }

    /// Returns the number of logical bits in the mask.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the mask has zero entries.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if the row at `index` is valid (not `NULL`).
    pub fn is_valid(&self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        let word = index / 64;
        let bit = index % 64;
        (self.bits[word] & (1u64 << bit)) != 0
    }

    /// Sets the validity flag for `index`.
    pub fn set(&mut self, index: usize, valid: bool) {
        if index >= self.len {
            return;
        }
        let word = index / 64;
        let bit = index % 64;
        if valid {
            self.bits[word] |= 1u64 << bit;
        } else {
            self.bits[word] &= !(1u64 << bit);
        }
    }

    /// Appends a single validity flag.
    pub fn push(&mut self, valid: bool) {
        let index = self.len;
        let word = index / 64;
        let bit = index % 64;
        if word >= self.bits.len() {
            self.bits.push(0);
        }
        if valid {
            self.bits[word] |= 1u64 << bit;
        }
        self.len += 1;
    }

    /// Counts the number of valid (non-null) rows.
    pub fn count_valid(&self) -> usize {
        self.bits.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Counts the number of `NULL` rows.
    pub fn null_count(&self) -> usize {
        self.len.saturating_sub(self.count_valid())
    }

    /// Bitwise AND of two validity masks of equal length.
    pub fn and(&self, other: &Self) -> Self {
        let len = self.len.min(other.len);
        let words = len.div_ceil(64);
        let mut bits = Vec::with_capacity(words);
        for i in 0..words {
            bits.push(self.bits[i] & other.bits[i]);
        }
        Self { bits, len }
    }

    /// Returns a slice of this mask for `[offset..offset + len]`.
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        let mut out = Self::all_null(len);
        for i in 0..len {
            if self.is_valid(offset + i) {
                out.set(i, true);
            }
        }
        out
    }

    /// Gathers validity flags according to `selection`.
    pub fn take(&self, selection: &SelectionVector) -> Self {
        let mut out = Self::all_null(selection.len());
        for (dst, &src) in selection.as_slice().iter().enumerate() {
            if self.is_valid(src) {
                out.set(dst, true);
            }
        }
        out
    }

    /// Approximate heap bytes consumed by the mask.
    pub fn estimated_bytes(&self) -> usize {
        self.bits.len() * std::mem::size_of::<u64>()
    }
}

/// Ordered list of active row indices for late materialization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionVector {
    indices: Vec<usize>,
}

impl SelectionVector {
    /// Creates a selection vector from explicit row indices.
    pub fn new(indices: Vec<usize>) -> Self {
        Self { indices }
    }

    /// Creates an identity selection vector `[0, 1, ..., len - 1]`.
    pub fn identity(len: usize) -> Self {
        Self {
            indices: (0..len).collect(),
        }
    }

    /// Returns the number of selected rows.
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    /// Returns `true` if no rows are selected.
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// Returns the selected row indices slice.
    pub fn as_slice(&self) -> &[usize] {
        &self.indices
    }

    /// Returns the row index at position `pos`.
    pub fn get(&self, pos: usize) -> Option<usize> {
        self.indices.get(pos).copied()
    }
}

/// Typed contiguous storage backing a [`ColumnVector`].
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnData {
    /// 64-bit signed integer column.
    Int64(Vec<i64>),
    /// 64-bit floating-point column.
    Float64(Vec<f64>),
    /// Boolean column.
    Bool(Vec<bool>),
    /// UTF-8 string column.
    Text(Vec<String>),
    /// Binary blob column.
    Bytes(Vec<Vec<u8>>),
    /// All-NULL column storing only its length.
    Null(usize),
}

/// A single columnar vector with a validity bitmask.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnVector {
    /// Column name.
    pub name: String,
    /// Typed contiguous column data.
    pub data: ColumnData,
    /// Validity bitmask (`1` = valid, `0` = `NULL`).
    pub validity: ValidityMask,
}

impl ColumnVector {
    /// Creates a new `Int64` column vector.
    pub fn new_int64(name: impl Into<String>, values: Vec<i64>, validity: ValidityMask) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Int64(values),
            validity,
        }
    }

    /// Creates a new `Float64` column vector.
    pub fn new_float64(name: impl Into<String>, values: Vec<f64>, validity: ValidityMask) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Float64(values),
            validity,
        }
    }

    /// Creates a new `Bool` column vector.
    pub fn new_bool(name: impl Into<String>, values: Vec<bool>, validity: ValidityMask) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Bool(values),
            validity,
        }
    }

    /// Creates a new `Text` column vector.
    pub fn new_text(name: impl Into<String>, values: Vec<String>, validity: ValidityMask) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Text(values),
            validity,
        }
    }

    /// Creates a new `Bytes` column vector.
    pub fn new_bytes(
        name: impl Into<String>,
        values: Vec<Vec<u8>>,
        validity: ValidityMask,
    ) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Bytes(values),
            validity,
        }
    }

    /// Creates an all-`NULL` column vector of length `len`.
    pub fn new_null(name: impl Into<String>, len: usize) -> Self {
        Self {
            name: name.into(),
            data: ColumnData::Null(len),
            validity: ValidityMask::all_null(len),
        }
    }

    /// Builds a typed [`ColumnVector`] from scalar values, inferring the storage type from the
    /// first non-null value.
    pub fn from_scalars(name: impl Into<String>, values: &[ScalarValue]) -> Self {
        let inferred = values.iter().find_map(|v| match v {
            ScalarValue::Null => None,
            ScalarValue::Bool(_) => Some(ColumnType::Boolean),
            ScalarValue::Int64(_) => Some(ColumnType::BigInt),
            ScalarValue::Float64(_) => Some(ColumnType::Float),
            ScalarValue::Text(_) => Some(ColumnType::Text),
            ScalarValue::Bytes(_) => Some(ColumnType::Bytes),
        });
        Self::from_scalars_typed(name, &inferred.unwrap_or(ColumnType::Null), values)
    }

    /// Builds a typed [`ColumnVector`] from scalar values using the target [`ColumnType`].
    pub fn from_scalars_typed(
        name: impl Into<String>,
        col_type: &ColumnType,
        values: &[ScalarValue],
    ) -> Self {
        let name = name.into();
        let len = values.len();
        let mut validity = ValidityMask::all_valid(len);

        match col_type {
            ColumnType::Boolean => {
                let mut data = Vec::with_capacity(len);
                for (i, v) in values.iter().enumerate() {
                    match v {
                        ScalarValue::Bool(b) => data.push(*b),
                        _ => {
                            validity.set(i, false);
                            data.push(false);
                        }
                    }
                }
                Self::new_bool(name, data, validity)
            }
            ColumnType::Int | ColumnType::BigInt => {
                let mut data = Vec::with_capacity(len);
                for (i, v) in values.iter().enumerate() {
                    match v {
                        ScalarValue::Int64(n) => data.push(*n),
                        ScalarValue::Float64(f) => data.push(*f as i64),
                        _ => {
                            validity.set(i, false);
                            data.push(0);
                        }
                    }
                }
                Self::new_int64(name, data, validity)
            }
            ColumnType::Float | ColumnType::Numeric => {
                let mut data = Vec::with_capacity(len);
                for (i, v) in values.iter().enumerate() {
                    match v {
                        ScalarValue::Float64(f) => data.push(*f),
                        ScalarValue::Int64(n) => data.push(*n as f64),
                        _ => {
                            validity.set(i, false);
                            data.push(0.0);
                        }
                    }
                }
                Self::new_float64(name, data, validity)
            }
            ColumnType::Bytes => {
                let mut data = Vec::with_capacity(len);
                for (i, v) in values.iter().enumerate() {
                    match v {
                        ScalarValue::Bytes(b) => data.push(b.clone()),
                        ScalarValue::Text(s) => data.push(s.as_bytes().to_vec()),
                        _ => {
                            validity.set(i, false);
                            data.push(Vec::new());
                        }
                    }
                }
                Self::new_bytes(name, data, validity)
            }
            ColumnType::Null => Self::new_null(name, len),
            _ => {
                let mut data = Vec::with_capacity(len);
                for (i, v) in values.iter().enumerate() {
                    match v {
                        ScalarValue::Null => {
                            validity.set(i, false);
                            data.push(String::new());
                        }
                        other => data.push(other.to_display_string()),
                    }
                }
                Self::new_text(name, data, validity)
            }
        }
    }

    /// Returns the physical number of rows in this vector.
    pub fn len(&self) -> usize {
        match &self.data {
            ColumnData::Int64(v) => v.len(),
            ColumnData::Float64(v) => v.len(),
            ColumnData::Bool(v) => v.len(),
            ColumnData::Text(v) => v.len(),
            ColumnData::Bytes(v) => v.len(),
            ColumnData::Null(n) => *n,
        }
    }

    /// Returns `true` if this vector has zero rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the corresponding [`ColumnType`].
    pub fn column_type(&self) -> ColumnType {
        match &self.data {
            ColumnData::Int64(_) => ColumnType::BigInt,
            ColumnData::Float64(_) => ColumnType::Float,
            ColumnData::Bool(_) => ColumnType::Boolean,
            ColumnData::Text(_) => ColumnType::Text,
            ColumnData::Bytes(_) => ColumnType::Bytes,
            ColumnData::Null(_) => ColumnType::Null,
        }
    }

    /// Reads the value at `row` as a [`ScalarValue`].
    pub fn get(&self, row: usize) -> ScalarValue {
        if !self.validity.is_valid(row) {
            return ScalarValue::Null;
        }
        match &self.data {
            ColumnData::Int64(v) => ScalarValue::Int64(v[row]),
            ColumnData::Float64(v) => ScalarValue::Float64(v[row]),
            ColumnData::Bool(v) => ScalarValue::Bool(v[row]),
            ColumnData::Text(v) => ScalarValue::Text(v[row].clone()),
            ColumnData::Bytes(v) => ScalarValue::Bytes(v[row].clone()),
            ColumnData::Null(_) => ScalarValue::Null,
        }
    }

    /// Converts the column into a `Vec<ScalarValue>`.
    pub fn to_scalars(&self) -> Vec<ScalarValue> {
        (0..self.len()).map(|i| self.get(i)).collect()
    }

    /// Returns a contiguous slice `[offset..offset + len]`.
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        let end = (offset + len).min(self.len());
        let actual_len = end.saturating_sub(offset);
        let validity = self.validity.slice(offset, actual_len);
        let data = match &self.data {
            ColumnData::Int64(v) => ColumnData::Int64(v[offset..end].to_vec()),
            ColumnData::Float64(v) => ColumnData::Float64(v[offset..end].to_vec()),
            ColumnData::Bool(v) => ColumnData::Bool(v[offset..end].to_vec()),
            ColumnData::Text(v) => ColumnData::Text(v[offset..end].to_vec()),
            ColumnData::Bytes(v) => ColumnData::Bytes(v[offset..end].to_vec()),
            ColumnData::Null(_) => ColumnData::Null(actual_len),
        };
        Self {
            name: self.name.clone(),
            data,
            validity,
        }
    }

    /// Materializes a new vector containing only the rows referenced by `selection`.
    pub fn take(&self, selection: &SelectionVector) -> Self {
        let validity = self.validity.take(selection);
        let data = match &self.data {
            ColumnData::Int64(v) => {
                ColumnData::Int64(selection.as_slice().iter().map(|&i| v[i]).collect())
            }
            ColumnData::Float64(v) => {
                ColumnData::Float64(selection.as_slice().iter().map(|&i| v[i]).collect())
            }
            ColumnData::Bool(v) => {
                ColumnData::Bool(selection.as_slice().iter().map(|&i| v[i]).collect())
            }
            ColumnData::Text(v) => {
                ColumnData::Text(selection.as_slice().iter().map(|&i| v[i].clone()).collect())
            }
            ColumnData::Bytes(v) => {
                ColumnData::Bytes(selection.as_slice().iter().map(|&i| v[i].clone()).collect())
            }
            ColumnData::Null(_) => ColumnData::Null(selection.len()),
        };
        Self {
            name: self.name.clone(),
            data,
            validity,
        }
    }

    /// Approximate heap bytes consumed by this column vector.
    pub fn estimated_bytes(&self) -> usize {
        let payload = match &self.data {
            ColumnData::Int64(v) => v.len() * std::mem::size_of::<i64>(),
            ColumnData::Float64(v) => v.len() * std::mem::size_of::<f64>(),
            ColumnData::Bool(v) => v.len(),
            ColumnData::Text(v) => v.iter().map(|s| 24 + s.len()).sum(),
            ColumnData::Bytes(v) => v.iter().map(|b| 24 + b.len()).sum(),
            ColumnData::Null(_) => 0,
        };
        payload + self.validity.estimated_bytes()
    }
}

/// Columnar batch of rows with an optional [`SelectionVector`] for late materialization.
#[derive(Clone, Debug, PartialEq)]
pub struct DataChunk {
    /// Column vectors sharing the same physical row count.
    pub columns: Vec<ColumnVector>,
    /// Optional selection vector marking active rows without copying column buffers.
    pub selection: Option<SelectionVector>,
    /// Physical number of rows in each column vector.
    row_count: usize,
}

impl DataChunk {
    /// Creates a new [`DataChunk`] from column vectors.
    pub fn new(columns: Vec<ColumnVector>) -> Result<Self> {
        let row_count = columns.first().map_or(0, ColumnVector::len);
        for col in &columns {
            if col.len() != row_count {
                return Err(DbError::internal(format!(
                    "column '{}' has {} rows, expected {row_count}",
                    col.name,
                    col.len()
                )));
            }
        }
        Ok(Self {
            columns,
            selection: None,
            row_count,
        })
    }

    /// Creates an empty [`DataChunk`] matching `schema`.
    pub fn empty(schema: &[OutputColumn]) -> Self {
        let columns = schema
            .iter()
            .map(|c| ColumnVector::from_scalars_typed(&c.name, &c.data_type, &[]))
            .collect();
        Self {
            columns,
            selection: None,
            row_count: 0,
        }
    }

    /// Creates a 1-row, 0-column chunk (useful for scalar queries like `SELECT 1 + 1`).
    pub fn single_empty() -> Self {
        Self {
            columns: Vec::new(),
            selection: None,
            row_count: 1,
        }
    }

    /// Converts row-oriented data into a columnar [`DataChunk`].
    pub fn from_rows(schema: &[OutputColumn], rows: &[Vec<ScalarValue>]) -> Result<Self> {
        let num_cols = schema.len();
        let mut columns = Vec::with_capacity(num_cols);
        for (col_idx, col_meta) in schema.iter().enumerate() {
            let mut vals = Vec::with_capacity(rows.len());
            for row in rows {
                vals.push(row.get(col_idx).cloned().unwrap_or(ScalarValue::Null));
            }
            columns.push(ColumnVector::from_scalars_typed(
                &col_meta.name,
                &col_meta.data_type,
                &vals,
            ));
        }
        Ok(Self {
            columns,
            selection: None,
            row_count: rows.len(),
        })
    }

    /// Converts the active rows of this chunk into row-oriented `Vec<Vec<ScalarValue>>`.
    pub fn to_rows(&self) -> Vec<Vec<ScalarValue>> {
        let indices: Vec<usize> = match &self.selection {
            Some(sel) => sel.as_slice().to_vec(),
            None => (0..self.row_count).collect(),
        };
        let mut rows = Vec::with_capacity(indices.len());
        for row_idx in indices {
            let mut row = Vec::with_capacity(self.columns.len());
            for col in &self.columns {
                row.push(col.get(row_idx));
            }
            rows.push(row);
        }
        rows
    }

    /// Returns the number of columns.
    pub fn num_columns(&self) -> usize {
        self.columns.len()
    }

    /// Returns the physical row count (ignoring any selection vector).
    pub fn num_rows(&self) -> usize {
        self.row_count
    }

    /// Returns the active row count (accounting for any selection vector).
    pub fn active_row_count(&self) -> usize {
        match &self.selection {
            Some(sel) => sel.len(),
            None => self.row_count,
        }
    }

    /// Returns `true` if there are zero active rows.
    pub fn is_empty(&self) -> bool {
        self.active_row_count() == 0
    }

    /// Returns a reference to the column at `idx`.
    pub fn column(&self, idx: usize) -> Option<&ColumnVector> {
        self.columns.get(idx)
    }

    /// Looks up a column index by case-insensitive name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Returns a reference to the first column matching `name` (case-insensitive).
    pub fn column_by_name(&self, name: &str) -> Option<&ColumnVector> {
        self.column_index(name).map(|i| &self.columns[i])
    }

    /// Attaches a [`SelectionVector`] without copying column buffers.
    pub fn with_selection(mut self, selection: SelectionVector) -> Self {
        self.selection = Some(selection);
        self
    }

    /// Materializes any attached [`SelectionVector`] into a dense chunk.
    pub fn materialize(&self) -> Self {
        match &self.selection {
            None => self.clone(),
            Some(sel) => Self {
                columns: self.columns.iter().map(|c| c.take(sel)).collect(),
                selection: None,
                row_count: sel.len(),
            },
        }
    }

    /// Returns a contiguous slice `[offset..offset + len]` of active rows.
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        let dense = self.materialize();
        let end = (offset + len).min(dense.row_count);
        let actual_len = end.saturating_sub(offset);
        Self {
            columns: dense
                .columns
                .iter()
                .map(|c| c.slice(offset, actual_len))
                .collect(),
            selection: None,
            row_count: actual_len,
        }
    }

    /// Splits the chunk into batches of at most `batch_size` rows.
    pub fn split_batches(&self, batch_size: usize) -> Vec<Self> {
        let step = batch_size.max(1);
        let dense = self.materialize();
        if dense.row_count == 0 {
            return Vec::new();
        }
        let mut batches = Vec::with_capacity(dense.row_count.div_ceil(step));
        let mut offset = 0;
        while offset < dense.row_count {
            let len = step.min(dense.row_count - offset);
            batches.push(dense.slice(offset, len));
            offset += len;
        }
        batches
    }

    /// Concatenates multiple chunks sharing the same column layout into one chunk.
    pub fn concat(chunks: &[Self], schema: &[OutputColumn]) -> Result<Self> {
        if chunks.is_empty() {
            return Ok(Self::empty(schema));
        }
        let mut all_rows = Vec::new();
        for chunk in chunks {
            all_rows.extend(chunk.to_rows());
        }
        Self::from_rows(schema, &all_rows)
    }

    /// Approximate heap bytes consumed by this chunk.
    pub fn estimated_bytes(&self) -> usize {
        self.columns.iter().map(ColumnVector::estimated_bytes).sum()
    }
}

/// Converts row-oriented tuples into fixed-size columnar [`DataChunk`] batches.
pub fn rows_to_batches(
    schema: &[OutputColumn],
    rows: &[Vec<ScalarValue>],
    batch_size: usize,
) -> Result<Vec<DataChunk>> {
    let step = batch_size.max(1);
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut batches = Vec::with_capacity(rows.len().div_ceil(step));
    for slice in rows.chunks(step) {
        batches.push(DataChunk::from_rows(schema, slice)?);
    }
    Ok(batches)
}

/// Flattens a slice of columnar [`DataChunk`] batches into row-oriented tuples.
pub fn batches_to_rows(batches: &[DataChunk]) -> Vec<Vec<ScalarValue>> {
    let mut rows = Vec::new();
    for batch in batches {
        rows.extend(batch.to_rows());
    }
    rows
}
