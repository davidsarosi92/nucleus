//! REST over the `web` front end (PLAN.md §M16.6b R1): PostgREST's forms
//! answered as the same SQL answers them — `select` and embeddings, the
//! filters, `order`, pages, one object — writes and their preferences,
//! the database's privileges and row-level security, PostgREST's errors,
//! and the OpenAPI document.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nucleus_client::{Client, Config};
use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_kv::{Database, Kv, Options};
use nucleus_rest::Rest;
use nucleus_server::serve_front_end;
use nucleus_web::Web;
use serde_json::{Value as Json, json};

fn start() -> SocketAddr {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-rest-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let web = Web::new().with(Arc::new(Rest::default()));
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

fn basic(user: &str) -> String {
    let b = nucleus_crypto::base64_encode(format!("{user}:pw").as_bytes());
    format!("Authorization: Basic {b}\r\n")
}

/// `GET` as `user`: its status and JSON.
fn get(addr: SocketAddr, user: &str, target: &str) -> (u16, Json) {
    let a = send(addr, "GET", target, &basic(user), b"");
    (a.status, a.json())
}

/// A write as `user` with a JSON body and `Prefer`.
fn write(
    addr: SocketAddr,
    user: &str,
    method: &str,
    target: &str,
    prefer: &str,
    body: Json,
) -> Answer {
    let headers = format!(
        "{}Content-Type: application/json\r\nPrefer: {prefer}\r\n",
        basic(user)
    );
    let body = if body.is_null() {
        Vec::new()
    } else {
        body.to_string().into_bytes()
    };
    send(addr, method, target, &headers, &body)
}

fn blog(addr: SocketAddr) -> Client {
    let mut c = client(addr, "nucleus", "nucleus");
    for sql in [
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
        "CREATE TABLE authors (id INT PRIMARY KEY, name TEXT NOT NULL, login TEXT)",
        "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT, author_id INT REFERENCES authors, \
         score FLOAT, draft BOOLEAN NOT NULL DEFAULT false, slug TEXT UNIQUE)",
        "COMMENT ON TABLE posts IS 'what is written'",
        "INSERT INTO authors VALUES (1, 'Ann', 'alice'), (2, 'Bea', 'bob'), (3, 'Cy', NULL)",
        "INSERT INTO posts VALUES (10, 'a first', 1, 1.5, false, 's10'), \
         (11, 'another', 1, NULL, true, 's11'), (12, 'b side', 2, 3.25, false, 's12'), \
         (13, 'quote \" and é', 2, -1, false, 's13'), (14, 'orphan', NULL, 0, false, 's14')",
        "CREATE USER alice PASSWORD 'pw'",
        "CREATE USER bob PASSWORD 'pw'",
        "GRANT SELECT ON posts, authors TO alice, bob",
        "ALTER TABLE posts ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON posts USING (author_id IN \
         (SELECT id FROM authors WHERE login = current_user))",
        "CREATE TABLE secrets (id INT PRIMARY KEY)",
    ] {
        c.execute(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c
}

#[test]
fn reads_take_postgrests_forms() {
    let addr = start();
    let _c = blog(addr);
    let ids = |j: &Json| -> Vec<i64> {
        j.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect()
    };
    // Every column by default, in the table's order.
    let (s, all) = get(addr, "admin", "/rest/posts?id=eq.10");
    assert_eq!(s, 200);
    assert_eq!(
        all,
        json!([{ "id": 10, "title": "a first", "author_id": 1, "score": 1.5, "draft": false, "slug": "s10" }])
    );
    // Columns, an alias, a filter, an order, a limit.
    let (_, got) = get(
        addr,
        "admin",
        "/rest/posts?select=id,t:title&score=gte.0&order=score.desc&limit=2",
    );
    assert_eq!(
        got,
        json!([{ "id": 12, "t": "b side" }, { "id": 10, "t": "a first" }])
    );
    // Embeddings both ways, by the relation's name and the table's.
    let (_, got) = get(
        addr,
        "admin",
        "/rest/posts?select=id,author(name),writer:authors(id)&id=in.(12,14)&order=id",
    );
    assert_eq!(
        got,
        json!([
            { "id": 12, "author": { "name": "Bea" }, "writer": { "id": 2 } },
            { "id": 14, "author": null, "writer": null }
        ])
    );
    let (_, got) = get(
        addr,
        "admin",
        "/rest/authors?select=name,posts(id,title)&posts.order=id.desc&posts.limit=1&posts.title=like.*e*&order=id",
    );
    assert_eq!(
        got,
        json!([
            { "name": "Ann", "posts": [{ "id": 11, "title": "another" }] },
            { "name": "Bea", "posts": [{ "id": 13, "title": "quote \" and é" }] },
            { "name": "Cy", "posts": [] }
        ])
    );
    // The operators.
    for (q, want) in [
        ("score=is.null", vec![11]),
        ("score=not.is.null&order=id", vec![10, 12, 13, 14]),
        ("title=ilike.A*&order=id", vec![10, 11]),
        ("id=neq.10&id=lt.13&order=id", vec![11, 12]),
        ("draft=is.true", vec![11]),
        ("id=not.in.(10,11,12)&order=id", vec![13, 14]),
        ("title=eq.%22quote%20%5C%22%20and%20%C3%A9%22", vec![13]),
        (
            "or=(id.eq.10,and(score.gt.3,draft.is.false))&order=id",
            vec![10, 12],
        ),
        ("not.or=(id.lte.12,score.lt.0)&order=id", vec![14]),
        ("order=score.desc.nullslast&limit=2", vec![12, 10]),
        ("order=score.desc.nullsfirst&limit=2", vec![11, 12]),
        ("order=score.asc.nullsfirst&limit=2", vec![11, 13]),
        // `desc` puts nulls first, as in SQL.
        ("order=author(name).desc,id&limit=3", vec![14, 12, 13]),
        (
            "order=author(name).desc.nullslast,id&limit=3",
            vec![12, 13, 10],
        ),
        ("order=id&offset=3", vec![13, 14]),
    ] {
        let (s, got) = get(addr, "admin", &format!("/rest/posts?select=id&{q}"));
        assert_eq!(s, 200, "{q}: {got}");
        assert_eq!(ids(&got), want, "{q}");
    }
    // A range: the rows answered and Content-Range.
    let a = send(
        addr,
        "GET",
        "/rest/posts?select=id&order=id",
        &format!("{}Range: 1-2\r\n", basic("admin")),
        b"",
    );
    assert_eq!(ids(&a.json()), vec![11, 12]);
    assert_eq!(a.header("Content-Range"), Some("1-2/*"));
    let a = send(addr, "GET", "/rest/posts?id=eq.0", &basic("admin"), b"");
    assert_eq!(a.header("Content-Range"), Some("*/*"));
    // One object asked for.
    let one = format!(
        "{}Accept: application/vnd.pgrst.object+json\r\n",
        basic("admin")
    );
    let a = send(addr, "GET", "/rest/posts?select=title&id=eq.12", &one, b"");
    assert_eq!((a.status, a.json()), (200, json!({ "title": "b side" })));
    let a = send(addr, "GET", "/rest/posts?select=title&id=gt.11", &one, b"");
    assert_eq!(a.status, 406);
    assert_eq!(a.json()["code"], "PGRST116");
    assert_eq!(a.json()["details"], "The result contains 3 rows");
    let a = send(addr, "GET", "/rest/posts?select=title&id=eq.0", &one, b"");
    assert_eq!(a.status, 406);
    assert_eq!(a.json()["details"], "The result contains 0 rows");
}

#[test]
fn what_cannot_be_answered_is_said_as_postgrest_says_it() {
    let addr = start();
    let _c = blog(addr);
    for (target, status, code) in [
        ("/rest/nope", 404, "PGRST205"),
        ("/rest/posts?select=nope", 400, "42703"),
        ("/rest/posts?nope=eq.1", 400, "42703"),
        ("/rest/posts?or=(nope.eq.1)", 400, "42703"),
        ("/rest/posts?order=nope", 400, "42703"),
        ("/rest/posts?select=id,comments(id)", 400, "PGRST200"),
        ("/rest/posts?id=near.1", 400, "PGRST100"),
        ("/rest/posts?select=id::text", 400, "PGRST100"),
        (
            "/rest/posts?author.name=eq.x&select=id,author(name)",
            400,
            "PGRST100",
        ),
        ("/rest/posts?posts.id=eq.1", 400, "PGRST100"),
        ("/rest/posts?id=eq.x", 400, "22P02"),
        ("/rest/posts/1", 404, "PGRST125"),
    ] {
        let (s, got) = get(addr, "admin", target);
        assert_eq!(
            (s, got["code"].as_str().unwrap()),
            (status, code),
            "{target}: {got}"
        );
        assert!(got["message"].is_string(), "{got}");
    }
    let a = send(addr, "PUT", "/rest/posts", &basic("admin"), b"");
    assert_eq!(a.status, 405);
    // A wrong password: the front end's 401.
    let a = send(addr, "GET", "/rest/posts", &basic("nobody"), b"");
    assert_eq!(a.status, 401);
}

#[test]
fn writes_answer_as_they_are_asked() {
    let addr = start();
    let mut c = blog(addr);
    // An insert, nothing answered.
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts",
        "return=minimal",
        json!({ "id": 20, "title": "new" }),
    );
    assert_eq!((a.status, a.body.len()), (201, 0));
    // A list, the rows answered as `select` asks; a default taken.
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?select=id,draft,author(name)",
        "return=representation",
        json!([{ "id": 21, "author_id": 1 }, { "id": 22, "author_id": 2, "draft": true }]),
    );
    assert_eq!(a.status, 201);
    assert_eq!(
        a.json(),
        json!([
            { "id": 21, "draft": false, "author": { "name": "Ann" } },
            { "id": 22, "draft": true, "author": { "name": "Bea" } }
        ])
    );
    // A conflict: refused, merged, or the row left out.
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts",
        "",
        json!({ "id": 20, "title": "again" }),
    );
    assert_eq!((a.status, a.json()["code"].as_str()), (409, Some("23505")));
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?select=id,title",
        "return=representation, resolution=merge-duplicates",
        json!({ "id": 20, "title": "merged" }),
    );
    assert_eq!(
        (a.status, a.json()),
        (201, json!([{ "id": 20, "title": "merged" }]))
    );
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?select=id,title",
        "return=representation,resolution=ignore-duplicates",
        json!({ "id": 20, "title": "ignored" }),
    );
    assert_eq!((a.status, a.json()), (201, json!([])));
    // On a unique column of its own: every column given is set, the key too.
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?select=id,title&on_conflict=slug",
        "return=representation,resolution=merge-duplicates",
        json!({ "id": 99, "slug": "s12", "title": "by slug" }),
    );
    assert_eq!(
        (a.status, a.json()),
        (201, json!([{ "id": 99, "title": "by slug" }]))
    );
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?on_conflict=title",
        "resolution=merge-duplicates",
        json!({ "id": 98 }),
    );
    assert_eq!((a.status, a.json()["code"].as_str()), (400, Some("42P10")));
    // An update by the filters.
    let a = write(
        addr,
        "admin",
        "PATCH",
        "/rest/posts?select=id,score&id=in.(20,21)&order=id",
        "return=representation",
        json!({ "score": 9.5 }),
    );
    assert_eq!(a.status, 400, "order is not taken by a write");
    let a = write(
        addr,
        "admin",
        "PATCH",
        "/rest/posts?select=id,score&id=in.(20,21)",
        "return=representation",
        json!({ "score": 9.5 }),
    );
    assert_eq!(a.status, 200);
    let mut rows = a.json().as_array().unwrap().clone();
    rows.sort_by_key(|r| r["id"].as_i64());
    assert_eq!(
        rows,
        vec![
            json!({ "id": 20, "score": 9.5 }),
            json!({ "id": 21, "score": 9.5 })
        ]
    );
    let a = write(
        addr,
        "admin",
        "PATCH",
        "/rest/posts?id=eq.22",
        "",
        json!({ "title": "t22" }),
    );
    assert_eq!((a.status, a.body.len()), (204, 0));
    // A delete.
    let a = write(
        addr,
        "admin",
        "DELETE",
        "/rest/posts?select=id&score=eq.9.5",
        "return=representation",
        Json::Null,
    );
    assert_eq!(a.status, 200);
    assert_eq!(a.json().as_array().unwrap().len(), 2);
    let a = write(
        addr,
        "admin",
        "DELETE",
        "/rest/posts?id=eq.22",
        "",
        Json::Null,
    );
    assert_eq!(a.status, 204);
    let rows = c
        .rows(
            "SELECT id, title FROM posts WHERE id >= 20 OR id = 12 ORDER BY id",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    // Not JSON: refused before anything runs.
    let a = send(
        addr,
        "POST",
        "/rest/posts",
        &format!("{}Content-Type: text/plain\r\n", basic("admin")),
        b"{}",
    );
    assert_eq!(a.status, 415);
    let a = write(
        addr,
        "admin",
        "POST",
        "/rest/posts?id=eq.1",
        "",
        json!({ "id": 30 }),
    );
    assert_eq!(a.status, 400);
}

