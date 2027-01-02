//! Multi-threaded TCP PostgreSQL v3 wire protocol (`pgwire`) server.
//!
//! This module wraps [`crate::Database`] with a pure-stdlib TCP listener that
//! speaks PostgreSQL protocol version 3.0 using [`scrudb_protocol::pgwire`] and
//! enforces concurrency limits with [`scrudb_protocol::conn::ConnectionManager`].

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use scrudb_common::SqlState;
use scrudb_protocol::conn::ConnectionManager;
use scrudb_protocol::pgwire::{
    BackendMessage, ErrorResponse, FieldDescription, FrontendMessage, PROTOCOL_VERSION_3, TxStatus,
    decode_frontend, decode_startup, encode_backend,
};

use crate::http_server::ServerMetrics;
use crate::{ApiError, Database, QueryOutput};

/// PostgreSQL OID for `TEXT` columns returned in `RowDescription`.
const PG_OID_TEXT: u32 = 25;

/// Default maximum wire packet size (64 MiB) accepted from a client.
const MAX_PACKET_LEN: usize = 64 * 1024 * 1024;

/// Default poll interval used by [`PgServer::serve_until`] when checking shutdown.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Default `server_version` value reported in `ParameterStatus`.
const SERVER_VERSION: &str = "16.0 (scrudb)";

/// Configuration for [`PgServer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgServerConfig {
    /// TCP socket address to bind (for example `"127.0.0.1:5432"` or `"127.0.0.1:0"`).
    pub listen_addr: String,
    /// Maximum number of concurrent client connections allowed.
    pub max_connections: usize,
}

impl Default for PgServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:5432".to_string(),
            max_connections: 64,
        }
    }
}

impl PgServerConfig {
    /// Creates a new [`PgServerConfig`] with the given listen address and connection limit.
    pub fn new(listen_addr: impl Into<String>, max_connections: usize) -> Self {
        Self {
            listen_addr: listen_addr.into(),
            max_connections,
        }
    }
}

/// Multi-threaded TCP server speaking the PostgreSQL v3 wire protocol.
#[derive(Debug)]
pub struct PgServer {
    listener: TcpListener,
    db: Database,
    conn_mgr: Arc<ConnectionManager>,
    metrics: ServerMetrics,
    config: PgServerConfig,
}

impl PgServer {
    /// Binds a new [`PgServer`] to `addr` backed by `db` with the given `max_connections`.
    ///
    /// Passing `"127.0.0.1:0"` lets the OS assign an ephemeral port, which can be
    /// inspected via [`PgServer::local_addr`].
    pub fn bind(addr: &str, db: Database, max_connections: usize) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let config = PgServerConfig::new(addr, max_connections);
        Ok(Self {
            listener,
            db,
            conn_mgr: Arc::new(ConnectionManager::new(max_connections)),
            metrics: ServerMetrics::new(max_connections),
            config,
        })
    }

    /// Binds a new [`PgServer`] using a [`PgServerConfig`].
    pub fn bind_config(config: PgServerConfig, db: Database) -> io::Result<Self> {
        let listener = TcpListener::bind(&config.listen_addr)?;
        let max_connections = config.max_connections;
        Ok(Self {
            listener,
            db,
            conn_mgr: Arc::new(ConnectionManager::new(max_connections)),
            metrics: ServerMetrics::new(max_connections),
            config,
        })
    }

    /// Returns the local socket address the server is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Returns the server configuration.
    pub fn config(&self) -> &PgServerConfig {
        &self.config
    }

    /// Returns a clone of the shared [`ConnectionManager`].
    pub fn connection_manager(&self) -> Arc<ConnectionManager> {
        Arc::clone(&self.conn_mgr)
    }

    /// Returns a clone of the shared [`ServerMetrics`].
    pub fn metrics(&self) -> ServerMetrics {
        self.metrics.clone()
    }

    /// Accepts and serves connections on dedicated worker threads until `shutdown` is set.
    ///
    /// The accept loop polls non-blockingly so setting `shutdown` to `true` causes a
    /// prompt, clean exit. All spawned connection handler threads are joined before
    /// returning.
    pub fn serve_until(self, shutdown: Arc<AtomicBool>) -> io::Result<()> {
        self.listener.set_nonblocking(true)?;
        let mut handles = Vec::new();

        while !shutdown.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let db = self.db.clone();
                    let conn_mgr = Arc::clone(&self.conn_mgr);
                    let metrics = self.metrics.clone();
                    let handle = thread::spawn(move || {
                        handle_connection_with_metrics(stream, db, conn_mgr, Some(&metrics));
                    });
                    handles.push(handle);
                }
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(err) => {
                    for handle in handles {
                        let _ = handle.join();
                    }
                    return Err(err);
                }
            }
        }

        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }
}

