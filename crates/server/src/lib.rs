// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The nucleus server (PLAN.md §M12, §M14.7): front ends over
//! [`nucleus_sql::Session`], one thread per connection.
//!
//! - A front end is a [`FrontEnd`], run by [`serve_front_end`]; the built-in
//!   one is **the nucleus protocol** ([`Ncp`], `ncp`, DOCS §10, port
//!   20035): typed values exactly as stored, SQLSTATE errors, the
//!   transaction status.  nucleus's drivers and `ncsql` speak it.  Others
//!   are modules — PostgreSQL's protocol is `nucleus-pg-compat`
//!   (`modules/pg-compat`).
//! - Who may log in is an [`Authenticator`] ([`Password`], [`Trust`]).
//! - TLS is a module's [`Tls`] (`nucleus-tls`), in [`Config::tls`]; the
//!   front ends negotiate it ([`transport`]).

pub mod backups;
pub mod cluster;
pub mod clusterkv;
mod collect;
mod columnar;
pub mod deadline;
pub use deadline::LoginDeadline;
pub mod gone;
pub use gone::{ClientCheck, Peer};
pub mod keyfile;
pub mod keyring;
pub mod kvnode;
mod native;
pub mod replication;
pub mod subject_keyfile;
pub mod throttle;
pub mod transport;

pub use nucleus_sql::access::Identity;
pub use transport::{Secured, Stream, Tls, TlsInfo};

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use nucleus_kv::Kv;

/// The newest version of the nucleus protocol this server speaks.
pub use native::VERSION as PROTOCOL_VERSION;
pub use native::handle as handle_native;
pub use native::handle_carried as handle_native_carried;
pub use native::handle_carried_over as handle_native_carried_over;
pub use native::handle_in_process as handle_native_in_process;
pub use native::handle_stream as handle_native_stream;
pub use native::{Caller, Credential, Exchange, session_for, session_for_reusing, who};
/// SCRAM-SHA-256 (RFC 5802 / 7677), for front ends and their clients.
pub use nucleus_crypto::{ScramClient, ScramError, ScramServer};
/// A log line to stderr that never fails (for front-end modules).
pub use nucleus_platform::log;

/// The nucleus protocol's default port (`NC` in ASCII).
pub const DEFAULT_PORT: u16 = 20_035;

/// The user name a server accepts unless told otherwise.
pub const DEFAULT_USER: &str = "nucleus";
/// The password a server accepts unless told otherwise.
pub const DEFAULT_PASSWORD: &str = "nucleus";

/// Who may log in: an authentication method (PLAN.md principle 12; the
/// full set — roles, SCRAM, tokens, certificates — is §M14.25).
pub trait Authenticator: Send + Sync + std::fmt::Debug {
    /// How the server describes it at startup (`user nucleus`, `no
    /// authentication`).
    fn describe(&self) -> String;

    /// Whether a front end must ask the client for a password.
    fn wants_password(&self) -> bool;

    /// Whether `user` with `password` may log in to the database `kv` (a
    /// password sent in clear: `ncp` versions before 4).  An error: it
    /// could not tell (the catalog could not be read) — no refusal, so
    /// not counted against the user.
    fn accepts(&self, kv: &dyn Kv, user: &str, password: &str) -> nucleus_sql::Result<bool>;

    /// The SCRAM-SHA-256 verifier `user` logs in to `kv` with (`None`: it
    /// may not — an unknown user, no password, no `LOGIN`, expired; an
    /// error: it could not tell).
    fn verifier(
        &self,
        _kv: &dyn Kv,
        _user: &str,
    ) -> nucleus_sql::Result<Option<nucleus_crypto::ScramVerifier>> {
        Ok(None)
    }

    /// Whether `user` — the common name of a client certificate the TLS
    /// handshake verified, the same name the client logs in as — may log in
    /// without a password (mutual TLS); an error: it could not tell.
    fn accepts_certificate(&self, _kv: &dyn Kv, _user: &str) -> nucleus_sql::Result<bool> {
        Ok(false)
    }
}

/// Bearer tokens — OAuth 2.0 / OpenID Connect identity tokens (JWTs): a
/// module provides it (`nucleus-oidc`).  A client sends one through the
/// OAUTHBEARER mechanism instead of proving a password; the token names
/// the user, the roles granted for the session and the claims the session
/// sees (`current_setting('nucleus.claims.<name>')`).
pub trait Bearer: Send + Sync + std::fmt::Debug {
    /// How the server describes it at startup.
    fn describe(&self) -> String;

