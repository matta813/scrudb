//! Hybrid transactional/analytical processing (HTAP), external file scans,
//! compact columnar cold-tier segments, and time-based partition retention.
//!
//! Covers Milestone M11 issues #134 (CSV/JSONL direct read/write), #135 (cold
//! columnar segment compression & pruning), and #136 (time-partition policies).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use scrudb_common::{DbError, Result};

use crate::batch::{ScalarValue, ValueKey, cmp_scalar};

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;

/// Reads a CSV file into header names and typed [`ScalarValue`] rows.
///
/// Supports RFC 4180 quoted fields, escaped quotes (`""`), and CRLF/LF line endings.
pub fn read_csv_file(path: impl AsRef<Path>) -> Result<(Vec<String>, Vec<Vec<ScalarValue>>)> {
    let content = fs::read_to_string(path.as_ref())?;
    parse_csv_str(&content)
}

/// Writes header names and [`ScalarValue`] rows to a CSV file.
pub fn write_csv_file(
    path: impl AsRef<Path>,
    headers: &[String],
    rows: &[Vec<ScalarValue>],
) -> Result<()> {
    let mut out = String::new();
    for (idx, h) in headers.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        push_csv_field(&mut out, h);
    }
    out.push('\n');

    for row in rows {
        for (idx, val) in row.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            if !val.is_null() {
                push_csv_field(&mut out, &val.to_display_string());
            }
        }
        out.push('\n');
    }

    fs::write(path.as_ref(), out)?;
    Ok(())
}

/// Reads a JSON Lines (JSONL) file containing one JSON object per non-empty line.
///
/// Returns the ordered union of discovered field names and the corresponding row matrix,
/// filling missing fields with [`ScalarValue::Null`].
pub fn read_json_file(path: impl AsRef<Path>) -> Result<(Vec<String>, Vec<Vec<ScalarValue>>)> {
    let content = fs::read_to_string(path.as_ref())?;
    parse_jsonl_str(&content)
}

fn push_csv_field(out: &mut String, field: &str) {
    if field.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

fn parse_csv_str(input: &str) -> Result<(Vec<String>, Vec<Vec<ScalarValue>>)> {
    let records = parse_csv_records(input)?;
    let Some((header, data)) = records.split_first() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let rows = data
        .iter()
        .map(|rec| rec.iter().map(|f| parse_scalar_token(f)).collect())
        .collect();
    Ok((header.clone(), rows))
}

fn parse_csv_records(input: &str) -> Result<Vec<Vec<String>>> {
    let mut records = Vec::new();
    let mut current_row = Vec::new();
    let mut current_field = String::new();
    let mut chars = input.chars().peekable();
    let mut in_quotes = false;
    let mut saw_any = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current_field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current_field.push(ch);
            }
        } else {
            match ch {
                '"' if current_field.is_empty() => {
                    in_quotes = true;
                    saw_any = true;
                }
                ',' => {
                    current_row.push(std::mem::take(&mut current_field));
                    saw_any = true;
                }
                '\n' => {
                    if saw_any || !current_field.is_empty() || !current_row.is_empty() {
                        current_row.push(std::mem::take(&mut current_field));
                        records.push(std::mem::take(&mut current_row));
                    }
                    saw_any = false;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if saw_any || !current_field.is_empty() || !current_row.is_empty() {
                        current_row.push(std::mem::take(&mut current_field));
                        records.push(std::mem::take(&mut current_row));
                    }
                    saw_any = false;
                }
                other => {
                    current_field.push(other);
                    saw_any = true;
                }
            }
        }
    }

    if in_quotes {
        return Err(DbError::invalid_input("unterminated quoted CSV field"));
    }
    if saw_any || !current_field.is_empty() || !current_row.is_empty() {
        current_row.push(current_field);
        records.push(current_row);
    }

    Ok(records)
}

fn parse_scalar_token(raw: &str) -> ScalarValue {
    if raw.is_empty() || raw.eq_ignore_ascii_case("null") {
        ScalarValue::Null
    } else if raw.eq_ignore_ascii_case("true") {
        ScalarValue::Bool(true)
    } else if raw.eq_ignore_ascii_case("false") {
        ScalarValue::Bool(false)
    } else if let Ok(i) = raw.parse::<i64>() {
        ScalarValue::Int64(i)
    } else if let Ok(f) = raw.parse::<f64>() {
        ScalarValue::Float64(f)
    } else {
        ScalarValue::Text(raw.to_string())
    }
}

