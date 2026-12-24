// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client's request given up while it runs (DOCS.md §10, `q`).
//!
//! A cancellation names one request of one session: the session's
//! requests are numbered from 1, by its client and its server alike, and
//! [`Requests::cancel`] stops that one alone — the statement it runs ends
//! with `57014` where it would look at its deadline
//! ([`crate::budget`]), and the session goes on.  One that comes late,
//! its request answered already, does nothing: the request after it is
//! never stopped in its place (PostgreSQL's `CancelRequest` names the
//! session only, and stops whatever runs when it arrives).  One that
//! comes early — requests sent one after another without waiting for
//! their answers — is kept until its request starts.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::error::{Error, Result};

/// A wait looks this often whether its request is cancelled.
const SLICE: Duration = Duration::from_millis(100);

/// Waits up to `total` with `step`, given a part of it at a time until it
/// answers `true`; between two, `check` may end the wait.
pub fn wait(
    total: Duration,
    check: impl Fn() -> Result<()>,
    mut step: impl FnMut(Duration) -> Result<bool>,
) -> Result<()> {
    // (Without threads nothing cancels it, and a step does not wait.)
    let alone = cfg!(all(target_family = "wasm", not(target_feature = "atomics")));
    let slice = if alone { total } else { SLICE };
    let mut left = total;
    loop {
        check()?;
        let part = left.min(slice);
        left -= part;
        if step(part)? || left.is_zero() {
            return Ok(());
        }
    }
}

/// Cancellations kept for requests not yet begun, at most.
const EARLY: usize = 64;

/// A session's requests, as a cancellation sees them.
#[derive(Debug, Default)]
pub struct Requests {
    /// The request that runs is cancelled: read at every look at the
    /// deadline, by its workers too.
    stop: AtomicBool,
    /// The client went away: this request and every later one is stopped.
    gone: AtomicBool,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The last request begun.
    last: u64,
    /// Whether it still runs.
    running: bool,
    /// Requests cancelled before they began.
    early: Vec<u64>,
}

impl Requests {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session's next request begins; it runs until the guard drops.
    pub fn begin(self: &Arc<Self>) -> Running {
        let mut s = self.state();
        s.last += 1;
        s.running = true;
        let n = s.last;
        let stop = s.early.contains(&n) || self.gone.load(Ordering::Acquire);
        s.early.retain(|&e| e > n);
        self.stop.store(stop, Ordering::Release);
        Running(Arc::clone(self))
    }

    /// Request `n` cancelled: whether it was still to be answered (running,
    /// or not begun) — `false`: answered already, nothing stopped.
    pub fn cancel(&self, n: u64) -> bool {
        let mut s = self.state();
        if n == s.last && s.running {
            self.stop.store(true, Ordering::Release);
            return true;
        }
        if n > s.last && s.early.len() < EARLY {
            if !s.early.contains(&n) {
                s.early.push(n);
            }
            return true;
        }
        false
    }

    /// The session's client is gone: the request that runs is stopped, and
    /// so is each it sent after it.  Nobody waits for their answers.
    pub fn client_gone(&self) {
        let _s = self.state();
        self.gone.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
    }

    /// The request that runs now, if one does.
    pub fn running(&self) -> Option<u64> {
        let s = self.state();
        s.running.then_some(s.last)
    }

    /// Whether the request that runs is cancelled.
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// `57014` if the request that runs is cancelled.
    pub fn check(&self) -> Result<()> {
        if self.stopped() {
            return Err(Error::query_canceled(
                if self.gone.load(Ordering::Acquire) {
                    "canceling statement: its client is gone"
                } else {
                    "canceling statement due to user request"
                },
            ));
        }
        Ok(())
    }
}

/// A request that runs ([`Requests::begin`]).
#[derive(Debug)]
pub struct Running(Arc<Requests>);

impl Drop for Running {
    fn drop(&mut self) {
        // Under the lock a cancellation takes: one of this request is
        // before this, and undone here, or after, and finds it ended.
        let mut s = self.0.state();
        s.running = false;
        self.0
            .stop
            .store(self.0.gone.load(Ordering::Acquire), Ordering::Release);
    }
}

/// The secret a cancellation proves itself with: the server gives it to
/// the session's client alone, at its login.
pub type Secret = [u8; 16];

type Open = BTreeMap<u32, Vec<(Secret, Arc<Requests>)>>;

