// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `nucleus` connector (PLAN.md §M24 X7): a table of another nucleus
//! server as a foreign table, read over the nucleus protocol
//! ([`nucleus_client`]).
//!
//! ```sql
//! CREATE SERVER hq FOREIGN DATA WRAPPER nucleus
//!     OPTIONS (host 'hq.internal', port '20035', dbname 'sales');
//! CREATE USER MAPPING FOR reporting SERVER hq OPTIONS (user 'reader', secret 'hq_pw');
//! CREATE FOREIGN TABLE orders SERVER hq OPTIONS (table_name 'orders');
//! IMPORT FOREIGN SCHEMA public FROM SERVER hq INTO public;
//! ```
//!
//! Options (a server's, a mapping's and a table's together; any other is
//! refused, `22023`): `host`, `port` (20035), `dbname` (`nucleus`), `tls`
//! (`on`, the default, or `off`: to this machine's loopback alone),
//! `tls_ca` (the authorities' certificates, PEM) or `tls_pin` (the
//! server's certificate by its SHA-256, `openssl x509 -fingerprint
//! -sha256`; else Mozilla's authorities), `connect_timeout` (seconds, 10),
//! `fetch_size` (rows a batch, 10000); `user` and `secret` (its
//! password); `schema_name` and `table_name` (or `table 'name'`).
//!
//! **Everything sent.**  The remote engine is nucleus, so it decides every
//! conjunct as this one does: each is bid exact and sent — as SQL over
//! the remote columns with the constants as bound parameters (`$1`, `$2`,
//! … in their binary form; nothing is written as a literal) — and so is
//! a `LIMIT`.  A column whose remote type is not the foreign table's is
//! cast to it there first (`CAST(c AS bigint) = $1`: compared as here,
//! where the core casts its values); an enum is compared by its label.
//! Only an enum's ranges and patterns (its order is its own database's),
//! a `record`'s comparisons and an `IN` list of more than
//! [`MAX_IN`] values stay here.
//!
//! **One snapshot a read.**  Each read is one remote transaction,
//! `REPEATABLE READ READ ONLY` (nucleus's snapshot isolation); its rows
//! come in columnar batches of `fetch_size` ([`Client::batches`]), the
//! server waiting for each to be read.  A thread of the read's own holds
//! the connection and reads the next batch while this one is used; it
//! ends when the read ends or is dropped.  Every wait is bounded by the
//! statement's time left (`statement_timeout`; 300 s without one).
//!
//! **What may be reached.**  The server's address is a URL to the
//! database's lists (`nucleus://host:port/dbname`, `external_urls`), and a
//! role other than an administrator reaches a private, loopback or
//! link-local address only when that URL is listed.

use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use nucleus_client::{
    Batch, Check, Client, Config, Found, MakeTls, Progress, Step, Type, Value as Remote,
};
use nucleus_sql::ext::foreign::{
    Attempt, Conjunct, Connector, Context, Location, Options, Order, OrderKey, RemoteTable,
    Request, Rows, SourceColumn, Support,
};
use nucleus_sql::ext::schemas;
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use crate::convert::{data_type, from_remote, quote_ident, to_remote, type_named, type_sql};
use crate::remote;

/// The options a `nucleus` server, mapping and table take.
pub const OPTIONS: &[&str] = &[
    "host",
    "port",
    "dbname",
    "tls",
    "tls_ca",
    "tls_pin",
    "connect_timeout",
    "fetch_size",
    "user",
    "secret",
    "schema_name",
    "table_name",
    "table",
];

/// The most values an `IN` list sent may have (each is a parameter; the
/// protocol carries at most 65535 a statement).
pub const MAX_IN: usize = 10_000;

/// The `nucleus` connector.  What it reads and writes goes over TLS 1.3,
/// the server's certificate checked and the login bound to the session
/// ([`Config::strict`]; PLAN.md §M30 A13), or stays on this machine.
pub struct Nucleus {
    tls: Option<Box<MakeTls>>,
}

impl Nucleus {
    /// One whose TLS `tls` makes (`nucleus_tls::ClientTls`; `None`: only
    /// this machine's servers are reached).
    pub fn new(tls: Option<Box<MakeTls>>) -> Nucleus {
        Nucleus { tls }
    }
}

