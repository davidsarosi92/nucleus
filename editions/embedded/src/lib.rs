// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! nucleus inside an application (PLAN.md §M14.23): a database in memory
//! or in a directory, opened by the process that uses it — no server.
//!
//! A [`Database`] is the engine, its maintenance and its embedding
//! columns' worker, as `nucleus server` runs them.  Each [`Connection`]
//! is one session speaking the nucleus protocol (`ncp`, DOCS.md §10) over
//! a pipe inside the process instead of a socket: the drivers' own
//! protocol code runs unchanged over it, so the Python and JavaScript
//! drivers have one API for a server and for a database in the process,
//! and a program moves between them by its connection string.
//!
//! There is no login: whoever can open the directory has the database
//! (its file permissions guard it, as SQLite's do); a session is the user
//! its Hello names.  One process opens a directory at once (its lock); in
//! the process, opening it again shares the open database.
//!
//! The C API ([`ffi`], `include/nucleus_embedded.h`) is what Python,
//! Node, Swift and Kotlin load.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nucleus_kv::{KeyProblem, Kv, SyncPolicy};
use nucleus_server::{Config, Peer, Stop, Trust};
use nucleus_sql::ext::Registry;

pub use nucleus_kv::{Options, PageCipher};
/// The key `BACKUP` seals what it writes under, the process's: an encrypted
/// database is backed up only once one is set.
pub use nucleus_sql::backup::{BackupKey, set_backup_key};

pub mod ffi;
#[cfg(target_os = "wasi")]
mod host;

/// What `open` takes for a database in memory.
pub const MEMORY: &str = ":memory:";

/// The bytes a pipe holds before its writer waits for the reader (a
/// socket's buffers, roughly; a result larger streams through).
const PIPE_BUFFER: usize = 4 << 20;

/// How long a reader spins for bytes before it sleeps.
const SPIN: Duration = Duration::from_micros(50);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The functions, types and models a session has: the engine's, and the
/// modules this build includes.
pub fn registry() -> Arc<Registry> {
    static R: OnceLock<Arc<Registry>> = OnceLock::new();
    R.get_or_init(|| {
        #[allow(unused_mut)]
        let mut r = Registry::builtin();
        #[cfg(feature = "embeddings")]
        r.add(&nucleus_embeddings::Embeddings)
            .expect("the embeddings module registers");
        #[cfg(feature = "local-models")]
        r.add(&nucleus_local_models::LocalModels)
            .expect("the local-models module registers");
        Arc::new(r)
    })
    .clone()
}

// ------------------------------------------------------------------ options

/// How a database opens: `key=value` pairs separated by `;` or `,`
/// (`cache=64MB; sync=full`).  Keys: `cache` (the page cache), `sync`
/// (`ordered` or `full`, PLAN.md D17), `wal` (`minimal` or `full`),
/// `history` (how long every snapshot stays readable, `1h` — `AS OF`,
/// branches of the past; none by default, as the server's `--history`);
/// `upgrade` (`auto` or `hold`), `upgrade-backup` (`on`, `off` or a
/// directory), `upgrade-backup-keep` (`30d`): a database a newer release
/// opens is backed up, then upgraded (PLAN.md §M29 U2).
///
/// `checkpoint` (`16MB`): how much log (`wal/`) is kept before it is let go
/// of, 1 MB at least — [`MOBILE_CHECKPOINT`] by default on Android and
/// iOS, 1 GB elsewhere (64 MB on 32 bits), 16 MB in memory (gh #80).
///
/// `schedules` (`on` or `off`, the default) is [`Database::open`]'s: whether
/// `CREATE SCHEDULE`'s statements run while it is open.
pub fn options(text: &str, memory: bool) -> Result<Options, String> {
    Ok(read_options(text, memory)?.0)
}

/// The log kept before a checkpoint on a phone, whose storage is dear and
/// whose apps are killed rather than closed: a server's 1 GiB saves
/// checkpoints a phone's load never makes many of.
pub const MOBILE_CHECKPOINT: u64 = 16 << 20;

