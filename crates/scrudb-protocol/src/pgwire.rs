//! PostgreSQL v3 wire protocol (`pgwire`) message codec and extended-query session cache.

use std::collections::HashMap;

use scrudb_common::{DbError, Result, SqlState};

/// PostgreSQL protocol version 3.0 (`196608` = `(3 << 16) | 0`).
pub const PROTOCOL_VERSION_3: u32 = 196_608;

/// Special startup packet code requesting TLS upgrade (`80877103`).
pub const SSL_REQUEST_CODE: u32 = 80_877_103;

/// Special startup packet code requesting cancellation of an active query (`80877102`).
pub const CANCEL_REQUEST_CODE: u32 = 80_877_102;

/// Target kind for a PostgreSQL `Describe` message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DescribeTarget {
    /// Prepared statement (`'S'`).
    Statement,
    /// Bound portal (`'P'`).
    Portal,
}

/// Transaction state reported in `ReadyForQuery`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxStatus {
    /// Not in a transaction block (`'I'`).
    Idle,
    /// Inside an open transaction block (`'T'`).
    InTransaction,
    /// Inside a failed transaction block (`'E'`).
    Failed,
}

impl TxStatus {
    /// Returns the single wire byte representing this transaction state.
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Idle => b'I',
            Self::InTransaction => b'T',
            Self::Failed => b'E',
        }
    }

    /// Parses a wire byte into a [`TxStatus`].
    pub fn from_byte(b: u8) -> Result<Self> {
        match b {
            b'I' => Ok(Self::Idle),
            b'T' => Ok(Self::InTransaction),
            b'E' => Ok(Self::Failed),
            other => Err(DbError::invalid_input(format!(
                "invalid ReadyForQuery status byte: {other:#x}"
            ))),
        }
    }
}

/// Column metadata sent in a `RowDescription` message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldDescription {
    /// Column name.
    pub name: String,
    /// Table OID, or `0` if not a table column.
    pub table_oid: u32,
    /// Column attribute number, or `0` if not a table column.
    pub column_attr: i16,
    /// PostgreSQL data type OID (e.g. `25` for `TEXT`, `23` for `INT4`).
    pub type_oid: u32,
    /// Data type size (`-1` for variable length).
    pub type_size: i16,
    /// Type modifier (`-1` if none).
    pub type_modifier: i32,
    /// Format code (`0` = text, `1` = binary).
    pub format_code: i16,
}

impl FieldDescription {
    /// Creates a text-formatted [`FieldDescription`] with default OID metadata.
    pub fn text(name: impl Into<String>, type_oid: u32) -> Self {
        Self {
            name: name.into(),
            table_oid: 0,
            column_attr: 0,
            type_oid,
            type_size: -1,
            type_modifier: -1,
            format_code: 0,
        }
    }
}

/// PostgreSQL `ErrorResponse` payload carrying severity, SQLSTATE, and message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ErrorResponse {
    /// Severity string (e.g. `"ERROR"`, `"FATAL"`).
    pub severity: String,
    /// Five-character SQLSTATE code (e.g. `"42601"`).
    pub code: String,
    /// Primary human-readable error message.
    pub message: String,
    /// Optional detail line.
    pub detail: Option<String>,
    /// Optional hint line.
    pub hint: Option<String>,
}

impl ErrorResponse {
    /// Creates a new `ERROR` response with the given [`SqlState`] and message.
    pub fn new(sql_state: SqlState, message: impl Into<String>) -> Self {
        Self {
            severity: "ERROR".to_string(),
            code: sql_state.as_str().to_string(),
            message: message.into(),
            detail: None,
            hint: None,
        }
    }

    /// Converts a [`DbError`] into a wire [`ErrorResponse`].
    pub fn from_db_error(err: &DbError) -> Self {
        Self {
            severity: "ERROR".to_string(),
            code: err.sql_state().as_str().to_string(),
            message: err.message().to_string(),
            detail: None,
            hint: None,
        }
    }
}

