//! Minimal HTTP/JSON query API contract types with pure-Rust JSON serialization.

use std::collections::BTreeMap;
use std::iter::Peekable;
use std::str::Chars;

use scrudb_common::{DbError, Result};

/// JSON request payload for the HTTP SQL query endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpQueryRequest {
    /// SQL statement to execute.
    pub sql: String,
    /// Optional positional query parameters rendered as strings.
    pub params: Vec<String>,
    /// Optional server-side execution timeout in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl HttpQueryRequest {
    /// Serializes this request as a JSON object string.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"sql\":");
        push_json_string(&self.sql, &mut out);
        out.push_str(",\"params\":[");
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(p, &mut out);
        }
        out.push_str("],\"timeout_ms\":");
        match self.timeout_ms {
            Some(ms) => out.push_str(&ms.to_string()),
            None => out.push_str("null"),
        }
        out.push('}');
        out
    }

    /// Parses an [`HttpQueryRequest`] from a JSON object string.
    pub fn from_json(input: &str) -> Result<Self> {
        let obj = parse_json_object(input)?;
        let sql = obj
            .get("sql")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| DbError::invalid_input("missing string field 'sql'"))?
            .to_string();
        let params = match obj.get("params") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| DbError::invalid_input("params entries must be strings"))
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => return Err(DbError::invalid_input("'params' must be an array")),
        };
        let timeout_ms = match obj.get("timeout_ms") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(n)) => Some(*n),
            Some(_) => {
                return Err(DbError::invalid_input(
                    "'timeout_ms' must be a number or null",
                ));
            }
        };
        Ok(Self {
            sql,
            params,
            timeout_ms,
        })
    }
}

/// JSON response payload for the HTTP SQL query endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpQueryResponse {
    /// Result column names.
    pub columns: Vec<String>,
    /// Result rows (`None` represents SQL `NULL`).
    pub rows: Vec<Vec<Option<String>>>,
    /// Number of rows returned or affected.
    pub row_count: usize,
    /// Command completion tag (e.g. `"SELECT 2"`).
    pub command_tag: String,
    /// Optional error message if execution failed.
    pub error: Option<String>,
    /// Optional SQLSTATE code if execution failed.
    pub sql_state: Option<String>,
}

impl HttpQueryResponse {
    /// Constructs a successful query response.
    pub fn ok(
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        command_tag: impl Into<String>,
    ) -> Self {
        let row_count = rows.len();
        Self {
            columns,
            rows,
            row_count,
            command_tag: command_tag.into(),
            error: None,
            sql_state: None,
        }
    }

    /// Constructs an error query response from a [`DbError`].
    pub fn from_db_error(err: &DbError) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            command_tag: String::new(),
            error: Some(err.message().to_string()),
            sql_state: Some(err.sql_state().as_str().to_string()),
        }
    }

    /// Serializes this response as a JSON object string.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"columns\":[");
        for (i, c) in self.columns.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(c, &mut out);
        }
        out.push_str("],\"rows\":[");
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            for (j, cell) in row.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                match cell {
                    Some(s) => push_json_string(s, &mut out),
                    None => out.push_str("null"),
                }
            }
            out.push(']');
        }
        out.push_str(&format!(
            "],\"row_count\":{},\"command_tag\":",
            self.row_count
        ));
        push_json_string(&self.command_tag, &mut out);
        out.push_str(",\"error\":");
        push_opt_string(self.error.as_deref(), &mut out);
        out.push_str(",\"sql_state\":");
        push_opt_string(self.sql_state.as_deref(), &mut out);
        out.push('}');
        out
    }

    /// Parses an [`HttpQueryResponse`] from a JSON object string.
    pub fn from_json(input: &str) -> Result<Self> {
        let obj = parse_json_object(input)?;
        let columns = match obj.get("columns") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| DbError::invalid_input("columns entries must be strings"))
                })
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
            Some(_) => return Err(DbError::invalid_input("'columns' must be an array")),
        };
        let rows = match obj.get("rows") {
            Some(JsonValue::Array(raw_rows)) => raw_rows
                .iter()
                .map(|r| match r {
                    JsonValue::Array(cells) => cells
                        .iter()
                        .map(|c| match c {
                            JsonValue::Null => Ok(None),
                            JsonValue::String(s) => Ok(Some(s.clone())),
                            _ => Err(DbError::invalid_input("row cells must be strings or null")),
                        })
                        .collect::<Result<Vec<_>>>(),
                    _ => Err(DbError::invalid_input("each row must be an array")),
                })
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
            Some(_) => return Err(DbError::invalid_input("'rows' must be an array")),
        };
        let row_count = obj
            .get("row_count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(rows.len() as u64) as usize;
        let command_tag = obj
            .get("command_tag")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        let error = match obj.get("error") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => Some(s.clone()),
            Some(_) => return Err(DbError::invalid_input("'error' must be string or null")),
        };
        let sql_state = match obj.get("sql_state") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(DbError::invalid_input("'sql_state' must be string or null"));
            }
        };
        Ok(Self {
            columns,
            rows,
            row_count,
            command_tag,
            error,
            sql_state,
        })
    }
}

