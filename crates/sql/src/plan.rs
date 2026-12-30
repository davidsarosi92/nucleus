// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Query plans: the tree the binder builds, the optimizer rewrites and the
//! executor runs.  Each node's output is a row of `width()` values.

use std::fmt::Write;
use std::ops::Bound;

use crate::ast::SetOp;
use crate::catalog::Table;
use crate::expr::{Expr, SubKind};
use crate::ext::{AggRef, TableFnRef, ViewRef};

/// A plan node.
// Scan carries its table definition inline; plans are few and short-lived,
// so boxing it would only complicate every constructor.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// A table's rows (all columns), through an access path, filtered.
    Scan {
        /// The table.
        table: Table,
        /// How rows are found.
        access: Access,
        /// Rows not satisfying this are skipped.
        filter: Option<Expr>,
        /// Estimated output rows (optimizer).
        estimate: Option<f64>,
    },
    /// Literal rows, evaluated against the enclosing row (if any).
    Values {
        /// The rows.
        rows: Vec<Vec<Expr>>,
        /// Columns per row.
        width: usize,
    },
    /// The rows of a table that its row-level security policies let
    /// through: a barrier no predicate of the statement is evaluated
    /// below ([`crate::policies`]).
    Secure {
        /// The table's scan (its key range may come from the statement).
        input: Box<Plan>,
        /// The policies' condition.
        policy: Expr,
    },
    /// Rows of `input` satisfying `predicate`.
    Filter {
        /// Input.
        input: Box<Plan>,
        /// The condition.
        predicate: Expr,
    },
    /// A new row computed from each input row.
    Project {
        /// Input.
        input: Box<Plan>,
        /// One expression per output column.
        exprs: Vec<Expr>,
    },
    /// A join; output = left columns then right columns.
    Join {
        /// Left (outer) input.
        left: Box<Plan>,
        /// Right (inner) input.
        right: Box<Plan>,
        /// Inner or left outer.
        kind: JoinType,
        /// The condition, over the combined row.
        on: Option<Expr>,
        /// How.
        algo: JoinAlgo,
    },
    /// Grouping; output = group values then aggregate values.
    Aggregate {
        /// Input.
        input: Box<Plan>,
        /// `GROUP BY` expressions.
        group: Vec<Expr>,
        /// Aggregates.
        aggs: Vec<Agg>,
    },
    /// Rows in order.
    Sort {
        /// Input.
        input: Box<Plan>,
        /// Keys, most significant first.
        keys: Vec<SortKey>,
    },
    /// `LIMIT` / `OFFSET` (expressions evaluated once).
    Limit {
        /// Input.
        input: Box<Plan>,
        /// At most this many rows.
        limit: Option<Expr>,
        /// After skipping this many.
        offset: Option<Expr>,
    },
    /// A table's rows, each with its key after its columns: the scan of a
    /// table whose rows a locking read holds where the columns do not give
    /// the key (no primary key, or a partitioned table's: §M30 A5).
    Keyed {
        /// The table.
        table: Table,
        /// How rows are found.
        access: Access,
        /// Rows not satisfying this are skipped.
        filter: Option<Expr>,
        /// Estimated output rows (optimizer).
        estimate: Option<f64>,
    },
    /// The rows of `input`, those of the tables a locking clause names
    /// claimed and made premises of the commit ([`crate::locking`]).
    /// Above the query's `Limit`: only the rows it returns are held — and
    /// passing rows over, it has the limit take more.
    Lock {
        /// Input.
        input: Box<Plan>,
        /// The tables, and where their rows' keys are.
        rows: Vec<LockRows>,
    },
    /// `ASOF [LEFT] JOIN` (§M17 TS3): output = the left's columns, then
    /// the right's — each left row with its right row nearest in time.
    AsOf {
        /// Left input: streamed.
        left: Box<Plan>,
        /// Right input: read once, grouped by key and sorted by time.
        right: Box<Plan>,
        /// The condition's parts (the right's over its own row).
        join: Box<crate::asof::AsOfJoin>,
    },
    /// A graph algorithm's call (§M17 GR1): output = each vertex's
    /// table, key and the algorithm's values.
    Graph {
        /// The vertex tables' rows, then the edge tables'.
        inputs: Vec<Plan>,
        /// The call.
        run: Box<crate::graph_algo::GraphRun>,
    },
    /// The buckets no row fell in, filled (§M17 TS2): output = the
    /// input's rows (sorted by group and bucket) with the missing buckets'
    /// among them, then one column per fill.
    GapFill {
        /// Input: a grouping's rows, sorted by its other keys and bucket.
        input: Box<Plan>,
        /// What it fills.
        fill: Box<crate::gapfill::GapFill>,
    },
    /// Duplicates removed (first occurrence kept).
    Distinct {
        /// Input.
        input: Box<Plan>,
    },
    /// Window functions: output = the input's columns, then one value per
    /// function, each over its row's window (rows in the order of the last
    /// window's sort).
    Window {
        /// Input.
        input: Box<Plan>,
        /// The functions.
        funcs: Vec<WindowFunc>,
    },
    /// A common table expression: its rows are computed once per
    /// execution and shared by every reference (all of which carry the same
    /// `id` and plan).
    Cte {
        /// Unique per CTE.
        id: usize,
        /// Name, for `EXPLAIN`.
        name: String,
        /// The CTE's query.
        plan: Box<Plan>,
    },
    /// A table as it was at a past snapshot (`FROM t AS OF …`, PLAN.md
    /// §M14.14): `plan` — the table's read as bound against its past
    /// definition — run in a read-only transaction at `at`, its rows
    /// materialized once (as a CTE's).
    Past {
        /// The snapshot.
        at: nucleus_kv::Timestamp,
        /// The table's read.
        plan: Box<Plan>,
    },
    /// A table of another database of this server (`db.schema.t`, PLAN.md
    /// §M30 A8): `plan` — its read as bound against that database's
    /// catalog — run there, its rows materialized (as a CTE's).
    Beside {
        /// The database.
        there: std::sync::Arc<crate::beside::There>,
        /// The table's read; the statement's conditions that can be asked
        /// there are in it.
        plan: Box<Plan>,
        /// How many rows, by that database's statistics.
        estimate: Option<f64>,
        /// Whether `plan` is optimized, conditions and all.
        ready: bool,
    },
    /// `WITH RECURSIVE`: `base`, then `step` run again and again over the
    /// rows the previous round produced (the work table `id`) until a round
    /// produces none.
    Recursive {
        /// The work table the step reads.
        id: usize,
        /// The non-recursive term.
        base: Box<Plan>,
        /// The recursive term.
        step: Box<Plan>,
        /// `UNION ALL` (else rows already produced are dropped).
        all: bool,
        /// `USING KEY (…)`: the rows kept by key (PLAN.md §M14.34 G3).
        key: Option<Box<RecursiveKey>>,
    },
    /// A function's rows: a table function (`generate_series`, `unnest`)
    /// or a scalar function (one row).
    Function {
        /// Which.
        func: TableFunc,
        /// Arguments (evaluated once per execution).
        args: Vec<Expr>,
        /// Output columns (with the ordinality column).
        width: usize,
        /// `WITH ORDINALITY`: a 1-based row number after the other columns.
        ordinality: bool,
    },
    /// A foreign table's rows, or a file's read by name (PLAN.md §M24):
    /// the conjuncts its connector bid for sent with the read, the rest
    /// checked here.
    Foreign {
        /// What is read.
        source: Box<crate::foreign::Source>,
        /// The conjuncts sent (each bid exact or inexact).
        pushed: Vec<crate::foreign::Conjunct>,
        /// The condition checked on the rows returned (the inexact
        /// conjuncts among it).
        filter: Option<Expr>,
        /// The most rows asked for (only when every condition was sent
        /// exact).
        limit: Option<u64>,
        /// The order the limit's rows are the first of (a top-n sent).
        order: Vec<crate::foreign::Order>,
        /// Estimated rows.
        estimate: Option<f64>,
    },
    /// A registered catalog view (`nc_catalog.tables`, …), its rows made
    /// when scanned.
    View {
        /// The view.
        view: ViewRef,
    },
    /// The rows of the previous round of a recursive CTE.
    WorkTable {
        /// Which.
        id: usize,
        /// Name, for `EXPLAIN`.
        name: String,
        /// Columns.
        width: usize,
    },
    /// A partitioned table's rows: its partitions' scans in turn
    /// ([`crate::partition`]).  A partition whose guard is false when the
    /// plan runs (or is made) is not read.
    Append {
        /// The partitions' plans, in bound order.
        inputs: Vec<Plan>,
        /// How the table is partitioned.
        spec: crate::partition::Spec,
        /// Each partition's bound and name.
        parts: Vec<(crate::partition::PartBound, String)>,
        /// Per partition, what must hold (over no row: constants,
        /// parameters, enclosing rows) for it to hold a matching row.
        guards: Vec<Option<Expr>>,
    },
    /// `UNION` / `EXCEPT` / `INTERSECT` `[ALL]`.
    SetOp {
        /// Which.
        op: SetOp,
        /// Left input.
        left: Box<Plan>,
        /// Right input.
        right: Box<Plan>,
        /// Keep duplicates (multiset semantics).
        all: bool,
    },
}