/// Keeps `bytes` of log before a checkpoint, in files small enough that
/// letting go of it frees about as much.
fn keep_log(o: &mut Options, bytes: u64) {
    o.checkpoint_wal_bytes = bytes;
    o.wal_segment_bytes = (bytes / 4).clamp(1 << 20, Options::default().wal_segment_bytes);
}

/// The options, and whether schedules run.
fn read_options(text: &str, memory: bool) -> Result<(Options, bool), String> {
    let mut schedules = false;
    let mut o = if memory {
        Options::in_memory()
    } else {
        Options::default()
    };
    if cfg!(any(target_os = "android", target_os = "ios")) {
        keep_log(&mut o, MOBILE_CHECKPOINT);
    }
    for pair in text
        .split([';', ','])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let (k, v) = pair
            .split_once('=')
            .map(|(k, v)| (k.trim(), v.trim()))
            .ok_or_else(|| format!("option {pair:?}: give key=value"))?;
        match k {
            "cache" => {
                o.cache_bytes = nucleus_sql::dbsettings::memory(v)
                    .map_err(|e| format!("cache: {}", e.message))?
            }
            "checkpoint" => {
                let bytes = nucleus_sql::dbsettings::memory(v)
                    .map_err(|e| format!("checkpoint: {}", e.message))?;
                if bytes < 1 << 20 {
                    return Err("checkpoint takes 1MB or more".into());
                }
                keep_log(&mut o, bytes as u64);
            }
            "sync" => {
                o.sync = match v {
                    "ordered" => SyncPolicy::Ordered,
                    "full" => SyncPolicy::Full,
                    _ => return Err("sync takes ordered or full".into()),
                }
            }
            "wal" => {
                o.wal_minimal = match v {
                    "minimal" => true,
                    "full" => false,
                    _ => return Err("wal takes minimal or full".into()),
                }
            }
            "history" => {
                let us = nucleus_sql::dbsettings::duration(v)
                    .map_err(|e| format!("history: {}", e.message))?;
                o.history_time = std::time::Duration::from_micros(us.max(0) as u64);
            }
            "schedules" => {
                schedules = match v {
                    "on" => true,
                    "off" => false,
                    _ => return Err("schedules takes on or off".into()),
                }
            }
            other => {
                if !o.upgrade.set(other, v)? {
                    return Err(format!(
                        "no option {other:?} (there are: cache, checkpoint, sync, wal, history, \
                         schedules, upgrade, upgrade-backup, upgrade-backup-keep)"
                    ));
                }
            }
        }
    }
    Ok((o, schedules))
}

/// The browser's pool of storage ([`host`]'s slots), opened once.
#[cfg(target_os = "wasi")]
fn slot_pool() -> Result<&'static nucleus_platform::slots::SlotPlatform, String> {
    use nucleus_platform::slots::SlotPlatform;
    static POOL: OnceLock<SlotPlatform> = OnceLock::new();
    if let Some(p) = POOL.get() {
        return Ok(p);
    }
    let p = SlotPlatform::new(Arc::new(host::HostSlots))
        .map_err(|e| format!("the browser's storage: {e}"))?;
    Ok(POOL.get_or_init(|| p))
}