    /// Who `token` says its holder is, for the database `kv` — or why it
    /// is not accepted (expired, another issuer or audience, a bad
    /// signature, …).
    fn verify(&self, kv: &dyn Kv, token: &str) -> Result<Identity, String>;
}

/// A directory that checks passwords — LDAP: a module provides it
/// (`nucleus-ldap`).  It checks the password of a role that has none of
/// its own in the catalog (`CREATE USER alice` without `PASSWORD`), so the
/// server must receive the password: it asks for it only over TLS
/// (`PLAIN` on `ncp`, the cleartext method on the PostgreSQL protocol).
pub trait Directory: Send + Sync + std::fmt::Debug {
    /// How the server describes it at startup.
    fn describe(&self) -> String;

    /// Whether `user`'s password is `password` (never for an empty one),
    /// or why it could not tell.
    fn check(&self, user: &str, password: &str) -> Result<bool, String>;
}

/// Whether `user`'s password is the directory's: there is a directory, and
/// `user` is a role that may log in and has no password of its own.
pub fn directory_user(config: &Config, kv: &dyn Kv, user: &str) -> bool {
    if config.directory.is_none() || user.starts_with(nucleus_sql::tokens::PREFIX) {
        return false;
    }
    let check = || -> nucleus_sql::Result<bool> {
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        Ok(nucleus_sql::roles::get(&*txn, user)?.is_some_and(|r| r.login && r.password.is_none()))
    };
    check().unwrap_or(false)
}

/// Whether the directory takes `user`'s `password` (see [`directory_user`]).
pub fn directory_accepts(config: &Config, user: &str, password: &str) -> Result<bool, String> {
    match &config.directory {
        Some(_) if password.is_empty() => Ok(false),
        Some(d) => d.check(user, password),
        None => Ok(false),
    }
}

/// The authentication method name access rules see (`nucleus_sql::rules`)
/// for a login by password-like means: a token's login name is `token`, a
/// directory's user `ldap`, else `password`.
pub fn password_method(config: &Config, kv: &dyn Kv, user: &str) -> &'static str {
    if user.starts_with(nucleus_sql::tokens::PREFIX) {
        "token"
    } else if directory_user(config, kv, user) {
        "ldap"
    } else {
        "password"
    }
}

/// The name a client gives for the database: `nucleus` (or `main`, or
/// none) the main one, another a database of the server (PLAN.md §M30
/// A11), a branch of the main one (§M14.13), or `shop@dev`, branch `dev` of
/// database `shop` — `3D000` when there is none.
pub const DATABASE_NAME: &str = "nucleus";

/// The database a client names ([`DATABASE_NAME`]): `kv`, the server's
/// main one, itself, another of the server's, or a branch of either.
/// Whether the client may enter it, its login asks.
pub fn branch_of(kv: &Arc<dyn Kv>, name: &str) -> nucleus_sql::Result<Arc<dyn Kv>> {
    if name.is_empty() || name == DATABASE_NAME || name == nucleus_kv::MAIN_BRANCH {
        return Ok(Arc::clone(kv));
    }
    if let Some(other) = nucleus_sql::databases::named(kv, name)? {
        return Ok(other);
    }
    // (Neither a database's name nor a branch's has an `@`.)
    let (of, branch) = match name.split_once('@') {
        None => (Some(Arc::clone(kv)), name),
        Some((DATABASE_NAME, branch)) => (Some(Arc::clone(kv)), branch),
        Some((database, branch)) => (nucleus_sql::databases::named(kv, database)?, branch),
    };
    match of {
        Some(db) if branch == nucleus_kv::MAIN_BRANCH => Ok(db),
        Some(db) => db
            .branch(branch)
            .map_err(|_| nucleus_sql::databases::unknown(name)),
        None => Err(nucleus_sql::databases::unknown(name)),
    }
}

/// Whether the server takes one more session for `session`'s user: not
/// past `max_connections` (administrators aside) — `53300` otherwise.
pub fn room_for(
    config: &Config,
    kv: &Arc<dyn Kv>,
    session: &nucleus_sql::Session,
) -> nucleus_sql::Result<()> {
    if let Some(max) = config.max_connections
        && !session.who().superuser
        && nucleus_sql::sessions::count_all(kv) >= max
    {
        return Err(nucleus_sql::Error::too_many_connections(
            "sorry, too many clients already",
        ));
    }
    Ok(())
}

