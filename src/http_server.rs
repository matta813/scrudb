//! Minimal pure-stdlib HTTP/1.1 observability and optional query server.
//!
//! Exposes:
//! - `GET /healthz` — liveness probe (`HealthResponse` JSON)
//! - `GET /readyz` — readiness probe (`200` when ready, `503` otherwise)
//! - `GET /metrics` — Prometheus text exposition from [`MetricsRegistry`]
//! - `POST /query` — optional JSON SQL API (`HttpQueryRequest` / `HttpQueryResponse`),
//!   disabled by default

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use scrudb_common::DbError;
use scrudb_common::metrics::{
    Counter, DEFAULT_LATENCY_BUCKETS_MS, Gauge, Histogram, MetricsRegistry,
};
use scrudb_protocol::conn::ConnectionManager;
use scrudb_protocol::http::{HealthResponse, HttpQueryRequest, HttpQueryResponse};

use crate::{ApiError, Database, QueryOutput};

/// Default poll interval used by [`HttpServer::serve_until`] when checking shutdown.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Maximum HTTP request header line count.
const MAX_HEADER_LINES: usize = 64;

/// Maximum HTTP request line or header line length in bytes.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Maximum HTTP request body length accepted for `POST /query` (1 MiB).
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Shared runtime metrics wired into both [`crate::pgwire_server::PgServer`] and [`HttpServer`].
#[derive(Clone, Debug)]
pub struct ServerMetrics {
    registry: MetricsRegistry,
    queries_total: Arc<Counter>,
    query_errors_total: Arc<Counter>,
    connections_total: Arc<Counter>,
    active_connections: Arc<Gauge>,
    max_connections: Arc<Gauge>,
    query_duration_ms: Arc<Histogram>,
    http_requests_total: Arc<Counter>,
    ready: Arc<Gauge>,
}

impl ServerMetrics {
    /// Creates a new [`ServerMetrics`] backed by a fresh [`MetricsRegistry`].
    pub fn new(max_connections: usize) -> Self {
        let registry = MetricsRegistry::new();
        let queries_total = registry.counter("scrudb_queries_total", "Total SQL queries executed");
        let query_errors_total =
            registry.counter("scrudb_query_errors_total", "Total SQL queries that failed");
        let connections_total = registry.counter(
            "scrudb_connections_total",
            "Total pgwire client connections accepted",
        );
        let active_connections =
            registry.gauge("scrudb_active_connections", "Active pgwire connections");
        let max_connections_gauge = registry.gauge(
            "scrudb_max_connections",
            "Configured maximum concurrent pgwire connections",
        );
        max_connections_gauge.set(max_connections as i64);
        let query_duration_ms = registry.histogram(
            "scrudb_query_duration_ms",
            "SQL query execution latency in milliseconds",
            DEFAULT_LATENCY_BUCKETS_MS,
        );
        let http_requests_total = registry.counter(
            "scrudb_http_requests_total",
            "Total HTTP requests handled by the observability listener",
        );
        let ready = registry.gauge("scrudb_ready", "Whether the server is ready (1) or not (0)");

        Self {
            registry,
            queries_total,
            query_errors_total,
            connections_total,
            active_connections,
            max_connections: max_connections_gauge,
            query_duration_ms,
            http_requests_total,
            ready,
        }
    }

    /// Returns a reference to the underlying [`MetricsRegistry`].
    pub fn registry(&self) -> &MetricsRegistry {
        &self.registry
    }

    /// Records a newly accepted pgwire client connection.
    pub fn record_connection(&self) {
        self.connections_total.inc();
    }

    /// Records a completed SQL query execution.
    pub fn record_query(&self, duration: Duration, ok: bool) {
        self.queries_total.inc();
        if !ok {
            self.query_errors_total.inc();
        }
        let ms = duration.as_millis().min(u64::MAX as u128) as u64;
        self.query_duration_ms.observe(ms);
    }

    /// Records an incoming HTTP request.
    pub fn record_http_request(&self) {
        self.http_requests_total.inc();
    }

