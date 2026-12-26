// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! A pool of connections shared by threads, as the Python driver's
//! `nucleus.Pool` (DOCS.md §11, "A pool").
//!
//! ```no_run
//! use nucleus_client::{Config, Pool, PoolOptions};
//! let pool = Pool::new(Config::default(), PoolOptions { max_size: 10, ..PoolOptions::default() });
//! pool.execute("INSERT INTO t VALUES ($1)", &[1i64.into()])?;   // a connection for a statement
//! pool.transaction(|c| {                                        // … for a transaction
//!     c.execute("UPDATE t SET n = n + 1", &[])?;
//!     Ok(())
//! })?;
//! let mut c = pool.get()?;                                      // … until it is dropped
//! c.execute("SET statement_timeout = '2s'", &[])?;
//! # Ok::<(), nucleus_client::Error>(())
//! ```
//!
//! A connection given back — a [`Pooled`] dropped — is left as its login
//! left it before it is lent again: its transaction rolled back, then
//! `DISCARD ALL` (a server before 0.4.6: `RESET ALL`, `RESET ROLE`,
//! `UNSUBSCRIBE ALL`).  One that cannot be left clean, or has lived
//! `max_lifetime`, is closed instead; one idle past `max_idle` beyond
//! `min_size` is closed when next seen.  A wait past `timeout` is a
//! `53300` error.  (A cursor borrows its connection: none is left unread.)

use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{Client, Config, Error, ServerError, TxnStatus, Value};

/// A pool's limits.
#[derive(Clone, Debug)]
pub struct PoolOptions {
    /// Connections kept open.
    pub min_size: usize,
    /// The most open or being made at once.
    pub max_size: usize,
    /// The longest wait for one.
    pub timeout: Duration,
    /// A connection's life: closed when given back after it (`None`: no limit).
    pub max_lifetime: Option<Duration>,
    /// An idle connection's beyond `min_size` (`None`: no limit).
    pub max_idle: Option<Duration>,
    /// `false`: a connection given back only rolled back, its session as
    /// the borrower left it.
    pub reset: bool,
}

impl Default for PoolOptions {
    /// 0 to 10 connections, a 30 s wait, an hour's life, 10 minutes idle.
    fn default() -> Self {
        PoolOptions {
            min_size: 0,
            max_size: 10,
            timeout: Duration::from_secs(30),
            max_lifetime: Some(Duration::from_secs(3600)),
            max_idle: Some(Duration::from_secs(600)),
            reset: true,
        }
    }
}

/// A pool's counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolStats {
    /// Open or being made.
    pub size: usize,
    /// Idle.
    pub idle: usize,
    /// Lent.
    pub lent: usize,
    /// Threads waiting for one.
    pub waiting: usize,
}

struct Slot {
    client: Client,
    born: Instant,
    idle_since: Instant,
}

struct State {
    /// The most recently used last.
    idle: Vec<Slot>,
    lent: usize,
    making: usize,
    waiting: usize,
    closed: bool,
    /// Until a server says it has none.
    discard_all: bool,
}

impl State {
    fn size(&self) -> usize {
        self.idle.len() + self.lent + self.making
    }
}

type Make = dyn Fn() -> Result<Client, Error> + Send + Sync;

struct Inner {
    make: Box<Make>,
    options: PoolOptions,
    state: Mutex<State>,
    freed: Condvar,
}

/// A pool of connections, cheap to clone (each clone the same pool) and
/// safe to share between threads.
#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("options", &self.inner.options)
            .field("stats", &self.stats())
            .finish()
    }
}

fn pool_error(code: &str, message: String) -> Error {
    Error::Server(ServerError {
        code: code.into(),
        message,
        hint: None,
        said: Default::default(),
    })
}

impl Pool {
    /// A pool of connections to the server `config` names.
    pub fn new(config: Config, options: PoolOptions) -> Pool {
        Pool::with(move || Client::connect(config.clone()), options)
    }