/// Whether a client logs in by its certificate: TLS verified one naming
/// `user`, and the authenticator admits that (an error: it could not tell).
pub fn certificate_login(
    config: &Config,
    kv: &dyn Kv,
    tls: Option<&TlsInfo>,
    user: &str,
) -> nucleus_sql::Result<bool> {
    Ok(tls.and_then(|t| t.client_name.as_deref()) == Some(user)
        && config.auth.accepts_certificate(kv, user)?)
}

/// A stand-in salt for `user`, stable while the process runs and not
/// derivable without its secret, so an unknown name's exchange looks like a
/// known one's.
pub fn fake_salt(kv: &dyn Kv, user: &str) -> Vec<u8> {
    static SECRET: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let secret = SECRET.get_or_init(|| {
        let mut b = [0u8; 32];
        kv.random_bytes(&mut b);
        b
    });
    nucleus_crypto::hmac_sha256(secret, user.as_bytes())[..16].to_vec()
}

/// The server side of a SCRAM-SHA-256 login of `user` to `kv`, against
/// the verifier `config`'s authenticator gives — or, for a user that may
/// not log in, a stand-in exchange that ends in a refusal and looks like a
/// real one until then.  Front ends carry its messages in their own
/// framing (`ncp` version 4, PostgreSQL's SASL).  An error: the verifier
/// could not be read (told to the client as it is — not a refusal).
pub fn scram_server(config: &Config, kv: &dyn Kv, user: &str) -> nucleus_sql::Result<ScramServer> {
    Ok(ScramServer::new(
        config.auth.verifier(kv, user)?,
        &fake_salt(kv, user),
        &scram_nonce(kv),
    ))
}

/// A random SCRAM nonce: printable, without commas.
pub fn scram_nonce(kv: &dyn Kv) -> String {
    let mut b = [0u8; 18];
    kv.random_bytes(&mut b);
    nucleus_crypto::base64_encode(&b)
}

/// Passwords: the roles of the database's catalog (`CREATE USER …
/// PASSWORD …`, checked against their SCRAM-SHA-256 verifiers) — or, while
/// the database is unclaimed (no administrator with a password yet,
/// [`nucleus_sql::roles`]), this one user.  `ncp` version 4 and the
/// PostgreSQL front end prove them by SCRAM-SHA-256; older `ncp` clients
/// send them in clear text.
#[derive(Debug)]
pub struct Password {
    /// The user.
    pub user: String,
    /// Its password.
    pub password: String,
}

impl Authenticator for Password {
    fn describe(&self) -> String {
        format!("user {}", self.user)
    }
    fn wants_password(&self) -> bool {
        true
    }
    fn accepts(&self, kv: &dyn Kv, user: &str, password: &str) -> nucleus_sql::Result<bool> {
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        if let Some(v) = token_verifier(kv, &*txn, user)? {
            return Ok(v.is_some_and(|v| v.matches(password)));
        }
        if nucleus_sql::roles::unclaimed(&*txn)? {
            return Ok(user == self.user && password == self.password);
        }
        let now = nucleus_sql::datetime::from_system(kv.wall_clock());
        Ok(nucleus_sql::roles::authenticate(&*txn, user, password, now)?.is_ok())
    }
    fn accepts_certificate(&self, kv: &dyn Kv, user: &str) -> nucleus_sql::Result<bool> {
        if user.starts_with(nucleus_sql::tokens::PREFIX) {
            return Ok(false);
        }
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        if nucleus_sql::roles::unclaimed(&*txn)? {
            return Ok(user == self.user);
        }
        Ok(nucleus_sql::roles::get(&*txn, user)?.is_some_and(|r| r.login))
    }
    fn verifier(
        &self,
        kv: &dyn Kv,
        user: &str,
    ) -> nucleus_sql::Result<Option<nucleus_crypto::ScramVerifier>> {
        let find = || -> nucleus_sql::Result<Option<nucleus_crypto::ScramVerifier>> {
            let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
            if let Some(v) = token_verifier(kv, &*txn, user)? {
                return Ok(v);
            }
            if nucleus_sql::roles::unclaimed(&*txn)? {
                // The configured password's verifier, salted per user.
                return Ok((user == self.user).then(|| {
                    let salt =
                        nucleus_crypto::sha256(format!("nucleus bootstrap {user}").as_bytes());
                    nucleus_crypto::ScramVerifier::new(
                        &self.password,
                        &salt[..16],
                        nucleus_crypto::SCRAM_ITERATIONS,
                    )
                }));
            }
            let Some(role) = nucleus_sql::roles::get(&*txn, user)? else {
                return Ok(None);
            };
            let now = nucleus_sql::datetime::from_system(kv.wall_clock());
            if !role.login || role.valid_until.is_some_and(|t| t < now) {
                return Ok(None);
            }
            Ok(role
                .password
                .as_deref()
                .and_then(nucleus_crypto::ScramVerifier::parse))
        };
        find()
    }
}

