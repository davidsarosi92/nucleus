// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `postgres` connector (PLAN.md §M24 X6): a PostgreSQL table as a
//! foreign table, read through this crate's client.
//!
//! ```sql
//! CREATE SERVER sales FOREIGN DATA WRAPPER postgres
//!     OPTIONS (host 'db.internal', port '5432', dbname 'sales', sslmode 'require');
//! CREATE USER MAPPING FOR reporting SERVER sales OPTIONS (user 'reader', secret 'sales_pw');
//! CREATE FOREIGN TABLE orders SERVER sales OPTIONS (schema_name 'public', table_name 'orders');
//! IMPORT FOREIGN SCHEMA public FROM SERVER sales INTO public;
//! ```
//!
//! Options (a server's, a mapping's and a table's together): `host`,
//! `port` (5432), `dbname`, `sslmode` (`verify-full`, the default but on
//! this machine; an administrator's server may say `require`, `prefer` or
//! `disable`), `tls_ca` (PEM) or `tls_pin` (a certificate's SHA-256) for
//! one no public authority issued, `connect_timeout` (seconds, 10), `fetch_size` (rows a
//! round trip, 10000); `user` and `secret` (its password); `schema_name`
//! and `table_name` (postgres_fdw's names; `table 'schema.name'` too).
//!
//! **Correct before fast.**  The remote session is pinned (UTC, ISO
//! dates, `search_path = pg_catalog`, `extra_float_digits = 3`: the
//! client's [`crate::client::PINNED`]), so values come back as nucleus
//! reads them.  A conjunct is sent only when PostgreSQL decides it as
//! nucleus does: a column of a type both share against a constant
//! written as a typed literal; a text range or pattern under `COLLATE
//! "C"` (nucleus orders text by its bytes, a remote column by its own
//! collation).  Each read is one remote transaction, `REPEATABLE READ
//! READ ONLY`: its rows are of one snapshot.  Its rows come by a cursor,
//! `fetch_size` at a time; the connection is closed when the read ends or
//! is dropped.
//!
//! **What may be reached.**  The server's address is a URL to the
//! database's lists (`postgres://host:port/dbname`, `external_urls`), and
//! a role other than an administrator reaches a private, loopback or
//! link-local address only when that URL is listed.

use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::Duration;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use nucleus_sql::ext::foreign::{
    AggFunc, Aggregation, Attempt, Change, Conjunct, Connector, Context, Join, JoinKind, Location,
    More, Op, Options, Order, OrderKey, Remote, RemoteTable, Request, Rows, SourceColumn, Support,
    matches,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, TypeRef, Value};

use crate::client::{Client, Config, Isolation, SslMode, Tls};
use crate::convert::{RowConverter, data_type};
use crate::quote::{quote_ident, quote_literal};
use nucleus_client::{Check, MakeTls, Progress, Step};

/// The `postgres` connector.  To another machine it asks for TLS and
/// checks the certificate unless an administrator's server says less
/// (PLAN.md §M30 A13).
pub struct Postgres {
    verified: Option<Box<MakeTls>>,
    unverified: Option<Arc<dyn Tls>>,
}

impl Postgres {
    /// One whose `verify-full` checks certificates as `verified` makes it
    /// (`nucleus_tls::ClientTls`), and whose `require` and `prefer` encrypt
    /// with `unverified` (libpq's meaning of the modes); `None`: none.
    pub fn new(verified: Option<Box<MakeTls>>, unverified: Option<Arc<dyn Tls>>) -> Postgres {
        Postgres {
            verified,
            unverified,
        }
    }

    fn tls_for(&self, mode: SslMode, o: &Options) -> Result<Option<Arc<dyn Tls>>> {
        if mode != SslMode::VerifyFull {
            return Ok(self.unverified.clone());
        }
        let check = checked(o)?;
        (self.verified.as_ref())
            .map(|make| {
                make(&check).map_err(|e| Error::invalid_parameter(format!("option tls_ca: {e}")))
            })
            .transpose()
    }
}

fn checked(o: &Options) -> Result<Check> {
    Check::of(o.get("tls_ca"), o.get("tls_pin")).map_err(Error::invalid_parameter)
}

/// Whether the server is on this machine: its Unix socket or loopback.
fn here(o: &Options) -> bool {
    o.get("host")
        .is_none_or(|h| h.starts_with('/') || nucleus_client::is_loopback(h))
}

/// `sslmode`, or `tls` as the other systems' servers have it:
/// `verify-full` unless said, `prefer` on this machine.
fn sslmode(o: &Options) -> Result<SslMode> {
    let tls = match o.get("tls") {
        None => None,
        Some(_) if o.get("sslmode").is_some() => {
            return Err(Error::invalid_parameter("tls or sslmode, not both"));
        }
        Some("verify") => Some("verify-full"),
        Some("unverified") => Some("require"),
        Some("off") => Some("disable"),
        Some(t) => {
            return Err(Error::invalid_parameter(format!(
                "option tls: \"{t}\" is not verify, unverified or off"
            )));
        }
    };
    match tls.or(o.get("sslmode")) {
        Some(m) => m.parse().map_err(Error::invalid_parameter),
        None if o.get("tls_ca").is_some() || o.get("tls_pin").is_some() => Ok(SslMode::VerifyFull),
        None if here(o) => Ok(SslMode::Prefer),
        None => Ok(SslMode::VerifyFull),
    }
}

fn need<'a>(o: &'a Options, name: &str) -> Result<&'a str> {
    o.get(name)
        .ok_or_else(|| Error::invalid_parameter(format!("option {name} is required")))
}

fn port(o: &Options) -> Result<u16> {
    Ok(o.number("port", 1..=65535)?.unwrap_or(5432) as u16)
}

fn url(o: &Options) -> Option<String> {
    let host = o.get("host")?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Some(format!(
        "postgres://{host}:{}/{}",
        port(o).unwrap_or(5432),
        o.get("dbname").unwrap_or("")
    ))
}

