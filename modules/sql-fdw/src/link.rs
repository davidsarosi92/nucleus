// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! How another system's server is reached: where, as whom, and how the
//! link to it is secured — the option `tls`, the same for all of them.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use nucleus_client::{Check, MakeTls, Progress, Secured, Step, Tls};
use nucleus_sql::ext::foreign::{Context, Options};
use nucleus_sql::ext::{DataType, Error, Result, Row};

/// The option `tls`: how the link is secured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Secure {
    /// Encrypted, the server's certificate checked: the default.
    Verify,
    /// Encrypted for whoever answers; an administrator's to say.
    Unverified,
    /// Not encrypted; an administrator's to say.
    Off,
    /// To this machine, nothing said: encrypted where the server offers
    /// it, nothing leaves the machine.
    Here,
}

/// Whether the server is on this machine.
pub fn here(o: &Options) -> bool {
    o.get("host").is_none_or(nucleus_client::is_loopback)
}

/// What `tls` says.
pub fn secure(o: &Options) -> Result<Secure> {
    let checked = o.get("tls_ca").is_some() || o.get("tls_pin").is_some();
    let s = match o.get("tls") {
        Some("verify") => Secure::Verify,
        Some("unverified") => Secure::Unverified,
        Some("off") => Secure::Off,
        Some(other) => {
            return Err(Error::invalid_parameter(format!(
                "option tls: \"{other}\" is not verify, unverified or off"
            )));
        }
        None if here(o) && !checked => Secure::Here,
        None => Secure::Verify,
    };
    if checked && s != Secure::Verify {
        return Err(Error::invalid_parameter(
            "tls_ca and tls_pin check the certificate: with tls 'verify' alone",
        ));
    }
    Ok(s)
}

/// How what goes to the server is secured, as `nc_catalog.foreign_servers`
/// shows it.
pub fn secured(o: &Options) -> &'static str {
    match secure(o) {
        Err(_) => "refused",
        Ok(Secure::Verify) if o.get("tls_pin").is_some() => "pinned",
        Ok(Secure::Verify) => "verified",
        Ok(Secure::Unverified) => "unverified",
        Ok(Secure::Off) => "none",
        Ok(Secure::Here) => "local",
    }
}

/// Refuses who is not an administrator less than a checked link to another
/// machine.
pub fn check_server(o: &Options, admin: bool) -> Result<()> {
    let s = secure(o)?;
    if !admin && matches!(s, Secure::Unverified | Secure::Off) && !here(o) {
        return Err(Error::insufficient_privilege(format!(
            "tls '{}' to another machine: only an administrator may ask for less than verify",
            o.get("tls").unwrap_or_default()
        ))
        .with_hint(
            "For a certificate of your own authority or making: tls_ca '<its PEM>' or \
             tls_pin '<its SHA-256>'.",
        ));
    }
    Ok(())
}

/// Whether a link is encrypted from its first byte, where the port says
/// so: as `tls` asks for it.  (To this machine, nothing said, it is not.)
pub fn encrypted(o: &Options) -> bool {
    matches!(secure(o), Ok(Secure::Verify | Secure::Unverified))
}

/// What makes the encryption of a link: a module's (`nucleus-tls-client`),
/// so that this crate carries no TLS library.
#[derive(Clone, Default)]
pub struct Encryption {
    /// Makes one that checks the certificate so.
    pub verified: Option<Arc<MakeTls>>,
    /// One that checks nothing.
    pub unverified: Option<Arc<dyn Tls>>,
}

/// How a link is to be encrypted.
#[derive(Clone, Debug)]
pub enum Encrypt {
    /// Not at all.
    No,
    /// Where the server offers it.
    IfOffered(Arc<dyn Tls>),
    /// Or no link.
    Must(Arc<dyn Tls>),
}

/// A server to connect to.
pub struct Target {
    /// Its host, as written: the name its certificate is checked for.
    pub host: String,
    /// Its port.
    pub port: u16,
    /// The database.
    pub database: Option<String>,
    /// Who logs in.
    pub user: String,
    /// The password.
    pub password: Option<String>,
    /// How the link is encrypted.
    pub encrypt: Encrypt,
    /// Whether whoever answers is known to be the server meant (its
    /// certificate checked, or on this machine): only then may a password
    /// be shown to it as it is.
    pub known: bool,
    /// The addresses it was found to be allowed at (empty: any the name
    /// has).
    pub addresses: Vec<SocketAddr>,
    /// How long the connection may take.
    pub connect_timeout: Duration,
    /// How long an answer may take.
    pub read_timeout: Duration,
    /// Told the steps.
    pub progress: Arc<Progress>,
}