    /// Synchronizes live gauge values from the connection manager and readiness flag.
    pub fn sync_gauges(&self, conn_mgr: &ConnectionManager, is_ready: bool) {
        self.active_connections.set(conn_mgr.active_count() as i64);
        self.max_connections.set(conn_mgr.max_connections() as i64);
        self.ready.set(i64::from(is_ready));
    }

    /// Renders all metrics in Prometheus text exposition format.
    pub fn render_prometheus(&self, conn_mgr: &ConnectionManager, is_ready: bool) -> String {
        self.sync_gauges(conn_mgr, is_ready);
        self.registry.render_prometheus()
    }
}

/// Multi-threaded pure-stdlib HTTP listener for health, readiness, metrics, and optional query API.
#[derive(Debug)]
pub struct HttpServer {
    listener: TcpListener,
    db: Database,
    conn_mgr: Arc<ConnectionManager>,
    metrics: ServerMetrics,
    ready: Arc<AtomicBool>,
    query_enabled: bool,
}

impl HttpServer {
    /// Binds a new [`HttpServer`] to `addr`.
    ///
    /// Passing `"127.0.0.1:0"` lets the OS assign an ephemeral port, which can be
    /// inspected via [`HttpServer::local_addr`].
    pub fn bind(
        addr: &str,
        db: Database,
        conn_mgr: Arc<ConnectionManager>,
        metrics: ServerMetrics,
        ready: Arc<AtomicBool>,
        query_enabled: bool,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        Ok(Self {
            listener,
            db,
            conn_mgr,
            metrics,
            ready,
            query_enabled,
        })
    }