/// For a token's login name (`nct_…`), `Some`: the verifier of its secret
/// if it may log in now (`None` inside: unknown, expired, its role gone);
/// for any other name, `None`.
fn token_verifier(
    kv: &dyn Kv,
    txn: &dyn nucleus_kv::KvTxn,
    user: &str,
) -> nucleus_sql::Result<Option<Option<nucleus_crypto::ScramVerifier>>> {
    if !user.starts_with(nucleus_sql::tokens::PREFIX) {
        return Ok(None);
    }
    let now = nucleus_sql::datetime::from_system(kv.wall_clock());
    Ok(Some(nucleus_sql::tokens::usable(txn, user, now)?.and_then(
        |t| nucleus_crypto::ScramVerifier::parse(&t.verifier),
    )))
}

/// Anyone, without a password.
#[derive(Debug)]
pub struct Trust;

impl Authenticator for Trust {
    fn describe(&self) -> String {
        "no authentication".into()
    }
    fn wants_password(&self) -> bool {
        false
    }
    fn accepts(&self, _: &dyn Kv, _: &str, _: &str) -> nucleus_sql::Result<bool> {
        Ok(true)
    }
}

/// Server settings.
#[derive(Clone, Debug)]
pub struct Config {
    /// Who may log in.
    pub auth: Arc<dyn Authenticator>,
    /// The functions, types and views sessions have (a custom build adds
    /// its modules here; front ends may add their own on top).
    pub registry: Arc<nucleus_sql::ext::Registry>,
    /// Print every statement a client sends, and every error, to stderr
    /// (for seeing what a tool asks).
    pub log_queries: bool,
    /// TLS, for clients that ask for it (`None`: they are refused).
    pub tls: Option<Arc<dyn Tls>>,
    /// Bearer tokens (OIDC), as well as passwords (`None`: none).
    pub bearer: Option<Arc<dyn Bearer>>,
    /// A directory (LDAP) for the passwords of roles without their own.
    pub directory: Option<Arc<dyn Directory>>,
    /// Proxies (CIDR) whose PROXY protocol header names the client's
    /// address ([`transport::client_address`]).
    pub trusted_proxies: Vec<String>,
    /// The most sessions at once, administrators' not counted (`None`: no
    /// limit).
    pub max_connections: Option<usize>,
    /// How long a connection may take to log in before it is shut down
    /// ([`LoginDeadline`]; `None`: no limit) — 60 s by default.
    pub login_timeout: Option<std::time::Duration>,
    /// How often a running statement's client is looked for: gone, the
    /// statement is stopped ([`gone`]; `None`: never) — 1 s by default.
    pub client_check: Option<std::time::Duration>,
    /// Failed logins, slowed and locked ([`throttle`]).
    pub throttle: Arc<throttle::Throttle>,
    /// Replicas served ([`replication::Primary`]; `None`: a replica that
    /// asks is refused).
    pub replication: Option<Arc<replication::Primary>>,
    /// Its cluster membership: votes and leases answered (PLAN.md
    /// §M17.5 R4c).
    pub cluster: Option<Arc<cluster::Member>>,
    /// Its replica side, when it follows a primary: told to clients in
    /// the Welcome (§M17.5 R5).
    pub replica: Option<Arc<replication::Replica>>,
    /// Its node of the cluster's ranges: Raft's frames taken in, the
    /// replicated key-value store served (PLAN.md §M20).
    pub kvnode: Option<Arc<kvnode::KvNode>>,
    /// Who speaks as another server — a member, a node, a replica — shows
    /// one of their certificates ([`TlsInfo::peer`]), beside the login
    /// (PLAN.md §M30 A13).
    pub known_peers: bool,
}

impl Default for Config {
    /// User `nucleus`, password `nucleus` — what every nucleus client
    /// tries by default.
    fn default() -> Self {
        Self::password(DEFAULT_USER, DEFAULT_PASSWORD)
    }
}