/// A server not reached, or no longer.
fn unreachable(what: String) -> Error {
    Error::with_state("08006", what)
}

fn io_error(what: &str, e: &io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            unreachable(format!("{what}: no answer in time"))
        }
        io::ErrorKind::UnexpectedEof => unreachable(format!("{what}: the connection was closed")),
        _ => unreachable(format!("{what}: {e}")),
    }
}

impl Target {
    /// `e`, which met this link, as an error.
    pub fn failed(&self, e: &io::Error) -> Error {
        io_error(&format!("{}:{}", self.host, self.port), e)
    }

    /// The TCP connection.
    pub fn tcp(&self) -> Result<TcpStream> {
        self.progress.at(Step::Name);
        let bare = self.host.trim_matches(['[', ']']);
        let addresses = match self.addresses.is_empty() {
            false => self.addresses.clone(),
            true => (bare, self.port)
                .to_socket_addrs()
                .map_err(|e| self.failed(&e))?
                .collect(),
        };
        self.progress.at(Step::Network);
        let mut failed = None;
        for a in &addresses {
            match TcpStream::connect_timeout(a, self.connect_timeout) {
                Ok(s) => {
                    s.set_nodelay(true)
                        .and_then(|()| s.set_read_timeout(Some(self.connect_timeout)))
                        .and_then(|()| s.set_write_timeout(Some(self.read_timeout)))
                        .map_err(|e| self.failed(&e))?;
                    return Ok(s);
                }
                Err(e) => failed = Some(e),
            }
        }
        Err(match failed {
            Some(e) => self.failed(&e),
            None => unreachable(format!("{}: the name has no address", self.host)),
        })
    }

    /// `tcp` encrypted by `tls`.
    pub fn encrypted(&self, tcp: TcpStream, tls: &dyn Tls) -> Result<Secured> {
        self.progress.at(Step::Tls);
        tls.connect(tcp, self.host.trim_matches(['[', ']']))
            .map_err(|e| self.not_encrypted(&e))
    }

    /// `e`, which met the link's encryption, as an error.
    pub fn not_encrypted(&self, e: &io::Error) -> Error {
        unreachable(format!("{}:{}: TLS: {e}", self.host, self.port))
    }
}

/// The port the options say, `default` where they do not.
pub fn port(o: &Options, default: u16) -> Result<u16> {
    Ok(o.number("port", 1..=65535)?.map_or(default, |p| p as u16))
}

/// The server's address as a URL, `scheme` its system's: what the
/// database's lists (`external_urls`) are asked about.
pub fn url(o: &Options, scheme: &str, default_port: u16) -> Option<String> {
    let host = o.get("host")?;
    let host = match host.contains(':') && !host.starts_with('[') {
        true => format!("[{host}]"),
        false => host.to_string(),
    };
    Some(format!(
        "{scheme}://{host}:{}/{}",
        port(o, default_port).unwrap_or(default_port),
        o.get("dbname").unwrap_or("")
    ))
}

/// The options there are, a server's, a mapping's and a table's.
const KNOWN: [&str; 12] = [
    "host",
    "port",
    "dbname",
    "tls",
    "tls_ca",
    "tls_pin",
    "connect_timeout",
    "user",
    "secret",
    "schema_name",
    "table_name",
    "table",
];

/// The options of a server's link, each alone wrong or right.
pub fn check(o: &Options, encryption: &Encryption) -> Result<()> {
    // (One misspelt would else be one not said: `tls`, of all.)
    if let Some((k, _)) = o.0.iter().find(|(k, _)| !KNOWN.contains(&k.as_str())) {
        return Err(
            Error::invalid_parameter(format!("option \"{k}\" is not known"))
                .with_hint(format!("There are: {}.", KNOWN.join(", "))),
        );
    }
    port(o, 1)?;
    o.number("connect_timeout", 1..=3600)?;
    if secure(o)? == Secure::Verify {
        verified(o, encryption)?;
    }
    Ok(())
}

fn verified(o: &Options, encryption: &Encryption) -> Result<Option<Arc<dyn Tls>>> {
    let check = Check::of(o.get("tls_ca"), o.get("tls_pin")).map_err(Error::invalid_parameter)?;
    encryption
        .verified
        .as_ref()
        .map(|make| {
            make(&check).map_err(|e| Error::invalid_parameter(format!("option tls_ca: {e}")))
        })
        .transpose()
}

