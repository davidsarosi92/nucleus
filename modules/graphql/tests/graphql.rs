//! GraphQL over the `web` front end (PLAN.md §M16.6b G1): answers as the
//! same SQL gives them, the schema read from the catalog with the caller's
//! eyes, the database's privileges, row-level security and statement
//! budget, the request's limits, and what is not a GraphQL request.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nucleus_client::{Client, Config, Value};
use nucleus_graphql::Graphql;
use nucleus_graphql::compile::Limits;
use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::serve_front_end;
use nucleus_web::Web;
use serde_json::{Value as Json, json};

fn start(limits: Limits) -> SocketAddr {
    // A real database, and so the real clock: the statement budget's.
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-graphql-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let web = Web::new().with(Arc::new(Graphql { limits }));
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

/// A client over the front end's WebSocket, for what the tests set up.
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

/// An answer: its status, head and body.
struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Json {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
}

/// One request on a connection of its own.
fn send(addr: SocketAddr, method: &str, target: &str, headers: &str, body: &[u8]) -> Answer {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let head = format!(
        "{method} {target} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
         Content-Length: {}\r\n{headers}\r\n",
        body.len()
    );
    tcp.write_all(head.as_bytes()).unwrap();
    tcp.write_all(body).unwrap();
    let mut all = Vec::new();
    tcp.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(all[..end].to_vec()).unwrap();
    Answer {
        status: head[9..12].parse().unwrap(),
        head,
        body: all[end + 4..].to_vec(),
    }
}

fn basic(user: &str, password: &str) -> String {
    let b = nucleus_crypto::base64_encode(format!("{user}:{password}").as_bytes());
    format!("Authorization: Basic {b}\r\n")
}

/// `POST /graphql` as `user`: the answer's JSON.
fn graphql(addr: SocketAddr, user: &str, query: &str, variables: Json) -> Json {
    let body = json!({ "query": query, "variables": variables }).to_string();
    let headers = format!("Content-Type: application/json\r\n{}", basic(user, "pw"));
    let a = send(addr, "POST", "/graphql", &headers, body.as_bytes());
    assert_eq!(a.status, 200, "{}", a.head);
    assert!(
        a.head.contains("Content-Type: application/json"),
        "{}",
        a.head
    );
    a.json()
}

/// The blog the tests ask about, `admin` its owner, `alice` and `bob` its
/// writers.
fn blog(addr: SocketAddr) -> Client {
    let mut c = client(addr, "nucleus", "nucleus");
    for sql in [
        // A superuser with a password: the server leaves its first login.
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
        "CREATE TABLE authors (id INT PRIMARY KEY, name TEXT NOT NULL, login TEXT)",
        "COMMENT ON TABLE authors IS 'who writes'",
        "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT, author_id INT REFERENCES authors, \
         score FLOAT, tags TEXT[], draft BOOLEAN NOT NULL DEFAULT false, ranks INT[])",
        "COMMENT ON COLUMN posts.title IS 'what it is called'",
        "INSERT INTO authors VALUES (1, 'Ann', 'alice'), (2, 'Bea', 'bob'), (3, 'Cy', NULL)",
        "INSERT INTO posts VALUES (10, 'a first', 1, 1.5, ARRAY['x','y'], false), \
         (11, 'another', 1, NULL, NULL, true), (12, 'b side', 2, 3.25, ARRAY['z'], false), \
         (13, 'quote \" and \\ and é', 2, -1, '{}', false), (14, 'orphan', NULL, 0, NULL, false)",
        "UPDATE posts SET ranks = ARRAY[id, 1] WHERE id = 12",
        "CREATE USER alice PASSWORD 'pw'",
        "CREATE USER bob PASSWORD 'pw'",
        "GRANT SELECT ON posts TO alice, bob",
        "GRANT SELECT ON authors TO alice",
        "ALTER TABLE posts ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON posts USING (author_id IN \
         (SELECT id FROM authors WHERE login = current_user))",
        // Rows seen through GraphQL only.
        "CREATE TABLE notes (id INT PRIMARY KEY)",
        "INSERT INTO notes VALUES (1)",
        "GRANT SELECT ON notes TO alice",
        "ALTER TABLE notes ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY web ON notes USING (current_setting('nucleus.front_end') = 'graphql')",
    ] {
        c.execute(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c
}

#[test]
fn answers_are_the_same_sqls() {
    let addr = start(Limits::default());
    let mut c = blog(addr);
    let nucleus = |q: &str, v: Json| {
        let body = json!({ "query": q, "variables": v }).to_string();
        let headers = format!("Content-Type: application/json\r\n{}", basic("admin", "pw"));
        send(addr, "POST", "/graphql", &headers, body.as_bytes()).json()
    };
    // Rows, their order, a filter, a limit, and both relations.
    let got = nucleus(
        r#"query ($min: Float) {
             posts(where: {score: {_gte: $min}}, order_by: {score: desc}, limit: 3) {
               id title author { name } tags
             }
             authors(order_by: {id: asc}) { name posts(order_by: {id: asc}) { id } }
           }"#,
        json!({ "min": 0 }),
    );
    let rows = c
        .rows(
            "SELECT id, title, (SELECT name FROM authors a WHERE a.id = p.author_id) FROM posts p \
             WHERE score >= 0 ORDER BY score DESC LIMIT 3",
            &[],
        )
        .unwrap();
    let posts: Vec<Json> = rows
        .iter()
        .map(|r| {
            let Value::Integer(id) = r[0] else { panic!() };
            let Value::Text(title) = &r[1] else { panic!() };
            let author = match &r[2] {
                Value::Text(n) => json!({ "name": n }),
                _ => Json::Null,
            };
            json!({ "id": id, "title": title, "author": author, "tags": got["data"]["posts"]
                .as_array().unwrap().iter().find(|p| p["id"] == id).unwrap()["tags"] })
        })
        .collect();
    assert_eq!(got["data"]["posts"], Json::Array(posts), "{got}");
    assert_eq!(got["data"]["posts"][0]["tags"], json!(["z"]));
    // An array of integers, a boolean.
    let one = nucleus("{ posts_by_pk(id: 12) { ranks draft } }", json!({}));
    assert_eq!(
        one["data"]["posts_by_pk"],
        json!({ "ranks": [12, 1], "draft": false })
    );
    assert_eq!(
        got["data"]["authors"],
        json!([
            { "name": "Ann", "posts": [{ "id": 10 }, { "id": 11 }] },
            { "name": "Bea", "posts": [{ "id": 12 }, { "id": 13 }] },
            { "name": "Cy", "posts": [] },
        ])
    );
    // Keys in the order asked, aliases, a row by its key, text escaped.
    let a = send(
        addr,
        "POST",
        "/graphql",
        &format!(
            "Content-Type: application/json\r\n{}",
            basic("admin", "pw")
        ),
        json!({ "query": "{ one: posts_by_pk(id: 13) { title id } none: posts_by_pk(id: 99) { id } }" })
            .to_string()
            .as_bytes(),
    );
    let text = String::from_utf8(a.body.clone()).unwrap();
    assert!(text.contains(r#"{"title":"#), "{text}");
    assert_eq!(
        a.json(),
        json!({ "data": { "one": { "title": "quote \" and \\ and é", "id": 13 }, "none": null } })
    );
    // Boolean logic, `_in`, `_is_null`, `_like`.
    let got = nucleus(
        r#"{ posts(where: {_or: [{author_id: {_is_null: true}},
                                 {_and: [{id: {_in: [10, 12]}}, {title: {_like: "%side"}}]}]},
                   order_by: {id: asc}) { id } }"#,
        json!({}),
    );
    assert_eq!(got["data"]["posts"], json!([{ "id": 12 }, { "id": 14 }]));
    // Filtering by a relation.
    let got = nucleus(
        r#"{ posts(where: {author: {name: {_eq: "Bea"}}}, order_by: {id: asc}) { id } }"#,
        json!({}),
    );
    assert_eq!(got["data"]["posts"], json!([{ "id": 12 }, { "id": 13 }]));
    // `GET` with the query in the URL.
    let q = "%7B%20authors_by_pk(id%3A%203)%20%7B%20name%20%7D%20%7D";
    let a = send(
        addr,
        "GET",
        &format!("/graphql?query={q}"),
        &basic("admin", "pw"),
        b"",
    );
    assert_eq!(
        a.json(),
        json!({ "data": { "authors_by_pk": { "name": "Cy" } } })
    );
}

