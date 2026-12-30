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
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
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

/// Why a session's statements stop ([`Requests::stop`]'s bits): the
/// request that runs was cancelled …
const REQUEST: u8 = 1;
/// … the statement that runs was, from another session …
const STATEMENT: u8 = 2;
/// … the client went away: this request and every later one is stopped …
const GONE: u8 = 4;
/// … or the session was ended from another: so is all it would run.
const ENDED: u8 = 8;

/// What a statement's text is kept to, for others to see (bytes).
const SHOWN: usize = 4096;

/// What ends a session's wait for its client ([`Requests::on_end`]).
type Closer = Arc<dyn Fn(bool) + Send + Sync>;

/// What ends a wait of the statement that runs ([`Requests::waking`]).
type Waker = Arc<dyn Fn() + Send + Sync>;

/// A session's requests, as a cancellation sees them, and what it runs.
#[derive(Default)]
pub struct Requests {
    /// Why it stops, if it does: read at every look at the deadline, by
    /// a statement's workers too.
    stop: AtomicU8,
    /// The session's number in `nc_catalog.sessions` (0: not listed).
    number: AtomicU64,
    state: Mutex<State>,
    closer: Mutex<Option<Closer>>,
    waker: Mutex<Option<Waker>>,
}

impl std::fmt::Debug for Requests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Requests")
            .field("stop", &self.stop)
            .field("number", &self.number)
            .finish_non_exhaustive()
    }
}

/// What a session does ([`Requests::doing`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doing {
    /// Whether a statement runs.
    pub active: bool,
    /// The statement that runs or ran last: its number in the session,
    /// from 1 (0: none yet).
    pub statement: u64,
    /// Its text, as much of it as is kept (`None`: not known).
    pub text: Option<String>,
    /// When it began (µs since 2000-01-01 UTC).
    pub started: i64,
    /// When the last one ended, or this one began.
    pub changed: i64,
    /// When the open transaction began.
    pub transaction: Option<i64>,
    /// The open transaction failed.
    pub failed: bool,
}

