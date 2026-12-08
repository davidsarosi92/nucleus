// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The nucleus protocol over HTTP, a request at a time (PLAN.md §M16.6b
//! W2): `POST /ncp` runs its messages in a session of its own, on a
//! connection kept open between requests; logins are refused, throttled
//! and audited as over TCP; what is not `ncp` is answered and named.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nucleus_client::{Client, Config, Value};
use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::serve_front_end;
use nucleus_web::{CONTENT_TYPE, Web};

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

/// A client over the WebSocket (§W1), for what the tests set up and look
/// at.
fn client(addr: SocketAddr, user: &str, password: &str) -> Client {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let prefix = websocket::connect(&mut tcp, &addr.to_string(), "/ncp", Some("ncp")).unwrap();
    Client::over(
        Box::new(WebSocket::client(tcp, prefix)),
        Config {
            user: user.into(),
            password: Some(password.into()),
            ..Config::default()
        },
    )
    .unwrap()
}

/// `Q`: a statement, its rows as text, fetched whole, no parameters.
fn query(sql: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(sql.len() as u32).to_le_bytes());
    body.extend_from_slice(sql.as_bytes());
    body.push(1);
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let mut m = vec![b'Q'];
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(&body);
    m
}

/// The messages in `bytes`: kind and body.
fn messages(bytes: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let n = u32::from_le_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
        out.push((bytes[at], &bytes[at + 5..at + 5 + n]));
        at += 5 + n;
    }
    out
}

fn kinds(bytes: &[u8]) -> String {
    messages(bytes).iter().map(|(k, _)| *k as char).collect()
}

/// The transaction status of the last Ready (0 idle, 1 in a block).
fn last_status(bytes: &[u8]) -> u8 {
    messages(bytes)
        .iter()
        .rev()
        .find(|(k, _)| *k == b'R')
        .map(|(_, b)| b[0])
        .unwrap()
}

/// The first error's SQLSTATE.
fn error_code(bytes: &[u8]) -> Option<String> {
    messages(bytes)
        .iter()
        .find(|(k, _)| *k == b'E')
        .map(|(_, b)| {
            let n = u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize;
            String::from_utf8(b[4..4 + n].to_vec()).unwrap()
        })
}

fn has(bytes: &[u8], what: &str) -> bool {
    bytes.windows(what.len()).any(|w| w == what.as_bytes())
}

/// An answer: its status, head and body.
struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

/// One connection, its requests one after another.
struct Connection(BufReader<TcpStream>);

impl Connection {
    fn open(addr: SocketAddr) -> Self {
        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        Self(BufReader::new(tcp))
    }

    fn send(&mut self, method: &str, target: &str, headers: &str, body: &[u8]) -> Answer {
        let head = format!(
            "{method} {target} HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n{headers}\r\n",
            body.len()
        );
        let w = self.0.get_mut();
        w.write_all(head.as_bytes()).unwrap();
        w.write_all(body).unwrap();
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert!(self.0.read_line(&mut line).unwrap() > 0, "closed: {head}");
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let length = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|n| n.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        self.0.read_exact(&mut body).unwrap();
        Answer {
            status: head[9..12].parse().unwrap(),
            head,
            body,
        }
    }

    /// `POST /ncp` with `messages`, as `user` / `password`.
    fn ncp(&mut self, user: &str, password: &str, messages: &[u8]) -> Answer {
        let basic = nucleus_crypto::base64_encode(format!("{user}:{password}").as_bytes());
        let headers = format!("Content-Type: {CONTENT_TYPE}\r\nAuthorization: Basic {basic}\r\n");
        let version = nucleus_client::PROTOCOL_VERSION;
        self.send(
            "POST",
            &format!("/ncp?version={version}"),
            &headers,
            messages,
        )
    }
}