#[test]
fn the_schema_describes_itself() {
    let addr = start(Limits::default());
    let mut c = blog(addr);
    // A partitioned table is one type; its partitions are none.
    c.execute(
        "CREATE TABLE events (id INT, at DATE) PARTITION BY RANGE (at)",
        &[],
    )
    .unwrap();
    c.execute(
        "CREATE TABLE events_2024 PARTITION OF events \
         FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')",
        &[],
    )
    .unwrap();
    let got = graphql(
        addr,
        "alice",
        r#"{ __schema { queryType { name } types { name } }
             __type(name: "authors") { description fields { name type { kind name ofType { name } } } } }"#,
        json!({}),
    );
    let names: Vec<&str> = got["data"]["__schema"]["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for n in [
        "authors",
        "posts",
        "posts_bool_exp",
        "Query",
        "String",
        "Boolean",
        "events",
    ] {
        assert!(names.contains(&n), "{n} in {names:?}");
    }
    assert!(!names.contains(&"events_2024"), "{names:?}");
    assert_eq!(got["data"]["__schema"]["queryType"]["name"], "Query");
    let t = &got["data"]["__type"];
    assert_eq!(t["description"], "who writes");
    let fields: Vec<&str> = t["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["id", "name", "login", "posts"]);
    assert_eq!(t["fields"][1]["type"]["kind"], "NON_NULL");
}