fn parse_jsonl_str(input: &str) -> Result<(Vec<String>, Vec<Vec<ScalarValue>>)> {
    let mut headers = Vec::new();
    let mut header_index: HashMap<String, usize> = HashMap::new();
    let mut objects: Vec<Vec<(usize, ScalarValue)>> = Vec::new();

    for (line_no, line) in input.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parser = JsonParser::new(trimmed);
        let obj = parser.parse_object().map_err(|e| {
            DbError::invalid_input(format!("JSONL line {}: {}", line_no + 1, e.message()))
        })?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(DbError::invalid_input(format!(
                "JSONL line {}: trailing characters",
                line_no + 1
            )));
        }

        let mut indexed = Vec::with_capacity(obj.len());
        for (k, v) in obj {
            let idx = if let Some(&existing) = header_index.get(&k) {
                existing
            } else {
                let idx = headers.len();
                headers.push(k.clone());
                header_index.insert(k, idx);
                idx
            };
            indexed.push((idx, v));
        }
        objects.push(indexed);
    }

    let width = headers.len();
    let rows = objects
        .into_iter()
        .map(|pairs| {
            let mut row = vec![ScalarValue::Null; width];
            for (idx, val) in pairs {
                row[idx] = val;
            }
            row
        })
        .collect();

    Ok((headers, rows))
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(DbError::invalid_input(format!(
                "expected '{}' at byte {}",
                expected as char, self.pos
            ))),
        }
    }

    fn parse_object(&mut self) -> Result<Vec<(String, ScalarValue)>> {
        self.skip_ws();
        self.expect_byte(b'{')?;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(entries);
        }

        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            self.skip_ws();
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(entries);
                }
                _ => {
                    return Err(DbError::invalid_input(format!(
                        "expected ',' or '}}' at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_value(&mut self) -> Result<ScalarValue> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => Ok(ScalarValue::Text(self.parse_string()?)),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(ScalarValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(ScalarValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(ScalarValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(DbError::invalid_input(format!(
                "unsupported JSON token '{}' at byte {}",
                other as char, self.pos
            ))),
            None => Err(DbError::invalid_input("unexpected end of JSON input")),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(DbError::invalid_input(format!(
                "invalid JSON literal at byte {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self
                        .peek()
                        .ok_or_else(|| DbError::invalid_input("unterminated JSON escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0C'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => {
                            return Err(DbError::invalid_input(format!(
                                "unsupported JSON escape '\\{}'",
                                esc as char
                            )));
                        }
                    }
                }
                _ => {
                    // Preserve UTF-8 cleanly by stepping back and reading the char slice.
                    let start = self.pos - 1;
                    let s = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|_| DbError::invalid_input("invalid UTF-8 in JSON string"))?;
                    let ch = s
                        .chars()
                        .next()
                        .ok_or_else(|| DbError::invalid_input("empty UTF-8 slice"))?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(DbError::invalid_input("unterminated JSON string"))
    }

    fn parse_number(&mut self) -> Result<ScalarValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let token = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| DbError::invalid_input("invalid JSON number"))?;
        if is_float {
            let f = token
                .parse::<f64>()
                .map_err(|_| DbError::invalid_input(format!("invalid float '{token}'")))?;
            Ok(ScalarValue::Float64(f))
        } else {
            let i = token
                .parse::<i64>()
                .map_err(|_| DbError::invalid_input(format!("invalid integer '{token}'")))?;
            Ok(ScalarValue::Int64(i))
        }
    }
}

/// Physical storage encoding used for a single cold-tier column.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnEncoding {
    /// Uncompressed column vector.
    Plain(Vec<ScalarValue>),
    /// Dictionary-encoded column vector with `u32` dictionary codes.
    Dictionary {
        /// Unique dictionary entries.
        dict: Vec<ScalarValue>,
        /// Index into `dict` for each row.
        indices: Vec<u32>,
    },
    /// Run-length encoded column vector.
    Rle {
        /// Distinct run values.
        values: Vec<ScalarValue>,
        /// Run lengths corresponding to each entry in `values`.
        runs: Vec<u32>,
    },
}

/// Zone-map and dictionary metadata summary for predicate pushdown / segment pruning.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSummary {
    /// Column name.
    pub name: String,
    /// Number of SQL `NULL` values in this segment column.
    pub null_count: usize,
    /// Number of distinct values (including `NULL` if present).
    pub distinct_count: usize,
    /// Minimum non-null value in the column.
    pub min_value: Option<ScalarValue>,
    /// Maximum non-null value in the column.
    pub max_value: Option<ScalarValue>,
    /// Dictionary values when cardinality is low enough for fast equality pruning.
    pub dictionary: Option<Vec<ScalarValue>>,
}