/// JSON health-check response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthResponse {
    /// Service health status (e.g. `"ok"`).
    pub status: String,
    /// Server version string.
    pub version: String,
    /// Current number of active connections.
    pub active_connections: usize,
    /// Configured maximum number of connections.
    pub max_connections: usize,
}

impl HealthResponse {
    /// Serializes this health response as a JSON object string.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\"status\":");
        push_json_string(&self.status, &mut out);
        out.push_str(",\"version\":");
        push_json_string(&self.version, &mut out);
        out.push_str(&format!(
            ",\"active_connections\":{},\"max_connections\":{}}}",
            self.active_connections, self.max_connections
        ));
        out
    }

    /// Parses a [`HealthResponse`] from a JSON object string.
    pub fn from_json(input: &str) -> Result<Self> {
        let obj = parse_json_object(input)?;
        let status = obj
            .get("status")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| DbError::invalid_input("missing string field 'status'"))?
            .to_string();
        let version = obj
            .get("version")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| DbError::invalid_input("missing string field 'version'"))?
            .to_string();
        let active_connections = obj
            .get("active_connections")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| DbError::invalid_input("missing numeric field 'active_connections'"))?
            as usize;
        let max_connections = obj
            .get("max_connections")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| DbError::invalid_input("missing numeric field 'max_connections'"))?
            as usize;
        Ok(Self {
            status,
            version,
            active_connections,
            max_connections,
        })
    }
}

fn push_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_opt_string(opt: Option<&str>, out: &mut String) {
    match opt {
        Some(s) => push_json_string(s, out),
        None => out.push_str("null"),
    }
}

#[derive(Debug)]
enum JsonValue {
    Null,
    String(String),
    Number(u64),
    Array(Vec<JsonValue>),
    Object,
}

impl JsonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }
}

fn skip_ws(chars: &mut Peekable<Chars<'_>>) {
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
}

fn parse_string(chars: &mut Peekable<Chars<'_>>) -> Result<String> {
    if chars.next() != Some('"') {
        return Err(DbError::invalid_input("expected '\"' in JSON"));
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
                _ => return Err(DbError::invalid_input("invalid escape in JSON string")),
            },
            c => s.push(c),
        }
    }
    Err(DbError::invalid_input("unterminated JSON string"))
}

fn parse_number(chars: &mut Peekable<Chars<'_>>) -> Result<u64> {
    let mut digits = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            digits.push(c);
            chars.next();
        } else {
            break;
        }
    }
    digits
        .parse::<u64>()
        .map_err(|_| DbError::invalid_input("invalid unsigned integer in JSON"))
}

fn parse_value(chars: &mut Peekable<Chars<'_>>) -> Result<JsonValue> {
    skip_ws(chars);
    match chars.peek() {
        Some('"') => Ok(JsonValue::String(parse_string(chars)?)),
        Some('[') => {
            chars.next();
            let mut arr = Vec::new();
            skip_ws(chars);
            if chars.peek() == Some(&']') {
                chars.next();
                return Ok(JsonValue::Array(arr));
            }
            loop {
                arr.push(parse_value(chars)?);
                skip_ws(chars);
                match chars.next() {
                    Some(',') => continue,
                    Some(']') => break,
                    _ => return Err(DbError::invalid_input("expected ',' or ']' in JSON array")),
                }
            }
            Ok(JsonValue::Array(arr))
        }
        Some('{') => {
            let _ = parse_object_inner(chars)?;
            Ok(JsonValue::Object)
        }
        Some('n') => {
            for expected in ['n', 'u', 'l', 'l'] {
                if chars.next() != Some(expected) {
                    return Err(DbError::invalid_input("invalid null literal in JSON"));
                }
            }
            Ok(JsonValue::Null)
        }
        Some(c) if c.is_ascii_digit() => Ok(JsonValue::Number(parse_number(chars)?)),
        _ => Err(DbError::invalid_input("unexpected token in JSON")),
    }
}

fn parse_object_inner(chars: &mut Peekable<Chars<'_>>) -> Result<BTreeMap<String, JsonValue>> {
    if chars.next() != Some('{') {
        return Err(DbError::invalid_input("expected '{' in JSON"));
    }
    let mut map = BTreeMap::new();
    skip_ws(chars);
    if chars.peek() == Some(&'}') {
        chars.next();
        return Ok(map);
    }
    loop {
        skip_ws(chars);
        let key = parse_string(chars)?;
        skip_ws(chars);
        if chars.next() != Some(':') {
            return Err(DbError::invalid_input("expected ':' in JSON object"));
        }
        let val = parse_value(chars)?;
        map.insert(key, val);
        skip_ws(chars);
        match chars.next() {
            Some(',') => continue,
            Some('}') => break,
            _ => return Err(DbError::invalid_input("expected ',' or '}' in JSON object")),
        }
    }
    Ok(map)
}

fn parse_json_object(input: &str) -> Result<BTreeMap<String, JsonValue>> {
    let mut chars = input.trim().chars().peekable();
    let map = parse_object_inner(&mut chars)?;
    skip_ws(&mut chars);
    if chars.peek().is_some() {
        return Err(DbError::invalid_input(
            "trailing characters after JSON object",
        ));
    }
    Ok(map)
}
