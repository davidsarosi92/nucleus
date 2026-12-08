// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! gRPC (PLAN.md §M16.6b P1) checked against an independent client —
//! `tonic`, over `hyper` and `h2`: statements and their rows, a large
//! result under flow control, many calls on one connection, the statuses,
//! live queries and their cancel, row-level security, TLS with ALPN.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nucleus_grpc::Grpc;
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::serve_front_end;
use tokio_stream::StreamExt;
use tonic::codec::{ProstCodec, Streaming};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request};

#[derive(Clone, PartialEq, prost::Message)]
struct QueryRequest {
    #[prost(string, tag = "1")]
    sql: String,
    #[prost(message, repeated, tag = "2")]
    params: Vec<Value>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Value {
    #[prost(oneof = "Kind", tags = "1, 2, 3, 4, 5, 6")]
    kind: Option<Kind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
#[allow(clippy::enum_variant_names)]
enum Kind {
    #[prost(bool, tag = "1")]
    NullValue(bool),
    #[prost(bool, tag = "2")]
    BoolValue(bool),
    #[prost(int64, tag = "3")]
    IntValue(i64),
    #[prost(double, tag = "4")]
    FloatValue(f64),
    #[prost(string, tag = "5")]
    TextValue(String),
    #[prost(bytes = "vec", tag = "6")]
    BytesValue(Vec<u8>),
}

#[derive(Clone, PartialEq, prost::Message)]
struct Column {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    ty: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Row {
    #[prost(message, repeated, tag = "1")]
    values: Vec<Value>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct QueryReply {
    #[prost(message, repeated, tag = "1")]
    columns: Vec<Column>,
    #[prost(message, repeated, tag = "2")]
    rows: Vec<Row>,
    #[prost(string, tag = "3")]
    tag: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Change {
    #[prost(int64, tag = "1")]
    ts: i64,
    #[prost(message, repeated, tag = "2")]
    columns: Vec<Column>,
    #[prost(message, repeated, tag = "3")]
    deleted: Vec<Row>,
    #[prost(message, repeated, tag = "4")]
    inserted: Vec<Row>,
    #[prost(bool, tag = "5")]
    snapshot: bool,
    #[prost(bool, tag = "6")]
    more: bool,
}

fn start(grpc: Grpc, tls: Option<nucleus_tls::ServerTls>) -> SocketAddr {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-grpc-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = nucleus_server::Config::default();
    if let Some(t) = tls {
        config = config.with_tls(Arc::new(t));
    }
    std::thread::spawn(move || serve_front_end(Arc::new(grpc), listener, db, config));
    addr
}

async fn channel(addr: SocketAddr) -> Channel {
    Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        nucleus_crypto::base64_encode(format!("{user}:{password}").as_bytes())
    )
}

fn text(s: &str) -> Value {
    Value {
        kind: Some(Kind::TextValue(s.into())),
    }
}

fn int(i: i64) -> Value {
    Value {
        kind: Some(Kind::IntValue(i)),
    }
}

/// A call's request as `user`.
fn request<T>(message: T, user: (&str, &str)) -> Request<T> {
    let mut r = Request::new(message);
    r.metadata_mut()
        .insert("authorization", basic(user.0, user.1).parse().unwrap());
    r
}

/// A superuser of its own: once one exists, the server's first user
/// (`nucleus`) is a role like any other, and other roles log in.
const ADMIN: (&str, &str) = ("admin", "pw");

/// A server's channel, its superuser made.
async fn ready(addr: SocketAddr) -> Channel {
    let ch = channel(addr).await;
    query_as(
        &ch,
        ("nucleus", "nucleus"),
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
        Vec::new(),
    )
    .await
    .unwrap();
    ch
}

/// `Query`: every reply, or the status.
#[allow(clippy::result_large_err)]
async fn query_as(
    ch: &Channel,
    user: (&str, &str),
    sql: &str,
    params: Vec<Value>,
) -> Result<Vec<QueryReply>, tonic::Status> {
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let req = request(
        QueryRequest {
            sql: sql.into(),
            params,
        },
        user,
    );
    let mut stream: Streaming<QueryReply> = client
        .server_streaming(
            req,
            "/nucleus.v1.Nucleus/Query".parse().unwrap(),
            ProstCodec::default(),
        )
        .await?
        .into_inner();
    let mut out = Vec::new();
    while let Some(r) = stream.next().await {
        out.push(r?);
    }
    Ok(out)
}

async fn query(ch: &Channel, sql: &str) -> Vec<QueryReply> {
    query_as(ch, ADMIN, sql, Vec::new())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

async fn subscribe(ch: &Channel, user: (&str, &str), sql: &str) -> Streaming<Change> {
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    client
        .server_streaming(
            request(
                QueryRequest {
                    sql: sql.into(),
                    params: Vec::new(),
                },
                user,
            ),
            "/nucleus.v1.Nucleus/Subscribe".parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner()
}

fn ints(rows: &[Row]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r.values[0].kind {
            Some(Kind::IntValue(i)) => i,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn statements_and_their_rows() {
    let addr = start(Grpc::default(), None);
    let ch = ready(addr).await;
    let r = query(&ch, "CREATE TABLE t (id INT PRIMARY KEY, v TEXT, b BYTEA)").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].tag, "CREATE TABLE");
    assert!(r[0].columns.is_empty() && r[0].rows.is_empty());
    let r = query_as(
        &ch,
        ADMIN,
        "INSERT INTO t VALUES ($1, $2, $3), (2, NULL, NULL)",
        vec![
            int(1),
            text("é"),
            Value {
                kind: Some(Kind::BytesValue(vec![0, 255])),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(r.last().unwrap().tag, "INSERT 0 2");

    // Each type as protobuf has it, or as its text.
    let r = query_as(
        &ch,
        ADMIN,
        "SELECT id, v, b, $1::boolean AS x, $2::float8 AS f, DATE '2026-01-02' AS d, \
         NULL::int AS z FROM t ORDER BY id",
        vec![
            Value {
                kind: Some(Kind::BoolValue(true)),
            },
            Value {
                kind: Some(Kind::FloatValue(2.5)),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(r.len(), 1);
    let names: Vec<(&str, &str)> = r[0]
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.ty.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("id", "integer"),
            ("v", "text"),
            ("b", "bytea"),
            ("x", "boolean"),
            ("f", "double precision"),
            ("d", "date"),
            ("z", "integer")
        ]
    );
    assert_eq!(r[0].tag, "SELECT 2");
    let first: Vec<Option<Kind>> = r[0].rows[0].values.iter().map(|v| v.kind.clone()).collect();
    assert_eq!(
        first,
        [
            Some(Kind::IntValue(1)),
            Some(Kind::TextValue("é".into())),
            Some(Kind::BytesValue(vec![0, 255])),
            Some(Kind::BoolValue(true)),
            Some(Kind::FloatValue(2.5)),
            Some(Kind::TextValue("2026-01-02".into())),
            Some(Kind::NullValue(true)),
        ]
    );
    assert_eq!(r[0].rows[1].values[1].kind, Some(Kind::NullValue(true)));

    // A large result: in batches as it comes, the columns first, the
    // tag last; the client's windows (64 KiB) wait for its reads.
    let r = query(
        &ch,
        "SELECT x, md5(x::text) AS h FROM generate_series(1, 100000) x",
    )
    .await;
    assert!(r.len() > 10, "{}", r.len());
    assert_eq!(r[0].columns.len(), 2);
    assert!(r[1..].iter().all(|m| m.columns.is_empty()));
    assert!(r[..r.len() - 1].iter().all(|m| m.tag.is_empty()));
    assert_eq!(r.last().unwrap().tag, "SELECT 100000");
    let all: Vec<i64> = r.iter().flat_map(|m| ints(&m.rows)).collect();
    assert_eq!(all, (1..=100_000).collect::<Vec<_>>());

    // Many calls at once on one connection.
    let mut calls = Vec::new();
    for i in 0..40 {
        let ch = ch.clone();
        calls.push(tokio::spawn(async move {
            let r = query_as(&ch, ADMIN, "SELECT $1::bigint * 2", vec![int(i)])
                .await
                .unwrap();
            ints(&r[0].rows)[0]
        }));
    }
    for (i, c) in calls.into_iter().enumerate() {
        assert_eq!(c.await.unwrap(), i as i64 * 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_fails_is_a_status() {
    let addr = start(Grpc::default(), None);
    let ch = ready(addr).await;
    query(&ch, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    query(&ch, "INSERT INTO t VALUES (1)").await;
    query(&ch, "CREATE USER alice PASSWORD 'pw'").await;
    for (user, sql, code, state) in [
        (ADMIN, "SELEC 1", Code::InvalidArgument, Some("42601")),
        (
            ADMIN,
            "SELECT * FROM nothing",
            Code::NotFound,
            Some("42P01"),
        ),
        (
            ADMIN,
            "INSERT INTO t VALUES (1)",
            Code::AlreadyExists,
            Some("23505"),
        ),
        (ADMIN, "SELECT 1; SELECT 2", Code::InvalidArgument, None),
        (
            ("alice", "pw"),
            "SELECT * FROM t",
            Code::PermissionDenied,
            Some("42501"),
        ),
        (
            ("alice", "nope"),
            "SELECT 1",
            Code::Unauthenticated,
            Some("28P01"),
        ),
        (ADMIN, "SELECT 1/0", Code::InvalidArgument, Some("22012")),
    ] {
        let e = query_as(&ch, user, sql, Vec::new()).await.unwrap_err();
        assert_eq!(e.code(), code, "{sql}: {e:?}");
        assert!(!e.message().is_empty());
        assert_eq!(
            e.metadata()
                .get("nucleus-sqlstate")
                .map(|v| v.to_str().unwrap()),
            state,
            "{sql}"
        );
    }
    // The database the metadata names.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut req = request(
        QueryRequest {
            sql: "SELECT 1".into(),
            params: Vec::new(),
        },
        ADMIN,
    );
    req.metadata_mut()
        .insert("nucleus-database", "elsewhere".parse().unwrap());
    let got: Result<tonic::Response<Streaming<QueryReply>>, _> = client
        .server_streaming(
            req,
            "/nucleus.v1.Nucleus/Query".parse().unwrap(),
            ProstCodec::default(),
        )
        .await;
    let e = match got {
        Err(e) => e,
        Ok(r) => r.into_inner().next().await.unwrap().unwrap_err(),
    };
    assert_eq!(
        e.metadata()
            .get("nucleus-sqlstate")
            .map(|v| v.to_str().unwrap()),
        Some("3D000"),
        "{e:?}"
    );
    assert_eq!(e.code(), Code::NotFound);
    // The deadline is the statement's time limit.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut req = request(
        QueryRequest {
            sql: "SELECT count(*) FROM generate_series(1, 1000000000)".into(),
            params: Vec::new(),
        },
        ADMIN,
    );
    req.set_timeout(Duration::from_millis(300));
    let started = std::time::Instant::now();
    let got: Result<tonic::Response<Streaming<QueryReply>>, _> = client
        .server_streaming(
            req,
            "/nucleus.v1.Nucleus/Query".parse().unwrap(),
            ProstCodec::default(),
        )
        .await;
    let e = match got {
        Err(e) => e,
        Ok(r) => r.into_inner().next().await.unwrap().unwrap_err(),
    };
    // The server ends the statement at the deadline and says
    // DEADLINE_EXCEEDED; the client's own clock, started a moment
    // earlier, may run out first on a slow machine: tonic 0.12 calls
    // that CANCELLED ("Timeout expired").  Either way the call ends at
    // the deadline, not when the count would.
    let own_clock = e.code() == Code::Cancelled && e.message() == "Timeout expired";
    assert!(e.code() == Code::DeadlineExceeded || own_clock, "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    // A method not there.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let e = client
        .server_streaming::<_, QueryReply, _>(
            request(QueryRequest::default(), ADMIN),
            "/nucleus.v1.Nucleus/Nothing".parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::Unimplemented);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_queries_and_their_cancel() {
    // Two streams at once: a cancelled subscription's must come back.
    let addr = start(
        Grpc {
            limits: nucleus_http_serve::h2::Limits {
                streams: 2,
                ..Default::default()
            },
            batch: 64,
            ..Grpc::default()
        },
        None,
    );
    let ch = ready(addr).await;
    query(
        &ch,
        "CREATE TABLE t (id INT PRIMARY KEY, g INT, v TEXT, owner TEXT)",
    )
    .await;
    query(
        &ch,
        "INSERT INTO t VALUES (1, 1, 'a', 'alice'), (2, 1, 'b', 'bob'), (3, 2, 'c', 'alice')",
    )
    .await;
    let mut s = subscribe(&ch, ADMIN, "SELECT id, v FROM t WHERE g = 1").await;
    let first = s.next().await.unwrap().unwrap();
    assert!(first.snapshot && !first.more && first.ts > 0);
    assert_eq!(first.columns.len(), 2);
    let mut ids = ints(&first.inserted);
    ids.sort();
    assert_eq!(ids, [1, 2]);
    // Another group's change says nothing; an update is one row gone and
    // one come.
    query(&ch, "UPDATE t SET v = 'z' WHERE id = 3").await;
    query(&ch, "UPDATE t SET v = 'A' WHERE id = 1").await;
    let c = s.next().await.unwrap().unwrap();
    assert!(!c.snapshot && c.columns.is_empty() && c.ts > first.ts);
    assert_eq!((ints(&c.deleted), ints(&c.inserted)), (vec![1], vec![1]));
    assert_eq!(
        c.inserted[0].values[1].kind,
        Some(Kind::TextValue("A".into()))
    );

    // A changefeed's entries, live.
    query(&ch, "CREATE CHANGEFEED f ON t").await;
    let mut feed = subscribe(&ch, ADMIN, "SELECT op, key FROM f").await;
    assert!(feed.next().await.unwrap().unwrap().inserted.is_empty());
    // Both streams are taken; one cancelled, its stream is let go within
    // a slice of its wait, and a call goes through.
    drop(feed);
    let mut ok = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let call = query_as(&ch, ADMIN, "DELETE FROM t WHERE id = 2", Vec::new());
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(500), call).await {
            ok = true;
            break;
        }
    }
    assert!(ok, "the cancelled subscription's stream was not let go");
    let c = s.next().await.unwrap().unwrap();
    assert_eq!((ints(&c.deleted), ints(&c.inserted)), (vec![2], vec![]));
    let mut feed = subscribe(&ch, ADMIN, "SELECT op, key FROM f").await;
    let entries = feed.next().await.unwrap().unwrap();
    assert_eq!(
        entries.inserted[0].values[0].kind,
        Some(Kind::TextValue("delete".into()))
    );
    drop(feed);
    drop(s);
    // Their streams let go (a slice of their waits).
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Row-level security: her rows only, and her changes.
    query(&ch, "CREATE USER alice PASSWORD 'pw'").await;
    query(&ch, "GRANT SELECT ON t TO alice").await;
    query(&ch, "ALTER TABLE t ENABLE ROW LEVEL SECURITY").await;
    query(&ch, "CREATE POLICY own ON t USING (owner = current_user)").await;
    let mut s = subscribe(&ch, ("alice", "pw"), "SELECT id FROM t").await;
    let mut ids = ints(&s.next().await.unwrap().unwrap().inserted);
    ids.sort();
    assert_eq!(ids, [1, 3]);
    query(&ch, "INSERT INTO t VALUES (4, 1, 'd', 'bob')").await;
    query(&ch, "INSERT INTO t VALUES (5, 1, 'e', 'alice')").await;
    let c = s.next().await.unwrap().unwrap();
    assert_eq!((ints(&c.deleted), ints(&c.inserted)), (vec![], vec![5]));
    drop(s);
    tokio::time::sleep(Duration::from_millis(600)).await;

    // A large batch in parts: `more` on each but the last.
    query(
        &ch,
        "INSERT INTO t SELECT x, 9, 'v', 'bob' FROM generate_series(100, 149) x",
    )
    .await;
    let mut s = subscribe(&ch, ADMIN, "SELECT id FROM t WHERE g = 9").await;
    let mut parts = Vec::new();
    loop {
        let c = s.next().await.unwrap().unwrap();
        let more = c.more;
        parts.push(c);
        if !more {
            break;
        }
    }
    assert!(parts.len() > 3, "{}", parts.len());
    assert!(parts.iter().all(|c| c.snapshot && c.ts == parts[0].ts));
    assert_eq!(parts[0].columns.len(), 1);
    assert!(parts[1..].iter().all(|c| c.columns.is_empty()));
    let mut ids: Vec<i64> = parts.iter().flat_map(|c| ints(&c.inserted)).collect();
    ids.sort();
    assert_eq!(ids, (100..150).collect::<Vec<_>>());
    drop(s);
    tokio::time::sleep(Duration::from_millis(600)).await;

    // A deadline ends a subscription.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut req = request(
        QueryRequest {
            sql: "SELECT id FROM t WHERE g = 2".into(),
            params: Vec::new(),
        },
        ADMIN,
    );
    req.set_timeout(Duration::from_millis(400));
    let mut s: Streaming<Change> = client
        .server_streaming(
            req,
            "/nucleus.v1.Nucleus/Subscribe".parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert!(s.next().await.unwrap().unwrap().snapshot);
    let e = s.next().await.unwrap().unwrap_err();
    assert_eq!(e.code(), Code::DeadlineExceeded);
}

/// A call made by hand over HTTP/2: every header field answered on its
/// stream (the head's and the trailers').
fn raw(addr: SocketAddr, fields: &[(&str, &str)], body: &[u8]) -> Vec<(String, String)> {
    use std::io::{Read, Write};
    let mut tcp = std::net::TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let frame = |kind: u8, flags: u8, payload: &[u8]| {
        let mut f = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        f.extend_from_slice(&[kind, flags]);
        f.extend_from_slice(&(if kind == 4 { 0u32 } else { 1 }).to_be_bytes());
        f.extend_from_slice(payload);
        f
    };
    let mut block = Vec::new();
    nucleus_http_serve::hpack::encode(fields, &mut block);
    let mut out = nucleus_http_serve::h2::PREFACE.to_vec();
    out.extend(frame(4, 0, &[]));
    out.extend(frame(1, 0x4, &block));
    out.extend(frame(0, 0x1, body));
    tcp.write_all(&out).unwrap();
    let mut decoder = nucleus_http_serve::hpack::Decoder::new(4096);
    let mut got = Vec::new();
    loop {
        let mut h = [0u8; 9];
        tcp.read_exact(&mut h).unwrap();
        let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
        let mut p = vec![0u8; len];
        tcp.read_exact(&mut p).unwrap();
        if h[3] == 1 {
            got.extend(decoder.decode(&p, 1 << 16).unwrap());
            if h[4] & 1 != 0 {
                return got;
            }
        }
    }
}

#[test]
fn what_is_not_grpc_or_not_taken() {
    let addr = start(Grpc::default(), None);
    let call = [
        (":method", "POST"),
        (":scheme", "http"),
        (":path", "/nucleus.v1.Nucleus/Query"),
        ("content-type", "application/grpc"),
    ];
    let field = |got: &[(String, String)], name: &str| {
        got.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    };
    let ok_body = [0u8, 0, 0, 0, 0];
    // Compressed: not taken.
    let mut gzip = call.to_vec();
    gzip.push(("grpc-encoding", "gzip"));
    let got = raw(addr, &gzip, &ok_body);
    assert_eq!(field(&got, "grpc-status").as_deref(), Some("12"));
    assert_eq!(field(&got, ":status").as_deref(), Some("200"));
    // Not gRPC: HTTP's own statuses.
    let mut plain = call.to_vec();
    plain[3] = ("content-type", "text/plain");
    assert_eq!(
        field(&raw(addr, &plain, &ok_body), ":status").as_deref(),
        Some("415")
    );
    let mut get = call.to_vec();
    get[0] = (":method", "GET");
    assert_eq!(
        field(&raw(addr, &get, &ok_body), ":status").as_deref(),
        Some("405")
    );
    // Bodies that do not decode.
    for body in [
        &[0u8, 0, 0, 0, 9, 1][..],
        &[1, 0, 0, 0, 0],
        &[0, 0, 0, 0, 2, 0x08, 0x01],
        &[0, 0],
    ] {
        let got = raw(addr, &call, body);
        assert_eq!(field(&got, "grpc-status").as_deref(), Some("3"), "{body:?}");
        assert!(field(&got, "grpc-message").is_some());
    }
    // Reflection's stream: none asked, its end is OK; one cut short, not.
    let reflect = [
        (":method", "POST"),
        (":scheme", "http"),
        (
            ":path",
            "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
        ),
        ("content-type", "application/grpc"),
        ("authorization", "Basic bnVjbGV1czpudWNsZXVz"),
    ];
    for (body, status) in [(&[][..], "0"), (&[0u8, 0, 0, 0, 9, 1], "3")] {
        let got = raw(addr, &reflect, body);
        assert_eq!(
            field(&got, "grpc-status").as_deref(),
            Some(status),
            "{body:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn over_tls_with_alpn() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let server = nucleus_tls::ServerTls::from_pem(
        cert.cert.pem().as_bytes(),
        cert.key_pair.serialize_pem().as_bytes(),
    )
    .unwrap();
    let addr = start(Grpc::default(), Some(server));
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(cert.cert.pem()))
        .domain_name("localhost");
    let ch = Endpoint::from_shared(format!("https://{addr}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect()
        .await
        .unwrap();
    query_as(
        &ch,
        ("nucleus", "nucleus"),
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
        Vec::new(),
    )
    .await
    .unwrap();
    let r = query(&ch, "SELECT 41 + 1").await;
    assert_eq!(ints(&r[0].rows), [42]);
    let r = query(&ch, "SELECT x FROM generate_series(1, 20000) x").await;
    assert_eq!(r.iter().map(|m| m.rows.len()).sum::<usize>(), 20_000);
}

/// The first column of the last reply's first row, as text.
fn first_text(r: &[QueryReply]) -> Option<String> {
    match r.last()?.rows.first()?.values.first()?.kind.as_ref()? {
        Kind::TextValue(t) => Some(t.clone()),
        Kind::IntValue(i) => Some(i.to_string()),
        Kind::NullValue(_) => None,
        other => panic!("{other:?}"),
    }
}

/// A connection's calls of one login run in one session, logged in again
/// for each (issue #28): what a call leaves in it — a setting, a role, a
/// transaction, a `currval`, a deadline's timeout — is not the next
/// call's, and a login refused since is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_s_session_is_left_as_a_login_leaves_it() {
    let addr = start(Grpc::default(), None);
    let ch = ready(addr).await;
    query(&ch, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    query(&ch, "CREATE SEQUENCE s").await;
    query(&ch, "CREATE USER alice PASSWORD 'pw'").await;
    let show = |name: &'static str| {
        let ch = ch.clone();
        // The setting, or that it is unset (42704).
        async move {
            query_as(&ch, ADMIN, &format!("SHOW {name}"), Vec::new())
                .await
                .map(|r| first_text(&r))
                .map_err(|e| e.code())
        }
    };
    let timeout = show("statement_timeout").await;
    let name = show("application_name").await;

    query(&ch, "SET application_name = 'left'").await;
    assert_eq!(show("application_name").await, name);
    query(&ch, "SET ROLE alice").await;
    assert_eq!(
        first_text(&query(&ch, "SELECT current_user").await).as_deref(),
        Some("admin")
    );
    // A transaction a call began ends with it: the next call's insert is
    // committed, seen from another connection.
    query(&ch, "BEGIN").await;
    query(&ch, "INSERT INTO t VALUES (1)").await;
    let other = channel(addr).await;
    assert_eq!(
        first_text(&query(&other, "SELECT count(*) FROM t").await).as_deref(),
        Some("1")
    );
    query(&ch, "SELECT nextval('s')").await;
    let e = query_as(&ch, ADMIN, "SELECT currval('s')", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(
        e.metadata()
            .get("nucleus-sqlstate")
            .map(|v| v.to_str().unwrap()),
        Some("55000"),
        "{e:?}"
    );
    // A deadline's statement_timeout is the call's.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut req = request(
        QueryRequest {
            sql: "SELECT 1".into(),
            params: Vec::new(),
        },
        ADMIN,
    );
    req.set_timeout(Duration::from_secs(60));
    let mut stream: Streaming<QueryReply> = client
        .server_streaming(
            req,
            "/nucleus.v1.Nucleus/Query".parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    while stream.next().await.is_some() {}
    assert_eq!(show("statement_timeout").await, timeout);

    // A login refused since its last call: refused.
    let alice = ("alice", "pw");
    query_as(&ch, alice, "SELECT 1", Vec::new()).await.unwrap();
    query_as(&ch, alice, "SELECT 1", Vec::new()).await.unwrap();
    query(&ch, "ALTER USER alice PASSWORD 'new'").await;
    let e = query_as(&ch, alice, "SELECT 1", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::Unauthenticated, "{e:?}");
    let alice = ("alice", "new");
    query_as(&ch, alice, "SELECT 1", Vec::new()).await.unwrap();
    query(&ch, "ALTER USER alice NOLOGIN").await;
    let e = query_as(&ch, alice, "SELECT 1", Vec::new())
        .await
        .unwrap_err();
    assert_ne!(e.code(), Code::Ok, "{e:?}");
    query(&ch, "ALTER USER alice LOGIN").await;
    query_as(&ch, alice, "SELECT 1", Vec::new()).await.unwrap();
    query(&ch, "REVOKE CONNECT ON DATABASE nucleus FROM PUBLIC").await;
    let e = query_as(&ch, alice, "SELECT 1", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied, "{e:?}");
}
