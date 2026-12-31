//! Deterministic binary tuple encoder and decoder with NULL bitmap and varlen offsets.

use scrudb_common::{DbError, Result};

/// Size of each fixed-width inline column slot: 1-byte type tag + 8-byte payload/offset.
const INLINE_SLOT_SIZE: usize = 9;

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT64: u8 = 2;
const TAG_FLOAT64: u8 = 3;
const TAG_TEXT: u8 = 4;
const TAG_BYTES: u8 = 5;

/// Typed column value stored inside a [`Tuple`].
#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int64(i64),
    /// 64-bit IEEE-754 floating-point number.
    Float64(f64),
    /// UTF-8 text string.
    Text(String),
    /// Arbitrary binary byte string.
    Bytes(Vec<u8>),
}

/// Ordered sequence of [`Datum`] values with a deterministic binary encoding.
///
/// Binary layout:
/// - `col_count: u16` (little-endian)
/// - `null_bitmap: ceil(col_count / 8)` bytes (bit `i = 1` indicates `NULL`)
/// - `inline_slots: col_count * 9` bytes (`[tag: u8][payload: 8 bytes LE]`)
///   - Fixed-width values (`Bool`, `Int64`, `Float64`) are stored inline.
///   - Variable-length values (`Text`, `Bytes`) store `(offset: u32 LE, len: u32 LE)`
///     pointing to a length-prefixed entry `[len: u32 LE][bytes...]` in `varlen_area`.
/// - `varlen_area`: concatenated length-prefixed variable-length payloads.
#[derive(Clone, Debug, PartialEq)]
pub struct Tuple {
    values: Vec<Datum>,
}

impl Tuple {
    /// Creates a new [`Tuple`] from a vector of [`Datum`] values.
    pub fn new(values: Vec<Datum>) -> Self {
        Self { values }
    }

    /// Returns a slice of all column values.
    pub fn values(&self) -> &[Datum] {
        &self.values
    }

    /// Consumes the tuple and returns its underlying [`Datum`] vector.
    pub fn into_values(self) -> Vec<Datum> {
        self.values
    }

    /// Returns the number of columns in the tuple.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Returns `true` if the tuple has zero columns.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns a reference to the column at `index`.
    pub fn get(&self, index: usize) -> Option<&Datum> {
        self.values.get(index)
    }

    /// Encodes the tuple into a deterministic binary representation.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let col_count = self.values.len();
        if col_count > u16::MAX as usize {
            return Err(DbError::invalid_input(format!(
                "tuple exceeds maximum column count ({col_count} > {})",
                u16::MAX
            )));
        }

        let bitmap_len = col_count.div_ceil(8);
        let slots_start = 2 + bitmap_len;
        let varlen_start = slots_start + col_count * INLINE_SLOT_SIZE;

        let mut buf = vec![0u8; varlen_start];
        buf[..2].copy_from_slice(&(col_count as u16).to_le_bytes());

        for (i, datum) in self.values.iter().enumerate() {
            let slot_pos = slots_start + i * INLINE_SLOT_SIZE;
            match datum {
                Datum::Null => {
                    buf[2 + (i / 8)] |= 1 << (i % 8);
                    buf[slot_pos] = TAG_NULL;
                }
                Datum::Bool(v) => {
                    buf[slot_pos] = TAG_BOOL;
                    buf[slot_pos + 1] = u8::from(*v);
                }
                Datum::Int64(v) => {
                    buf[slot_pos] = TAG_INT64;
                    buf[slot_pos + 1..slot_pos + 9].copy_from_slice(&v.to_le_bytes());
                }
                Datum::Float64(v) => {
                    buf[slot_pos] = TAG_FLOAT64;
                    buf[slot_pos + 1..slot_pos + 9].copy_from_slice(&v.to_le_bytes());
                }
                Datum::Text(s) => {
                    let bytes = s.as_bytes();
                    let offset = u32::try_from(buf.len()).map_err(|_| {
                        DbError::invalid_input("tuple varlen area exceeds u32 offset limit")
                    })?;
                    let len = u32::try_from(bytes.len()).map_err(|_| {
                        DbError::invalid_input("text value exceeds u32 length limit")
                    })?;
                    buf[slot_pos] = TAG_TEXT;
                    buf[slot_pos + 1..slot_pos + 5].copy_from_slice(&offset.to_le_bytes());
                    buf[slot_pos + 5..slot_pos + 9].copy_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(bytes);
                }
                Datum::Bytes(bytes) => {
                    let offset = u32::try_from(buf.len()).map_err(|_| {
                        DbError::invalid_input("tuple varlen area exceeds u32 offset limit")
                    })?;
                    let len = u32::try_from(bytes.len()).map_err(|_| {
                        DbError::invalid_input("bytes value exceeds u32 length limit")
                    })?;
                    buf[slot_pos] = TAG_BYTES;
                    buf[slot_pos + 1..slot_pos + 5].copy_from_slice(&offset.to_le_bytes());
                    buf[slot_pos + 5..slot_pos + 9].copy_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(bytes);
                }
            }
        }

