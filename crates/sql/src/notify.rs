// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `LISTEN`, `UNLISTEN`, `NOTIFY` (PLAN.md §M30 A7), as PostgreSQL's
//! documentation describes them, and `NOTIFICATIONS`, which asks for what
//! came: a word sent to the sessions that listen, as the transaction that
//! sends it commits.
//!
//! Nothing is stored: a server's sessions pass them in memory, one hub a
//! database (a branch: its [`instance`]).  A session that is not connected
//! hears nothing of what was sent meanwhile; what must not be missed goes
//! to a stream or a queue.
//!
//! **In the order of the commits.**  Two transactions that commit beside
//! each other could hand theirs over the other way round.  So one takes a
//! ticket before it commits, and what a commit sends waits until every
//! ticket taken before that commit was over is settled: whatever has a
//! lower timestamp is there by then.  Nobody waits for that but the
//! notifications.
//!
//! [`instance`]: nucleus_kv::Kv::instance

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::ext::{Arg, ArgInfo, CallContext, Returns, ScalarFunction, Signature, Volatility};
use crate::types::{DataType, Value};

/// A payload's length is under this (PostgreSQL's limit).
const LONGEST: usize = 8000;
/// A channel's name is at most this long (an identifier's length).
const NAME: usize = 63;
/// What a transaction may send, and what may wait for a session, in bytes.
const MOST: usize = 64 << 20;
/// What a notification costs beside its text.
const EACH: usize = 64;

/// A notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// The channel it was sent on.
    pub channel: String,
    /// What it says (may be empty).
    pub payload: String,
    /// The session that sent it (`nc_catalog.sessions.id`), if listed.
    pub session: Option<u64>,
}

