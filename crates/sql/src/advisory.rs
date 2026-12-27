// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Advisory locks (PLAN.md §M30 A7), as PostgreSQL's documentation
//! describes them: locks on numbers an application gives a meaning, held by
//! a session until it lets go or by a transaction until it ends.
//!
//! They are in memory, one table of them a database (a branch:
//! [`KvTxn::instance`]), so a server's sessions see each other's and a
//! restart ends them, as it ends the sessions.
//!
//! - **A queue for each number**: a request waits behind one that came
//!   before and that it conflicts with, but for a session that holds the
//!   number already.
//! - **A deadlock is found as it closes**: who starts to wait follows who
//!   waits for whom, and finding itself fails with `40P01`.
//! - **Read after the lock**: a transaction's snapshot is of its first
//!   statement's start, before a wait.  So a block whose first statement
//!   takes a lock begins its transaction again after it
//!   ([`Session`](crate::Session) asks [`Held::took`]), and what follows
//!   sees what the last holder committed.
//!
//! [`KvTxn::instance`]: nucleus_kv::KvTxn::instance

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, CallContext, Registry, Returns, ScalarFunction, Signature, Volatility,
};
use crate::types::{DataType, Value};

/// The most numbers a database's sessions hold, together.
const MOST: usize = 1 << 20;

/// What a lock is on: one number, or two (another space).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    /// A `bigint`.
    One(i64),
    /// Two `integer`s.
    Two(i32, i32),
}

/// How often a session holds a number, by itself and shared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Times {
    alone: u32,
    shared: u32,
}

impl Times {
    fn of(&mut self, shared: bool) -> &mut u32 {
        if shared {
            &mut self.shared
        } else {
            &mut self.alone
        }
    }

    fn none(self) -> bool {
        self == Times::default()
    }
}

#[derive(Debug, Default)]
struct Lock {
    /// Who holds it, how often: a session, its transaction's too.
    holders: Vec<(u64, Times)>,
    /// Who waits, the first to come first, and whether for a shared lock.
    queue: VecDeque<(u64, bool)>,
}

impl Lock {
    /// Whom `who`, asking for it, waits for: the holders it conflicts with
    /// and, unless it holds the number itself, those before it in the queue.
    fn before(&self, who: u64, shared: bool) -> Vec<u64> {
        let held = self.holders.iter().any(|h| h.0 == who);
        let holders = (self.holders.iter())
            .filter(|(o, t)| *o != who && (!shared || t.alone > 0))
            .map(|h| h.0);
        let queued = (self.queue.iter())
            .take_while(|(o, _)| *o != who)
            .filter(|(_, s)| !held && !(shared && *s))
            .map(|q| q.0);
        holders.chain(queued).collect()
    }
}

/// A database's advisory locks.
#[derive(Debug, Default)]
struct Locks {
    map: HashMap<Key, Lock>,
    /// What each waiting session waits for.
    waits: HashMap<u64, (Key, bool)>,
    /// The sessions' numbers in `nc_catalog.sessions`, of those that have
    /// one.
    numbers: HashMap<u64, u64>,
}

impl Locks {
    /// Whether `who`, waiting, waits for itself through others.
    fn circle(&self, who: u64) -> bool {
        let mut seen = HashSet::new();
        let mut next = vec![who];
        while let Some(w) = next.pop() {
            let Some((key, shared)) = self.waits.get(&w) else {
                continue;
            };
            for o in (self.map.get(key)).map_or(Vec::new(), |l| l.before(w, *shared)) {
                if o == who {
                    return true;
                }
                if seen.insert(o) {
                    next.push(o);
                }
            }
        }
        false
    }

    fn grant(&mut self, who: u64, key: Key, shared: bool) {
        let lock = self.map.entry(key).or_default();
        let at = match lock.holders.iter().position(|h| h.0 == who) {
            Some(i) => i,
            None => {
                lock.holders.push((who, Times::default()));
                lock.holders.len() - 1
            }
        };
        *lock.holders[at].1.of(shared) += 1;
    }

    /// Lets go of one hold; `false`: there is none.
    fn release(&mut self, who: u64, key: Key, shared: bool) -> bool {
        let Some(lock) = self.map.get_mut(&key) else {
            return false;
        };
        let Some(i) = lock.holders.iter().position(|h| h.0 == who) else {
            return false;
        };
        let times = lock.holders[i].1.of(shared);
        if *times == 0 {
            return false;
        }
        *times -= 1;
        if lock.holders[i].1.none() {
            lock.holders.swap_remove(i);
        }
        if lock.holders.is_empty() && lock.queue.is_empty() {
            self.map.remove(&key);
        }
        true
    }

