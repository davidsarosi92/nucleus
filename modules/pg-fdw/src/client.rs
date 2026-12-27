// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client of PostgreSQL's frontend/backend protocol, version 3.0
//! (PLAN.md §M24), written from PostgreSQL's documentation
//! (<https://www.postgresql.org/docs/current/protocol.html>: "Message
//! Flow", "Message Formats", "SASL Authentication", "Error and Notice
//! Message Fields") and RFC 5802 / 7677 (SCRAM).
//!
//! What federation needs of a remote PostgreSQL, and no more:
//!
//! - **a pinned session** — every connection starts with the same
//!   settings ([`PINNED`]: UTC, ISO dates, `postgres` intervals, floats
//!   that round-trip, `search_path = pg_catalog`, UTF-8, hex `bytea`,
//!   standard-conforming strings), checked against what the server
//!   reports and set again where a pooler dropped them, so the text the
//!   server sends means one thing;
//! - **logins** by trust, cleartext password, MD5 and SCRAM-SHA-256 (bound
//!   to the TLS channel, SCRAM-SHA-256-PLUS, when the server offers it);
//!   TLS through the [`Tls`] trait a module implements (`nucleus-tls`),
//!   chosen by [`SslMode`];
//! - **queries**: the simple protocol ([`Client::simple_query`]), the
//!   extended one with text parameters ([`Client::query`]), rows fetched a
//!   batch at a time from a portal ([`Client::query_iter`]), and
//!   `COPY … TO STDOUT` streamed ([`Client::copy_out`]) — the fast bulk
//!   read;
//! - **transactions** with snapshots shared between connections
//!   ([`Client::export_snapshot`], [`Client::set_snapshot`]), so parallel
//!   readers see one state of the remote database;
//! - **cancellation** ([`CancelToken`]) and a bound on every wait: the
//!   name lookup, the connection, each read and each write.
//!
//! Values travel as text, in PostgreSQL's output format; [`crate::convert`]
//! reads them as nucleus's values.

mod copy;
mod proto;

use nucleus_client::{Progress, Step};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use copy::parse_copy_text_line;
pub use nucleus_client::{Secured, Stream, Tls};

use proto::{Auth, Backend};

/// The settings every session is pinned to: sent at startup, and checked
/// (those the server reports) once it is ready.  The federation reads the
/// remote's text by these: dates and times in ISO form and UTC, intervals
/// in `postgres` style, floats with every digit, `bytea` in hex, strings
/// without backslash escapes, and names resolved only in `pg_catalog` (a
/// remote query names its schemas).
pub const PINNED: &[(&str, &str)] = &[
    ("client_encoding", "UTF8"),
    ("DateStyle", "ISO, MDY"),
    ("TimeZone", "UTC"),
    ("IntervalStyle", "postgres"),
    ("extra_float_digits", "3"),
    ("search_path", "pg_catalog"),
    ("bytea_output", "hex"),
    ("standard_conforming_strings", "on"),
];

/// Whether, and how, a connection uses TLS (libpq's `sslmode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SslMode {
    /// Never: no `SSLRequest`.
    Disable,
    /// TLS if a [`Tls`] is configured and the server takes it; plain
    /// otherwise.
    #[default]
    Prefer,
    /// TLS or no connection.  The [`Tls`] decides what it checks: for
    /// libpq's `require` (encrypted, not verified) give it one that does
    /// not verify (`nucleus_tls::ClientTls::without_verification`).
    Require,
    /// TLS or no connection, the server's certificate checked and its name
    /// matched — by a verifying [`Tls`] (`nucleus_tls::ClientTls::new`,
    /// `with_ca_pem`, `with_ca_file`).
    VerifyFull,
}

impl std::str::FromStr for SslMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "disable" => Ok(Self::Disable),
            "allow" | "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" | "verify-full" => Ok(Self::VerifyFull),
            _ => Err(format!(
                "sslmode {s:?}: disable, prefer, require or verify-full"
            )),
        }
    }
}

/// Where and as whom to connect.
#[derive(Clone)]
pub struct Config {
    /// Host name or address (IPv4 or IPv6; `[::1]` or `::1`).
    pub host: String,
    /// Port.
    pub port: u16,
    /// User name.
    pub user: String,
    /// Password, for the methods that ask for one.
    pub password: Option<String>,
    /// Database name.
    pub database: String,
    /// `application_name`, shown in the server's `pg_stat_activity`.
    pub application_name: String,
    /// TLS or not ([`SslMode`]).
    pub sslmode: SslMode,
    /// The TLS implementation (`nucleus_tls::ClientTls`); `None`: none.
    pub tls: Option<Arc<dyn Tls>>,
    /// How long connecting may take: the name lookup, the TCP connection,
    /// TLS and the login together.  Cancel requests are bounded by it too.
    pub connect_timeout: Duration,
    /// How long one read may wait for the server once connected: a query
    /// whose first row is later than this fails ([`Error::Timeout`]), and
    /// is cancelled on the server.
    pub read_timeout: Duration,
    /// How long one write may wait.
    pub write_timeout: Duration,
    /// More run-time parameters sent at startup, after (and so over)
    /// [`PINNED`] — `statement_timeout`, `work_mem`, …
    pub settings: Vec<(String, String)>,
    /// The addresses `host` was found to have, to connect to those and no
    /// others (empty: looked up when connecting).
    pub addresses: Vec<SocketAddr>,
    /// Told each step as it begins ([`nucleus_client::Progress`]).
    pub progress: Option<Arc<Progress>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 5432,
            user: "postgres".into(),
            password: None,
            database: "postgres".into(),
            application_name: "nucleus".into(),
            sslmode: SslMode::Prefer,
            tls: None,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(300),
            write_timeout: Duration::from_secs(60),
            settings: Vec::new(),
            addresses: Vec::new(),
            progress: None,
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "…"))
            .field("database", &self.database)
            .field("application_name", &self.application_name)
            .field("sslmode", &self.sslmode)
            .field("tls", &self.tls)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("settings", &self.settings)
            .finish()
    }
}

/// An error or notice the server reported ("Error and Notice Message
/// Fields").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerError {
    /// `ERROR`, `FATAL`, `PANIC` (a notice: `WARNING`, `NOTICE`, …), not
    /// localized.
    pub severity: String,
    /// SQLSTATE (5 characters).
    pub code: String,
    /// The primary message.
    pub message: String,
    /// More detail.
    pub detail: Option<String>,
    /// What to do about it.
    pub hint: Option<String>,
    /// Where in the query (1-based, in characters).
    pub position: Option<u32>,
    /// Where it happened (a call stack of functions, …).
    pub context: Option<String>,
    /// The schema of the object concerned.
    pub schema: Option<String>,
    /// The table concerned.
    pub table: Option<String>,
    /// The column concerned.
    pub column: Option<String>,
    /// The data type concerned.
    pub data_type: Option<String>,
    /// The constraint concerned.
    pub constraint: Option<String>,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({})", self.severity, self.message, self.code)?;
        if let Some(d) = &self.detail {
            write!(f, "; detail: {d}")?;
        }
        if let Some(h) = &self.hint {
            write!(f, "; hint: {h}")?;
        }
        Ok(())
    }
}