/// What a directory is opened on: the browser's pool on WASI; `None`
/// elsewhere, where a directory is the OS's.
fn pool() -> Result<Option<Arc<dyn nucleus_platform::Platform>>, String> {
    #[cfg(target_os = "wasi")]
    {
        /// The pool, as the engine takes a platform.
        struct Pool(&'static nucleus_platform::slots::SlotPlatform);
        impl nucleus_platform::Platform for Pool {
            fn fs(&self) -> &dyn nucleus_platform::FileSystem {
                self.0.fs()
            }
            fn clock(&self) -> &dyn nucleus_platform::Clock {
                self.0.clock()
            }
            fn rng(&self) -> &dyn nucleus_platform::Rng {
                self.0.rng()
            }
            fn parallelism(&self) -> usize {
                1
            }
        }
        Ok(Some(Arc::new(Pool(slot_pool()?))))
    }
    #[cfg(not(target_os = "wasi"))]
    Ok(None)
}

/// The pool's slots not yet taken (`None`: no pool).
pub(crate) fn pool_free() -> Option<usize> {
    #[cfg(target_os = "wasi")]
    return slot_pool().ok().map(|p| p.slot_fs().free_slots());
    #[cfg(not(target_os = "wasi"))]
    None
}

/// Whether the platform has threads (WASI has none: no background
/// threads, sessions by [`Database::exchange`] only).
pub const THREADS: bool = !cfg!(target_os = "wasi");

// ------------------------------------------------------------------ database

/// Why a database did not open.  Its message (`Display`) never holds a key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenError {
    /// It is encrypted, and no key was given.
    KeyNeeded(String),
    /// It is encrypted under another key.
    WrongKey(String),
    /// A key was given, and it is in the clear (`nucleus_kv::encrypt`
    /// encrypts one that is not open).
    NotEncrypted(String),
    /// Anything else.
    Other(String),
}

impl OpenError {
    fn of(problem: Option<KeyProblem>, message: String) -> Self {
        match problem {
            Some(KeyProblem::Needed) => Self::KeyNeeded(message),
            Some(KeyProblem::Wrong) => Self::WrongKey(message),
            Some(KeyProblem::NotEncrypted) => Self::NotEncrypted(message),
            _ => Self::Other(message),
        }
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::KeyNeeded(m) | Self::WrongKey(m) | Self::NotEncrypted(m) | Self::Other(m)) =
            self;
        f.write_str(m)
    }
}

impl std::error::Error for OpenError {}

impl From<String> for OpenError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

struct Inner {
    /// What it was opened as (`:memory:` or the directory).
    name: String,
    /// `None` once closed.
    kv: Mutex<Option<Arc<nucleus_kv::Database>>>,
    config: Config,
    stop: Stop,
    background: Mutex<Vec<JoinHandle<()>>>,
    sessions: Mutex<Vec<Session>>,
    /// What runs its schedules, if asked for.
    schedules: Mutex<Option<nucleus_sql::schedules::Runner>>,
    next_id: AtomicU32,
    /// Open [`Database`] handles.
    handles: AtomicUsize,
    /// Its key in [`opened`] (a directory).
    key: Option<PathBuf>,
}

struct Session {
    pipes: Arc<Pipes>,
    thread: JoinHandle<()>,
}

/// The directories open in this process.
fn opened() -> &'static Mutex<HashMap<PathBuf, Weak<Inner>>> {
    static O: OnceLock<Mutex<HashMap<PathBuf, Weak<Inner>>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// A database open in this process (see the crate's documentation).
/// Dropping it closes it, as [`close`](Self::close) does.
pub struct Database {
    inner: Arc<Inner>,
    closed: bool,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("name", &self.inner.name)
            .finish_non_exhaustive()
    }
}

impl Database {
    /// Opens the database in directory `path` (made if missing), or a new
    /// one in memory for [`MEMORY`]; `options` as [`options`] reads them.
    /// A directory this process has open already is shared (its options
    /// then are the first opening's).  An encrypted one needs its key:
    /// [`open_with`](Self::open_with).
    pub fn open(path: &str, options_text: &str) -> Result<Self, String> {
        let (opts, schedules) = read_options(options_text, path == MEMORY)?;
        Self::open_as(path, opts, schedules).map_err(|e| e.to_string())
    }

