// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The nucleus protocol over WebSocket (PLAN.md §M16.6b W1): the Rust
//! client logs in with SCRAM, queries, writes in a transaction, subscribes
//! to a live query and reads a large result through `modules/web`; wrong
//! passwords are refused as over TCP; other requests are answered and
//! closed.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nucleus_client::{Client, Config, Error, Value};
use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::serve_front_end;
use nucleus_web::Web;

fn start() -> SocketAddr {
    let platform = Arc::new(SimPlatform::new(1));
    let db: Arc<dyn Kv> =
        Arc::new(Database::open_on(platform, Path::new("/db"), Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        serve_front_end(
            Arc::new(Web::new()),
            listener,
            db,
            nucleus_server::Config::default(),
        )
    });
    addr
}

/// A WebSocket to `/ncp`.
fn socket(addr: SocketAddr) -> WebSocket<TcpStream> {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let prefix = websocket::connect(&mut tcp, &addr.to_string(), "/ncp", Some("ncp")).unwrap();
    WebSocket::client(tcp, prefix)
}

fn client(addr: SocketAddr, password: &str) -> Result<Client, Error> {
    Client::over(
        Box::new(socket(addr)),
        Config {
            password: Some(password.into()),
            ..Config::default()
        },
    )
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::Integer(n) => i64::from(*n),
        other => panic!("not an integer: {other:?}"),
    }
}

#[test]
fn the_protocol_over_a_websocket() {
    let addr = start();
    let mut c = client(addr, "nucleus").unwrap();
    c.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)", &[])
        .unwrap();
    c.execute(
        "INSERT INTO t VALUES ($1, $2)",
        &[Value::Int(1), Value::Text("over a WebSocket".into())],
    )
    .unwrap();
    // A transaction, and a failing statement in it, as over TCP.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("INSERT INTO t VALUES (2, 'b')", &[]).unwrap();
    let e = c
        .execute("INSERT INTO t VALUES (2, 'again')", &[])
        .unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "23505"), "{e:?}");
    c.execute("ROLLBACK", &[]).unwrap();
    let rows = c.rows("SELECT id, v FROM t ORDER BY id", &[]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], Value::Text("over a WebSocket".into()));
    // A result of many messages, carried in many frames.
    let rows = c
        .rows(
            "SELECT g, repeat('x', 100) FROM generate_series(1, 100000) g",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 100_000);
    assert_eq!(int(&rows[99_999][0]), 100_000);
    // A live query: another connection's commit comes as a batch.
    let mut sub = c.subscribe("SELECT id, v FROM t", &[]).unwrap();
    assert_eq!(sub.rows().len(), 1);
    let mut w = client(addr, "nucleus").unwrap();
    w.execute("INSERT INTO t VALUES (3, 'live')", &[]).unwrap();
    let batch = sub.changes(&mut c, 5000).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].diff, 1);
    assert_eq!(sub.rows().len(), 2);
    sub.close(&mut c).unwrap();
    c.close().unwrap();
}

#[test]
fn a_wrong_password_is_refused() {
    let addr = start();
    let e = client(addr, "not it").map(|_| ()).unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "28P01"), "{e:?}");
}

/// The answer to a raw request that closes its connection.
fn ask(addr: SocketAddr, request: &str) -> String {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    tcp.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    tcp.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn other_requests_are_answered_and_closed() {
    let addr = start();
    let out = ask(
        addr,
        "GET /ncp HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        out.starts_with("HTTP/1.1 426 ") && out.contains("Upgrade: websocket"),
        "{out}"
    );
    let out = ask(
        addr,
        "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(out.starts_with("HTTP/1.1 404 "), "{out}");
    let out = ask(addr, "GET / HTTP/2\r\n\r\n");
    assert!(out.starts_with("HTTP/1.1 400 "), "{out}");
    // An upgrade elsewhere than /ncp.
    let out = ask(
        addr,
        "GET /other HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade, close\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
    );
    assert!(out.starts_with("HTTP/1.1 404 "), "{out}");
}

/// A statement whose page went away is stopped (`Config::client_check`,
/// gh #68): looked for on the connection under the WebSocket.
#[test]
fn a_statement_stops_when_its_client_is_gone() {
    let addr = start();
    let mut watching = client(addr, "nucleus").unwrap();
    watching.execute("CREATE TABLE t (id int)", &[]).unwrap();
    let mut tcp = TcpStream::connect(addr).unwrap();
    let cut = tcp.try_clone().unwrap();
    let prefix = websocket::connect(&mut tcp, &addr.to_string(), "/ncp", Some("ncp")).unwrap();
    let ws = WebSocket::client(tcp, prefix);
    let mut c = Client::over(Box::new(ws), Config::default()).unwrap();
    let running = std::thread::spawn(move || {
        c.execute(
            "INSERT INTO t SELECT count(*)::int FROM generate_series(1, 100000000000)",
            &[],
        )
        .map(|_| ())
    });
    let mut count = |of: &str| {
        int(&watching
            .rows(&format!("SELECT count(*) FROM {of}"), &[])
            .unwrap()[0][0])
    };
    // Looked for each second by default: still there after two looks.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(count("nc_catalog.sessions"), 2);
    cut.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(running.join().unwrap().is_err());
    let t0 = std::time::Instant::now();
    while count("nc_catalog.sessions") != 1 {
        assert!(t0.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(count("t"), 0);
}
