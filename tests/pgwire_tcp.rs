//! Integration tests for [`scrudb::pgwire_server::PgServer`] over real TCP sockets.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use scrudb::Database;
use scrudb::pgwire_server::PgServer;
use scrudb_common::SqlState;
use scrudb_protocol::pgwire::{
    BackendMessage, FrontendMessage, PROTOCOL_VERSION_3, TxStatus, decode_backend, encode_frontend,
};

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

fn startup(stream: &mut TcpStream, user: &str) {
    send_frontend(
        stream,
        &FrontendMessage::StartupMessage {
            version: PROTOCOL_VERSION_3,
            params: vec![
                ("user".to_string(), user.to_string()),
                ("database".to_string(), "scrudb".to_string()),
            ],
        },
    );
    assert_eq!(read_backend(stream), BackendMessage::AuthenticationOk);
    assert!(matches!(
        read_backend(stream),
        BackendMessage::ParameterStatus { name, .. } if name == "server_version"
    ));
    assert!(matches!(
        read_backend(stream),
        BackendMessage::ParameterStatus { name, value } if name == "client_encoding" && value == "UTF8"
    ));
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
fn pgwire_tcp_full_query_lifecycle() {
    let db = Database::open_in_memory().expect("open db");
    let server = PgServer::bind("127.0.0.1:0", db, 4).expect("bind server");
    let addr = server.local_addr().expect("local addr");
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);

    let handle = thread::spawn(move || server.serve_until(stop));

    let mut client = TcpStream::connect(addr).expect("connect");

    // Optional SSLRequest declined with 'N'.
    send_frontend(&mut client, &FrontendMessage::SslRequest);
    let mut reply = [0u8; 1];
    client.read_exact(&mut reply).expect("ssl reply");
    assert_eq!(reply, [b'N']);

    startup(&mut client, "tester");

    send_frontend(
        &mut client,
        &FrontendMessage::Query("CREATE TABLE items (id INT, label TEXT)".to_string()),
    );
    assert_eq!(
        read_backend(&mut client),
        BackendMessage::CommandComplete("CREATE TABLE".to_string())
    );
    assert_eq!(
        read_backend(&mut client),
        BackendMessage::ReadyForQuery(TxStatus::Idle)
    );

    send_frontend(
        &mut client,
        &FrontendMessage::Query(
            "INSERT INTO items (id, label) VALUES (10, 'alpha'), (20, 'beta')".to_string(),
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

    send_frontend(
        &mut client,
        &FrontendMessage::Query("SELECT id, label FROM items ORDER BY id".to_string()),
    );
    match read_backend(&mut client) {
        BackendMessage::RowDescription(fields) => {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name, "id");
            assert_eq!(fields[1].name, "label");
        }
        other => panic!("expected RowDescription, got {other:?}"),
    }
    assert_eq!(
        read_backend(&mut client),
        BackendMessage::DataRow(vec![Some(b"10".to_vec()), Some(b"alpha".to_vec())])
    );
    assert_eq!(
        read_backend(&mut client),
        BackendMessage::DataRow(vec![Some(b"20".to_vec()), Some(b"beta".to_vec())])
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
    handle.join().expect("join server").expect("serve_until ok");
}

#[test]
fn pgwire_tcp_rejects_over_max_connections() {
    let db = Database::open_in_memory().expect("open db");
    let server = PgServer::bind("127.0.0.1:0", db, 1).expect("bind server");
    let addr = server.local_addr().expect("local addr");
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);

    let handle = thread::spawn(move || server.serve_until(stop));

    let mut c1 = TcpStream::connect(addr).expect("connect c1");
    startup(&mut c1, "first");

    let mut c2 = TcpStream::connect(addr).expect("connect c2");
    send_frontend(
        &mut c2,
        &FrontendMessage::StartupMessage {
            version: PROTOCOL_VERSION_3,
            params: vec![("user".to_string(), "second".to_string())],
        },
    );
    match read_backend(&mut c2) {
        BackendMessage::ErrorResponse(err) => {
            assert_eq!(err.code, SqlState::TOO_MANY_CONNECTIONS.as_str());
        }
        other => panic!("expected ErrorResponse 53300, got {other:?}"),
    }

    send_frontend(&mut c1, &FrontendMessage::Terminate);
    drop(c1);
    drop(c2);

    shutdown.store(true, Ordering::Relaxed);
    handle.join().expect("join server").expect("serve_until ok");
}
