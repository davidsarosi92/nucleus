// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! bookshelf: an Axum application on nucleus (README.md).  Its settings
//! come from the environment ([`Settings::from_env`]); its routes are
//! `GET /books` (`?author=`), `POST /books`, `GET /books/{id}` and
//! `GET /about`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use nucleus_client::{Client, Config, Error, Target, Value};
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use tokio::sync::Semaphore;

/// The settings: what differs between a laptop, CI and production.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Where and as whom (the driver's own settings).
    pub config: Config,
    /// Connections kept for writes (the primary) and for reads (a
    /// replica, when the cluster has one).
    pub pool_size: usize,
    /// The HTTP port.
    pub port: u16,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn number<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match env(name) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("{name}: not a number: {v}")),
    }
}

impl Settings {
    /// From the environment, each with a default that reaches a local
    /// server as it starts:
    ///
    /// - `NUCLEUS_HOST`, `NUCLEUS_PORT` — the server; `NUCLEUS_HOSTS`
    ///   (`host:port,host:port`) a cluster's other members, tried after it
    ///   in turn, the primary found among them and found again after a
    ///   failover;
    /// - `NUCLEUS_DATABASE`, `NUCLEUS_USER`, `NUCLEUS_PASSWORD`;
    /// - `NUCLEUS_TLS_CA` (PEM) — TLS, the server's certificate checked
    ///   against it; `NUCLEUS_TLS=1` against Mozilla's roots;
    ///   `NUCLEUS_TLS_CERT` and `NUCLEUS_TLS_KEY` a client certificate
    ///   (mutual TLS: it logs its user in without a password);
    /// - `NUCLEUS_CONNECT_TIMEOUT_MS`, `NUCLEUS_POOL_SIZE`, `PORT`.
    pub fn from_env() -> Result<Self, String> {
        let mut config = Config {
            client_name: "bookshelf".into(),
            ..Config::default()
        };
        if let Some(h) = env("NUCLEUS_HOST") {
            config.host = h;
        }
        config.port = number("NUCLEUS_PORT", config.port)?;
        if let Some(list) = env("NUCLEUS_HOSTS") {
            config.hosts = list
                .split(',')
                .map(|hp| match hp.rsplit_once(':') {
                    Some((h, p)) => p
                        .parse()
                        .map(|p| (h.to_string(), p))
                        .map_err(|_| format!("NUCLEUS_HOSTS: no port in {hp}")),
                    None => Ok((hp.to_string(), nucleus_client::DEFAULT_PORT)),
                })
                .collect::<Result<_, _>>()?;
        }
        if let Some(d) = env("NUCLEUS_DATABASE") {
            config.database = d;
        }
        if let Some(u) = env("NUCLEUS_USER") {
            config.user = u;
        }
        if let Some(p) = env("NUCLEUS_PASSWORD") {
            config.password = Some(p);
        }
        config.connect_timeout =
            Duration::from_millis(number("NUCLEUS_CONNECT_TIMEOUT_MS", 10_000)?);
        config.tls = tls()?;
        Ok(Self {
            config,
            pool_size: number("NUCLEUS_POOL_SIZE", 10)?,
            port: number("PORT", 3000)?,
        })
    }
}

#[cfg(feature = "tls")]
fn tls() -> Result<Option<Arc<dyn nucleus_client::Tls>>, String> {
    use nucleus_tls_client::ClientTls;
    let base = match env("NUCLEUS_TLS_CA") {
        Some(ca) => ClientTls::with_ca_file(std::path::Path::new(&ca))
            .map_err(|e| format!("NUCLEUS_TLS_CA: {e}"))?,
        None if env("NUCLEUS_TLS").as_deref() == Some("1") => ClientTls::new(),
        None => return Ok(None),
    };
    let tls = match (env("NUCLEUS_TLS_CERT"), env("NUCLEUS_TLS_KEY")) {
        (Some(cert), Some(key)) => base
            .with_client_certificate_files(cert.as_ref(), key.as_ref())
            .map_err(|e| format!("NUCLEUS_TLS_CERT: {e}"))?,
        _ => base,
    };
    Ok(Some(Arc::new(tls)))
}

#[cfg(not(feature = "tls"))]
fn tls() -> Result<Option<Arc<dyn nucleus_client::Tls>>, String> {
    if env("NUCLEUS_TLS_CA").is_some() || env("NUCLEUS_TLS").is_some() {
        return Err("TLS asked for, but built without the `tls` feature".into());
    }
    Ok(None)
}

/// A few connections shared by the requests.  The driver is blocking:
/// each query runs on Tokio's blocking threads, on a connection borrowed
/// for it (made when none is idle, up to the pool's size).
pub struct Pool {
    config: Config,
    idle: Mutex<Vec<Client>>,
    permits: Semaphore,
    size: usize,
}

impl Pool {
    pub fn new(config: Config, size: usize) -> Self {
        Self {
            config,
            idle: Mutex::new(Vec::new()),
            permits: Semaphore::new(size),
            size,
        }
    }

    /// Runs `f` on a connection; one that failed is not given back.
    pub async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&mut Client) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let _permit = self.permits.acquire().await.expect("never closed");
        let pool = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let idle = pool.idle.lock().unwrap().pop();
            let mut db = match idle {
                Some(db) => db,
                None => Client::connect(pool.config.clone())?,
            };
            let out = f(&mut db);
            if !matches!(out, Err(Error::Io(_) | Error::Protocol(_))) {
                pool.idle.lock().unwrap().push(db);
            }
            out
        })
        .await
        .expect("the query's thread")
    }
}

