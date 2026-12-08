// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! MCP over HTTP (Streamable HTTP; PLAN.md §M14.10, D19): a remote
//! client's JSON-RPC answered as `nucleus mcp` answers it, each request
//! logged in with the database's roles and privileges; what the transport
//! refuses (a foreign `Origin`, an unknown protocol version, `GET`, a body
//! that is not JSON); a connection's requests not seeing each other's
//! state.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nucleus_kv::{Database, Kv, Options};
use nucleus_mcp::http::Mcp;
use nucleus_server::serve_front_end;
use nucleus_web::Web;
use serde_json::{Value as Json, json};

fn start(mcp: Mcp) -> SocketAddr {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-mcp-http-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let web = Web::new().with(Arc::new(mcp));
    std::thread::spawn(move || {
        serve_front_end(
            Arc::new(web),
            listener,
            db,
            nucleus_server::Config::default(),
        )
    });
    addr
}

struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Json {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!("{e}: {} {}", self.head, String::from_utf8_lossy(&self.body))
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

/// A connection kept open for several requests.
struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(addr: SocketAddr) -> Self {
        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        Self(BufReader::new(tcp))
    }

    fn send(&mut self, method: &str, headers: &str, body: &[u8]) -> Answer {
        let head = format!(
            "{method} /mcp HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n{headers}\r\n",
            body.len()
        );
        let tcp = self.0.get_mut();
        tcp.write_all(head.as_bytes()).unwrap();
        tcp.write_all(body).unwrap();
        let mut head = String::new();
        loop {
            let mut line = String::new();
            self.0.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line);
        }
        let length: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().unwrap())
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

    /// A JSON-RPC message as `user`.
    fn rpc(&mut self, user: (&str, &str), msg: &Json) -> Answer {
        let headers = format!(
            "{}Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n",
            basic(user)
        );
        self.send("POST", &headers, msg.to_string().as_bytes())
    }

    /// A tool's call as `user`: its result.
    fn tool(&mut self, user: (&str, &str), name: &str, args: Json) -> Json {
        let a = self.rpc(
            user,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                    "params": {"name": name, "arguments": args}}),
        );
        assert_eq!(a.status, 200, "{}", String::from_utf8_lossy(&a.body));
        let j = a.json();
        assert_eq!(j["id"], 7);
        j["result"].clone()
    }
}

fn basic(user: (&str, &str)) -> String {
    let b = nucleus_crypto::base64_encode(format!("{}:{}", user.0, user.1).as_bytes());
    format!("Authorization: Basic {b}\r\n")
}

const ADMIN: (&str, &str) = ("nucleus", "nucleus");

fn text(result: &Json) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

#[test]
fn a_remote_client_lists_and_queries() {
    let addr = start(Mcp::default());
    let mut c = Conn::open(addr);
    let a = c.rpc(
        ADMIN,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}}}),
    );
    assert_eq!(a.status, 200);
    assert!(
        a.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );
    // No session: any request on any connection.
    assert_eq!(a.header("mcp-session-id"), None);
    let j = a.json();
    assert_eq!(j["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(j["result"]["serverInfo"]["name"], "nucleus");

    // A notification is taken, with nothing to answer.
    let a = c.rpc(
        ADMIN,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    assert_eq!(a.status, 202);
    assert!(a.body.is_empty());

    let a = c.rpc(
        ADMIN,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools: Vec<String> = a.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(tools.contains(&"query".to_string()), "{tools:?}");
    assert!(!tools.contains(&"execute".to_string()), "{tools:?}");

    // Writes go elsewhere; reads are read-only.
    let mut admin = Conn::open(addr);
    let a = admin.rpc(
        ADMIN,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "query", "arguments": {"sql": "CREATE TABLE t (id int PRIMARY KEY)"}}}),
    );
    let r = &a.json()["result"];
    assert_eq!(r["isError"], true);
    assert!(text(r).contains("25006"), "{r}");

    let r = c.tool(
        ADMIN,
        "query",
        json!({"sql": "SELECT x, x * 2 AS y FROM generate_series(1, 3) x WHERE x > $1", "params": [1]}),
    );
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["rows"], json!([[2, 4], [3, 6]]));
    assert_eq!(r["structuredContent"]["columns"], json!(["x", "y"]));

    // A batch (2025-03-26): an answer for each request.
    let a = c.rpc(
        ADMIN,
        &json!([{"jsonrpc": "2.0", "id": 4, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 5, "method": "ping"}]),
    );
    let ids: Vec<i64> = a
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [4, 5]);
}

