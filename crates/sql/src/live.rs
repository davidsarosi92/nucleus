// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Live queries (PLAN.md §M16.6 S2): `SUBSCRIBE name AS query`,
//! `CHANGES name [WAIT ms]`, `UNSUBSCRIBE name | ALL`.
//!
//! A subscription keeps its query, its parameters, its result as a
//! multiset of rows and the snapshot it was read at, and a watch of the
//! tables the query read (`Kv::watch_writes`), with the catalog's
//! definitions.  `CHANGES` runs the query again at a new snapshot once
//! a commit the last run did not see wrote one of those ranges, and
//! answers the difference as rows of `(nc_ts, nc_diff, columns…)` — the
//! snapshot's commit, `+n` or `−n` copies of the row (an update is a −1
//! and a +1 at the same `nc_ts`); prior art: Materialize's `SUBSCRIBE`
//! (`mz_timestamp`, `mz_diff`), Convex's invalidation by read set.  No
//! transaction is held while it waits.
//!
//! Subscriptions to the same query with the same parameters, by the same
//! identity in the same database, share their runs (S4; Hasura's
//! multiplexing): after a commit, the first to look runs the query, and
//! the others take its result — and its batch, where they held the result
//! it started from — when it is as new as what they wait for.
//!
//! A query over one table's rows, each output row of one table row
//! (filters, policies, a projection: no aggregate, `DISTINCT`, limit,
//! join or subquery), keeps its result by the rows' keys, and its watch
//! the keys commits write (`Kv::watch_writes_keyed`): after a commit it
//! reads those rows alone and runs its filters and projection on them —
//! not the whole query (S4).  Where a commit is not known key by key (the
//! catalog changed, too many keys, a bulk load) it runs whole.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;
use std::ops::ControlFlow;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use nucleus_kv::{Kv, KvTxn, Timestamp, TxnOptions, WriteWatch, WrittenKeys};

use crate::access::Who;
use crate::ast::{Query, Statement, Wait};
use crate::binder::Binder;
use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::expr::Expr;
use crate::ext::{Registry, Volatility};
use crate::fasthash::{FastBuild, FastMap};
use crate::plan::{Access, Plan};
use crate::session::{OutColumn, Output, Sink};
use crate::types::{DataType, Row, Value};

/// Subscriptions one session may hold.
pub const PER_SESSION: usize = 64;
/// Live watches the database may hold (every session's subscriptions).
pub const IN_DATABASE: usize = 10_000;
/// Rows a subscription's result may hold.
pub const ROWS: usize = 100_000;
/// The longest `WAIT`.
pub(crate) const MOST_WAIT: Duration = Duration::from_secs(3600);
/// A wait's slice: between two, a stopping server is noticed.
pub(crate) const SLICE: Duration = Duration::from_secs(1);

/// The functions whose answer changes with time, not with the data: a
/// live query re-run on commits would not follow them.
const TIMED: [&str; 7] = [
    "now",
    "current_date",
    "current_timestamp",
    "localtime",
    "localtimestamp",
    "statement_timestamp",
    "transaction_timestamp",
];

/// The `STABLE` functions that answer from the session's identity and
/// settings alone.
const OF_THE_SESSION: [&str; 3] = ["current_user", "session_user", "current_setting"];

/// A session's subscriptions, by name.
#[derive(Default)]
pub struct Subscriptions {
    by_name: BTreeMap<String, Subscription>,
}

impl std::fmt::Debug for Subscriptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.by_name.keys()).finish()
    }
}

struct Subscription {
    /// The query, as a statement.
    stmt: Statement,
    /// The text its plan is kept by in the session's catalog cache.
    key: String,
    params: Vec<Value>,
    columns: Vec<OutColumn>,
    /// The result as of `seen`: each row, and how many times (shared with
    /// the subscriptions that took the same run).
    rows: Arc<Counts>,
    /// The snapshot the last run read.
    seen: Timestamp,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    watch: WriteWatch,
    /// Its runs, shared with the same query's subscriptions.
    shared: Arc<Shared>,
    /// The identity it runs as: the session's when it subscribed (its
    /// settings too; as its parameters, bound then).
    who: Option<Arc<Who>>,
    /// Its result by row, where its query is over one table's rows.
    rowwise: Option<Rowwise>,
}

/// A query over one table's rows ([`RowwisePlans`]) and its result by the
/// rows' keys.
#[derive(Clone)]
struct Rowwise {
    plans: Arc<RowwisePlans>,
    by_key: Arc<ByKey>,
}

/// A result by the keys of the rows each output row came of.
#[derive(Clone, Default)]
struct ByKey {
    rows: FastMap<Vec<u8>, Vec<Row>>,
    /// The output rows, all keys' together.
    total: usize,
}

