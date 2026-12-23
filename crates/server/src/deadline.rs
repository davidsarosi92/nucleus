// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A connection's login deadline: one that has not logged in within
//! [`Config::login_timeout`](crate::Config::login_timeout) is shut down —
//! a client that connects and says nothing, or a byte at a time, holds
//! its thread no longer (PostgreSQL's `authentication_timeout`, 60 s).
//!
//! One thread for every connection logging in watches their deadlines
//! and shuts a late one's socket down, which ends the read its session
//! waits in — on every platform, TLS or not, where a socket's read
//! timeout would reach only the handle it was set on (Windows) and would
//! bound each read, not the login.

use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// PostgreSQL's `authentication_timeout`.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);

/// The reaper's longest sleep while it watches, and while it watches none
/// (so it never waits unbounded).
const LONGEST_SLEEP: Duration = Duration::from_secs(1);
const IDLE_SLEEP: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Watched {
    next: u64,
    due: HashMap<u64, (Instant, TcpStream)>,
}

struct Reaper {
    watched: Mutex<Watched>,
    changed: Condvar,
}

/// The reaper, started with its thread on first use; `None` when the
/// thread could not start (no deadlines then).
fn reaper() -> Option<&'static Reaper> {
    static REAPER: OnceLock<Option<&'static Reaper>> = OnceLock::new();
    *REAPER.get_or_init(|| {
        let r: &'static Reaper = Box::leak(Box::new(Reaper {
            watched: Mutex::default(),
            changed: Condvar::new(),
        }));
        std::thread::Builder::new()
            .name("nucleus login deadlines".into())
            .spawn(move || r.run())
            .ok()
            .map(|_| r)
    })
}

impl Reaper {
    fn run(&self) {
        let mut w = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            w.due.retain(|_, (at, socket)| {
                if *at > now {
                    return true;
                }
                // (Gone already: nothing to end.)
                let _ = socket.shutdown(Shutdown::Both);
                false
            });
            let next = w.due.values().map(|(at, _)| *at).min();
            let sleep = next.map_or(IDLE_SLEEP, |at| {
                at.saturating_duration_since(now).min(LONGEST_SLEEP)
            });
            w = self
                .changed
                .wait_timeout(w, sleep)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// A connection's deadline to log in, until dropped (logged in, or the
/// connection ended).
#[must_use = "the deadline ends when this is dropped"]
pub struct LoginDeadline(Option<u64>);

impl LoginDeadline {
    /// `stream` shut down unless this is dropped `within` from now;
    /// `None`: no deadline.  (No clone of the socket, or no thread for
    /// the deadlines: none.)
    pub fn start(stream: &TcpStream, within: Option<Duration>) -> Self {
        let id = (|| {
            let at = Instant::now().checked_add(within?)?;
            let socket = stream.try_clone().ok()?;
            let r = reaper()?;
            let mut w = r.watched.lock().unwrap_or_else(|e| e.into_inner());
            let id = w.next;
            w.next += 1;
            w.due.insert(id, (at, socket));
            r.changed.notify_one();
            Some(id)
        })();
        Self(id)
    }
}

impl Drop for LoginDeadline {
    fn drop(&mut self) {
        if let (Some(id), Some(r)) = (self.0, reaper()) {
            r.watched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .due
                .remove(&id);
        }
    }
}