    fn leave_queue(&mut self, who: u64) {
        if let Some((key, _)) = self.waits.remove(&who)
            && let Some(lock) = self.map.get_mut(&key)
        {
            lock.queue.retain(|q| q.0 != who);
            if lock.holders.is_empty() && lock.queue.is_empty() {
                self.map.remove(&key);
            }
        }
    }
}

#[derive(Debug, Default)]
struct Space {
    locks: Mutex<Locks>,
    freed: Condvar,
}

impl Space {
    fn lock(&self) -> MutexGuard<'_, Locks> {
        self.locks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The space of the database `instance`, while anyone uses it.
fn space(instance: u64) -> Arc<Space> {
    static ALL: OnceLock<Mutex<HashMap<u64, Weak<Space>>>> = OnceLock::new();
    let mut all = ALL
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(s) = all.get(&instance).and_then(Weak::upgrade) {
        return s;
    }
    all.retain(|_, w| w.strong_count() > 0);
    let s = Arc::new(Space::default());
    all.insert(instance, Arc::downgrade(&s));
    s
}

/// A session's advisory locks; let go of when it is dropped.
#[derive(Debug, Default)]
struct Own {
    /// Who, once it asked for one; its database's locks.
    space: Option<(u64, Arc<Space>)>,
    /// The session's holds …
    session: BTreeMap<Key, Times>,
    /// … and its transaction's, as they were made.
    transaction: Vec<(Key, bool)>,
    /// How many of the transaction's there were at each savepoint.
    marks: Vec<usize>,
    /// How long a wait may be (the session's `lock_timeout`).
    timeout: Option<Duration>,
    /// Whether one was asked for since [`Held::took`] was last.
    took: bool,
}

impl Own {
    fn space(&mut self, instance: u64) -> (u64, Arc<Space>) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.space
            .get_or_insert_with(|| (NEXT.fetch_add(1, Ordering::Relaxed), space(instance)))
            .clone()
    }

    fn drop_transaction_from(&mut self, mark: usize) {
        if self.transaction.len() <= mark {
            return;
        }
        if let Some((who, space)) = &self.space {
            let mut locks = space.lock();
            for (key, shared) in self.transaction.drain(mark..) {
                locks.release(*who, key, shared);
            }
            space.freed.notify_all();
        }
    }

    fn drop_session(&mut self) {
        if let Some((who, space)) = &self.space
            && !self.session.is_empty()
        {
            let mut locks = space.lock();
            for (key, times) in std::mem::take(&mut self.session) {
                for (shared, n) in [(false, times.alone), (true, times.shared)] {
                    for _ in 0..n {
                        locks.release(*who, key, shared);
                    }
                }
            }
            space.freed.notify_all();
        }
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        self.drop_transaction_from(0);
        self.drop_session();
        if let Some((who, space)) = &self.space {
            space.lock().numbers.remove(who);
        }
    }
}

/// A session's advisory locks, shared with the statement it runs.
#[derive(Clone, Debug, Default)]
pub struct Held(Arc<Mutex<Own>>);

/// Lets go of a transaction's locks as it ends, whichever way.
#[derive(Debug)]
pub struct Transaction(Held);

impl Drop for Transaction {
    fn drop(&mut self) {
        let mut own = self.0.own();
        own.marks.clear();
        own.drop_transaction_from(0);
    }
}