/// A query's plan over one table's rows, each output row of one row:
/// `Project` over `Filter`s and row-level security over the table's scan
/// (a sort above dropped: a result is a multiset).
pub(crate) struct RowwisePlans {
    pub(crate) table: Table,
    /// The plan, the primary key's columns after the query's own.
    full: Plan,
    /// The conditions a row passes, from the scan up: the scan's filter
    /// (which keeps those its access applies), then each filter and
    /// row-level security policy above it, in order (a policy's barrier
    /// is the optimizer's: run, it is a filter).
    conditions: Vec<Expr>,
    /// The projection, the primary key's columns after.
    exprs: Vec<Expr>,
    /// The query's columns.
    out: usize,
}

impl RowwisePlans {
    /// Of `plan`, if it is over one table's rows.
    pub(crate) fn of(plan: &Plan) -> Option<RowwisePlans> {
        let mut p = plan;
        while let Plan::Sort { input, .. } = p {
            p = input;
        }
        // Without a projection: the table's columns, as they are.
        let (input, exprs) = match p {
            Plan::Project { input, exprs } => (&**input, exprs.clone()),
            other => (other, Vec::new()),
        };
        let projected = matches!(p, Plan::Project { .. });
        let mut layers = Vec::new();
        let mut below = input;
        let (table, access, filter) = loop {
            match below {
                Plan::Filter { input, predicate } => {
                    layers.push(predicate.clone());
                    below = input;
                }
                Plan::Secure { input, policy } => {
                    layers.push(policy.clone());
                    below = input;
                }
                Plan::Scan {
                    table,
                    access,
                    filter,
                    ..
                } => break (table, access, filter),
                _ => return None,
            }
        };
        layers.reverse();
        let stored_by_key = table.storage == "row"
            && table.columnar.is_empty()
            && table.copy == crate::column_store::CopyState::Ready
            && !table.primary_key.is_empty()
            && table.partition_by.is_none()
            && table.stream.is_none();
        if !stored_by_key {
            return None;
        }
        let exprs = if projected {
            exprs
        } else {
            (0..table.columns.len()).map(Expr::Column).collect()
        };
        if matches!(access, Access::Method { .. }) {
            // Its condition is served by the index, not in the filter.
            return None;
        }
        let conditions: Vec<Expr> = filter.iter().cloned().chain(layers).collect();
        // Of the row alone: nothing read of other rows or tables.
        let mut alone = true;
        for e in conditions.iter().chain(&exprs) {
            e.walk(&mut |x| {
                if matches!(x, Expr::Subquery(_) | Expr::Outer { .. }) {
                    alone = false;
                }
            });
        }
        if !alone {
            return None;
        }
        let mut with_key = exprs.clone();
        with_key.extend(table.primary_key.iter().map(|&c| Expr::Column(c)));
        Some(RowwisePlans {
            table: table.clone(),
            full: Plan::Project {
                input: Box::new(input.clone()),
                exprs: with_key.clone(),
            },
            conditions,
            exprs: with_key,
            out: exprs.len(),
        })
    }