/// Handles a single PostgreSQL v3 client connection from startup until termination.
///
/// Supports optional `SSLRequest` negotiation (always declined with `'N'`),
/// `CancelRequest`, simple `Query` execution, `Sync`, and `Terminate`.
/// Enforces connection limits via `conn_mgr`, returning SQLSTATE `53300` when full.
pub fn handle_connection(stream: TcpStream, db: Database, conn_mgr: Arc<ConnectionManager>) {
    handle_connection_with_metrics(stream, db, conn_mgr, None);
}

fn handle_connection_with_metrics(
    mut stream: TcpStream,
    db: Database,
    conn_mgr: Arc<ConnectionManager>,
    metrics: Option<&ServerMetrics>,
) {
    let client_addr = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let startup = match read_startup_with_ssl_negotiation(&mut stream) {
        Ok(Some(msg)) => msg,
        Ok(None) | Err(_) => return,
    };

    let (version, params) = match startup {
        FrontendMessage::CancelRequest { pid, secret_key } => {
            conn_mgr.cancel_registry().cancel(pid, secret_key);
            return;
        }
        FrontendMessage::StartupMessage { version, params } => (version, params),
        _ => return,
    };

    if version != PROTOCOL_VERSION_3 {
        let err = ErrorResponse::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported PostgreSQL protocol version: {version}"),
        );
        let _ = send_backend(&mut stream, &BackendMessage::ErrorResponse(err));
        return;
    }

    let user = find_param(&params, "user").unwrap_or("scrudb");
    let database = find_param(&params, "database").unwrap_or("scrudb");

    let conn = match conn_mgr.acquire(user, database, client_addr) {
        Ok(handle) => handle,
        Err(db_err) => {
            let err = ErrorResponse::from_db_error(&db_err);
            let _ = send_backend(&mut stream, &BackendMessage::ErrorResponse(err));
            return;
        }
    };
    if let Some(m) = metrics {
        m.record_connection();
    }

    let token = conn.cancel_token();
    let startup_replies = [
        BackendMessage::AuthenticationOk,
        BackendMessage::ParameterStatus {
            name: "server_version".to_string(),
            value: SERVER_VERSION.to_string(),
        },
        BackendMessage::ParameterStatus {
            name: "client_encoding".to_string(),
            value: "UTF8".to_string(),
        },
        BackendMessage::BackendKeyData {
            pid: token.pid,
            secret_key: token.secret_key,
        },
        BackendMessage::ReadyForQuery(TxStatus::Idle),
    ];

    for reply in &startup_replies {
        if send_backend(&mut stream, reply).is_err() {
            return;
        }
    }

    let mut statements: HashMap<String, String> = HashMap::new();
    let mut portals: HashMap<String, String> = HashMap::new();
    let mut cursors: HashMap<String, (QueryOutput, usize)> = HashMap::new();

    while let Ok(Some(msg)) = read_frontend_message(&mut stream) {
        conn_mgr.touch(conn.id());

        match msg {
            FrontendMessage::Query(sql) => {
                if handle_cursor_or_simple(&mut stream, &db, &mut cursors, &sql, true, metrics)
                    .is_err()
                {
                    break;
                }
            }
            FrontendMessage::Parse {
                statement, query, ..
            } => {
                statements.insert(statement, query);
                if send_backend(&mut stream, &BackendMessage::ParseComplete).is_err() {
                    break;
                }
            }
            FrontendMessage::Bind {
                portal,
                statement,
                param_formats,
                params,
                ..
            } => {
                let raw = statements.get(&statement).cloned().unwrap_or_default();
                let bound = substitute_params(&raw, &param_formats, &params);
                portals.insert(portal, bound);
                if send_backend(&mut stream, &BackendMessage::BindComplete).is_err() {
                    break;
                }
            }
            FrontendMessage::Describe { .. } => {
                if send_backend(&mut stream, &BackendMessage::NoData).is_err() {
                    break;
                }
            }
            FrontendMessage::Execute { portal, .. } => {
                let sql = portals.get(&portal).cloned().unwrap_or_default();
                if handle_cursor_or_simple(&mut stream, &db, &mut cursors, &sql, false, metrics)
                    .is_err()
                {
                    break;
                }
            }
            FrontendMessage::Sync => {
                if send_backend(&mut stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
                    .is_err()
                {
                    break;
                }
            }
            FrontendMessage::Terminate => break,
            other => {
                let err = ErrorResponse::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("unsupported frontend message: {other:?}"),
                );
                if send_backend(&mut stream, &BackendMessage::ErrorResponse(err)).is_err() {
                    break;
                }
                if send_backend(&mut stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn find_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn param_format_at(param_formats: &[i16], index: usize) -> i16 {
    match param_formats.len() {
        0 => 0,
        1 => param_formats[0],
        _ => param_formats.get(index).copied().unwrap_or(0),
    }
}

fn format_bound_param(format: i16, bytes: &[u8]) -> String {
    if format == 1 {
        return match bytes.len() {
            1 => {
                if bytes[0] != 0 {
                    "TRUE".to_string()
                } else {
                    "FALSE".to_string()
                }
            }
            2 => i16::from_be_bytes([bytes[0], bytes[1]]).to_string(),
            4 => i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).to_string(),
            8 => i64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])
            .to_string(),
            _ => {
                let s = String::from_utf8_lossy(bytes);
                format!("'{}'", s.replace('\'', "''"))
            }
        };
    }

    let s = String::from_utf8_lossy(bytes);
    if s.parse::<i64>().is_ok()
        || s.parse::<f64>().is_ok()
        || s.eq_ignore_ascii_case("true")
        || s.eq_ignore_ascii_case("false")
    {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

fn substitute_params(sql: &str, param_formats: &[i16], params: &[Option<Vec<u8>>]) -> String {
    let mut out = sql.to_string();
    for (i, p) in params.iter().enumerate().rev() {
        let placeholder = format!("${}", i + 1);
        let replacement = match p {
            None => "NULL".to_string(),
            Some(bytes) => format_bound_param(param_format_at(param_formats, i), bytes),
        };
        out = out.replace(&placeholder, &replacement);
    }
    out
}

fn handle_cursor_or_simple(
    stream: &mut TcpStream,
    db: &Database,
    cursors: &mut HashMap<String, (QueryOutput, usize)>,
    sql: &str,
    send_ready: bool,
    metrics: Option<&ServerMetrics>,
) -> io::Result<()> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let upper = trimmed.to_ascii_uppercase();

    if upper.starts_with("DECLARE ")
        && let Some((for_idx, pat_len)) = upper
            .find(" CURSOR WITH HOLD FOR ")
            .map(|i| (i, " CURSOR WITH HOLD FOR ".len()))
            .or_else(|| {
                upper
                    .find(" CURSOR FOR ")
                    .map(|i| (i, " CURSOR FOR ".len()))
            })
    {
        let name_part = trimmed["DECLARE ".len()..].trim();
        let cursor_name = name_part
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        let inner_sql = trimmed[for_idx + pat_len..].trim();
        let start = Instant::now();
        match db.execute(inner_sql) {
            Ok(out) => {
                if let Some(m) = metrics {
                    m.record_query(start.elapsed(), true);
                }
                cursors.insert(cursor_name, (out, 0));
                send_backend(
                    stream,
                    &BackendMessage::CommandComplete("DECLARE CURSOR".to_string()),
                )?;
            }
            Err(err) => {
                if let Some(m) = metrics {
                    m.record_query(start.elapsed(), false);
                }
                if std::env::var_os("SCRUDB_LOG_ERRORS").is_some() {
                    eprintln!("[scrudb error] {err} | SQL: {inner_sql}");
                }
                send_backend(
                    stream,
                    &BackendMessage::ErrorResponse(api_error_to_wire(&err)),
                )?;
            }
        }
        return if send_ready {
            send_backend(stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
        } else {
            Ok(())
        };
    }

    if upper.starts_with("FETCH ") {
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let cursor_name = tokens.last().copied().unwrap_or("").trim_matches('"');
        let count: usize = tokens
            .iter()
            .find_map(|t| t.parse::<usize>().ok())
            .unwrap_or(1);
        if let Some((out, pos)) = cursors.get_mut(cursor_name) {
            let end = (*pos + count).min(out.rows.len());
            let slice = out.rows[*pos..end].to_vec();
            let fetched = slice.len();
            *pos = end;
            send_rows(stream, &out.columns, &slice)?;
            send_backend(
                stream,
                &BackendMessage::CommandComplete(format!("FETCH {fetched}")),
            )?;
        } else {
            let err = ErrorResponse::new(
                SqlState::new("34000"),
                format!("cursor `{cursor_name}` does not exist"),
            );
            send_backend(stream, &BackendMessage::ErrorResponse(err))?;
        }
        return if send_ready {
            send_backend(stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
        } else {
            Ok(())
        };
    }

    if upper.starts_with("CLOSE ") {
        let cursor_name = trimmed["CLOSE ".len()..].trim().trim_matches('"');
        cursors.remove(cursor_name);
        send_backend(
            stream,
            &BackendMessage::CommandComplete("CLOSE CURSOR".to_string()),
        )?;
        return if send_ready {
            send_backend(stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
        } else {
            Ok(())
        };
    }

    handle_simple_query_mode(stream, db, sql, send_ready, metrics)
}

fn send_rows(stream: &mut TcpStream, columns: &[String], rows: &[Vec<String>]) -> io::Result<()> {
    if !columns.is_empty() {
        let fields: Vec<FieldDescription> = columns
            .iter()
            .map(|name| {
                let oid = if name == "array" || name == "ordering" {
                    1009 // PostgreSQL `text[]` OID so psycopg3 decodes `{a,b}` arrays cleanly.
                } else {
                    PG_OID_TEXT
                };
                FieldDescription::text(name.clone(), oid)
            })
            .collect();
        send_backend(stream, &BackendMessage::RowDescription(fields))?;
        for row in rows {
            let values = row
                .iter()
                .map(|cell| {
                    if cell == "NULL" {
                        None
                    } else {
                        Some(cell.as_bytes().to_vec())
                    }
                })
                .collect();
            send_backend(stream, &BackendMessage::DataRow(values))?;
        }
    }
    Ok(())
}

fn handle_simple_query_mode(
    stream: &mut TcpStream,
    db: &Database,
    sql: &str,
    send_ready: bool,
    metrics: Option<&ServerMetrics>,
) -> io::Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        send_backend(stream, &BackendMessage::EmptyQueryResponse)?;
        return if send_ready {
            send_backend(stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
        } else {
            Ok(())
        };
    }

    let start = Instant::now();
    match db.execute(trimmed) {
        Ok(out) => {
            if let Some(m) = metrics {
                m.record_query(start.elapsed(), true);
            }
            send_rows(stream, &out.columns, &out.rows)?;
            let tag = command_complete_tag(trimmed, &out);
            send_backend(stream, &BackendMessage::CommandComplete(tag))?;
        }
        Err(err) => {
            if let Some(m) = metrics {
                m.record_query(start.elapsed(), false);
            }
            if std::env::var_os("SCRUDB_LOG_ERRORS").is_some() {
                eprintln!("[scrudb error] {err} | SQL: {trimmed}");
            }
            let wire_err = api_error_to_wire(&err);
            send_backend(stream, &BackendMessage::ErrorResponse(wire_err))?;
        }
    }

    if send_ready {
        send_backend(stream, &BackendMessage::ReadyForQuery(TxStatus::Idle))
    } else {
        Ok(())
    }
}

fn command_complete_tag(sql: &str, out: &QueryOutput) -> String {
    let first_word = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();

    match first_word.as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => format!("SELECT {}", out.rows.len()),
        "INSERT" => format!("INSERT 0 {}", out.affected_rows),
        "UPDATE" => format!("UPDATE {}", out.affected_rows),
        "DELETE" => format!("DELETE {}", out.affected_rows),
        "CREATE" => "CREATE TABLE".to_string(),
        "DROP" => "DROP TABLE".to_string(),
        "BEGIN" => "BEGIN".to_string(),
        "COMMIT" => "COMMIT".to_string(),
        "ROLLBACK" => "ROLLBACK".to_string(),
        _ if !out.columns.is_empty() => format!("SELECT {}", out.rows.len()),
        _ => "OK".to_string(),
    }
}

fn api_error_to_wire(err: &ApiError) -> ErrorResponse {
    let state = match err {
        ApiError::EmptySql => SqlState::SYNTAX_ERROR,
        ApiError::InvalidOptions(_) => SqlState::CONFIG_ERROR,
        ApiError::NotFound(_) => SqlState::UNDEFINED_TABLE,
        ApiError::ReadOnly => SqlState::READ_ONLY_SQL_TRANSACTION,
        ApiError::TransactionInactive | ApiError::TransactionActive => SqlState::DATA_EXCEPTION,
        ApiError::Sql(_) => SqlState::SYNTAX_ERROR,
        ApiError::Internal(_) => SqlState::INTERNAL_ERROR,
    };
    ErrorResponse::new(state, err.to_string())
}

fn send_backend(stream: &mut TcpStream, msg: &BackendMessage) -> io::Result<()> {
    let bytes = encode_backend(msg);
    stream.write_all(&bytes)?;
    stream.flush()
}

fn read_startup_with_ssl_negotiation(
    stream: &mut TcpStream,
) -> io::Result<Option<FrontendMessage>> {
    let first = match read_startup_packet(stream)? {
        Some(msg) => msg,
        None => return Ok(None),
    };

    if matches!(first, FrontendMessage::SslRequest) {
        // Decline TLS upgrade for the local dev server.
        stream.write_all(b"N")?;
        stream.flush()?;
        read_startup_packet(stream)
    } else {
        Ok(Some(first))
    }
}

fn read_startup_packet(stream: &mut TcpStream) -> io::Result<Option<FrontendMessage>> {
    let mut len_buf = [0u8; 4];
    if !read_exact_or_eof(stream, &mut len_buf)? {
        return Ok(None);
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if !(8..=MAX_PACKET_LEN).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid startup packet length: {len}"),
        ));
    }

    let mut packet = vec![0u8; len];
    packet[..4].copy_from_slice(&len_buf);
    stream.read_exact(&mut packet[4..])?;

    let (msg, _) = decode_startup(&packet)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(msg))
}