#[test]
fn requests_carry_the_protocol() {
    let addr = start();
    let mut c = Connection::open(addr);
    let a = c.ncp(
        "nucleus",
        "nucleus",
        &[
            query("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)"),
            query("INSERT INTO t VALUES (1, 'over HTTP')"),
            query("SELECT v FROM t"),
        ]
        .concat(),
    );
    assert_eq!(a.status, 200, "{}", a.head);
    assert!(a.head.contains(&format!("Content-Type: {CONTENT_TYPE}")));
    assert!(a.head.contains("Access-Control-Allow-Origin: *"));
    assert!(a.head.contains(&format!(
        "Nucleus-Protocol: {}",
        nucleus_client::PROTOCOL_VERSION
    )));
    // No Welcome: the answers to the messages, each statement's Ready.
    assert!(!kinds(&a.body).contains('W'));
    assert_eq!(kinds(&a.body).matches('R').count(), 3);
    assert!(has(&a.body, "over HTTP") && error_code(&a.body).is_none());
    // The next request on the same connection: a session of its own,
    // whose transaction left open ends with it.
    let a = c.ncp(
        "nucleus",
        "nucleus",
        &[query("BEGIN"), query("INSERT INTO t VALUES (2, 'gone')")].concat(),
    );
    assert_eq!(last_status(&a.body), 1);
    let a = c.ncp(
        "nucleus",
        "nucleus",
        &[
            query("SELECT v FROM t ORDER BY id"),
            query("INSERT INTO t VALUES (1, 'again')"),
            query("SELECT 'after the error'"),
        ]
        .concat(),
    );
    assert!(has(&a.body, "over HTTP") && !has(&a.body, "gone"));
    // A failing statement: its error, and the next one runs.
    assert_eq!(error_code(&a.body).as_deref(), Some("23505"));
    assert!(has(&a.body, "after the error"));
    // A large answer.
    let a = c.ncp(
        "nucleus",
        "nucleus",
        &query("SELECT g, repeat('x', 100) FROM generate_series(1, 100000) g"),
    );
    assert_eq!(kinds(&a.body).matches('D').count(), 100_000);
    // Statements one transaction when they say so.
    let a = c.ncp(
        "nucleus",
        "nucleus",
        &[
            query("BEGIN"),
            query("INSERT INTO t VALUES (3, 'kept')"),
            query("COMMIT"),
        ]
        .concat(),
    );
    assert_eq!(last_status(&a.body), 0);
    let mut check = client(addr, "nucleus", "nucleus");
    let rows = check.rows("SELECT v FROM t ORDER BY id", &[]).unwrap();
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("over HTTP".into())],
            vec![Value::Text("kept".into())]
        ]
    );
}

#[test]
fn logins_are_refused_throttled_and_audited() {
    let addr = start();
    let mut root = client(addr, "nucleus", "nucleus");
    for sql in [
        "CREATE USER root SUPERUSER PASSWORD 'root-password'",
        "CREATE USER app PASSWORD 'app-password'",
        "ALTER DATABASE nucleus SET login_lock_failures = 3",
        "ALTER DATABASE nucleus SET login_lock_time = '1 minute'",
    ] {
        root.execute(sql, &[]).unwrap();
    }
    // A connection's requests with the same proof are one login in the
    // audit log, as a TCP connection's; another connection is another.
    let mut c = Connection::open(addr);
    for _ in 0..4 {
        let a = c.ncp("app", "app-password", &query("SELECT current_user"));
        assert_eq!(a.status, 200);
        assert!(has(&a.body, "app"));
    }
    let a = Connection::open(addr).ncp("app", "app-password", &query("SELECT 1"));
    assert_eq!(a.status, 200);
    for _ in 0..3 {
        let a = c.ncp("app", "wrong", &query("SELECT 1"));
        assert_eq!(a.status, 401, "{}", a.head);
        assert!(a.head.contains("WWW-Authenticate: Basic realm=\"nucleus\""));
        assert!(String::from_utf8_lossy(&a.body).starts_with("28P01: "));
    }
    // Locked: even the right password, for a lock time.
    let a = c.ncp("app", "app-password", &query("SELECT 1"));
    assert_eq!(a.status, 401);
    assert!(
        String::from_utf8_lossy(&a.body).starts_with("28000: role \"app\" is locked"),
        "{}",
        String::from_utf8_lossy(&a.body)
    );
    // No proof at all, on a server that asks for one.
    let a = c.send(
        "POST",
        "/ncp?version=10&user=app",
        &format!("Content-Type: {CONTENT_TYPE}\r\n"),
        &query("SELECT 1"),
    );
    assert_eq!(a.status, 401);
    // A bearer token, on a server that takes none.
    let a = c.send(
        "POST",
        "/ncp?version=10",
        &format!("Content-Type: {CONTENT_TYPE}\r\nAuthorization: Bearer x\r\n"),
        &query("SELECT 1"),
    );
    assert_eq!(a.status, 401);
    assert!(String::from_utf8_lossy(&a.body).contains("no bearer tokens"));
    // The refusals are in the audit log, as a connection's would be.
    let mut root = client(addr, "root", "root-password");
    let rows = root
        .rows(
            "SELECT count(*) FROM nc_catalog.audit \
             WHERE kind = 'login' AND NOT ok AND code = '28P01' AND session_user_name = 'app'",
            &[],
        )
        .unwrap();
    assert_eq!(rows[0][0], Value::Int(3));
    let rows = root
        .rows(
            "SELECT count(*) FROM nc_catalog.audit \
             WHERE kind = 'login' AND ok AND session_user_name = 'app'",
            &[],
        )
        .unwrap();
    assert_eq!(rows[0][0], Value::Int(2));
}