/// Frontend (client → server) PostgreSQL v3 wire message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FrontendMessage {
    /// Initial session startup packet.
    StartupMessage {
        /// Protocol version (`PROTOCOL_VERSION_3`).
        version: u32,
        /// Key/value startup parameters (e.g. `user`, `database`).
        params: Vec<(String, String)>,
    },
    /// Request to upgrade the connection to TLS.
    SslRequest,
    /// Out-of-band request to cancel a running query.
    CancelRequest {
        /// Backend process / connection identifier.
        pid: u32,
        /// Per-connection cancellation secret key.
        secret_key: u32,
    },
    /// Simple query string (`'Q'`).
    Query(String),
    /// Extended query `Parse` (`'P'`).
    Parse {
        /// Prepared statement name (empty string for unnamed statement).
        statement: String,
        /// SQL query text with `$1`, `$2`, ... placeholders.
        query: String,
        /// Optional parameter type OIDs.
        param_types: Vec<u32>,
    },
    /// Extended query `Bind` (`'B'`).
    Bind {
        /// Target portal name (empty string for unnamed portal).
        portal: String,
        /// Source prepared statement name.
        statement: String,
        /// Parameter format codes (`0` = text, `1` = binary).
        param_formats: Vec<i16>,
        /// Bound parameter values (`None` represents SQL `NULL`).
        params: Vec<Option<Vec<u8>>>,
        /// Desired result column format codes.
        result_formats: Vec<i16>,
    },
    /// Extended query `Describe` (`'D'`).
    Describe {
        /// Whether describing a statement or a portal.
        target: DescribeTarget,
        /// Statement or portal name.
        name: String,
    },
    /// Extended query `Execute` (`'E'`).
    Execute {
        /// Portal name to execute.
        portal: String,
        /// Maximum number of rows to return (`0` = unlimited).
        max_rows: u32,
    },
    /// Extended query `Sync` (`'S'`).
    Sync,
    /// Connection termination (`'X'`).
    Terminate,
    /// Streaming COPY data chunk (`'d'`).
    CopyData(Vec<u8>),
    /// End of streaming COPY data (`'c'`).
    CopyDone,
    /// Abort of streaming COPY (`'f'`).
    CopyFail(String),
}

/// Backend (server → client) PostgreSQL v3 wire message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackendMessage {
    /// Successful authentication (`'R'`, code `0`).
    AuthenticationOk,
    /// Runtime parameter status (`'S'`).
    ParameterStatus {
        /// Parameter name.
        name: String,
        /// Parameter value.
        value: String,
    },
    /// Backend process ID and cancellation secret (`'K'`).
    BackendKeyData {
        /// Backend process / connection identifier.
        pid: u32,
        /// Cancellation secret key.
        secret_key: u32,
    },
    /// Backend ready for the next query (`'Z'`).
    ReadyForQuery(TxStatus),
    /// Result column descriptions (`'T'`).
    RowDescription(Vec<FieldDescription>),
    /// Single result row (`'D'`); `None` represents SQL `NULL`.
    DataRow(Vec<Option<Vec<u8>>>),
    /// Command completion tag (`'C'`), e.g. `"SELECT 3"`.
    CommandComplete(String),
    /// Error response with SQLSTATE (`'E'`).
    ErrorResponse(ErrorResponse),
    /// Parse succeeded (`'1'`).
    ParseComplete,
    /// Bind succeeded (`'2'`).
    BindComplete,
    /// Described statement/portal produces no result columns (`'n'`).
    NoData,
    /// Empty query string executed (`'I'`).
    EmptyQueryResponse,
    /// Start of COPY FROM STDIN (`'G'`).
    CopyInResponse {
        /// Overall format (`0` = text, `1` = binary).
        format: u8,
        /// Per-column format codes.
        column_formats: Vec<i16>,
    },
    /// Start of COPY TO STDOUT (`'H'`).
    CopyOutResponse {
        /// Overall format (`0` = text, `1` = binary).
        format: u8,
        /// Per-column format codes.
        column_formats: Vec<i16>,
    },
}