#[derive(Debug, Default)]
struct State {
    /// The last request begun.
    last: u64,
    /// Whether it still runs.
    running: bool,
    /// Requests cancelled before they began.
    early: Vec<u64>,
    /// The statement that runs or ran last, for `nc_catalog.sessions`;
    /// its text here, in a buffer used again.
    doing: Doing,
    text: String,
    has_text: bool,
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
        if s.early.contains(&n) {
            self.stop.fetch_or(REQUEST, Ordering::AcqRel);
        } else {
            self.stop.fetch_and(!REQUEST, Ordering::AcqRel);
        }
        s.early.retain(|&e| e > n);
        Running(Arc::clone(self))
    }

    /// Request `n` cancelled: whether it was still to be answered (running,
    /// or not begun) — `false`: answered already, nothing stopped.
    pub fn cancel(&self, n: u64) -> bool {
        let mut s = self.state();
        if n == s.last && s.running {
            self.stop.fetch_or(REQUEST, Ordering::AcqRel);
            drop(s);
            self.wake();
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
        let s = self.state();
        self.stop.fetch_or(GONE, Ordering::AcqRel);
        drop(s);
        self.wake();
    }

    /// `wake` is called when what runs is to stop, until the guard drops:
    /// for a wait that need not look at [`check`](Self::check) again and
    /// again.  To be looked at once after this, for a stop that came
    /// before.  One at a time.
    pub(crate) fn waking(&self, wake: impl Fn() + Send + Sync + 'static) -> Waking<'_> {
        *self.waker() = Some(Arc::new(wake));
        Waking(self)
    }

    fn waker(&self) -> MutexGuard<'_, Option<Waker>> {
        self.waker.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        // (Called with no lock held: it takes some of its own.)
        let wake = self.waker().clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// The session's next statement begins, at `now`: what others see of
    /// it, and may stop ([`cancel_statement`](Self::cancel_statement)).
    pub fn statement_begins(&self, text: Option<&str>, now: i64) {
        let mut s = self.state();
        self.stop.fetch_and(!STATEMENT, Ordering::AcqRel);
        s.text.clear();
        // (A long one's buffer is not kept.)
        s.text.shrink_to(SHOWN);
        s.has_text = text.is_some();
        if let Some(t) = text {
            let end = t.floor_char_boundary(SHOWN);
            s.text.push_str(&t[..end]);
        }
        s.doing.active = true;
        s.doing.statement += 1;
        s.doing.started = now;
        s.doing.changed = now;
        s.doing.transaction.get_or_insert(now);
    }

    /// It ended, at `now`, the session's transaction as it left it.
    pub fn statement_ends(&self, status: crate::session::TxnStatus, now: i64) {
        use crate::session::TxnStatus;
        let mut s = self.state();
        self.stop.fetch_and(!STATEMENT, Ordering::AcqRel);
        s.doing.active = false;
        s.doing.changed = now;
        if status == TxnStatus::Idle {
            s.doing.transaction = None;
        }
        s.doing.failed = status == TxnStatus::Failed;
    }

    /// What the session does.
    pub fn doing(&self) -> Doing {
        let s = self.state();
        Doing {
            text: s.has_text.then(|| s.text.clone()),
            ..s.doing.clone()
        }
    }

    /// Forgets the statement's text if it holds one of `values` (an
    /// erasure).
    pub(crate) fn erase(&self, values: &[String]) {
        let mut s = self.state();
        if values.iter().any(|v| s.text.contains(v.as_str())) {
            s.text.clear();
            s.has_text = false;
        }
    }

    /// The statement that runs stopped — only if it is statement `n` of
    /// the session, when given; its number, or `None`: it does not run
    /// (any more), and nothing was stopped.
    pub fn cancel_statement(&self, n: Option<u64>) -> Option<u64> {
        let s = self.state();
        let runs = s.doing.active && n.is_none_or(|n| n == s.doing.statement);
        let n = s.doing.statement;
        if runs {
            self.stop.fetch_or(STATEMENT, Ordering::AcqRel);
        }
        drop(s);
        if runs {
            self.wake();
        }
        runs.then_some(n)
    }

    /// The session ended from outside it: what runs is stopped (`57P01`),
    /// so is all it would run after, and its connection closed
    /// ([`on_end`](Self::on_end)) — its transaction rolls back.  `false`:
    /// it was ended already.
    pub fn end(&self) -> bool {
        let runs = {
            let s = self.state();
            if self.stop.fetch_or(ENDED, Ordering::AcqRel) & ENDED != 0 {
                return false;
            }
            s.running || s.doing.active
        };
        self.wake();
        let closer = self.closer().clone();
        if let Some(close) = closer {
            close(runs);
        }
        true
    }

    /// Whether [`end`](Self::end) was called.
    pub fn ended(&self) -> bool {
        self.stop.load(Ordering::Acquire) & ENDED != 0
    }

    fn closer(&self) -> MutexGuard<'_, Option<Closer>> {
        self.closer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How [`end`](Self::end) reaches a session that waits for its
    /// client: `close` is called once, with whether a statement still runs
    /// (whose answer, an error, is to reach the client first).  `None`:
    /// not any more.
    pub fn on_end(&self, close: Option<Closer>) {
        self.closer().clone_from(&close);
        // (Ended before there was one.)
        if self.ended()
            && let Some(close) = close
        {
            close(false);
        }
    }

    /// The session's number in `nc_catalog.sessions`, if it is listed.
    pub fn number(&self) -> Option<u64> {
        Some(self.number.load(Ordering::Acquire)).filter(|&n| n != 0)
    }

    pub(crate) fn set_number(&self, n: u64) {
        self.number.store(n, Ordering::Release);
    }

    /// The request that runs now, if one does.
    pub fn running(&self) -> Option<u64> {
        let s = self.state();
        s.running.then_some(s.last)
    }

    /// Whether what runs is to stop.
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire) != 0
    }

    /// `57014` if the request or the statement that runs is cancelled,
    /// `57P01` if the session was ended.
    pub fn check(&self) -> Result<()> {
        match self.stop.load(Ordering::Acquire) {
            0 => Ok(()),
            s if s & ENDED != 0 => Err(Error::admin_shutdown(
                "terminating the session: it was ended from another session",
            )),
            s if s & GONE != 0 => Err(Error::query_canceled(
                "canceling statement: its client is gone",
            )),
            _ => Err(Error::query_canceled(
                "canceling statement due to user request",
            )),
        }
    }
}