impl Config {
    /// One user with a password.
    pub fn password(user: &str, password: &str) -> Self {
        Self {
            auth: Arc::new(Password {
                user: user.into(),
                password: password.into(),
            }),
            log_queries: false,
            registry: nucleus_sql::ext::Registry::shared_builtin(),
            tls: None,
            bearer: None,
            directory: None,
            trusted_proxies: Vec::new(),
            max_connections: None,
            login_timeout: Some(deadline::LOGIN_TIMEOUT),
            client_check: Some(gone::CLIENT_CHECK),
            throttle: Arc::default(),
            replication: None,
            cluster: None,
            replica: None,
            kvnode: None,
            known_peers: false,
        }
    }

    /// No authentication: any user, no password.
    pub fn trust() -> Self {
        Self {
            auth: Arc::new(Trust),
            ..Self::password("", "")
        }
    }

    /// The same, with sessions on `registry`.
    pub fn with_registry(mut self, registry: Arc<nucleus_sql::ext::Registry>) -> Self {
        self.registry = registry;
        self
    }

    /// The same, also taking bearer tokens (OIDC) that `bearer` accepts.
    pub fn with_bearer(mut self, bearer: Arc<dyn Bearer>) -> Self {
        self.bearer = Some(bearer);
        self
    }

    /// The same, checking the passwords of roles without their own against
    /// `directory`.
    pub fn with_directory(mut self, directory: Arc<dyn Directory>) -> Self {
        self.directory = Some(directory);
        self
    }

    /// The same, offering `tls` to clients that ask for it.
    pub fn with_tls(mut self, tls: Arc<dyn Tls>) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Whether `user` / `password` may log in to `kv` (an error: it could
    /// not tell — see [`Authenticator::accepts`]).
    pub fn accepts(&self, kv: &dyn Kv, user: &str, password: &str) -> nucleus_sql::Result<bool> {
        self.auth.accepts(kv, user, password)
    }
}

/// A client protocol: how the connections of one listener are served.
/// The server runs the front ends a configuration names
/// ([`FrontEnds::get`]); each is a module over [`nucleus_sql::Session`].
pub trait FrontEnd: Send + Sync {
    /// Its name (`ncp`, `pg`).
    fn name(&self) -> &str;

    /// Where it listens unless told otherwise.
    fn default_addr(&self) -> String;

    /// Serves one connection until it ends.
    fn handle(
        &self,
        stream: TcpStream,
        kv: Arc<dyn Kv>,
        config: &Config,
        id: u32,
    ) -> io::Result<()>;
}

/// The nucleus protocol (DOCS §10).
pub struct Ncp;

impl FrontEnd for Ncp {
    fn name(&self) -> &str {
        "ncp"
    }
    fn default_addr(&self) -> String {
        format!("127.0.0.1:{DEFAULT_PORT}")
    }
    fn handle(
        &self,
        stream: TcpStream,
        kv: Arc<dyn Kv>,
        config: &Config,
        id: u32,
    ) -> io::Result<()> {
        native::handle(stream, kv, config, id)
    }
}

/// The front ends a server can run, by name.
#[derive(Clone, Default)]
pub struct FrontEnds(Vec<Arc<dyn FrontEnd>>);

impl FrontEnds {
    /// The built-in one: `ncp`.
    pub fn builtin() -> Self {
        let mut f = Self::default();
        f.add(Arc::new(Ncp)).expect("the first");
        f
    }

    /// Adds a front end; fails if one has its name.
    pub fn add(&mut self, f: Arc<dyn FrontEnd>) -> Result<(), String> {
        if self.get(f.name()).is_some() {
            return Err(format!("front end {} is already registered", f.name()));
        }
        self.0.push(f);
        Ok(())
    }

    /// The front end called `name`.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn FrontEnd>> {
        self.0.iter().find(|f| f.name() == name)
    }

    /// Every name.
    pub fn names(&self) -> Vec<&str> {
        self.0.iter().map(|f| f.name()).collect()
    }
}