#[test]
fn permissions_are_the_databases() {
    let addr = start(Limits::default());
    let _c = blog(addr);
    // Row-level security: each sees their own posts.
    let got = graphql(
        addr,
        "alice",
        "{ posts(order_by: {id: asc}) { id } }",
        json!({}),
    );
    assert_eq!(got["data"]["posts"], json!([{ "id": 10 }, { "id": 11 }]));
    let got = graphql(
        addr,
        "bob",
        "{ posts(order_by: {id: asc}) { id } }",
        json!({}),
    );
    assert_eq!(got["data"]["posts"], json!([{ "id": 12 }, { "id": 13 }]));
    // Through a relation too: alice's authors show only her posts.
    let got = graphql(
        addr,
        "alice",
        "{ authors(order_by: {id: asc}) { name posts { id } } }",
        json!({}),
    );
    assert_eq!(
        got["data"]["authors"],
        json!([
            { "name": "Ann", "posts": [{ "id": 10 }, { "id": 11 }] },
            { "name": "Bea", "posts": [] },
            { "name": "Cy", "posts": [] },
        ])
    );
    // The session knows its front end: a policy may ask.
    let got = graphql(addr, "alice", "{ notes { id } }", json!({}));
    assert_eq!(got["data"]["notes"], json!([{ "id": 1 }]), "{got}");
    let mut over_ncp = client(addr, "alice", "pw");
    assert!(
        over_ncp
            .rows("SELECT id FROM notes", &[])
            .unwrap()
            .is_empty()
    );
    // A table not granted: the database's refusal, its SQLSTATE.
    let got = graphql(addr, "bob", "{ authors { name } }", json!({}));
    assert_eq!(got["data"], Json::Null, "{got}");
    assert_eq!(got["errors"][0]["extensions"]["code"], "42501", "{got}");
    // No login, a wrong password: refused before any GraphQL.
    let body = json!({ "query": "{ posts { id } }" }).to_string();
    let a = send(
        addr,
        "POST",
        "/graphql",
        "Content-Type: application/json\r\n",
        body.as_bytes(),
    );
    assert_eq!(a.status, 401);
    assert!(a.head.contains("WWW-Authenticate: Basic"), "{}", a.head);
    let a = send(
        addr,
        "POST",
        "/graphql",
        &format!("Content-Type: application/json\r\n{}", basic("alice", "no")),
        body.as_bytes(),
    );
    assert_eq!(a.status, 401);
    assert!(String::from_utf8_lossy(&a.body).starts_with("28P01"));
}