#[test]
fn the_database_decides_what_a_caller_may() {
    let addr = start(Mcp::new(nucleus_mcp::Options {
        allow_writes: true,
        ..nucleus_mcp::Options::default()
    }));
    let mut c = Conn::open(addr);
    // Once a superuser of its own exists, the first user is a role like
    // any other.
    let r = c.tool(
        ADMIN,
        "execute",
        json!({"sql": "CREATE USER admin SUPERUSER PASSWORD 'pw'"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let admin = ("admin", "pw");
    for sql in [
        "CREATE USER alice PASSWORD 'pw'",
        "CREATE TABLE secret (id int PRIMARY KEY)",
        "CREATE TABLE open (id int PRIMARY KEY)",
        "INSERT INTO open VALUES (1)",
        "GRANT SELECT ON open TO alice",
    ] {
        let r = c.tool(admin, "execute", json!({ "sql": sql }));
        assert_eq!(r["isError"], false, "{sql}: {r}");
    }
    let alice = ("alice", "pw");
    let r = c.tool(alice, "query", json!({"sql": "SELECT count(*) FROM open"}));
    assert_eq!(r["structuredContent"]["rows"], json!([[1]]), "{r}");
    let r = c.tool(alice, "query", json!({"sql": "SELECT * FROM secret"}));
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("42501"), "{r}");
    let r = c.tool(
        alice,
        "execute",
        json!({"sql": "INSERT INTO open VALUES (2)"}),
    );
    assert!(text(&r).contains("42501"), "{r}");

    // A wrong password: the login's refusal, and how to log in.
    let a = c.rpc(
        ("alice", "nope"),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    );
    assert_eq!(a.status, 401);
    assert!(a.header("www-authenticate").unwrap().starts_with("Basic"));

    // What a request leaves in its session is not the next one's, on the
    // same connection.
    let mut c = Conn::open(addr);
    for sql in ["SET ROLE alice", "SET application_name = 'left'", "BEGIN"] {
        let r = c.tool(admin, "execute", json!({ "sql": sql }));
        assert_eq!(r["isError"], false, "{sql}: {r}");
        let r = c.tool(admin, "query", json!({"sql": "SELECT current_user"}));
        assert_eq!(
            r["structuredContent"]["rows"],
            json!([["admin"]]),
            "{sql}: {r}"
        );
    }
    let r = c.tool(admin, "query", json!({"sql": "SHOW application_name"}));
    assert!(text(&r).contains("42704"), "{r}");
    let r = c.tool(
        admin,
        "execute",
        json!({"sql": "INSERT INTO secret VALUES (1)"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let mut other = Conn::open(addr);
    let r = other.tool(
        admin,
        "query",
        json!({"sql": "SELECT count(*) FROM secret"}),
    );
    assert_eq!(r["structuredContent"]["rows"], json!([[1]]), "{r}");
}

#[test]
fn what_the_transport_refuses() {
    let addr = start(Mcp::default().allow_origin("https://app.example"));
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
    let post = |headers: &str, body: &[u8]| {
        Conn::open(addr).send("POST", &format!("{}{headers}", basic(ADMIN)), body)
    };
    let json_ = "Content-Type: application/json\r\n";
    assert_eq!(post(json_, ping.as_bytes()).status, 200);

    // Origins: a browser's page is taken from the loopback and the named
    // ones only (DNS rebinding).
    for (origin, status) in [
        ("http://localhost:6274", 200),
        ("http://127.0.0.1:3000", 200),
        ("http://[::1]:8080", 200),
        ("https://app.example", 200),
        ("http://evil.example", 403),
        ("http://localhost.evil.example", 403),
        ("null", 403),
    ] {
        let a = post(&format!("{json_}Origin: {origin}\r\n"), ping.as_bytes());
        assert_eq!(a.status, status, "{origin}");
    }
    // The protocol version a client says it speaks.
    let a = post(
        &format!("{json_}MCP-Protocol-Version: 2025-03-26\r\n"),
        ping.as_bytes(),
    );
    assert_eq!(a.status, 200);
    let a = post(
        &format!("{json_}MCP-Protocol-Version: 1999-01-01\r\n"),
        ping.as_bytes(),
    );
    assert_eq!(a.status, 400);
    // Not JSON-RPC.
    let a = post("Content-Type: text/plain\r\n", ping.as_bytes());
    assert_eq!(a.status, 415);
    let a = post(json_, b"{nope");
    assert_eq!(a.status, 400);
    assert_eq!(a.json()["error"]["code"], -32700);
    let a = post(&format!("{json_}Accept: text/html\r\n"), ping.as_bytes());
    assert_eq!(a.status, 406);
    // No stream of the server's own, no session to end.
    for method in ["GET", "DELETE"] {
        let a = Conn::open(addr).send(method, &basic(ADMIN), b"");
        assert_eq!(a.status, 405, "{method}");
        assert_eq!(a.header("allow"), Some("POST"));
    }
}