#[test]
fn the_database_decides_what_a_caller_may() {
    let addr = start();
    let mut c = blog(addr);
    // Row-level security: her rows, through embeddings too.
    let (_, got) = get(
        addr,
        "alice",
        "/rest/authors?select=name,posts(id)&order=id&posts.order=id",
    );
    assert_eq!(
        got,
        json!([
            { "name": "Ann", "posts": [{ "id": 10 }, { "id": 11 }] },
            { "name": "Bea", "posts": [] },
            { "name": "Cy", "posts": [] }
        ])
    );
    // Not granted: 403 and the database's SQLSTATE.
    let (s, got) = get(addr, "alice", "/rest/secrets");
    assert_eq!((s, got["code"].as_str()), (403, Some("42501")), "{got}");
    let a = write(
        addr,
        "alice",
        "PATCH",
        "/rest/posts",
        "",
        json!({ "title": "x" }),
    );
    assert_eq!((a.status, a.json()["code"].as_str()), (403, Some("42501")));
    // Granted: the policy picks the rows written.
    c.execute("GRANT UPDATE, DELETE ON posts TO alice", &[])
        .unwrap();
    let a = write(
        addr,
        "alice",
        "PATCH",
        "/rest/posts?select=id",
        "return=representation",
        json!({ "draft": true }),
    );
    let mut ids: Vec<i64> = a
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, vec![10, 11]);
    let a = write(
        addr,
        "alice",
        "DELETE",
        "/rest/posts?id=eq.12",
        "return=representation",
        Json::Null,
    );
    assert_eq!((a.status, a.json()), (200, json!([])));
}