thread_local! {
    static LENT: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// `f` of the running statement's session's; `None` where there is none.
pub fn current<R>(f: impl FnOnce(&Held) -> R) -> Option<R> {
    LENT.with(|l| l.borrow().as_ref().map(f))
}

/// Runs `f` with no session to take locks in.
pub(crate) fn untaken<R>(f: impl FnOnce() -> R) -> R {
    let before = LENT.with(RefCell::take);
    let r = f();
    LENT.with(|l| l.replace(before));
    r
}

impl Held {
    /// How many savepoints there are.
    pub fn depth(&self) -> usize {
        self.own().marks.len()
    }

    fn own(&self) -> MutexGuard<'_, Own> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A transaction of the session begins.
    pub fn transaction(&self) -> Transaction {
        Transaction(self.clone())
    }

    /// Runs `f` with these the session's, whose `lock_timeout` is
    /// `timeout`.
    pub fn lend<R>(&self, timeout: Option<&str>, f: impl FnOnce() -> R) -> R {
        self.own().timeout = timeout
            .and_then(|t| crate::dbsettings::duration(t).ok())
            .filter(|us| *us > 0)
            .map(|us| Duration::from_micros(us.unsigned_abs()));
        let before = LENT.with(|l| l.replace(Some(self.clone())));
        let r = f();
        LENT.with(|l| l.replace(before));
        r
    }

    /// Whether a lock was asked for since this was last called.
    pub fn took(&self) -> bool {
        std::mem::take(&mut self.own().took)
    }

    /// Lets go of the session's (`DISCARD ALL`).
    pub fn forget(&self) {
        self.own().drop_session();
    }

    /// A savepoint begins.
    pub fn savepoint(&self) {
        let mut own = self.own();
        let n = own.transaction.len();
        own.marks.push(n);
    }

    /// Back to the savepoint `at` (from the outermost, 0), which stays.
    pub fn rollback_to(&self, at: usize) {
        let mut own = self.own();
        if let Some(&mark) = own.marks.get(at) {
            own.drop_transaction_from(mark);
            own.marks.truncate(at + 1);
        }
    }

    /// The savepoint `at` and those inside it are gone.
    pub fn release(&self, at: usize) {
        self.own().marks.truncate(at);
    }

    /// Takes the lock `key`; `false`: another has it, and `wait` is not
    /// asked for.
    fn take(&self, instance: u64, key: Key, how: How) -> Result<bool> {
        let (who, space) = {
            let mut own = self.own();
            own.took = true;
            own.space(instance)
        };
        let shared = how.shared;
        let mut locks = space.lock();
        if let Some(n) = crate::sessions::current() {
            locks.numbers.insert(who, n);
        }
        if locks.map.len() >= MOST && !locks.map.contains_key(&key) {
            return Err(Error::out_of_memory(format!(
                "more than {MOST} advisory locks are held"
            )));
        }
        let free = |l: &Locks| (l.map.get(&key)).is_none_or(|l| l.before(who, shared).is_empty());
        if !free(&locks) {
            if !how.wait {
                return Ok(false);
            }
            // (One thread alone would wait for itself.)
            if cfg!(all(target_family = "wasm", not(target_feature = "atomics"))) {
                return Err(Error::lock_not_available(
                    "another session holds the advisory lock, and nothing here can wait for it",
                ));
            }
            locks.waits.insert(who, (key, shared));
            let lock = locks.map.entry(key).or_default();
            lock.queue.push_back((who, shared));
            // A session that holds the number goes before those that do
            // not: they wait for it too.
            if locks.circle(who) {
                locks.leave_queue(who);
                space.freed.notify_all();
                return Err(Error::deadlock_detected("deadlock detected").with_hint(
                    "Sessions wait for each other's advisory locks: take them in one order.",
                ));
            }
            drop(locks);
            let waited = self.wait(&space, &free);
            locks = space.lock();
            // (Its place in the queue is kept till here: nobody who came
            // later has taken it.)
            let mine = free(&locks);
            locks.leave_queue(who);
            if waited.is_err() || !mine {
                drop(locks);
                space.freed.notify_all();
                return Err(waited.err().unwrap_or_else(|| {
                    Error::lock_not_available("canceling statement due to lock timeout")
                }));
            }
        }
        locks.grant(who, key, shared);
        // (Others waiting for a shared lock may go too.)
        space.freed.notify_all();
        drop(locks);
        let mut own = self.own();
        if how.transaction {
            own.transaction.push((key, shared));
        } else {
            *own.session.entry(key).or_default().of(shared) += 1;
        }
        Ok(true)
    }

    fn wait(&self, space: &Space, free: &dyn Fn(&Locks) -> bool) -> Result<()> {
        let most = self.own().timeout.unwrap_or(Duration::MAX);
        crate::cancel::wait(most, crate::budget::check_deadline, |t| {
            let (locks, _) = (space.freed)
                .wait_timeout_while(space.lock(), t, |l| !free(l))
                .unwrap_or_else(PoisonError::into_inner);
            Ok(free(&locks))
        })
    }

    /// Lets go of one of the session's holds; `false`: it has none so.
    fn unlock(&self, key: Key, shared: bool) -> bool {
        let mut own = self.own();
        let Some(times) = own.session.get_mut(&key) else {
            return false;
        };
        let n = times.of(shared);
        if *n == 0 {
            return false;
        }
        *n -= 1;
        if times.none() {
            own.session.remove(&key);
        }
        if let Some((who, space)) = &own.space {
            space.lock().release(*who, key, shared);
            space.freed.notify_all();
        }
        true
    }
}

/// A lock held or waited for, as `nc_catalog.advisory_locks` shows it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Shown {
    /// What it is on.
    pub key: Key,
    /// Whether it is held; else waited for.
    pub held: bool,
    /// Whether it is a shared one.
    pub shared: bool,
    /// The session's number, if it is listed.
    pub session: Option<u64>,
}