    /// Returns the local socket address the HTTP server is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts and handles HTTP requests until `shutdown` is set to `true`.
    pub fn serve_until(self, shutdown: Arc<AtomicBool>) -> io::Result<()> {
        self.listener.set_nonblocking(true)?;
        let mut handles = Vec::new();

        while !shutdown.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let db = self.db.clone();
                    let conn_mgr = Arc::clone(&self.conn_mgr);
                    let metrics = self.metrics.clone();
                    let ready = Arc::clone(&self.ready);
                    let query_enabled = self.query_enabled;
                    let handle = thread::spawn(move || {
                        handle_http_connection(
                            stream,
                            &db,
                            &conn_mgr,
                            &metrics,
                            &ready,
                            query_enabled,
                        );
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

struct ParsedRequest {
    method: String,
    path: String,
    body: String,
}

fn read_request(stream: &TcpStream) -> io::Result<Option<ParsedRequest>> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    if request_line.len() > MAX_HEADER_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request line too large",
        ));
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP target"))?;
    let path = target.split('?').next().unwrap_or(target).to_string();

    let mut content_length = 0usize;
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header line too large",
            ));
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse::<usize>().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
            })?;
            if content_length > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request body too large",
                ));
            }
        }
    }

    let mut body_buf = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_buf)?;
    }
    let body = String::from_utf8(body_buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "request body must be UTF-8"))?;

    Ok(Some(ParsedRequest { method, path, body }))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn handle_http_connection(
    mut stream: TcpStream,
    db: &Database,
    conn_mgr: &ConnectionManager,
    metrics: &ServerMetrics,
    ready: &AtomicBool,
    query_enabled: bool,
) {
    let req = match read_request(&stream) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(err) => {
            let body = HttpQueryResponse::from_db_error(&DbError::invalid_input(err.to_string()))
                .to_json();
            write_response(&mut stream, 400, "Bad Request", "application/json", &body);
            return;
        }
    };

    metrics.record_http_request();

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => {
            let payload = HealthResponse {
                status: "ok".to_string(),
                version: crate::version().to_string(),
                active_connections: conn_mgr.active_count(),
                max_connections: conn_mgr.max_connections(),
            };
            write_response(
                &mut stream,
                200,
                "OK",
                "application/json",
                &payload.to_json(),
            );
        }
        ("GET", "/readyz") => {
            let is_ready = ready.load(Ordering::Acquire);
            let payload = HealthResponse {
                status: if is_ready { "ok" } else { "not_ready" }.to_string(),
                version: crate::version().to_string(),
                active_connections: conn_mgr.active_count(),
                max_connections: conn_mgr.max_connections(),
            };
            if is_ready {
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    "application/json",
                    &payload.to_json(),
                );
            } else {
                write_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "application/json",
                    &payload.to_json(),
                );
            }
        }
        ("GET", "/metrics") => {
            let is_ready = ready.load(Ordering::Acquire);
            let body = metrics.render_prometheus(conn_mgr, is_ready);
            write_response(
                &mut stream,
                200,
                "OK",
                "text/plain; version=0.0.4; charset=utf-8",
                &body,
            );
        }
        ("POST", "/query") => {
            if !query_enabled {
                let err = DbError::config_error("HTTP /query endpoint is disabled");
                write_response(
                    &mut stream,
                    403,
                    "Forbidden",
                    "application/json",
                    &HttpQueryResponse::from_db_error(&err).to_json(),
                );
                return;
            }
            let parsed = match HttpQueryRequest::from_json(&req.body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    write_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "application/json",
                        &HttpQueryResponse::from_db_error(&err).to_json(),
                    );
                    return;
                }
            };
            let sql = parsed.sql.trim();
            let start = Instant::now();
            match db.execute(sql) {
                Ok(out) => {
                    metrics.record_query(start.elapsed(), true);
                    let rows = out
                        .rows
                        .into_iter()
                        .map(|row| {
                            row.into_iter()
                                .map(|cell| if cell == "NULL" { None } else { Some(cell) })
                                .collect()
                        })
                        .collect();
                    let tag = http_command_tag(sql, &out.columns, &out.affected_rows);
                    let resp = HttpQueryResponse::ok(out.columns, rows, tag);
                    write_response(&mut stream, 200, "OK", "application/json", &resp.to_json());
                }
                Err(err) => {
                    metrics.record_query(start.elapsed(), false);
                    let db_err = api_error_to_db_error(&err);
                    write_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "application/json",
                        &HttpQueryResponse::from_db_error(&db_err).to_json(),
                    );
                }
            }
        }
        (_, "/healthz" | "/readyz" | "/metrics" | "/query") => {
            write_response(
                &mut stream,
                405,
                "Method Not Allowed",
                "application/json",
                "{\"error\":\"method not allowed\"}",
            );
        }
        _ => {
            write_response(
                &mut stream,
                404,
                "Not Found",
                "application/json",
                "{\"error\":\"not found\"}",
            );
        }
    }
}

fn http_command_tag(sql: &str, columns: &[String], affected_rows: &u64) -> String {
    let first_word = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    match first_word.as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => format!("SELECT {}", columns.len()),
        "INSERT" => format!("INSERT 0 {affected_rows}"),
        "UPDATE" => format!("UPDATE {affected_rows}"),
        "DELETE" => format!("DELETE {affected_rows}"),
        "CREATE" => "CREATE TABLE".to_string(),
        "DROP" => "DROP TABLE".to_string(),
        _ if !columns.is_empty() => "SELECT".to_string(),
        _ => "OK".to_string(),
    }
}

fn api_error_to_db_error(err: &ApiError) -> DbError {
    match err {
        ApiError::EmptySql | ApiError::Sql(_) => DbError::syntax(err.to_string()),
        ApiError::InvalidOptions(_) => DbError::config_error(err.to_string()),
        ApiError::NotFound(_) => DbError::undefined_table(err.to_string()),
        ApiError::ReadOnly => DbError::read_only_sql_transaction(err.to_string()),
        ApiError::TransactionInactive | ApiError::TransactionActive => {
            DbError::invalid_input(err.to_string())
        }
        ApiError::Internal(_) => DbError::internal(err.to_string()),
    }
}

#[allow(dead_code)]
fn _keep_query_output_doc(_: &QueryOutput) {}