impl Notification {
    fn bytes(&self) -> usize {
        self.channel.len() + self.payload.len() + EACH
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------- mailboxes

#[derive(Debug, Default)]
struct Waiting {
    queue: VecDeque<Arc<Notification>>,
    bytes: usize,
    /// More came than it holds: they are gone.
    lost: bool,
    poked: bool,
}

/// What came for a session and was not taken yet.
#[derive(Debug, Default)]
pub struct Mailbox {
    waiting: Mutex<Waiting>,
    came: Condvar,
}

impl Mailbox {
    fn put(&self, n: &Arc<Notification>) {
        let mut w = lock(&self.waiting);
        if w.lost {
            return;
        }
        w.bytes += n.bytes();
        if w.bytes > MOST {
            w.queue = VecDeque::new();
            w.bytes = 0;
            w.lost = true;
        } else {
            w.queue.push_back(Arc::clone(n));
        }
        drop(w);
        self.came.notify_all();
    }

    /// Waits until one came, [`poke`](Self::poke) was called or `most` has
    /// passed: whether one is there.
    pub fn wait(&self, most: Duration) -> bool {
        let still = |w: &mut Waiting| w.queue.is_empty() && !w.lost && !w.poked;
        let mut w = (self.came)
            .wait_timeout_while(lock(&self.waiting), most, still)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        w.poked = false;
        !w.queue.is_empty() || w.lost
    }

    /// Ends the [`wait`](Self::wait) that runs, or the next one.
    pub fn poke(&self) {
        lock(&self.waiting).poked = true;
        self.came.notify_all();
    }

    /// What came, taken; `54000` once when more came than is kept.
    pub fn take(&self) -> Result<Vec<Arc<Notification>>> {
        let mut w = lock(&self.waiting);
        if std::mem::take(&mut w.lost) {
            return Err(Error::program_limit(format!(
                "more than {} MB of notifications waited: they were dropped",
                MOST >> 20
            ))
            .with_hint("ask for them more often, or send less"));
        }
        w.bytes = 0;
        Ok(std::mem::take(&mut w.queue).into())
    }
}

// ------------------------------------------------------------------- hub

/// A commit's notifications, and the first ticket not taken as it was over.
type Sent = (u64, Vec<Arc<Notification>>);

#[derive(Debug, Default)]
struct Hub {
    /// The next ticket.
    next: u64,
    /// The tickets of the transactions committing now.
    open: BTreeSet<u64>,
    /// What waits for them, by commit and ticket.
    sent: BTreeMap<(u64, u64), Sent>,
    /// Who listens to a channel: the sessions' numbers here.
    listeners: HashMap<String, HashMap<u64, Arc<Mailbox>>>,
}

impl Hub {
    /// The transaction of `ticket` is over; it sent `what` at a commit.
    fn settle(&mut self, ticket: u64, what: Option<(u64, Vec<Arc<Notification>>)>) {
        self.open.remove(&ticket);
        if let Some((at, notes)) = what
            && !notes.is_empty()
        {
            self.sent.insert((at, ticket), (self.next, notes));
        }
        // Once every ticket before one's is settled, all of a lower
        // timestamp are here: they and it go.
        let open = self.open.first().copied().unwrap_or(u64::MAX);
        let ripe = (self.sent.iter()).rfind(|(_, (before, _))| *before <= open);
        let Some(last) = ripe.map(|(at, _)| *at) else {
            return;
        };
        while let Some(first) = self.sent.first_entry()
            && *first.key() <= last
        {
            for n in first.remove().1 {
                for m in (self.listeners.get(&n.channel).into_iter()).flat_map(HashMap::values) {
                    m.put(&n);
                }
            }
        }
    }

    fn forget(&mut self, who: u64, channel: &str) {
        if let Some(l) = self.listeners.get_mut(channel) {
            l.remove(&who);
            if l.is_empty() {
                self.listeners.remove(channel);
            }
        }
    }
}

/// The hub of the database `instance`, while anyone uses it.
fn hub(instance: u64) -> Arc<Mutex<Hub>> {
    static ALL: OnceLock<Mutex<HashMap<u64, Weak<Mutex<Hub>>>>> = OnceLock::new();
    let mut all = lock(ALL.get_or_init(Mutex::default));
    if let Some(h) = all.get(&instance).and_then(Weak::upgrade) {
        return h;
    }
    all.retain(|_, w| w.strong_count() > 0);
    let h = Arc::new(Mutex::new(Hub::default()));
    all.insert(instance, Arc::downgrade(&h));
    h
}

// --------------------------------------------------------------- session

#[derive(Clone, Debug)]
enum Act {
    Listen(String),
    Unlisten(Option<String>),
}

#[derive(Debug, Default)]
struct Own {
    /// This session's number in the hub, and the hub.
    hub: Option<(u64, Arc<Mutex<Hub>>)>,
    mailbox: Arc<Mailbox>,
    /// The channels it listens to.
    channels: BTreeSet<String>,
    /// The transaction's `LISTEN`s and `UNLISTEN`s …
    acts: Vec<Act>,
    /// … what it sends, and how much that is.
    notes: Vec<Arc<Notification>>,
    bytes: usize,
    /// (What it sends already, not sent twice.)
    known: HashSet<(String, String)>,
    /// Its store is a replica now.
    replica: bool,
    /// How many of both there were at each savepoint.
    marks: Vec<(usize, usize)>,
}

impl Own {
    fn hub(&mut self, instance: u64) -> (u64, Arc<Mutex<Hub>>) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.hub
            .get_or_insert_with(|| (NEXT.fetch_add(1, Ordering::Relaxed), hub(instance)))
            .clone()
    }

    fn back_to(&mut self, (acts, notes): (usize, usize)) {
        self.acts.truncate(acts);
        for n in self.notes.drain(notes.min(self.notes.len())..) {
            self.bytes -= n.bytes();
            self.known.remove(&(n.channel.clone(), n.payload.clone()));
        }
    }

    /// `UNLISTEN *`, now.
    fn stop(&mut self) {
        if let Some((who, hub)) = &self.hub {
            let mut hub = lock(hub);
            for c in std::mem::take(&mut self.channels) {
                hub.forget(*who, &c);
            }
        }
        self.mailbox = Arc::default();
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A session's channels and what its transaction sends, shared with the
/// statement it runs.
#[derive(Clone, Debug, Default)]
pub struct Channels(Arc<Mutex<Own>>);

/// Forgets what a transaction would send as it ends, whichever way:
/// what it did send [`Channels::committing`] took before.
#[derive(Debug)]
pub struct Transaction(Channels);

impl Drop for Transaction {
    fn drop(&mut self) {
        let mut own = lock(&self.0.0);
        own.marks.clear();
        own.back_to((0, 0));
    }
}

/// A transaction about to commit, with something to send.
#[must_use]
#[derive(Debug)]
pub struct Committing {
    channels: Channels,
    hub: Arc<Mutex<Hub>>,
    ticket: Option<u64>,
    acts: Vec<Act>,
    notes: Vec<Arc<Notification>>,
}

impl Committing {
    /// It committed, at `at`.
    pub fn done(mut self, at: u64) {
        let mut own = lock(&self.channels.0);
        let own = &mut *own;
        let mut hub = lock(&self.hub);
        if let Some((who, _)) = &own.hub {
            for act in std::mem::take(&mut self.acts) {
                match act {
                    Act::Listen(c) => {
                        hub.listeners
                            .entry(c.clone())
                            .or_default()
                            .insert(*who, Arc::clone(&own.mailbox));
                        own.channels.insert(c);
                    }
                    Act::Unlisten(Some(c)) => {
                        hub.forget(*who, &c);
                        own.channels.remove(&c);
                    }
                    Act::Unlisten(None) => {
                        for c in std::mem::take(&mut own.channels) {
                            hub.forget(*who, &c);
                        }
                    }
                }
            }
        }
        if own.channels.is_empty() {
            // (Heard of a channel it left: nobody asks for it.)
            own.mailbox = Arc::default();
        }
        if let Some(t) = self.ticket.take() {
            hub.settle(t, Some((at, std::mem::take(&mut self.notes))));
        }
    }
}

impl Drop for Committing {
    fn drop(&mut self) {
        if let Some(t) = self.ticket.take() {
            lock(&self.hub).settle(t, None);
        }
    }
}

thread_local! {
    static LENT: RefCell<Option<Channels>> = const { RefCell::new(None) };
}

/// `f` of the running statement's session's; `None` where there is none.
pub fn current<R>(f: impl FnOnce(&Channels) -> R) -> Option<R> {
    LENT.with(|l| l.borrow().as_ref().map(f))
}

/// Runs `f` with no session to send notifications in.
pub(crate) fn unsent<R>(f: impl FnOnce() -> R) -> R {
    let before = LENT.with(RefCell::take);
    let r = f();
    LENT.with(|l| l.replace(before));
    r
}

impl Channels {
    /// How many savepoints there are.
    pub fn depth(&self) -> usize {
        lock(&self.0).marks.len()
    }

    /// A transaction of the session begins.
    pub fn transaction(&self) -> Transaction {
        Transaction(self.clone())
    }

    /// Runs `f` with these the session's, whose store is a `replica` or
    /// not.
    pub fn lend<R>(&self, replica: bool, f: impl FnOnce() -> R) -> R {
        lock(&self.0).replica = replica;
        let before = LENT.with(|l| l.replace(Some(self.clone())));
        let r = f();
        LENT.with(|l| l.replace(before));
        r
    }

    /// The transaction is about to commit: what it sends, if anything, to
    /// be sent by [`Committing::done`].
    pub fn committing(&self) -> Option<Committing> {
        let mut own = lock(&self.0);
        let own = &mut *own;
        if own.acts.is_empty() && own.notes.is_empty() {
            return None;
        }
        let hub = Arc::clone(&own.hub.as_ref()?.1);
        own.bytes = 0;
        own.known = HashSet::new();
        let ticket = (!own.notes.is_empty()).then(|| {
            let mut hub = lock(&hub);
            let t = hub.next;
            hub.next += 1;
            hub.open.insert(t);
            t
        });
        Some(Committing {
            channels: self.clone(),
            hub,
            ticket,
            acts: std::mem::take(&mut own.acts),
            notes: std::mem::take(&mut own.notes),
        })
    }

    /// A savepoint begins.
    pub fn savepoint(&self) {
        let mut own = lock(&self.0);
        let mark = (own.acts.len(), own.notes.len());
        own.marks.push(mark);
    }

    /// Back to the savepoint `at` (from the outermost, 0), which stays.
    pub fn rollback_to(&self, at: usize) {
        let mut own = lock(&self.0);
        if let Some(&mark) = own.marks.get(at) {
            own.back_to(mark);
            own.marks.truncate(at + 1);
        }
    }

    /// The savepoint `at` and those inside it are gone.
    pub fn release(&self, at: usize) {
        lock(&self.0).marks.truncate(at);
    }

    /// `UNLISTEN *` at once, and nothing that came kept (`DISCARD ALL`).
    pub fn forget(&self) {
        lock(&self.0).stop();
    }

    /// Where what comes is put, while the session listens to a channel.
    pub fn mailbox(&self) -> Option<Arc<Mailbox>> {
        let own = lock(&self.0);
        (!own.channels.is_empty()).then(|| Arc::clone(&own.mailbox))
    }

    fn act(&self, instance: u64, act: Act) {
        let mut own = lock(&self.0);
        own.hub(instance);
        own.acts.push(act);
    }

    fn send(&self, instance: u64, channel: &str, payload: &str) -> Result<()> {
        name(channel)?;
        if payload.len() >= LONGEST {
            return Err(
                Error::invalid_parameter("payload string too long").with_hint(format!(
                    "under {LONGEST} bytes: send the key of a row that has the rest"
                )),
            );
        }
        let mut own = lock(&self.0);
        own.hub(instance);
        if !own.known.insert((channel.to_string(), payload.to_string())) {
            return Ok(());
        }
        let n = Notification {
            channel: channel.to_string(),
            payload: payload.to_string(),
            session: crate::sessions::current(),
        };
        own.bytes += n.bytes();
        own.notes.push(Arc::new(n));
        if own.bytes > MOST {
            return Err(Error::out_of_memory(format!(
                "a transaction sends at most {} MB of notifications",
                MOST >> 20
            )));
        }
        Ok(())
    }
}

/// The channels the running session listens to.
pub fn listening() -> Vec<String> {
    LENT.with(|l| l.borrow().clone()).map_or(Vec::new(), |c| {
        lock(&c.0).channels.iter().cloned().collect()
    })
}

fn name(channel: &str) -> Result<()> {
    if channel.is_empty() {
        return Err(Error::invalid_parameter("channel name cannot be empty"));
    }
    if channel.len() > NAME {
        return Err(Error::invalid_parameter("channel name too long"));
    }
    Ok(())
}

fn lent(txn: &dyn nucleus_kv::KvTxn) -> Result<Channels> {
    if !txn.tells_changes() {
        return Err(Error::feature(
            "LISTEN and NOTIFY are not supported on a cluster: its servers do not pass them on",
        )
        .with_hint("a stream (CREATE STREAM), or a live query (SUBSCRIBE) on each server"));
    }
    let lent = LENT
        .with(|l| l.borrow().clone())
        .ok_or_else(|| Error::feature("notifications are a session's"))?;
    if lock(&lent.0).replica {
        return Err(Error::feature(
            "LISTEN and NOTIFY are not supported on a replica: notifications are not replicated",
        )
        .with_hint("connect to the primary; a stream's entries come to its replicas too"));
    }
    Ok(lent)
}

/// `LISTEN channel`.
pub fn listen(txn: &dyn nucleus_kv::KvTxn, channel: &str) -> Result<()> {
    name(channel)?;
    lent(txn)?.act(txn.instance(), Act::Listen(channel.to_string()));
    Ok(())
}

/// `UNLISTEN channel | *`.
pub fn unlisten(txn: &dyn nucleus_kv::KvTxn, channel: Option<&str>) -> Result<()> {
    lent(txn)?.act(txn.instance(), Act::Unlisten(channel.map(str::to_string)));
    Ok(())
}

/// `NOTIFY channel, payload`.
pub fn notify(txn: &dyn nucleus_kv::KvTxn, channel: &str, payload: &str) -> Result<()> {
    lent(txn)?.send(txn.instance(), channel, payload)
}

/// `nc_notify(channel, payload)`, under a name.
pub struct NotifyFn(pub &'static str);

impl ScalarFunction for NotifyFn {
    fn name(&self) -> &str {
        self.0
    }

    fn arity(&self) -> RangeInclusive<usize> {
        2..=2
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![Arg::Convert(DataType::Text); 2],
            Returns::Type(Some(DataType::Text)),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    fn strict(&self) -> bool {
        false
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let text = |v: &Value| match v {
            Value::Text(s) => s.clone(),
            _ => String::new(),
        };
        notify(cx.txn(), &text(&args[0]), &text(&args[1]))?;
        // (PostgreSQL's `void`.)
        Ok(Value::Text(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(s: &str) -> Vec<Arc<Notification>> {
        vec![Arc::new(Notification {
            channel: "c".into(),
            payload: s.into(),
            session: None,
        })]
    }

    fn texts(m: &Mailbox) -> Vec<String> {
        (m.take().unwrap().iter())
            .map(|n| n.payload.clone())
            .collect()
    }

    /// Whatever order the commits' ends come in, those of a lower
    /// timestamp are heard first, and none is kept once nothing before it
    /// can come.
    #[test]
    fn in_the_order_of_the_commits() {
        let (mut hub, m) = (Hub::default(), Arc::new(Mailbox::default()));
        (hub.listeners.entry("c".into()).or_default()).insert(1, Arc::clone(&m));
        let open = |hub: &mut Hub| {
            let t = hub.next;
            hub.next += 1;
            hub.open.insert(t);
            t
        };
        let (a, b, c) = (open(&mut hub), open(&mut hub), open(&mut hub));
        hub.settle(b, Some((7, note("7"))));
        assert!(texts(&m).is_empty(), "a and c may still be before it");
        // One begun after b was over is after it: not waited for.
        let d = open(&mut hub);
        hub.settle(c, Some((6, note("6"))));
        assert!(texts(&m).is_empty());
        hub.settle(a, None);
        assert_eq!(texts(&m), ["6", "7"]);
        hub.settle(d, Some((8, note("8"))));
        assert_eq!(texts(&m), ["8"]);
        assert!(hub.open.is_empty() && hub.sent.is_empty());
    }

    #[test]
    fn a_mailbox_has_an_end() {
        let m = Mailbox::default();
        let big = &note(&"x".repeat(7000))[0];
        for _ in 0..MOST / 7000 + 1 {
            m.put(big);
        }
        assert!(m.wait(Duration::ZERO));
        assert_eq!(m.take().unwrap_err().code, "54000");
        assert!(!m.wait(Duration::ZERO));
        m.put(big);
        assert_eq!(m.take().unwrap().len(), 1);
    }
}