/// An error.
#[derive(Debug)]
pub enum Error {
    /// The network.
    Io(io::Error),
    /// A wait ran out (`connect_timeout`, `read_timeout`, `write_timeout`):
    /// the connection is not used again ([`Error::Broken`]).
    Timeout,
    /// The server closed the connection.
    Closed,
    /// The server reported an error.
    Server(Box<ServerError>),
    /// The login failed on this side: a method not supported, no password
    /// for one that needs it, a server that did not prove it knew the
    /// password.
    Auth(String),
    /// TLS: required and refused, or the handshake failed.
    Tls(String),
    /// The server sent what this client does not understand.
    Protocol(String),
    /// An argument the protocol cannot carry (a NUL in a string), or a
    /// call that does not fit (a `COPY` through `query`).
    Argument(String),
    /// The connection failed earlier (a timeout, the network, the
    /// protocol) and is not used again.
    Broken,
    /// `COMMIT` of a failed transaction: the server rolled it back.
    RolledBack,
    /// A callback's own error (`copy_out`'s).
    Callback(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// The SQLSTATE of an error the server reported.
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Server(e) => Some(&e.code),
            _ => None,
        }
    }

    /// The server's error, if it was one.
    pub fn server(&self) -> Option<&ServerError> {
        match self {
            Error::Server(e) => Some(e),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "postgresql: {e}"),
            Error::Timeout => write!(f, "postgresql: timed out"),
            Error::Closed => write!(f, "postgresql: the server closed the connection"),
            Error::Server(e) => write!(f, "postgresql: {e}"),
            Error::Auth(m) => write!(f, "postgresql: login: {m}"),
            Error::Tls(m) => write!(f, "postgresql: TLS: {m}"),
            Error::Protocol(m) => write!(f, "postgresql: protocol: {m}"),
            Error::Argument(m) => write!(f, "postgresql: {m}"),
            Error::Broken => write!(f, "postgresql: the connection failed earlier"),
            Error::RolledBack => {
                write!(f, "postgresql: the transaction failed and was rolled back")
            }
            Error::Callback(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Callback(e) => Some(&**e),
            _ => None,
        }
    }
}

impl From<proto::HasNul> for Error {
    fn from(e: proto::HasNul) -> Self {
        Error::Argument(format!("{} holds a NUL character", e.0))
    }
}

/// The result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The most parameters a statement takes (the protocol counts them in 16
/// bits).
pub const MAX_PARAMS: usize = u16::MAX as usize;

fn check_params(types: &[u32], params: &[Option<&str>]) -> Result<()> {
    if params.len() > MAX_PARAMS || types.len() > MAX_PARAMS {
        return Err(Error::Argument(format!(
            "{} parameters: at most {MAX_PARAMS}",
            params.len().max(types.len())
        )));
    }
    Ok(())
}

/// A result column ("RowDescription").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// Its name.
    pub name: String,
    /// The table it comes from (0: none).
    pub table_oid: u32,
    /// Its number in that table (0: none).
    pub column_number: i16,
    /// Its type's OID ([`crate::convert::oid`]).
    pub type_oid: u32,
    /// Its type's size (`pg_type.typlen`; negative: variable).
    pub type_size: i16,
    /// Its type modifier (`atttypmod`: `varchar(n)`'s length + 4,
    /// `numeric(p, s)`'s precision and scale; -1: none).
    pub type_modifier: i32,
    /// 0: text, 1: binary (always text here).
    pub format: i16,
}

/// A row: each column's text, `None` for NULL.
pub type Row = Vec<Option<String>>;

/// What one statement returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryResult {
    /// The columns (none for a statement without rows).
    pub columns: Arc<[Column]>,
    /// The rows.
    pub rows: Vec<Row>,
    /// The command tag (`SELECT 3`, `INSERT 0 1`, `BEGIN`, …).
    pub tag: String,
}

impl QueryResult {
    /// The row count the tag gives (`INSERT`, `UPDATE`, `DELETE`,
    /// `SELECT`, `MERGE`, `COPY`, `FETCH`, `MOVE`).
    pub fn rows_affected(&self) -> Option<u64> {
        rows_of_tag(&self.tag)
    }
}

fn rows_of_tag(tag: &str) -> Option<u64> {
    let mut words = tag.split(' ');
    let verb = words.next()?;
    if !matches!(
        verb,
        "INSERT" | "UPDATE" | "DELETE" | "SELECT" | "MERGE" | "COPY" | "FETCH" | "MOVE"
    ) {
        return None;
    }
    words.next_back()?.parse().ok()
}

/// A connection's transaction state, as the server last reported it
/// ("ReadyForQuery").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxStatus {
    /// Not in a transaction block.
    Idle,
    /// In one.
    InTransaction,
    /// In a failed one: only `ROLLBACK` is taken.
    Failed,
}

/// A transaction's isolation level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    /// `READ COMMITTED`.
    ReadCommitted,
    /// `REPEATABLE READ`: one snapshot for the whole transaction — the
    /// level snapshots are exported from and imported into.
    RepeatableRead,
    /// `SERIALIZABLE`.
    Serializable,
}

impl Isolation {
    fn sql(self) -> &'static str {
        match self {
            Isolation::ReadCommitted => "READ COMMITTED",
            Isolation::RepeatableRead => "REPEATABLE READ",
            Isolation::Serializable => "SERIALIZABLE",
        }
    }
}

/// What it takes to cancel a connection's running statement from
/// elsewhere (another thread): its server and its key.
#[derive(Clone)]
pub struct CancelToken {
    addr: SocketAddr,
    host: String,
    tls: Option<Arc<dyn Tls>>,
    pid: i32,
    key: Vec<u8>,
    timeout: Duration,
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("addr", &self.addr)
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl CancelToken {
    /// The backend's process id.
    pub fn process_id(&self) -> i32 {
        self.pid
    }

    /// Asks the server to cancel what the connection runs now
    /// (`CancelRequest`, on a connection of its own — over TLS if the
    /// connection used it).  The server answers nothing; whether a
    /// statement was cancelled shows on the connection (SQLSTATE 57014).
    pub fn cancel(&self) -> Result<()> {
        let deadline = Instant::now() + self.timeout;
        let tcp = TcpStream::connect_timeout(&self.addr, self.timeout).map_err(io_error)?;
        tcp.set_read_timeout(Some(self.timeout))
            .map_err(Error::Io)?;
        tcp.set_write_timeout(Some(self.timeout))
            .map_err(Error::Io)?;
        let mut stream: Box<dyn Stream> = match &self.tls {
            None => Box::new(tcp.try_clone().map_err(Error::Io)?),
            Some(tls) => match negotiate_tls(&tcp, tls.as_ref(), &self.host)? {
                Some(s) => s.stream,
                None => Box::new(tcp.try_clone().map_err(Error::Io)?),
            },
        };
        let mut b = Vec::new();
        proto::cancel_request(&mut b, self.pid, &self.key);
        stream.write_all(&b).map_err(io_error)?;
        stream.flush().map_err(io_error)?;
        // The server closes the connection once it has the request: wait
        // for that (bounded), so the cancel has arrived when this returns.
        let mut sink = [0u8; 64];
        while Instant::now() < deadline {
            match stream.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = tcp.shutdown(Shutdown::Both);
        Ok(())
    }
}

/// What is called with each notice.
type NoticeHandler = Box<dyn FnMut(&ServerError) + Send>;

/// A connection to a PostgreSQL server.
pub struct Client {
    conn: BufReader<Box<dyn Stream>>,
    /// The socket under `conn` (TLS's too): its timeouts, its shutdown.
    socket: TcpStream,
    out: Vec<u8>,
    status: TxStatus,
    params: HashMap<String, String>,
    cancel: Option<CancelToken>,
    read_timeout: Duration,
    /// While connecting: when it must be done by.
    deadline: Option<Instant>,
    broken: bool,
    encrypted: bool,
    notices: Option<NoticeHandler>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("status", &self.status)
            .field("cancel", &self.cancel)
            .field("broken", &self.broken)
            .finish_non_exhaustive()
    }
}

fn io_error(e: io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
        io::ErrorKind::UnexpectedEof => Error::Closed,
        _ => Error::Io(e),
    }
}