/// Functions that can stand in `FROM`.
#[derive(Clone, Debug, PartialEq)]
pub enum TableFunc {
    /// A registered table function.
    Call(TableFnRef),
    /// A scalar function: its value as one row (the only argument is the
    /// bound call).
    Scalar,
    /// Several of a select list (`SELECT unnest(a), unnest(b)`), each
    /// with how many of the arguments are its: a row of each at a time,
    /// those that ended NULL, until all have.
    Together(Vec<(TableFnRef, usize)>),
}

/// Join types the executor runs (`RIGHT` is planned as a swapped `LEFT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinType {
    /// Inner join.
    Inner,
    /// Left outer join.
    Left,
    /// Full outer join.
    Full,
    /// The left rows some right row matches, once each (an `EXISTS` or
    /// `IN` subquery, unnested): only the left's columns.
    Semi,
    /// The left rows no right row matches (`NOT EXISTS`): only the left's
    /// columns.
    Anti,
}

/// Join algorithms.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinAlgo {
    /// For each left row, every right row.
    NestedLoop,
    /// For each left row, the right input — a table scan by an index whose
    /// key reads the left row (as `Outer` at depth 1) — run for it: an
    /// index nested loop; `on` is checked too.
    Lookup,
    /// A hash table of the right input on `right_keys`, probed with
    /// `left_keys` (equi-join); `on` is checked too.
    Hash {
        /// Keys over the left row.
        left_keys: Vec<Expr>,
        /// Keys over the right row.
        right_keys: Vec<Expr>,
        /// A semi or anti join's table of the left input instead (the
        /// smaller), the right rows marking the left rows they match; the
        /// left rows then given in order, those marked or not.
        build_left: bool,
        /// The lookups chosen instead when the right side, made first,
        /// turns out small ([`Adaptive`]).
        adaptive: Option<Box<Adaptive>>,
    },
}

/// A hash join's other plan, chosen as it runs (an adaptive join: Oracle's
/// adaptive plans, SQL Server's adaptive joins): when its right side —
/// made first, as a hash join makes it — has at most `below` rows, each of
/// them looks the left side's table up by an index instead (an index
/// nested loop with the right rows outside), as the planner would have
/// had it estimated them right.  Inner joins only: the rows are the same,
/// in the right rows' order.
#[derive(Clone, Debug, PartialEq)]
pub struct Adaptive {
    /// The left side as a scan by an index of a right row's key values
    /// (the right row as `Outer` at depth 1).
    pub lookup: Plan,
    /// The join's condition over a right row followed by a left row.
    pub on: Option<Expr>,
    /// The most right rows the lookups are chosen for: where they cost
    /// what the hash join does.
    pub below: usize,
}

/// A recursive query's `USING KEY` (PLAN.md §M14.34 G3): its rows a
/// table by key — each round's rows (the candidates) applied to it, a
/// key's row replaced, not added to.  The next round reads the candidates
/// (`UNION ALL`) or the keys' rows that are new or changed (`UNION`); the
/// query's rows are the table's, a key's in the order it first came.
#[derive(Clone, Debug, PartialEq)]
pub struct RecursiveKey {
    /// The key's columns.
    pub columns: Vec<usize>,
    /// How each column combines a key's rows: its last value (and a key
    /// column's), the least or greatest of them, or their sum.
    pub combine: Vec<Combine>,
    /// The table's work table id (`recurring.name`), when the step reads
    /// it: the table as it was when the round began.
    pub recurring: Option<usize>,
}

/// How a column of a [`RecursiveKey`] table combines a key's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combine {
    /// The last row's value.
    Last,
    /// The least non-NULL value.
    Min,
    /// The greatest non-NULL value.
    Max,
    /// The sum of the non-NULL values (a `bigint`): a round's rows of a
    /// key added up, and added to the key's row in the table.
    Sum,
}

/// How a scan finds rows: an index (primary = `None`), equal values for a
/// prefix of its columns, and a range on the next column.  The scan's
/// filter is always kept, so an access path only has to *include* the
/// matching rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Access {
    /// Every row.
    Full,
    /// A key range of an index.
    Key {
        /// `None`: the primary index; `Some(i)`: `table.indexes[i]`.
        index: Option<usize>,
        /// Values of the leading index columns.
        prefix: Vec<Expr>,
        /// The values the part after the prefix takes, when not empty —
        /// `part IN (…)` of constants (gh #42): a range each, read in the
        /// key's order, a value twice read once; the bounds are then on
        /// the part after it.
        any: Vec<Expr>,
        /// `any` is one expression, an array, whose elements are the
        /// values — `part = ANY ($1)` (gh #59) — evaluated as the range
        /// is read; its `NULL`s match nothing.
        spread: bool,
        /// Lower bound on the next column.
        lower: Bound<Expr>,
        /// Upper bound on the next column.
        upper: Bound<Expr>,
        /// The scan filter's conjuncts this range applies exactly — a
        /// secondary index's, each a bound by a value free of the row on
        /// a key part whose encoding orders and equals as SQL does
        /// ([`Access::rest`]): its rows pass them, unchecked, and need
        /// not be read for them (an index-only count, PLAN.md §M14.33
        /// S17).
        exact: Vec<Expr>,
        /// A multi-valued part's condition its marked entries answer
        /// exactly (gh #22, [`crate::multikey::marked_exact`]): out of the
        /// filter ([`Access::rest`]), its columns not read for it; the
        /// rows of the range's other entries checked for it as they are
        /// read.  `bool`: only where the entry's value is an integer too.
        marked: Option<(Expr, bool)>,
        /// Read last key first (gh #44): an `ORDER BY` the key's order
        /// reversed under a small `LIMIT`, its sort dropped
        /// (`optimizer::sorted`).
        backward: bool,
    },
    /// The rows an index method finds: exactly, for a condition of the
    /// scan's filter it serves (`col @@ q` by a text index, PLAN.md
    /// §M14.21 T3), the condition out of the filter; first by an order,
    /// for a limit over the scan (`ORDER BY col <-> q LIMIT k` by HNSW,
    /// §M14.12 V4b; `score(col @@ q) DESC` by a text index, §M14.21 T5a);
    /// or both.  Where the index cannot tell them, every row is read (or
    /// those the rank's `within` has), the condition checked on each.
    Method {
        /// `table.indexes[index]`.
        index: usize,
        /// The condition served, if one.
        served: Option<Served>,
        /// The order the rows are wanted in, if the index ranks by it
        /// ([`crate::index_method::IndexMethod::ranks`]).
        rank: Option<MethodRank>,
    },
}

