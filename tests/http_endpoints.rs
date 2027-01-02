//! Integration tests for live HTTP `/healthz`, `/readyz`, `/metrics`, and optional `/query` endpoints.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use scrudb::Database;
use scrudb::http_server::{HttpServer, ServerMetrics};
use scrudb_protocol::conn::ConnectionManager;
use scrudb_protocol::http::{HealthResponse, HttpQueryRequest, HttpQueryResponse};

fn scrudb_bin() -> &'static str {
    env!("CARGO_BIN_EXE_scrudb")
}

fn free_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("scrudb-http-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .unwrap();
    (status, resp_body.to_string())
}

fn wait_for_healthz(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("HTTP server at {addr} did not become reachable in time");
}

#[test]
fn readyz_transitions_from_503_to_200() {
    let db = Database::open_in_memory().unwrap();
    let conn_mgr = Arc::new(ConnectionManager::new(16));
    let metrics = ServerMetrics::new(16);
    let ready = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));

    let server = HttpServer::bind(
        "127.0.0.1:0",
        db,
        conn_mgr,
        metrics,
        Arc::clone(&ready),
        false,
    )
    .unwrap();
    let addr = server.local_addr().unwrap();
    let stop = Arc::clone(&shutdown);
    let handle = thread::spawn(move || server.serve_until(stop).unwrap());

    let (status, body) = http_request(addr, "GET", "/readyz", "");
    assert_eq!(status, 503);
    let health = HealthResponse::from_json(&body).unwrap();
    assert_eq!(health.status, "not_ready");

    let (status, body) = http_request(addr, "GET", "/healthz", "");
    assert_eq!(status, 200);
    let health = HealthResponse::from_json(&body).unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.max_connections, 16);

    ready.store(true, Ordering::Release);
    let (status, body) = http_request(addr, "GET", "/readyz", "");
    assert_eq!(status, 200);
    let health = HealthResponse::from_json(&body).unwrap();
    assert_eq!(health.status, "ok");

    shutdown.store(true, Ordering::Release);
    handle.join().unwrap();
}

#[test]
fn serve_exposes_healthz_readyz_metrics_and_gates_query() {
    let dir = temp_dir("gated");
    let pg_addr = free_addr();
    let http_addr = free_addr();

    let _child = ChildGuard(
        Command::new(scrudb_bin())
            .args([
                "serve",
                "--listen",
                &pg_addr.to_string(),
                "--data-dir",
                dir.to_str().unwrap(),
                "--metrics-listen",
                &http_addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    wait_for_healthz(http_addr);

    let (status, body) = http_request(http_addr, "GET", "/healthz", "");
    assert_eq!(status, 200);
    let health = HealthResponse::from_json(&body).unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, scrudb::version());

    let (status, body) = http_request(http_addr, "GET", "/readyz", "");
    assert_eq!(status, 200);
    let ready = HealthResponse::from_json(&body).unwrap();
    assert_eq!(ready.status, "ok");

    let (status, body) = http_request(http_addr, "GET", "/metrics", "");
    assert_eq!(status, 200);
    assert!(body.contains("# TYPE scrudb_queries_total counter"));
    assert!(body.contains("scrudb_ready 1"));
    assert!(body.contains("scrudb_active_connections 0"));
    assert!(body.contains("scrudb_http_requests_total "));

    let query_body = HttpQueryRequest {
        sql: "SELECT 1".to_string(),
        params: Vec::new(),
        timeout_ms: None,
    }
    .to_json();
    let (status, body) = http_request(http_addr, "POST", "/query", &query_body);
    assert_eq!(status, 403);
    let resp = HttpQueryResponse::from_json(&body).unwrap();
    assert!(resp.error.unwrap().contains("disabled"));

    let (status, _) = http_request(http_addr, "GET", "/does-not-exist", "");
    assert_eq!(status, 404);

    let (status, _) = http_request(http_addr, "POST", "/healthz", "");
    assert_eq!(status, 405);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_http_query_executes_sql_and_updates_metrics() {
    let dir = temp_dir("query-enabled");
    let pg_addr = free_addr();
    let http_addr = free_addr();

    let _child = ChildGuard(
        Command::new(scrudb_bin())
            .args([
                "serve",
                "--listen",
                &pg_addr.to_string(),
                "--data-dir",
                dir.to_str().unwrap(),
                "--metrics-listen",
                &http_addr.to_string(),
                "--enable-http-query",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    wait_for_healthz(http_addr);

    for sql in [
        "CREATE TABLE items (id INT, name TEXT)",
        "INSERT INTO items VALUES (1, 'alpha'), (2, 'beta')",
    ] {
        let req = HttpQueryRequest {
            sql: sql.to_string(),
            params: Vec::new(),
            timeout_ms: None,
        }
        .to_json();
        let (status, body) = http_request(http_addr, "POST", "/query", &req);
        assert_eq!(status, 200, "SQL failed: {sql} -> {body}");
    }

    let select_req = HttpQueryRequest {
        sql: "SELECT id, name FROM items ORDER BY id".to_string(),
        params: Vec::new(),
        timeout_ms: None,
    }
    .to_json();
    let (status, body) = http_request(http_addr, "POST", "/query", &select_req);
    assert_eq!(status, 200);
    let resp = HttpQueryResponse::from_json(&body).unwrap();
    assert_eq!(resp.columns, vec!["id", "name"]);
    assert_eq!(resp.row_count, 2);
    assert_eq!(
        resp.rows,
        vec![
            vec![Some("1".to_string()), Some("alpha".to_string())],
            vec![Some("2".to_string()), Some("beta".to_string())],
        ]
    );

    let bad_req = HttpQueryRequest {
        sql: "SELECT * FROM missing_table".to_string(),
        params: Vec::new(),
        timeout_ms: None,
    }
    .to_json();
    let (status, body) = http_request(http_addr, "POST", "/query", &bad_req);
    assert_eq!(status, 400);
    let err_resp = HttpQueryResponse::from_json(&body).unwrap();
    assert!(err_resp.error.is_some());

    let (status, metrics) = http_request(http_addr, "GET", "/metrics", "");
    assert_eq!(status, 200);
    assert!(
        metrics.contains("scrudb_queries_total 4\n"),
        "unexpected metrics:\n{metrics}"
    );
    assert!(
        metrics.contains("scrudb_query_errors_total 1\n"),
        "unexpected metrics:\n{metrics}"
    );
    assert!(
        metrics.contains("scrudb_query_duration_ms_count 4\n"),
        "unexpected metrics:\n{metrics}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_help_documents_http_flags() {
    let output = Command::new(scrudb_bin())
        .args(["serve", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--metrics-listen"));
    assert!(stdout.contains("--enable-http-query"));
    assert!(stdout.contains("SCRUDB_METRICS_LISTEN_ADDR"));
}