/// The host's addresses, the lookup bounded by `timeout` (the system's
/// resolver has no bound of its own: it runs on a thread of its own).
fn resolve(host: &str, port: u16, timeout: Duration) -> Result<Vec<SocketAddr>> {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_string();
    std::thread::Builder::new()
        .name("pg-resolve".into())
        .spawn(move || {
            let _ = tx.send(
                (name.as_str(), port)
                    .to_socket_addrs()
                    .map(|a| a.collect::<Vec<_>>()),
            );
        })
        .map_err(Error::Io)?;
    match rx.recv_timeout(timeout) {
        Ok(Ok(a)) if !a.is_empty() => Ok(a),
        Ok(Ok(_)) => Err(Error::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{host}: no address"),
        ))),
        Ok(Err(e)) => Err(Error::Io(e)),
        Err(_) => Err(Error::Timeout),
    }
}

/// Asks for TLS (`SSLRequest`) on `tcp` and, if the server takes it, runs
/// the handshake.  `None`: the server declined.
fn negotiate_tls(tcp: &TcpStream, tls: &dyn Tls, host: &str) -> Result<Option<Secured>> {
    let mut b = Vec::new();
    proto::ssl_request(&mut b);
    let mut raw = tcp.try_clone().map_err(Error::Io)?;
    raw.write_all(&b).map_err(io_error)?;
    // One byte, read straight from the socket: anything the server sent
    // after it would be outside TLS, and is left for the handshake to
    // refuse rather than taken as the server's.
    let mut answer = [0u8; 1];
    raw.read_exact(&mut answer).map_err(io_error)?;
    match answer[0] {
        b'S' => {
            let host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            let s = tls.connect(raw, host).map_err(|e| match io_error(e) {
                Error::Timeout => Error::Timeout,
                Error::Io(e) => Error::Tls(e.to_string()),
                other => other,
            })?;
            Ok(Some(s))
        }
        b'N' => Ok(None),
        b'E' => Err(Error::Tls(
            "the server answered the request for TLS with an error".into(),
        )),
        c => Err(Error::Protocol(format!(
            "an answer {:?} to the request for TLS",
            c as char
        ))),
    }
}