/// The server of `o` for the read or write `cx`, its address one it may
/// reach: a private, loopback or link-local one only an administrator, or
/// where the database's lists name the server.
pub fn target(
    cx: &Context,
    o: &Options,
    scheme: &str,
    default_port: u16,
    encryption: &Encryption,
    progress: Arc<Progress>,
) -> Result<Target> {
    let host = o
        .get("host")
        .ok_or_else(|| Error::invalid_parameter("option host is required"))?
        .to_string();
    let port = port(o, default_port)?;
    let how = secure(o)?;
    let missing = || Error::feature("this server has no TLS module, which tls 'verify' needs");
    let encrypt = match how {
        Secure::Off => Encrypt::No,
        Secure::Here => match &encryption.unverified {
            Some(t) => Encrypt::IfOffered(Arc::clone(t)),
            None => Encrypt::No,
        },
        Secure::Unverified => Encrypt::Must(encryption.unverified.clone().ok_or_else(missing)?),
        Secure::Verify => Encrypt::Must(verified(o, encryption)?.ok_or_else(missing)?),
    };
    let url = url(o, scheme, default_port).unwrap_or_default();
    let mut addresses = Vec::new();
    if !cx.policy().private_addresses(&url) {
        // The connection goes to these, not to what a second look says.
        addresses = (host.trim_matches(['[', ']']), port)
            .to_socket_addrs()
            .map_err(|e| io_error(&host, &e))?
            .collect();
        if addresses.iter().any(|a| !nucleus_http::is_public(a.ip())) {
            return Err(Error::insufficient_privilege(format!(
                "{host} is a private, loopback or link-local address"
            ))
            .with_hint(format!(
                "an administrator lists the server: ALTER DATABASE nucleus SET external_urls = '{url}'"
            )));
        }
    }
    Ok(Target {
        host,
        port,
        database: o.get("dbname").map(str::to_string),
        user: o.get("user").unwrap_or("nucleus").to_string(),
        password: cx.secret().map(|s| s.expose().to_string()),
        encrypt,
        known: matches!(how, Secure::Verify | Secure::Here),
        addresses,
        connect_timeout: Duration::from_secs(o.number("connect_timeout", 1..=3600)?.unwrap_or(10)),
        read_timeout: cx
            .time_left()
            .unwrap_or(Duration::from_secs(300))
            .clamp(Duration::from_millis(100), Duration::from_secs(3600)),
        progress,
    })
}

fn no_transactions(savepoint: &str) -> Error {
    Error::internal(format!(
        "savepoint {savepoint} of a system without transactions"
    ))
}

/// A connection to a server, logged in, its session set so that values
/// come and go as the [`Dialect`](crate::Dialect) says.
pub trait Link: Send {
    /// The system and its release (`MySQL 8.4.3`).
    fn release(&self) -> String;

    /// Whether what goes over it is encrypted.
    fn encrypted(&self) -> bool;

    /// Begins a transaction: one snapshot for its reads.  (This, and what
    /// follows of transactions, only of a system that
    /// [has them](crate::Dialect::transactions).)
    fn begin(&mut self, read_only: bool) -> Result<()> {
        let _ = read_only;
        Ok(())
    }

    /// Commits it.  An error where it is no longer the one begun (a
    /// server may have ended it).
    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    /// Rolls it back.
    fn rollback(&mut self) -> Result<()> {
        Ok(())
    }

    /// Sets savepoint `name` (of letters, digits and `_`).
    fn savepoint(&mut self, name: &str) -> Result<()> {
        Err(no_transactions(name))
    }

    /// Back to savepoint `name`.
    fn rollback_to(&mut self, name: &str) -> Result<()> {
        Err(no_transactions(name))
    }

    /// Releases savepoint `name`.
    fn release_savepoint(&mut self, name: &str) -> Result<()> {
        Err(no_transactions(name))
    }

    /// Runs `sql`; the rows it changed.
    fn execute(&mut self, sql: &str) -> Result<u64>;

    /// Sends the query `sql`, whose rows [`row`](Self::row) then gives.
    fn query(&mut self, sql: &str) -> Result<()>;

    /// The next row of the query sent, its values of `types`; `None` after
    /// the last.
    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>>;

    /// The rows left are not wanted: makes the connection ready for the
    /// next statement, without reading a great many of them.
    fn abandon(&mut self) -> Result<()>;
}