/// Serves `front` on `listener` forever, one thread per connection.
pub fn serve_front_end(
    front: Arc<dyn FrontEnd>,
    listener: TcpListener,
    kv: Arc<dyn Kv>,
    config: Config,
) -> io::Result<()> {
    nucleus_sql::metrics::register();
    let config = Arc::new(config);
    let ids = Arc::new(AtomicU32::new(1));
    for stream in listener.incoming() {
        let stream: TcpStream = match stream {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let (kv, config, front) = (Arc::clone(&kv), Arc::clone(&config), Arc::clone(&front));
        let id = ids.fetch_add(1, Ordering::Relaxed);
        let session =
            nucleus_platform::session_thread(format!("nucleus session {id}")).spawn(move || {
                let _ = stream.set_nodelay(true);
                if let Err(e) = front.handle(stream, kv, &config, id)
                    && e.kind() != io::ErrorKind::UnexpectedEof
                {
                    nucleus_platform::log!("nucleus-server: {} connection {id}: {e}", front.name());
                }
            });
        if let Err(e) = session {
            // The connection is dropped with the closure: the client sees it close.
            nucleus_platform::log!("nucleus-server: connection {id}: no thread for it: {e}");
        }
    }
    Ok(())
}

/// Serves the nucleus protocol on a Unix socket forever, one thread per
/// connection (PLAN.md §M14.33 R2): a client on this machine skips
/// loopback TCP's round trip (16 µs on macOS, against 4–5 on a socket).
/// No TLS there and no client address; the login as on TCP.
#[cfg(unix)]
pub fn serve_local(
    listener: std::os::unix::net::UnixListener,
    kv: Arc<dyn Kv>,
    config: Config,
) -> io::Result<()> {
    nucleus_sql::metrics::register();
    let config = Arc::new(config);
    // Ids apart from the TCP listeners' (counted from the top).
    let ids = Arc::new(AtomicU32::new(1 << 31));
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let (kv, config) = (Arc::clone(&kv), Arc::clone(&config));
        let id = ids.fetch_add(1, Ordering::Relaxed);
        let session =
            nucleus_platform::session_thread(format!("nucleus session {id}")).spawn(move || {
                if let Err(e) = native::handle_local(stream, kv, &config, id)
                    && e.kind() != io::ErrorKind::UnexpectedEof
                {
                    nucleus_platform::log!("nucleus-server: socket connection {id}: {e}");
                }
            });
        if let Err(e) = session {
            nucleus_platform::log!("nucleus-server: connection {id}: no thread for it: {e}");
        }
    }
    Ok(())
}

/// How often [`maintain`] applies the storage policies.
pub const MAINTENANCE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// How often [`maintain`] looks for committed intents to vacuum.
pub const VACUUM_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// A forced background vacuum's pause after each batch, in multiples of
/// the time the batch took.
pub(crate) const VACUUM_PAUSE_FACTOR: u32 = 4;

/// How long committed intents wait for an idle database before the
/// vacuum runs anyway, paced.
pub const VACUUM_FORCE_AFTER: std::time::Duration = std::time::Duration::from_secs(600);

/// Starts the server's maintenance thread: every [`MAINTENANCE_EVERY`] it
/// applies the tables' storage policies (`ALTER TABLE … SET STORAGE
/// POLICY`), converting partitions that have aged past them online; every
/// [`VACUUM_CHECK_EVERY`] too it sweeps the tables where enough rows were
/// deleted since their last sweep (`Kv::vacuum_garbage`: a thousand, and a
/// fifth of what that sweep left), paced while the database is in use;
/// every [`VACUUM_CHECK_EVERY`], when large transactions have committed intents
/// still read through their status, it vacuums (`Kv::vacuum_background`),
/// making them versions — when no transaction began since the last check
/// and none is running, stopping as soon as one begins (the next idle check goes on from there);
/// after [`VACUUM_FORCE_AFTER`] without one, paced instead (each batch
/// followed by a pause four times as long).  Every [`MAINTENANCE_EVERY`]
/// too it deletes the rows that expired (`SET EXPIRY`,
/// [`nucleus_sql::expiry`]).  While the file is sealed again under a new
/// key (`ROTATE KEY data`) it goes on with that at each check
/// ([`reseal`]): at full speed while no transaction runs, else paced.
pub fn maintain(kv: Arc<dyn Kv>) -> std::thread::JoinHandle<()> {
    maintain_until(kv, Stop::new())
}

/// Seals again under the database's new key what the old one sealed
/// (`ROTATE KEY data`, PLAN.md §M14.30 K3f) as the maintenance thread
/// does: batches until it is done or `go_on` says stop.  Done, the key
/// custody's previous data key is dropped — only then, and only after a
/// rotation this call saw running, so a `ROTATE KEY` between its custody's
/// new key and the database's is never cut short.  Whether it is done.
pub fn reseal(kv: &Arc<dyn Kv>, go_on: &mut dyn FnMut() -> bool) -> Result<bool, String> {
    if kv.rekey_state() == nucleus_kv::Rekey::Idle {
        return Ok(true);
    }
    let st = kv.reseal_background(go_on).map_err(|e| e.to_string())?;
    if st != nucleus_kv::Rekey::Idle {
        return Ok(false);
    }
    if let Some(c) = nucleus_sql::keys::custody_of(kv.instance())
        && c.rotating("data")?
    {
        c.retire("data")?;
    }
    nucleus_platform::log!(
        "nucleus-server: the data key rotated: every page sealed again under the new key, the \
         old one dropped"
    );
    Ok(true)
}