        Ok(buf)
    }

    /// Decodes a [`Tuple`] from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 2 {
            return Err(DbError::data_corrupted("tuple header truncated"));
        }
        let col_count = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        let bitmap_len = col_count.div_ceil(8);
        let slots_start = 2 + bitmap_len;
        let varlen_start = slots_start + col_count * INLINE_SLOT_SIZE;

        if bytes.len() < varlen_start {
            return Err(DbError::data_corrupted("tuple inline slots truncated"));
        }

        let mut values = Vec::with_capacity(col_count);
        for i in 0..col_count {
            let is_null = (bytes[2 + (i / 8)] & (1 << (i % 8))) != 0;
            let slot_pos = slots_start + i * INLINE_SLOT_SIZE;
            let tag = bytes[slot_pos];

            if is_null {
                if tag != TAG_NULL {
                    return Err(DbError::data_corrupted(format!(
                        "tuple column {i} marked NULL but tag is {tag}"
                    )));
                }
                values.push(Datum::Null);
                continue;
            }

            match tag {
                TAG_BOOL => {
                    let b = match bytes[slot_pos + 1] {
                        0 => false,
                        1 => true,
                        other => {
                            return Err(DbError::data_corrupted(format!(
                                "invalid bool byte {other} in tuple column {i}"
                            )));
                        }
                    };
                    values.push(Datum::Bool(b));
                }
                TAG_INT64 => {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&bytes[slot_pos + 1..slot_pos + 9]);
                    values.push(Datum::Int64(i64::from_le_bytes(raw)));
                }
                TAG_FLOAT64 => {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&bytes[slot_pos + 1..slot_pos + 9]);
                    values.push(Datum::Float64(f64::from_le_bytes(raw)));
                }
                TAG_TEXT | TAG_BYTES => {
                    let offset = u32::from_le_bytes([
                        bytes[slot_pos + 1],
                        bytes[slot_pos + 2],
                        bytes[slot_pos + 3],
                        bytes[slot_pos + 4],
                    ]) as usize;
                    let len = u32::from_le_bytes([
                        bytes[slot_pos + 5],
                        bytes[slot_pos + 6],
                        bytes[slot_pos + 7],
                        bytes[slot_pos + 8],
                    ]) as usize;

                    if offset < varlen_start || offset + 4 + len > bytes.len() {
                        return Err(DbError::data_corrupted(format!(
                            "varlen slice out of bounds in tuple column {i}"
                        )));
                    }
                    let prefix_len = u32::from_le_bytes([
                        bytes[offset],
                        bytes[offset + 1],
                        bytes[offset + 2],
                        bytes[offset + 3],
                    ]) as usize;
                    if prefix_len != len {
                        return Err(DbError::data_corrupted(format!(
                            "varlen length prefix mismatch in tuple column {i}"
                        )));
                    }
                    let payload = &bytes[offset + 4..offset + 4 + len];
                    if tag == TAG_TEXT {
                        let s = String::from_utf8(payload.to_vec()).map_err(|_| {
                            DbError::data_corrupted(format!("invalid UTF-8 in text column {i}"))
                        })?;
                        values.push(Datum::Text(s));
                    } else {
                        values.push(Datum::Bytes(payload.to_vec()));
                    }
                }
                other => {
                    return Err(DbError::data_corrupted(format!(
                        "unknown datum tag {other} in tuple column {i}"
                    )));
                }
            }
        }

        Ok(Self { values })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip_all_types() {
        let tuple = Tuple::new(vec![
            Datum::Null,
            Datum::Bool(true),
            Datum::Bool(false),
            Datum::Int64(-9_876_543_210),
            Datum::Float64(std::f64::consts::PI),
            Datum::Text("hello scrudb!".to_string()),
            Datum::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            Datum::Null,
            Datum::Text(String::new()),
            Datum::Bytes(Vec::new()),
        ]);

        let encoded1 = tuple.encode().unwrap();
        let encoded2 = tuple.encode().unwrap();
        assert_eq!(encoded1, encoded2, "encoding must be deterministic");

        let decoded = Tuple::decode(&encoded1).unwrap();
        assert_eq!(decoded, tuple);
    }

    #[test]
    fn empty_tuple_round_trip() {
        let tuple = Tuple::new(Vec::new());
        let encoded = tuple.encode().unwrap();
        assert_eq!(encoded.len(), 2);
        assert_eq!(Tuple::decode(&encoded).unwrap(), tuple);
    }

    #[test]
    fn decode_rejects_corrupted_tuple() {
        let tuple = Tuple::new(vec![Datum::Text("abc".to_string())]);
        let mut encoded = tuple.encode().unwrap();
        encoded.pop();
        assert!(Tuple::decode(&encoded).is_err());
    }
}