    /// [`open`](Self::open) with the engine's own options — [`options`]
    /// reads them from a text, this platform's defaults from an empty one
    /// —, [`Options::encryption_key`] among them: a new database is made
    /// encrypted under it, an existing one opens only with the key it is
    /// under.  A directory open already is shared with who gives its key,
    /// and refused to others.  Schedules do not run.
    ///
    /// ```
    /// use nucleus_embedded::{Database, OpenError, PageCipher, options};
    ///
    /// # let dir = std::env::temp_dir().join(format!("nce-doc-{}", std::process::id()));
    /// # let dir = dir.to_str().unwrap();
    /// let mut o = options("cache=16MB", false)?;
    /// o.encryption_key = Some(PageCipher::new([7; 32]));
    /// let db = Database::open_with(dir, o)?;
    /// db.close()?;
    /// let e = Database::open_with(dir, options("", false)?).unwrap_err();
    /// assert!(matches!(e, OpenError::KeyNeeded(_)));
    /// # std::fs::remove_dir_all(dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open_with(path: &str, options: Options) -> Result<Self, OpenError> {
        Self::open_as(path, options, false)
    }

    fn open_as(path: &str, opts: Options, schedules: bool) -> Result<Self, OpenError> {
        if path == MEMORY {
            let db = nucleus_kv::Database::open_in_memory(opts).map_err(|e| e.to_string())?;
            return Ok(Self::start(path.to_string(), db, None, schedules));
        }
        if path.is_empty() {
            return Err(OpenError::Other("give a directory, or :memory:".into()));
        }
        let key = if THREADS {
            std::fs::create_dir_all(path).map_err(|e| format!("{path}: {e}"))?;
            std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?
        } else {
            // In the browser's pool, by its name.
            Path::new("/").join(path.trim_start_matches('/'))
        };
        let mut open = lock(opened());
        let there = open.get(&key).and_then(Weak::upgrade);
        let db = there.as_ref().and_then(|i| lock(&i.kv).clone());
        if let (Some(inner), Some(db)) = (there, db) {
            let given = opts.encryption_key.as_ref();
            if !db.is_key(given) {
                let (problem, why) = if given.is_none() {
                    (KeyProblem::Needed, "encrypted; its key is needed")
                } else if db.is_key(None) {
                    (KeyProblem::NotEncrypted, "not encrypted")
                } else {
                    (KeyProblem::Wrong, "sealed under another key")
                };
                let message = format!("{path} is open in this process, and {why}");
                return Err(OpenError::of(Some(problem), message));
            }
            inner.handles.fetch_add(1, Ordering::SeqCst);
            return Ok(Self {
                inner,
                closed: false,
            });
        }
        let db = match pool()? {
            Some(pool) => nucleus_kv::Database::open_on(pool, &key, opts),
            None => nucleus_kv::Database::open(&key, opts),
        }
        .map_err(|e| OpenError::of(e.key_problem(), format!("{path}: {e}")))?;
        let d = Self::start(path.to_string(), db, Some(key.clone()), schedules);
        open.insert(key, Arc::downgrade(&d.inner));
        Ok(d)
    }

    fn start(
        name: String,
        db: nucleus_kv::Database,
        key: Option<PathBuf>,
        schedules: bool,
    ) -> Self {
        let db = Arc::new(db);
        let kv: Arc<dyn Kv> = db.clone();
        let config = Config {
            auth: Arc::new(Trust),
            registry: registry(),
            // A connection closed ends its session after its statement.
            client_check: None,
            ..Config::default()
        };
        let stop = Stop::new();
        // Without threads (WASI) the sessions do it all: the embedding
        // columns' jobs, checkpoints at commits.
        let background = if THREADS {
            vec![
                nucleus_server::maintain_with(
                    Arc::clone(&kv),
                    stop.clone(),
                    Arc::clone(&config.registry),
                ),
                // The embedding columns' jobs (§M14.22 E4b), off the sessions.
                nucleus_sql::embedding::serve(Arc::clone(&kv), Arc::clone(&config.registry)),
            ]
        } else {
            Vec::new()
        };
        let schedules = (THREADS && schedules).then(|| {
            nucleus_sql::schedules::serve(Arc::clone(&kv), Arc::clone(&config.registry), true)
        });
        Self {
            inner: Arc::new(Inner {
                name,
                kv: Mutex::new(Some(db)),
                config,
                stop,
                background: Mutex::new(background),
                schedules: Mutex::new(schedules),
                sessions: Mutex::new(Vec::new()),
                next_id: AtomicU32::new(1),
                handles: AtomicUsize::new(1),
                key,
            }),
            closed: false,
        }
    }

    /// What it was opened as: `:memory:` or its directory.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The engine (for Rust programs that use it directly).
    pub fn kv(&self) -> Option<Arc<dyn Kv>> {
        lock(&self.inner.kv).clone().map(|db| db as Arc<dyn Kv>)
    }

    /// A new session driven by the bytes given to it, on the caller's
    /// thread ([`nucleus_server::Exchange`]): for a platform without
    /// threads, the browser's WebAssembly.  Nothing waits mid-statement,
    /// so a client sends `COPY` data with its `COPY` and fetches results
    /// whole.  It keeps the engine until dropped (a [`close`](Self::close)
    /// leaves it be).
    pub fn exchange(&self) -> Result<nucleus_server::Exchange, String> {
        let kv = self.kv().ok_or("the database is closed")?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        Ok(nucleus_server::Exchange::new(
            kv,
            self.inner.config.clone(),
            id,
        ))
    }

    /// A new session, served on a thread of its own until the connection
    /// closes.
    pub fn connect(&self) -> Result<Connection, String> {
        // Under the sessions' lock: a close that took the engine first
        // finds this one's session (it took the engine after) or this one
        // finds none.
        let mut sessions = lock(&self.inner.sessions);
        let kv = self.kv().ok_or("the database is closed")?;
        let pipes = Arc::new(Pipes::default());
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let config = self.inner.config.clone();
        let server = ServerEnd(Arc::clone(&pipes));
        let client = Arc::clone(&pipes) as Arc<dyn Peer>;
        let requests = Arc::new(OnceLock::new());
        let of = Arc::clone(&requests);
        let thread = nucleus_platform::session_thread(format!("nucleus session {id}"))
            .spawn(move || {
                let _ = nucleus_server::handle_native_in_process(
                    Box::new(server),
                    kv,
                    &config,
                    id,
                    &of,
                    client,
                );
            })
            .map_err(|e| format!("a session's thread: {e}"))?;
        sessions.retain(|s| !s.thread.is_finished());
        sessions.push(Session {
            pipes: Arc::clone(&pipes),
            thread,
        });
        Ok(Connection { pipes, requests })
    }

    /// Closes this handle; the last one open closes the database: its
    /// sessions end (each after its statement), its background threads
    /// stop, it checkpoints, and the directory is free again.
    pub fn close(mut self) -> Result<(), String> {
        self.close_handle()
    }

    fn close_handle(&mut self) -> Result<(), String> {
        if std::mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        let inner = &self.inner;
        let mut open = self.inner.key.as_ref().map(|_| lock(opened()));
        if inner.handles.fetch_sub(1, Ordering::SeqCst) != 1 {
            return Ok(());
        }
        if let (Some(open), Some(key)) = (open.as_mut(), &inner.key) {
            open.remove(key);
        }
        let Some(kv) = lock(&inner.kv).take() else {
            return Ok(());
        };
        drop(open);
        let sessions = std::mem::take(&mut *lock(&inner.sessions));
        for s in &sessions {
            s.pipes.close();
        }
        for s in sessions {
            let _ = s.thread.join();
        }
        // (Stopped as it is dropped.)
        drop(lock(&inner.schedules).take());
        inner.stop.stop();
        nucleus_sql::embedding::stop(&*kv);
        for t in std::mem::take(&mut *lock(&inner.background)) {
            let _ = t.join();
        }
        // The last reference: dropping it releases the directory.
        let result = kv.checkpoint().map_err(|e| e.to_string());
        drop(kv);
        result
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.close_handle();
    }
}