/// The remote table: `schema_name` and `table_name`, or `table` (`name`
/// or `schema.name`), quoted.
fn remote_table(o: &Options) -> Result<String> {
    if let Some(t) = o.get("table_name") {
        return Ok(match o.get("schema_name") {
            Some(s) => format!("{}.{}", quote_ident(s), quote_ident(t)),
            // (The session's search_path is pg_catalog alone: a name
            // without a schema is public's, as postgres_fdw takes it.)
            None => format!("public.{}", quote_ident(t)),
        });
    }
    let t = o.get("table").ok_or_else(|| {
        Error::invalid_parameter(
            "a PostgreSQL foreign table needs OPTIONS (table_name '…' [, schema_name '…'])",
        )
    })?;
    Ok(match t.split_once('.') {
        Some((s, n)) => format!("{}.{}", quote_ident(s), quote_ident(n)),
        None => format!("public.{}", quote_ident(t)),
    })
}

/// The remote table's schema and name, unquoted.
fn table_parts(o: &Options) -> Result<(String, String)> {
    if let Some(t) = o.get("table_name") {
        return Ok((
            o.get("schema_name").unwrap_or("public").to_string(),
            t.to_string(),
        ));
    }
    let t = need(o, "table")?;
    Ok(match t.split_once('.') {
        Some((s, n)) => (s.to_string(), n.to_string()),
        None => ("public".to_string(), t.to_string()),
    })
}

/// A live copy's identity (§M24.5 Y10): its server, database, table and
/// slot.
fn live_id(o: &Options, live: &crate::live::Live) -> Result<String> {
    let (s, t) = table_parts(o)?;
    Ok(format!(
        "{}:{}/{}/{s}.{t}/{}",
        o.get("host").unwrap_or(""),
        port(o)?,
        o.get("dbname").unwrap_or(""),
        live.slot
    ))
}

/// A connection for this read, its session pinned.
fn connect(p: &Postgres, cx: &Context, o: &Options) -> Result<Client> {
    connect_noting(p, cx, o, None)
}

/// [`connect`], its steps told to `progress`.
fn connect_noting(
    p: &Postgres,
    cx: &Context,
    o: &Options,
    progress: Option<Arc<Progress>>,
) -> Result<Client> {
    let sslmode = sslmode(o)?;
    let tls = p.tls_for(sslmode, o)?;
    let host = need(o, "host")?.to_string();
    let port = port(o)?;
    let policy = cx.policy();
    let u = url(o).unwrap_or_default();
    let mut addresses: Vec<std::net::SocketAddr> = Vec::new();
    if !policy.private_addresses(&u) {
        // The client connects to these, not to what a second look says.
        let host_only = host.trim_start_matches('[').trim_end_matches(']');
        addresses = (host_only, port)
            .to_socket_addrs()
            .map_err(|e| Error::io(format!("{host}: {e}")))?
            .collect();
        if addresses.iter().any(|a| !nucleus_http::is_public(a.ip())) {
            return Err(Error::insufficient_privilege(format!(
                "{host} is a private, loopback or link-local address"
            ))
            .with_hint(format!(
                "an administrator lists the server: ALTER DATABASE nucleus SET external_urls = '{u}'"
            )));
        }
    }
    let connect_timeout = Duration::from_secs(o.number("connect_timeout", 1..=3600)?.unwrap_or(10));
    let read_timeout = cx
        .time_left()
        .unwrap_or(Duration::from_secs(300))
        .min(Duration::from_secs(3600))
        .max(Duration::from_millis(100));
    let user = o.get("user").unwrap_or("nucleus").to_string();
    let config = Config {
        host,
        port,
        database: o.get("dbname").unwrap_or(&user).to_string(),
        user,
        password: cx.secret().map(|s| s.expose().to_string()),
        sslmode,
        tls,
        connect_timeout,
        read_timeout,
        addresses,
        progress,
        ..Config::default()
    };
    Ok(Client::connect(&config)?)
}

/// The SQL type a value is written as, for the types PostgreSQL and
/// nucleus read alike.
fn sql_type(t: DataType) -> Option<&'static str> {
    Some(match t {
        DataType::Bool => "boolean",
        DataType::SmallInt => "int2",
        DataType::Integer => "int4",
        DataType::BigInt => "int8",
        DataType::Real => "float4",
        DataType::Float => "float8",
        DataType::Numeric => "numeric",
        DataType::Text => "text",
        DataType::Date => "date",
        DataType::Time => "time",
        DataType::Timestamp => "timestamp",
        DataType::TimestampTz => "timestamptz",
        DataType::Interval => "interval",
        _ => return None,
    })
}

/// A constant as a typed literal (`'2026-01-02'::date`).
fn literal(v: &Value, t: DataType) -> Option<String> {
    let ty = sql_type(t)?;
    let text = match v {
        Value::Null => return None,
        Value::Text(s) => s.clone(),
        v => v.render(),
    };
    Some(format!("{}::{ty}", quote_literal(&text)))
}

/// A conjunct as SQL over the remote columns, when PostgreSQL decides it
/// as nucleus does.
fn deparse(c: &Conjunct, cols: &[SourceColumn]) -> Option<String> {
    deparse_as(c, cols, &|i| quote_ident(&cols[i].name))
}