/// The certificate's check, or `None` with `tls 'off'`: this machine alone.
fn check(o: &Options) -> Result<Option<Check>> {
    let off = match o.get("tls").map(str::to_ascii_lowercase).as_deref() {
        None | Some("on" | "true" | "verify-full") => false,
        Some("off" | "false" | "disable") => true,
        Some(m @ ("no-verify" | "require")) => {
            return Err(Error::invalid_parameter(format!(
                "option tls '{m}' is no more: it encrypts without knowing for whom"
            ))
            .with_hint(
                "For a certificate the server signed itself: OPTIONS (tls_pin '<its SHA-256>'), \
                 as openssl x509 -noout -fingerprint -sha256 prints it.",
            ));
        }
        Some(m) => {
            return Err(Error::invalid_parameter(format!(
                "option tls must be on or off, not {m}"
            )));
        }
    };
    let (ca, pin) = (o.get("tls_ca"), o.get("tls_pin"));
    if off {
        if ca.is_some() || pin.is_some() {
            return Err(Error::invalid_parameter(
                "tls_ca and tls_pin say how TLS is checked: not with tls 'off'",
            ));
        }
        // (A name is looked at again as it is resolved: Config::strict.)
        if let Some(h) = o.get("host")
            && !nucleus_client::is_loopback(h)
        {
            return Err(Error::invalid_parameter(format!(
                "tls 'off' is for this machine's loopback, not {h}: what goes between two \
                 servers is encrypted"
            )));
        }
        return Ok(None);
    }
    Check::of(ca, pin)
        .map(Some)
        .map_err(Error::invalid_parameter)
}

fn port(o: &Options) -> Result<u16> {
    Ok(o.number("port", 1..=65535)?
        .map_or(nucleus_client::DEFAULT_PORT, |p| p as u16))
}

fn dbname(o: &Options) -> &str {
    o.get("dbname").unwrap_or("nucleus")
}

fn url(o: &Options) -> Option<String> {
    let host = o.get("host")?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Some(format!(
        "nucleus://{host}:{}/{}",
        port(o).unwrap_or(nucleus_client::DEFAULT_PORT),
        dbname(o)
    ))
}

/// The remote table's name and its schema, if one is given:
/// `schema_name` and `table_name`, or `table` (`name` or `schema.name`).
fn table_parts(o: &Options) -> Result<(Option<&str>, &str)> {
    if let Some(t) = o.get("table_name") {
        return Ok((o.get("schema_name"), t));
    }
    let t = o.get("table").ok_or_else(|| {
        Error::invalid_parameter(
            "a nucleus foreign table needs OPTIONS (table_name '…' [, schema_name '…'])",
        )
    })?;
    Ok(match t.split_once('.') {
        Some((s, n)) => (Some(s), n),
        None => (None, t),
    })
}

/// Whether the remote server's catalog names schemas (0.5.0 on).
fn has_schemas(c: &mut Client) -> Result<bool> {
    let rows = c.rows(schemas::PROBE, &[]).map_err(remote)?;
    Ok(!matches!(
        rows.first().and_then(|r| r.first()),
        Some(Remote::Int(0)) | None
    ))
}

/// The remote table, quoted.
fn remote_table(o: &Options) -> Result<String> {
    Ok(match table_parts(o)? {
        (Some(s), t) => format!("{}.{}", quote_ident(s), quote_ident(t)),
        (None, t) => quote_ident(t),
    })
}

/// How long a remote wait may last: the statement's time left, else 300 s.
fn wait_bound(cx: &Context) -> Duration {
    cx.time_left()
        .unwrap_or(Duration::from_secs(300))
        .clamp(Duration::from_millis(100), Duration::from_secs(3600))
}

/// The word for where a connection failed.
pub fn failed_at(step: Step, e: &Error) -> &'static str {
    match step {
        // (What this server refuses, it refuses before it connects.)
        Step::Name | Step::Network if matches!(e.code, "42501" | "22023" | "0A000" | "08001") => {
            "refused"
        }
        Step::Name => "name",
        Step::Network => "network",
        Step::Tls => "tls",
        Step::Protocol => "protocol",
        Step::Login => "login",
    }
}

/// A connection for this read.
fn connect(n: &Nucleus, cx: &Context, o: &Options) -> Result<Client> {
    connect_noting(n, cx, o, None)
}