/// A SCRAM client nonce: 18 random bytes, base64 (printable, no comma).
fn nonce() -> Result<String> {
    let mut b = [0u8; 18];
    getrandom::fill(&mut b)
        .map_err(|e| Error::Auth(format!("no random bytes for SCRAM's nonce: {e}")))?;
    Ok(nucleus_crypto::base64_encode(&b))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// MD5's answer: `md5` and the hex of MD5(hex(MD5(password ‖ user)) ‖ salt).
fn md5_password(user: &str, password: &str, salt: [u8; 4]) -> String {
    let inner = hex(&nucleus_crypto::md5(
        [password.as_bytes(), user.as_bytes()].concat().as_slice(),
    ));
    let outer = nucleus_crypto::md5([inner.as_bytes(), &salt[..]].concat().as_slice());
    format!("md5{}", hex(&outer))
}

impl Client {
    /// Connects, logs in and pins the session ([`PINNED`]).
    pub fn connect(config: &Config) -> Result<Client> {
        let deadline = Instant::now() + config.connect_timeout;
        let left = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(Error::Timeout)
        };
        let wants_tls = config.sslmode != SslMode::Disable;
        let must_tls = matches!(config.sslmode, SslMode::Require | SslMode::VerifyFull);
        if must_tls && config.tls.is_none() {
            return Err(Error::Tls(
                "sslmode require and verify-full need a TLS implementation (Config::tls)".into(),
            ));
        }
        let at = |s| {
            if let Some(p) = &config.progress {
                p.at(s);
            }
        };
        at(Step::Name);
        let addrs = match config.addresses.is_empty() {
            true => resolve(&config.host, config.port, left()?)?,
            false => config.addresses.clone(),
        };
        at(Step::Network);
        let mut last = None;
        let mut connected = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, left()?) {
                Ok(s) => {
                    connected = Some((s, addr));
                    break;
                }
                Err(e) => last = Some(io_error(e)),
            }
        }
        let Some((tcp, addr)) = connected else {
            return Err(last.unwrap_or(Error::Timeout));
        };
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(left()?)).map_err(Error::Io)?;
        tcp.set_write_timeout(Some(left()?)).map_err(Error::Io)?;
        let socket = tcp.try_clone().map_err(Error::Io)?;
        let mut tls_used = None;
        let mut channel_binding = None;
        at(if config.tls.is_some() && wants_tls {
            Step::Tls
        } else {
            Step::Protocol
        });
        let stream: Box<dyn Stream> = match (&config.tls, wants_tls) {
            (Some(tls), true) => match negotiate_tls(&tcp, tls.as_ref(), &config.host)? {
                Some(s) => {
                    tls_used = Some(Arc::clone(tls));
                    channel_binding = s.channel_binding;
                    s.stream
                }
                None if must_tls => {
                    return Err(Error::Tls("the server does not accept TLS".into()));
                }
                None => Box::new(tcp),
            },
            _ => Box::new(tcp),
        };
        let mut c = Client {
            conn: BufReader::with_capacity(64 << 10, stream),
            socket,
            out: Vec::with_capacity(4096),
            status: TxStatus::Idle,
            params: HashMap::new(),
            cancel: None,
            read_timeout: config.read_timeout,
            deadline: Some(deadline),
            broken: false,
            encrypted: tls_used.is_some(),
            notices: None,
        };
        at(Step::Protocol);
        let key = c.startup(config, channel_binding)?;
        if let Some((pid, key)) = key {
            c.cancel = Some(CancelToken {
                addr,
                host: config.host.clone(),
                tls: tls_used,
                pid,
                key,
                timeout: config.connect_timeout,
            });
        }
        c.deadline = None;
        c.socket
            .set_read_timeout(Some(config.read_timeout))
            .map_err(Error::Io)?;
        c.socket
            .set_write_timeout(Some(config.write_timeout))
            .map_err(Error::Io)?;
        c.check_pins(config)?;
        Ok(c)
    }

    /// The startup message and the login; the cancel key the server gave.
    fn startup(
        &mut self,
        config: &Config,
        binding: Option<Vec<u8>>,
    ) -> Result<Option<(i32, Vec<u8>)>> {
        let mut params: Vec<(&str, &str)> = vec![
            ("user", config.user.as_str()),
            ("database", config.database.as_str()),
            ("application_name", config.application_name.as_str()),
        ];
        params.extend(PINNED.iter().copied());
        params.extend(
            config
                .settings
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        );
        self.encode(|b| proto::startup(b, &params))?;
        self.send()?;
        let password = || {
            config.password.as_deref().ok_or_else(|| {
                Error::Auth("the server asks for a password and none is configured".into())
            })
        };
        let mut scram: Option<nucleus_crypto::ScramClient> = None;
        let mut proved = false;
        loop {
            let said = self.read()?;
            if let (Backend::Auth(_), Some(p)) = (&said, &config.progress) {
                p.at(Step::Login);
            }
            match said {
                Backend::Auth(Auth::Ok) => {
                    if scram.is_some() && !proved {
                        // Without SASLFinal the server never showed it
                        // knew the password: it could be anyone.
                        return Err(self.fail(Error::Auth(
                            "the server ended SCRAM without proving it knows the password".into(),
                        )));
                    }
                    break;
                }
                Backend::Auth(Auth::Cleartext) => {
                    let p = password()?;
                    self.encode(|b| proto::password(b, p))?;
                    self.send()?;
                }
                Backend::Auth(Auth::Md5(salt)) => {
                    let answer = md5_password(&config.user, password()?, salt);
                    self.encode(|b| proto::password(b, &answer))?;
                    self.send()?;
                }
                Backend::Auth(Auth::Sasl(mechanisms)) => {
                    let p = password()?;
                    let offered = |m: &str| mechanisms.iter().any(|x| x == m);
                    let (mechanism, client) = match &binding {
                        Some(cb) if offered("SCRAM-SHA-256-PLUS") => (
                            "SCRAM-SHA-256-PLUS",
                            nucleus_crypto::ScramClient::new(p, &nonce()?)
                                .with_channel_binding(cb.clone(), true),
                        ),
                        _ if offered("SCRAM-SHA-256") => {
                            let c = nucleus_crypto::ScramClient::new(p, &nonce()?);
                            // Over TLS that could bind, say so ("y"): a
                            // server that can bind, its offer stripped on
                            // the way, then refuses.
                            let c = match &binding {
                                Some(cb) => c.with_channel_binding(cb.clone(), false),
                                None => c,
                            };
                            ("SCRAM-SHA-256", c)
                        }
                        _ => {
                            return Err(self.fail(Error::Auth(format!(
                                "no SASL mechanism in common: the server offers {mechanisms:?}"
                            ))));
                        }
                    };
                    proto::sasl_initial(&mut self.out, mechanism, client.first().as_bytes());
                    scram = Some(client);
                    self.send()?;
                }
                Backend::Auth(Auth::SaslContinue(data)) => {
                    let Some(client) = scram.as_mut() else {
                        return Err(self.fail(Error::Protocol("SASLContinue before SASL".into())));
                    };
                    let server_first = String::from_utf8(data)
                        .map_err(|_| Error::Protocol("SCRAM's message is not UTF-8".into()))?;
                    let answer = client
                        .respond(&server_first)
                        .map_err(|e| Error::Auth(format!("SCRAM: {e:?}")))?;
                    proto::sasl_response(&mut self.out, answer.as_bytes());
                    self.send()?;
                }
                Backend::Auth(Auth::SaslFinal(data)) => {
                    let Some(client) = scram.as_ref() else {
                        return Err(self.fail(Error::Protocol("SASLFinal before SASL".into())));
                    };
                    let server_final = String::from_utf8(data)
                        .map_err(|_| Error::Protocol("SCRAM's message is not UTF-8".into()))?;
                    client.verify(&server_final).map_err(|_| {
                        Error::Auth(
                            "the server's SCRAM signature is wrong: it does not know the password"
                                .into(),
                        )
                    })?;
                    proved = true;
                }
                Backend::Auth(Auth::Other(n)) => {
                    let what = match n {
                        2 => "Kerberos V5",
                        6 => "SCM credentials",
                        7 | 8 => "GSSAPI",
                        9 => "SSPI",
                        _ => "an unknown method",
                    };
                    return Err(self.fail(Error::Auth(format!(
                        "the server asks for {what} ({n}), which this client does not speak"
                    ))));
                }
                Backend::Error(e) => {
                    self.broken = true;
                    return Err(Error::Server(e));
                }
                // Only answers a request for a newer minor version or for
                // protocol options; 3.0 asks for neither.
                Backend::NegotiateProtocolVersion { .. } => {}
                m => return Err(self.unexpected(&m, "logging in")),
            }
        }
        let mut key = None;
        loop {
            match self.read()? {
                Backend::KeyData { pid, key: k } => key = Some((pid, k)),
                Backend::ReadyForQuery(s) => {
                    self.set_status(s)?;
                    return Ok(key);
                }
                Backend::Error(e) => {
                    self.broken = true;
                    return Err(Error::Server(e));
                }
                Backend::NegotiateProtocolVersion { .. } => {}
                m => return Err(self.unexpected(&m, "starting the session")),
            }
        }
    }

    /// Checks the pinned settings the server reports, and sets again
    /// those it does not have (a connection pooler may drop startup
    /// parameters) — unless [`Config::settings`] chose them.
    fn check_pins(&mut self, config: &Config) -> Result<()> {
        let mut set = String::new();
        for &(name, want) in PINNED {
            if config
                .settings
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                continue;
            }
            let Some(have) = self.params.get(name) else {
                continue;
            };
            let ok = match name {
                "DateStyle" => have.starts_with("ISO"),
                "client_encoding" => {
                    have.eq_ignore_ascii_case("UTF8") || have.eq_ignore_ascii_case("UTF-8")
                }
                _ => have.eq_ignore_ascii_case(want),
            };
            if !ok {
                set.push_str(&format!(
                    "SET {name} = {};",
                    crate::quote::quote_literal(want)
                ));
            }
        }
        if !set.is_empty() {
            self.simple_query(&set)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------- I/O

    /// Appends messages to the output; nothing of them if one fails.
    fn encode(&mut self, f: impl FnOnce(&mut Vec<u8>) -> Result<(), proto::HasNul>) -> Result<()> {
        let at = self.out.len();
        f(&mut self.out).map_err(|e| {
            self.out.truncate(at);
            Error::from(e)
        })
    }

    fn check(&self) -> Result<()> {
        if self.broken {
            Err(Error::Broken)
        } else {
            Ok(())
        }
    }

    /// Marks the connection failed: it is not used again.  A statement the
    /// server may still run is cancelled when the failure was a wait run
    /// out.
    fn fail(&mut self, e: Error) -> Error {
        if !self.broken {
            self.broken = true;
            if matches!(e, Error::Timeout)
                && self.deadline.is_none()
                && let Some(t) = &self.cancel
            {
                let _ = t.cancel();
            }
            let _ = self.socket.shutdown(Shutdown::Both);
        }
        e
    }

    fn unexpected(&mut self, m: &Backend, when: &str) -> Error {
        let name = format!("{m:?}");
        let name = name
            .split(['(', ' ', '{'])
            .next()
            .unwrap_or("?")
            .to_string();
        self.fail(Error::Protocol(format!("unexpected {name} while {when}")))
    }

    /// Sends what is in the output.
    fn send(&mut self) -> Result<()> {
        if self.broken {
            self.out.clear();
            return Err(Error::Broken);
        }
        let s = self.conn.get_mut();
        let r = s.write_all(&self.out).and_then(|()| s.flush());
        self.out.clear();
        r.map_err(|e| self.fail(io_error(e)))
    }

    /// The next message, the asynchronous ones (`ParameterStatus`,
    /// `NoticeResponse`, `NotificationResponse`) taken care of on the way.
    fn read(&mut self) -> Result<Backend> {
        loop {
            self.check()?;
            if let Some(d) = self.deadline {
                let Some(left) = d
                    .checked_duration_since(Instant::now())
                    .filter(|l| !l.is_zero())
                else {
                    return Err(self.fail(Error::Timeout));
                };
                if let Err(e) = self.socket.set_read_timeout(Some(left)) {
                    return Err(self.fail(Error::Io(e)));
                }
            }
            let mut head = [0u8; 5];
            if let Err(e) = self.conn.read_exact(&mut head) {
                return Err(self.fail(io_error(e)));
            }
            let len = u32::from_be_bytes(head[1..5].try_into().expect("4 bytes")) as usize;
            if !(4..=proto::MAX_MESSAGE).contains(&len) {
                return Err(self.fail(Error::Protocol(format!("a message of length {len}"))));
            }
            let mut body = vec![0u8; len - 4];
            if let Err(e) = self.conn.read_exact(&mut body) {
                return Err(self.fail(io_error(e)));
            }
            let m = match proto::decode(head[0], body) {
                Ok(m) => m,
                Err(e) => return Err(self.fail(Error::Protocol(e))),
            };
            match m {
                Backend::ParameterStatus { name, value } => {
                    self.params.insert(name, value);
                }
                Backend::Notice(n) => {
                    if let Some(h) = self.notices.as_mut() {
                        h(&n);
                    }
                }
                Backend::Notification => {}
                Backend::Error(e) if matches!(e.severity.as_str(), "FATAL" | "PANIC") => {
                    // The server ends the session after it.
                    self.fail(Error::Closed);
                    return Err(Error::Server(e));
                }
                m => return Ok(m),
            }
        }
    }

    fn set_status(&mut self, s: u8) -> Result<()> {
        self.status = match s {
            b'I' => TxStatus::Idle,
            b'T' => TxStatus::InTransaction,
            b'E' => TxStatus::Failed,
            c => {
                return Err(self.fail(Error::Protocol(format!(
                    "a transaction status {:?}",
                    c as char
                ))));
            }
        };
        Ok(())
    }

    /// Sends `Sync` and reads to `ReadyForQuery`, dropping what comes
    /// before (the rest of an abandoned portal's rows, an error's echo).
    fn sync_and_drain(&mut self) -> Result<()> {
        proto::sync(&mut self.out);
        self.send()?;
        self.drain()
    }

    fn drain(&mut self) -> Result<()> {
        loop {
            match self.read()? {
                Backend::ReadyForQuery(s) => return self.set_status(s),
                Backend::CopyIn => {
                    self.encode(|b| proto::copy_fail(b, "not taken by this client"))?;
                    self.send()?;
                }
                Backend::CopyBoth => {
                    return Err(self.fail(Error::Protocol("COPY BOTH is not supported".into())));
                }
                _ => {}
            }
        }
    }

    /// Reads a simple or extended query's answer to `ReadyForQuery`: a
    /// result per statement, or the first error.
    fn collect(&mut self) -> Result<Vec<QueryResult>> {
        let mut results = Vec::new();
        let mut columns: Arc<[Column]> = Arc::from(Vec::new());
        let mut rows = Vec::new();
        let mut error: Option<Error> = None;
        loop {
            match self.read()? {
                Backend::ParseComplete
                | Backend::BindComplete
                | Backend::NoData
                | Backend::CloseComplete
                | Backend::ParameterDescription(_)
                | Backend::EmptyQuery
                | Backend::CopyDone => {}
                Backend::RowDescription(c) => {
                    columns = c.into();
                    rows = Vec::new();
                }
                Backend::DataRow(r) => rows.push(r),
                Backend::CommandComplete(tag) => results.push(QueryResult {
                    columns: std::mem::replace(&mut columns, Arc::from(Vec::new())),
                    rows: std::mem::take(&mut rows),
                    tag,
                }),
                Backend::PortalSuspended => {}
                Backend::Error(e) => {
                    error.get_or_insert(Error::Server(e));
                }
                Backend::CopyOut { .. } | Backend::CopyData(_) => {
                    error.get_or_insert(Error::Argument(
                        "COPY … TO STDOUT is read with copy_out".into(),
                    ));
                }
                Backend::CopyIn => {
                    error.get_or_insert(Error::Argument(
                        "COPY … FROM STDIN is not supported".into(),
                    ));
                    self.encode(|b| proto::copy_fail(b, "not supported by this client"))?;
                    self.send()?;
                }
                Backend::ReadyForQuery(s) => {
                    self.set_status(s)?;
                    return match error {
                        Some(e) => Err(e),
                        None => Ok(results),
                    };
                }
                m => return Err(self.unexpected(&m, "reading a query's answer")),
            }
        }
    }

    // ----------------------------------------------------------- queries

    /// Runs `sql` — one statement or several, separated by `;` — by the
    /// simple query protocol: a result per statement.  Several run in one
    /// implicit transaction unless they say otherwise.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.check()?;
        self.encode(|b| proto::query(b, sql))?;
        self.send()?;
        self.collect()
    }

    /// Runs `sql` (the simple protocol): the rows the last statement
    /// affected or returned.
    pub fn execute(&mut self, sql: &str) -> Result<u64> {
        Ok(self
            .simple_query(sql)?
            .last()
            .and_then(QueryResult::rows_affected)
            .unwrap_or(0))
    }

    /// Runs one statement by the extended protocol, its parameters (`$1`,
    /// `$2`, …) given as text (`None`: NULL), their types inferred by the
    /// server: all its rows.
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<QueryResult> {
        self.query_typed(sql, &[], params)
    }

    /// [`query`](Self::query) with the parameters' type OIDs given (0, or
    /// fewer than the parameters: the server infers the rest).
    pub fn query_typed(
        &mut self,
        sql: &str,
        types: &[u32],
        params: &[Option<&str>],
    ) -> Result<QueryResult> {
        self.check()?;
        check_params(types, params)?;
        self.encode(|b| {
            proto::parse(b, "", sql, types)?;
            proto::bind(b, "", "", params)?;
            proto::describe(b, b'P', "")?;
            proto::execute(b, "", 0)?;
            proto::sync(b);
            Ok(())
        })?;
        self.send()?;
        let mut results = self.collect()?;
        Ok(results.pop().unwrap_or_default())
    }

    /// What `sql` takes and returns, without running it: its parameters'
    /// type OIDs and its result columns (none for a statement without
    /// rows).
    pub fn describe(&mut self, sql: &str) -> Result<(Vec<u32>, Vec<Column>)> {
        self.check()?;
        self.encode(|b| {
            proto::parse(b, "", sql, &[])?;
            proto::describe(b, b'S', "")?;
            proto::sync(b);
            Ok(())
        })?;
        self.send()?;
        let mut params = Vec::new();
        let mut columns = Vec::new();
        let mut error = None;
        loop {
            match self.read()? {
                Backend::ParseComplete | Backend::NoData => {}
                Backend::ParameterDescription(p) => params = p,
                Backend::RowDescription(c) => columns = c,
                Backend::Error(e) => {
                    error.get_or_insert(e);
                }
                Backend::ReadyForQuery(s) => {
                    self.set_status(s)?;
                    return match error {
                        Some(e) => Err(Error::Server(e)),
                        None => Ok((params, columns)),
                    };
                }
                m => return Err(self.unexpected(&m, "describing a statement")),
            }
        }
    }

    /// Runs one statement by the extended protocol and reads its rows
    /// `fetch_size` at a time (the portal's row limit): the next batch is
    /// asked for only when the last is used up, so a large result never
    /// sits whole in memory.  Outside a transaction block the portal
    /// lives until its last row (or the stream's drop).
    pub fn query_iter(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        fetch_size: usize,
    ) -> Result<RowStream<'_>> {
        self.check()?;
        check_params(&[], params)?;
        let fetch = fetch_size.clamp(1, i32::MAX as usize) as i32;
        self.encode(|b| {
            proto::parse(b, "", sql, &[])?;
            proto::bind(b, "", "", params)?;
            proto::describe(b, b'P', "")?;
            proto::execute(b, "", fetch)?;
            // Flush, not Sync: Sync would end the implicit transaction,
            // and the portal with it.
            proto::flush(b);
            Ok(())
        })?;
        self.send()?;
        let columns: Arc<[Column]> = loop {
            match self.read()? {
                Backend::ParseComplete | Backend::BindComplete => {}
                Backend::RowDescription(c) => break c.into(),
                Backend::NoData => break Arc::from(Vec::new()),
                Backend::Error(e) => {
                    self.sync_and_drain()?;
                    return Err(Error::Server(e));
                }
                m => return Err(self.unexpected(&m, "starting a portal")),
            }
        };
        Ok(RowStream {
            client: self,
            columns,
            fetch,
            executing: true,
            done: false,
            buffer: std::collections::VecDeque::new(),
            tag: None,
            fetched: 0,
        })
    }

    /// Runs `sql` — `COPY (query) TO STDOUT` or `COPY table TO STDOUT`, in
    /// text format — handing each chunk of data to `on_data` as it
    /// arrives (PostgreSQL sends a row a chunk): the bulk read, no row
    /// held longer than its callback.  The rows copied.
    ///
    /// When `on_data` fails, the statement is cancelled on the server, the
    /// rest of its data read and dropped, and the callback's error
    /// returned ([`Error::Callback`]).
    pub fn copy_out<F, E>(&mut self, sql: &str, mut on_data: F) -> Result<u64>
    where
        F: FnMut(&[u8]) -> Result<(), E>,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.check()?;
        self.encode(|b| proto::query(b, sql))?;
        self.send()?;
        let mut own: Option<Error> = None;
        let mut server: Option<Box<ServerError>> = None;
        let mut copied = 0;
        loop {
            match self.read()? {
                Backend::CopyOut { format } => {
                    if format != 0 && own.is_none() {
                        own = Some(Error::Argument("binary COPY: only text is read".into()));
                        self.cancel_quietly();
                    }
                }
                Backend::CopyData(d) => {
                    if own.is_none()
                        && let Err(e) = on_data(&d)
                    {
                        own = Some(Error::Callback(e.into()));
                        self.cancel_quietly();
                    }
                }
                Backend::CopyDone | Backend::EmptyQuery => {}
                Backend::CommandComplete(tag) => {
                    if tag.starts_with("COPY") {
                        copied += rows_of_tag(&tag).unwrap_or(0);
                    }
                }
                Backend::RowDescription(_) | Backend::DataRow(_) => {
                    own.get_or_insert(Error::Argument(
                        "copy_out runs COPY … TO STDOUT; this statement returns rows".into(),
                    ));
                }
                Backend::CopyIn => {
                    own.get_or_insert(Error::Argument("COPY … FROM STDIN is not supported".into()));
                    self.encode(|b| proto::copy_fail(b, "not supported by this client"))?;
                    self.send()?;
                }
                Backend::Error(e) => {
                    server.get_or_insert(e);
                }
                Backend::ReadyForQuery(s) => {
                    self.set_status(s)?;
                    break;
                }
                m => return Err(self.unexpected(&m, "reading COPY's data")),
            }
        }
        // The callback's error first: the server's is then the cancel's.
        if let Some(e) = own {
            return Err(e);
        }
        if let Some(e) = server {
            return Err(Error::Server(e));
        }
        Ok(copied)
    }

    /// [`copy_out`](Self::copy_out) with each line read as a row
    /// ([`parse_copy_text_line`]): `on_row` gets each column's text.
    pub fn copy_out_rows<F, E>(&mut self, sql: &str, mut on_row: F) -> Result<u64>
    where
        F: FnMut(Row) -> Result<(), E>,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let mut lines = copy::Lines::default();
        let mut each = |line: &[u8]| -> Result<()> {
            let row = parse_copy_text_line(line)?;
            on_row(row).map_err(|e| Error::Callback(e.into()))
        };
        let unwrap = |e: Error| match e {
            Error::Callback(b) => match b.downcast::<Error>() {
                Ok(inner) => *inner,
                Err(b) => Error::Callback(b),
            },
            e => e,
        };
        let n = self
            .copy_out(sql, |chunk| lines.feed(chunk, &mut each))
            .map_err(unwrap)?;
        lines.finish(&mut each)?;
        Ok(n)
    }

    fn cancel_quietly(&mut self) {
        if let Some(t) = &self.cancel {
            let _ = t.cancel();
        }
    }

    // ------------------------------------------------------ transactions

    /// `BEGIN` at `isolation`, `READ ONLY` or `READ WRITE`.
    pub fn begin(&mut self, isolation: Isolation, read_only: bool) -> Result<()> {
        self.simple_query(&format!(
            "BEGIN ISOLATION LEVEL {} {}",
            isolation.sql(),
            if read_only { "READ ONLY" } else { "READ WRITE" }
        ))?;
        Ok(())
    }

    /// `COMMIT`; [`Error::RolledBack`] if the transaction had failed.
    pub fn commit(&mut self) -> Result<()> {
        let r = self.simple_query("COMMIT")?;
        if r.last().is_some_and(|r| r.tag == "ROLLBACK") {
            return Err(Error::RolledBack);
        }
        Ok(())
    }

    /// `ROLLBACK`.
    pub fn rollback(&mut self) -> Result<()> {
        self.simple_query("ROLLBACK")?;
        Ok(())
    }

    /// `SAVEPOINT name`.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.simple_query(&format!("SAVEPOINT {}", crate::quote::quote_ident(name)))?;
        Ok(())
    }

    /// `RELEASE SAVEPOINT name`.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.simple_query(&format!(
            "RELEASE SAVEPOINT {}",
            crate::quote::quote_ident(name)
        ))?;
        Ok(())
    }

    /// `ROLLBACK TO SAVEPOINT name`.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        self.simple_query(&format!(
            "ROLLBACK TO SAVEPOINT {}",
            crate::quote::quote_ident(name)
        ))?;
        Ok(())
    }

    /// Exports the transaction's snapshot (`pg_export_snapshot()`): its
    /// id, which other connections import ([`set_snapshot`](Self::set_snapshot))
    /// to see exactly what this one sees — parallel readers of one state.
    /// It lives while this transaction does; the transaction should be
    /// `REPEATABLE READ` or `SERIALIZABLE`, so the snapshot is its own.
    pub fn export_snapshot(&mut self) -> Result<String> {
        if self.status != TxStatus::InTransaction {
            return Err(Error::Argument(
                "a snapshot is exported from within a transaction (begin first)".into(),
            ));
        }
        let r = self.query("SELECT pg_catalog.pg_export_snapshot()", &[])?;
        r.rows
            .first()
            .and_then(|row| row.first().cloned().flatten())
            .ok_or_else(|| Error::Protocol("pg_export_snapshot() returned nothing".into()))
    }

    /// `SET TRANSACTION SNAPSHOT id`: this transaction sees what the one
    /// that exported `id` sees.  Must come first in a `REPEATABLE READ` or
    /// `SERIALIZABLE` transaction, before any query.
    pub fn set_snapshot(&mut self, id: &str) -> Result<()> {
        self.simple_query(&format!(
            "SET TRANSACTION SNAPSHOT {}",
            crate::quote::quote_literal(id)
        ))?;
        Ok(())
    }

    /// `BEGIN … READ ONLY` at `isolation` (`RepeatableRead` or
    /// `Serializable`) and the snapshot `id` imported.
    pub fn begin_with_snapshot(&mut self, isolation: Isolation, id: &str) -> Result<()> {
        self.begin(isolation, true)?;
        if let Err(e) = self.set_snapshot(id) {
            let _ = self.rollback();
            return Err(e);
        }
        Ok(())
    }

    // ------------------------------------------------------------ state

    /// The transaction state the server last reported.
    pub fn transaction_status(&self) -> TxStatus {
        self.status
    }

    /// A parameter the server reported (`server_version`, `TimeZone`,
    /// `integer_datetimes`, …).
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }

    /// Whether the connection is over TLS.
    pub fn encrypted(&self) -> bool {
        self.encrypted
    }

    /// The server's version (`server_version`).
    pub fn server_version(&self) -> Option<&str> {
        self.parameter("server_version")
    }

    /// What cancels this connection's statements from elsewhere (`None`:
    /// the server gave no key).
    pub fn cancel_token(&self) -> Option<CancelToken> {
        self.cancel.clone()
    }

    /// Whether the connection failed and is not used again.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Calls `f` with each notice the server sends (`NOTICE`, `WARNING`,
    /// …); without one they are dropped.
    pub fn set_notice_handler(&mut self, f: impl FnMut(&ServerError) + Send + 'static) {
        self.notices = Some(Box::new(f));
    }

    /// How long one read may wait from now on.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.read_timeout = timeout;
        self.socket
            .set_read_timeout(Some(timeout))
            .map_err(Error::Io)
    }

    /// The read timeout.
    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    /// Ends the session (`Terminate`) and closes the connection.
    pub fn close(mut self) {
        self.terminate();
    }

    fn terminate(&mut self) {
        if !self.broken {
            proto::terminate(&mut self.out);
            let _ = self.send();
            self.broken = true;
        }
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// A statement's rows, fetched a batch at a time ([`Client::query_iter`]):
/// an iterator of rows, or [`next_batch`](Self::next_batch) for whole
/// batches.  Dropped before its end, it closes the portal (the connection
/// stays usable).
pub struct RowStream<'c> {
    client: &'c mut Client,
    columns: Arc<[Column]>,
    fetch: i32,
    /// An `Execute` is out and its answer not yet read.
    executing: bool,
    done: bool,
    buffer: std::collections::VecDeque<Row>,
    tag: Option<String>,
    fetched: u64,
}

