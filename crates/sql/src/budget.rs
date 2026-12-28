// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A statement's budget (PLAN.md §M14.25): how long it may run, how many
//! rows it may read and return — a session's `statement_timeout`, the
//! database's, and a token's ceiling.  The session puts the budget in
//! place for the statement it runs ([`with_budget`]); scans charge it row
//! by row ([`charge_scan`]), so a statement over budget stops while it
//! reads, not after.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// What a statement may spend (`None`: no limit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Budget {
    /// When it must have ended (µs since 2000-01-01 UTC, by the database's
    /// clock).
    pub deadline: Option<i64>,
    /// The most rows it may read.
    pub max_scan: Option<u64>,
    /// The most rows it may return.
    pub max_rows: Option<u64>,
    /// The memory each of its sorts, hash tables and materialised results
    /// may hold before the rest goes to scratch space (`work_mem`; `None`:
    /// [`DEFAULT_WORK_MEM`]).
    pub work_mem: Option<usize>,
    /// Rows per batch of the vectorized executor (`batch_size`; 0: off;
    /// `None`: [`DEFAULT_BATCH`]).
    pub batch: Option<usize>,
    /// Threads a statement may use (`parallel_workers`, resolved: at least
    /// 1; `None`: 1).
    pub workers: Option<usize>,
    /// Its session's requests: whether the one it belongs to was
    /// cancelled ([`crate::cancel`]), looked at with the deadline.
    pub requests: crate::cancel::Of,
}

/// The threads the current statement may use for one scan (1: no
/// parallelism) — 1 too where vectorized execution is off.
pub fn workers() -> usize {
    // WASI has no threads (the browser edition, PLAN.md §M14.23).
    if cfg!(target_os = "wasi") || batch_size() == 0 || ON_WORKER.with(Cell::get) {
        return 1;
    }
    SPENT.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.budget().workers)
            .unwrap_or(1)
            .max(1)
    })
}