/// A condition of a scan's filter an index method finds the rows of
/// exactly: `function(column, args…)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Served {
    /// The condition's function
    /// ([`crate::index_method::IndexMethod::serves`]).
    pub function: String,
    /// Its arguments after the indexed column, each fixed for the scan.
    pub args: Vec<Expr>,
    /// The condition.
    pub cond: Expr,
    /// Whether the condition is checked above the scan too — a
    /// statement's over a row-level security barrier, never evaluated
    /// below it: where the index cannot tell the rows, every row is read
    /// without it.
    pub above: bool,
}

/// An order an [`Access::Method`] scan's index ranks its rows by, for the
/// first `count` of them that pass the scan's filter: `function` of the
/// indexed column and `args`, greatest first with `desc`.
#[derive(Clone, Debug, PartialEq)]
pub struct MethodRank {
    /// The function.
    pub function: String,
    /// Its arguments but the indexed column, each fixed for the scan.
    pub args: Vec<Expr>,
    /// Greatest first.
    pub desc: bool,
    /// The rows wanted: the limit and the offset above.
    pub count: Expr,
    /// Rows to rank among, where the filter has a cheaper way to them —
    /// a B-tree's key range ([`Access::Key`], PLAN.md §M14.12 V5) or
    /// another method's condition ([`Access::Method`], §M14.21 T5a):
    /// few are ranked exactly, and it is the scan where the index cannot
    /// tell the rows.
    pub within: Option<Box<Access>>,
    /// The share of the rows the conditions are estimated to pass (1
    /// without them).
    pub share: f64,
    /// Conditions of the plan above the scan its rows must pass too,
    /// each checked only on rows the ones before it passed: a row-level
    /// security policy, then the statement's filter above its barrier
    /// ([`Plan::Secure`]).
    pub checks: Vec<Expr>,
    /// For an index of more columns (a partitioned HNSW's `PARTITION
    /// BY`), the values the conditions hold them equal to.
    pub partition: Vec<Expr>,
    /// Where the index gives each row's value of the function
    /// ([`crate::index_method::IndexMethod::values`]): the function's
    /// call on the row, its value one more column past the table's —
    /// the index's, or this computed where the index cannot rank.
    pub value: Option<Expr>,
}

impl Access {
    /// Whether it reads its key range last key first (gh #44).
    pub fn is_backward(&self) -> bool {
        matches!(self, Access::Key { backward: true, .. })
    }

    /// The secondary index the path reads, if any.
    pub fn secondary(&self) -> Option<usize> {
        match self {
            Access::Full | Access::Key { index: None, .. } => None,
            Access::Key { index: Some(i), .. } | Access::Method { index: i, .. } => Some(*i),
        }
    }

    /// Whether `pred` is one of the conditions this key range applies
    /// as it reads — `part = e` of its prefix, its bounds on the next
    /// part — over `table`'s primary key or a secondary index of columns:
    /// a filter of such conditions alone lets through every row the range
    /// reads (the filter checks them again; a `LIMIT` then bounds the
    /// rows read, [`crate::vector`]'s choice of one thread).
    pub fn serves(&self, table: &Table, pred: &Expr) -> bool {
        use crate::ast::BinaryOp;
        let Access::Key {
            index,
            prefix,
            any,
            spread,
            lower,
            upper,
            ..
        } = self
        else {
            return false;
        };
        let cols: &[usize] = match index {
            None => &table.primary_key,
            Some(i) => {
                let ix = &table.indexes[*i];
                if ix.has_exprs() || ix.mapped() {
                    return false;
                }
                &ix.columns
            }
        };
        // The values the part after the prefix takes.
        if let Expr::InList(x, list, false) = pred
            && !any.is_empty()
        {
            return !spread
                && matches!(&**x, Expr::Column(c) if cols.get(prefix.len()) == Some(c))
                && **list == *any;
        }
        if let Expr::AnyAll {
            left,
            op: BinaryOp::Eq,
            right,
            all: false,
        } = pred
            && *spread
        {
            return matches!(&**left, Expr::Column(c) if cols.get(prefix.len()) == Some(c))
                && any.as_slice() == std::slice::from_ref(&**right);
        }
        let Expr::Binary(op, a, b) = pred else {
            return false;
        };
        // `col op e`, or `e op col` read the other way round.
        let (col, op, e) = match (&**a, &**b) {
            (Expr::Column(c), e) => (*c, *op, e),
            (e, Expr::Column(c)) => (
                *c,
                match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::LtEq => BinaryOp::GtEq,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::GtEq => BinaryOp::LtEq,
                    op => *op,
                },
                e,
            ),
            _ => return false,
        };
        if let Some(k) = cols.iter().position(|&c| c == col)
            && k < prefix.len()
        {
            return op == BinaryOp::Eq && prefix[k] == *e;
        }
        if cols.get(prefix.len() + usize::from(!any.is_empty())) != Some(&col) {
            return false;
        }
        let is = |b: &Bound<Expr>, incl: BinaryOp, excl: BinaryOp| match b {
            Bound::Included(x) => op == incl && x == e,
            Bound::Excluded(x) => op == excl && x == e,
            Bound::Unbounded => false,
        };
        is(lower, BinaryOp::GtEq, BinaryOp::Gt) || is(upper, BinaryOp::LtEq, BinaryOp::Lt)
    }

    /// The scan filter `filter` past the conjuncts this key range applies
    /// exactly (`exact`): what its rows are still checked for.
    pub fn rest(&self, filter: Option<&Expr>) -> Option<Expr> {
        let f = filter?;
        let Access::Key { exact, marked, .. } = self else {
            return Some(f.clone());
        };
        if exact.is_empty() && marked.is_none() {
            return Some(f.clone());
        }
        let mut cs = Vec::new();
        crate::binder::conjuncts(f.clone(), &mut cs);
        cs.retain(|c| !exact.contains(c) && marked.as_ref().is_none_or(|(m, _)| m != c));
        crate::binder::conjunction(cs)
    }

    /// The multi-valued condition its marked entries answer exactly, if
    /// one ([`Access::Key`]'s `marked`).
    pub fn marked(&self) -> Option<&(Expr, bool)> {
        match self {
            Access::Key { marked, .. } => marked.as_ref(),
            _ => None,
        }
    }

    /// Whether its rows carry the ranked function's value past the
    /// table's columns ([`MethodRank::value`]).
    pub fn valued(&self) -> bool {
        matches!(self, Access::Method { rank: Some(r), .. } if r.value.is_some())
    }

    /// Calls `f` on each of the path's expressions.
    pub fn for_each_expr<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        match self {
            Access::Full => {}
            Access::Key {
                prefix,
                any,
                lower,
                upper,
                ..
            } => {
                prefix.iter().chain(any).for_each(&mut *f);
                for b in [lower, upper] {
                    if let Bound::Included(e) | Bound::Excluded(e) = b {
                        f(e);
                    }
                }
            }
            Access::Method { served, rank, .. } => {
                if let Some(s) = served {
                    s.args.iter().for_each(&mut *f);
                    f(&s.cond);
                }
                if let Some(r) = rank {
                    r.args.iter().for_each(&mut *f);
                    f(&r.count);
                    if let Some(w) = &r.within {
                        w.for_each_expr(f);
                    }
                    r.checks.iter().for_each(&mut *f);
                    r.partition.iter().for_each(&mut *f);
                    r.value.iter().for_each(f);
                }
            }
        }
    }

    /// [`for_each_expr`](Access::for_each_expr), each expression to change.
    pub fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            Access::Full => {}
            Access::Key {
                prefix,
                any,
                lower,
                upper,
                ..
            } => {
                prefix.iter_mut().chain(any.iter_mut()).for_each(&mut *f);
                for b in [lower, upper] {
                    if let Bound::Included(e) | Bound::Excluded(e) = b {
                        f(e);
                    }
                }
            }
            Access::Method { served, rank, .. } => {
                if let Some(s) = served {
                    s.args.iter_mut().for_each(&mut *f);
                    f(&mut s.cond);
                }
                if let Some(r) = rank {
                    r.args.iter_mut().for_each(&mut *f);
                    f(&mut r.count);
                    if let Some(w) = &mut r.within {
                        w.for_each_expr_mut(f);
                    }
                    r.checks.iter_mut().for_each(&mut *f);
                    r.partition.iter_mut().for_each(&mut *f);
                    r.value.iter_mut().for_each(f);
                }
            }
        }
    }
}