#[test]
fn each_request_proves_its_caller() {
    let addr = start();
    let mut root = client(addr, "nucleus", "nucleus");
    for sql in [
        "CREATE USER root SUPERUSER PASSWORD 'root-password'",
        "CREATE USER app PASSWORD 'app-password'",
    ] {
        root.execute(sql, &[]).unwrap();
    }
    // A password's check is known again without its key derivation
    // (nearly all of a request's cost) — but only for the same verifier:
    // the password changed, the old one is refused even on the connection
    // it was admitted on.
    let mut c = Connection::open(addr);
    for _ in 0..2 {
        assert_eq!(c.ncp("app", "app-password", &query("SELECT 1")).status, 200);
    }
    root.execute("ALTER USER app PASSWORD 'changed'", &[])
        .unwrap();
    assert_eq!(c.ncp("app", "app-password", &query("SELECT 1")).status, 401);
    assert_eq!(c.ncp("app", "changed", &query("SELECT 1")).status, 200);
    // The role's own state is asked each time: no longer allowed to log
    // in, or expired, refused with the password it proved a moment ago.
    root.execute("ALTER USER app NOLOGIN", &[]).unwrap();
    assert_eq!(c.ncp("app", "changed", &query("SELECT 1")).status, 401);
    root.execute("ALTER USER app LOGIN VALID UNTIL '2000-01-01'", &[])
        .unwrap();
    assert_eq!(c.ncp("app", "changed", &query("SELECT 1")).status, 401);
    root.execute("ALTER USER app VALID UNTIL 'infinity'", &[])
        .unwrap();
    assert_eq!(c.ncp("app", "changed", &query("SELECT 1")).status, 200);
}

#[test]
fn what_is_not_ncp_is_answered() {
    let addr = start();
    let mut c = Connection::open(addr);
    let typed = format!("Content-Type: {CONTENT_TYPE}\r\n");
    // Not ncp's media type: a form of another site cannot post here.
    let a = c.send(
        "POST",
        "/ncp?version=10",
        "Content-Type: text/plain\r\n",
        &query("SELECT 1"),
    );
    assert_eq!(a.status, 415);
    // No version.
    let a = c.send("POST", "/ncp", &typed, &query("SELECT 1"));
    assert_eq!(a.status, 400);
    // An unsupported one.
    let a = c.send(
        "POST",
        "/ncp?version=0",
        &format!("{typed}Authorization: Basic bnVjbGV1czpudWNsZXVz\r\n"),
        &query("SELECT 1"),
    );
    assert_eq!(a.status, 400);
    assert!(String::from_utf8_lossy(&a.body).starts_with("08P01: "));
    // A malformed authorization, another scheme.
    for auth in ["Basic !!!", "Basic bm9jb2xvbg==", "Digest x"] {
        let a = c.send(
            "POST",
            "/ncp?version=10",
            &format!("{typed}Authorization: {auth}\r\n"),
            &query("SELECT 1"),
        );
        assert_eq!(a.status, 400, "{auth}");
    }
    // A page's preflight.
    let a = c.send(
        "OPTIONS",
        "/ncp",
        "Origin: https://example.com\r\nAccess-Control-Request-Method: POST\r\n",
        b"",
    );
    assert_eq!(a.status, 204);
    for h in [
        "Access-Control-Allow-Origin: *",
        "Access-Control-Allow-Methods: POST",
        "Access-Control-Allow-Headers: Authorization, Content-Type",
    ] {
        assert!(a.head.contains(h), "{h}: {}", a.head);
    }
    assert!(!a.head.contains("Allow-Credentials"));
    let a = c.send("PUT", "/ncp", "", b"");
    assert_eq!(a.status, 405);
    assert!(a.head.contains("Allow: GET, POST, OPTIONS"));
    let a = c.send("GET", "/ncp", "", b"");
    assert_eq!(a.status, 426);
    let a = c.send("POST", "/other", &typed, b"");
    assert_eq!(a.status, 404);
    // All on one connection; it ends when asked.
    let a = c.send("GET", "/", "Connection: close\r\n", b"");
    assert_eq!(a.status, 404);
    assert!(a.head.contains("Connection: close"));
    let mut rest = Vec::new();
    c.0.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}
