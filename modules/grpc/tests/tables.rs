// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A service per table (PLAN.md §M16.6b P2), checked with `tonic` and
//! messages written for the test as `nucleus codegen proto` would have
//! them: fields numbered as the columns (a dropped column's number left
//! unused), the methods and their statuses, privileges and row-level
//! security, a table without a key, a watch; and server reflection over
//! its bidirectional stream, its descriptors read by `prost-types`.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nucleus_grpc::Grpc;
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::serve_front_end;
use prost::Message;
use tokio_stream::StreamExt;
use tonic::codec::{ProstCodec, Streaming};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request};

#[derive(Clone, PartialEq, prost::Message)]
struct QueryRequest {
    #[prost(string, tag = "1")]
    sql: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct QueryReply {
    #[prost(string, tag = "3")]
    tag: String,
}

/// `posts` (id, title, score, ~~body~~, at, n, tags): `body` dropped,
/// its number 4 unused; `tags` added after, 7.
#[derive(Clone, PartialEq, prost::Message)]
struct Posts {
    #[prost(int32, optional, tag = "1")]
    id: Option<i32>,
    #[prost(string, optional, tag = "2")]
    title: Option<String>,
    #[prost(double, optional, tag = "3")]
    score: Option<f64>,
    #[prost(string, optional, tag = "5")]
    at: Option<String>,
    #[prost(int64, optional, tag = "6")]
    n: Option<i64>,
    #[prost(string, optional, tag = "7")]
    tags: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PostsKey {
    #[prost(int32, tag = "1")]
    id: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PostsList {
    #[prost(int64, optional, tag = "1")]
    limit: Option<i64>,
    #[prost(message, optional, tag = "2")]
    after: Option<PostsKey>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PostsUpdate {
    #[prost(message, optional, tag = "1")]
    row: Option<Posts>,
    #[prost(string, repeated, tag = "2")]
    fields: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PostsChange {
    #[prost(int64, tag = "1")]
    ts: i64,
    /// Not a table's (nucleus.v1's `Change` has its columns here).
    #[prost(bytes = "vec", repeated, tag = "2")]
    columns: Vec<Vec<u8>>,
    #[prost(message, repeated, tag = "3")]
    deleted: Vec<Posts>,
    #[prost(message, repeated, tag = "4")]
    inserted: Vec<Posts>,
    #[prost(bool, tag = "5")]
    snapshot: bool,
    #[prost(bool, tag = "6")]
    more: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Logs {
    #[prost(string, optional, tag = "1")]
    msg: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct LogsList {
    #[prost(int64, optional, tag = "1")]
    limit: Option<i64>,
}

// Server reflection's messages (grpc.reflection.v1).
#[derive(Clone, PartialEq, prost::Message)]
struct ReflectionRequest {
    #[prost(string, tag = "1")]
    host: String,
    #[prost(oneof = "Ask", tags = "3, 4, 7")]
    ask: Option<Ask>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum Ask {
    #[prost(string, tag = "3")]
    FileByFilename(String),
    #[prost(string, tag = "4")]
    FileContainingSymbol(String),
    #[prost(string, tag = "7")]
    ListServices(String),
}

#[derive(Clone, PartialEq, prost::Message)]
struct ReflectionResponse {
    #[prost(string, tag = "1")]
    valid_host: String,
    #[prost(message, optional, tag = "2")]
    original_request: Option<ReflectionRequest>,
    #[prost(message, optional, tag = "4")]
    files: Option<FileDescriptorResponse>,
    #[prost(message, optional, tag = "6")]
    services: Option<ListServiceResponse>,
    #[prost(message, optional, tag = "7")]
    error: Option<ErrorResponse>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileDescriptorResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    file_descriptor_proto: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ListServiceResponse {
    #[prost(message, repeated, tag = "1")]
    service: Vec<ServiceResponse>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ServiceResponse {
    #[prost(string, tag = "1")]
    name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ErrorResponse {
    #[prost(int32, tag = "1")]
    error_code: i32,
    #[prost(string, tag = "2")]
    error_message: String,
}

fn start() -> SocketAddr {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nucleus-grpc-tables-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        serve_front_end(
            Arc::new(Grpc::default()),
            listener,
            db,
            nucleus_server::Config::default(),
        )
    });
    addr
}

fn request<T>(message: T, user: (&str, &str)) -> Request<T> {
    let mut r = Request::new(message);
    let basic = format!(
        "Basic {}",
        nucleus_crypto::base64_encode(format!("{}:{}", user.0, user.1).as_bytes())
    );
    r.metadata_mut()
        .insert("authorization", basic.parse().unwrap());
    r
}

const ADMIN: (&str, &str) = ("admin", "pw");
const ALICE: (&str, &str) = ("alice", "pw");

async fn sql(ch: &Channel, user: (&str, &str), sql: &str) {
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut s: Streaming<QueryReply> = client
        .server_streaming(
            request(QueryRequest { sql: sql.into() }, user),
            "/nucleus.v1.Nucleus/Query".parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .into_inner();
    while let Some(r) = s.next().await {
        r.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// A unary call of a table's service.
#[allow(clippy::result_large_err)]
async fn call<In: prost::Message + 'static, Out: prost::Message + Default + 'static>(
    ch: &Channel,
    user: (&str, &str),
    path: &str,
    message: In,
) -> Result<Out, tonic::Status> {
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    Ok(client
        .unary(
            request(message, user),
            path.parse().unwrap(),
            ProstCodec::default(),
        )
        .await?
        .into_inner())
}

/// `List`'s rows, or the status.
#[allow(clippy::result_large_err)]
async fn list<In: prost::Message + 'static, Out: prost::Message + Default + 'static>(
    ch: &Channel,
    user: (&str, &str),
    path: &str,
    message: In,
) -> Result<Vec<Out>, tonic::Status> {
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut s: Streaming<Out> = client
        .server_streaming(
            request(message, user),
            path.parse().unwrap(),
            ProstCodec::default(),
        )
        .await?
        .into_inner();
    let mut out = Vec::new();
    while let Some(r) = s.next().await {
        out.push(r?);
    }
    Ok(out)
}

fn post(id: i32, title: &str) -> Posts {
    Posts {
        id: Some(id),
        title: Some(title.into()),
        ..Posts::default()
    }
}

fn ids(rows: &[Posts]) -> Vec<i32> {
    rows.iter().map(|r| r.id.unwrap()).collect()
}

const P: &str = "/nucleus.tables.v1.PostsService/";

#[tokio::test(flavor = "multi_thread")]
async fn a_table_s_service() {
    let addr = start();
    let ch = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    sql(
        &ch,
        ("nucleus", "nucleus"),
        "CREATE USER admin SUPERUSER PASSWORD 'pw'",
    )
    .await;
    for s in [
        "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT NOT NULL, score DOUBLE PRECISION, \
         body TEXT, at TIMESTAMPTZ DEFAULT '2024-01-02 03:04:05+00', n BIGINT)",
        "ALTER TABLE posts DROP COLUMN body",
        "ALTER TABLE posts ADD COLUMN tags TEXT",
        "CREATE TABLE logs (msg TEXT)",
    ] {
        sql(&ch, ADMIN, s).await;
    }
    // Insert: absent fields take their defaults; the row as stored.
    let got: Posts = call(&ch, ADMIN, &format!("{P}Insert"), post(1, "a"))
        .await
        .unwrap();
    assert_eq!(
        got,
        Posts {
            at: Some("2024-01-02 03:04:05+00".into()),
            ..post(1, "a")
        }
    );
    for (id, title) in [(2, "b"), (3, "c")] {
        let row = Posts {
            score: Some(f64::from(id) / 2.0),
            n: Some(-(1 << 40)),
            tags: Some("x".into()),
            ..post(id, title)
        };
        let got: Posts = call(&ch, ADMIN, &format!("{P}Insert"), row.clone())
            .await
            .unwrap();
        assert_eq!(got.score, row.score);
        assert_eq!((got.n, got.tags), (row.n, row.tags));
    }
    // A constraint broken: its status.
    let e = call::<_, Posts>(&ch, ADMIN, &format!("{P}Insert"), post(1, "again"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::AlreadyExists, "{e:?}");
    let no_title = Posts {
        id: Some(9),
        ..Posts::default()
    };
    let e = call::<_, Posts>(&ch, ADMIN, &format!("{P}Insert"), no_title)
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e:?}");
    // Get, by its key.
    let got: Posts = call(&ch, ADMIN, &format!("{P}Get"), PostsKey { id: 2 })
        .await
        .unwrap();
    assert_eq!((got.id, got.title.as_deref()), (Some(2), Some("b")));
    let e = call::<_, Posts>(&ch, ADMIN, &format!("{P}Get"), PostsKey { id: 9 })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::NotFound);
    // List: in the key's order, after a key, so many at most.
    let all: Vec<Posts> = list(&ch, ADMIN, &format!("{P}List"), PostsList::default())
        .await
        .unwrap();
    assert_eq!(ids(&all), [1, 2, 3]);
    let page: Vec<Posts> = list(
        &ch,
        ADMIN,
        &format!("{P}List"),
        PostsList {
            limit: Some(1),
            after: Some(PostsKey { id: 1 }),
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&page), [2]);
    // Update: the fields present; or those named, absent ones to NULL.
    let got: Posts = call(
        &ch,
        ADMIN,
        &format!("{P}Update"),
        PostsUpdate {
            row: Some(post(2, "b2")),
            fields: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (got.title.as_deref(), got.score, got.tags.as_deref()),
        (Some("b2"), Some(1.0), Some("x"))
    );
    let got: Posts = call(
        &ch,
        ADMIN,
        &format!("{P}Update"),
        PostsUpdate {
            row: Some(Posts {
                id: Some(2),
                ..Posts::default()
            }),
            fields: vec!["score".into(), "tags".into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (got.title.as_deref(), got.score, got.tags),
        (Some("b2"), None, None)
    );
    for (update, code) in [
        (
            PostsUpdate {
                row: Some(post(9, "z")),
                fields: Vec::new(),
            },
            Code::NotFound,
        ),
        (
            PostsUpdate {
                row: Some(Posts {
                    id: Some(2),
                    ..Posts::default()
                }),
                fields: Vec::new(),
            },
            Code::InvalidArgument,
        ),
        (
            PostsUpdate {
                row: Some(post(2, "z")),
                fields: vec!["nope".into()],
            },
            Code::InvalidArgument,
        ),
    ] {
        let e = call::<_, Posts>(&ch, ADMIN, &format!("{P}Update"), update)
            .await
            .unwrap_err();
        assert_eq!(e.code(), code, "{e:?}");
    }
    // Delete: the row as it was.
    let got: Posts = call(&ch, ADMIN, &format!("{P}Delete"), PostsKey { id: 3 })
        .await
        .unwrap();
    assert_eq!(got.title.as_deref(), Some("c"));
    let e = call::<_, Posts>(&ch, ADMIN, &format!("{P}Delete"), PostsKey { id: 3 })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::NotFound);
    // A table without a key: List, Insert, Watch.
    let _: Logs = call(
        &ch,
        ADMIN,
        "/nucleus.tables.v1.LogsService/Insert",
        Logs {
            msg: Some("hi".into()),
        },
    )
    .await
    .unwrap();
    let logs: Vec<Logs> = list(
        &ch,
        ADMIN,
        "/nucleus.tables.v1.LogsService/List",
        LogsList::default(),
    )
    .await
    .unwrap();
    assert_eq!(logs[0].msg.as_deref(), Some("hi"));
    for path in [
        "/nucleus.tables.v1.LogsService/Get",
        "/nucleus.tables.v1.NopeService/List",
        "/nucleus.tables.v1.PostsService/Nope",
    ] {
        let e = call::<_, Logs>(&ch, ADMIN, path, LogsList::default())
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::Unimplemented, "{path}: {e:?}");
    }
    // Privileges and row-level security: the caller's.
    for s in [
        "CREATE USER alice PASSWORD 'pw'",
        "GRANT SELECT ON posts TO alice",
        "ALTER TABLE posts ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY few ON posts FOR SELECT USING (id < 2)",
    ] {
        sql(&ch, ADMIN, s).await;
    }
    let seen: Vec<Posts> = list(&ch, ALICE, &format!("{P}List"), PostsList::default())
        .await
        .unwrap();
    assert_eq!(ids(&seen), [1]);
    let e = call::<_, Posts>(&ch, ALICE, &format!("{P}Get"), PostsKey { id: 2 })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::NotFound);
    let e = call::<_, Posts>(&ch, ALICE, &format!("{P}Insert"), post(5, "e"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::PermissionDenied);
    // Watch: the rows, then a commit's changes.
    let mut client = tonic::client::Grpc::new(ch.clone());
    client.ready().await.unwrap();
    let mut watch: Streaming<PostsChange> = client
        .server_streaming(
            request(PostsList::default(), ADMIN),
            format!("{P}Watch").parse().unwrap(),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    let first = watch.next().await.unwrap().unwrap();
    assert!(first.snapshot && first.columns.is_empty());
    assert_eq!(ids(&first.inserted), [1, 2]);
    let _: Posts = call(&ch, ADMIN, &format!("{P}Insert"), post(4, "d"))
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(10), watch.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!next.snapshot && next.ts > 0);
    assert_eq!((ids(&next.inserted), next.deleted.len()), (vec![4], 0));
    let _: Posts = call(&ch, ADMIN, &format!("{P}Delete"), PostsKey { id: 4 })
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(10), watch.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!((ids(&next.deleted), next.inserted.len()), (vec![4], 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn reflection_describes_them() {
    let addr = start();
    let ch = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    for s in [
        "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT, gone TEXT, score REAL)",
        "ALTER TABLE posts DROP COLUMN gone",
        "CREATE TABLE logs (msg TEXT)",
    ] {
        sql(&ch, ("nucleus", "nucleus"), s).await;
    }
    for version in ["v1", "v1alpha"] {
        // One stream: each request answered before the next is sent.
        let (tx, rx) = tokio::sync::mpsc::channel::<ReflectionRequest>(4);
        let mut client = tonic::client::Grpc::new(ch.clone());
        client.ready().await.unwrap();
        let mut answers: Streaming<ReflectionResponse> = client
            .streaming(
                request(
                    tokio_stream::wrappers::ReceiverStream::new(rx),
                    ("nucleus", "nucleus"),
                ),
                format!("/grpc.reflection.{version}.ServerReflection/ServerReflectionInfo")
                    .parse()
                    .unwrap(),
                ProstCodec::default(),
            )
            .await
            .unwrap()
            .into_inner();
        let mut ask = async |a: Ask| {
            tx.send(ReflectionRequest {
                host: "h".into(),
                ask: Some(a),
            })
            .await
            .unwrap();
            answers.next().await.unwrap().unwrap()
        };
        let services = ask(Ask::ListServices(String::new())).await;
        let names: Vec<String> = services
            .services
            .unwrap()
            .service
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            [
                "nucleus.v1.Nucleus",
                "nucleus.tables.v1.PostsService",
                "nucleus.tables.v1.LogsService"
            ]
        );
        let found = ask(Ask::FileContainingSymbol(
            "nucleus.tables.v1.PostsService".into(),
        ))
        .await;
        assert_eq!(found.valid_host, "h");
        let bytes = &found.files.unwrap().file_descriptor_proto[0];
        let file = prost_types::FileDescriptorProto::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            (file.name(), file.package(), file.syntax()),
            (
                "nucleus/tables/v1/tables.proto",
                "nucleus.tables.v1",
                "proto3"
            )
        );
        let posts = &file.message_type[0];
        assert_eq!(posts.name(), "Posts");
        let fields: Vec<(&str, i32, bool)> = posts
            .field
            .iter()
            .map(|f| (f.name(), f.number(), f.proto3_optional()))
            .collect();
        assert_eq!(
            fields,
            [("id", 1, true), ("title", 2, true), ("score", 4, true)]
        );
        assert_eq!(
            posts.field[2].r#type(),
            prost_types::field_descriptor_proto::Type::Float
        );
        let methods = |s: &prost_types::ServiceDescriptorProto| -> Vec<String> {
            s.method.iter().map(|m| m.name().to_string()).collect()
        };
        assert_eq!(
            methods(&file.service[0]),
            ["Get", "List", "Insert", "Update", "Delete", "Watch"]
        );
        assert_eq!(methods(&file.service[1]), ["List", "Insert", "Watch"]);
        let list = &file.service[0].method[1];
        assert_eq!(
            (
                list.input_type(),
                list.output_type(),
                list.server_streaming()
            ),
            (
                ".nucleus.tables.v1.PostsList",
                ".nucleus.tables.v1.Posts",
                true
            )
        );
        // `nucleus.v1`'s file by its name; a symbol not here.
        let v1 = ask(Ask::FileByFilename("nucleus/v1/nucleus.proto".into())).await;
        let file = prost_types::FileDescriptorProto::decode(
            v1.files.unwrap().file_descriptor_proto[0].as_slice(),
        )
        .unwrap();
        assert_eq!(file.service[0].name(), "Nucleus");
        let none = ask(Ask::FileContainingSymbol("nucleus.tables.v1.Nope".into())).await;
        assert_eq!(none.error.unwrap().error_code, 5);
        drop(tx);
        assert!(answers.next().await.is_none());
    }
}