    /// The plan over `rows` (the table's, whole) in place of its scan.
    fn over(&self, rows: Vec<Row>) -> Plan {
        let width = self.table.columns.len();
        let mut p = Plan::Values {
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Expr::Literal).collect())
                .collect(),
            width,
        };
        for c in &self.conditions {
            p = Plan::Filter {
                input: Box::new(p),
                predicate: c.clone(),
            };
        }
        Plan::Project {
            input: Box::new(p),
            exprs: self.exprs.clone(),
        }
    }

    /// An output row of [`full`](Self::full) or [`over`](Self::over):
    /// its row's key, and the query's row.
    fn split(&self, mut row: Row) -> (Vec<u8>, Row) {
        let pk = row.split_off(self.out);
        (crate::catalog::row_key(&self.table, &pk), row)
    }

    /// Whether a row's answer is its own and the session's: no function
    /// is called that may read something else (a policy's `STABLE` one
    /// another table).
    pub(crate) fn alone(&self) -> bool {
        let mut alone = true;
        for e in self.conditions.iter().chain(&self.exprs) {
            e.walk(&mut |x| {
                if let Expr::Call(f, _) = x {
                    alone &= f.volatility() == Volatility::Immutable
                        || f.routine().is_none() && OF_THE_SESSION.contains(&f.name());
                }
            });
        }
        alone
    }

    /// The query's rows of the table's rows under `keys` (in order, each
    /// once) in `txn`'s snapshot, each with its key: they are read, and
    /// the filters, policies and projection run on them, as `who`.
    pub(crate) fn read(
        &self,
        cx: &Context<'_>,
        who: Option<&Arc<Who>>,
        params: &[Value],
        txn: &dyn KvTxn,
        keys: &[Vec<u8>],
    ) -> Result<Vec<(Vec<u8>, Row)>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut got = Vec::with_capacity(keys.len());
        crate::storage::of(&self.table)?.get_many(
            txn,
            &self.table,
            keys,
            None,
            &mut crate::enums::Labels::default(),
            &mut got,
        )?;
        let present: Vec<Row> = got.into_iter().flatten().collect();
        if present.is_empty() {
            return Ok(Vec::new());
        }
        let budget = (cx.budget)()?;
        let mut kept = Kept::default();
        as_who(who, || {
            crate::budget::with_budget(budget, || {
                execute(txn, cx.reg, &self.over(present), params, &mut kept)
            })
        })?;
        Ok(kept.rows.into_iter().map(|r| self.split(r)).collect())
    }

    /// Up to `most` of the table's rows from the row key `start` on, up to
    /// `last` and with it; and where the next begin, if any may be left.
    pub(crate) fn batch(
        &self,
        txn: &dyn KvTxn,
        start: Vec<u8>,
        last: Option<&[u8]>,
        most: usize,
    ) -> Result<(Vec<Row>, Option<Vec<u8>>)> {
        let past = |k: &[u8]| [k, &[0]].concat();
        let scan = crate::storage::Scan {
            txn,
            table: &self.table,
            start,
            end: match last {
                Some(k) => Some(past(k)),
                None => nucleus_kv::prefix_end(&self.table.index_prefix(0)),
            },
            wanted: None,
            validated: false,
            bounds: Vec::new(),
            dicts: Vec::new(),
            fragment: None,
        };
        let mut rows = Vec::with_capacity(most);
        for r in crate::storage::of(&self.table)?.rows(scan)? {
            let (key, row) = r?;
            rows.push(row);
            if rows.len() == most {
                return Ok((rows, Some(past(&key))));
            }
        }
        Ok((rows, None))
    }

    /// The query's rows of `rows`, the table's whole ones, each with its
    /// key: the filters, policies and projection run on them, as the
    /// identity and within the budget there are.
    pub(crate) fn run(
        &self,
        cx: &Context<'_>,
        txn: &dyn KvTxn,
        rows: Vec<Row>,
    ) -> Result<Vec<(Vec<u8>, Row)>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut kept = Kept::default();
        execute(txn, cx.reg, &self.over(rows), &[], &mut kept)?;
        Ok(kept.rows.into_iter().map(|r| self.split(r)).collect())
    }

    /// A watch of the table and the catalog, keeping the keys written of
    /// the table's rows (`None`: the store has none, or the database
    /// holds [`IN_DATABASE`] already).
    pub(crate) fn follow(&self, kv: &dyn Kv) -> Option<WriteWatch> {
        if kv.write_watches() >= IN_DATABASE {
            return None;
        }
        let (keys, table) = self.watched();
        kv.watch_writes_keyed(self.ranges(), keys, table)
    }

    /// What it reads: the table, and the catalog's definitions.
    pub(crate) fn ranges(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        std::iter::once(self.watched().1)
            .chain(catalogs())
            .collect()
    }

    /// The ranges a watch keeps the keys of: the table's rows; and
    /// passes over: its other indexes.
    fn watched(&self) -> ((Vec<u8>, Vec<u8>), (Vec<u8>, Vec<u8>)) {
        let id = self.table.id;
        let rows = (
            crate::catalog::index_prefix_of(id, 0),
            crate::catalog::index_prefix_of(id, 1),
        );
        let start = crate::catalog::index_prefix_of(id, 0)[..5].to_vec();
        let end = match id.checked_add(1) {
            Some(n) => crate::catalog::index_prefix_of(n, 0)[..5].to_vec(),
            None => vec![start[0] + 1],
        };
        (rows, (start, end))
    }
}

/// A watch of `ranges`, keeping the keys of `rowwise`'s table's rows.
fn watch(
    kv: &dyn Kv,
    ranges: &[(Vec<u8>, Vec<u8>)],
    rowwise: Option<&Rowwise>,
) -> Result<WriteWatch> {
    let w = match rowwise {
        Some(r) => {
            let (keys, ignored) = r.plans.watched();
            kv.watch_writes_keyed(ranges.to_vec(), keys, ignored)
        }
        None => kv.watch_writes(ranges.to_vec()),
    };
    w.ok_or_else(|| Error::feature("this database has no live queries"))
}

/// Runs `f` as `who` (where a subscription has one).
fn as_who<T>(who: Option<&Arc<Who>>, f: impl FnOnce() -> T) -> T {
    match who {
        Some(w) => crate::access::with_who(w, f),
        None => f(),
    }
}

/// A run's result, kept for the subscriptions that share it.
struct Ran {
    at: Timestamp,
    columns: Vec<OutColumn>,
    rows: Arc<Counts>,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    /// The result its runner held before (only its address: a
    /// subscription holding the same one takes `batch` as it is).
    from: Weak<Counts>,
    /// What changed from `from` to `rows`.
    batch: Vec<(Row, i64)>,
    /// The result by row, where the query is over one table's rows.
    rowwise: Option<Rowwise>,
}

/// The runs of the subscriptions to one query, with the same parameters,
/// by the same identity, in the same database: the newest, and whether
/// one is being made.
#[derive(Default)]
struct Shared {
    state: Mutex<SharedState>,
    ran: Condvar,
}

#[derive(Default)]
struct SharedState {
    running: bool,
    last: Option<Arc<Ran>>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ends a run on [`Shared`] however it ends (an error, a panic): the
/// next waiting subscription runs it then.
struct Running<'a>(&'a Shared);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        locked(&self.0.state).running = false;
        self.0.ran.notify_all();
    }
}