/// Encoded cold-tier column paired with its [`ColumnSummary`].
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSegment {
    /// Summary statistics used for segment pruning.
    pub summary: ColumnSummary,
    /// Physical column encoding.
    pub encoding: ColumnEncoding,
}

/// Immutable, compressed columnar cold-tier segment with zone-map statistics.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnarSegment {
    row_count: usize,
    columns: Vec<ColumnSegment>,
    name_to_idx: HashMap<String, usize>,
}

impl ColumnarSegment {
    /// Builds a compressed [`ColumnarSegment`] from row-oriented data.
    ///
    /// Automatically selects RLE when runs are compact, dictionary encoding for
    /// low-cardinality columns, and plain encoding otherwise.
    pub fn from_rows(col_names: &[String], rows: &[Vec<ScalarValue>]) -> Result<Self> {
        let mut columns = Vec::with_capacity(col_names.len());
        let mut name_to_idx = HashMap::with_capacity(col_names.len());

        for (col_idx, name) in col_names.iter().enumerate() {
            let mut vals = Vec::with_capacity(rows.len());
            for row in rows {
                let cell = row.get(col_idx).ok_or_else(|| {
                    DbError::invalid_input(format!(
                        "row length {} shorter than column index {col_idx}",
                        row.len()
                    ))
                })?;
                vals.push(cell.clone());
            }
            let seg = encode_column(name.clone(), vals);
            name_to_idx.insert(name.to_ascii_lowercase(), col_idx);
            columns.push(seg);
        }

        Ok(Self {
            row_count: rows.len(),
            columns,
            name_to_idx,
        })
    }

    /// Returns the number of rows in this segment.
    pub fn row_count(&self) -> usize {
        self.row_count
    }

    /// Returns the number of columns in this segment.
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Returns all encoded columns.
    pub fn columns(&self) -> &[ColumnSegment] {
        &self.columns
    }

    /// Returns the [`ColumnSummary`] for `col_name`, if present.
    pub fn summary(&self, col_name: &str) -> Option<&ColumnSummary> {
        let idx = *self.name_to_idx.get(&col_name.to_ascii_lowercase())?;
        Some(&self.columns[idx].summary)
    }

    /// Returns the column index for `col_name`, if present.
    pub fn column_index(&self, col_name: &str) -> Option<usize> {
        self.name_to_idx
            .get(&col_name.to_ascii_lowercase())
            .copied()
    }

    /// Returns `true` if no row in this segment can fall within `[low, high]`.
    pub fn can_prune_range(
        &self,
        col_name: &str,
        low: Option<&ScalarValue>,
        high: Option<&ScalarValue>,
    ) -> bool {
        let Some(summary) = self.summary(col_name) else {
            return false;
        };
        let (Some(min_v), Some(max_v)) = (&summary.min_value, &summary.max_value) else {
            return low.is_some() || high.is_some();
        };
        if let Some(lo) = low
            && max_v.sql_cmp(lo) == Some(Ordering::Less)
        {
            return true;
        }
        if let Some(hi) = high
            && min_v.sql_cmp(hi) == Some(Ordering::Greater)
        {
            return true;
        }
        false
    }

    /// Returns `true` if no row in this segment can equal `target`.
    pub fn can_prune_eq(&self, col_name: &str, target: &ScalarValue) -> bool {
        let Some(summary) = self.summary(col_name) else {
            return false;
        };
        if target.is_null() {
            return summary.null_count == 0;
        }
        if let Some(dict) = &summary.dictionary {
            return !dict.iter().any(|v| v == target);
        }
        self.can_prune_range(col_name, Some(target), Some(target))
    }

    /// Materializes a single column back to row-order [`ScalarValue`]s.
    pub fn decode_column(&self, col_idx: usize) -> Result<Vec<ScalarValue>> {
        let col = self
            .columns
            .get(col_idx)
            .ok_or_else(|| DbError::undefined_column(format!("column index {col_idx} invalid")))?;
        let out = match &col.encoding {
            ColumnEncoding::Plain(values) => values.clone(),
            ColumnEncoding::Dictionary { dict, indices } => indices
                .iter()
                .map(|&idx| dict[idx as usize].clone())
                .collect(),
            ColumnEncoding::Rle { values, runs } => {
                let mut decoded = Vec::with_capacity(self.row_count);
                for (val, &run) in values.iter().zip(runs.iter()) {
                    for _ in 0..run {
                        decoded.push(val.clone());
                    }
                }
                decoded
            }
        };
        Ok(out)
    }