// ------------------------------------------------------------------ pipes

/// One direction of bytes between a connection and its session.
#[derive(Default)]
struct Pipe {
    state: Mutex<PipeState>,
    changed: Condvar,
    /// Bytes waiting, or anything once closed: what a reader spins on.
    ready: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct PipeState {
    data: VecDeque<u8>,
    closed: bool,
}

impl Pipe {
    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut s = lock(&self.state);
        while !s.closed && s.data.len() >= PIPE_BUFFER {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the connection is closed",
            ));
        }
        let n = buf.len().min(PIPE_BUFFER - s.data.len());
        s.data.extend(&buf[..n]);
        self.ready.store(true, Ordering::Release);
        self.changed.notify_all();
        Ok(n)
    }

    /// Bytes into `buf`: 0 once closed and drained; `TimedOut` after
    /// `timeout` without any.
    fn read(&self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        let spin = Instant::now();
        while !self.ready.load(Ordering::Acquire) && spin.elapsed() < SPIN {
            std::hint::spin_loop();
        }
        let mut s = lock(&self.state);
        while s.data.is_empty() && !s.closed {
            s = match deadline {
                None => self.changed.wait(s).unwrap_or_else(|e| e.into_inner()),
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "no reply in time"));
                    }
                    self.changed
                        .wait_timeout(s, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
        let n = buf.len().min(s.data.len());
        let (a, b) = s.data.as_slices();
        let from_a = n.min(a.len());
        buf[..from_a].copy_from_slice(&a[..from_a]);
        buf[from_a..n].copy_from_slice(&b[..n - from_a]);
        s.data.drain(..n);
        self.ready
            .store(!s.data.is_empty() || s.closed, Ordering::Release);
        self.changed.notify_all();
        Ok(n)
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.ready.store(true, Ordering::Release);
        self.changed.notify_all();
    }
}