impl Shared {
    /// The runs shared by `key`'s subscriptions in this process; a
    /// session that presented subjects' keys, or a database that does not
    /// tell itself apart from others ([`Kv::instance`] 0), shares none.
    fn of(
        kv: &dyn Kv,
        reg: &Registry,
        who: Option<&Arc<Who>>,
        key: &str,
        params: &[Value],
    ) -> Arc<Shared> {
        let Some(who) = who.filter(|_| kv.instance() != 0 && !crate::sealed::presenting()) else {
            return Arc::default();
        };
        let key = format!(
            "{}\u{0}{:p}\u{0}{who:?}\u{0}{key}\u{0}{params:?}",
            kv.instance(),
            reg as *const Registry,
        );
        static ALL: OnceLock<Mutex<HashMap<String, Weak<Shared>>>> = OnceLock::new();
        let mut all = locked(ALL.get_or_init(Default::default));
        if let Some(s) = all.get(&key).and_then(Weak::upgrade) {
            return s;
        }
        all.retain(|_, s| s.strong_count() > 0);
        let s = Arc::<Shared>::default();
        all.insert(key, Arc::downgrade(&s));
        s
    }

    /// A result at `mark` or later: the newest kept, else one `run` makes
    /// — or, while another subscription makes one, the one it made; and
    /// whether `run` made it.
    fn ran(&self, mark: Timestamp, run: impl FnOnce() -> Result<Ran>) -> Result<(Arc<Ran>, bool)> {
        let mut st = locked(&self.state);
        loop {
            if let Some(r) = st.last.as_ref().filter(|r| r.at >= mark) {
                crate::metrics::LIVE_SHARED.inc();
                return Ok((Arc::clone(r), false));
            }
            if !st.running {
                break;
            }
            st = self
                .ran
                .wait_timeout(st, SLICE)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            crate::budget::refuse_if_stopping()?;
        }
        st.running = true;
        // Let go of while it runs: a result held by its runner alone is
        // changed in place, not copied.
        let last = st.last.take();
        drop(st);
        drop(last);
        let running = Running(self);
        let r = Arc::new(run()?);
        let mut st = locked(&self.state);
        if st.last.as_ref().is_none_or(|l| l.at < r.at) {
            st.last = Some(Arc::clone(&r));
        }
        drop(st);
        drop(running);
        Ok((r, true))
    }
}

/// Waits for a commit past `seen` to what `watch` watches, up to `left` or
/// [`SLICE`]: for the caller to look again.  The statement cancelled or the
/// server stopping ends it with their error, the first at once.
pub(crate) fn wait_for_commit(
    requests: &crate::cancel::Requests,
    watch: &nucleus_kv::WriteWatch,
    seen: Timestamp,
    left: Duration,
) -> Result<()> {
    let _waking = requests.waking(watch.waker());
    crate::budget::refuse_if_stopping()?;
    requests.check()?;
    watch.wait(seen, left.min(SLICE));
    requests.check()
}

/// One run of a live query.
pub(crate) struct Run {
    pub(crate) at: Timestamp,
    pub(crate) columns: Vec<OutColumn>,
    pub(crate) rows: Vec<Row>,
    pub(crate) ranges: Vec<(Vec<u8>, Vec<u8>)>,
    /// Its result by row, where it was run over one table's rows.
    rowwise: Option<Rowwise>,
}

/// What a run needs of the session: its database, its functions, and a
/// fresh budget for each run.
pub(crate) struct Context<'a> {
    pub(crate) kv: &'a dyn Kv,
    pub(crate) reg: &'a Registry,
    pub(crate) budget: &'a dyn Fn() -> Result<crate::budget::Budget>,
    /// Whether the statement was cancelled: a wait runs under no budget.
    pub(crate) requests: &'a crate::cancel::Requests,
}

/// What a run runs: the query, its plan's key in the session's catalog
/// cache, its parameters, its identity, and whether it may be over one
/// table's rows.
pub(crate) struct Asked<'a> {
    pub(crate) stmt: &'a Statement,
    pub(crate) key: &'a str,
    pub(crate) params: &'a [Value],
    pub(crate) who: Option<&'a Arc<Who>>,
    pub(crate) rowwise: bool,
}

/// The query run whole in `txn`'s snapshot, as `asked.who`, under a
/// budget of its own: its rows, columns, and the key ranges it read —
/// each table its checks looked at, whole, and the catalog's definitions.
pub(crate) fn run(cx: &Context<'_>, asked: &Asked<'_>, txn: &mut dyn KvTxn) -> Result<Run> {
    crate::metrics::LIVE_RUNS.inc();
    let budget = (cx.budget)()?;
    as_who(asked.who, || {
        crate::budget::with_budget(budget, || {
            crate::catalog_cache::with_text(asked.stmt, Some(asked.key), || run_in(cx, asked, txn))
        })
    })
}