    /// Materializes the entire segment back into row-oriented tuples.
    pub fn decode_rows(&self) -> Result<Vec<Vec<ScalarValue>>> {
        let cols: Vec<Vec<ScalarValue>> = (0..self.columns.len())
            .map(|i| self.decode_column(i))
            .collect::<Result<_>>()?;
        let mut rows = vec![Vec::with_capacity(self.columns.len()); self.row_count];
        for col in cols {
            for (row_idx, val) in col.into_iter().enumerate() {
                rows[row_idx].push(val);
            }
        }
        Ok(rows)
    }
}

fn encode_column(name: String, values: Vec<ScalarValue>) -> ColumnSegment {
    let mut null_count = 0usize;
    let mut min_value: Option<ScalarValue> = None;
    let mut max_value: Option<ScalarValue> = None;
    let mut dict: Vec<ScalarValue> = Vec::new();
    let mut dict_map: HashMap<ValueKey, u32> = HashMap::new();
    let mut indices: Vec<u32> = Vec::with_capacity(values.len());

    let mut rle_values: Vec<ScalarValue> = Vec::new();
    let mut rle_runs: Vec<u32> = Vec::new();

    for val in &values {
        if val.is_null() {
            null_count += 1;
        } else {
            if min_value
                .as_ref()
                .is_none_or(|m| cmp_scalar(val, m, false) == Ordering::Less)
            {
                min_value = Some(val.clone());
            }
            if max_value
                .as_ref()
                .is_none_or(|m| cmp_scalar(val, m, false) == Ordering::Greater)
            {
                max_value = Some(val.clone());
            }
        }

        let key = val.to_key();
        let code = if let Some(&existing) = dict_map.get(&key) {
            existing
        } else {
            let code = dict.len() as u32;
            dict.push(val.clone());
            dict_map.insert(key, code);
            code
        };
        indices.push(code);

        if let Some(last) = rle_values.last()
            && last == val
        {
            *rle_runs.last_mut().expect("rle runs aligned") += 1;
        } else {
            rle_values.push(val.clone());
            rle_runs.push(1);
        }
    }

    let distinct_count = dict.len();
    let summary_dict = if !values.is_empty() && distinct_count <= 64 {
        Some(dict.clone())
    } else {
        None
    };

    let encoding = if !values.is_empty() && rle_values.len() * 2 < values.len() {
        ColumnEncoding::Rle {
            values: rle_values,
            runs: rle_runs,
        }
    } else if !values.is_empty() && distinct_count <= values.len() / 2 {
        ColumnEncoding::Dictionary { dict, indices }
    } else {
        ColumnEncoding::Plain(values)
    };

    ColumnSegment {
        summary: ColumnSummary {
            name,
            null_count,
            distinct_count,
            min_value,
            max_value,
            dictionary: summary_dict,
        },
        encoding,
    }
}

/// Result of a transparent hot + cold [`unified_scan`].
#[derive(Clone, Debug, PartialEq)]
pub struct UnifiedScanResult {
    /// Matching rows combined from the hot tier and non-pruned cold segments.
    pub rows: Vec<Vec<ScalarValue>>,
    /// Number of cold segments decoded and scanned.
    pub segments_scanned: usize,
    /// Number of cold segments skipped via min/max zone-map pruning.
    pub segments_pruned: usize,
}

/// Transparently scans hot row-oriented tuples alongside compressed cold [`ColumnarSegment`]s,
/// pruning cold segments whose zone maps cannot intersect `[low, high]`.
pub fn unified_scan(
    hot_rows: &[Vec<ScalarValue>],
    cold_segments: &[ColumnarSegment],
    col_name: &str,
    col_idx: usize,
    low: Option<&ScalarValue>,
    high: Option<&ScalarValue>,
) -> Result<UnifiedScanResult> {
    let mut rows = Vec::new();
    for row in hot_rows {
        if row_matches_range(row, col_idx, low, high) {
            rows.push(row.clone());
        }
    }

    let mut segments_scanned = 0usize;
    let mut segments_pruned = 0usize;
    for seg in cold_segments {
        if seg.can_prune_range(col_name, low, high) {
            segments_pruned += 1;
            continue;
        }
        segments_scanned += 1;
        let idx = seg.column_index(col_name).unwrap_or(col_idx);
        for row in seg.decode_rows()? {
            if row_matches_range(&row, idx, low, high) {
                rows.push(row);
            }
        }
    }

    Ok(UnifiedScanResult {
        rows,
        segments_scanned,
        segments_pruned,
    })
}