/// [`deparse`], column `i` written `name(i)` (a join's qualified).
fn deparse_as(
    c: &Conjunct,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Option<String> {
    let col = cols.get(c.column())?;
    let name = name(c.column());
    sql_type(col.ty)?;
    let text = col.ty == DataType::Text;
    let collated = |s: String| {
        if text {
            format!("{s} COLLATE \"C\"")
        } else {
            s
        }
    };
    Some(match c {
        // PostgreSQL has no test of a Bloom filter: the keys' range goes.
        Conjunct::Bloom { .. } => return None,
        Conjunct::IsNull { negated, .. } => {
            format!("{name} IS {}NULL", if *negated { "NOT " } else { "" })
        }
        // Equality is the same under every deterministic collation.
        Conjunct::Compare {
            op: Op::Eq, value, ..
        } => format!("{name} = {}", literal(value, col.ty)?),
        Conjunct::Compare {
            op: Op::Ne, value, ..
        } => format!("{name} <> {}", literal(value, col.ty)?),
        Conjunct::Compare { op, value, .. } => {
            format!(
                "{} {} {}",
                collated(name.clone()),
                op.sql(),
                literal(value, col.ty)?
            )
        }
        Conjunct::In { values, .. } => {
            let items = values
                .iter()
                .map(|v| literal(v, col.ty))
                .collect::<Option<Vec<_>>>()?;
            format!("{name} IN ({})", items.join(", "))
        }
        Conjunct::Like {
            pattern,
            case_insensitive,
            ..
        } if text => format!(
            "{} {} {}",
            collated(name.clone()),
            if *case_insensitive { "ILIKE" } else { "LIKE" },
            quote_literal(pattern)
        ),
        Conjunct::Like { .. } => return None,
    })
}

/// Whether `t` is nucleus's `vector` (pgvector's `vector` read as it).
fn is_vector(t: DataType) -> bool {
    matches!(t, DataType::Ext(e) if e.name() == "vector")
}

/// A remote column's type: by its OID, pgvector's `vector` (an
/// extension's, of no fixed OID) by its name.
fn remote_type(oid: Option<&str>, name: Option<&str>) -> DataType {
    if name == Some("vector")
        && let Some(v) = TypeRef::named("vector")
    {
        return DataType::Ext(v);
    }
    data_type(oid.and_then(|s| s.parse().ok()).unwrap_or(25))
}

/// An ordering key as SQL (`ORDER BY`), when PostgreSQL orders as
/// nucleus does: a column of a shared type (text by its bytes), or a
/// pgvector distance to a constant.
fn deparse_order(o: &Order, cols: &[SourceColumn]) -> Option<String> {
    deparse_order_as(o, cols, &|i| quote_ident(&cols[i].name))
}

/// [`deparse_order`], column `i` written `name(i)`.
fn deparse_order_as(
    o: &Order,
    cols: &[SourceColumn],
    name: &dyn Fn(usize) -> String,
) -> Option<String> {
    let col = cols.get(o.column())?;
    let name = name(o.column());
    let mut s = match &o.key {
        OrderKey::Column(_) => {
            sql_type(col.ty)?;
            if col.ty == DataType::Text {
                format!("{name} COLLATE \"C\"")
            } else {
                name
            }
        }
        OrderKey::Distance { op, to, .. } => {
            if !is_vector(col.ty) || !["<->", "<=>", "<#>", "<+>"].contains(&op.as_str()) {
                return None;
            }
            if !matches!(to, Value::Ext(t, _) if t.name() == "vector") {
                return None;
            }
            format!("({name} {op} {}::vector)", quote_literal(&to.render()))
        }
    };
    s.push_str(if o.desc { " DESC" } else { " ASC" });
    s.push_str(if o.nulls_first {
        " NULLS FIRST"
    } else {
        " NULLS LAST"
    });
    Some(s)
}

/// Whether PostgreSQL's equality of `t` is nucleus's (groups, join keys):
/// a shared type but floating point (`NaN = NaN` there) and intervals
/// (`'1 day' = '24 hours'` there).
fn same_equality(t: DataType) -> bool {
    sql_type(t).is_some() && !matches!(t, DataType::Real | DataType::Float | DataType::Interval)
}

/// A value as SQL to write (`INSERT`, `UPDATE … SET`): a typed literal
/// where the type is one both read alike, else an untyped one the target
/// column's type reads (uuid, json, bytea, arrays, pgvector's `vector`).
fn write_literal(v: &Value, t: DataType) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        v => literal(v, t).unwrap_or_else(|| {
            quote_literal(&match v {
                Value::Text(s) => s.clone(),
                v => v.render(),
            })
        }),
    }
}

/// A remote transaction held for the local one (PLAN.md §M24.5 Y4): its
/// connection (`None` once ended), its cursors counted, whether it wrote.
struct Held {
    client: Mutex<Option<Client>>,
    cursors: AtomicU64,
    wrote: AtomicBool,
}

impl Held {
    /// Runs `f` on its connection.
    fn with<T>(&self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        let mut c = self.client.lock().unwrap_or_else(|e| e.into_inner());
        match c.as_mut() {
            Some(c) => f(c),
            None => Err(Error::internal("the remote transaction has ended")),
        }
    }
}

/// [`Held`] as the local transaction keeps it.
struct HeldRemote(Arc<Held>);

impl Remote for HeldRemote {
    fn handle(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        self.0.clone()
    }

    fn wrote(&self) -> bool {
        self.0.wrote.load(Relaxed)
    }

    fn commit(&mut self) -> Result<()> {
        let c = self
            .0
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(mut c) = c else {
            return Err(Error::internal("the remote transaction has ended"));
        };
        let r = c.commit();
        c.close();
        Ok(r?)
    }

    fn rollback(&mut self) {
        if let Some(mut c) = self
            .0
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = c.rollback();
            c.close();
        }
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        self.0.with(|c| Ok(c.savepoint(name)?))
    }

    fn rollback_to(&mut self, name: &str) -> Result<()> {
        self.0.with(|c| Ok(c.rollback_to_savepoint(name)?))
    }

    fn release(&mut self, name: &str) -> Result<()> {
        self.0.with(|c| Ok(c.release_savepoint(name)?))
    }
}

/// Where a read's rows come from: a transaction of its own, or a cursor
/// in the held one.
enum Reader {
    Own(Option<Box<Client>>),
    Held {
        held: Arc<Held>,
        cursor: String,
        done: bool,
    },
}

impl Reader {
    /// The answer to `sql` (a `FETCH`); `None` once finished.
    fn fetch(&mut self, sql: &str) -> Option<Result<Vec<crate::client::QueryResult>>> {
        match self {
            Reader::Own(c) => Some(c.as_mut()?.simple_query(sql).map_err(Into::into)),
            Reader::Held { held, done, .. } => {
                if *done {
                    return None;
                }
                Some(held.with(|c| Ok(c.simple_query(sql)?)))
            }
        }
    }