/// A run's rows, refused past [`ROWS`].
#[derive(Default)]
struct Kept {
    columns: Vec<OutColumn>,
    rows: Vec<Row>,
}

impl Sink for Kept {
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn row(&mut self, row: Row) -> Result<ControlFlow<()>> {
        self.keep(row)?;
        Ok(ControlFlow::Continue(()))
    }

    fn takes_batches(&self) -> bool {
        true
    }
}

impl Kept {
    fn keep(&mut self, row: Row) -> Result<()> {
        if self.rows.len() == ROWS {
            return Err(Error::program_limit(format!(
                "a live query's result may hold {ROWS} rows at most"
            )));
        }
        crate::budget::charge_rows(self.rows.len() + 1)?;
        self.rows.push(row);
        Ok(())
    }
}

/// `plan`'s rows into `kept` (in batches of columns where the executor
/// has them so).
fn execute(
    txn: &dyn KvTxn,
    reg: &Registry,
    plan: &Plan,
    params: &[Value],
    kept: &mut Kept,
) -> Result<()> {
    let mut ctx = crate::expr::Ctx::new(txn, reg, params);
    ctx.needed = crate::prune::needed(plan);
    if let Some(batches) = crate::vector::batches(plan, &ctx, None)? {
        for b in batches {
            let b = b?;
            for i in b.sel.iter() {
                kept.keep(b.row(i))?;
            }
        }
    } else {
        for row in crate::exec::build(plan, &ctx, None)? {
            kept.keep(row?)?;
        }
    }
    Ok(())
}

/// The query run as a statement is (its plan kept by the session's
/// catalog cache, as a query's) — or, over one table's rows, its plan
/// with the rows' keys.
fn run_in(cx: &Context<'_>, asked: &Asked<'_>, txn: &mut dyn KvTxn) -> Result<Run> {
    let at = txn.read_ts();
    let mut kept = Kept::default();
    let (r, tables) = crate::audit::noting(|| -> Result<Option<Rowwise>> {
        if asked.rowwise
            && let Statement::Query(q) = asked.stmt
        {
            let ro: &dyn KvTxn = &*txn;
            let bound = Binder::new(ro, cx.reg).checked().query(q)?;
            let columns =
                crate::session::columns_of(bound.scope.cols.iter().map(|c| (c.name.clone(), c.ty)));
            let plan = crate::optimizer::optimize(bound.plan, ro);
            if let Some(plans) = RowwisePlans::of(&plan) {
                kept.columns = columns;
                execute(ro, cx.reg, &plans.full, asked.params, &mut kept)?;
                let mut by_key = ByKey::default();
                let rows = std::mem::take(&mut kept.rows);
                for row in rows {
                    let (key, row) = plans.split(row);
                    kept.rows.push(row.clone());
                    by_key.rows.entry(key).or_default().push(row);
                }
                by_key.total = kept.rows.len();
                return Ok(Some(Rowwise {
                    plans: Arc::new(plans),
                    by_key: Arc::new(by_key),
                }));
            }
        }
        crate::session::execute(txn, cx.reg, asked.stmt, asked.params, &mut kept)?;
        Ok(None)
    });
    let rowwise = r?;
    let Kept { columns, rows } = kept;
    let ranges = ranges_of(&*txn, &tables)?;
    Ok(Run {
        at,
        columns,
        rows,
        ranges,
        rowwise,
    })
}

/// The key ranges of `tables` (those that are tables: each whole, its
/// rows and indexes, under its 5-byte prefix; a partitioned one's
/// partitions too), and the catalog's.
fn ranges_of(txn: &dyn KvTxn, tables: &BTreeSet<String>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut ids = BTreeSet::new();
    for name in tables {
        if let Some(t) = crate::catalog::get_table(txn, name)? {
            ids.insert(t.id);
            if t.partition_by.is_some() {
                for p in crate::catalog::tables(txn)? {
                    if p.partition_of.as_ref().is_some_and(|(of, _)| of == &t.name) {
                        ids.insert(p.id);
                    }
                }
            }
        }
    }
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = ids
        .into_iter()
        .map(|id| {
            let start = crate::catalog::index_prefix_of(id, 0)[..5].to_vec();
            let end = match id.checked_add(1) {
                Some(n) => crate::catalog::index_prefix_of(n, 0)[..5].to_vec(),
                None => vec![start[0] + 1],
            };
            (start, end)
        })
        .collect();
    out.extend(catalogs());
    Ok(out)
}

/// The catalog's definitions' ranges.
fn catalogs() -> impl Iterator<Item = (Vec<u8>, Vec<u8>)> {
    (crate::catalog_cache::WATCHED.iter()).map(|(s, e)| (s.to_vec(), e.to_vec()))
}