fn push_cstr(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

fn write_tagged(tag: u8, payload: &[u8]) -> Vec<u8> {
    let total_len = (payload.len() as u32)
        .checked_add(4)
        .expect("pgwire message length overflow");
    let mut out = Vec::with_capacity(1 + 4 + payload.len());
    out.push(tag);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_u16(slice: &[u8], pos: &mut usize) -> Result<u16> {
    let end = pos
        .checked_add(2)
        .ok_or_else(|| DbError::invalid_input("pgwire buffer offset overflow"))?;
    let bytes: [u8; 2] = slice
        .get(*pos..end)
        .ok_or_else(|| DbError::invalid_input("unexpected end of pgwire message"))?
        .try_into()
        .map_err(|_| DbError::invalid_input("failed to read u16"))?;
    *pos = end;
    Ok(u16::from_be_bytes(bytes))
}

fn read_i16(slice: &[u8], pos: &mut usize) -> Result<i16> {
    Ok(read_u16(slice, pos)? as i16)
}

fn read_u32(slice: &[u8], pos: &mut usize) -> Result<u32> {
    let end = pos
        .checked_add(4)
        .ok_or_else(|| DbError::invalid_input("pgwire buffer offset overflow"))?;
    let bytes: [u8; 4] = slice
        .get(*pos..end)
        .ok_or_else(|| DbError::invalid_input("unexpected end of pgwire message"))?
        .try_into()
        .map_err(|_| DbError::invalid_input("failed to read u32"))?;
    *pos = end;
    Ok(u32::from_be_bytes(bytes))
}

fn read_i32(slice: &[u8], pos: &mut usize) -> Result<i32> {
    Ok(read_u32(slice, pos)? as i32)
}

fn read_cstr(slice: &[u8], pos: &mut usize) -> Result<String> {
    let rest = slice
        .get(*pos..)
        .ok_or_else(|| DbError::invalid_input("unexpected end of pgwire message"))?;
    let nul = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| DbError::invalid_input("unterminated C-string in pgwire message"))?;
    let s = std::str::from_utf8(&rest[..nul])
        .map_err(|e| DbError::invalid_input(format!("invalid UTF-8 in pgwire string: {e}")))?
        .to_string();
    *pos += nul + 1;
    Ok(s)
}

/// Encodes a [`FrontendMessage`] into PostgreSQL v3 wire bytes.
pub fn encode_frontend(msg: &FrontendMessage) -> Vec<u8> {
    match msg {
        FrontendMessage::StartupMessage { version, params } => {
            let mut payload = Vec::new();
            payload.extend_from_slice(&version.to_be_bytes());
            for (k, v) in params {
                push_cstr(&mut payload, k);
                push_cstr(&mut payload, v);
            }
            payload.push(0);
            let len = (payload.len() as u32) + 4;
            let mut out = Vec::with_capacity(4 + payload.len());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&payload);
            out
        }
        FrontendMessage::SslRequest => {
            let mut out = Vec::with_capacity(8);
            out.extend_from_slice(&8u32.to_be_bytes());
            out.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
            out
        }
        FrontendMessage::CancelRequest { pid, secret_key } => {
            let mut out = Vec::with_capacity(16);
            out.extend_from_slice(&16u32.to_be_bytes());
            out.extend_from_slice(&CANCEL_REQUEST_CODE.to_be_bytes());
            out.extend_from_slice(&pid.to_be_bytes());
            out.extend_from_slice(&secret_key.to_be_bytes());
            out
        }
        FrontendMessage::Query(sql) => {
            let mut payload = Vec::with_capacity(sql.len() + 1);
            push_cstr(&mut payload, sql);
            write_tagged(b'Q', &payload)
        }
        FrontendMessage::Parse {
            statement,
            query,
            param_types,
        } => {
            let mut payload = Vec::new();
            push_cstr(&mut payload, statement);
            push_cstr(&mut payload, query);
            payload.extend_from_slice(&(param_types.len() as u16).to_be_bytes());
            for oid in param_types {
                payload.extend_from_slice(&oid.to_be_bytes());
            }
            write_tagged(b'P', &payload)
        }
        FrontendMessage::Bind {
            portal,
            statement,
            param_formats,
            params,
            result_formats,
        } => {
            let mut payload = Vec::new();
            push_cstr(&mut payload, portal);
            push_cstr(&mut payload, statement);
            payload.extend_from_slice(&(param_formats.len() as u16).to_be_bytes());
            for fmt in param_formats {
                payload.extend_from_slice(&fmt.to_be_bytes());
            }
            payload.extend_from_slice(&(params.len() as u16).to_be_bytes());
            for param in params {
                match param {
                    None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(bytes) => {
                        payload.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                        payload.extend_from_slice(bytes);
                    }
                }
            }
            payload.extend_from_slice(&(result_formats.len() as u16).to_be_bytes());
            for fmt in result_formats {
                payload.extend_from_slice(&fmt.to_be_bytes());
            }
            write_tagged(b'B', &payload)
        }
        FrontendMessage::Describe { target, name } => {
            let mut payload = Vec::with_capacity(1 + name.len() + 1);
            let t = match target {
                DescribeTarget::Statement => b'S',
                DescribeTarget::Portal => b'P',
            };
            payload.push(t);
            push_cstr(&mut payload, name);
            write_tagged(b'D', &payload)
        }
        FrontendMessage::Execute { portal, max_rows } => {
            let mut payload = Vec::with_capacity(portal.len() + 5);
            push_cstr(&mut payload, portal);
            payload.extend_from_slice(&max_rows.to_be_bytes());
            write_tagged(b'E', &payload)
        }
        FrontendMessage::Sync => write_tagged(b'S', &[]),
        FrontendMessage::Terminate => write_tagged(b'X', &[]),
        FrontendMessage::CopyData(data) => write_tagged(b'd', data),
        FrontendMessage::CopyDone => write_tagged(b'c', &[]),
        FrontendMessage::CopyFail(reason) => {
            let mut payload = Vec::with_capacity(reason.len() + 1);
            push_cstr(&mut payload, reason);
            write_tagged(b'f', &payload)
        }
    }
}