/// [`maintain`] until `stop` is stopped (an embedded database closing,
/// PLAN.md §M14.23); the thread then lets go of `kv`.
pub fn maintain_until(kv: Arc<dyn Kv>, stop: Stop) -> std::thread::JoinHandle<()> {
    maintain_with(kv, stop, nucleus_sql::ext::Registry::shared_builtin())
}

/// The vacuum's part of a database's maintenance thread ([`maintain`]),
/// a turn every [`VACUUM_CHECK_EVERY`]: committed intents made versions,
/// deleted rows swept.  A cluster node's store has it too
/// ([`collect`](crate::collect)).
pub(crate) struct Sweeper {
    /// The transactions begun by the last turn's end.
    seen: u64,
    /// Since when committed intents wait for an idle database.
    waiting: Option<std::time::Instant>,
}

impl Sweeper {
    pub(crate) fn new(kv: &dyn Kv) -> Self {
        Self {
            seen: kv.activity(),
            waiting: None,
        }
    }

    pub(crate) fn turn(&mut self, kv: &dyn Kv, stop: &Stop) {
        if kv.vacuum_wanted() {
            let since = *self.waiting.get_or_insert_with(std::time::Instant::now);
            let idle = kv.activity() == self.seen && kv.running() == 0;
            let forced = since.elapsed() >= VACUUM_FORCE_AFTER;
            if idle || forced {
                let started = kv.activity();
                let mut batch = std::time::Instant::now();
                let mut go_on = || {
                    if stop.stopped() {
                        return false;
                    }
                    if !forced {
                        return kv.activity() == started && kv.running() == 0;
                    }
                    let worked = batch.elapsed().min(std::time::Duration::from_millis(50));
                    std::thread::sleep(worked * VACUUM_PAUSE_FACTOR);
                    batch = std::time::Instant::now();
                    true
                };
                if let Err(e) = kv.vacuum_background(&mut go_on) {
                    nucleus_platform::log!("nucleus-server: vacuum: {e}");
                }
            }
            if !kv.vacuum_wanted() {
                self.waiting = None;
            }
        } else {
            self.waiting = None;
        }
        // Where enough rows were deleted since (a table dropped or
        // emptied, a queue's taken jobs): their key groups swept now,
        // not after an idle while — no write touches those leaves
        // again, and their tombstones stay under every scan of them
        // till a whole vacuum.  Paced while the database is in use.
        if kv.garbage_due() {
            let started = kv.activity();
            let mut batch = std::time::Instant::now();
            let mut go_on = || {
                if stop.stopped() {
                    return false;
                }
                if kv.activity() != started || kv.running() != 0 {
                    let worked = batch.elapsed().min(std::time::Duration::from_millis(50));
                    std::thread::sleep(worked * VACUUM_PAUSE_FACTOR);
                }
                batch = std::time::Instant::now();
                true
            };
            if let Err(e) = kv.vacuum_garbage(&mut go_on) {
                nucleus_platform::log!("nucleus-server: vacuum of deleted rows: {e}");
            }
        }
        self.seen = kv.activity();
    }
}

