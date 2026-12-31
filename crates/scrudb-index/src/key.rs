//! Order-preserving binary key encoding for composite index keys.

use scrudb_common::{DbError, Result};
use scrudb_storage::Datum;

/// Sort direction for an indexed key column.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SortOrder {
    /// Ascending order (smallest values first).
    Asc,
    /// Descending order (largest values first).
    Desc,
}

/// Placement of SQL `NULL` values within an indexed key column.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum NullsOrder {
    /// `NULL` values sort before all non-null values.
    NullsFirst,
    /// `NULL` values sort after all non-null values.
    NullsLast,
}

/// Encoding specification for a single column in a composite index key.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct KeyColumnSpec {
    /// Sort direction (`ASC` or `DESC`).
    pub order: SortOrder,
    /// `NULL` ordering (`NULLS FIRST` or `NULLS LAST`).
    pub nulls: NullsOrder,
}

impl KeyColumnSpec {
    /// Creates a specification with explicit sort direction and null placement.
    pub const fn new(order: SortOrder, nulls: NullsOrder) -> Self {
        Self { order, nulls }
    }

    /// Ascending order with PostgreSQL default `NULLS LAST`.
    pub const fn asc() -> Self {
        Self {
            order: SortOrder::Asc,
            nulls: NullsOrder::NullsLast,
        }
    }

    /// Descending order with PostgreSQL default `NULLS FIRST`.
    pub const fn desc() -> Self {
        Self {
            order: SortOrder::Desc,
            nulls: NullsOrder::NullsFirst,
        }
    }
}

/// Byte-comparable encoded representation of a single or composite index key.
///
/// Standard lexicographical comparison on the underlying bytes matches the
/// configured [`SortOrder`] and [`NullsOrder`] of every column.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct EncodedKey(Vec<u8>);

impl EncodedKey {
    /// Wraps already-encoded bytes as an [`EncodedKey`].
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Returns the raw encoded byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consumes the key and returns the raw encoded bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// Returns the length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the encoded key has zero bytes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Marker byte emitted for `NULL` values under `NULLS FIRST`.
const NULL_FIRST_MARKER: u8 = 0x00;
/// Marker byte emitted for non-null values (strictly between null markers).
const NON_NULL_MARKER: u8 = 0x80;
/// Marker byte emitted for `NULL` values under `NULLS LAST`.
const NULL_LAST_MARKER: u8 = 0xFF;

const TYPE_TAG_BOOL: u8 = 1;
const TYPE_TAG_INT64: u8 = 2;
const TYPE_TAG_FLOAT64: u8 = 3;
const TYPE_TAG_TEXT: u8 = 4;
const TYPE_TAG_BYTES: u8 = 5;

/// Order-preserving encoder for single and composite [`Datum`] keys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyEncoder {
    specs: Vec<KeyColumnSpec>,
}

impl KeyEncoder {
    /// Creates a new [`KeyEncoder`] with the given per-column specifications.
    pub fn new(specs: Vec<KeyColumnSpec>) -> Self {
        Self { specs }
    }

    /// Creates an encoder with `count` ascending (`NULLS LAST`) columns.
    pub fn asc(count: usize) -> Self {
        Self {
            specs: vec![KeyColumnSpec::asc(); count],
        }
    }

    /// Returns the column specifications.
    pub fn specs(&self) -> &[KeyColumnSpec] {
        &self.specs
    }

    /// Returns the number of columns expected by this encoder.
    pub fn column_count(&self) -> usize {
        self.specs.len()
    }

    /// Encodes a full key matching all configured columns.
    pub fn encode(&self, values: &[Datum]) -> Result<EncodedKey> {
        if values.len() != self.specs.len() {
            return Err(DbError::invalid_input(format!(
                "key arity mismatch: expected {} columns, got {}",
                self.specs.len(),
                values.len()
            )));
        }
        self.encode_inner(values)
    }

    /// Encodes a leading prefix of columns for prefix/range lookups.
    pub fn encode_prefix(&self, values: &[Datum]) -> Result<EncodedKey> {
        if values.len() > self.specs.len() {
            return Err(DbError::invalid_input(format!(
                "key prefix too long: expected at most {} columns, got {}",
                self.specs.len(),
                values.len()
            )));
        }
        self.encode_inner(values)
    }

    /// Convenience helper for encoding a single [`Datum`] using the first column spec.
    pub fn encode_single(&self, value: &Datum) -> Result<EncodedKey> {
        self.encode(std::slice::from_ref(value))
    }

    /// Returns `true` if any datum in `values` is [`Datum::Null`].
    pub fn has_null(values: &[Datum]) -> bool {
        values.iter().any(|v| matches!(v, Datum::Null))
    }

    fn encode_inner(&self, values: &[Datum]) -> Result<EncodedKey> {
        let mut out = Vec::with_capacity(values.len() * 10);
        for (spec, datum) in self.specs.iter().zip(values.iter()) {
            encode_column(&mut out, *spec, datum);
        }
        Ok(EncodedKey(out))
    }
}

fn encode_column(out: &mut Vec<u8>, spec: KeyColumnSpec, datum: &Datum) {
    if matches!(datum, Datum::Null) {
        let marker = match spec.nulls {
            NullsOrder::NullsFirst => NULL_FIRST_MARKER,
            NullsOrder::NullsLast => NULL_LAST_MARKER,
        };
        out.push(marker);
        return;
    }

    out.push(NON_NULL_MARKER);
    let payload_start = out.len();

    match datum {
        Datum::Null => unreachable!("handled above"),
        Datum::Bool(b) => {
            out.push(TYPE_TAG_BOOL);
            out.push(u8::from(*b));
        }
        Datum::Int64(v) => {
            out.push(TYPE_TAG_INT64);
            let ordered = (*v as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Datum::Float64(v) => {
            out.push(TYPE_TAG_FLOAT64);
            let normalized = if v.is_nan() {
                f64::NAN
            } else if *v == 0.0 {
                0.0
            } else {
                *v
            };
            let bits = normalized.to_bits();
            let ordered = if bits & (1u64 << 63) != 0 {
                !bits
            } else {
                bits ^ (1u64 << 63)
            };
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Datum::Text(s) => {
            out.push(TYPE_TAG_TEXT);
            encode_escaped_bytes(out, s.as_bytes());
        }
        Datum::Bytes(b) => {
            out.push(TYPE_TAG_BYTES);
            encode_escaped_bytes(out, b);
        }
    }

    if spec.order == SortOrder::Desc {
        for byte in &mut out[payload_start..] {
            *byte = !*byte;
        }
    }
}

/// Byte-stuffs arbitrary byte slices so they remain lexicographically ordered
/// and self-terminating inside composite keys.
fn encode_escaped_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}