/// A table's rows in a [`Plan::Lock`].
#[derive(Clone, Debug, PartialEq)]
pub struct LockRows {
    /// The table.
    pub table: Table,
    /// The columns of its primary key in the input's row — or, `whole`,
    /// the one that holds the row's stored key.
    pub key: Vec<Expr>,
    /// See `key`.
    pub whole: bool,
    /// How strongly they are held.
    pub strength: crate::claims::Strength,
    /// What is done about one another transaction holds.
    pub wait: crate::ast::LockWait,
}

/// Whether `plan` is a table's scan by a key range (under filters and
/// projections): an index nested loop's right side.
fn keyed(plan: &Plan) -> bool {
    match plan {
        Plan::Scan { access, .. } => matches!(access, Access::Key { .. }),
        Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::Secure { input, .. } => {
            keyed(input)
        }
        _ => false,
    }
}

/// A key range's index name and conditions, as `EXPLAIN` shows them.
fn key_conds(table: &Table, access: &Access) -> (String, String) {
    if let Access::Method {
        index,
        served: Some(s),
        ..
    } = access
    {
        let ix = &table.indexes[*index];
        return (
            ix.name.clone(),
            format!(
                "{} {} {}",
                table.columns[ix.columns[0]].name,
                symbol(&s.function),
                s.args.first().map_or(String::new(), show)
            ),
        );
    }
    let Access::Key {
        index,
        prefix,
        any,
        spread,
        lower,
        upper,
        ..
    } = access
    else {
        return (String::new(), String::new());
    };
    let (name, parts) = match index {
        None => (
            "primary key".to_string(),
            table
                .primary_key
                .iter()
                .map(|&c| table.columns[c].name.clone())
                .collect::<Vec<_>>(),
        ),
        Some(i) => {
            let ix = &table.indexes[*i];
            (
                ix.name.clone(),
                (0..ix.columns.len())
                    .map(|k| ix.part_sql(table, k))
                    .collect(),
            )
        }
    };
    let mut conds: Vec<String> = prefix
        .iter()
        .zip(&parts)
        .map(|(e, p)| format!("{p} = {}", show(e)))
        .collect();
    let mut next = prefix.len();
    if !any.is_empty() {
        if let Some(col) = parts.get(next) {
            let values: Vec<String> = any.iter().map(show).collect();
            if *spread {
                conds.push(format!("{col} = ANY ({})", values.join(", ")));
            } else {
                conds.push(format!("{col} IN ({})", values.join(", ")));
            }
        }
        next += 1;
    }
    if let Some(col) = parts.get(next) {
        match lower {
            Bound::Included(e) => conds.push(format!("{col} >= {}", show(e))),
            Bound::Excluded(e) => conds.push(format!("{col} > {}", show(e))),
            Bound::Unbounded => {}
        }
        match upper {
            Bound::Included(e) => conds.push(format!("{col} <= {}", show(e))),
            Bound::Excluded(e) => conds.push(format!("{col} < {}", show(e))),
            Bound::Unbounded => {}
        }
    }
    (name, conds.join(" AND "))
}

/// A served condition's function as written: an operator's symbol (its
/// function is named `@>(json,json)`), a function's name.
fn symbol(function: &str) -> &str {
    match function.find('(') {
        Some(at) if at > 0 && !function.starts_with(|c: char| c.is_alphanumeric() || c == '_') => {
            &function[..at]
        }
        _ => function,
    }
}

/// An aggregate call.
#[derive(Clone, Debug, PartialEq)]
pub struct Agg {
    /// The aggregate.
    pub func: AggRef,
    /// Its arguments (none for `count(*)`).
    pub args: Vec<Expr>,
    /// `DISTINCT`.
    pub distinct: bool,
    /// `ORDER BY` inside the call: the order values are aggregated in.
    pub order: Vec<SortKey>,
}

/// A window function call ([`Plan::Window`]).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFunc {
    /// Which.
    pub func: WinFunc,
    /// Its arguments, over the input row.
    pub args: Vec<Expr>,
    /// `PARTITION BY`.
    pub partition: Vec<Expr>,
    /// `ORDER BY`.
    pub order: Vec<SortKey>,
    /// The frame (the default filled in).
    pub frame: WinFrame,
    /// `IGNORE NULLS`: the value functions skip rows whose value is `NULL`.
    pub ignore_nulls: bool,
}

/// A window function.
#[derive(Clone, Debug, PartialEq)]
pub enum WinFunc {
    /// An aggregate over the frame.
    Agg(AggRef),
    /// `row_number()`.
    RowNumber,
    /// `rank()`.
    Rank,
    /// `dense_rank()`.
    DenseRank,
    /// `percent_rank()`.
    PercentRank,
    /// `cume_dist()`.
    CumeDist,
    /// `ntile(n)`.
    Ntile,
    /// `lag(x [, offset [, default]])`.
    Lag,
    /// `lead(x [, offset [, default]])`.
    Lead,
    /// `first_value(x)`.
    FirstValue,
    /// `last_value(x)`.
    LastValue,
    /// `nth_value(x, n)`.
    NthValue,
}

impl WinFunc {
    /// Its name.
    pub fn name(&self) -> &str {
        match self {
            WinFunc::Agg(a) => a.name(),
            WinFunc::RowNumber => "row_number",
            WinFunc::Rank => "rank",
            WinFunc::DenseRank => "dense_rank",
            WinFunc::PercentRank => "percent_rank",
            WinFunc::CumeDist => "cume_dist",
            WinFunc::Ntile => "ntile",
            WinFunc::Lag => "lag",
            WinFunc::Lead => "lead",
            WinFunc::FirstValue => "first_value",
            WinFunc::LastValue => "last_value",
            WinFunc::NthValue => "nth_value",
        }
    }
}

/// A window frame.
#[derive(Clone, Debug, PartialEq)]
pub struct WinFrame {
    /// Rows, a range of the ordering value, or peer groups.
    pub units: crate::ast::FrameUnits,
    /// The first row's bound.
    pub start: WinBound,
    /// The last row's bound.
    pub end: WinBound,
    /// Rows of the frame left out.
    pub exclude: crate::ast::FrameExclude,
}

/// A frame bound; an offset is evaluated once.
#[derive(Clone, Debug, PartialEq)]
pub enum WinBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `offset PRECEDING`.
    Preceding(Expr),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `offset FOLLOWING`.
    Following(Expr),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

impl WinBound {
    fn exprs(&self) -> Option<&Expr> {
        match self {
            WinBound::Preceding(e) | WinBound::Following(e) => Some(e),
            _ => None,
        }
    }

    fn exprs_mut(&mut self) -> Option<&mut Expr> {
        match self {
            WinBound::Preceding(e) | WinBound::Following(e) => Some(e),
            _ => None,
        }
    }

    fn show(&self) -> String {
        match self {
            WinBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
            WinBound::Preceding(e) => format!("{} PRECEDING", show(e)),
            WinBound::CurrentRow => "CURRENT ROW".into(),
            WinBound::Following(e) => format!("{} FOLLOWING", show(e)),
            WinBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
        }
    }
}