#[test]
fn a_connection_is_one_login() {
    let addr = start(Limits::default());
    let mut c = blog(addr);
    // Requests on a connection kept alive, with the same proof: one login
    // in the audit log, as a TCP connection's.
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut r = std::io::BufReader::new(tcp.try_clone().unwrap());
    let body = json!({ "query": "{ posts { id } notes { id } }" }).to_string();
    for _ in 0..3 {
        let head = format!(
            "POST /graphql HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\n{}\
             Content-Length: {}\r\n\r\n",
            basic("alice", "pw"),
            body.len()
        );
        tcp.write_all(head.as_bytes()).unwrap();
        tcp.write_all(body.as_bytes()).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(std::io::BufRead::read_line(&mut r, &mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            assert!(!line.starts_with("Connection: close"), "{line}");
        }
        let mut answer = vec![0; length];
        r.read_exact(&mut answer).unwrap();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.contains(r#"{"id":10}"#), "{answer}");
        assert!(answer.contains(r#""notes":[{"id":1}]"#), "{answer}");
    }
    let rows = c
        .rows(
            "SELECT count(*) FROM nc_catalog.audit \
             WHERE kind = 'login' AND ok AND session_user_name = 'alice'",
            &[],
        )
        .unwrap();
    assert_eq!(rows[0][0], Value::Int(1));
}

#[test]
fn a_request_is_bounded() {
    let addr = start(Limits {
        depth: 3,
        fields: 10,
    });
    let mut c = blog(addr);
    let deep = "{ posts { author { posts { author { name } } } } }";
    let got = graphql(addr, "alice", deep, json!({}));
    assert_eq!(
        got["errors"][0]["extensions"]["code"],
        "GRAPHQL_VALIDATION_FAILED"
    );
    assert!(
        got["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("deep"),
        "{got}"
    );
    let ok = "{ posts { author { posts { id } } } }";
    assert!(graphql(addr, "alice", ok, json!({}))["errors"].is_null());
    let wide = "{ a: posts { id } b: posts { id } c: posts { id } d: posts { id } \
                e: posts { id } f: posts { id } }";
    let got = graphql(addr, "alice", wide, json!({}));
    assert!(
        got["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("fields"),
        "{got}"
    );
    // The database's statement budget ends a statement that runs too long.
    c.execute(
        "CREATE TABLE big AS SELECT g AS id, md5(g::text) AS v FROM generate_series(1, 100000) g",
        &[],
    )
    .unwrap();
    c.execute("GRANT SELECT ON big TO alice", &[]).unwrap();
    c.execute("ALTER DATABASE nucleus SET statement_timeout = '1ms'", &[])
        .unwrap();
    let got = graphql(
        addr,
        "alice",
        r#"{ big(where: {v: {_like: "%zz%"}}) { id } }"#,
        json!({}),
    );
    assert_eq!(got["errors"][0]["extensions"]["code"], "57014", "{got}");
}

#[test]
fn what_is_not_graphql_is_answered() {
    let addr = start(Limits::default());
    let _c = blog(addr);
    let auth = basic("alice", "pw");
    // A body of another media type (a form of another site): refused
    // before any login.
    let a = send(
        addr,
        "POST",
        "/graphql",
        "Content-Type: text/plain\r\n",
        b"{\"query\": \"{ posts { id } }\"}",
    );
    assert_eq!(a.status, 415);
    // Not JSON, no query, a query that does not parse, an unknown field.
    let post = |body: &[u8]| {
        send(
            addr,
            "POST",
            "/graphql",
            &format!("Content-Type: application/json\r\n{auth}"),
            body,
        )
    };
    assert_eq!(post(b"{").status, 400);
    assert_eq!(post(b"{\"variables\": {}}").status, 400);
    let got = post(br#"{"query": "{ posts { id "}"#).json();
    assert_eq!(
        got["errors"][0]["extensions"]["code"],
        "GRAPHQL_PARSE_FAILED"
    );
    assert!(
        got["errors"][0]["locations"][0]["line"].is_number(),
        "{got}"
    );
    let got = post(br#"{"query": "{ posts { nope } }"}"#).json();
    assert!(
        got["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("nope"),
        "{got}"
    );
    // `application/graphql`: the body is the query.
    let a = send(
        addr,
        "POST",
        "/graphql",
        &format!("Content-Type: application/graphql\r\n{auth}"),
        b"{ posts_by_pk(id: 10) { title } }",
    );
    assert_eq!(
        a.json(),
        json!({ "data": { "posts_by_pk": { "title": "a first" } } })
    );
    // Of several operations, the one `operationName` names.
    let got = post(
        json!({
            "query": "query a { posts_by_pk(id: 10) { id } } query b { posts_by_pk(id: 11) { id } }",
            "operationName": "b"
        })
        .to_string()
        .as_bytes(),
    )
    .json();
    assert_eq!(got, json!({ "data": { "posts_by_pk": { "id": 11 } } }));
    // The preflight, for a page of any origin.
    let a = send(addr, "OPTIONS", "/graphql", "", b"");
    assert_eq!(a.status, 204);
    assert!(
        a.head.contains("Access-Control-Allow-Methods: GET, POST"),
        "{}",
        a.head
    );
    // Another path: named.
    for path in ["/nothing", "/graphqlx"] {
        let a = send(addr, "GET", path, "", b"");
        assert_eq!(a.status, 404);
        assert!(String::from_utf8_lossy(&a.body).contains("/graphql is graphql"));
    }
}
