//! Streaming COPY row parser and formatter for CSV, TSV, and JSONL formats.

use scrudb_common::{DbError, Result};

/// Supported COPY data formats.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyFormat {
    /// Comma-separated values (RFC 4180 quoting).
    Csv,
    /// Tab-separated values with backslash escaping.
    Tsv,
    /// Newline-delimited JSON rows (arrays without header, objects with header).
    Jsonl,
}

/// Configuration options for COPY parsing and formatting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyOptions {
    /// Data encoding format.
    pub format: CopyFormat,
    /// Whether the stream includes a header row.
    pub header: bool,
    /// Field delimiter (used for CSV/TSV).
    pub delimiter: char,
    /// Quote character (used for CSV).
    pub quote: char,
    /// Text representation of SQL `NULL` (used for CSV/TSV).
    pub null_str: String,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self::csv()
    }
}

impl CopyOptions {
    /// Returns default RFC 4180 CSV options.
    pub fn csv() -> Self {
        Self {
            format: CopyFormat::Csv,
            header: false,
            delimiter: ',',
            quote: '"',
            null_str: String::new(),
        }
    }

    /// Returns default TSV options with `\N` representing `NULL`.
    pub fn tsv() -> Self {
        Self {
            format: CopyFormat::Tsv,
            header: false,
            delimiter: '\t',
            quote: '"',
            null_str: "\\N".to_string(),
        }
    }

    /// Returns default JSONL options.
    pub fn jsonl() -> Self {
        Self {
            format: CopyFormat::Jsonl,
            header: false,
            delimiter: ',',
            quote: '"',
            null_str: String::new(),
        }
    }
}

/// Parses a single row string according to [`CopyOptions`].
pub fn parse_row(line: &str, opts: &CopyOptions) -> Result<Vec<Option<String>>> {
    match opts.format {
        CopyFormat::Csv => parse_csv_row(line, opts),
        CopyFormat::Tsv => parse_tsv_row(line, opts),
        CopyFormat::Jsonl => parse_jsonl_array_row(line),
    }
}

/// Formats a single row according to [`CopyOptions`] (without trailing newline).
pub fn format_row(row: &[Option<String>], opts: &CopyOptions) -> String {
    match opts.format {
        CopyFormat::Csv => format_csv_row(row, opts),
        CopyFormat::Tsv => format_tsv_row(row, opts),
        CopyFormat::Jsonl => format_jsonl_array_row(row),
    }
}

/// A single decoded COPY row where `None` represents SQL `NULL`.
pub type CopyRow = Vec<Option<String>>;

/// Result of parsing a full COPY stream: an optional header row and all data rows.
pub type ParsedCopyStream = (Option<Vec<String>>, Vec<CopyRow>);

/// Parses a full COPY stream, returning an optional header and all data rows.
pub fn parse_stream(input: &str, opts: &CopyOptions) -> Result<ParsedCopyStream> {
    let records = split_records(input, opts)?;
    let mut header = None;
    let mut rows = Vec::new();
    let mut first = true;

    for rec in records {
        if first && opts.header {
            first = false;
            match opts.format {
                CopyFormat::Csv | CopyFormat::Tsv => {
                    let parsed = parse_row(&rec, opts)?;
                    header = Some(
                        parsed
                            .into_iter()
                            .map(|c| c.unwrap_or_default())
                            .collect::<Vec<_>>(),
                    );
                    continue;
                }
                CopyFormat::Jsonl => {
                    let (cols, vals) = parse_jsonl_object_row(&rec)?;
                    header = Some(cols);
                    rows.push(vals);
                    continue;
                }
            }
        }
        first = false;
        if opts.format == CopyFormat::Jsonl
            && let Some(cols) = &header
        {
            let (_row_cols, vals) = parse_jsonl_object_row_ordered(&rec, cols)?;
            rows.push(vals);
        } else {
            rows.push(parse_row(&rec, opts)?);
        }
    }

    Ok((header, rows))
}