    /// The last rows read: its own transaction committed (the snapshot
    /// let go), or its cursor closed.
    fn finish(&mut self) {
        match self {
            Reader::Own(c) => {
                if let Some(mut c) = c.take() {
                    let _ = c.commit();
                    (*c).close();
                }
            }
            Reader::Held { held, cursor, done } => {
                if !*done {
                    *done = true;
                    let _ = held.with(|c| Ok(c.execute(&format!("CLOSE {cursor}"))?));
                }
            }
        }
    }

    /// A failure: no more reads (the held transaction ends with the local).
    fn fail(&mut self) {
        match self {
            Reader::Own(c) => *c = None,
            Reader::Held { done, .. } => *done = true,
        }
    }
}

/// The columns of a remote table, by its catalog.
fn remote_columns(client: &mut Client, table: &str) -> Result<Vec<SourceColumn>> {
    let r = client.query(
        "SELECT a.attname, a.atttypid::int8, a.attnotnull, pg_catalog.format_type(a.atttypid, NULL) \
         FROM pg_catalog.pg_attribute a \
         WHERE a.attrelid = $1::pg_catalog.regclass AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum",
        &[Some(table)],
    )?;
    Ok(r.rows
        .iter()
        .map(|row| SourceColumn {
            name: row[0].clone().unwrap_or_default(),
            ty: remote_type(row[1].as_deref(), row[3].as_deref()),
            nullable: row[2].as_deref() != Some("t"),
        })
        .collect())
}

impl Postgres {
    /// The local transaction's remote one on this connection (its server
    /// and user), begun `REPEATABLE READ` the first time; `None` where the
    /// read holds none.
    fn held(&self, cx: &Context, o: &Options) -> Result<Option<Arc<Held>>> {
        let id: Vec<&str> = [
            "host", "port", "dbname", "user", "tls", "sslmode", "tls_ca", "tls_pin", "secret",
        ]
        .iter()
        .map(|k| o.get(k).unwrap_or(""))
        .collect();
        let key = format!("postgres\u{0}{}", id.join("\u{0}"));
        let handle = cx.transaction(&key, &mut || {
            let mut c = connect(self, cx, o)?;
            c.begin(Isolation::RepeatableRead, false)?;
            Ok(Box::new(HeldRemote(Arc::new(Held {
                client: Mutex::new(Some(c)),
                cursors: AtomicU64::new(0),
                wrote: AtomicBool::new(false),
            }))))
        })?;
        Ok(handle.and_then(|h| h.downcast::<Held>().ok()))
    }
}

impl Postgres {
    /// Whether the local transaction holds a remote one with this server
    /// that wrote (none is begun to find out).
    fn wrote_there(&self, cx: &Context, o: &Options) -> bool {
        let id: Vec<&str> = [
            "host", "port", "dbname", "user", "tls", "sslmode", "tls_ca", "tls_pin", "secret",
        ]
        .iter()
        .map(|k| o.get(k).unwrap_or(""))
        .collect();
        let key = format!("postgres\u{0}{}", id.join("\u{0}"));
        let mut none = || -> Result<Box<dyn Remote>> { Err(Error::internal("none held")) };
        matches!(
            cx.transaction(&key, &mut none),
            Ok(Some(h)) if h.downcast_ref::<Held>().is_some_and(|h| h.wrote.load(Relaxed))
        )
    }

    /// A read of a live copy (§M24.5 Y10): its rows, fresh within its
    /// freshness, the conditions tested here, the columns not asked
    /// NULL, a sample's rows each with its chance.
    fn live_scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
        live: &crate::live::Live,
    ) -> Result<Rows> {
        let (schema, name) = table_parts(o)?;
        let id = live_id(o, live)?;
        let mut connect = || connect(self, cx, o);
        let all = crate::live::rows(&id, live, &schema, &name, cols, &mut connect)?;
        let mut out = Vec::new();
        for (n, mut row) in all.into_iter().enumerate() {
            if !req.conjuncts.iter().all(|c| matches(c, &row)) {
                continue;
            }
            if let Some(p) = req.sample {
                // A fixed spread of the positions (a sample, not a secret).
                let h = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11;
                if (h as f64) / ((1u64 << 53) as f64) >= p {
                    continue;
                }
            }
            for (i, v) in row.iter_mut().enumerate() {
                if !req.reads(i) {
                    *v = Value::Null;
                }
            }
            out.push(row);
            if req.order.is_empty() && req.limit.is_some_and(|l| out.len() as u64 >= l) {
                break;
            }
        }
        Ok(Box::new(out.into_iter().map(Ok)))
    }
}

impl Connector for Postgres {
    fn name(&self) -> &str {
        "postgres"
    }

    fn sorts(&self, o: &Options, cols: &[SourceColumn], order: &[Order]) -> bool {
        // A live copy's rows are sorted here.
        if o.get("live_slot").is_some() {
            return false;
        }
        order.iter().all(|o| deparse_order(o, cols).is_some())
    }

    fn check(&self, o: &Options) -> Result<()> {
        port(o)?;
        if sslmode(o)? == SslMode::VerifyFull {
            self.tls_for(SslMode::VerifyFull, o)?;
        } else if o.get("tls_ca").is_some() || o.get("tls_pin").is_some() {
            return Err(Error::invalid_parameter(
                "tls_ca and tls_pin check the certificate: with sslmode 'verify-full' alone",
            ));
        }
        o.number("fetch_size", 1..=1_000_000)?;
        o.number("connect_timeout", 1..=3600)?;
        crate::live::Live::of(o)?;
        Ok(())
    }