impl fmt::Debug for RowStream<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowStream")
            .field("columns", &self.columns)
            .field("fetch", &self.fetch)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl RowStream<'_> {
    /// The result's columns.
    pub fn columns(&self) -> &Arc<[Column]> {
        &self.columns
    }

    /// The command tag, once the last row was read.  It counts the rows
    /// of the last batch only (each `Execute` is tagged on its own); the
    /// whole count is [`rows_fetched`](Self::rows_fetched).
    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    /// The rows fetched from the server so far.
    pub fn rows_fetched(&self) -> u64 {
        self.fetched
    }

    /// The next batch: up to `fetch_size` rows (`None`: no more).  Rows the
    /// iterator buffered come first.
    pub fn next_batch(&mut self) -> Result<Option<Vec<Row>>> {
        if !self.buffer.is_empty() {
            return Ok(Some(self.buffer.drain(..).collect()));
        }
        if self.done {
            return Ok(None);
        }
        if !self.executing {
            let fetch = self.fetch;
            self.client.encode(|b| {
                proto::execute(b, "", fetch)?;
                proto::flush(b);
                Ok(())
            })?;
            if let Err(e) = self.client.send() {
                self.done = true;
                return Err(e);
            }
            self.executing = true;
        }
        let mut rows = Vec::new();
        loop {
            let m = match self.client.read() {
                Ok(m) => m,
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            };
            match m {
                Backend::DataRow(r) => {
                    self.fetched += 1;
                    rows.push(r);
                }
                Backend::PortalSuspended => {
                    self.executing = false;
                    return Ok(Some(rows));
                }
                Backend::CommandComplete(tag) => {
                    self.tag = Some(tag);
                    self.finish()?;
                    return Ok((!rows.is_empty()).then_some(rows));
                }
                Backend::EmptyQuery => {
                    self.finish()?;
                    return Ok(None);
                }
                Backend::Error(e) => {
                    self.done = true;
                    self.executing = false;
                    self.client.sync_and_drain()?;
                    return Err(Error::Server(e));
                }
                m => {
                    self.done = true;
                    return Err(self.client.unexpected(&m, "fetching rows"));
                }
            }
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.done = true;
        self.executing = false;
        self.client.sync_and_drain()
    }
}