    /// A pool of the connections `make` makes (a database in this process:
    /// `Client::over` its session).
    pub fn with(
        make: impl Fn() -> Result<Client, Error> + Send + Sync + 'static,
        options: PoolOptions,
    ) -> Pool {
        assert!(
            options.max_size >= 1 && options.min_size <= options.max_size,
            "a pool needs min_size <= max_size and max_size >= 1"
        );
        let pool = Pool {
            inner: Arc::new(Inner {
                make: Box::new(make),
                options,
                state: Mutex::new(State {
                    idle: Vec::new(),
                    lent: 0,
                    making: 0,
                    waiting: 0,
                    closed: false,
                    discard_all: true,
                }),
                freed: Condvar::new(),
            }),
        };
        pool.top_up();
        pool
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection, the caller's until the [`Pooled`] is dropped: one
    /// idle, a new one while the pool is under `max_size`, or the first
    /// given back within the pool's `timeout`.
    pub fn get(&self) -> Result<Pooled, Error> {
        self.get_timeout(self.inner.options.timeout)
    }

    /// [`Pool::get`], waiting at most `timeout`.
    pub fn get_timeout(&self, timeout: Duration) -> Result<Pooled, Error> {
        // None: a wait too long to count (`Duration::MAX`) — no limit.
        let deadline = Instant::now().checked_add(timeout);
        let mut stale = Vec::new();
        let taken = {
            let mut st = self.state();
            loop {
                if st.closed {
                    break Err(pool_error("08003", "the pool is closed".into()));
                }
                let now = Instant::now();
                let mut found = None;
                while let Some(slot) = st.idle.pop() {
                    if self.expired(&slot, now, st.size()) || slot.client.hung_up() {
                        stale.push(slot);
                        continue;
                    }
                    found = Some(slot);
                    break;
                }
                if let Some(slot) = found {
                    st.lent += 1;
                    break Ok(Some(slot));
                }
                if st.size() < self.inner.options.max_size {
                    st.making += 1;
                    break Ok(None);
                }
                let left = match deadline {
                    None => Some(Duration::from_secs(3600)),
                    Some(d) => d.checked_duration_since(now).filter(|d| !d.is_zero()),
                };
                let Some(left) = left else {
                    break Err(pool_error(
                        "53300",
                        format!(
                            "no connection came free within {} ms ({} lent; raise max_size, or give them back sooner)",
                            timeout.as_millis(),
                            self.inner.options.max_size
                        ),
                    ));
                };
                st.waiting += 1;
                st = self
                    .inner
                    .freed
                    .wait_timeout(st, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                st.waiting -= 1;
            }
        };
        let topped = !stale.is_empty() && self.inner.options.min_size > 0;
        for slot in stale {
            let _ = slot.client.close();
        }
        if topped {
            // Back to min_size beside the caller (here where there are no
            // threads).
            let p = self.clone();
            if std::thread::Builder::new()
                .spawn(move || p.top_up())
                .is_err()
            {
                self.top_up();
            }
        }
        let slot = match taken? {
            Some(slot) => slot,
            None => {
                let made = (self.inner.make)();
                let mut st = self.state();
                st.making -= 1;
                let client = match made {
                    Ok(c) => c,
                    Err(e) => {
                        self.inner.freed.notify_one();
                        return Err(e);
                    }
                };
                if st.closed {
                    drop(st);
                    let _ = client.close();
                    return Err(pool_error("08003", "the pool is closed".into()));
                }
                st.lent += 1;
                let now = Instant::now();
                Slot {
                    client,
                    born: now,
                    idle_since: now,
                }
            }
        };
        Ok(Pooled {
            slot: Some(slot),
            pool: self.clone(),
        })
    }

    /// `Client::execute` on a connection lent for that statement.
    pub fn execute(&self, sql: &str, params: &[Value]) -> Result<crate::Reply, Error> {
        self.get()?.execute(sql, params)
    }

    /// `Client::rows` on a connection lent for that statement.
    pub fn rows(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Error> {
        self.get()?.rows(sql, params)
    }

    /// `f` with a connection in a transaction block: committed when it
    /// returns `Ok`, rolled back when it returns an error (or panics),
    /// then given back (transaction mode).
    pub fn transaction<T>(
        &self,
        f: impl FnOnce(&mut Client) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut c = self.get()?;
        c.execute("BEGIN", &[])?;
        // A panic in `f` leaves the block open: the return rolls it back.
        match f(&mut c) {
            Ok(v) => {
                if c.status() != TxnStatus::Idle {
                    c.execute("COMMIT", &[])?;
                }
                Ok(v)
            }
            Err(e) => {
                if c.status() != TxnStatus::Idle {
                    let _ = c.execute("ROLLBACK", &[]);
                }
                Err(e)
            }
        }
    }

    /// Its counts.
    pub fn stats(&self) -> PoolStats {
        let st = self.state();
        PoolStats {
            size: st.size(),
            idle: st.idle.len(),
            lent: st.lent,
            waiting: st.waiting,
        }
    }

    /// Closes the idle connections now and each lent one when it is given
    /// back; [`Pool::get`] fails (`08003`) from then on.
    pub fn close(&self) {
        let idle = {
            let mut st = self.state();
            st.closed = true;
            std::mem::take(&mut st.idle)
        };
        self.inner.freed.notify_all();
        for slot in idle {
            let _ = slot.client.close();
        }
    }

    fn expired(&self, slot: &Slot, now: Instant, size: usize) -> bool {
        let o = &self.inner.options;
        if o.max_lifetime
            .is_some_and(|l| now.duration_since(slot.born) >= l)
        {
            return true;
        }
        o.max_idle
            .is_some_and(|l| now.duration_since(slot.idle_since) >= l)
            && size > o.min_size
    }

    /// Gives back `slot`: kept, or closed.
    fn put(&self, mut slot: Slot) {
        let keep = !self.state().closed && self.clean(&mut slot.client);
        let keep = keep
            && !self
                .inner
                .options
                .max_lifetime
                .is_some_and(|l| slot.born.elapsed() >= l);
        let mut st = self.state();
        st.lent -= 1;
        if keep && !st.closed {
            slot.idle_since = Instant::now();
            st.idle.push(slot);
            drop(st);
            self.inner.freed.notify_one();
            return;
        }
        drop(st);
        self.inner.freed.notify_one();
        let _ = slot.client.close();
        self.top_up();
    }

    /// Whether `c` was left as its login left it.
    fn clean(&self, c: &mut Client) -> bool {
        if c.lost {
            return false;
        }
        if c.status() != TxnStatus::Idle && c.execute("ROLLBACK", &[]).is_err() {
            return false;
        }
        if self.inner.options.reset && self.reset(c).is_err() {
            return false;
        }
        c.status() == TxnStatus::Idle && !c.broken
    }

    fn reset(&self, c: &mut Client) -> Result<(), Error> {
        if self.state().discard_all {
            match c.execute("DISCARD ALL", &[]) {
                Ok(_) => return Ok(()),
                // A server before 0.4.6: no DISCARD ALL.
                Err(Error::Server(e)) if e.code == "42601" || e.code == "0A000" => {
                    self.state().discard_all = false;
                }
                Err(e) => return Err(e),
            }
        }
        c.execute("RESET ALL", &[])?;
        c.execute("RESET ROLE", &[])?;
        c.execute("UNSUBSCRIBE ALL", &[])?;
        Ok(())
    }

    /// Back to `min_size` (each connection made outside the lock).
    fn top_up(&self) {
        loop {
            {
                let mut st = self.state();
                if st.closed || st.size() >= self.inner.options.min_size {
                    return;
                }
                st.making += 1;
            }
            let made = (self.inner.make)();
            let mut st = self.state();
            st.making -= 1;
            let Ok(client) = made else { return };
            if st.closed {
                drop(st);
                let _ = client.close();
                return;
            }
            let now = Instant::now();
            st.idle.insert(
                0,
                Slot {
                    client,
                    born: now,
                    idle_since: now,
                },
            );
            drop(st);
            self.inner.freed.notify_one();
        }
    }
}

/// A connection a [`Pool`] lent: a [`Client`] (through `Deref`), given
/// back when dropped.
pub struct Pooled {
    slot: Option<Slot>,
    pool: Pool,
}

impl std::fmt::Debug for Pooled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Pooled").field(&**self).finish()
    }
}

impl Deref for Pooled {
    type Target = Client;
    fn deref(&self) -> &Client {
        &self.slot.as_ref().expect("lent until dropped").client
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Client {
        &mut self.slot.as_mut().expect("lent until dropped").client
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.pool.put(slot);
        }
    }
}