/// Formats a full COPY stream with optional header row.
pub fn format_stream(
    headers: Option<&[String]>,
    rows: &[Vec<Option<String>>],
    opts: &CopyOptions,
) -> String {
    let mut out = String::new();
    match opts.format {
        CopyFormat::Csv | CopyFormat::Tsv => {
            if opts.header
                && let Some(hdr) = headers
            {
                let h_row: Vec<Option<String>> = hdr.iter().cloned().map(Some).collect();
                out.push_str(&format_row(&h_row, opts));
                out.push('\n');
            }
            for row in rows {
                out.push_str(&format_row(row, opts));
                out.push('\n');
            }
        }
        CopyFormat::Jsonl => {
            if opts.header
                && let Some(hdr) = headers
            {
                for row in rows {
                    out.push_str(&format_jsonl_object_row(hdr, row));
                    out.push('\n');
                }
            } else {
                for row in rows {
                    out.push_str(&format_jsonl_array_row(row));
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn split_records(input: &str, opts: &CopyOptions) -> Result<Vec<String>> {
    if opts.format != CopyFormat::Csv {
        return Ok(input
            .lines()
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect());
    }

    let mut records = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == opts.quote {
            current.push(ch);
            if in_quotes {
                if chars.peek() == Some(&opts.quote) {
                    current.push(chars.next().unwrap());
                } else {
                    in_quotes = false;
                }
            } else {
                in_quotes = true;
            }
        } else if (ch == '\n' || ch == '\r') && !in_quotes {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            if !current.is_empty() {
                records.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }

    if in_quotes {
        return Err(DbError::invalid_input(
            "unterminated quoted field in CSV COPY",
        ));
    }
    if !current.is_empty() {
        records.push(current);
    }
    Ok(records)
}

fn parse_csv_row(line: &str, opts: &CopyOptions) -> Result<Vec<Option<String>>> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == opts.quote {
                if chars.peek() == Some(&opts.quote) {
                    current.push(chars.next().unwrap());
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == opts.quote && current.is_empty() {
            in_quotes = true;
            was_quoted = true;
        } else if ch == opts.delimiter {
            fields.push(csv_cell(
                std::mem::take(&mut current),
                was_quoted,
                &opts.null_str,
            ));
            was_quoted = false;
        } else {
            current.push(ch);
        }
    }

    if in_quotes {
        return Err(DbError::invalid_input("unterminated quoted CSV field"));
    }
    fields.push(csv_cell(current, was_quoted, &opts.null_str));
    Ok(fields)
}

fn csv_cell(value: String, was_quoted: bool, null_str: &str) -> Option<String> {
    if !was_quoted && value == null_str {
        None
    } else {
        Some(value)
    }
}

fn format_csv_row(row: &[Option<String>], opts: &CopyOptions) -> String {
    let mut out = String::new();
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            out.push(opts.delimiter);
        }
        match cell {
            None => out.push_str(&opts.null_str),
            Some(s) => {
                let needs_quote = s.contains(opts.delimiter)
                    || s.contains(opts.quote)
                    || s.contains('\n')
                    || s.contains('\r')
                    || s == &opts.null_str;
                if needs_quote {
                    out.push(opts.quote);
                    for ch in s.chars() {
                        if ch == opts.quote {
                            out.push(opts.quote);
                        }
                        out.push(ch);
                    }
                    out.push(opts.quote);
                } else {
                    out.push_str(s);
                }
            }
        }
    }
    out
}

fn parse_tsv_row(line: &str, opts: &CopyOptions) -> Result<Vec<Option<String>>> {
    let mut fields = Vec::new();
    for raw in line.split(opts.delimiter) {
        if raw == opts.null_str {
            fields.push(None);
        } else {
            let mut val = String::with_capacity(raw.len());
            let mut chars = raw.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    match chars.next() {
                        Some('t') => val.push('\t'),
                        Some('n') => val.push('\n'),
                        Some('r') => val.push('\r'),
                        Some('\\') => val.push('\\'),
                        Some(other) => {
                            val.push('\\');
                            val.push(other);
                        }
                        None => val.push('\\'),
                    }
                } else {
                    val.push(ch);
                }
            }
            fields.push(Some(val));
        }
    }
    Ok(fields)
}

fn format_tsv_row(row: &[Option<String>], opts: &CopyOptions) -> String {
    let mut out = String::new();
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            out.push(opts.delimiter);
        }
        match cell {
            None => out.push_str(&opts.null_str),
            Some(s) => {
                for ch in s.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\t' => out.push_str("\\t"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        other => out.push(other),
                    }
                }
            }
        }
    }
    out
}

fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_jsonl_array_row(row: &[Option<String>]) -> String {
    let mut out = String::from("[");
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match cell {
            None => out.push_str("null"),
            Some(s) => json_escape(s, &mut out),
        }
    }
    out.push(']');
    out
}