#[test]
fn the_openapi_document_describes_the_tables() {
    let addr = start();
    let _c = blog(addr);
    let a = send(addr, "GET", "/rest/", &basic("admin"), b"");
    assert_eq!(a.status, 200);
    assert_eq!(a.header("Content-Type"), Some("application/openapi+json"));
    let doc = a.json();
    assert_eq!(doc["openapi"], "3.0.3");
    assert_eq!(doc["servers"][0]["url"], "/rest");
    let posts = &doc["components"]["schemas"]["posts"];
    assert_eq!(posts["description"], "what is written");
    assert_eq!(posts["properties"]["id"]["type"], "integer");
    assert_eq!(posts["properties"]["score"]["type"], "number");
    assert_eq!(posts["properties"]["score"]["nullable"], true);
    assert_eq!(posts["properties"]["draft"]["type"], "boolean");
    assert_eq!(posts["required"], json!(["id", "draft"]));
    for m in ["get", "post", "patch", "delete"] {
        assert!(doc["paths"]["/posts"][m].is_object(), "{m}");
    }
    let a = send(addr, "POST", "/rest", &basic("admin"), b"");
    assert_eq!(a.status, 405);
    // A page's preflight: the methods and the headers it may send.
    let a = send(
        addr,
        "OPTIONS",
        "/rest/posts",
        "Origin: https://example.com\r\n",
        b"",
    );
    assert_eq!(a.status, 204);
    assert!(
        a.head
            .contains("Access-Control-Allow-Methods: GET, POST, PATCH, DELETE"),
        "{}",
        a.head
    );
    assert!(a.head.contains("Prefer, Range"), "{}", a.head);
    assert!(
        a.head
            .contains("Access-Control-Expose-Headers: Nucleus-Protocol, Content-Range"),
        "{}",
        a.head
    );
}