/// A connection's two pipes: to its session and back.
#[derive(Default)]
struct Pipes {
    to_server: Pipe,
    to_client: Pipe,
}

impl Pipes {
    fn close(&self) {
        self.to_server.close();
        self.to_client.close();
    }
}

/// The session ended from another (`nc_end_session`): its wait for the
/// client's next message is over.
impl Peer for Pipes {
    fn gone(&self) -> bool {
        lock(&self.to_server.state).closed
    }
    fn readable(&self, most: Duration) -> bool {
        let pipe = &self.to_server;
        let s = (pipe.changed)
            .wait_timeout_while(lock(&pipe.state), most, |s| s.data.is_empty() && !s.closed)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        !s.data.is_empty() || s.closed
    }
    fn keep_alive(&self, _: bool) {}
    fn end(&self, _runs: bool) {
        // What it still answers reaches the client: the session closes
        // the pipe back as it goes.
        self.to_server.close();
    }
}

/// The session's end: what the protocol's server reads and writes.
struct ServerEnd(Arc<Pipes>);

impl Read for ServerEnd {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.to_server.read(buf, None)
    }
}

impl Write for ServerEnd {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.to_client.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ServerEnd {
    fn drop(&mut self) {
        // The session ended: the client reads what is left, then the end.
        self.0.close();
    }
}

/// A client's end of one session: the bytes of the nucleus protocol, as
/// a socket would carry them.  Dropping it ends the session.
pub struct Connection {
    pipes: Arc<Pipes>,
    /// The session's requests, once it has logged in.
    requests: Arc<OnceLock<Arc<nucleus_sql::cancel::Requests>>>,
}

impl Connection {
    /// Sends all of `buf` (waiting while the session has a full pipe
    /// unread).
    pub fn send(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.pipes.to_server.write(buf)?;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// What the session sent, into `buf`: waits for at least a byte (up to
    /// `timeout`, else `TimedOut`); 0 once the session has ended.
    pub fn recv(&self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        self.pipes.to_client.read(buf, timeout)
    }

    /// Cancels request `request` of this session, from any thread: the
    /// session's `Q`, `O`, `w` and `k` messages counted from 1 (DOCS.md
    /// §10, *Cancellation*).  `true` if it was still to be answered — it
    /// ends with `57014`, unless it finishes first —, `false` if it was
    /// answered already, or the session has not said its Welcome: nothing
    /// is stopped then, never the request after it.  The session goes on.
    ///
    /// A client over the connection
    /// (`nucleus_client::Client::over_dialed`) counts them itself: its
    /// `cancel_token()` is the simpler way there.
    pub fn cancel(&self, request: u64) -> bool {
        self.requests.get().is_some_and(|r| r.cancel(request))
    }

    /// Ends the session (it finishes the statement it runs first).
    pub fn close(&self) {
        self.pipes.close();
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.recv(buf, None)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipes.to_server.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
