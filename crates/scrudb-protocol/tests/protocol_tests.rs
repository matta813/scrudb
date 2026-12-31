//! Integration tests for Milestone M10 (`scrudb-protocol`).

use std::time::Duration;

use scrudb_common::{DbError, SqlState};
use scrudb_protocol::auth::{
    ScramVerifier, TlsConfig, base64_decode, base64_encode, compute_client_proof, constant_time_eq,
    hmac_sha256, pbkdf2_hmac_sha256, sha256,
};
use scrudb_protocol::conn::{CancelToken, CancellationRegistry, ConnectionManager};
use scrudb_protocol::copy::{
    CopyFormat, CopyOptions, format_row, format_stream, parse_row, parse_stream,
};
use scrudb_protocol::http::{HealthResponse, HttpQueryRequest, HttpQueryResponse};
use scrudb_protocol::pgwire::{
    BackendMessage, DescribeTarget, ErrorResponse, ExtendedSession, FieldDescription,
    FrontendMessage, PROTOCOL_VERSION_3, TxStatus, decode_backend, decode_frontend, decode_startup,
    encode_backend, encode_frontend,
};
use scrudb_protocol::rbac::{AccessControl, INSUFFICIENT_PRIVILEGE, Privilege, Role};
use scrudb_protocol::repl::{
    MetaCommand, TableStyle, format_table, format_table_with_style, parse_meta_command,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn pgwire_simple_query_roundtrip() {
    // Startup handshake
    let startup = FrontendMessage::StartupMessage {
        version: PROTOCOL_VERSION_3,
        params: vec![
            ("user".into(), "alice".into()),
            ("database".into(), "scrudb".into()),
        ],
    };
    let wire = encode_frontend(&startup);
    let (decoded, consumed) = decode_startup(&wire).unwrap();
    assert_eq!(consumed, wire.len());
    assert_eq!(decoded, startup);

    // SSLRequest & CancelRequest
    let ssl_wire = encode_frontend(&FrontendMessage::SslRequest);
    assert_eq!(
        decode_startup(&ssl_wire).unwrap().0,
        FrontendMessage::SslRequest
    );

    let cancel = FrontendMessage::CancelRequest {
        pid: 1234,
        secret_key: 0xdead_beef,
    };
    let cancel_wire = encode_frontend(&cancel);
    assert_eq!(decode_startup(&cancel_wire).unwrap().0, cancel);

    // Backend startup sequence
    let server_msgs = vec![
        BackendMessage::AuthenticationOk,
        BackendMessage::ParameterStatus {
            name: "server_version".into(),
            value: "16.0".into(),
        },
        BackendMessage::BackendKeyData {
            pid: 1234,
            secret_key: 0xdead_beef,
        },
        BackendMessage::ReadyForQuery(TxStatus::Idle),
    ];
    let mut stream = Vec::new();
    for m in &server_msgs {
        stream.extend_from_slice(&encode_backend(m));
    }
    let mut offset = 0;
    for expected in &server_msgs {
        let (got, n) = decode_backend(&stream[offset..]).unwrap();
        assert_eq!(&got, expected);
        offset += n;
    }
    assert_eq!(offset, stream.len());

    // Simple Query -> RowDescription -> DataRow -> CommandComplete -> ReadyForQuery -> Terminate
    let q = FrontendMessage::Query("SELECT id, name FROM users".into());
    let q_wire = encode_frontend(&q);
    assert_eq!(decode_frontend(&q_wire).unwrap().0, q);

    let result_msgs = vec![
        BackendMessage::RowDescription(vec![
            FieldDescription::text("id", 23),
            FieldDescription::text("name", 25),
        ]),
        BackendMessage::DataRow(vec![Some(b"1".to_vec()), Some(b"Alice".to_vec())]),
        BackendMessage::DataRow(vec![Some(b"2".to_vec()), None]),
        BackendMessage::CommandComplete("SELECT 2".into()),
        BackendMessage::EmptyQueryResponse,
        BackendMessage::ErrorResponse(ErrorResponse::from_db_error(&DbError::syntax(
            "unexpected EOF",
        ))),
        BackendMessage::ReadyForQuery(TxStatus::InTransaction),
    ];
    for expected in &result_msgs {
        let bytes = encode_backend(expected);
        let (got, n) = decode_backend(&bytes).unwrap();
        assert_eq!(n, bytes.len());
        assert_eq!(&got, expected);
    }

    let term = encode_frontend(&FrontendMessage::Terminate);
    assert_eq!(
        decode_frontend(&term).unwrap().0,
        FrontendMessage::Terminate
    );
}

#[test]
fn pgwire_extended_query_and_copy_roundtrip() {
    let mut session = ExtendedSession::new();

    // Parse -> ParseComplete
    let parse_msg = FrontendMessage::Parse {
        statement: "stmt1".into(),
        query: "SELECT * FROM items WHERE id = $1".into(),
        param_types: vec![23],
    };
    let (decoded_parse, _) = decode_frontend(&encode_frontend(&parse_msg)).unwrap();
    if let FrontendMessage::Parse {
        statement,
        query,
        param_types,
    } = decoded_parse
    {
        session.parse(statement, query, param_types);
    } else {
        panic!("expected Parse");
    }
    assert_eq!(session.statement_count(), 1);
    assert_eq!(
        decode_backend(&encode_backend(&BackendMessage::ParseComplete))
            .unwrap()
            .0,
        BackendMessage::ParseComplete
    );

    // Bind -> BindComplete
    let bind_msg = FrontendMessage::Bind {
        portal: "p1".into(),
        statement: "stmt1".into(),
        param_formats: vec![0],
        params: vec![Some(b"42".to_vec())],
        result_formats: vec![0],
    };
    let (decoded_bind, _) = decode_frontend(&encode_frontend(&bind_msg)).unwrap();
    if let FrontendMessage::Bind {
        portal,
        statement,
        param_formats,
        params,
        result_formats,
    } = decoded_bind
    {
        session
            .bind(portal, &statement, param_formats, params, result_formats)
            .unwrap();
    } else {
        panic!("expected Bind");
    }
    let portal = session.get_portal("p1").unwrap();
    assert_eq!(portal.query, "SELECT * FROM items WHERE id = $1");
    assert_eq!(portal.params, vec![Some(b"42".to_vec())]);
    assert_eq!(
        decode_backend(&encode_backend(&BackendMessage::BindComplete))
            .unwrap()
            .0,
        BackendMessage::BindComplete
    );

    // Describe, Execute, Sync
    let describe = FrontendMessage::Describe {
        target: DescribeTarget::Portal,
        name: "p1".into(),
    };
    assert_eq!(
        decode_frontend(&encode_frontend(&describe)).unwrap().0,
        describe
    );
    assert_eq!(
        decode_backend(&encode_backend(&BackendMessage::NoData))
            .unwrap()
            .0,
        BackendMessage::NoData
    );

    let exec = FrontendMessage::Execute {
        portal: "p1".into(),
        max_rows: 100,
    };
    assert_eq!(decode_frontend(&encode_frontend(&exec)).unwrap().0, exec);
    assert_eq!(
        decode_frontend(&encode_frontend(&FrontendMessage::Sync))
            .unwrap()
            .0,
        FrontendMessage::Sync
    );
    session.clear_portals();
    assert_eq!(session.portal_count(), 0);

    // Bind to missing statement fails with SQLSTATE 26000
    let err = session
        .bind("p2", "missing", vec![], vec![], vec![])
        .unwrap_err();
    assert_eq!(err.sql_state().as_str(), "26000");

    // COPY messages
    for msg in [
        FrontendMessage::CopyData(b"1,alice\n".to_vec()),
        FrontendMessage::CopyDone,
        FrontendMessage::CopyFail("abort".into()),
    ] {
        assert_eq!(decode_frontend(&encode_frontend(&msg)).unwrap().0, msg);
    }
    for msg in [
        BackendMessage::CopyInResponse {
            format: 0,
            column_formats: vec![0, 0],
        },
        BackendMessage::CopyOutResponse {
            format: 0,
            column_formats: vec![0, 0],
        },
    ] {
        assert_eq!(decode_backend(&encode_backend(&msg)).unwrap().0, msg);
    }
}

#[test]
fn scram_sha256_and_tls_config() {
    // NIST SHA-256 test vector for "abc"
    assert_eq!(
        hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Base64 round-trip
    let sample = b"scrudb-scram-test";
    assert_eq!(base64_decode(&base64_encode(sample)).unwrap(), sample);
    // HMAC & PBKDF2 sanity
    let mac = hmac_sha256(b"key", b"data");
    assert_eq!(mac.len(), 32);
    let dk = pbkdf2_hmac_sha256(b"password", b"salt", 10);
    assert_eq!(dk.len(), 32);
    assert!(constant_time_eq(&dk, &dk));
    assert!(!constant_time_eq(&dk, &mac));

    // SCRAM-SHA-256 verifier round-trip
    let password = "correct-horse-battery-staple";
    let salt = b"random-salt-16by".to_vec();
    let iterations = 64;
    let verifier = ScramVerifier::from_password(password, salt.clone(), iterations);

    // Zero plaintext password in Debug output
    let dbg = format!("{verifier:?}");
    assert!(!dbg.contains(password));
    assert!(dbg.contains("<redacted>"));

    let client_nonce = "cNonce123";
    let server_nonce = "sNonce456";
    let server_first = verifier.server_first_message(client_nonce, server_nonce);
    assert!(server_first.starts_with("r=cNonce123sNonce456,s="));
    assert!(server_first.ends_with(",i=64"));

    let client_first_bare = format!("n=alice,r={client_nonce}");
    let client_final_without_proof = format!("c=biws,r={client_nonce}{server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{client_final_without_proof}");

    let proof = compute_client_proof(password, &salt, iterations, &auth_message);
    let server_final = verifier
        .server_final_message(&auth_message, &proof)
        .unwrap();
    assert!(server_final.starts_with("v="));

    // Wrong password must fail
    let bad_proof = compute_client_proof("wrong-password", &salt, iterations, &auth_message);
    let err = verifier
        .server_final_message(&auth_message, &bad_proof)
        .unwrap_err();
    assert_eq!(err.sql_state().as_str(), "28P01");

    // TLS config reloadable version counter
    let mut tls = TlsConfig::new("/etc/scrudb/cert.pem", "/etc/scrudb/key.pem")
        .with_mtls("/etc/scrudb/ca.pem");
    assert!(tls.validate().is_ok());
    assert!(tls.require_client_cert);
    assert_eq!(tls.version(), 1);
    let v2 = tls.reload("/etc/scrudb/cert-v2.pem", "/etc/scrudb/key-v2.pem");
    assert_eq!(v2, 2);
    assert_eq!(tls.version(), 2);
}

#[test]
fn copy_csv_tsv_jsonl_roundtrip() {
    let headers = vec!["id".to_string(), "name".to_string(), "note".to_string()];
    let rows = vec![
        vec![
            Some("1".into()),
            Some("Alice, A.".into()),
            Some("said \"hi\"\nline2".into()),
        ],
        vec![Some("2".into()), None, Some("plain".into())],
    ];

    // CSV with header, quotes, commas, newlines, NULLs
    let mut csv_opts = CopyOptions::csv();
    csv_opts.header = true;
    let csv_text = format_stream(Some(&headers), &rows, &csv_opts);
    let (got_hdr, got_rows) = parse_stream(&csv_text, &csv_opts).unwrap();
    assert_eq!(got_hdr, Some(headers.clone()));
    assert_eq!(got_rows, rows);

    // Single-row TSV round-trip
    let tsv_opts = CopyOptions::tsv();
    let tsv_row = vec![Some("1".into()), None, Some("a\tb\nc\\d".into())];
    let tsv_line = format_row(&tsv_row, &tsv_opts);
    assert_eq!(parse_row(&tsv_line, &tsv_opts).unwrap(), tsv_row);

    // JSONL with header (objects)
    let mut jsonl_opts = CopyOptions::jsonl();
    jsonl_opts.header = true;
    assert_eq!(jsonl_opts.format, CopyFormat::Jsonl);
    let jsonl_text = format_stream(Some(&headers), &rows, &jsonl_opts);
    let (j_hdr, j_rows) = parse_stream(&jsonl_text, &jsonl_opts).unwrap();
    assert_eq!(j_hdr, Some(headers));
    assert_eq!(j_rows, rows);
}

#[test]
fn rbac_inheritance_and_checks() {
    let mut ac = AccessControl::new();
    ac.create_role(Role::new("reader"));
    ac.create_role(Role::new("writer"));
    ac.create_role(Role::new("alice"));
    ac.create_role(Role::superuser("admin"));

    ac.grant_privilege("reader", "users", Privilege::Select)
        .unwrap();
    ac.grant_privilege("writer", "users", Privilege::Insert)
        .unwrap();
    ac.grant_role("reader", "writer").unwrap();
    ac.grant_role("writer", "alice").unwrap();

    // Multi-level inheritance: alice -> writer -> reader
    assert!(ac.has_privilege("alice", "users", Privilege::Select));
    assert!(ac.has_privilege("alice", "users", Privilege::Insert));
    assert!(!ac.has_privilege("alice", "users", Privilege::Delete));

    let err = ac
        .check_privilege("alice", "users", Privilege::Delete)
        .unwrap_err();
    assert_eq!(err.sql_state(), INSUFFICIENT_PRIVILEGE);

    // Superuser bypasses all checks
    assert!(ac.has_privilege("admin", "secrets", Privilege::Delete));

    // Cycle detection
    assert!(ac.grant_role("alice", "reader").is_err());

    // Revoke removes direct privilege
    assert!(ac.revoke_privilege("writer", "users", Privilege::Insert));
    assert!(!ac.has_privilege("alice", "users", Privilege::Insert));
}

#[test]
fn connection_limits_idle_and_cancellation() {
    let mgr = ConnectionManager::new(2);
    let c1 = mgr.acquire("alice", "scrudb", "127.0.0.1:50001").unwrap();
    let c2 = mgr.acquire("bob", "scrudb", "127.0.0.1:50002").unwrap();
    assert_eq!(mgr.active_count(), 2);

    // Exceeding max_connections returns SqlState::TOO_MANY_CONNECTIONS
    let err = mgr
        .acquire("carol", "scrudb", "127.0.0.1:50003")
        .unwrap_err();
    assert_eq!(err.sql_state(), SqlState::TOO_MANY_CONNECTIONS);

    // Cancel wrong secret key is ignored
    let tok = c1.cancel_token();
    assert!(
        !mgr.cancel_registry()
            .cancel(tok.pid, tok.secret_key.wrapping_add(1))
    );
    assert!(c1.check_not_canceled().is_ok());

    // Cancel with matching token sets flag -> SqlState::QUERY_CANCELED
    assert!(mgr.cancel_registry().cancel(tok.pid, tok.secret_key));
    let cancel_err = c1.check_not_canceled().unwrap_err();
    assert_eq!(cancel_err.sql_state(), SqlState::QUERY_CANCELED);

    // Idle tracking
    assert_eq!(mgr.idle_connections(Duration::ZERO).len(), 2);
    mgr.touch(c2.id());

    // Drop releases slot automatically
    drop(c1);
    assert_eq!(mgr.active_count(), 1);
    let _c3 = mgr.acquire("carol", "scrudb", "127.0.0.1:50003").unwrap();
    assert_eq!(mgr.active_count(), 2);

    // Standalone CancellationRegistry test
    let reg = CancellationRegistry::new();
    let t = CancelToken::new(99, 777);
    assert!(t.matches(99, 777));
    assert!(!t.matches(99, 778));
    let flag = reg.register(t);
    assert!(reg.cancel(99, 777));
    assert_eq!(
        CancellationRegistry::check_not_canceled(&flag)
            .unwrap_err()
            .sql_state(),
        SqlState::QUERY_CANCELED
    );
    reg.unregister(99);
    assert!(!reg.is_canceled(99));
}

#[test]
fn repl_meta_commands_and_table_formatting() {
    assert!(parse_meta_command("SELECT 1").is_none());
    assert_eq!(
        parse_meta_command("\\dt").unwrap().unwrap(),
        MetaCommand::ListTables
    );
    assert_eq!(
        parse_meta_command("\\d users").unwrap().unwrap(),
        MetaCommand::DescribeTable("users".into())
    );
    assert!(parse_meta_command("\\d").unwrap().is_err());
    assert_eq!(
        parse_meta_command("\\di").unwrap().unwrap(),
        MetaCommand::ListIndexes
    );
    assert_eq!(
        parse_meta_command("\\l").unwrap().unwrap(),
        MetaCommand::ListDatabases
    );
    assert_eq!(
        parse_meta_command("\\timing").unwrap().unwrap(),
        MetaCommand::ToggleTiming
    );
    assert_eq!(
        parse_meta_command("\\q").unwrap().unwrap(),
        MetaCommand::Quit
    );
    assert_eq!(
        parse_meta_command("\\?").unwrap().unwrap(),
        MetaCommand::Help
    );
    assert!(parse_meta_command("\\nope").unwrap().is_err());

    let cols = ["id", "name"];
    let rows = vec![
        vec!["1".into(), "Alice".into()],
        vec!["2".into(), "Bob".into()],
    ];
    let uni = format_table(&cols, &rows);
    assert!(uni.contains('┌'));
    assert!(uni.contains("Alice"));
    assert!(uni.contains("(2 rows)"));

    let ascii = format_table_with_style(&cols, &rows[..1], TableStyle::Ascii);
    assert!(ascii.contains('+'));
    assert!(ascii.contains('|'));
    assert!(ascii.contains("(1 row)"));
}

#[test]
fn http_json_contract_roundtrip() {
    let req = HttpQueryRequest {
        sql: "SELECT name FROM users WHERE id = $1".into(),
        params: vec!["42".into()],
        timeout_ms: Some(5000),
    };
    let req_json = req.to_json();
    assert_eq!(HttpQueryRequest::from_json(&req_json).unwrap(), req);

    let resp = HttpQueryResponse::ok(
        vec!["name".into()],
        vec![vec![Some("Alice".into())], vec![None]],
        "SELECT 2",
    );
    let resp_json = resp.to_json();
    assert_eq!(HttpQueryResponse::from_json(&resp_json).unwrap(), resp);

    let err_resp = HttpQueryResponse::from_db_error(&DbError::too_many_connections("full"));
    let err_json = err_resp.to_json();
    let decoded_err = HttpQueryResponse::from_json(&err_json).unwrap();
    assert_eq!(decoded_err.sql_state.as_deref(), Some("53300"));
    assert_eq!(decoded_err.error.as_deref(), Some("full"));

    let health = HealthResponse {
        status: "ok".into(),
        version: "0.1.0".into(),
        active_connections: 3,
        max_connections: 100,
    };
    let health_json = health.to_json();
    assert_eq!(HealthResponse::from_json(&health_json).unwrap(), health);
}