/// [`connect`], its steps told to `progress`; one only tried then waits no
/// longer for an answer than for the connection.
fn connect_noting(
    n: &Nucleus,
    cx: &Context,
    o: &Options,
    progress: Option<Arc<Progress>>,
) -> Result<Client> {
    let host = o
        .get("host")
        .ok_or_else(|| Error::invalid_parameter("option host is required"))?
        .to_string();
    let port = port(o)?;
    let u = url(o).unwrap_or_default();
    let mut addresses: Vec<std::net::SocketAddr> = Vec::new();
    if !cx.policy().private_addresses(&u) {
        // The client connects to these, not to what a second look says.
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        addresses = (bare, port)
            .to_socket_addrs()
            .map_err(|e| Error {
                code: "08006",
                message: format!("{host}: {e}"),
                hint: None,
                more: None,
            })?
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
    let tls = match check(o)? {
        None => None,
        Some(c) => {
            let make = n.tls.as_ref().ok_or_else(|| {
                Error::feature("TLS to another nucleus needs the tls module (nucleus-tls)")
            })?;
            Some(make(&c).map_err(|e| Error::invalid_parameter(format!("option tls_ca: {e}")))?)
        }
    };
    let wait = wait_bound(cx);
    let connect_timeout =
        Duration::from_secs(o.number("connect_timeout", 1..=3600)?.unwrap_or(10)).min(wait);
    let config = Config {
        host: host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string(),
        port,
        user: o.get("user").unwrap_or("nucleus").to_string(),
        database: dbname(o).to_string(),
        password: cx.secret().map(|s| s.expose().to_string()),
        client_name: "nucleus foreign data wrapper".into(),
        connect_timeout,
        tls,
        read_timeout: Some(if progress.is_some() {
            connect_timeout
        } else {
            wait
        }),
        progress,
        strict: true,
        addresses,
        ..Config::default()
    };
    Client::connect(config).map_err(remote)
}

/// The column a conjunct tests, as written in the remote statement: as
/// it is when its remote type is the foreign table's (`remote`), else cast
/// to that.
fn subject(col: &SourceColumn, remote: Option<DataType>) -> String {
    let name = quote_ident(&col.name);
    match col.ty {
        // An enum by its label (the remote column an enum of the same
        // labels, or text).
        DataType::Enum(_) | DataType::Composite(_) => format!("CAST({name} AS text)"),
        t if t.in_catalog() => format!("CAST({name} AS text[])"),
        t if remote.is_some_and(|r| same(r, t)) => name,
        // char(n) without its trailing blanks, as it compares here.
        DataType::Char => format!("rtrim(CAST({name} AS text), ' ')"),
        t => format!("CAST({name} AS {})", type_sql(t)),
    }
}

/// Whether values of remote type `r` compare as the foreign table's `t`
/// do: the same type, or integers of any width (compared as 64-bit).
fn same(r: DataType, t: DataType) -> bool {
    let int = |t| matches!(t, DataType::SmallInt | DataType::Integer | DataType::BigInt);
    r == t || (int(r) && int(t))
}

/// Whether a conjunct is sent (see the module's documentation).
fn sendable(cols: &[SourceColumn], c: &Conjunct) -> bool {
    let Some(col) = cols.get(c.column()) else {
        return false;
    };
    let values_cross = |vs: &[Value]| vs.iter().all(|v| to_remote(v).is_ok());
    match (col.ty, c) {
        // (A composite value of `NULL`s alone is `NULL` too.)
        (DataType::Composite(_) | DataType::Record, _) => false,
        (_, Conjunct::IsNull { .. }) => true,
        (t, Conjunct::Compare { op, value, .. }) if t.in_catalog() => {
            matches!(
                op,
                nucleus_sql::ext::foreign::Op::Eq | nucleus_sql::ext::foreign::Op::Ne
            ) && values_cross(std::slice::from_ref(value))
        }
        (DataType::Enum(_), Conjunct::Like { .. }) => false,
        // A join's keys as a Bloom filter (§M24.5 Y9), tested there by
        // `bloom_contains` on the value as declared here (a char(n)'s
        // trimmed text would hash as text: not sent).
        (DataType::Enum(_) | DataType::Char, Conjunct::Bloom { .. }) => false,
        (_, Conjunct::Bloom { .. }) => true,
        (_, Conjunct::Compare { value, .. }) => values_cross(std::slice::from_ref(value)),
        (_, Conjunct::In { values, .. }) => values.len() <= MAX_IN && values_cross(values),
        (_, Conjunct::Like { .. }) => true,
    }
}

/// Whether an ordering key sorts there as here: not an enum's (ordered by
/// its labels' declaration here, by text there) nor a record's, and a
/// distance's constant one that crosses.
fn orderable(cols: &[SourceColumn], o: &Order) -> bool {
    let Some(col) = cols.get(o.column()) else {
        return false;
    };
    if col.ty.in_catalog() || col.ty == DataType::Record {
        return false;
    }
    match &o.key {
        OrderKey::Column(_) => true,
        OrderKey::Distance { op, to, .. } => {
            ["<->", "<=>", "<#>", "<+>"].contains(&op.as_str()) && to_remote(to).is_ok()
        }
    }
}

/// An ordering key as SQL, its constant appended to `params`.
fn order_key(
    o: &Order,
    cols: &[SourceColumn],
    remote: &[Option<DataType>],
    params: &mut Vec<Remote>,
) -> Result<String> {
    let i = o.column();
    let subject = subject(&cols[i], remote[i]);
    let mut s = match &o.key {
        OrderKey::Column(_) => subject,
        OrderKey::Distance { op, to, .. } => {
            params.push(to_remote(to)?);
            format!("({subject} {op} ${})", params.len())
        }
    };
    s.push_str(if o.desc { " DESC" } else { " ASC" });
    s.push_str(if o.nulls_first {
        " NULLS FIRST"
    } else {
        " NULLS LAST"
    });
    Ok(s)
}

/// A conjunct as SQL over the remote columns, its constants appended to
/// `params`.
fn condition(
    c: &Conjunct,
    cols: &[SourceColumn],
    remote: &[Option<DataType>],
    params: &mut Vec<Remote>,
    bloom: bool,
) -> Result<String> {
    let i = c.column();
    let col = &cols[i];
    let mut bind = |v: &Value| -> Result<String> {
        params.push(to_remote(v)?);
        Ok(format!("${}", params.len()))
    };
    Ok(match c {
        Conjunct::IsNull { negated, .. } => format!(
            "{} IS {}NULL",
            quote_ident(&col.name),
            if *negated { "NOT " } else { "" }
        ),
        Conjunct::Compare { op, value, .. } => {
            format!("{} {} {}", subject(col, remote[i]), op.sql(), bind(value)?)
        }
        Conjunct::In { values, .. } => format!(
            "{} IN ({})",
            subject(col, remote[i]),
            values
                .iter()
                .map(&mut bind)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Conjunct::Like {
            pattern,
            case_insensitive,
            ..
        } => format!(
            "{} {} {}",
            subject(col, remote[i]),
            if *case_insensitive { "ILIKE" } else { "LIKE" },
            bind(&Value::Text(pattern.clone()))?
        ),
        // A remote without `bloom_contains` (an older nucleus): every row —
        // a join's keys, the join drops the rest.
        Conjunct::Bloom { .. } if !bloom => "TRUE".to_string(),
        Conjunct::Bloom { filter, .. } => format!(
            "bloom_contains({}, {})",
            bind(&Value::Bytea(filter.bytes().clone()))?,
            subject(col, remote[i])
        ),
    })
}

/// How long whether a remote has `bloom_contains` is kept.
const BLOOM_PROBE_KEPT: std::time::Duration = std::time::Duration::from_secs(600);

/// Whether the remote at `at` tests Bloom filters (`bloom_contains`, a
/// nucleus since 0.3.0): asked once — a call on an empty filter — and
/// kept ten minutes.  Asked outside a transaction (a failed call leaves
/// the connection usable).
fn tests_blooms(client: &mut Client, at: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type Probes = Mutex<HashMap<String, (std::time::Instant, bool)>>;
    static P: OnceLock<Probes> = OnceLock::new();
    let probes = P.get_or_init(Default::default);
    if let Some((when, yes)) = probes.lock().unwrap_or_else(|e| e.into_inner()).get(at)
        && when.elapsed() < BLOOM_PROBE_KEPT
    {
        return *yes;
    }
    let empty = Value::Bytea(vec![0u8; 32].into());
    let yes = match to_remote(&empty) {
        Ok(p) => client.execute("SELECT bloom_contains($1, 1)", &[p]).is_ok(),
        Err(_) => false,
    };
    let mut g = probes.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() > 1000 {
        g.clear();
    }
    g.insert(at.to_string(), (std::time::Instant::now(), yes));
    yes
}

/// The remote types of the columns `which` (by the remote's own answer
/// to a statement reading none of its rows).
fn remote_types(
    client: &mut Client,
    table: &str,
    cols: &[SourceColumn],
    which: &[usize],
) -> Result<Vec<Option<DataType>>> {
    let mut out = vec![None; cols.len()];
    if which.is_empty() {
        return Ok(out);
    }
    let list: Vec<String> = which.iter().map(|&i| quote_ident(&cols[i].name)).collect();
    let r = client
        .execute(
            &format!("SELECT {} FROM {table} LIMIT 0", list.join(", ")),
            &[],
        )
        .map_err(remote)?;
    for (&i, c) in which.iter().zip(&r.columns) {
        // An enum's or unknown type's column is not taken for text.
        if !matches!(c.ty, Type::Enum(_) | Type::Unknown) {
            out[i] = data_type(&c.ty).ok();
        }
    }
    Ok(out)
}

/// A remote catalog's columns as a source's.
fn source_column(row: &[Remote], registry: &nucleus_sql::ext::Registry) -> SourceColumn {
    let text = |v: &Remote| match v {
        Remote::Text(s) => s.clone(),
        _ => String::new(),
    };
    SourceColumn {
        name: text(&row[0]),
        ty: type_named(&text(&row[1]), registry),
        nullable: !matches!(row[2], Remote::Bool(false)),
    }
}

impl Connector for Nucleus {
    fn name(&self) -> &str {
        "nucleus"
    }

    fn check(&self, o: &Options) -> Result<()> {
        if let Some((k, _)) = o.0.iter().find(|(k, _)| !OPTIONS.contains(&k.as_str())) {
            return Err(Error::invalid_parameter(format!(
                "option \"{k}\" is not one of the nucleus foreign data wrapper's"
            ))
            .with_hint(format!("its options: {}", OPTIONS.join(", "))));
        }
        if o.get("host").is_some_and(|h| h.starts_with('/')) {
            return Err(Error::invalid_parameter(
                "a nucleus server is reached by its host name or address, not a socket's path",
            ));
        }
        port(o)?;
        if let (Some(c), Some(make)) = (check(o)?, &self.tls) {
            make(&c).map_err(|e| Error::invalid_parameter(format!("option tls_ca: {e}")))?;
        }
        o.number("fetch_size", 1..=1_000_000)?;
        o.number("connect_timeout", 1..=3600)?;
        Ok(())
    }

    fn secured(&self, o: &Options) -> Option<&'static str> {
        Some(match check(o) {
            Err(_) => "refused",
            Ok(None) => "local",
            Ok(Some(Check::Pinned(_))) => "pinned",
            Ok(Some(_)) => "verified",
        })
    }

    fn server_options(&self) -> &[&str] {
        &["host", "port", "tls", "tls_ca", "tls_pin"]
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        url(o).map(Location::Url).into_iter().collect()
    }

    fn sorts(&self, _: &Options, cols: &[SourceColumn], order: &[Order]) -> bool {
        order.iter().all(|o| orderable(cols, o))
    }

    fn bid(&self, _: &Options, cols: &[SourceColumn], c: &Conjunct) -> Support {
        if sendable(cols, c) {
            Support::Exact
        } else {
            Support::No
        }
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let (schema, name) = table_parts(o)?;
        let table = remote_table(o)?;
        let mut client = connect(self, cx, o)?;
        // A table's columns by the remote catalog (their nullability with
        // them); anything else's (a catalog view) by a statement's result.
        let mut cols = Vec::new();
        let in_public = schema.is_none_or(|s| s.eq_ignore_ascii_case("public"));
        let named = has_schemas(&mut client)?;
        if in_public || named {
            let only = if !named {
                String::new()
            } else {
                let s = if in_public {
                    "public"
                } else {
                    schema.unwrap_or("public")
                };
                format!(" AND schema_name = '{}'", s.replace('\'', "''"))
            };
            let rows = client
                .rows(
                    &format!(
                        "SELECT name, type, nullable FROM nc_catalog.columns \
                         WHERE table_name = $1{only} ORDER BY position"
                    ),
                    &[Remote::Text(name.to_string())],
                )
                .map_err(remote)?;
            cols = rows
                .iter()
                .map(|r| source_column(r, cx.call().registry()))
                .collect();
        }
        if cols.is_empty() {
            let r = client
                .execute(&format!("SELECT * FROM {table} LIMIT 0"), &[])
                .map_err(remote)?;
            cols = r
                .columns
                .iter()
                .map(|c| {
                    Ok(SourceColumn {
                        name: c.name.clone(),
                        ty: data_type(&c.ty)?,
                        nullable: true,
                    })
                })
                .collect::<Result<_>>()?;
        }
        let _ = client.close();
        Ok(cols)
    }

    fn attempt(&self, cx: &Context, o: &Options) -> Result<Option<Attempt>> {
        let progress = Arc::new(Progress::default());
        let started = Instant::now();
        let mut out = Attempt {
            tls: Some(check(o)?.is_some()),
            ..Attempt::default()
        };
        match connect_noting(self, cx, o, Some(progress.clone())) {
            Ok(c) => {
                out.took = started.elapsed();
                out.release = Some(c.server_version().to_string());
                let _ = c.close();
            }
            Err(e) => {
                out.took = started.elapsed();
                out.failed = Some((failed_at(progress.step(), &e), e));
            }
        }
        Ok(Some(out))
    }

    fn ask(&self, cx: &Context, o: &Options) -> Result<Attempt> {
        let host = o.get("host").unwrap_or_default();
        let started = Instant::now();
        let found =
            nucleus_client::identify(host, port(o)?, wait_bound(cx).min(Duration::from_secs(10)));
        let took = started.elapsed();
        Ok(match found {
            Ok(Found::Nucleus(i)) => Attempt {
                took,
                release: i.release,
                tls: Some(i.tls),
                failed: None,
            },
            // (One from before 0.5.0 says no more without a login.)
            Ok(_) => Attempt {
                took,
                ..Attempt::default()
            },
            Err(e) => {
                let at = match &e {
                    nucleus_client::Error::Protocol(_) => "protocol",
                    _ if (host, 0).to_socket_addrs().is_err() => "name",
                    _ => "network",
                };
                Attempt {
                    took,
                    failed: Some((at, remote(e))),
                    ..Attempt::default()
                }
            }
        })
    }

    fn tables(&self, cx: &Context, o: &Options, schema: &str) -> Result<Vec<RemoteTable>> {
        let in_public = schema.eq_ignore_ascii_case("public");
        let schema = if in_public { "public" } else { schema };
        let mut client = connect(self, cx, o)?;
        let missing = || {
            Error::invalid_schema(format!(
                "schema \"{schema}\" does not exist on the remote server"
            ))
        };
        let mut views = String::new();
        let only = if has_schemas(&mut client)? {
            let there = client
                .rows(
                    "SELECT name FROM nc_catalog.schemas WHERE name = $1",
                    &[Remote::Text(schema.to_string())],
                )
                .map_err(remote)?;
            if there.is_empty() {
                return Err(missing());
            }
            let only = format!(" WHERE schema_name = '{}'", schema.replace('\'', "''"));
            // Its views too, as PostgreSQL's wrapper imports them.
            views = format!(
                " UNION ALL SELECT view_name, name, type, true, position \
                 FROM nc_catalog.view_columns{only}"
            );
            only
        } else if in_public {
            String::new()
        } else {
            return Err(missing());
        };
        let rows = client
            .rows(
                &format!(
                    "SELECT table_name, name, type, nullable, position FROM nc_catalog.columns{only}\
                     {views} ORDER BY 1, 5"
                ),
                &[],
            )
            .map_err(remote)?;
        let _ = client.close();
        let mut out: Vec<RemoteTable> = Vec::new();
        for row in &rows {
            let Remote::Text(rel) = &row[0] else {
                continue;
            };
            if out.last().is_none_or(|t| &t.name != rel) {
                out.push(RemoteTable {
                    name: rel.clone(),
                    columns: Vec::new(),
                    options: if in_public {
                        vec![("table_name".into(), rel.clone())]
                    } else {
                        vec![
                            ("schema_name".into(), schema.to_string()),
                            ("table_name".into(), rel.clone()),
                        ]
                    },
                });
            }
            out.last_mut()
                .expect("pushed")
                .columns
                .push(source_column(&row[1..4], cx.call().registry()));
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
        let table = remote_table(o)?;
        let fetch = o.number("fetch_size", 1..=1_000_000)?.unwrap_or(10_000) as u32;
        // The columns read (the others NULL here, not sent for).
        let read: Vec<usize> = (0..cols.len()).filter(|&i| req.reads(i)).collect();
        let list = if read.is_empty() {
            "NULL".to_string()
        } else {
            read.iter()
                .map(|&i| quote_ident(&cols[i].name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut client = connect(self, cx, o)?;
        let bloom = req
            .conjuncts
            .iter()
            .any(|c| matches!(c, Conjunct::Bloom { .. }))
            && tests_blooms(
                &mut client,
                &format!("{}:{}", o.get("host").unwrap_or(""), port(o)?),
            );
        client
            .execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY", &[])
            .map_err(remote)?;
        // The conjuncts' columns' remote types: a column of another type
        // than the foreign table's is cast there.
        let mut tested: Vec<usize> = req
            .conjuncts
            .iter()
            .filter(|c| !matches!(c, Conjunct::IsNull { .. }))
            .map(Conjunct::column)
            .chain(req.order.iter().map(Order::column))
            .filter(|&i| !cols[i].ty.in_catalog())
            .collect();
        tested.sort_unstable();
        tested.dedup();
        let types = remote_types(&mut client, &table, cols, &tested)?;
        let mut params = Vec::new();
        let conds: Vec<String> = req
            .conjuncts
            .iter()
            .map(|c| condition(c, cols, &types, &mut params, bloom))
            .collect::<Result<_>>()?;
        let mut sql = format!("SELECT {list} FROM {table}");
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        if !req.order.is_empty() {
            let keys = req
                .order
                .iter()
                .map(|o| order_key(o, cols, &types, &mut params))
                .collect::<Result<Vec<_>>>()?;
            sql.push_str(" ORDER BY ");
            sql.push_str(&keys.join(", "));
        }
        if let Some(l) = req.limit {
            sql.push_str(&format!(" LIMIT {l}"));
        }
        let wait = wait_bound(cx);
        let (tx, rx) = sync_channel(1);
        let width = cols.len();
        std::thread::Builder::new()
            .name("nucleus-fdw".into())
            .spawn(move || reader(client, sql, params, fetch, read, width, tx))
            .map_err(|e| Error {
                code: "53000",
                message: format!("a thread for the remote read: {e}"),
                hint: None,
                more: None,
            })?;
        Ok(Box::new(RemoteRows {
            rx,
            batch: Vec::new().into_iter(),
            // The reader's own waits are bounded by `wait`; this one a
            // little longer, to hear of them.
            wait: wait + Duration::from_secs(5),
            done: false,
        }))
    }
}

/// What the reading thread sends.
enum Message {
    Rows(Vec<Row>),
    Failed(Error),
    End,
}

/// The reading thread: the statement's batches as rows, until the end or
/// until nobody reads them (the cursor dropped, the server told to stop).
fn reader(
    mut client: Client,
    sql: String,
    params: Vec<Remote>,
    fetch: u32,
    read: Vec<usize>,
    width: usize,
    tx: SyncSender<Message>,
) {
    let fail = |tx: &SyncSender<Message>, e: Error| {
        let _ = tx.send(Message::Failed(e));
    };
    let mut batches = match client.batches(&sql, &params, fetch) {
        Ok(b) => b,
        Err(e) => return fail(&tx, remote(e)),
    };
    let types: Vec<Type> = batches.columns().iter().map(|c| c.ty.clone()).collect();
    for b in batches.by_ref() {
        let rows = b
            .map_err(remote)
            .and_then(|b| rows_of(&b, &types, &read, width));
        match rows {
            Ok(rows) => {
                if tx.send(Message::Rows(rows)).is_err() {
                    // Nobody reads: dropping the batches stops the statement.
                    return;
                }
            }
            Err(e) => return fail(&tx, e),
        }
    }
    drop(batches);
    // The snapshot let go; the connection closed.
    if let Err(e) = client.execute("COMMIT", &[]) {
        return fail(&tx, remote(e));
    }
    let _ = client.close();
    let _ = tx.send(Message::End);
}

/// A batch's rows, each as wide as the foreign table, its read columns
/// filled.
fn rows_of(b: &Batch, types: &[Type], read: &[usize], width: usize) -> Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(b.rows());
    for r in 0..b.rows() {
        let mut row = vec![Value::Null; width];
        for (k, &i) in read.iter().enumerate() {
            row[i] = from_remote(b.value(r, k).map_err(remote)?, &types[k])?;
        }
        rows.push(row);
    }
    Ok(rows)
}

/// The rows of a remote read, as the reading thread sends them.
struct RemoteRows {
    rx: Receiver<Message>,
    batch: std::vec::IntoIter<Row>,
    wait: Duration,
    done: bool,
}

impl Iterator for RemoteRows {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Some(r) = self.batch.next() {
                return Some(Ok(r));
            }
            if self.done {
                return None;
            }
            let got = self.rx.recv_timeout(self.wait);
            match got {
                Ok(Message::Rows(rows)) => self.batch = rows.into_iter(),
                Ok(Message::End) => self.done = true,
                Ok(Message::Failed(e)) => {
                    self.done = true;
                    return Some(Err(e));
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.done = true;
                    return Some(Err(Error {
                        code: "08006",
                        message: format!(
                            "the remote server sent nothing for {} s",
                            self.wait.as_secs()
                        ),
                        hint: None,
                        more: None,
                    }));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.done = true;
                    return Some(Err(Error::internal(
                        "the remote read ended without its end (its thread failed)",
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_sql::ext::foreign::Op;

    fn col(name: &str, ty: DataType) -> SourceColumn {
        SourceColumn {
            name: name.into(),
            ty,
            nullable: true,
        }
    }

    #[test]
    fn conjuncts_are_sent_with_parameters() {
        let cols = [
            col("id", DataType::BigInt),
            col("Name", DataType::Text),
            col("code", DataType::Char),
        ];
        let remote = [Some(DataType::BigInt), Some(DataType::Integer), None];
        let mut params = Vec::new();
        let w = |c: Conjunct, params: &mut Vec<Remote>| condition(&c, &cols, &remote, params, true);
        assert_eq!(
            w(
                Conjunct::Compare {
                    column: 0,
                    op: Op::Ge,
                    value: Value::Int(7)
                },
                &mut params
            )
            .unwrap(),
            "\"id\" >= $1"
        );
        // Another remote type: cast to the foreign table's there.
        assert_eq!(
            w(
                Conjunct::In {
                    column: 1,
                    values: vec![Value::Text("a".into()), Value::Text("O'Neil".into())]
                },
                &mut params
            )
            .unwrap(),
            "CAST(\"Name\" AS text) IN ($2, $3)"
        );
        assert_eq!(
            w(
                Conjunct::Like {
                    column: 2,
                    pattern: "a%".into(),
                    case_insensitive: true
                },
                &mut params
            )
            .unwrap(),
            "rtrim(CAST(\"code\" AS text), ' ') ILIKE $4"
        );
        assert_eq!(
            w(
                Conjunct::IsNull {
                    column: 1,
                    negated: true
                },
                &mut params
            )
            .unwrap(),
            "\"Name\" IS NOT NULL"
        );
        assert_eq!(
            params,
            vec![
                Remote::Int(7),
                Remote::Text("a".into()),
                Remote::Text("O'Neil".into()),
                Remote::Text("a%".into())
            ]
        );
    }

    #[test]
    fn options_checked() {
        let n = Nucleus::new(None);
        let o = |kv: &[(&str, &str)]| {
            Options(
                kv.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        assert!(n.check(&o(&[("host", "h")])).is_ok());
        assert!(
            n.check(&o(&[("host", "127.0.0.1"), ("tls", "off")]))
                .is_ok()
        );
        for refused in [
            &[("host", "h"), ("tls", "no-verify")][..],
            &[("host", "h"), ("tls", "off")],
            &[("host", "10.0.0.7"), ("tls", "off")],
            &[("host", "h"), ("tls_pin", "abc")],
            &[("host", "localhost"), ("tls", "off"), ("tls_ca", "x")],
            &[
                ("host", "h"),
                ("tls_ca", "x"),
                ("tls_pin", &"ab".repeat(32)),
            ],
        ] {
            assert_eq!(
                n.check(&o(refused)).unwrap_err().code,
                "22023",
                "{refused:?}"
            );
        }
        assert_eq!(
            n.check(&o(&[("host", "h"), ("sslmode", "require")]))
                .unwrap_err()
                .code,
            "22023"
        );
        assert_eq!(n.check(&o(&[("tls", "maybe")])).unwrap_err().code, "22023");
        assert_eq!(n.check(&o(&[("port", "0")])).unwrap_err().code, "22023");
        assert_eq!(
            n.locations(&o(&[("host", "::1"), ("dbname", "sales")])),
            vec![Location::Url("nucleus://[::1]:20035/sales".into())]
        );
        assert_eq!(
            remote_table(&o(&[("schema_name", "public"), ("table_name", "a\"b")])).unwrap(),
            "\"public\".\"a\"\"b\""
        );
    }
}