fn row_matches_range(
    row: &[ScalarValue],
    col_idx: usize,
    low: Option<&ScalarValue>,
    high: Option<&ScalarValue>,
) -> bool {
    let Some(val) = row.get(col_idx) else {
        return false;
    };
    if val.is_null() {
        return low.is_none() && high.is_none();
    }
    if let Some(lo) = low
        && val.sql_cmp(lo) == Some(Ordering::Less)
    {
        return false;
    }
    if let Some(hi) = high
        && val.sql_cmp(hi) == Some(Ordering::Greater)
    {
        return false;
    }
    true
}

/// Time-bucketing granularity for [`TimePartitionPolicy`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionGranularity {
    /// One partition per UTC hour (`<prefix>_YYYY_MM_DD_HH`).
    Hourly,
    /// One partition per UTC day (`<prefix>_YYYY_MM_DD`).
    Daily,
    /// One partition per UTC month (`<prefix>_YYYY_MM`).
    Monthly,
}

/// Policy for time-partitioned table naming and retention expiration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimePartitionPolicy {
    /// Base table prefix used in generated partition names.
    pub table_prefix: String,
    /// Bucket granularity.
    pub granularity: PartitionGranularity,
}

impl TimePartitionPolicy {
    /// Creates a new [`TimePartitionPolicy`].
    pub fn new(table_prefix: impl Into<String>, granularity: PartitionGranularity) -> Self {
        Self {
            table_prefix: table_prefix.into(),
            granularity,
        }
    }

    /// Returns the deterministic UTC partition name containing `ts_ms`.
    pub fn bucket_name(&self, ts_ms: u64) -> String {
        let days = (ts_ms / MS_PER_DAY) as i64;
        let (year, month, day) = civil_from_days(days);
        match self.granularity {
            PartitionGranularity::Hourly => {
                let hour = (ts_ms % MS_PER_DAY) / MS_PER_HOUR;
                format!(
                    "{}_{:04}_{:02}_{:02}_{:02}",
                    self.table_prefix, year, month, day, hour
                )
            }
            PartitionGranularity::Daily => {
                format!("{}_{:04}_{:02}_{:02}", self.table_prefix, year, month, day)
            }
            PartitionGranularity::Monthly => {
                format!("{}_{:04}_{:02}", self.table_prefix, year, month)
            }
        }
    }

    /// Returns all partition names from `existing` whose entire time bucket is older
    /// than `now_ms.saturating_sub(retention_ms)`.
    pub fn expired_partitions(
        &self,
        existing: &[String],
        now_ms: u64,
        retention_ms: u64,
    ) -> Vec<String> {
        let cutoff = now_ms.saturating_sub(retention_ms);
        existing
            .iter()
            .filter(|name| self.bucket_end_ms(name).is_some_and(|end| end <= cutoff))
            .cloned()
            .collect()
    }

    fn bucket_end_ms(&self, name: &str) -> Option<u64> {
        let suffix = name.strip_prefix(&self.table_prefix)?.strip_prefix('_')?;
        let parts: Vec<&str> = suffix.split('_').collect();
        match (self.granularity, parts.as_slice()) {
            (PartitionGranularity::Hourly, [y, m, d, h]) => {
                let days = days_from_civil(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)?;
                let hour: u64 = h.parse().ok()?;
                if hour > 23 {
                    return None;
                }
                Some((days as u64) * MS_PER_DAY + (hour + 1) * MS_PER_HOUR)
            }
            (PartitionGranularity::Daily, [y, m, d]) => {
                let days = days_from_civil(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)?;
                Some(((days + 1) as u64) * MS_PER_DAY)
            }
            (PartitionGranularity::Monthly, [y, m]) => {
                let year: i64 = y.parse().ok()?;
                let month: u32 = m.parse().ok()?;
                if !(1..=12).contains(&month) {
                    return None;
                }
                let (next_y, next_m) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                let days = days_from_civil(next_y, next_m, 1)?;
                Some((days as u64) * MS_PER_DAY)
            }
            _ => None,
        }
    }
}

/// Converts days since Unix epoch (1970-01-01) to UTC `(year, month, day)`.
///
/// Uses Howard Hinnant's branchless Gregorian calendar algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Converts UTC `(year, month, day)` to non-negative days since Unix epoch.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    (days >= 0).then_some(days)
}