/// Refused: a function whose answer changes with time or by itself
/// (`now()`, `random()`, `nextval`) — a re-run on commits would not
/// follow it.
pub(crate) fn refuse_timed(plan: &Plan) -> Result<()> {
    fn walk(plan: &Plan, bad: &mut Option<String>) {
        plan.for_each_expr(&mut |e| {
            e.walk(&mut |x| match x {
                Expr::Subquery(s) => walk(&s.plan, bad),
                Expr::Call(f, _)
                    if f.volatility() == Volatility::Volatile
                        || TIMED.contains(&f.name().to_ascii_lowercase().as_str()) =>
                {
                    bad.get_or_insert_with(|| f.name().to_string());
                }
                _ => {}
            })
        });
        for (c, _) in plan.child_levels() {
            walk(c, bad);
        }
    }
    // (What another database commits wakes nothing here.)
    fn beside(plan: &Plan) -> bool {
        let mut found = matches!(plan, Plan::Beside { .. });
        plan.for_each_expr(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Subquery(s) = x {
                    found |= beside(&s.plan);
                }
            })
        });
        found || plan.children().into_iter().any(beside)
    }
    // (Nor does what another system commits.)
    fn foreign(plan: &Plan) -> Option<String> {
        let mut found = match plan {
            Plan::Foreign { source, .. } => Some(source.name.clone()),
            _ => None,
        };
        plan.for_each_expr(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Subquery(s) = x {
                    found = found.take().or_else(|| foreign(&s.plan));
                }
            })
        });
        found.or_else(|| plan.children().into_iter().find_map(foreign))
    }
    if let Some(t) = foreign(plan) {
        return Err(Error::feature(format!(
            "a live query cannot read {t}: changes made outside this database are not followed"
        )));
    }
    if beside(plan) {
        return Err(Error::feature(
            "a live query cannot read another database: its changes are not followed",
        ));
    }
    let mut bad = None;
    walk(plan, &mut bad);
    match bad {
        Some(f) => Err(Error::feature(format!(
            "a live query cannot call {f}(): its answer changes without a commit"
        ))),
        None => Ok(()),
    }
}

/// `(nc_ts, nc_diff, columns…)`: what `SUBSCRIBE` and `CHANGES` answer
/// for a query of `columns`.
pub(crate) fn out_columns(columns: &[OutColumn]) -> Vec<OutColumn> {
    let mut out = vec![
        OutColumn {
            name: "nc_ts".into(),
            ty: DataType::BigInt,
            not_null: true,
        },
        OutColumn {
            name: "nc_diff".into(),
            ty: DataType::BigInt,
            not_null: true,
        },
    ];
    out.extend(columns.iter().cloned());
    out
}

fn ts_value(ts: Timestamp) -> Value {
    Value::Int(i64::try_from(u64::from(ts)).unwrap_or(i64::MAX))
}

/// A result's row with its hash, computed once: a result's counts are
/// kept by that hash alone, so a row's values are hashed once a run — not
/// again for the count, the lookup in the last result, and its own.
#[derive(Clone)]
struct Keyed {
    hash: u64,
    row: Row,
}

impl PartialEq for Keyed {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.row == other.row
    }
}

impl Eq for Keyed {}

