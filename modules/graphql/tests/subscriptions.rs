// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! GraphQL subscriptions over a WebSocket (PLAN.md §M16.6b G3):
//! `graphql-transport-ws`'s messages and closes, a subscription's result
//! sent again after each change and only then, what row-level security
//! lets its caller see, a revoked privilege ending it, queries and
//! mutations answered once, and all of it over TLS too.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config};
use nucleus_graphql::Graphql;
use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::serve_front_end;
use nucleus_web::Web;
use serde_json::{Value as Json, json};

/// A server of a database of its own: `Graphql` as given, TLS if given.
fn start(graphql: Graphql, tls: Option<nucleus_tls::ServerTls>) -> SocketAddr {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-graphql-ws-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let web = Web::new().with(Arc::new(graphql));
    let mut config = nucleus_server::Config::default();
    if let Some(t) = tls {
        config = config.with_tls(Arc::new(t));
    }
    std::thread::spawn(move || serve_front_end(Arc::new(web), listener, db, config));
    addr
}

/// A SQL client over the front end's `/ncp` WebSocket.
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

fn basic(user: &str) -> String {
    let b = nucleus_crypto::base64_encode(format!("{user}:pw").as_bytes());
    format!("Basic {b}")
}

/// Posts, `alice` and `bob` their writers, each seeing their own.
fn blog(addr: SocketAddr) -> Client {
    let mut c = client(addr, "nucleus", "nucleus");
    for sql in [
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
        "CREATE USER alice PASSWORD 'pw'",
        "CREATE USER bob PASSWORD 'pw'",
        "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT, owner TEXT, body TEXT)",
        "INSERT INTO posts VALUES (1, 'first', 'alice', 'x')",
        "GRANT SELECT, INSERT, UPDATE ON posts TO alice, bob",
        "ALTER TABLE posts ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON posts USING (owner = current_user)",
    ] {
        c.execute(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c
}

/// A WebSocket, and the connection under it (for its read timeout).
struct Ws {
    ws: WebSocket<Box<dyn nucleus_client::Stream>>,
    tcp: TcpStream,
}

/// A WebSocket at `/graphql`: the subprotocol offered, `headers` added to
/// the upgrade, over `tls` if given.
fn open_with(addr: SocketAddr, headers: &str, tls: Option<&nucleus_tls::ClientTls>) -> Ws {
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let control = tcp.try_clone().unwrap();
    let mut stream: Box<dyn nucleus_client::Stream> = match tls {
        Some(t) => {
            nucleus_client::Tls::connect(t, tcp, "localhost")
                .unwrap()
                .stream
        }
        None => Box::new(tcp),
    };
    let head = format!(
        "GET /graphql HTTP/1.1\r\nHost: test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: graphql-transport-ws\r\n{headers}\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    // The answer's head, a byte at a time: what follows it is frames.
    let mut answer = Vec::new();
    let mut b = [0u8; 1];
    while !answer.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut b).unwrap();
        answer.push(b[0]);
    }
    let answer = String::from_utf8(answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 101"), "{answer}");
    assert!(
        answer.contains("Sec-WebSocket-Protocol: graphql-transport-ws"),
        "{answer}"
    );
    Ws {
        ws: WebSocket::client(stream, Vec::new()),
        tcp: control,
    }
}

fn open(addr: SocketAddr) -> Ws {
    open_with(addr, "", None)
}

fn send(ws: &mut Ws, m: Json) {
    ws.ws.send(true, m.to_string().as_bytes()).unwrap();
}

fn recv(ws: &mut Ws) -> Json {
    let m = ws
        .ws
        .read_message()
        .unwrap()
        .expect("a message, not a close");
    assert!(m.text);
    serde_json::from_slice(&m.data).unwrap()
}

/// The close the server sent: its code and why.
fn closed(ws: &mut Ws) -> (u16, String) {
    match ws.ws.read_message() {
        Ok(Some(m)) => panic!("a close, not {}", String::from_utf8_lossy(&m.data)),
        Ok(None) => {}
        Err(e) => panic!("{e}"),
    }
    let (code, why) = ws.ws.close_received().expect("a close");
    (code, why.to_string())
}

/// `connection_init` as `user`, its login in the payload's headers.
fn init(ws: &mut Ws, user: &str) {
    send(
        ws,
        json!({ "type": "connection_init", "payload": { "headers": { "Authorization": basic(user) } } }),
    );
    assert_eq!(recv(ws), json!({ "type": "connection_ack" }));
}

fn subscribe(ws: &mut Ws, id: &str, query: &str) {
    send(
        ws,
        json!({ "id": id, "type": "subscribe", "payload": { "query": query } }),
    );
}

/// The next `next` for `id`: its payload.
fn next(ws: &mut Ws, id: &str) -> Json {
    let m = recv(ws);
    assert_eq!(m["type"], "next", "{m}");
    assert_eq!(m["id"], id, "{m}");
    m["payload"].clone()
}

/// Nothing comes within a while: a ping is answered, and nothing else
/// follows it before `wait` is over.
fn quiet(ws: &mut Ws, wait: Duration) {
    send(ws, json!({ "type": "ping" }));
    assert_eq!(recv(ws), json!({ "type": "pong" }));
    ws.tcp.set_read_timeout(Some(wait)).unwrap();
    match ws.ws.read_message() {
        Err(e) if websocket::timed_out(&e) => {}
        other => panic!("nothing, not {other:?}"),
    }
    ws.tcp
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
}

const POSTS: &str = "subscription { posts(order_by: {id: asc}) { id title } }";

#[test]
fn a_subscription_sends_its_result_after_each_change() {
    let addr = start(Graphql::default(), None);
    let mut sql = blog(addr);
    let mut ws = open(addr);
    init(&mut ws, "admin");
    subscribe(&mut ws, "1", POSTS);
    assert_eq!(
        next(&mut ws, "1"),
        json!({ "data": { "posts": [{ "id": 1, "title": "first" }] } })
    );
    sql.execute("INSERT INTO posts VALUES (2, 'second', 'bob', 'y')", &[])
        .unwrap();
    assert_eq!(
        next(&mut ws, "1"),
        json!({ "data": { "posts": [{ "id": 1, "title": "first" }, { "id": 2, "title": "second" }] } })
    );
    // A change to what it does not select sends nothing: the next result
    // is the change after it.
    sql.execute("UPDATE posts SET body = 'z' WHERE id = 1", &[])
        .unwrap();
    sql.execute("UPDATE posts SET title = 'one' WHERE id = 1", &[])
        .unwrap();
    assert_eq!(
        next(&mut ws, "1"),
        json!({ "data": { "posts": [{ "id": 1, "title": "one" }, { "id": 2, "title": "second" }] } })
    );
    // Two at once, each its own; a mutation over the socket.
    subscribe(
        &mut ws,
        "2",
        "subscription { posts_by_pk(id: 2) { title } }",
    );
    assert_eq!(
        next(&mut ws, "2"),
        json!({ "data": { "posts_by_pk": { "title": "second" } } })
    );
    subscribe(
        &mut ws,
        "m",
        r#"mutation { update_posts_by_pk(pk_columns: {id: 2}, _set: {title: "two"}) { id } }"#,
    );
    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(recv(&mut ws));
    }
    let of = |id: &str| -> Vec<Json> { got.iter().filter(|m| m["id"] == id).cloned().collect() };
    assert_eq!(
        of("m"),
        vec![
            json!({ "id": "m", "type": "next", "payload": { "data": { "update_posts_by_pk": { "id": 2 } } } }),
            json!({ "id": "m", "type": "complete" }),
        ]
    );
    assert_eq!(of("1")[0]["payload"]["data"]["posts"][1]["title"], "two");
    assert_eq!(
        of("2")[0]["payload"],
        json!({ "data": { "posts_by_pk": { "title": "two" } } })
    );
    // Stopped: nothing more for it; its id free again.
    send(&mut ws, json!({ "id": "1", "type": "complete" }));
    send(&mut ws, json!({ "id": "2", "type": "complete" }));
    // Their stop read before the change is made: the server reads in
    // order, so the pong comes once it has (else the change may come
    // first, and a result rightly with it).
    send(&mut ws, json!({ "type": "ping" }));
    assert_eq!(recv(&mut ws), json!({ "type": "pong" }));
    sql.execute("UPDATE posts SET title = 'uno' WHERE id = 1", &[])
        .unwrap();
    quiet(&mut ws, Duration::from_millis(300));
    subscribe(&mut ws, "1", POSTS);
    assert_eq!(
        next(&mut ws, "1")["data"]["posts"][0]["title"],
        json!("uno")
    );
}

#[test]
fn queries_are_answered_once_and_errors_said() {
    let addr = start(Graphql::default(), None);
    let _sql = blog(addr);
    let mut ws = open(addr);
    // A ping before the login is answered too.
    send(&mut ws, json!({ "type": "ping" }));
    assert_eq!(recv(&mut ws), json!({ "type": "pong" }));
    init(&mut ws, "alice");
    subscribe(&mut ws, "q", "{ posts { id owner } }");
    assert_eq!(
        next(&mut ws, "q"),
        json!({ "data": { "posts": [{ "id": 1, "owner": "alice" }] } })
    );
    assert_eq!(recv(&mut ws), json!({ "id": "q", "type": "complete" }));
    // A document that does not validate: `error`, and no `complete`.
    subscribe(&mut ws, "bad", "{ posts { nope } }");
    let m = recv(&mut ws);
    assert_eq!(m["type"], "error", "{m}");
    assert_eq!(m["id"], "bad");
    assert!(
        m["payload"][0]["message"]
            .as_str()
            .unwrap()
            .contains("nope"),
        "{m}"
    );
    assert!(m["payload"][0]["locations"].is_array(), "{m}");
    // The database refusing: a result of errors, then `complete`.
    subscribe(
        &mut ws,
        "w",
        r#"mutation { delete_posts(where: {}) { affected_rows } }"#,
    );
    let p = next(&mut ws, "w");
    assert_eq!(p["errors"][0]["extensions"]["code"], "42501", "{p}");
    assert_eq!(p["data"], Json::Null);
    assert_eq!(recv(&mut ws), json!({ "id": "w", "type": "complete" }));
    // A subscription with no root field of the database's.
    subscribe(&mut ws, "t", "subscription { __typename }");
    assert_eq!(
        next(&mut ws, "t"),
        json!({ "data": { "__typename": "Subscription" } })
    );
    assert_eq!(recv(&mut ws), json!({ "id": "t", "type": "complete" }));
}

#[test]
fn a_subscriber_is_sent_what_its_role_may_see() {
    let addr = start(Graphql::default(), None);
    let mut sql = blog(addr);
    let mut bob = client(addr, "bob", "pw");
    let mut alice = client(addr, "alice", "pw");
    let mut ws = open(addr);
    init(&mut ws, "alice");
    subscribe(&mut ws, "s", "subscription { posts { id } }");
    assert_eq!(
        next(&mut ws, "s"),
        json!({ "data": { "posts": [{ "id": 1 }] } })
    );
    // Bob's post: not hers, nothing sent; hers: sent.
    bob.execute("INSERT INTO posts VALUES (5, 'his', 'bob', '')", &[])
        .unwrap();
    alice
        .execute("INSERT INTO posts VALUES (6, 'hers', 'alice', '')", &[])
        .unwrap();
    assert_eq!(
        next(&mut ws, "s"),
        json!({ "data": { "posts": [{ "id": 1 }, { "id": 6 }] } })
    );
    // Her privilege revoked: the subscription ends with the refusal.
    sql.execute("REVOKE SELECT ON posts FROM alice", &[])
        .unwrap();
    let p = next(&mut ws, "s");
    assert_eq!(p["errors"][0]["extensions"]["code"], "42501", "{p}");
    assert_eq!(recv(&mut ws), json!({ "id": "s", "type": "complete" }));
    // Her login stopped: the next operation is refused, the connection
    // stays.
    sql.execute("ALTER USER alice NOLOGIN", &[]).unwrap();
    subscribe(&mut ws, "after", "{ __typename }");
    let p = next(&mut ws, "after");
    assert!(
        p["errors"][0]["extensions"]["code"]
            .as_str()
            .unwrap()
            .starts_with("28"),
        "{p}"
    );
    assert_eq!(recv(&mut ws), json!({ "id": "after", "type": "complete" }));
}

#[test]
fn the_protocol_is_kept_or_the_connection_closed() {
    let addr = start(
        Graphql {
            connection_init: Duration::from_millis(300),
            ..Graphql::default()
        },
        None,
    );
    let _sql = blog(addr);
    // No connection_init in time.
    let t = Instant::now();
    assert_eq!(closed(&mut open(addr)).0, 4408);
    assert!(t.elapsed() >= Duration::from_millis(290));
    // A subscribe before it.
    let mut ws = open(addr);
    subscribe(&mut ws, "1", POSTS);
    assert_eq!(closed(&mut ws), (4401, "Unauthorized".into()));
    // A wrong password.
    let mut ws = open(addr);
    send(
        &mut ws,
        json!({ "type": "connection_init", "payload": { "Authorization": "Basic YWRtaW46bm8=" } }),
    );
    let (code, why) = closed(&mut ws);
    assert_eq!(code, 4403);
    assert!(why.starts_with("Forbidden: 28P01"), "{why}");
    // Two connection_inits.
    let mut ws = open(addr);
    init(&mut ws, "admin");
    send(&mut ws, json!({ "type": "connection_init" }));
    assert_eq!(closed(&mut ws).0, 4429);
    // An id running already.
    let mut ws = open(addr);
    init(&mut ws, "admin");
    subscribe(&mut ws, "1", POSTS);
    next(&mut ws, "1");
    subscribe(&mut ws, "1", POSTS);
    assert_eq!(
        closed(&mut ws),
        (4409, "Subscriber for 1 already exists".into())
    );
    // Messages not understood.
    for bad in [
        "not json".to_string(),
        json!({ "type": "next", "id": "1" }).to_string(),
        json!({ "type": "subscribe", "payload": { "query": "{ x }" } }).to_string(),
        json!({ "type": "subscribe", "id": "1", "payload": {} }).to_string(),
    ] {
        let mut ws = open(addr);
        init(&mut ws, "admin");
        ws.ws.send(true, bad.as_bytes()).unwrap();
        assert_eq!(closed(&mut ws).0, 4400, "{bad}");
    }
    // The login in the upgrade's own header.
    let mut ws = open_with(
        addr,
        &format!("Authorization: {}\r\n", basic("admin")),
        None,
    );
    send(&mut ws, json!({ "type": "connection_init" }));
    assert_eq!(recv(&mut ws), json!({ "type": "connection_ack" }));
    // An upgrade that does not offer the subprotocol.
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.write_all(
        b"GET /graphql HTTP/1.1\r\nHost: t\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
          Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
          Connection: close\r\n\r\n",
    )
    .unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert!(answer.contains("graphql-transport-ws"), "{answer}");
}

#[test]
fn subscriptions_go_over_tls() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let server = nucleus_tls::ServerTls::from_pem(
        cert.cert.pem().as_bytes(),
        cert.key_pair.serialize_pem().as_bytes(),
    )
    .unwrap();
    let addr = start(Graphql::default(), Some(server));
    let mut sql = blog(addr);
    let tls = nucleus_tls::ClientTls::with_ca_pem(cert.cert.pem().as_bytes()).unwrap();
    let mut ws = open_with(addr, "", Some(&tls));
    init(&mut ws, "admin");
    subscribe(&mut ws, "1", POSTS);
    assert_eq!(next(&mut ws, "1")["data"]["posts"][0]["id"], 1);
    // Changes sent while the server waits to read; messages read between.
    for i in 0..20 {
        sql.execute(
            "INSERT INTO posts VALUES ($1, 'p', 'alice', '')",
            &[nucleus_client::Value::Integer(100 + i)],
        )
        .unwrap();
        let p = next(&mut ws, "1");
        assert_eq!(p["data"]["posts"].as_array().unwrap().len() as i32, 2 + i);
        send(&mut ws, json!({ "type": "ping" }));
        assert_eq!(recv(&mut ws), json!({ "type": "pong" }));
    }
}

#[test]
fn a_connection_runs_at_most_its_operations() {
    let addr = start(Graphql::default(), None);
    let _sql = blog(addr);
    let mut ws = open(addr);
    init(&mut ws, "admin");
    let n = nucleus_graphql::ws::OPERATIONS;
    for i in 0..n {
        subscribe(&mut ws, &i.to_string(), POSTS);
    }
    for _ in 0..n {
        assert_eq!(recv(&mut ws)["type"], "next");
    }
    subscribe(&mut ws, "over", POSTS);
    let m = recv(&mut ws);
    assert_eq!(m["type"], "error", "{m}");
    assert!(
        m["payload"][0]["message"]
            .as_str()
            .unwrap()
            .contains("at most 64"),
        "{m}"
    );
    // One stopped: room for another.
    send(&mut ws, json!({ "id": "0", "type": "complete" }));
    subscribe(&mut ws, "over", POSTS);
    assert_eq!(next(&mut ws, "over")["data"]["posts"][0]["id"], 1);
}