    fn secured(&self, o: &Options) -> Option<&'static str> {
        Some(match sslmode(o) {
            Err(_) => "refused",
            Ok(SslMode::Prefer) if here(o) && o.get("sslmode").is_none() => "local",
            Ok(SslMode::VerifyFull) if o.get("tls_pin").is_some() => "pinned",
            Ok(SslMode::VerifyFull) => "verified",
            Ok(SslMode::Require) => "unverified",
            Ok(SslMode::Prefer) => "if offered",
            Ok(SslMode::Disable) => "none",
        })
    }

    fn server_options(&self) -> &[&str] {
        &["host", "port", "tls", "sslmode", "tls_ca", "tls_pin"]
    }

    fn check_server(&self, o: &Options, admin: bool) -> Result<()> {
        let m = sslmode(o)?;
        if !admin && m != SslMode::VerifyFull && !here(o) {
            let (said, full) = match (o.get("tls"), o.get("sslmode")) {
                (Some(t), _) => (format!("tls '{t}'"), "verify"),
                (_, m) => (
                    format!("sslmode '{}'", m.unwrap_or_default()),
                    "verify-full",
                ),
            };
            return Err(Error::insufficient_privilege(format!(
                "{said} to another machine: only an administrator may ask for less than {full}"
            ))
            .with_hint(
                "For a certificate of your own authority or making: tls_ca '<its PEM>' or \
                 tls_pin '<its SHA-256>'.",
            ));
        }
        Ok(())
    }

    fn attempt(&self, cx: &Context, o: &Options) -> Result<Option<Attempt>> {
        let progress = Arc::new(Progress::default());
        let started = std::time::Instant::now();
        let mut out = Attempt::default();
        match connect_noting(self, cx, o, Some(progress.clone())) {
            Ok(c) => {
                out.took = started.elapsed();
                out.release = c.server_version().map(|v| format!("PostgreSQL {v}"));
                out.tls = Some(c.encrypted());
                c.close();
            }
            Err(e) => {
                out.took = started.elapsed();
                let at = match progress.step() {
                    // (What this server refuses, it refuses before it connects.)
                    Step::Name if matches!(e.code, "42501" | "22023" | "0A000") => "refused",
                    Step::Name => "name",
                    Step::Network => "network",
                    Step::Tls => "tls",
                    Step::Protocol => "protocol",
                    Step::Login => "login",
                };
                out.failed = Some((at, e));
            }
        }
        Ok(Some(out))
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        url(o).map(Location::Url).into_iter().collect()
    }

    /// Counts of anything; sums of whole numbers and `numeric` (exact
    /// in both — not of floating point, whose sums depend on the order
    /// added and which nucleus sums exactly); minimums and maximums of
    /// numbers but floating point, dates, times and text (by bytes,
    /// `COLLATE "C"`); grouped by columns of a shared type but floating
    /// point (equality under deterministic collations is the same).
    fn aggregates(&self, o: &Options, cols: &[SourceColumn], a: &Aggregation) -> bool {
        if o.get("live_slot").is_some() {
            return false;
        }
        use DataType as T;
        a.group
            .iter()
            .all(|&g| cols.get(g).is_some_and(|c| same_equality(c.ty)))
            && a.aggs.iter().all(|c| {
                let col = c.column.and_then(|i| cols.get(i));
                match (c.func, col) {
                    (AggFunc::Count, _) => c.column.is_none() || col.is_some(),
                    (AggFunc::Sum, Some(col)) => {
                        matches!(col.ty, T::SmallInt | T::Integer | T::BigInt | T::Numeric)
                    }
                    (AggFunc::Min | AggFunc::Max, Some(col)) => matches!(
                        col.ty,
                        T::SmallInt
                            | T::Integer
                            | T::BigInt
                            | T::Numeric
                            | T::Text
                            | T::Date
                            | T::Time
                            | T::Timestamp
                            | T::TimestampTz
                    ),
                    _ => false,
                }
            })
    }

    /// The remote catalog's row count (`pg_class.reltuples`, as
    /// PostgreSQL's own `ANALYZE` or `VACUUM` left it): `size` of them at
    /// random by `TABLESAMPLE BERNOULLI` — none when the table is small or
    /// was never counted (`-1`; every row is read then).
    fn sampling(&self, cx: &Context, o: &Options, size: usize) -> Result<Option<f64>> {
        let table = remote_table(o)?;
        let mut client = connect(self, cx, o)?;
        let r = client.query(
            "SELECT c.reltuples::float8 FROM pg_catalog.pg_class c WHERE c.oid = $1::pg_catalog.regclass",
            &[Some(table.as_str())],
        )?;
        client.close();
        let rows: f64 = r
            .rows
            .first()
            .and_then(|r| r[0].as_deref())
            .and_then(|s| s.parse().ok())
            .unwrap_or(-1.0);
        Ok((rows > 2.0 * size as f64).then(|| size as f64 / rows))
    }

    fn writes(&self) -> bool {
        true
    }

    fn modify(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
    ) -> Result<u64> {
        let (n, _) = self.modify_more(cx, o, cols, change, &More::default())?;
        Ok(n)
    }

    /// `INSERT` (500 rows a statement), `UPDATE … SET column = value` (or
    /// what is computed from the row) and `DELETE`, their conditions as a
    /// read's, their `RETURNING` PostgreSQL's; in the local transaction's
    /// remote one, else in one of its own committed at once.
    fn modify_more(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
        more: &More,
    ) -> Result<(u64, Vec<Row>)> {
        // A live copy's next read takes the changes, its freshness aside —
        // committed with their WAL written (logical decoding reads that
        // far), whatever the server's synchronous_commit.
        let live = crate::live::Live::of(o)?;
        if let Some(live) = &live {
            crate::live::touched(&live_id(o, live)?);
        }
        let table = remote_table(o)?;
        let conds = |cs: &[Conjunct]| -> Result<String> {
            if cs.is_empty() {
                return Ok(String::new());
            }
            let parts = cs
                .iter()
                .map(|c| {
                    deparse(c, cols).ok_or_else(|| {
                        Error::internal(format!("a condition sent that cannot be written: {c:?}"))
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(format!(" WHERE {}", parts.join(" AND ")))
        };
        let statements: Vec<String> = match change {
            Change::Insert { columns, rows } if columns.is_empty() => rows
                .iter()
                .map(|_| format!("INSERT INTO {table} DEFAULT VALUES"))
                .collect(),
            Change::Insert { columns, rows } => {
                let names: Vec<String> = columns
                    .iter()
                    .map(|&c| quote_ident(&cols[c].name))
                    .collect();
                rows.chunks(500)
                    .map(|chunk| {
                        let values: Vec<String> = chunk
                            .iter()
                            .map(|r| {
                                let vs: Vec<String> = r
                                    .iter()
                                    .zip(columns)
                                    .map(|(v, &c)| write_literal(v, cols[c].ty))
                                    .collect();
                                format!("({})", vs.join(", "))
                            })
                            .collect();
                        format!(
                            "INSERT INTO {table} ({}) VALUES {}",
                            names.join(", "),
                            values.join(", ")
                        )
                    })
                    .collect()
            }
            Change::Update { set, conjuncts } => {
                let name = |c: usize| quote_ident(&cols[c].name);
                let sets: Vec<String> = set
                    .iter()
                    .map(|(c, v)| format!("{} = {}", name(*c), write_literal(v, cols[*c].ty)))
                    .chain(more.computed.iter().map(|x| {
                        let (to, from) = (name(x.target), name(x.column));
                        match &x.then {
                            None => format!("{to} = {from}"),
                            Some((op, v)) => format!(
                                "{to} = {from} {} {}",
                                op.sql(),
                                write_literal(v, cols[x.target].ty)
                            ),
                        }
                    }))
                    .collect();
                if sets.is_empty() {
                    return Ok((0, Vec::new()));
                }
                vec![format!(
                    "UPDATE {table} SET {}{}",
                    sets.join(", "),
                    conds(conjuncts)?
                )]
            }
            Change::Delete { conjuncts } => {
                vec![format!("DELETE FROM {table}{}", conds(conjuncts)?)]
            }
        };
        let back = more.returning.as_deref().map(|asked| {
            let names: Vec<String> = asked.iter().map(|&c| quote_ident(&cols[c].name)).collect();
            match names.is_empty() {
                // (Rows of nothing asked for are rows still.)
                true => " RETURNING NULL".to_string(),
                false => format!(" RETURNING {}", names.join(", ")),
            }
        });
        let statements: Vec<String> = live
            .iter()
            .map(|_| "SET LOCAL synchronous_commit = on".to_string())
            .chain((statements.into_iter()).map(|s| s + back.as_deref().unwrap_or_default()))
            .collect();
        let run = |c: &mut Client, s: &str, back: &mut Vec<Row>| -> Result<u64> {
            let Some(asked) = &more.returning else {
                return Ok(c.execute(s)?);
            };
            let Some(r) = c.simple_query(s)?.pop() else {
                return Ok(0);
            };
            let n = r.rows_affected().unwrap_or(0);
            for row in r.rows {
                let values = crate::convert::row_values(&r.columns, row)?;
                let mut out = vec![Value::Null; cols.len()];
                for (&c, v) in asked.iter().zip(values) {
                    out[c] = v;
                }
                back.push(out);
            }
            Ok(n)
        };
        let mut rows = Vec::new();
        match self.held(cx, o)? {
            Some(held) => {
                held.wrote.store(true, Relaxed);
                held.with(|c| {
                    let mut n = 0;
                    for s in &statements {
                        n += run(c, s, &mut rows)?;
                    }
                    Ok((n, std::mem::take(&mut rows)))
                })
            }
            None => {
                let mut c = connect(self, cx, o)?;
                c.begin(Isolation::RepeatableRead, false)?;
                let mut n = 0;
                for s in &statements {
                    match run(&mut c, s, &mut rows) {
                        Ok(k) => n += k,
                        Err(e) => {
                            let _ = c.rollback();
                            c.close();
                            return Err(e);
                        }
                    }
                }
                let r = c.commit();
                c.close();
                r?;
                Ok((n, rows))
            }
        }
    }

    /// Inner and left joins on equal columns of a type whose equality is
    /// nucleus's, the right rows' conditions as sent alone.
    fn joins(&self, o: &Options, cols: &[SourceColumn], j: &Join) -> bool {
        if o.get("live_slot").is_some() || j.right.get("live_slot").is_some() {
            return false;
        }
        remote_table(&j.right).is_ok()
            && j.keys.iter().all(|&(l, r)| {
                l < j.left_width
                    && cols
                        .get(l)
                        .zip(cols.get(r))
                        .is_some_and(|(a, b)| a.ty == b.ty && same_equality(a.ty))
            })
            && j.right_conjuncts.iter().all(|c| deparse(c, cols).is_some())
    }

    /// A live copy's rows, once read.
    fn estimate(&self, o: &Options) -> Option<f64> {
        let live = crate::live::Live::of(o).ok()??;
        crate::live::rows_held(&live_id(o, &live).ok()?).map(|n| n as f64)
    }

    fn bid(&self, o: &Options, cols: &[SourceColumn], c: &Conjunct) -> Support {
        // A live copy tests every condition on its rows here.
        if o.get("live_slot").is_some() {
            return Support::Exact;
        }
        if deparse(c, cols).is_some() {
            Support::Exact
        } else {
            Support::No
        }
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let table = remote_table(o)?;
        let mut client = connect(self, cx, o)?;
        let cols = remote_columns(&mut client, &table)?;
        client.close();
        Ok(cols)
    }

    fn tables(&self, cx: &Context, o: &Options, schema: &str) -> Result<Vec<RemoteTable>> {
        let mut client = connect(self, cx, o)?;
        let r = client.query(
            "SELECT c.relname, a.attname, a.atttypid::int8, a.attnotnull, \
                    pg_catalog.format_type(a.atttypid, NULL) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
             WHERE n.nspname = $1 AND c.relkind IN ('r', 'v', 'm', 'f', 'p') \
               AND a.attnum > 0 AND NOT a.attisdropped AND NOT c.relispartition \
             ORDER BY c.relname, a.attnum",
            &[Some(schema)],
        )?;
        let there = !r.rows.is_empty()
            || !client
                .query(
                    "SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1",
                    &[Some(schema)],
                )?
                .rows
                .is_empty();
        client.close();
        if !there {
            return Err(Error::invalid_schema(format!(
                "schema \"{schema}\" does not exist on the remote server"
            )));
        }
        let mut out: Vec<RemoteTable> = Vec::new();
        for row in &r.rows {
            let rel = row[0].clone().unwrap_or_default();
            if out.last().is_none_or(|t| t.name != rel) {
                out.push(RemoteTable {
                    name: rel.clone(),
                    columns: Vec::new(),
                    options: vec![
                        ("schema_name".into(), schema.to_string()),
                        ("table_name".into(), rel.clone()),
                    ],
                });
            }
            out.last_mut().expect("pushed").columns.push(SourceColumn {
                name: row[1].clone().unwrap_or_default(),
                ty: remote_type(row[2].as_deref(), row[4].as_deref()),
                nullable: row[3].as_deref() != Some("t"),
            });
        }
        Ok(out)
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        if let Some(live) = crate::live::Live::of(o)?
            && req.aggregate.is_none()
            && req.join.is_none()
            // A transaction that wrote there reads there (its own writes
            // seen).
            && !self.wrote_there(cx, o)
        {
            return self.live_scan(cx, o, cols, req, &live);
        }
        let table = remote_table(o)?;
        let fetch = o.number("fetch_size", 1..=1_000_000)?.unwrap_or(10_000);
        // A column's name: a join's qualified by its table (`l`, `r`).
        let left_width = req.join.as_ref().map(|j| j.left_width);
        let q = |i: usize| -> String {
            match left_width {
                Some(w) => format!(
                    "{}.{}",
                    if i < w { "l" } else { "r" },
                    quote_ident(&cols[i].name)
                ),
                None => quote_ident(&cols[i].name),
            }
        };
        let from = match &req.join {
            // `ANALYZE`'s sample: each row with the chance asked.
            None if let Some(p) = req.sample => {
                format!(
                    "{table} TABLESAMPLE BERNOULLI ({})",
                    (p * 100.0).clamp(0.0, 100.0)
                )
            }
            None => table,
            Some(j) => {
                let mut on: Vec<String> = j
                    .keys
                    .iter()
                    .map(|&(l, r)| format!("{} = {}", q(l), q(r)))
                    .collect();
                for c in &j.right_conjuncts {
                    on.push(deparse_as(c, cols, &q).ok_or_else(|| {
                        Error::internal(format!("a join condition that cannot be written: {c:?}"))
                    })?);
                }
                format!(
                    "{table} AS l {} JOIN {} AS r ON {}",
                    match j.kind {
                        JoinKind::Inner => "INNER",
                        JoinKind::Left => "LEFT",
                    },
                    remote_table(&j.right)?,
                    on.join(" AND ")
                )
            }
        };
        // The columns read (the others NULL here, not sent for) — or the
        // groups' and the aggregates' (§M24.5 Y4).
        let (read, list, group_by) = match &req.aggregate {
            Some(a) => {
                let mut items: Vec<String> = a.group.iter().map(|&g| q(g)).collect();
                let group_by = items.join(", ");
                for c in &a.aggs {
                    items.push(match c.column {
                        None => "count(*)".to_string(),
                        Some(i) => {
                            let name = q(i);
                            let collated = matches!(c.func, AggFunc::Min | AggFunc::Max)
                                && cols[i].ty == DataType::Text;
                            if collated {
                                format!("{}({name} COLLATE \"C\")", c.func.sql())
                            } else {
                                format!("{}({name})", c.func.sql())
                            }
                        }
                    });
                }
                let read: Vec<usize> = (0..items.len()).collect();
                (read, items.join(", "), Some(group_by))
            }
            None => {
                let read: Vec<usize> = (0..cols.len()).filter(|&i| req.reads(i)).collect();
                let list = if read.is_empty() {
                    "NULL".to_string()
                } else {
                    read.iter().map(|&i| q(i)).collect::<Vec<_>>().join(", ")
                };
                (read, list, None)
            }
        };
        let mut sql = format!("SELECT {list} FROM {from}");
        let conds: Vec<String> = req
            .conjuncts
            .iter()
            .map(|c| {
                deparse_as(c, cols, &q).ok_or_else(|| {
                    Error::internal(format!("a condition sent that cannot be written: {c:?}"))
                })
            })
            .collect::<Result<_>>()?;
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        if let Some(g) = group_by.filter(|g| !g.is_empty()) {
            sql.push_str(" GROUP BY ");
            sql.push_str(&g);
        }
        if !req.order.is_empty() {
            let keys: Vec<String> = req
                .order
                .iter()
                .map(|o| {
                    deparse_order_as(o, cols, &q).ok_or_else(|| {
                        Error::internal(format!("an order sent that cannot be written: {o:?}"))
                    })
                })
                .collect::<Result<_>>()?;
            sql.push_str(" ORDER BY ");
            sql.push_str(&keys.join(", "));
        }
        if let Some(l) = req.limit {
            sql.push_str(&format!(" LIMIT {l}"));
        }
        // In the local transaction's remote one when it holds one (one
        // snapshot for its reads, its own writes seen), else its own.
        let (mut reader, cursor) = match self.held(cx, o)? {
            Some(held) => {
                let cursor = format!("nucleus_read_{}", held.cursors.fetch_add(1, Relaxed));
                held.with(|c| {
                    Ok(c.execute(&format!("DECLARE {cursor} NO SCROLL CURSOR FOR {sql}"))?)
                })?;
                (
                    Reader::Held {
                        held,
                        cursor: cursor.clone(),
                        done: false,
                    },
                    cursor,
                )
            }
            None => {
                let mut client = connect(self, cx, o)?;
                client.begin(Isolation::RepeatableRead, true)?;
                client.execute(&format!("DECLARE nucleus_read NO SCROLL CURSOR FOR {sql}"))?;
                (
                    Reader::Own(Some(Box::new(client))),
                    "nucleus_read".to_string(),
                )
            }
        };
        let width = match &req.aggregate {
            Some(a) => a.group.len() + a.aggs.len(),
            None => cols.len(),
        };
        let mut converter: Option<RowConverter> = None;
        let mut batch: std::vec::IntoIter<Vec<Value>> = Vec::new().into_iter();
        let fetch_sql = format!("FETCH FORWARD {fetch} FROM {cursor}");
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if let Some(vals) = batch.next() {
                    let mut row = vec![Value::Null; width];
                    for (&i, v) in read.iter().zip(vals) {
                        row[i] = v;
                    }
                    return Some(Ok(row));
                }
                let got = match reader.fetch(&fetch_sql)? {
                    Ok(mut r) => r.pop(),
                    Err(e) => {
                        reader.fail();
                        return Some(Err(e));
                    }
                };
                let Some(r) = got.filter(|r| !r.rows.is_empty()) else {
                    reader.finish();
                    return None;
                };
                let conv = converter.get_or_insert_with(|| RowConverter::new(&r.columns));
                let mut rows = Vec::with_capacity(r.rows.len());
                for row in r.rows {
                    match conv.convert(row) {
                        Ok(v) => rows.push(v),
                        Err(e) => {
                            reader.fail();
                            return Some(Err(e));
                        }
                    }
                }
                batch = rows.into_iter();
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: DataType) -> SourceColumn {
        SourceColumn {
            name: name.into(),
            ty,
            nullable: true,
        }
    }

    /// Encrypted and checked unless an administrator says less; what is not
    /// known to be this machine is another.
    #[test]
    fn how_a_link_is_secured() {
        let p = Postgres::new(None, None);
        let o = |o: &[(&str, &str)]| {
            Options(
                o.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        let pin = "ab".repeat(32);
        for (opts, how, others) in [
            (vec![("host", "db.internal")], "verified", true),
            (vec![("host", "127.0.0.1.example")], "verified", true),
            (
                vec![("host", "db"), ("tls_pin", pin.as_str())],
                "pinned",
                true,
            ),
            (
                vec![("host", "db"), ("sslmode", "require")],
                "unverified",
                false,
            ),
            (
                vec![("host", "db"), ("sslmode", "prefer")],
                "if offered",
                false,
            ),
            (vec![("host", "db"), ("sslmode", "disable")], "none", false),
            (vec![("host", "db"), ("tls", "verify")], "verified", true),
            (
                vec![("host", "db"), ("tls", "unverified")],
                "unverified",
                false,
            ),
            (vec![("host", "db"), ("tls", "off")], "none", false),
            (vec![("host", "127.0.0.1")], "local", true),
            (vec![("host", "[::1]")], "local", true),
            (vec![("host", "/var/run/postgresql")], "local", true),
            (
                vec![("host", "localhost"), ("sslmode", "disable")],
                "none",
                true,
            ),
        ] {
            let o = o(&opts);
            p.check(&o).unwrap();
            assert_eq!(p.secured(&o), Some(how), "{opts:?}");
            p.check_server(&o, true).unwrap();
            let r = p.check_server(&o, false);
            assert_eq!(r.is_ok(), others, "{opts:?}");
            if let Err(e) = r {
                assert_eq!(e.code, "42501");
            }
        }
        for wrong in [
            [("sslmode", "require"), ("tls_pin", &pin)],
            [("tls", "off"), ("tls_pin", &pin)],
            [("tls", "off"), ("sslmode", "disable")],
            [("tls", "no"), ("host", "db")],
        ] {
            assert_eq!(p.check(&o(&wrong)).unwrap_err().code, "22023", "{wrong:?}");
        }
    }

    #[test]
    fn conjuncts_are_written_as_postgresql_decides_them() {
        let cols = [
            col("id", DataType::BigInt),
            col("Name", DataType::Text),
            col("d", DataType::Date),
            col("raw", DataType::Bytea),
        ];
        let c = |c: Conjunct| deparse(&c, &cols);
        assert_eq!(
            c(Conjunct::Compare {
                column: 0,
                op: Op::Eq,
                value: Value::Int(7)
            })
            .unwrap(),
            "\"id\" = '7'::int8"
        );
        assert_eq!(
            c(Conjunct::Compare {
                column: 1,
                op: Op::Lt,
                value: Value::Text("O'Neil".into())
            })
            .unwrap(),
            "\"Name\" COLLATE \"C\" < 'O''Neil'::text"
        );
        assert_eq!(
            c(Conjunct::In {
                column: 0,
                values: vec![Value::Int(1), Value::Int(2)]
            })
            .unwrap(),
            "\"id\" IN ('1'::int8, '2'::int8)"
        );
        assert_eq!(
            c(Conjunct::IsNull {
                column: 2,
                negated: true
            })
            .unwrap(),
            "\"d\" IS NOT NULL"
        );
        assert_eq!(
            c(Conjunct::Like {
                column: 1,
                pattern: "a%".into(),
                case_insensitive: true
            })
            .unwrap(),
            "\"Name\" COLLATE \"C\" ILIKE 'a%'"
        );
        // A type not shared: checked here.
        assert_eq!(
            c(Conjunct::IsNull {
                column: 3,
                negated: false
            }),
            None
        );
    }

    #[test]
    fn remote_names_are_quoted() {
        let o = Options(vec![
            ("schema_name".into(), "Sales".into()),
            ("table_name".into(), "order\"s".into()),
        ]);
        assert_eq!(remote_table(&o).unwrap(), "\"Sales\".\"order\"\"s\"");
        let o = Options(vec![("table".into(), "public.items".into())]);
        assert_eq!(remote_table(&o).unwrap(), "\"public\".\"items\"");
        assert!(remote_table(&Options(vec![])).is_err());
    }
}