fn format_jsonl_object_row(headers: &[String], row: &[Option<String>]) -> String {
    let mut out = String::from("{");
    for (idx, col) in headers.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        json_escape(col, &mut out);
        out.push(':');
        match row.get(idx).and_then(Option::as_ref) {
            None => out.push_str("null"),
            Some(s) => json_escape(s, &mut out),
        }
    }
    out.push('}');
    out
}

fn skip_ws(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
}

fn parse_json_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Result<String> {
    if chars.next() != Some('"') {
        return Err(DbError::invalid_input("expected '\"' in JSONL"));
    }
    let mut s = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Ok(s),
            '\\' => match chars.next() {
                Some('"') => s.push('"'),
                Some('\\') => s.push('\\'),
                Some('/') => s.push('/'),
                Some('n') => s.push('\n'),
                Some('r') => s.push('\r'),
                Some('t') => s.push('\t'),
                Some('b') => s.push('\u{0008}'),
                Some('f') => s.push('\u{000C}'),
                Some('u') => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(
                            chars
                                .next()
                                .ok_or_else(|| DbError::invalid_input("incomplete \\u escape"))?,
                        );
                    }
                    let code = u32::from_str_radix(&hex, 16)
                        .map_err(|_| DbError::invalid_input("invalid \\u escape"))?;
                    let c = char::from_u32(code)
                        .ok_or_else(|| DbError::invalid_input("invalid Unicode scalar"))?;
                    s.push(c);
                }
                _ => return Err(DbError::invalid_input("invalid escape in JSONL string")),
            },
            c => s.push(c),
        }
    }
    Err(DbError::invalid_input("unterminated JSONL string"))
}

fn parse_json_nullable_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<Option<String>> {
    skip_ws(chars);
    match chars.peek() {
        Some('"') => Ok(Some(parse_json_string(chars)?)),
        Some('n') => {
            for expected in ['n', 'u', 'l', 'l'] {
                if chars.next() != Some(expected) {
                    return Err(DbError::invalid_input("invalid null literal in JSONL"));
                }
            }
            Ok(None)
        }
        _ => Err(DbError::invalid_input(
            "expected JSON string or null in JSONL",
        )),
    }
}

fn parse_jsonl_array_row(line: &str) -> Result<Vec<Option<String>>> {
    let mut chars = line.trim().chars().peekable();
    if chars.next() != Some('[') {
        return Err(DbError::invalid_input("expected '[' for JSONL array row"));
    }
    let mut values = Vec::new();
    skip_ws(&mut chars);
    if chars.peek() == Some(&']') {
        return Ok(values);
    }
    loop {
        values.push(parse_json_nullable_string(&mut chars)?);
        skip_ws(&mut chars);
        match chars.next() {
            Some(',') => continue,
            Some(']') => break,
            _ => return Err(DbError::invalid_input("expected ',' or ']' in JSONL array")),
        }
    }
    Ok(values)
}

fn parse_jsonl_object_row(line: &str) -> Result<(Vec<String>, Vec<Option<String>>)> {
    let mut chars = line.trim().chars().peekable();
    if chars.next() != Some('{') {
        return Err(DbError::invalid_input("expected '{' for JSONL object row"));
    }
    let mut cols = Vec::new();
    let mut vals = Vec::new();
    skip_ws(&mut chars);
    if chars.peek() == Some(&'}') {
        return Ok((cols, vals));
    }
    loop {
        skip_ws(&mut chars);
        let key = parse_json_string(&mut chars)?;
        skip_ws(&mut chars);
        if chars.next() != Some(':') {
            return Err(DbError::invalid_input("expected ':' in JSONL object"));
        }
        let val = parse_json_nullable_string(&mut chars)?;
        cols.push(key);
        vals.push(val);
        skip_ws(&mut chars);
        match chars.next() {
            Some(',') => continue,
            Some('}') => break,
            _ => {
                return Err(DbError::invalid_input(
                    "expected ',' or '}' in JSONL object",
                ));
            }
        }
    }
    Ok((cols, vals))
}

fn parse_jsonl_object_row_ordered(
    line: &str,
    expected_cols: &[String],
) -> Result<(Vec<String>, Vec<Option<String>>)> {
    let (cols, vals) = parse_jsonl_object_row(line)?;
    let mut ordered = vec![None; expected_cols.len()];
    for (k, v) in cols.into_iter().zip(vals) {
        if let Some(idx) = expected_cols.iter().position(|c| c == &k) {
            ordered[idx] = v;
        }
    }
    Ok((expected_cols.to_vec(), ordered))
}