/// Decodes an untagged startup packet (`StartupMessage`, `SslRequest`, or `CancelRequest`).
///
/// Returns the decoded message and the total number of bytes consumed from `buf`.
pub fn decode_startup(buf: &[u8]) -> Result<(FrontendMessage, usize)> {
    if buf.len() < 8 {
        return Err(DbError::invalid_input("incomplete startup packet"));
    }
    let len = u32::from_be_bytes(buf[0..4].try_into().expect("4 bytes")) as usize;
    if len < 8 {
        return Err(DbError::invalid_input("startup packet length < 8"));
    }
    if buf.len() < len {
        return Err(DbError::invalid_input("truncated startup packet"));
    }
    let code = u32::from_be_bytes(buf[4..8].try_into().expect("4 bytes"));
    let msg = match code {
        SSL_REQUEST_CODE => {
            if len != 8 {
                return Err(DbError::invalid_input("SSLRequest must be 8 bytes"));
            }
            FrontendMessage::SslRequest
        }
        CANCEL_REQUEST_CODE => {
            if len != 16 {
                return Err(DbError::invalid_input("CancelRequest must be 16 bytes"));
            }
            let pid = u32::from_be_bytes(buf[8..12].try_into().expect("4 bytes"));
            let secret_key = u32::from_be_bytes(buf[12..16].try_into().expect("4 bytes"));
            FrontendMessage::CancelRequest { pid, secret_key }
        }
        version => {
            let payload = &buf[8..len];
            let mut pos = 0;
            let mut params = Vec::new();
            while pos < payload.len() && payload[pos] != 0 {
                let k = read_cstr(payload, &mut pos)?;
                let v = read_cstr(payload, &mut pos)?;
                params.push((k, v));
            }
            FrontendMessage::StartupMessage { version, params }
        }
    };
    Ok((msg, len))
}