/// The application's state: a pool for writes, one for reads.
pub struct Shelf {
    writes: Arc<Pool>,
    reads: Arc<Pool>,
    tls: bool,
}

/// The table, made at start when missing.
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS books (
    id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    title text NOT NULL,
    author text NOT NULL,
    published date,
    added timestamptz NOT NULL DEFAULT now()
)";

const COLUMNS: &str = "id, title, author, published::text, added::text";

/// The application: its pools opened, the schema made.
pub async fn application(s: &Settings) -> Result<Router, Error> {
    let pool = |target| {
        Arc::new(Pool::new(
            Config {
                target,
                ..s.config.clone()
            },
            s.pool_size,
        ))
    };
    let shelf = Arc::new(Shelf {
        writes: pool(Target::Primary),
        reads: pool(Target::PreferReplica),
        tls: s.config.tls.is_some(),
    });
    shelf
        .writes
        .run(|db| db.execute(SCHEMA, &[]).map(drop))
        .await?;
    Ok(Router::new()
        .route("/books", get(list).post(add))
        .route("/books/{id}", get(one))
        .route("/about", get(about))
        .with_state(shelf))
}

/// A database error as an HTTP answer: 400 for what the request got
/// wrong (SQLSTATE classes 22 and 23), 503 otherwise.
pub struct Failed(Error);

impl IntoResponse for Failed {
    fn into_response(self) -> Response {
        let (status, code) = match &self.0 {
            Error::Server(e) if e.code.starts_with("22") || e.code.starts_with("23") => {
                (StatusCode::BAD_REQUEST, Some(e.code.clone()))
            }
            Error::Server(e) => (StatusCode::SERVICE_UNAVAILABLE, Some(e.code.clone())),
            _ => (StatusCode::SERVICE_UNAVAILABLE, None),
        };
        (
            status,
            Json(json!({"error": self.0.to_string(), "code": code})),
        )
            .into_response()
    }
}

impl From<Error> for Failed {
    fn from(e: Error) -> Self {
        Self(e)
    }
}

fn json_of(v: &Value) -> JsonValue {
    match v {
        Value::Null => JsonValue::Null,
        Value::Int(n) => json!(n),
        Value::Integer(n) => json!(n),
        Value::Text(t) => json!(t),
        other => json!(other.to_string()),
    }
}

fn books(r: nucleus_client::Reply) -> Vec<JsonValue> {
    r.rows
        .iter()
        .map(|row| {
            json!({
                "id": json_of(&row[0]),
                "title": json_of(&row[1]),
                "author": json_of(&row[2]),
                "published": json_of(&row[3]),
                "added": json_of(&row[4]),
            })
        })
        .collect()
}

#[derive(Deserialize)]
pub struct ByAuthor {
    author: Option<String>,
}

async fn list(
    State(shelf): State<Arc<Shelf>>,
    Query(q): Query<ByAuthor>,
) -> Result<Json<Vec<JsonValue>>, Failed> {
    let r = shelf
        .reads
        .run(move |db| match q.author {
            None => db.execute(&format!("SELECT {COLUMNS} FROM books ORDER BY title"), &[]),
            Some(a) => db.execute(
                &format!("SELECT {COLUMNS} FROM books WHERE author = $1 ORDER BY title"),
                &[a.into()],
            ),
        })
        .await?;
    Ok(Json(books(r)))
}

async fn one(State(shelf): State<Arc<Shelf>>, Path(id): Path<i64>) -> Result<Response, Failed> {
    let r = shelf
        .reads
        .run(move |db| {
            db.execute(
                &format!("SELECT {COLUMNS} FROM books WHERE id = $1"),
                &[Value::Int(id)],
            )
        })
        .await?;
    Ok(match books(r).pop() {
        Some(b) => Json(b).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such book"})),
        )
            .into_response(),
    })
}

#[derive(Deserialize)]
pub struct NewBook {
    title: Option<String>,
    author: Option<String>,
    published: Option<String>,
}

async fn add(State(shelf): State<Arc<Shelf>>, Json(b): Json<NewBook>) -> Result<Response, Failed> {
    let opt = |v: Option<String>| v.map_or(Value::Null, Value::Text);
    let r = shelf
        .writes
        .run(move |db| {
            db.execute(
                &format!(
                    "INSERT INTO books (title, author, published) VALUES ($1, $2, $3::date) RETURNING {COLUMNS}"
                ),
                &[opt(b.title), opt(b.author), opt(b.published)],
            )
        })
        .await?;
    let book = books(r).pop().expect("RETURNING gives the row");
    let location = format!("/books/{}", book["id"]);
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, location)],
        Json(book),
    )
        .into_response())
}

async fn about(State(shelf): State<Arc<Shelf>>) -> Result<Json<JsonValue>, Failed> {
    let what = |db: &mut Client| {
        // nucleus_wire::role's values.
        let role = match db.role() {
            Some(0) => "primary",
            Some(1) => "replica",
            Some(2) => "read-only",
            _ => "unknown",
        };
        Ok(json!({"server": db.server_version(), "role": role}))
    };
    let writes = shelf.writes.run(what).await?;
    let reads = shelf.reads.run(what).await?;
    Ok(Json(json!({
        "writes": {"pool": shelf.writes.size, "server": writes["server"], "role": writes["role"]},
        "reads": {"pool": shelf.reads.size, "server": reads["server"], "role": reads["role"]},
        "tls": shelf.tls,
    })))
}