impl std::hash::Hash for Keyed {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// A result: each row, and how many times.
type Counts = FastMap<Keyed, i64>;

fn counted(rows: Vec<Row>) -> Counts {
    let build = FastBuild::default();
    let mut m = Counts::with_capacity_and_hasher(rows.len(), build);
    for row in rows {
        let hash = build.hash_one(&row);
        *m.entry(Keyed { hash, row }).or_insert(0) += 1;
    }
    m
}

/// What changed from `old` to `new`: each row and its count's change,
/// the rows gone first, each part in the rows' order.
fn diff(old: &Counts, new: &Counts) -> Vec<(Row, i64)> {
    let mut gone = Vec::new();
    let mut came = Vec::new();
    for (k, n) in new {
        let d = n - old.get(k).copied().unwrap_or(0);
        if d < 0 {
            gone.push((k.row.clone(), d));
        } else if d > 0 {
            came.push((k.row.clone(), d));
        }
    }
    for (k, n) in old {
        if !new.contains_key(k) {
            gone.push((k.row.clone(), -n));
        }
    }
    let key = |(r, _): &(Row, i64)| crate::encoding::encode_row(r);
    gone.sort_by_cached_key(key);
    came.sort_by_cached_key(key);
    gone.extend(came);
    gone
}

/// Builds a result's batch from each row's change of count, the rows
/// gone first, each part in the rows' order.
fn batch_of(delta: FastMap<Keyed, i64>) -> Vec<(Row, i64)> {
    let (mut gone, mut came): (Vec<_>, Vec<_>) = delta
        .into_iter()
        .filter(|(_, d)| *d != 0)
        .map(|(k, d)| (k.row, d))
        .partition(|(_, d)| *d < 0);
    let key = |(r, _): &(Row, i64)| crate::encoding::encode_row(r);
    gone.sort_by_cached_key(key);
    came.sort_by_cached_key(key);
    gone.extend(came);
    gone
}

impl Subscription {
    /// The rows commits wrote (`keys`, their table's) applied to its
    /// result in `txn`'s snapshot: each read, its filters, policies and
    /// projection run on it, its output rows in place of those its key
    /// had (PLAN.md §M16.6 S4).
    fn apply(&mut self, cx: &Context<'_>, txn: &dyn KvTxn, mut keys: Vec<Vec<u8>>) -> Result<Ran> {
        crate::metrics::LIVE_APPLIED.inc();
        let at = txn.read_ts();
        let Some(rowwise) = self.rowwise.as_mut() else {
            return Err(Error::internal(
                "a live query applied rows without a table's",
            ));
        };
        let plans = Arc::clone(&rowwise.plans);
        keys.sort_unstable();
        keys.dedup();
        let mut fresh: FastMap<Vec<u8>, Vec<Row>> = FastMap::default();
        for (key, row) in plans.read(cx, self.who.as_ref(), &self.params, txn, &keys)? {
            fresh.entry(key).or_default().push(row);
        }
        let from = Arc::downgrade(&self.rows);
        let build = FastBuild::default();
        let mut delta: FastMap<Keyed, i64> = FastMap::default();
        let by_key = Arc::make_mut(&mut rowwise.by_key);
        for key in &keys {
            if let Some(old) = by_key.rows.remove(key) {
                by_key.total -= old.len();
                for row in old {
                    let hash = build.hash_one(&row);
                    *delta.entry(Keyed { hash, row }).or_insert(0) -= 1;
                }
            }
            if let Some(new) = fresh.remove(key) {
                by_key.total += new.len();
                for row in &new {
                    let hash = build.hash_one(row);
                    *delta
                        .entry(Keyed {
                            hash,
                            row: row.clone(),
                        })
                        .or_insert(0) += 1;
                }
                by_key.rows.insert(key.clone(), new);
            }
        }
        if by_key.total > ROWS {
            return Err(Error::program_limit(format!(
                "a live query's result may hold {ROWS} rows at most"
            )));
        }
        let counts = Arc::make_mut(&mut self.rows);
        for (k, d) in &delta {
            if *d == 0 {
                continue;
            }
            let n = counts.entry(k.clone()).or_insert(0);
            *n += d;
            if *n == 0 {
                counts.remove(k);
            }
        }
        Ok(Ran {
            at,
            columns: self.columns.clone(),
            rows: Arc::clone(&self.rows),
            ranges: self.ranges.clone(),
            from,
            batch: batch_of(delta),
            rowwise: self.rowwise.clone(),
        })
    }

    /// The next result, at `mark` or later: the rows its commits wrote
    /// applied, or the query run whole — or the result another
    /// subscription to the same query made; and whether this one made it
    /// (its batch is then from the result it held, which applying rows
    /// has changed in place).
    fn next(&mut self, cx: &Context<'_>, mark: Timestamp) -> Result<(Arc<Ran>, bool)> {
        // A session presenting subjects' keys runs its own, and keeps it;
        // so does a query over one table's rows: applying the rows a
        // commit wrote costs each subscription less than a copy of a
        // shared result would (measured: 10 subscriptions to 10 000 rows,
        // 0.07 ms against 3.1).
        let shared = if crate::sealed::presenting() || self.rowwise.is_some() {
            Arc::default()
        } else {
            Arc::clone(&self.shared)
        };
        shared.ran(mark, || {
            let mut txn = cx.kv.begin(TxnOptions::read_only())?;
            let at = txn.read_ts();
            if self.rowwise.is_some()
                && let WrittenKeys::Keys(keys) = self.watch.written(self.seen, at)
            {
                return self.apply(cx, &*txn, keys);
            }
            let asked = Asked {
                stmt: &self.stmt,
                key: &self.key,
                params: &self.params,
                who: self.who.as_ref(),
                rowwise: self.rowwise.is_some(),
            };
            let r = run(cx, &asked, &mut *txn)?;
            let rows = Arc::new(counted(r.rows));
            let batch = diff(&self.rows, &rows);
            Ok(Ran {
                at: r.at,
                columns: r.columns,
                rows,
                ranges: r.ranges,
                from: Arc::downgrade(&self.rows),
                batch,
                rowwise: r.rowwise,
            })
        })
    }
}

/// How long `[WAIT ms]` asks for: at most [`MOST_WAIT`].
pub(crate) fn wait_of(wait: Option<&Wait>, params: &[Value]) -> Result<Duration> {
    Ok(match wait {
        None => Duration::ZERO,
        Some(Wait::Ms(ms)) => Duration::from_millis(*ms),
        Some(Wait::Param(n)) => match params.get(n.wrapping_sub(1)) {
            Some(Value::Int(ms)) if *ms >= 0 => Duration::from_millis(*ms as u64),
            _ => {
                return Err(Error::invalid_parameter(format!(
                    "WAIT ${n}: milliseconds, a whole number not below 0"
                )));
            }
        },
    }
    .min(MOST_WAIT))
}

impl Subscriptions {
    /// Whether it has none.
    pub(crate) fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// `SUBSCRIBE name AS query`.
    pub(crate) fn subscribe(
        &mut self,
        cx: &Context<'_>,
        name: &str,
        query: &Query,
        params: &[Value],
    ) -> Result<Output> {
        if self.by_name.contains_key(name) {
            return Err(Error::duplicate_object(format!(
                "subscription \"{name}\" already exists"
            )));
        }
        if self.by_name.len() >= PER_SESSION {
            return Err(Error::program_limit(format!(
                "a session may hold {PER_SESSION} subscriptions at most"
            )));
        }
        if cx.kv.write_watches() >= IN_DATABASE {
            return Err(Error::configuration_limit(format!(
                "the database holds {IN_DATABASE} live queries already"
            )));
        }
        let kv = cx.kv;
        // Refused before it runs: what its re-runs would not follow.
        {
            let txn = kv.begin(TxnOptions::read_only())?;
            let bound = Binder::new(&*txn, cx.reg).checked().query(query)?;
            refuse_timed(&bound.plan)?;
        }
        let stmt = Statement::Query(query.clone());
        let key = format!("\u{2}live {stmt:?}");
        let who = crate::access::current_who();
        let shared = Shared::of(kv, cx.reg, who.as_ref(), &key, params);
        let asked = Asked {
            stmt: &stmt,
            key: &key,
            params,
            who: who.as_ref(),
            rowwise: true,
        };
        let mut txn = kv.begin(TxnOptions::read_only())?;
        let r = run(cx, &asked, &mut *txn)?;
        drop(txn);
        // Begun after the run: its mark starts at the newest commit,
        // past the run's snapshot if anything came since (and a keyed one
        // knows no key of those).
        let watch = watch(kv, &r.ranges, r.rowwise.as_ref())?;
        let columns = out_columns(&r.columns);
        let ts = ts_value(r.at);
        let rows: Vec<Row> = r
            .rows
            .iter()
            .map(|row| {
                let mut out = vec![ts.clone(), Value::Int(1)];
                out.extend(row.iter().cloned());
                out
            })
            .collect();
        self.by_name.insert(
            name.to_string(),
            Subscription {
                stmt,
                key,
                params: params.to_vec(),
                columns: r.columns,
                rows: Arc::new(counted(r.rows)),
                seen: r.at,
                ranges: r.ranges,
                watch,
                shared,
                who,
                rowwise: r.rowwise,
            },
        );
        Ok(Output::Rows { columns, rows })
    }