/// Decodes a tagged [`FrontendMessage`] from `buf`.
///
/// Returns the decoded message and total number of bytes consumed.
pub fn decode_frontend(buf: &[u8]) -> Result<(FrontendMessage, usize)> {
    if buf.len() < 5 {
        return Err(DbError::invalid_input("incomplete pgwire frontend header"));
    }
    let tag = buf[0];
    let len = u32::from_be_bytes(buf[1..5].try_into().expect("4 bytes")) as usize;
    if len < 4 {
        return Err(DbError::invalid_input("pgwire message length < 4"));
    }
    let total = 1 + len;
    if buf.len() < total {
        return Err(DbError::invalid_input("truncated pgwire frontend message"));
    }
    let payload = &buf[5..total];
    let mut pos = 0;
    let msg = match tag {
        b'Q' => FrontendMessage::Query(read_cstr(payload, &mut pos)?),
        b'P' => {
            let statement = read_cstr(payload, &mut pos)?;
            let query = read_cstr(payload, &mut pos)?;
            let count = read_u16(payload, &mut pos)? as usize;
            let mut param_types = Vec::with_capacity(count);
            for _ in 0..count {
                param_types.push(read_u32(payload, &mut pos)?);
            }
            FrontendMessage::Parse {
                statement,
                query,
                param_types,
            }
        }
        b'B' => {
            let portal = read_cstr(payload, &mut pos)?;
            let statement = read_cstr(payload, &mut pos)?;
            let fmt_count = read_u16(payload, &mut pos)? as usize;
            let mut param_formats = Vec::with_capacity(fmt_count);
            for _ in 0..fmt_count {
                param_formats.push(read_i16(payload, &mut pos)?);
            }
            let param_count = read_u16(payload, &mut pos)? as usize;
            let mut params = Vec::with_capacity(param_count);
            for _ in 0..param_count {
                let p_len = read_i32(payload, &mut pos)?;
                if p_len == -1 {
                    params.push(None);
                } else if p_len < -1 {
                    return Err(DbError::invalid_input("invalid negative parameter length"));
                } else {
                    let n = p_len as usize;
                    let end = pos + n;
                    let bytes = payload
                        .get(pos..end)
                        .ok_or_else(|| DbError::invalid_input("truncated Bind parameter"))?
                        .to_vec();
                    pos = end;
                    params.push(Some(bytes));
                }
            }
            let res_fmt_count = read_u16(payload, &mut pos)? as usize;
            let mut result_formats = Vec::with_capacity(res_fmt_count);
            for _ in 0..res_fmt_count {
                result_formats.push(read_i16(payload, &mut pos)?);
            }
            FrontendMessage::Bind {
                portal,
                statement,
                param_formats,
                params,
                result_formats,
            }
        }
        b'D' => {
            let kind = *payload
                .get(pos)
                .ok_or_else(|| DbError::invalid_input("missing Describe target byte"))?;
            pos += 1;
            let target = match kind {
                b'S' => DescribeTarget::Statement,
                b'P' => DescribeTarget::Portal,
                other => {
                    return Err(DbError::invalid_input(format!(
                        "invalid Describe target byte: {other:#x}"
                    )));
                }
            };
            let name = read_cstr(payload, &mut pos)?;
            FrontendMessage::Describe { target, name }
        }
        b'E' => {
            let portal = read_cstr(payload, &mut pos)?;
            let max_rows = read_u32(payload, &mut pos)?;
            FrontendMessage::Execute { portal, max_rows }
        }
        b'S' => FrontendMessage::Sync,
        b'X' => FrontendMessage::Terminate,
        b'd' => FrontendMessage::CopyData(payload.to_vec()),
        b'c' => FrontendMessage::CopyDone,
        b'f' => FrontendMessage::CopyFail(read_cstr(payload, &mut pos)?),
        other => {
            return Err(DbError::invalid_input(format!(
                "unsupported pgwire frontend message tag: {other:#x}"
            )));
        }
    };
    Ok((msg, total))
}