/// [`maintain_until`] with the registry the database's sessions use (its
/// modules' types, models and index methods), for the rows it deletes.
pub fn maintain_with(
    kv: Arc<dyn Kv>,
    stop: Stop,
    registry: Arc<nucleus_sql::ext::Registry>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let policies_every = (MAINTENANCE_EVERY.as_secs() / VACUUM_CHECK_EVERY.as_secs()).max(1);
        let mut tick = 0u64;
        let mut sweeper = Sweeper::new(kv.as_ref());
        loop {
            if stop.wait(VACUUM_CHECK_EVERY) {
                return;
            }
            tick += 1;
            sweeper.turn(kv.as_ref(), &stop);
            // A new key for the database's files (`ROTATE KEY data`): what
            // the old one sealed sealed again, at full speed while the
            // database is idle, else paced as a forced vacuum is.
            if kv.rekey_state() != nucleus_kv::Rekey::Idle {
                let started = kv.activity();
                let mut batch = std::time::Instant::now();
                let mut go_on = || {
                    if stop.stopped() {
                        return false;
                    }
                    if kv.activity() != started || kv.running() != 0 {
                        let worked = batch.elapsed().min(std::time::Duration::from_millis(50));
                        std::thread::sleep(worked * VACUUM_PAUSE_FACTOR);
                    }
                    batch = std::time::Instant::now();
                    true
                };
                if let Err(e) = reseal(&kv, &mut go_on) {
                    nucleus_platform::log!("nucleus-server: sealing again under the new key: {e}");
                }
            }
            // What writes on its own: on a primary only (a replica's rows
            // expire, and its streams trim, by its primary's commits).
            if tick.is_multiple_of(policies_every) && !kv.is_replica() {
                let now = nucleus_sql::datetime::from_system(kv.wall_clock());
                if let Err(e) = nucleus_sql::partition::apply_policies(&kv, None, now) {
                    nucleus_platform::log!("nucleus-server: storage policies: {}", e.message);
                }
                if let Err(e) = nucleus_sql::expiry::expire(&kv, &registry, None, now) {
                    nucleus_platform::log!("nucleus-server: expiry: {}", e.message);
                }
                // Partitions past their table's retention (§M17 TS4).
                if let Err(e) = nucleus_sql::partition::apply_retention(&kv, &registry, None, now) {
                    nucleus_platform::log!("nucleus-server: retention: {}", e.message);
                }
                // Continuous views' changed buckets computed (§M17 TS5).
                if let Err(e) = nucleus_sql::datetime::with_now(now, &kv, || {
                    nucleus_sql::matview::refresh_all(&kv, &registry)
                }) {
                    nucleus_platform::log!("nucleus-server: continuous views: {}", e.message);
                }
                // Audit records past the database's audit_retention.
                if let Err(e) = nucleus_sql::audit::apply_retention(&kv, now) {
                    nucleus_platform::log!("nucleus-server: audit retention: {}", e.message);
                }
                // Streams' entries past their retention (§M16.5 S2).
                if let Err(e) = nucleus_sql::stream::trim_all(&kv, now) {
                    nucleus_platform::log!("nucleus-server: stream retention: {}", e.message);
                }
                // Column type changes cut short (a crash, a session gone):
                // finished.
                match nucleus_sql::datetime::with_now(now, &kv, || {
                    nucleus_sql::retype::resume_all(&kv, &registry)
                }) {
                    Ok(done) => {
                        for t in done {
                            nucleus_platform::log!(
                                "nucleus-server: a column type change of {t} finished"
                            );
                        }
                    }
                    Err(e) => {
                        nucleus_platform::log!("nucleus-server: column type changes: {}", e.message)
                    }
                }
                // Index builds cut short: finished.
                match nucleus_sql::datetime::with_now(now, &kv, || {
                    nucleus_sql::online_index::resume_all(&kv, &registry)
                }) {
                    Ok(done) => {
                        for ix in done {
                            nucleus_platform::log!(
                                "nucleus-server: the build of index {ix} finished"
                            );
                        }
                    }
                    Err(e) => {
                        nucleus_platform::log!("nucleus-server: index builds: {}", e.message)
                    }
                }
                // Dropped indexes' entries left (a drop cut short).
                if let Err(e) = nucleus_sql::online_index::clean_dropped(&kv) {
                    nucleus_platform::log!("nucleus-server: dropped indexes: {}", e.message);
                }
                // Type checks cut short: abandoned (their statements run
                // again).
                if let Err(e) = nucleus_sql::validating::abandon_all(&kv) {
                    nucleus_platform::log!("nucleus-server: type checks: {}", e.message);
                }
            }
            sweeper.seen = kv.activity();
        }
    })
}

/// A signal to stop a background thread ([`maintain_until`]), which
/// wakes it at once.
#[derive(Clone, Default)]
pub struct Stop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Stop {
    /// One not yet stopped.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stops it.
    pub fn stop(&self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.1.notify_all();
    }

    /// Whether it was stopped.
    pub fn stopped(&self) -> bool {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `d`; whether it was stopped.
    pub fn wait(&self, d: std::time::Duration) -> bool {
        let g = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = self
            .0
            .1
            .wait_timeout_while(g, d, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }
}

/// Serves the nucleus protocol on `listener` forever, one thread per
/// connection.
pub fn serve(listener: TcpListener, kv: Arc<dyn Kv>, config: Config) -> io::Result<()> {
    serve_front_end(Arc::new(Ncp), listener, kv, config)
}