/// The locks of the database `instance`.
pub fn all(instance: u64) -> Vec<Shown> {
    let space = space(instance);
    let locks = space.lock();
    let mut out = Vec::new();
    for (key, lock) in &locks.map {
        let held = (lock.holders.iter())
            .flat_map(|(who, t)| [(*who, t.alone, false), (*who, t.shared, true)])
            .filter(|(_, n, _)| *n > 0)
            .map(|(who, _, shared)| (who, shared, true));
        let queued = lock.queue.iter().map(|(who, s)| (*who, *s, false));
        out.extend(held.chain(queued).map(|(who, shared, held)| Shown {
            key: *key,
            held,
            shared,
            session: locks.numbers.get(&who).copied(),
        }));
    }
    out.sort_unstable();
    out
}

// ------------------------------------------------------------ functions

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct How {
    shared: bool,
    transaction: bool,
    wait: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Take(How),
    Unlock { shared: bool },
    UnlockAll,
}

struct LockFn(Does, String);

impl ScalarFunction for LockFn {
    fn name(&self) -> &str {
        &self.1
    }

    fn arity(&self) -> RangeInclusive<usize> {
        match self.0 {
            Does::UnlockAll => 0..=0,
            _ => 1..=2,
        }
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let of = match args.len() {
            2 => DataType::Integer,
            _ => DataType::BigInt,
        };
        let whole =
            |t: DataType| t.is_integer() && (of == DataType::BigInt || t != DataType::BigInt);
        if let Some(bad) = (args.iter())
            .filter(|a| !a.text_literal)
            .find_map(|a| a.ty.filter(|t| !whole(*t)))
        {
            return Err(Error::undefined_function(format!(
                "function {} does not take {bad}",
                self.1
            )));
        }
        let returns = match self.0 {
            Does::Take(How { wait: true, .. }) | Does::UnlockAll => DataType::Text,
            _ => DataType::Bool,
        };
        Ok(Signature::new(
            vec![Arg::Convert(of); args.len()],
            Returns::Type(Some(returns)),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        // (PostgreSQL's `void`.)
        let nothing = Value::Text(String::new());
        let held = LENT
            .with(|l| l.borrow().clone())
            .ok_or_else(|| Error::feature("advisory locks are a session's"))?;
        if !cx.txn().tells_changes() {
            return Err(Error::feature(
                "advisory locks are not supported on a cluster: its servers do not tell each other what they hold",
            ));
        }
        let key = match args {
            [Value::Int(a)] => Key::One(*a),
            [Value::Int(a), Value::Int(b)] => Key::Two(*a as i32, *b as i32),
            _ => {
                held.own().drop_session();
                return Ok(nothing);
            }
        };
        match self.0 {
            Does::Take(how) => {
                let took = held.take(cx.txn().instance(), key, how)?;
                Ok(if how.wait { nothing } else { Value::Bool(took) })
            }
            Does::Unlock { shared } => Ok(Value::Bool(held.unlock(key, shared))),
            Does::UnlockAll => Ok(nothing),
        }
    }
}

/// The functions, their names after `prefix`: `advisory_lock`,
/// `advisory_xact_lock`, `try_advisory_lock`, `try_advisory_xact_lock` —
/// each with `_shared` too — and `advisory_unlock`, `_shared`, `_all`.
pub fn functions(r: &mut Registry, prefix: &str) -> Result<()> {
    let mut all = vec![(Does::UnlockAll, format!("{prefix}advisory_unlock_all"))];
    for (shared, end) in [(false, ""), (true, "_shared")] {
        all.push((
            Does::Unlock { shared },
            format!("{prefix}advisory_unlock{end}"),
        ));
        for (wait, how) in [(true, ""), (false, "try_")] {
            for (transaction, whose) in [(false, ""), (true, "xact_")] {
                all.push((
                    Does::Take(How {
                        shared,
                        transaction,
                        wait,
                    }),
                    format!("{prefix}{how}advisory_{whose}lock{end}"),
                ));
            }
        }
    }
    for (does, name) in all {
        r.add_function(&[name.as_str()], Arc::new(LockFn(does, name.clone())))?;
    }
    Ok(())
}