/// Encodes a [`BackendMessage`] into PostgreSQL v3 wire bytes.
pub fn encode_backend(msg: &BackendMessage) -> Vec<u8> {
    match msg {
        BackendMessage::AuthenticationOk => write_tagged(b'R', &0u32.to_be_bytes()),
        BackendMessage::ParameterStatus { name, value } => {
            let mut payload = Vec::with_capacity(name.len() + value.len() + 2);
            push_cstr(&mut payload, name);
            push_cstr(&mut payload, value);
            write_tagged(b'S', &payload)
        }
        BackendMessage::BackendKeyData { pid, secret_key } => {
            let mut payload = Vec::with_capacity(8);
            payload.extend_from_slice(&pid.to_be_bytes());
            payload.extend_from_slice(&secret_key.to_be_bytes());
            write_tagged(b'K', &payload)
        }
        BackendMessage::ReadyForQuery(status) => write_tagged(b'Z', &[status.as_byte()]),
        BackendMessage::RowDescription(fields) => {
            let mut payload = Vec::new();
            payload.extend_from_slice(&(fields.len() as u16).to_be_bytes());
            for f in fields {
                push_cstr(&mut payload, &f.name);
                payload.extend_from_slice(&f.table_oid.to_be_bytes());
                payload.extend_from_slice(&f.column_attr.to_be_bytes());
                payload.extend_from_slice(&f.type_oid.to_be_bytes());
                payload.extend_from_slice(&f.type_size.to_be_bytes());
                payload.extend_from_slice(&f.type_modifier.to_be_bytes());
                payload.extend_from_slice(&f.format_code.to_be_bytes());
            }
            write_tagged(b'T', &payload)
        }
        BackendMessage::DataRow(values) => {
            let mut payload = Vec::new();
            payload.extend_from_slice(&(values.len() as u16).to_be_bytes());
            for v in values {
                match v {
                    None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
                    Some(bytes) => {
                        payload.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                        payload.extend_from_slice(bytes);
                    }
                }
            }
            write_tagged(b'D', &payload)
        }
        BackendMessage::CommandComplete(tag) => {
            let mut payload = Vec::with_capacity(tag.len() + 1);
            push_cstr(&mut payload, tag);
            write_tagged(b'C', &payload)
        }
        BackendMessage::ErrorResponse(err) => {
            let mut payload = Vec::new();
            payload.push(b'S');
            push_cstr(&mut payload, &err.severity);
            payload.push(b'C');
            push_cstr(&mut payload, &err.code);
            payload.push(b'M');
            push_cstr(&mut payload, &err.message);
            if let Some(detail) = &err.detail {
                payload.push(b'D');
                push_cstr(&mut payload, detail);
            }
            if let Some(hint) = &err.hint {
                payload.push(b'H');
                push_cstr(&mut payload, hint);
            }
            payload.push(0);
            write_tagged(b'E', &payload)
        }
        BackendMessage::ParseComplete => write_tagged(b'1', &[]),
        BackendMessage::BindComplete => write_tagged(b'2', &[]),
        BackendMessage::NoData => write_tagged(b'n', &[]),
        BackendMessage::EmptyQueryResponse => write_tagged(b'I', &[]),
        BackendMessage::CopyInResponse {
            format,
            column_formats,
        } => {
            let mut payload = Vec::with_capacity(3 + column_formats.len() * 2);
            payload.push(*format);
            payload.extend_from_slice(&(column_formats.len() as u16).to_be_bytes());
            for cf in column_formats {
                payload.extend_from_slice(&cf.to_be_bytes());
            }
            write_tagged(b'G', &payload)
        }
        BackendMessage::CopyOutResponse {
            format,
            column_formats,
        } => {
            let mut payload = Vec::with_capacity(3 + column_formats.len() * 2);
            payload.push(*format);
            payload.extend_from_slice(&(column_formats.len() as u16).to_be_bytes());
            for cf in column_formats {
                payload.extend_from_slice(&cf.to_be_bytes());
            }
            write_tagged(b'H', &payload)
        }
    }
}