fn read_frontend_message(stream: &mut TcpStream) -> io::Result<Option<FrontendMessage>> {
    let mut header = [0u8; 5];
    if !read_exact_or_eof(stream, &mut header)? {
        return Ok(None);
    }

    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if !(4..=MAX_PACKET_LEN).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid pgwire frontend message length: {len}"),
        ));
    }

    let total = 1 + len;
    let mut packet = vec![0u8; total];
    packet[..5].copy_from_slice(&header);
    if len > 4 {
        stream.read_exact(&mut packet[5..])?;
    }

    let (msg, _) = decode_frontend(&packet)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(msg))
}

/// Reads exactly `buf.len()` bytes, returning `Ok(false)` on a clean EOF before any byte.
fn read_exact_or_eof(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<bool> {
    let mut read = 0;
    while read < buf.len() {
        match stream.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading pgwire frame",
                ));
            }
            Ok(n) => read += n,
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrudb_protocol::pgwire::{decode_backend, encode_frontend};

    fn read_backend(stream: &mut TcpStream) -> BackendMessage {
        let mut header = [0u8; 5];
        stream.read_exact(&mut header).expect("read backend header");
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let mut buf = vec![0u8; 1 + len];
        buf[..5].copy_from_slice(&header);
        if len > 4 {
            stream.read_exact(&mut buf[5..]).expect("read backend body");
        }
        decode_backend(&buf).expect("decode backend message").0
    }

    fn send_frontend(stream: &mut TcpStream, msg: &FrontendMessage) {
        let bytes = encode_frontend(msg);
        stream.write_all(&bytes).expect("write frontend message");
        stream.flush().expect("flush frontend message");
    }

    fn send_startup_and_expect_ready(stream: &mut TcpStream, user: &str, database: &str) {
        send_frontend(
            stream,
            &FrontendMessage::StartupMessage {
                version: PROTOCOL_VERSION_3,
                params: vec![
                    ("user".to_string(), user.to_string()),
                    ("database".to_string(), database.to_string()),
                ],
            },
        );

        assert_eq!(read_backend(stream), BackendMessage::AuthenticationOk);
        assert_eq!(
            read_backend(stream),
            BackendMessage::ParameterStatus {
                name: "server_version".to_string(),
                value: SERVER_VERSION.to_string(),
            }
        );
        assert_eq!(
            read_backend(stream),
            BackendMessage::ParameterStatus {
                name: "client_encoding".to_string(),
                value: "UTF8".to_string(),
            }
        );
        assert!(matches!(
            read_backend(stream),
            BackendMessage::BackendKeyData { .. }
        ));
        assert_eq!(
            read_backend(stream),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );
    }

    #[test]
    fn tcp_roundtrip_ssl_decline_create_insert_select_terminate() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let server = PgServer::bind("127.0.0.1:0", db, 4).expect("bind server");
        let addr = server.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);

        let server_thread = thread::spawn(move || server.serve_until(stop));

        let mut client = TcpStream::connect(addr).expect("connect");

        // Verify optional SSLRequest is declined with 'N'.
        send_frontend(&mut client, &FrontendMessage::SslRequest);
        let mut ssl_reply = [0u8; 1];
        client.read_exact(&mut ssl_reply).expect("read ssl reply");
        assert_eq!(ssl_reply, [b'N']);

        send_startup_and_expect_ready(&mut client, "alice", "scrudb");

        // CREATE TABLE
        send_frontend(
            &mut client,
            &FrontendMessage::Query("CREATE TABLE users (id INT, name TEXT)".to_string()),
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::CommandComplete("CREATE TABLE".to_string())
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );

        // INSERT
        send_frontend(
            &mut client,
            &FrontendMessage::Query(
                "INSERT INTO users (id, name) VALUES (1, 'alice'), (2, 'bob')".to_string(),
            ),
        );
        assert!(matches!(
            read_backend(&mut client),
            BackendMessage::CommandComplete(tag) if tag.starts_with("INSERT 0 ")
        ));
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );

        // SELECT
        send_frontend(
            &mut client,
            &FrontendMessage::Query("SELECT id, name FROM users ORDER BY id".to_string()),
        );
        match read_backend(&mut client) {
            BackendMessage::RowDescription(fields) => {
                let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                assert_eq!(names, vec!["id", "name"]);
            }
            other => panic!("expected RowDescription, got {other:?}"),
        }
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::DataRow(vec![Some(b"1".to_vec()), Some(b"alice".to_vec())])
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::DataRow(vec![Some(b"2".to_vec()), Some(b"bob".to_vec())])
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::CommandComplete("SELECT 2".to_string())
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );

        send_frontend(&mut client, &FrontendMessage::Terminate);
        drop(client);

        shutdown.store(true, Ordering::Relaxed);
        server_thread
            .join()
            .expect("join server")
            .expect("server ok");
    }

    #[test]
    fn tcp_enforces_max_connections_with_53300() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let server = PgServer::bind("127.0.0.1:0", db, 1).expect("bind server");
        let addr = server.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);

        let server_thread = thread::spawn(move || server.serve_until(stop));

        let mut client1 = TcpStream::connect(addr).expect("connect client1");
        send_startup_and_expect_ready(&mut client1, "u1", "scrudb");

        let mut client2 = TcpStream::connect(addr).expect("connect client2");
        send_frontend(
            &mut client2,
            &FrontendMessage::StartupMessage {
                version: PROTOCOL_VERSION_3,
                params: vec![("user".to_string(), "u2".to_string())],
            },
        );
        match read_backend(&mut client2) {
            BackendMessage::ErrorResponse(err) => {
                assert_eq!(err.code, SqlState::TOO_MANY_CONNECTIONS.as_str());
            }
            other => panic!("expected ErrorResponse(53300), got {other:?}"),
        }

        send_frontend(&mut client1, &FrontendMessage::Terminate);
        drop(client1);
        drop(client2);

        shutdown.store(true, Ordering::Relaxed);
        server_thread
            .join()
            .expect("join server")
            .expect("server ok");
    }

    #[test]
    fn tcp_error_response_keeps_session_usable() {
        let db = Database::open_in_memory().expect("open in-memory db");
        let server = PgServer::bind("127.0.0.1:0", db, 2).expect("bind server");
        let addr = server.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);

        let server_thread = thread::spawn(move || server.serve_until(stop));

        let mut client = TcpStream::connect(addr).expect("connect");
        send_startup_and_expect_ready(&mut client, "dev", "scrudb");

        send_frontend(
            &mut client,
            &FrontendMessage::Query("SELECT * FROM missing_table".to_string()),
        );
        assert!(matches!(
            read_backend(&mut client),
            BackendMessage::ErrorResponse(_)
        ));
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );

        send_frontend(
            &mut client,
            &FrontendMessage::Query("SELECT 42".to_string()),
        );
        assert!(matches!(
            read_backend(&mut client),
            BackendMessage::RowDescription(_)
        ));
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::DataRow(vec![Some(b"42".to_vec())])
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::CommandComplete("SELECT 1".to_string())
        );
        assert_eq!(
            read_backend(&mut client),
            BackendMessage::ReadyForQuery(TxStatus::Idle)
        );

        send_frontend(&mut client, &FrontendMessage::Terminate);
        drop(client);

        shutdown.store(true, Ordering::Relaxed);
        server_thread
            .join()
            .expect("join server")
            .expect("server ok");
    }
}