impl Iterator for RowStream<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        if let Some(r) = self.buffer.pop_front() {
            return Some(Ok(r));
        }
        match self.next_batch() {
            Ok(Some(rows)) => {
                self.buffer = rows.into();
                self.buffer.pop_front().map(Ok).or_else(|| self.next())
            }
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

impl Drop for RowStream<'_> {
    fn drop(&mut self) {
        if !self.done && !self.client.broken {
            self.done = true;
            // Sync ends the portal (and an implicit transaction); what an
            // Execute still out sends first is read and dropped.
            let _ = self.client.sync_and_drain();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_answer() {
        // 'md5' || md5(md5('secret' || 'alice') || 'salt'), computed apart.
        assert_eq!(
            md5_password("alice", "secret", *b"salt"),
            "md5986e2194384c07f4fd1df4b1351b3e68"
        );
    }

    #[test]
    fn tags() {
        assert_eq!(rows_of_tag("INSERT 0 5"), Some(5));
        assert_eq!(rows_of_tag("SELECT 3"), Some(3));
        assert_eq!(rows_of_tag("COPY 10"), Some(10));
        assert_eq!(rows_of_tag("BEGIN"), None);
        assert_eq!(rows_of_tag("CREATE TABLE"), None);
    }

    #[test]
    fn clients_and_tokens_move_between_threads() {
        fn send<T: Send>() {}
        fn shared<T: Send + Sync>() {}
        send::<Client>();
        shared::<CancelToken>();
        shared::<Error>();
        assert!(check_params(&[], &vec![None; MAX_PARAMS + 1]).is_err());
    }

    #[test]
    fn ssl_modes() {
        assert_eq!("disable".parse::<SslMode>(), Ok(SslMode::Disable));
        assert_eq!("verify-full".parse::<SslMode>(), Ok(SslMode::VerifyFull));
        assert!("sometimes".parse::<SslMode>().is_err());
    }

    #[test]
    fn nonces_are_printable_and_differ() {
        let a = nonce().unwrap();
        let b = nonce().unwrap();
        assert_ne!(a, b);
        assert!(!a.contains(','));
    }

    /// A canned server: the SCRAM exchange of RFC 7677's example, with a
    /// server that knows the verifier (nucleus's own `ScramServer`), so the
    /// client's messages and its check of the server's proof are wired
    /// right.  The bytes go through the protocol's framing both ways.
    #[test]
    fn scram_login_against_a_canned_server() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let read_startup = |s: &mut TcpStream| {
                let mut len = [0u8; 4];
                s.read_exact(&mut len).unwrap();
                let mut body = vec![0u8; u32::from_be_bytes(len) as usize - 4];
                s.read_exact(&mut body).unwrap();
                body
            };
            let read_msg = |s: &mut TcpStream| {
                let mut head = [0u8; 5];
                s.read_exact(&mut head).unwrap();
                let mut body =
                    vec![0u8; u32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
                s.read_exact(&mut body).unwrap();
                (head[0], body)
            };
            let send = |s: &mut TcpStream, tag: u8, body: &[u8]| {
                let mut m = vec![tag];
                m.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                m.extend_from_slice(body);
                s.write_all(&m).unwrap();
            };
            let startup = read_startup(&mut s);
            let text = String::from_utf8_lossy(&startup).to_string();
            assert!(text.contains("application_name\0nucleus\0"), "{text:?}");
            assert!(text.contains("TimeZone\0UTC\0"));
            assert!(text.contains("search_path\0pg_catalog\0"));
            send(&mut s, b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0");
            let (tag, body) = read_msg(&mut s);
            assert_eq!(tag, b'p');
            let mech_end = body.iter().position(|&c| c == 0).unwrap();
            assert_eq!(&body[..mech_end], b"SCRAM-SHA-256");
            let first = String::from_utf8(body[mech_end + 5..].to_vec()).unwrap();
            assert!(first.starts_with("n,,n=,r="), "{first}");
            let verifier = nucleus_crypto::ScramVerifier::new("pencil", b"salty", 4096);
            let mut scram =
                nucleus_crypto::ScramServer::new(Some(verifier), b"fake", "servernonce");
            let server_first = scram.first(&first).unwrap();
            let mut b = 11u32.to_be_bytes().to_vec();
            b.extend_from_slice(server_first.as_bytes());
            send(&mut s, b'R', &b);
            let (tag, body) = read_msg(&mut s);
            assert_eq!(tag, b'p');
            let server_final = scram.finish(std::str::from_utf8(&body).unwrap()).unwrap();
            let mut b = 12u32.to_be_bytes().to_vec();
            b.extend_from_slice(server_final.as_bytes());
            send(&mut s, b'R', &b);
            send(&mut s, b'R', &0u32.to_be_bytes());
            send(&mut s, b'K', &[0, 0, 0, 42, 1, 2, 3, 4]);
            for (k, v) in [
                ("client_encoding", "UTF8"),
                ("DateStyle", "ISO, MDY"),
                ("TimeZone", "UTC"),
                ("IntervalStyle", "postgres"),
                ("standard_conforming_strings", "on"),
                ("server_version", "18.1"),
            ] {
                send(&mut s, b'S', format!("{k}\0{v}\0").as_bytes());
            }
            send(&mut s, b'Z', b"I");
            // One simple query: SELECT 1.
            let (tag, body) = read_msg(&mut s);
            assert_eq!((tag, body.as_slice()), (b'Q', b"SELECT 1\0".as_slice()));
            let mut t = vec![0, 1];
            t.extend_from_slice(b"one\0");
            t.extend_from_slice(&[0; 6]);
            t.extend_from_slice(&23u32.to_be_bytes());
            t.extend_from_slice(&4i16.to_be_bytes());
            t.extend_from_slice(&(-1i32).to_be_bytes());
            t.extend_from_slice(&0i16.to_be_bytes());
            send(&mut s, b'T', &t);
            send(&mut s, b'D', b"\0\x01\0\0\0\x011");
            send(&mut s, b'C', b"SELECT 1\0");
            send(&mut s, b'Z', b"I");
            let (tag, _) = read_msg(&mut s);
            assert_eq!(tag, b'X');
        });
        let config = Config {
            port,
            user: "user".into(),
            password: Some("pencil".into()),
            sslmode: SslMode::Disable,
            ..Config::default()
        };
        let mut c = Client::connect(&config).unwrap();
        assert_eq!(c.server_version(), Some("18.1"));
        assert_eq!(c.cancel_token().unwrap().process_id(), 42);
        let r = c.simple_query("SELECT 1").unwrap();
        assert_eq!(r[0].columns[0].name, "one");
        assert_eq!(r[0].rows, vec![vec![Some("1".to_string())]]);
        c.close();
        server.join().unwrap();
    }

    /// A server whose SCRAM proof is wrong is refused: it does not know
    /// the password.
    #[test]
    fn scram_refuses_a_server_without_the_verifier() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).unwrap();
            let send = |s: &mut TcpStream, tag: u8, body: &[u8]| {
                let mut m = vec![tag];
                m.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                m.extend_from_slice(body);
                s.write_all(&m).unwrap();
            };
            send(&mut s, b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0");
            let n = s.read(&mut buf).unwrap();
            let body = &buf[5..n];
            let mech_end = body.iter().position(|&c| c == 0).unwrap();
            let first = String::from_utf8(body[mech_end + 5..].to_vec()).unwrap();
            let nonce = first.split("r=").nth(1).unwrap().to_string();
            let server_first = format!(
                "r={nonce}srv,s={},i=4096",
                nucleus_crypto::base64_encode(b"salt")
            );
            let mut b = 11u32.to_be_bytes().to_vec();
            b.extend_from_slice(server_first.as_bytes());
            send(&mut s, b'R', &b);
            let _ = s.read(&mut buf).unwrap();
            let mut b = 12u32.to_be_bytes().to_vec();
            b.extend_from_slice(
                format!("v={}", nucleus_crypto::base64_encode(&[0u8; 32])).as_bytes(),
            );
            send(&mut s, b'R', &b);
            let _ = s.read(&mut buf);
        });
        let config = Config {
            port,
            password: Some("pencil".into()),
            sslmode: SslMode::Disable,
            ..Config::default()
        };
        let e = Client::connect(&config).unwrap_err();
        assert!(matches!(e, Error::Auth(_)), "{e}");
        server.join().unwrap();
    }
}