/// Decodes a [`BackendMessage`] from `buf`.
///
/// Returns the decoded message and total number of bytes consumed.
pub fn decode_backend(buf: &[u8]) -> Result<(BackendMessage, usize)> {
    if buf.len() < 5 {
        return Err(DbError::invalid_input("incomplete pgwire backend header"));
    }
    let tag = buf[0];
    let len = u32::from_be_bytes(buf[1..5].try_into().expect("4 bytes")) as usize;
    if len < 4 {
        return Err(DbError::invalid_input("pgwire message length < 4"));
    }
    let total = 1 + len;
    if buf.len() < total {
        return Err(DbError::invalid_input("truncated pgwire backend message"));
    }
    let payload = &buf[5..total];
    let mut pos = 0;
    let msg = match tag {
        b'R' => {
            let code = read_u32(payload, &mut pos)?;
            if code == 0 {
                BackendMessage::AuthenticationOk
            } else {
                return Err(DbError::not_supported(format!(
                    "unsupported auth response code: {code}"
                )));
            }
        }
        b'S' => {
            let name = read_cstr(payload, &mut pos)?;
            let value = read_cstr(payload, &mut pos)?;
            BackendMessage::ParameterStatus { name, value }
        }
        b'K' => {
            let pid = read_u32(payload, &mut pos)?;
            let secret_key = read_u32(payload, &mut pos)?;
            BackendMessage::BackendKeyData { pid, secret_key }
        }
        b'Z' => {
            let status_byte = *payload
                .get(pos)
                .ok_or_else(|| DbError::invalid_input("missing ReadyForQuery status byte"))?;
            BackendMessage::ReadyForQuery(TxStatus::from_byte(status_byte)?)
        }
        b'T' => {
            let count = read_u16(payload, &mut pos)? as usize;
            let mut fields = Vec::with_capacity(count);
            for _ in 0..count {
                let name = read_cstr(payload, &mut pos)?;
                let table_oid = read_u32(payload, &mut pos)?;
                let column_attr = read_i16(payload, &mut pos)?;
                let type_oid = read_u32(payload, &mut pos)?;
                let type_size = read_i16(payload, &mut pos)?;
                let type_modifier = read_i32(payload, &mut pos)?;
                let format_code = read_i16(payload, &mut pos)?;
                fields.push(FieldDescription {
                    name,
                    table_oid,
                    column_attr,
                    type_oid,
                    type_size,
                    type_modifier,
                    format_code,
                });
            }
            BackendMessage::RowDescription(fields)
        }
        b'D' => {
            let count = read_u16(payload, &mut pos)? as usize;
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                let col_len = read_i32(payload, &mut pos)?;
                if col_len == -1 {
                    values.push(None);
                } else if col_len < -1 {
                    return Err(DbError::invalid_input("invalid negative column length"));
                } else {
                    let n = col_len as usize;
                    let end = pos + n;
                    let bytes = payload
                        .get(pos..end)
                        .ok_or_else(|| DbError::invalid_input("truncated DataRow value"))?
                        .to_vec();
                    pos = end;
                    values.push(Some(bytes));
                }
            }
            BackendMessage::DataRow(values)
        }
        b'C' => BackendMessage::CommandComplete(read_cstr(payload, &mut pos)?),
        b'E' => {
            let mut severity = String::new();
            let mut code = String::new();
            let mut message = String::new();
            let mut detail = None;
            let mut hint = None;
            while pos < payload.len() && payload[pos] != 0 {
                let field_type = payload[pos];
                pos += 1;
                let value = read_cstr(payload, &mut pos)?;
                match field_type {
                    b'S' => severity = value,
                    b'C' => code = value,
                    b'M' => message = value,
                    b'D' => detail = Some(value),
                    b'H' => hint = Some(value),
                    _ => {}
                }
            }
            BackendMessage::ErrorResponse(ErrorResponse {
                severity,
                code,
                message,
                detail,
                hint,
            })
        }
        b'1' => BackendMessage::ParseComplete,
        b'2' => BackendMessage::BindComplete,
        b'n' => BackendMessage::NoData,
        b'I' => BackendMessage::EmptyQueryResponse,
        b'G' | b'H' => {
            let format = *payload
                .get(pos)
                .ok_or_else(|| DbError::invalid_input("missing COPY format byte"))?;
            pos += 1;
            let count = read_u16(payload, &mut pos)? as usize;
            let mut column_formats = Vec::with_capacity(count);
            for _ in 0..count {
                column_formats.push(read_i16(payload, &mut pos)?);
            }
            if tag == b'G' {
                BackendMessage::CopyInResponse {
                    format,
                    column_formats,
                }
            } else {
                BackendMessage::CopyOutResponse {
                    format,
                    column_formats,
                }
            }
        }
        other => {
            return Err(DbError::invalid_input(format!(
                "unsupported pgwire backend message tag: {other:#x}"
            )));
        }
    };
    Ok((msg, total))
}