/// The process's sessions a cancellation can reach, by the number their
/// clients know (several of one number: a process may run several
/// servers).
static OPEN: Mutex<Open> = Mutex::new(BTreeMap::new());

fn open() -> MutexGuard<'static, Open> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A session [`cancel`] reaches, until dropped.
pub struct Reachable {
    id: u32,
    secret: Secret,
}

impl Reachable {
    /// Session `id`'s `requests` are cancelled by who knows `secret`
    /// (random, of this session alone).
    pub fn new(id: u32, secret: Secret, requests: &Arc<Requests>) -> Self {
        open()
            .entry(id)
            .or_default()
            .push((secret, Arc::clone(requests)));
        Self { id, secret }
    }

    /// What its client is told.
    pub fn secret(&self) -> &Secret {
        &self.secret
    }
}

impl Drop for Reachable {
    fn drop(&mut self) {
        let mut all = open();
        if let Some(l) = all.get_mut(&self.id) {
            l.retain(|(s, _)| *s != self.secret);
            if l.is_empty() {
                all.remove(&self.id);
            }
        }
    }
}

/// Cancels request `n` of session `id`, whose secret `secret` is: whether
/// it was still to be answered.  `false` too for a session or a secret
/// there is none of — which of them it was is not told.
pub fn cancel(id: u32, secret: &Secret, n: u64) -> bool {
    let requests = open().get(&id).and_then(|l| {
        l.iter()
            .find(|(s, _)| nucleus_crypto::constant_time_eq(s, secret))
            .map(|(_, r)| Arc::clone(r))
    });
    requests.is_some_and(|r| r.cancel(n))
}

/// The session's requests a statement's budget carries (to its workers
/// too); equal when the same session's.
#[derive(Clone, Debug, Default)]
pub struct Of(pub Option<Arc<Requests>>);

impl PartialEq for Of {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl Eq for Of {}

impl Of {
    /// [`Requests::check`].
    pub fn check(&self) -> Result<()> {
        self.0.as_ref().map_or(Ok(()), |r| r.check())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancellation_stops_its_request_alone() {
        let r = Arc::new(Requests::default());
        let one = r.begin();
        assert_eq!(r.running(), Some(1));
        assert!(r.check().is_ok());
        assert!(r.cancel(1));
        assert_eq!(r.check().unwrap_err().code, "57014");
        drop(one);
        assert!(r.check().is_ok(), "the session goes on");
        // Late: request 1 answered; the next is not stopped for it.
        assert!(!r.cancel(1));
        let two = r.begin();
        assert!(!r.cancel(1));
        assert!(r.check().is_ok(), "request 2 stopped for request 1");
        drop(two);
        // Early: 4 cancelled while 3 is still to come.
        assert!(r.cancel(4));
        let three = r.begin();
        assert!(r.check().is_ok(), "request 3 stopped for request 4");
        drop(three);
        let four = r.begin();
        assert!(r.check().is_err());
        drop(four);
        let _five = r.begin();
        assert!(r.check().is_ok());
    }

    #[test]
    fn a_session_is_reached_with_its_secret_alone() {
        let (a, b) = (Arc::new(Requests::default()), Arc::new(Requests::default()));
        let id = u32::MAX - 7;
        let of_a = Reachable::new(id, [1; 16], &a);
        let _of_b = Reachable::new(id, [2; 16], &b);
        let (_ra, _rb) = (a.begin(), b.begin());
        assert!(!cancel(id, &[3; 16], 1), "a secret of none");
        assert!(!cancel(id - 1, &[1; 16], 1), "a session of none");
        assert!(cancel(id, &[1; 16], 1));
        assert!(a.stopped() && !b.stopped());
        drop(of_a);
        assert!(!cancel(id, &[1; 16], 1), "a session that ended");
    }

    #[test]
    fn a_client_that_is_gone_stops_all_it_sent() {
        let r = Arc::new(Requests::default());
        let one = r.begin();
        r.client_gone();
        assert_eq!(r.check().unwrap_err().code, "57014");
        drop(one);
        let _two = r.begin();
        assert!(r.check().is_err(), "sent before it went, never read");
    }

    #[test]
    fn early_cancellations_are_bounded() {
        let r = Arc::new(Requests::default());
        let kept = (1..1_000).filter(|&n| r.cancel(n)).count();
        assert_eq!(kept, EARLY);
    }
}