/// A wait that a stop ends ([`Requests::waking`]).
pub(crate) struct Waking<'a>(&'a Requests);

impl Drop for Waking<'_> {
    fn drop(&mut self) {
        *self.0.waker() = None;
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
        self.0.stop.fetch_and(!REQUEST, Ordering::AcqRel);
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
    fn a_statement_is_stopped_by_its_number_alone() {
        use crate::session::TxnStatus;
        let r = Arc::new(Requests::default());
        assert_eq!(r.cancel_statement(None), None, "nothing runs");
        r.statement_begins(Some("SELECT 1"), 10);
        assert_eq!(r.cancel_statement(Some(2)), None, "not begun");
        assert!(r.check().is_ok());
        assert_eq!(r.cancel_statement(Some(1)), Some(1));
        assert_eq!(r.check().unwrap_err().code, "57014");
        r.statement_ends(TxnStatus::InBlock, 20);
        assert!(r.check().is_ok(), "the session goes on");
        assert_eq!(r.cancel_statement(None), None, "between two");
        r.statement_begins(None, 30);
        assert_eq!(r.cancel_statement(Some(1)), None, "late");
        assert!(r.check().is_ok(), "statement 2 stopped for statement 1");
        let d = r.doing();
        assert_eq!((d.active, d.statement, d.text), (true, 2, None));
        assert_eq!((d.started, d.transaction), (30, Some(10)));
        r.statement_ends(TxnStatus::Idle, 40);
        assert_eq!(r.doing().transaction, None);
        // A cancelled request stays so past its statements' ends.
        let one = r.begin();
        r.statement_begins(None, 50);
        assert!(r.cancel(1));
        r.statement_ends(TxnStatus::Idle, 60);
        assert!(r.check().is_err());
        drop(one);
        assert!(r.check().is_ok());
    }

    #[test]
    fn a_session_ended_runs_nothing_more_and_is_closed_once() {
        use std::sync::atomic::AtomicUsize;
        let r = Arc::new(Requests::default());
        let closed = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&closed);
        r.on_end(Some(Arc::new(move |runs| {
            assert!(runs);
            c.fetch_add(1, Ordering::SeqCst);
        })));
        r.statement_begins(Some("SELECT 1"), 0);
        assert!(r.end());
        assert!(!r.end(), "ended already");
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(r.check().unwrap_err().code, "57P01");
        r.statement_ends(crate::session::TxnStatus::Idle, 0);
        let _next = r.begin();
        r.statement_begins(None, 0);
        assert_eq!(r.check().unwrap_err().code, "57P01");
    }

    #[test]
    fn a_long_text_is_cut_at_a_character() {
        let r = Requests::default();
        r.statement_begins(Some(&format!("x{}", "é".repeat(SHOWN))), 0);
        let text = r.doing().text.unwrap();
        assert_eq!(text.len(), SHOWN - 1);
        assert!(text.ends_with('é'));
    }

    #[test]
    fn early_cancellations_are_bounded() {
        let r = Arc::new(Requests::default());
        let kept = (1..1_000).filter(|&n| r.cancel(n)).count();
        assert_eq!(kept, EARLY);
    }
}
