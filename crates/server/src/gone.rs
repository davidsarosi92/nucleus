// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client that goes away while its statement runs (gh #68): the session
//! reads nothing then, so it would not know before the statement's end,
//! and an autocommit write would be committed for nobody.  Every
//! [`Config::client_check`](crate::Config::client_check) the connections
//! whose request still runs since the last look are asked whether their
//! client is still there ([`nucleus_platform::net::hung_up`]); one's that
//! is not is stopped as a cancellation stops it, and so is whatever it
//! sent after it ([`Requests::client_gone`]).
//!
//! PostgreSQL's `client_connection_check_interval` (its documentation),
//! which each backend does for itself, from a timer; here one thread
//! looks for all of them, so a statement pays nothing for it and one that
//! ends within the interval is never looked at.  A client that vanished
//! without a word — its network gone, its machine asleep — closes
//! nothing: TCP's keepalive finds it out, on only while a statement runs,
//! so that a session that idles outlives a closed lid as before.

use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use nucleus_sql::ext::Requests;

/// How often a running statement's client is looked for, unless told
/// otherwise.
pub const CLIENT_CHECK: Duration = Duration::from_secs(1);

/// The thread's sleep while it watches no connection (so it never waits
/// unbounded).
const IDLE_SLEEP: Duration = Duration::from_secs(30);

/// A connection as this sees it.
pub trait Peer: Send + Sync {
    /// Whether the client's side is closed, or the connection broken.
    fn gone(&self) -> bool;
    /// Waits at most `most` until a read of the connection would not
    /// wait; what there is stays unread.
    fn readable(&self, most: Duration) -> bool;
    /// TCP's keepalive on or off, where there is one.
    fn keep_alive(&self, on: bool);
    /// Ends the session's wait for its client, the session ended from
    /// another ([`Requests::end`]): what it reads next is the end — and,
    /// unless a statement `runs` whose answer is still to go out, the
    /// connection is closed.
    fn end(&self, runs: bool);
}

impl Peer for TcpStream {
    fn gone(&self) -> bool {
        nucleus_platform::net::hung_up(self)
    }
    fn readable(&self, most: Duration) -> bool {
        nucleus_platform::net::readable(self, most)
    }
    fn keep_alive(&self, on: bool) {
        // (Refused: a close is still seen.)
        let _ = nucleus_platform::net::keep_alive(self, on);
    }
    fn end(&self, runs: bool) {
        // (Gone already: nothing to end.)
        let _ = if runs {
            self.shutdown(Shutdown::Read)
        } else {
            nucleus_platform::net::shutdown_waking(self)
        };
    }
}

#[cfg(unix)]
impl Peer for std::os::unix::net::UnixStream {
    fn gone(&self) -> bool {
        nucleus_platform::net::hung_up_local(self)
    }
    fn readable(&self, most: Duration) -> bool {
        nucleus_platform::net::readable_local(self, most)
    }
    fn keep_alive(&self, _: bool) {}
    fn end(&self, runs: bool) {
        let _ = self.shutdown(if runs { Shutdown::Read } else { Shutdown::Both });
    }
}

struct Client {
    peer: Arc<dyn Peer>,
    requests: Arc<Requests>,
    every: Duration,
    due: Instant,
    /// The request that ran at the last look.
    seen: Option<u64>,
    /// Keepalive is on.
    probing: bool,
}

impl Client {
    /// One look: whether to go on looking.
    fn look(&mut self) -> bool {
        let runs = self.requests.running();
        let long = runs.is_some() && runs == self.seen;
        self.seen = runs;
        if long != self.probing {
            self.peer.keep_alive(long);
            self.probing = long;
        }
        if long && self.peer.gone() {
            self.requests.client_gone();
            return false;
        }
        true
    }
}

#[derive(Default)]
struct Watched {
    next: u64,
    clients: HashMap<u64, Client>,
}

struct Watcher {
    watched: Mutex<Watched>,
    changed: Condvar,
}

/// The watcher, started with its thread on first use; `None` when the
/// thread could not start (nobody is looked for then).
fn watcher() -> Option<&'static Watcher> {
    static WATCHER: OnceLock<Option<&'static Watcher>> = OnceLock::new();
    *WATCHER.get_or_init(|| {
        let w: &'static Watcher = Box::leak(Box::new(Watcher {
            watched: Mutex::default(),
            changed: Condvar::new(),
        }));
        std::thread::Builder::new()
            .name("nucleus client checks".into())
            .spawn(move || w.run())
            .ok()
            .map(|_| w)
    })
}

impl Watcher {
    fn run(&self) {
        let mut w = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            w.clients.retain(|_, c| {
                if c.due > now {
                    return true;
                }
                c.due = now + c.every;
                c.look()
            });
            let next = w.clients.values().map(|c| c.due).min();
            let sleep = next.map_or(IDLE_SLEEP, |at| {
                at.saturating_duration_since(now).min(IDLE_SLEEP)
            });
            w = self
                .changed
                .wait_timeout(w, sleep)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// A session whose client is looked for while a request of its runs
/// ([`Requests::begin`]), and whose connection another session can end
/// ([`Requests::end`]), until dropped.
#[must_use = "the client is looked for until this is dropped"]
pub struct ClientCheck {
    id: Option<u64>,
    requests: Arc<Requests>,
}

impl ClientCheck {
    /// `requests`, of the client at `peer`, looked at `every` so often
    /// (`None`, or no connection to look at: never), and closed when the
    /// session is ended.
    pub fn start(
        peer: Option<Arc<dyn Peer>>,
        requests: &Arc<Requests>,
        every: Option<Duration>,
    ) -> Self {
        if let Some(peer) = peer.clone() {
            requests.on_end(Some(Arc::new(move |runs| peer.end(runs))));
        }
        let id = (|| {
            let (peer, every) = (peer?, every?);
            let r = watcher()?;
            let mut w = r.watched.lock().unwrap_or_else(|e| e.into_inner());
            let id = w.next;
            w.next += 1;
            w.clients.insert(
                id,
                Client {
                    peer,
                    requests: Arc::clone(requests),
                    every,
                    due: Instant::now() + every,
                    seen: None,
                    probing: false,
                },
            );
            r.changed.notify_one();
            Some(id)
        })();
        Self {
            id,
            requests: Arc::clone(requests),
        }
    }
}

impl Drop for ClientCheck {
    fn drop(&mut self) {
        // (The connection held no longer.)
        self.requests.on_end(None);
        if let (Some(id), Some(r)) = (self.id, watcher()) {
            r.watched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clients
                .remove(&id);
        }
    }
}