/// Cached prepared statement inside an [`ExtendedSession`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedStatement {
    /// Statement name (empty string for unnamed statement).
    pub name: String,
    /// SQL query string.
    pub query: String,
    /// Parameter type OIDs.
    pub param_types: Vec<u32>,
}

/// Bound portal inside an [`ExtendedSession`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Portal {
    /// Portal name (empty string for unnamed portal).
    pub name: String,
    /// Source prepared statement name.
    pub statement_name: String,
    /// Resolved SQL query string copied from the statement.
    pub query: String,
    /// Parameter format codes.
    pub param_formats: Vec<i16>,
    /// Bound parameter values (`None` for SQL `NULL`).
    pub params: Vec<Option<Vec<u8>>>,
    /// Desired result format codes.
    pub result_formats: Vec<i16>,
}

/// Per-connection cache of prepared statements and portals for the extended query protocol.
#[derive(Clone, Debug, Default)]
pub struct ExtendedSession {
    statements: HashMap<String, PreparedStatement>,
    portals: HashMap<String, Portal>,
}

impl ExtendedSession {
    /// Creates an empty extended-query session cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a prepared statement (empty name denotes the unnamed statement).
    pub fn parse(
        &mut self,
        name: impl Into<String>,
        query: impl Into<String>,
        param_types: Vec<u32>,
    ) {
        let name = name.into();
        let stmt = PreparedStatement {
            name: name.clone(),
            query: query.into(),
            param_types,
        };
        self.statements.insert(name, stmt);
    }

    /// Binds a portal to an existing prepared statement.
    pub fn bind(
        &mut self,
        portal: impl Into<String>,
        statement: &str,
        param_formats: Vec<i16>,
        params: Vec<Option<Vec<u8>>>,
        result_formats: Vec<i16>,
    ) -> Result<()> {
        let stmt = self.statements.get(statement).ok_or_else(|| {
            DbError::invalid_input(format!("prepared statement '{statement}' does not exist"))
                .with_sql_state(SqlState::new("26000"))
        })?;
        let portal_name = portal.into();
        let bound = Portal {
            name: portal_name.clone(),
            statement_name: stmt.name.clone(),
            query: stmt.query.clone(),
            param_formats,
            params,
            result_formats,
        };
        self.portals.insert(portal_name, bound);
        Ok(())
    }

    /// Looks up a prepared statement by name.
    pub fn get_statement(&self, name: &str) -> Option<&PreparedStatement> {
        self.statements.get(name)
    }

    /// Looks up a portal by name.
    pub fn get_portal(&self, name: &str) -> Option<&Portal> {
        self.portals.get(name)
    }

    /// Removes a prepared statement by name, returning `true` if it existed.
    pub fn close_statement(&mut self, name: &str) -> bool {
        self.statements.remove(name).is_some()
    }

    /// Removes a portal by name, returning `true` if it existed.
    pub fn close_portal(&mut self, name: &str) -> bool {
        self.portals.remove(name).is_some()
    }

    /// Clears all bound portals (typically called on `Sync`).
    pub fn clear_portals(&mut self) {
        self.portals.clear();
    }

    /// Returns the number of cached prepared statements.
    pub fn statement_count(&self) -> usize {
        self.statements.len()
    }

    /// Returns the number of cached portals.
    pub fn portal_count(&self) -> usize {
        self.portals.len()
    }
}
