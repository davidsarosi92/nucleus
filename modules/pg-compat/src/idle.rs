// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A session that listens (`LISTEN`) and idles waits for two things: its
//! client's next request and a notification (PLAN.md §M30 A7).  The
//! connection's own thread waits for the notification; another, started
//! as a session first waits so, watches the socket and ends that wait.
//! It only looks: all reading and writing stays the connection's thread's,
//! as a TLS session needs.  A connection that never listens has no second
//! thread and reads as before.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use nucleus_server::Peer;
use nucleus_sql::ext::notify::Mailbox;

/// A look at the socket is this long at most: how late a connection that
/// ended meanwhile lets go of it.
const LOOK: Duration = Duration::from_secs(1);
/// Nothing waits longer at once.
const SLICE: Duration = Duration::from_secs(30);

/// What a wait ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Came {
    /// Something to read of the client's (or its end).
    Request,
    /// A notification.
    Notifications,
}

#[derive(Default)]
struct State {
    /// The socket is to be watched, for whom.
    watch: Option<Arc<Mailbox>>,
    /// It was, and there is something to read.
    readable: bool,
    /// The connection ended.
    over: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, peer: &dyn Peer) {
        loop {
            let s = self
                .changed
                .wait_timeout_while(self.lock(), SLICE, |s| s.watch.is_none() && !s.over)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if s.over {
                return;
            }
            if s.watch.is_none() {
                continue;
            }
            drop(s);
            if peer.readable(LOOK) {
                let mut s = self.lock();
                s.readable = true;
                if let Some(m) = s.watch.take() {
                    m.poke();
                }
            }
        }
    }
}

/// Watches a connection for its client's next request.
pub struct Arrivals {
    peer: Arc<dyn Peer>,
    shared: Option<Arc<Shared>>,
}

impl Arrivals {
    /// Of the client at `peer`.
    pub fn new(peer: Arc<dyn Peer>) -> Self {
        Self { peer, shared: None }
    }

    /// Waits for a request or a notification.
    pub fn wait(&mut self, mailbox: &Arc<Mailbox>) -> Came {
        if self.shared.is_none() {
            let shared = Arc::new(Shared::default());
            let (its, peer) = (Arc::clone(&shared), Arc::clone(&self.peer));
            let started = std::thread::Builder::new()
                .name("nucleus pg listener".into())
                .spawn(move || its.run(&*peer));
            if started.is_err() {
                // (Heard with the client's next request, then.)
                return Came::Request;
            }
            self.shared = Some(shared);
        }
        let shared = self.shared.as_ref().expect("just started");
        loop {
            {
                let mut s = shared.lock();
                if std::mem::take(&mut s.readable) {
                    return Came::Request;
                }
                if s.watch.is_none() {
                    s.watch = Some(Arc::clone(mailbox));
                    shared.changed.notify_all();
                }
            }
            // (Still watched for as it returns: the next wait goes on.)
            if mailbox.wait(SLICE) {
                return Came::Notifications;
            }
        }
    }
}

impl Drop for Arrivals {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.lock().over = true;
            s.changed.notify_all();
        }
    }
}