thread_local! {
    /// Whether this thread is one of a statement's workers: its work is
    /// not shared out again.
    static ON_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` as a statement's worker ([`workers`] 1 within it).
pub(crate) fn as_worker<T>(f: impl FnOnce() -> T) -> T {
    let before = ON_WORKER.with(|w| w.replace(true));
    let out = f();
    ON_WORKER.with(|w| w.set(before));
    out
}

/// The current statement's budget (to run its work on other threads
/// within it).
pub fn current() -> Option<Budget> {
    SPENT.with(|s| s.borrow().as_ref().map(|s| s.budget().clone()))
}

/// Counts `n` rows read on another thread for the current statement.
pub fn add_scanned(n: u64) {
    SPENT.with(|s| {
        if let Some(s) = s.borrow().as_ref() {
            s.scanned.set(s.scanned.get() + n);
        }
    });
}

/// `batch_size` when it is not set.
pub const DEFAULT_BATCH: usize = 1024;

/// The rows a vectorized operator of the current statement works on at a
/// time; 0 runs it a row at a time.  Also 0 under a limit on the rows read:
/// a batch reads ahead, and would count rows a row-at-a-time read never
/// reached.
pub fn batch_size() -> usize {
    SPENT.with(|s| match s.borrow().as_ref() {
        Some(s) if s.budget().max_scan.is_some() => 0,
        Some(s) => s.budget().batch.unwrap_or(DEFAULT_BATCH),
        None => DEFAULT_BATCH,
    })
}

/// `work_mem` when it is not set: 64 MiB.
pub const DEFAULT_WORK_MEM: usize = 64 << 20;

/// The memory an operator of the current statement may hold
/// ([`Budget::work_mem`]).
pub fn work_mem() -> usize {
    SPENT.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.budget().work_mem)
            .unwrap_or(DEFAULT_WORK_MEM)
    })
}

struct Spent {
    budget: RefCell<Budget>,
    /// The database's settings of it, not read yet ([`settle`]).
    pending: RefCell<Option<Pending>>,
    scanned: Cell<u64>,
    /// Work done that reads no rows ([`charge_work`]).
    work: Cell<u64>,
    /// µs spent waiting for the client ([`paused`]).
    waited: Cell<i64>,
    /// Its calls to models: shared with its workers, which call too.
    models: Arc<Mutex<ModelCost>>,
}

/// A budget's reading of the database's settings: through the statement's
/// transaction when given, else through one of its own.
pub type Pending = Box<dyn FnOnce(Option<&dyn nucleus_kv::KvTxn>) -> Result<Budget>>;

impl Spent {
    /// The budget, the database's settings read first if not yet (through
    /// a transaction of their own: [`settle`] had not run).
    fn budget(&self) -> std::cell::Ref<'_, Budget> {
        if let Some(p) = self.pending.borrow_mut().take()
            && let Ok(b) = p(None)
        {
            *self.budget.borrow_mut() = b;
        }
        self.budget.borrow()
    }
}

/// The current statement's budget completed through `txn`, the statement's
/// own transaction: the database's settings read there, not in a
/// transaction of their own begun before it — on a cluster a timestamp
/// and a round less a statement (PLAN.md §M22 Q0).
pub fn settle(txn: &dyn nucleus_kv::KvTxn) -> Result<()> {
    let Some(p) = SPENT.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.pending.borrow_mut().take())
    }) else {
        return Ok(());
    };
    let b = p(Some(txn))?;
    SPENT.with(|s| {
        if let Some(s) = s.borrow().as_ref() {
            *s.budget.borrow_mut() = b;
        }
    });
    Ok(())
}

/// What a statement's calls to embedding models cost (PLAN.md §M14.22
/// E8): `EXPLAIN ANALYZE`'s `Models:` line and the statement statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelCost {
    /// Calls to providers.
    pub calls: u64,
    /// Texts sent.
    pub texts: u64,
    /// Texts answered from the cache.
    pub cached: u64,
    /// Tokens, as the providers report them (estimated where they do
    /// not).
    pub tokens: u64,
    /// Calls that failed.
    pub errors: u64,
    /// Time in the calls, and waiting for a model's rate limit (µs).
    pub micros: u64,
}

impl ModelCost {
    /// `self` with `other` added.
    pub fn add(&mut self, other: &ModelCost) {
        self.calls += other.calls;
        self.texts += other.texts;
        self.cached += other.cached;
        self.tokens += other.tokens;
        self.errors += other.errors;
        self.micros += other.micros;
    }

    /// What was spent from `before` to `self`.
    pub fn since(&self, before: &ModelCost) -> ModelCost {
        ModelCost {
            calls: self.calls.saturating_sub(before.calls),
            texts: self.texts.saturating_sub(before.texts),
            cached: self.cached.saturating_sub(before.cached),
            tokens: self.tokens.saturating_sub(before.tokens),
            errors: self.errors.saturating_sub(before.errors),
            micros: self.micros.saturating_sub(before.micros),
        }
    }

    /// Nothing called and nothing cached.
    pub fn is_empty(&self) -> bool {
        self.calls == 0 && self.cached == 0
    }
}

/// Charges the current statement (when there is one) for calls to models.
pub fn charge_model(c: &ModelCost) {
    SPENT.with(|s| {
        if let Some(s) = s.borrow().as_ref() {
            s.models.lock().unwrap_or_else(|e| e.into_inner()).add(c);
        }
    });
}

/// What the current statement's calls to models have cost so far.
pub fn model_cost() -> ModelCost {
    SPENT.with(|s| {
        s.borrow().as_ref().map_or(ModelCost::default(), |s| {
            *s.models.lock().unwrap_or_else(|e| e.into_inner())
        })
    })
}

/// The current statement's model costs, to share with its workers.
pub(crate) fn models_shared() -> Option<Arc<Mutex<ModelCost>>> {
    SPENT.with(|s| s.borrow().as_ref().map(|s| s.models.clone()))
}

thread_local! {
    static SPENT: RefCell<Option<Spent>> = const { RefCell::new(None) };
}

/// Runs `f` within `budget`.
pub fn with_budget<T>(budget: Budget, f: impl FnOnce() -> T) -> T {
    with_budget_sharing(budget, None, f)
}

/// Runs `f` within `budget`, completed by `pending` ([`settle`]) before
/// it is first looked at.
pub fn with_budget_pending<T>(
    budget: Budget,
    pending: Option<Pending>,
    f: impl FnOnce() -> T,
) -> T {
    run_within(budget, pending, None, f)
}

/// Runs `f` within `budget`, charging its calls to models to `models`
/// (a statement's, on its worker) or to its own.
pub(crate) fn with_budget_sharing<T>(
    budget: Budget,
    models: Option<Arc<Mutex<ModelCost>>>,
    f: impl FnOnce() -> T,
) -> T {
    run_within(budget, None, models, f)
}

fn run_within<T>(
    budget: Budget,
    pending: Option<Pending>,
    models: Option<Arc<Mutex<ModelCost>>>,
    f: impl FnOnce() -> T,
) -> T {
    let before = SPENT.with(|s| {
        s.replace(Some(Spent {
            budget: RefCell::new(budget),
            pending: RefCell::new(pending),
            scanned: Cell::new(0),
            work: Cell::new(0),
            waited: Cell::new(0),
            models: models.unwrap_or_default(),
        }))
    });
    let out = f();
    SPENT.with(|s| *s.borrow_mut() = before);
    out
}

static STOPPING: AtomicBool = AtomicBool::new(false);

/// The process is shutting down (a server asked to stop, issue #17): from
/// now on every statement is refused before it starts and a running one
/// stops where it would look at its deadline (every 64 rows), both with
/// `57P01` — so the checkpoint the server takes next holds every commit,
/// and none comes after it.  Not undone.
pub fn stop_all() {
    STOPPING.store(true, Ordering::Release);
}

/// Whether [`stop_all`] was called.
pub fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

/// `57P01` while the process shuts down ([`stop_all`]).
pub fn refuse_if_stopping() -> Result<()> {
    if stopping() {
        return Err(Error::admin_shutdown(
            "terminating the statement: the server is shutting down",
        ));
    }
    Ok(())
}

/// `57014`: the statement ran out of time.
pub fn timed_out() -> Error {
    Error::query_canceled("canceling statement due to statement timeout")
}

/// One row read: over the scan budget is `54000`; past the deadline
/// (looked at every 64 rows) `57014`.
pub fn charge_scan() -> Result<()> {
    SPENT.with(|s| {
        let s = s.borrow();
        let Some(s) = s.as_ref() else {
            return Ok(());
        };
        let n = s.scanned.get() + 1;
        s.scanned.set(n);
        if s.budget().max_scan.is_some_and(|m| n > m) {
            return Err(Error::program_limit(format!(
                "the statement read more than {} rows, the session's budget",
                s.budget().max_scan.unwrap_or_default()
            )));
        }
        if n % 64 == 0 {
            check_time(&s.budget())?;
        }
        Ok(())
    })
}

/// [`charge_scan`] for `n` rows at once (a batch's).
pub fn charge_scans(n: u64) -> Result<()> {
    SPENT.with(|s| {
        let s = s.borrow();
        let Some(s) = s.as_ref() else {
            return Ok(());
        };
        let before = s.scanned.get();
        let after = before + n;
        s.scanned.set(after);
        if s.budget().max_scan.is_some_and(|m| after > m) {
            return Err(Error::program_limit(format!(
                "the statement read more than {} rows, the session's budget",
                s.budget().max_scan.unwrap_or_default()
            )));
        }
        if after / 64 != before / 64 {
            check_time(&s.budget())?;
        }
        Ok(())
    })
}

/// `n` steps of work that read no rows — the pairs of rows a nested loop
/// tries, whose number is the product of its sides': past the deadline
/// (looked at every 4,096) `57014`, or `57P01` while the process shuts
/// down.  Without it a statement's rows read were all its deadline saw: a
/// nested loop of 3,000 rows against 200,000 under a 100 ms
/// `statement_timeout` ran for 100 s, its left side read in three batches.
pub fn charge_work(n: u64) -> Result<()> {
    SPENT.with(|s| {
        let s = s.borrow();
        let Some(s) = s.as_ref() else {
            return Ok(());
        };
        let before = s.work.get();
        let after = before + n;
        s.work.set(after);
        if after / 4096 != before / 4096 {
            check_time(&s.budget())?;
        }
        Ok(())
    })
}

/// Runs `f`, a wait for the client (a cursor asking for its next rows),
/// without the wait counting toward the statement's deadline.
pub fn paused<T>(f: impl FnOnce() -> T) -> T {
    let start = crate::datetime::clock().ok();
    let out = f();
    if let (Some(a), Ok(b)) = (start, crate::datetime::clock()) {
        SPENT.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                let w = b.saturating_sub(a).max(0);
                s.waited.set(s.waited.get() + w);
                drop(s.budget());
                if let Some(d) = &mut s.budget.borrow_mut().deadline {
                    *d = d.saturating_add(w);
                }
            }
        });
    }
    out
}

/// The current statement's deadline (µs since 2000-01-01 UTC, by the
/// database's clock), if it has one.
pub fn deadline() -> Option<i64> {
    SPENT.with(|s| s.borrow().as_ref().and_then(|s| s.budget().deadline))
}

/// The time the current statement has left before its deadline (zero
/// once past it), if it has one — for work the database cannot watch
/// row by row, such as a call over the network.
pub fn time_left() -> Option<std::time::Duration> {
    let d = deadline()?;
    let now = crate::datetime::clock().ok()?;
    Some(std::time::Duration::from_micros(
        d.saturating_sub(now).max(0) as u64,
    ))
}

/// The µs the current statement has spent waiting for the client.
pub fn waited() -> i64 {
    SPENT.with(|s| s.borrow().as_ref().map_or(0, |s| s.waited.get()))
}

/// The rows the current statement has read so far.
pub fn scanned() -> u64 {
    SPENT.with(|s| s.borrow().as_ref().map_or(0, |s| s.scanned.get()))
}

/// Past the statement's deadline is `57014` — for work that reads no
/// rows but can run long (a JSON path's items).
pub fn check_deadline() -> Result<()> {
    SPENT.with(|s| match s.borrow().as_ref() {
        Some(s) => check_time(&s.budget()),
        None => Ok(()),
    })
}

/// The statement cancelled ([`crate::cancel`]), or the process stopping:
/// [`check_deadline`] without the clock, for where a statement's
/// transaction has not begun (no time is set there).
pub fn check_cancelled() -> Result<()> {
    refuse_if_stopping()?;
    SPENT.with(|s| match s.borrow().as_ref() {
        Some(s) => s.budget().requests.check(),
        None => Ok(()),
    })
}

/// [`check_cancelled`], and its time looked at too.
pub(crate) fn check_now() -> Result<()> {
    SPENT.with(|s| match s.borrow().as_ref() {
        Some(s) => check_time(&s.budget()),
        None => refuse_if_stopping(),
    })
}

/// [`check_cancelled`] at every few steps of a routine (most cost less than
/// it); its time is looked at more rarely still (the clock costs more).
/// A statement among them looks by itself.
pub(crate) fn step() -> Result<()> {
    const LOOK: u32 = 8;
    const EVERY: u32 = 64;
    thread_local! {
        static STEPS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let n = STEPS.with(|s| {
        s.set(s.get().wrapping_add(1));
        s.get()
    });
    if n.is_multiple_of(EVERY) {
        check_now()
    } else if n.is_multiple_of(LOOK) {
        check_cancelled()
    } else {
        Ok(())
    }
}

/// The current statement's session's requests, if it runs in one.
pub fn requests() -> Option<std::sync::Arc<crate::cancel::Requests>> {
    SPENT.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.budget().requests.0.clone())
    })
}

fn check_time(b: &Budget) -> Result<()> {
    refuse_if_stopping()?;
    b.requests.check()?;
    if let Some(d) = b.deadline
        && crate::datetime::clock()? > d
    {
        return Err(timed_out());
    }
    Ok(())
}

/// The statement's result has `n` rows: over the row budget is `54000`;
/// past the deadline `57014`.
pub fn charge_rows(n: usize) -> Result<()> {
    SPENT.with(|s| {
        let s = s.borrow();
        let Some(s) = s.as_ref() else {
            return Ok(());
        };
        if s.budget().max_rows.is_some_and(|m| n as u64 > m) {
            return Err(Error::program_limit(format!(
                "the statement returns more than {} rows, the session's budget",
                s.budget().max_rows.unwrap_or_default()
            )));
        }
        check_time(&s.budget())
    })
}