    /// `CHANGES name [WAIT ms]`.
    pub(crate) fn changes(
        &mut self,
        cx: &Context<'_>,
        name: &str,
        wait: Option<&Wait>,
        params: &[Value],
    ) -> Result<Output> {
        let wait = wait_of(wait, params)?;
        let Some(sub) = self.by_name.get_mut(name) else {
            return Err(Error::undefined_object(format!(
                "subscription \"{name}\" does not exist"
            )));
        };
        let deadline = std::time::Instant::now() + wait;
        loop {
            let mark = sub.watch.last();
            if mark > sub.seen {
                let (ran, made) = match sub.next(cx, mark) {
                    Ok(r) => r,
                    Err(e) => {
                        // Its tables gone or out of reach: it ends.
                        self.by_name.remove(name);
                        return Err(e);
                    }
                };
                if ran.columns != sub.columns {
                    self.by_name.remove(name);
                    return Err(Error::prerequisite(format!(
                        "subscription \"{name}\" ended: its query's columns changed"
                    )));
                }
                sub.rowwise = ran.rowwise.clone();
                if ran.ranges != sub.ranges {
                    // The tables it reads changed (one made again under its
                    // name): watched from the run on.
                    sub.watch = watch(cx.kv, &ran.ranges, sub.rowwise.as_ref())?;
                    sub.ranges = ran.ranges.clone();
                }
                let changed = if made || std::ptr::eq(ran.from.as_ptr(), Arc::as_ptr(&sub.rows)) {
                    ran.batch.clone()
                } else {
                    diff(&sub.rows, &ran.rows)
                };
                sub.rows = Arc::clone(&ran.rows);
                sub.seen = ran.at;
                if !changed.is_empty() {
                    let ts = ts_value(ran.at);
                    let rows = changed
                        .into_iter()
                        .map(|(row, d)| {
                            let mut out = vec![ts.clone(), Value::Int(d)];
                            out.extend(row);
                            out
                        })
                        .collect();
                    return Ok(Output::Rows {
                        columns: out_columns(&sub.columns),
                        rows,
                    });
                }
                continue;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(Output::Rows {
                    columns: out_columns(&sub.columns),
                    rows: Vec::new(),
                });
            }
            wait_for_commit(cx.requests, &sub.watch, sub.seen, deadline - now)?;
        }
    }

    /// `UNSUBSCRIBE name` (`Some`) or `UNSUBSCRIBE ALL`.
    pub(crate) fn unsubscribe(&mut self, name: Option<&str>) -> Result<Output> {
        match name {
            None => self.by_name.clear(),
            Some(n) => {
                if self.by_name.remove(n).is_none() {
                    return Err(Error::undefined_object(format!(
                        "subscription \"{n}\" does not exist"
                    )));
                }
            }
        }
        Ok(Output::Command("UNSUBSCRIBE".into()))
    }
}