impl WindowFunc {
    /// Every expression it evaluates.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.args
            .iter()
            .chain(&self.partition)
            .chain(self.order.iter().map(|k| &k.expr))
            .chain(self.frame.start.exprs())
            .chain(self.frame.end.exprs())
    }

    /// The same, to change.
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.args
            .iter_mut()
            .chain(&mut self.partition)
            .chain(self.order.iter_mut().map(|k| &mut k.expr))
            .chain(self.frame.start.exprs_mut())
            .chain(self.frame.end.exprs_mut())
    }

    /// As `EXPLAIN` shows it.
    pub fn show(&self) -> String {
        let mut w = Vec::new();
        if !self.partition.is_empty() {
            w.push(format!(
                "PARTITION BY {}",
                self.partition
                    .iter()
                    .map(show)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.order.is_empty() {
            w.push(format!(
                "ORDER BY {}",
                self.order
                    .iter()
                    .map(|k| format!("{}{}", show(&k.expr), if k.desc { " DESC" } else { "" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let units = match self.frame.units {
            crate::ast::FrameUnits::Rows => "ROWS",
            crate::ast::FrameUnits::Range => "RANGE",
            crate::ast::FrameUnits::Groups => "GROUPS",
        };
        w.push(format!(
            "{units} BETWEEN {} AND {}",
            self.frame.start.show(),
            self.frame.end.show()
        ));
        match self.frame.exclude {
            crate::ast::FrameExclude::NoOthers => {}
            crate::ast::FrameExclude::CurrentRow => w.push("EXCLUDE CURRENT ROW".into()),
            crate::ast::FrameExclude::Group => w.push("EXCLUDE GROUP".into()),
            crate::ast::FrameExclude::Ties => w.push("EXCLUDE TIES".into()),
        }
        format!(
            "{}({}){} OVER ({})",
            self.func.name(),
            self.args.iter().map(show).collect::<Vec<_>>().join(", "),
            if self.ignore_nulls {
                " IGNORE NULLS"
            } else {
                ""
            },
            w.join(" ")
        )
    }
}

/// A sort key.
#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    /// The value sorted on.
    pub expr: Expr,
    /// Descending.
    pub desc: bool,
    /// `NULL`s before other values.
    pub nulls_first: bool,
}

impl Plan {
    /// Columns per output row.
    pub fn width(&self) -> usize {
        match self {
            Plan::Scan { table, access, .. } => table.columns.len() + access.valued() as usize,
            Plan::Values { width, .. } => *width,
            Plan::Project { exprs, .. } => exprs.len(),
            Plan::Join {
                left, right, kind, ..
            } => match kind {
                JoinType::Semi | JoinType::Anti => left.width(),
                _ => left.width() + right.width(),
            },
            Plan::Aggregate { group, aggs, .. } => group.len() + aggs.len(),
            Plan::Window { input, funcs } => input.width() + funcs.len(),
            Plan::GapFill { input, fill } => input.width() + fill.fills.len(),
            Plan::AsOf { left, right, .. } => left.width() + right.width(),
            Plan::Graph { run, .. } => run.width(),
            Plan::Filter { input, .. }
            | Plan::Secure { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Lock { input, .. }
            | Plan::Distinct { input } => input.width(),
            Plan::Keyed { table, .. } => table.columns.len() + 1,
            Plan::SetOp { left, .. } => left.width(),
            Plan::Append { inputs, .. } => inputs.first().map_or(0, Plan::width),
            Plan::Cte { plan, .. } | Plan::Past { plan, .. } | Plan::Beside { plan, .. } => {
                plan.width()
            }
            Plan::Recursive { base, .. } => base.width(),
            Plan::WorkTable { width, .. } | Plan::Function { width, .. } => *width,
            Plan::View { view } => view.columns().len(),
            Plan::Foreign { source, .. } => source.output().len(),
        }
    }

    /// Whether this passes rows over (`SKIP LOCKED`), and so has the
    /// `LIMIT` below take more rows than it says: no scan may count on it.
    pub(crate) fn takes_more(&self) -> bool {
        matches!(self, Plan::Lock { rows, .. }
            if rows.iter().any(|r| r.wait == crate::ast::LockWait::Skip))
    }

    /// The plan as indented text, one node per line (`EXPLAIN`).
    pub fn explain(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.explain_into(0, None, &mut out);
        out
    }

    /// The same, `note`'s text after each node's (`EXPLAIN ANALYZE`: the
    /// estimates and what the node did; a scan's own estimate is left
    /// out).
    pub fn explain_annotated(&self, note: &dyn Fn(&Plan) -> String) -> Vec<String> {
        let mut out = Vec::new();
        self.explain_into(0, Some(note), &mut out);
        out
    }

    fn explain_into(
        &self,
        depth: usize,
        note: Option<&dyn Fn(&Plan) -> String>,
        out: &mut Vec<String>,
    ) {
        let pad = "  ".repeat(depth);
        let line = match self {
            Plan::Scan {
                table,
                access,
                filter,
                estimate,
            } => {
                let mut s = match access {
                    Access::Full => format!("Seq Scan on {}", table.name),
                    Access::Key { backward, .. } => {
                        let (name, conds) = key_conds(table, access);
                        let scan = if *backward {
                            "Index Scan Backward"
                        } else {
                            "Index Scan"
                        };
                        if conds.is_empty() {
                            format!("{scan} using {name} on {}", table.name)
                        } else {
                            format!("{scan} using {name} on {} ({conds})", table.name)
                        }
                    }
                    Access::Method {
                        index,
                        served,
                        rank,
                    } => {
                        let ix = &table.indexes[*index];
                        let col = &table.columns[ix.columns[0]].name;
                        let mut what = Vec::new();
                        if let Some(s) = served {
                            what.push(format!(
                                "{col} {} {}",
                                symbol(&s.function),
                                s.args.first().map_or(String::new(), show)
                            ));
                        }
                        if let Some(r) = rank {
                            let mut among = String::new();
                            if !r.partition.is_empty() {
                                let p: Vec<String> = ix.columns[1..]
                                    .iter()
                                    .zip(&r.partition)
                                    .map(|(&c, v)| {
                                        format!("{} = {}", table.columns[c].name, show(v))
                                    })
                                    .collect();
                                let _ = write!(among, " in {}", p.join(", "));
                            }
                            if let Some(w) = r.within.as_deref() {
                                let (name, conds) = key_conds(table, w);
                                let _ = write!(among, " among {name}: {conds}");
                            }
                            what.push(match (served, r.args.as_slice(), r.desc) {
                                (None, [q], false) => format!(
                                    "{} nearest {col} to {}{among}",
                                    show(&r.count),
                                    show(q)
                                ),
                                _ => format!(
                                    "first {} by {}({col}){}{}{among}",
                                    show(&r.count),
                                    r.function,
                                    if r.desc { " DESC" } else { "" },
                                    if r.value.is_some() {
                                        " with values"
                                    } else {
                                        ""
                                    }
                                ),
                            });
                        }
                        // A ranking of the rows a condition finds follows it.
                        let what = match what.as_slice() {
                            [one] => format!("({one})"),
                            [cond, rank] => format!("({cond}) {rank}"),
                            _ => String::new(),
                        };
                        format!(
                            "Index Scan using {} on {} {what}",
                            crate::schemas::plain(&ix.name),
                            table.name
                        )
                    }
                };
                // (Less the conditions its key range applies exactly.)
                if let Some(f) = access.rest(filter.as_ref()) {
                    let _ = write!(s, " filter: {}", show(&f));
                }
                // (Checked only on the rows of unmarked entries, gh #22.)
                if let Some((m, _)) = access.marked() {
                    let _ = write!(s, " unless marked: {}", show(m));
                }
                if let Some(e) = estimate
                    && note.is_none()
                {
                    let _ = write!(s, " (rows={e:.0})");
                }
                s
            }
            Plan::Keyed {
                table,
                access,
                filter,
                estimate,
            } => {
                // (As its scan is shown.)
                let scan = Plan::Scan {
                    table: table.clone(),
                    access: access.clone(),
                    filter: filter.clone(),
                    estimate: *estimate,
                };
                let mut lines = Vec::new();
                scan.explain_into(
                    0,
                    note.map(|_| &(|_: &Plan| String::new()) as _),
                    &mut lines,
                );
                format!("{} with keys", lines.first().map_or("", |l| l.trim_end()))
            }
            Plan::Lock { rows, .. } => format!(
                "Lock Rows: {}",
                rows.iter()
                    .map(|r| {
                        let wait = match r.wait {
                            crate::ast::LockWait::Block => "",
                            crate::ast::LockWait::Skip => " SKIP LOCKED",
                            crate::ast::LockWait::Nowait => " NOWAIT",
                        };
                        format!("{} {}{wait}", r.table.name, r.strength.sql())
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Values { rows, .. } => format!("Values ({} rows)", rows.len()),
            Plan::Filter { predicate, .. } => format!("Filter: {}", show(predicate)),
            Plan::Secure { policy, .. } => format!("Row Security: {}", show(policy)),
            Plan::Project { exprs, .. } => {
                format!(
                    "Project: {}",
                    exprs.iter().map(show).collect::<Vec<_>>().join(", ")
                )
            }
            Plan::Join {
                kind,
                on,
                algo,
                right,
                ..
            } => {
                let k = match kind {
                    JoinType::Inner => "",
                    JoinType::Left => "Left ",
                    JoinType::Full => "Full ",
                    JoinType::Semi => "Semi ",
                    JoinType::Anti => "Anti ",
                };
                let a = match algo {
                    JoinAlgo::NestedLoop => "Nested Loop".to_string(),
                    // A lateral item's: its plan run for each left row.
                    JoinAlgo::Lookup if !keyed(right) => "Nested Loop (per row)".to_string(),
                    JoinAlgo::Lookup => "Index Nested Loop".to_string(),
                    JoinAlgo::Hash {
                        left_keys,
                        right_keys,
                        build_left,
                        adaptive,
                    } => format!(
                        "Hash Join{} ({}){}",
                        if *build_left { " (left hashed)" } else { "" },
                        left_keys
                            .iter()
                            .zip(right_keys)
                            .map(|(l, r)| format!("{} = {}", show(l), show(r)))
                            .collect::<Vec<_>>()
                            .join(", "),
                        match adaptive {
                            Some(a) => format!(" or lookups up to {} rows", a.below),
                            None => String::new(),
                        }
                    ),
                };
                match on {
                    Some(on) => format!("{k}{a} on {}", show(on)),
                    None => format!("{k}{a}"),
                }
            }
            Plan::Aggregate { group, aggs, .. } => {
                let mut parts: Vec<String> = aggs
                    .iter()
                    .map(|a| {
                        if a.func.ordered_set()
                            && let [
                                x,
                                direct @ ..,
                                Expr::Literal(crate::types::Value::Bool(desc)),
                            ] = &a.args[..]
                        {
                            return format!(
                                "{}({}) WITHIN GROUP (ORDER BY {}{})",
                                a.func.name(),
                                direct.iter().map(show).collect::<Vec<_>>().join(", "),
                                show(x),
                                if *desc { " DESC" } else { "" }
                            );
                        }
                        // A FILTER's call: its condition first.
                        let (name, args, filter) =
                            match a.func.name().strip_suffix(crate::agg_filter::SUFFIX) {
                                Some(inner) => (
                                    inner,
                                    &a.args[1..],
                                    format!(" FILTER (WHERE {})", show(&a.args[0])),
                                ),
                                None => (a.func.name(), &a.args[..], String::new()),
                            };
                        let arg = if args.is_empty() {
                            "*".to_string()
                        } else {
                            args.iter().map(show).collect::<Vec<_>>().join(", ")
                        };
                        format!(
                            "{name}({}{arg}){filter}",
                            if a.distinct { "DISTINCT " } else { "" }
                        )
                    })
                    .collect();
                if !group.is_empty() {
                    parts.push(format!(
                        "group by {}",
                        group.iter().map(show).collect::<Vec<_>>().join(", ")
                    ));
                }
                format!("Aggregate: {}", parts.join(", "))
            }
            Plan::Sort { keys, .. } => format!(
                "Sort: {}",
                keys.iter()
                    .map(|k| format!("{}{}", show(&k.expr), if k.desc { " DESC" } else { "" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Limit { limit, offset, .. } => format!(
                "Limit: {}{}",
                limit.as_ref().map_or("ALL".into(), show),
                offset
                    .as_ref()
                    .map_or(String::new(), |o| format!(" offset {}", show(o)))
            ),
            Plan::Distinct { .. } => "Distinct".into(),
            Plan::GapFill { fill, .. } => fill.show(),
            Plan::AsOf { join, .. } => join.show(),
            Plan::Graph { run, .. } => run.show(),
            Plan::Window { funcs, .. } => format!(
                "Window: {}",
                funcs
                    .iter()
                    .map(WindowFunc::show)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Cte { name, .. } => format!("CTE {name}"),
            Plan::Past { at, .. } => format!("As Of commit {at}"),
            Plan::Beside { there, .. } => format!("Database {}", there.name),
            Plan::Recursive { all, key, .. } => {
                let mut s = format!("Recursive Union{}", if *all { " All" } else { "" });
                if let Some(k) = key {
                    let mut items: Vec<String> =
                        k.columns.iter().map(|c| format!("#{c}")).collect();
                    for (c, how) in k.combine.iter().enumerate() {
                        match how {
                            Combine::Min => items.push(format!("min(#{c})")),
                            Combine::Max => items.push(format!("max(#{c})")),
                            Combine::Sum => items.push(format!("sum(#{c})")),
                            Combine::Last => {}
                        }
                    }
                    s.push_str(&format!(" Using Key ({})", items.join(", ")));
                }
                s
            }
            Plan::WorkTable { name, .. } => format!("WorkTable Scan on {name}"),
            Plan::Function { func, args, .. } => match func {
                TableFunc::Call(f) => format!(
                    "Function Scan on {}({})",
                    f.name(),
                    args.iter().map(show).collect::<Vec<_>>().join(", ")
                ),
                TableFunc::Scalar => format!("Result: {}", show(&args[0])),
                TableFunc::Together(funcs) => {
                    let mut args = args.iter().map(show);
                    let calls: Vec<String> = funcs
                        .iter()
                        .map(|(f, n)| {
                            let a: Vec<String> = args.by_ref().take(*n).collect();
                            format!("{}({})", f.name(), a.join(", "))
                        })
                        .collect();
                    format!("Function Scan on {}", calls.join(", "))
                }
            },
            Plan::View { view } => format!("Catalog Scan on {}.{}", view.schema(), view.name()),
            Plan::Foreign {
                source,
                pushed,
                filter,
                limit,
                order,
                estimate,
            } => {
                let mut s = format!("Foreign Scan on {} using {}", source.name, source.wrapper);
                if let Some(j) = &source.join {
                    let names = source.names();
                    let keys: Vec<String> = j
                        .keys
                        .iter()
                        .map(|&(l, r)| format!("{} = {}", names[l], names[r]))
                        .chain(j.right_conjuncts.iter().map(|c| c.show(&names)))
                        .collect();
                    s.push_str(&format!(
                        " Join Sent: {} {} ON {}",
                        match j.kind {
                            crate::foreign::JoinKind::Inner => "JOIN",
                            crate::foreign::JoinKind::Left => "LEFT JOIN",
                        },
                        j.right_name,
                        keys.join(" AND ")
                    ));
                }
                if !pushed.is_empty() {
                    let names = source.names();
                    s.push_str(&format!(
                        " Sent: {}",
                        pushed
                            .iter()
                            .map(|c| c.show(&names))
                            .collect::<Vec<_>>()
                            .join(" AND ")
                    ));
                }
                if !order.is_empty() {
                    let names = source.names();
                    s.push_str(&format!(
                        " Order Sent: {}",
                        order
                            .iter()
                            .map(|o| o.show(&names))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if let Some((a, _)) = &source.aggregate {
                    s.push_str(&format!(" Aggregate Sent: {}", a.show(&source.names())));
                }
                if let Some(l) = limit {
                    s.push_str(&format!(" Limit Sent: {l}"));
                }
                if let Some(f) = filter {
                    s.push_str(&format!(" Filter: {}", show(f)));
                }
                if let Some(e) = estimate
                    && note.is_none()
                {
                    s.push_str(&format!(" (rows={e:.0})"));
                }
                s
            }
            Plan::Append { parts, guards, .. } => {
                let guarded: Vec<String> = parts
                    .iter()
                    .zip(guards)
                    .filter_map(|((_, n), g)| g.as_ref().map(|g| format!("{n} if {}", show(g))))
                    .collect();
                if guarded.is_empty() {
                    "Append".into()
                } else {
                    format!("Append (pruned when run: {})", guarded.join("; "))
                }
            }
            Plan::SetOp { op, all, .. } => {
                let name = match op {
                    SetOp::Union => "Union",
                    SetOp::Except => "Except",
                    SetOp::Intersect => "Intersect",
                };
                if *all {
                    format!("{name} All")
                } else {
                    name.into()
                }
            }
        };
        let line = match note {
            Some(n) => format!("{line}{}", n(self)),
            None => line,
        };
        out.push(format!("{pad}{line}"));
        for child in self.children() {
            child.explain_into(depth + 1, note, out);
        }
        // Subqueries in this node's expressions, after its inputs.
        let mut subs = Vec::new();
        self.for_each_expr(&mut |e| {
            e.walk(&mut |x| {
                if let Expr::Subquery(s) = x {
                    subs.push(&**s);
                }
            })
        });
        for s in subs {
            let kind = match s.kind {
                SubKind::Scalar => "Subquery",
                SubKind::Exists => "Exists",
                SubKind::In(..) => "In",
                SubKind::Array => "Array",
            };
            out.push(format!(
                "{pad}  {kind}{}:",
                if s.correlated { " (correlated)" } else { "" }
            ));
            s.plan.explain_into(depth + 2, note, out);
        }
    }

    /// The inputs of this node.
    pub fn children(&self) -> Vec<&Plan> {
        match self {
            Plan::Scan { .. }
            | Plan::Keyed { .. }
            | Plan::Values { .. }
            | Plan::WorkTable { .. }
            | Plan::Function { .. }
            | Plan::Foreign { .. }
            | Plan::View { .. } => vec![],
            Plan::Join { left, right, .. }
            | Plan::SetOp { left, right, .. }
            | Plan::AsOf { left, right, .. } => vec![left, right],
            Plan::Append { inputs, .. } | Plan::Graph { inputs, .. } => inputs.iter().collect(),
            Plan::Recursive { base, step, .. } => vec![base, step],
            Plan::Cte { plan, .. } | Plan::Past { plan, .. } | Plan::Beside { plan, .. } => {
                vec![plan]
            }
            Plan::Filter { input, .. }
            | Plan::Secure { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Lock { input, .. }
            | Plan::Distinct { input }
            | Plan::GapFill { input, .. }
            | Plan::Window { input, .. } => vec![input],
        }
    }

    /// The inputs of this node, each with the levels of rows its `Outer`
    /// references count from here: 1 for an index nested loop's right
    /// side, which reads the left row as the nearest one (its depth 1),
    /// else 0.
    pub fn child_levels(&self) -> Vec<(&Plan, usize)> {
        match self {
            Plan::Join {
                left,
                right,
                algo: JoinAlgo::Lookup,
                ..
            } => vec![(left, 0), (right, 1)],
            p => p.children().into_iter().map(|c| (c, 0)).collect(),
        }
    }

    /// [`child_levels`](Plan::child_levels), to change.
    pub fn child_levels_mut(&mut self) -> Vec<(&mut Plan, usize)> {
        match self {
            Plan::Join {
                left,
                right,
                algo: JoinAlgo::Lookup,
                ..
            } => vec![(left, 0), (right, 1)],
            p => p.children_mut().into_iter().map(|c| (c, 0)).collect(),
        }
    }

    /// The inputs of this node, to change.
    pub fn children_mut(&mut self) -> Vec<&mut Plan> {
        match self {
            Plan::Scan { .. }
            | Plan::Keyed { .. }
            | Plan::Values { .. }
            | Plan::WorkTable { .. }
            | Plan::Function { .. }
            | Plan::Foreign { .. }
            | Plan::View { .. } => vec![],
            Plan::Join { left, right, .. }
            | Plan::SetOp { left, right, .. }
            | Plan::AsOf { left, right, .. } => vec![left, right],
            Plan::Append { inputs, .. } | Plan::Graph { inputs, .. } => inputs.iter_mut().collect(),
            Plan::Recursive { base, step, .. } => vec![base, step],
            Plan::Cte { plan, .. } | Plan::Past { plan, .. } | Plan::Beside { plan, .. } => {
                vec![plan]
            }
            Plan::Filter { input, .. }
            | Plan::Secure { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Lock { input, .. }
            | Plan::Distinct { input }
            | Plan::GapFill { input, .. }
            | Plan::Window { input, .. } => vec![input],
        }
    }

    /// [`for_each_expr`](Plan::for_each_expr), each expression to change.
    pub fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            Plan::Scan { access, filter, .. } | Plan::Keyed { access, filter, .. } => {
                access.for_each_expr_mut(f);
                if let Some(e) = filter {
                    f(e);
                }
            }
            Plan::Values { rows, .. } => rows.iter_mut().flatten().for_each(f),
            Plan::Function { args, .. } => args.iter_mut().for_each(f),
            Plan::Foreign { filter, .. } => {
                if let Some(e) = filter {
                    f(e);
                }
            }
            Plan::Filter { predicate, .. } => f(predicate),
            Plan::Secure { policy, .. } => f(policy),
            Plan::Project { exprs, .. } => exprs.iter_mut().for_each(f),
            Plan::Join { on, algo, .. } => {
                if let Some(e) = on {
                    f(e);
                }
                if let JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    ..
                } = algo
                {
                    left_keys.iter_mut().chain(right_keys).for_each(f);
                }
            }
            Plan::Aggregate { group, aggs, .. } => {
                group.iter_mut().for_each(&mut *f);
                for a in aggs {
                    a.args.iter_mut().for_each(&mut *f);
                    a.order.iter_mut().for_each(|k| f(&mut k.expr));
                }
            }
            Plan::Sort { keys, .. } => keys.iter_mut().for_each(|k| f(&mut k.expr)),
            Plan::Window { funcs, .. } => {
                funcs.iter_mut().flat_map(WindowFunc::exprs_mut).for_each(f)
            }
            Plan::GapFill { fill, .. } => fill.exprs_mut().for_each(f),
            Plan::AsOf { join, .. } => join.exprs_mut().for_each(f),
            Plan::Graph { run, .. } => run.options.iter_mut().map(|(_, e)| e).for_each(f),
            Plan::Limit { limit, offset, .. } => {
                limit.iter_mut().chain(offset).for_each(f);
            }
            Plan::Lock { rows, .. } => rows.iter_mut().flat_map(|r| &mut r.key).for_each(f),
            Plan::Append { guards, .. } => guards.iter_mut().flatten().for_each(f),
            Plan::Distinct { .. }
            | Plan::SetOp { .. }
            | Plan::Cte { .. }
            | Plan::Past { .. }
            | Plan::Beside { .. }
            | Plan::Recursive { .. }
            | Plan::WorkTable { .. }
            | Plan::View { .. } => {}
        }
    }

    /// Rewrites the references of this plan — `nesting` subqueries below
    /// some level — to that level's row (`Outer` at depth `nesting`): each
    /// becomes `f` of its column, an expression of that level's row lifted
    /// to here.
    pub fn remap_level(&mut self, nesting: usize, f: &dyn Fn(usize) -> Expr) {
        self.for_each_expr_mut(&mut |e| {
            e.walk_mut(&mut |x| match x {
                Expr::Outer { depth, index } if *depth == nesting => {
                    *x = f(*index).lifted(nesting);
                }
                Expr::Subquery(s) => s.plan.remap_level(nesting + 1, f),
                _ => {}
            })
        });
        for (c, below) in self.child_levels_mut() {
            c.remap_level(nesting + below, f);
        }
    }

    /// Adds `by` to the depth of the references of this plan — `nesting`
    /// subqueries below some level — to that level or above.
    pub fn deepen(&mut self, nesting: usize, by: usize) {
        self.for_each_expr_mut(&mut |e| {
            e.walk_mut(&mut |x| match x {
                Expr::Outer { depth, .. } if *depth >= nesting => *depth += by,
                Expr::Subquery(s) => s.plan.deepen(nesting + 1, by),
                _ => {}
            })
        });
        for (c, below) in self.child_levels_mut() {
            c.deepen(nesting + below, by);
        }
    }

    /// Calls `f` on every expression of this node (not its inputs).
    pub fn for_each_expr<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        match self {
            Plan::Scan { access, filter, .. } | Plan::Keyed { access, filter, .. } => {
                access.for_each_expr(f);
                if let Some(e) = filter {
                    f(e);
                }
            }
            Plan::Values { rows, .. } => rows.iter().flatten().for_each(f),
            Plan::Function { args, .. } => args.iter().for_each(f),
            Plan::Foreign { filter, .. } => {
                if let Some(e) = filter {
                    f(e);
                }
            }
            Plan::Filter { predicate, .. } => f(predicate),
            Plan::Secure { policy, .. } => f(policy),
            Plan::Project { exprs, .. } => exprs.iter().for_each(f),
            Plan::Join { on, algo, .. } => {
                if let Some(e) = on {
                    f(e);
                }
                if let JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    ..
                } = algo
                {
                    left_keys.iter().chain(right_keys).for_each(f);
                }
            }
            Plan::Aggregate { group, aggs, .. } => {
                group.iter().for_each(&mut *f);
                aggs.iter()
                    .flat_map(|a| a.args.iter().chain(a.order.iter().map(|k| &k.expr)))
                    .for_each(f);
            }
            Plan::Sort { keys, .. } => keys.iter().for_each(|k| f(&k.expr)),
            Plan::Window { funcs, .. } => funcs.iter().flat_map(WindowFunc::exprs).for_each(f),
            Plan::GapFill { fill, .. } => fill.exprs().for_each(f),
            Plan::AsOf { join, .. } => join.exprs().for_each(f),
            Plan::Graph { run, .. } => run.options.iter().map(|(_, e)| e).for_each(f),
            Plan::Limit { limit, offset, .. } => {
                limit.iter().chain(offset).for_each(f);
            }
            Plan::Lock { rows, .. } => rows.iter().flat_map(|r| &r.key).for_each(f),
            Plan::Append { guards, .. } => guards.iter().flatten().for_each(f),
            Plan::Distinct { .. }
            | Plan::SetOp { .. }
            | Plan::Cte { .. }
            | Plan::Past { .. }
            | Plan::Beside { .. }
            | Plan::Recursive { .. }
            | Plan::WorkTable { .. }
            | Plan::View { .. } => {}
        }
    }

    /// The deepest `Outer` reference in this plan, relative to it: 0 if the
    /// plan only reads its own rows.
    pub fn outer_depth(&self) -> usize {
        let mut max = 0;
        self.outer_depth_at(0, &mut max);
        max
    }

    fn outer_depth_at(&self, nesting: usize, max: &mut usize) {
        self.for_each_expr(&mut |e| {
            e.walk(&mut |x| match x {
                Expr::Outer { depth, .. } if *depth > nesting => *max = (*max).max(depth - nesting),
                Expr::Subquery(s) => s.plan.outer_depth_at(nesting + 1, max),
                _ => {}
            })
        });
        for (c, below) in self.child_levels() {
            c.outer_depth_at(nesting + below, max);
        }
    }
}

/// An expression as text, for `EXPLAIN` (columns as `#n`).
pub fn show(e: &Expr) -> String {
    show_with(e, &|i| format!("#{i}"))
}

/// The same, column `i` as `col(i)` writes it.
pub fn show_with(e: &Expr, col: &dyn Fn(usize) -> String) -> String {
    use crate::types::Value;
    match e {
        Expr::Literal(Value::Text(s)) => format!("'{}'", s.replace('\'', "''")),
        Expr::Literal(v) => v.render(),
        Expr::Column(i) => col(*i),
        Expr::Outer { depth, index } => format!("outer{depth}.#{index}"),
        Expr::Param(i) => format!("${}", i + 1),
        Expr::Unary(op, e) => format!(
            "{}{}",
            match op {
                crate::ast::UnaryOp::Neg => "-",
                crate::ast::UnaryOp::Plus => "+",
                crate::ast::UnaryOp::BitNot => "~",
                crate::ast::UnaryOp::Not => "NOT ",
            },
            show_with(e, col)
        ),
        Expr::Binary(op, l, r) => format!(
            "({} {} {})",
            show_with(l, col),
            op.symbol(),
            show_with(r, col)
        ),
        Expr::IsNull(e, n) => format!(
            "{} IS {}NULL",
            show_with(e, col),
            if *n { "NOT " } else { "" }
        ),
        Expr::InList(e, l, n) => format!(
            "{} {}IN ({})",
            show_with(e, col),
            if *n { "NOT " } else { "" },
            l.iter()
                .map(|x| show_with(x, col))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => format!(
            "{} {}{} {}",
            show_with(expr, col),
            if *negated { "NOT " } else { "" },
            if *case_insensitive { "ILIKE" } else { "LIKE" },
            show_with(pattern, col)
        ),
        Expr::Case { .. } => "CASE …".into(),
        Expr::Cast(e, t) => format!("{}::{t}", show_with(e, col)),
        Expr::Call(f, args) => format!(
            "{}({})",
            f.name(),
            args.iter()
                .map(|x| show_with(x, col))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Subquery(s) => match &s.kind {
            SubKind::Scalar => "(subquery)".into(),
            SubKind::Exists => "EXISTS (subquery)".into(),
            SubKind::In(e, n) => {
                format!(
                    "{} {}IN (subquery)",
                    show_with(e, col),
                    if *n { "NOT " } else { "" }
                )
            }
            SubKind::Array => "ARRAY(subquery)".into(),
        },
        Expr::Array(items) => format!(
            "ARRAY[{}]",
            items
                .iter()
                .map(|x| show_with(x, col))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Subscript(a, i) => format!("{}[{}]", show_with(a, col), show_with(i, col)),
        Expr::Slice(a, lo, hi) => {
            let b = |x: &Option<Box<Expr>>| x.as_ref().map_or(String::new(), |x| show_with(x, col));
            format!("{}[{}:{}]", show_with(a, col), b(lo), b(hi))
        }
        Expr::WithElement(a, i, v) => format!(
            "{} with [{}] = {}",
            show_with(a, col),
            show_with(i, col),
            show_with(v, col)
        ),
        Expr::AnyAll {
            left,
            op,
            right,
            all,
        } => format!(
            "{} {} {}({})",
            show_with(left, col),
            op.symbol(),
            if *all { "ALL " } else { "ANY " },
            show_with(right, col)
        ),
    }
}
