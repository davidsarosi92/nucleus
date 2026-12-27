// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The binder: syntax tree → plan, with names resolved, types inferred and
//! aggregates lifted out.

use nucleus_kv::KvTxn;

mod sets;
mod stored;
pub(crate) mod view_write;

use crate::ast::{self, BinaryOp, JoinKind, SelectItem, SetExpr, TableRef, UnaryOp};
use crate::builtin;
use crate::catalog::{self, Table};
use crate::claims::Strength;
use crate::error::{Error, Result};
use crate::expr::{Expr, Func, SubKind, SubPlan};
use crate::ext::{Arg, ArgInfo, FnRef, Registry, Returns};
use crate::plan::{
    Access, Agg, JoinAlgo, JoinType, Plan, SortKey, TableFunc, WinBound, WinFrame, WinFunc,
    WindowFunc,
};
use crate::types::{DataType, Value};

/// A column visible to expressions.
#[derive(Clone, Debug)]
pub struct ScopeCol {
    /// The table or alias it comes from.
    pub table: Option<String>,
    /// Its name.
    pub name: String,
    /// Its type, if known (`NULL` literals have none).
    pub ty: Option<DataType>,
    /// Left out of `*` (the second copy of a `USING` column).
    pub hidden: bool,
    /// The table column it is (table, column), for privilege checks.
    pub origin: Option<(String, String)>,
    /// Why it may not be read, where `origin` cannot say (a table of the
    /// past): found when the table was, told when the column is read.
    pub denied: Option<Box<Error>>,
    /// Known never to be `NULL`: a `NOT NULL` column read where no outer
    /// join pads it, a plain reference to one, a non-`NULL` literal,
    /// `count`, an ordinality (`DESCRIBE`; PLAN.md §M14.16 M6).  `false`
    /// when unknown.
    pub not_null: bool,
}

impl ScopeCol {
    /// Hidden from its table's `t.*` too: not one of its columns (a
    /// function's name beside its column's), or none a view's query knew.
    fn unseen(&self) -> bool {
        self.hidden
            && (self.name.starts_with('\u{1}')
                || self.origin.is_none() && self.table.as_ref() == Some(&self.name))
    }

    /// Whether `t.column` (or `schema.t.column`) names it, by its table.
    pub fn of_table(&self, t: &str) -> bool {
        crate::schemas::column_of(
            t,
            self.table.as_deref(),
            self.origin.as_ref().map(|(o, _)| o.as_str()),
        )
    }
}

/// The columns of a plan's output, by position.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// The columns.
    pub cols: Vec<ScopeCol>,
    /// Which `*` is, in its order, where a join merged columns (`USING`,
    /// `NATURAL`: those first, as PostgreSQL has them); empty: all of
    /// them as they are.  (Hidden ones may be in it.)
    pub star: Vec<usize>,
}

impl Scope {
    /// A scope of these columns.
    pub fn of(cols: Vec<ScopeCol>) -> Scope {
        Scope {
            cols,
            star: Vec::new(),
        }
    }

    /// The columns of `*`, hidden ones too.
    fn starred(&self) -> Vec<usize> {
        match self.star.is_empty() {
            true => (0..self.cols.len()).collect(),
            false => self.star.clone(),
        }
    }

    fn find(&self, table: Option<&str>, name: &str) -> Result<Option<usize>> {
        // The table written comes first, whatever is read beside it.
        if table == Some(ast::ASSIGNED) {
            return Ok(self.cols.iter().position(|c| c.name == name));
        }
        let mut found = None;
        for (i, c) in self.cols.iter().enumerate() {
            if c.name == name && table.is_none_or(|t| c.of_table(t)) {
                if found.is_some() {
                    if table.is_none() && c.hidden {
                        continue; // USING columns: the visible copy wins
                    }
                    return Err(self.ambiguous(table, name));
                }
                found = Some(i);
            }
        }
        Ok(found)
    }

    /// Why `table.name` (or `name`) says too little.
    fn ambiguous(&self, table: Option<&str>, name: &str) -> Error {
        let Some(t) = table else {
            return Error::ambiguous_column(format!("column reference \"{name}\" is ambiguous"));
        };
        // Tables of one name in two schemas: the ways to tell them apart.
        let mut ways: Vec<String> = Vec::new();
        let named = |c: &&ScopeCol| c.name == name && c.of_table(t);
        // One of another database: a name of this one's is the end of its.
        let full = |c: &ScopeCol| {
            let t = c.table.as_deref()?;
            t.contains(crate::schemas::SEPARATOR)
                .then(|| crate::schemas::shown(t))
        };
        let whole: Vec<String> = self.cols.iter().filter(named).filter_map(full).collect();
        if let [a, b, ..] = &whole[..]
            && whole.iter().any(|t| t.split('.').count() > 2)
        {
            return Error::ambiguous_alias(format!(
                "table reference \"{}\" is ambiguous",
                crate::schemas::shown(t)
            ))
            .with_hint(format!(
                "It may be {a} or {b}: give them aliases (FROM {a} AS a, {b} AS b), or write the \
                 columns with their database."
            ));
        }
        for c in self.cols.iter().filter(named) {
            if let Some((o, _)) = &c.origin {
                let (schema, table) = crate::schemas::split(o);
                let way = format!("{schema}.{table}.{name}");
                if !ways.contains(&way) {
                    ways.push(way);
                }
            }
        }
        if ways.len() < 2 {
            return Error::ambiguous_column(format!("column reference \"{name}\" is ambiguous"));
        }
        Error::ambiguous_alias(format!("table reference \"{t}\" is ambiguous")).with_hint(format!(
            "Write {}, or give the tables aliases.",
            ways.join(" or ")
        ))
    }

    pub(crate) fn has_table(&self, t: &str) -> bool {
        self.cols.iter().any(|c| c.of_table(t))
    }
}

/// A bound query: its plan and its output columns.
#[derive(Clone, Debug)]
pub struct Bound {
    /// The plan.
    pub plan: Plan,
    /// The output columns.
    pub scope: Scope,
}

/// Aggregation state while binding a grouped `SELECT`.
/// A select's window function calls, bound as they are met: each a
/// column after the window's input, numbered from [`WINDOW_MARK`] until
/// that input's width is known.
struct Windowing {
    /// The `WINDOW` clause.
    defs: Vec<(String, ast::WindowSpec)>,
    funcs: Vec<WindowFunc>,
}

/// Where a window function's column is numbered from while binding.
const WINDOW_MARK: usize = usize::MAX / 4;

/// The window-only functions, by name.
fn window_only(name: &str) -> Option<WinFunc> {
    Some(match name {
        "row_number" => WinFunc::RowNumber,
        "rank" => WinFunc::Rank,
        "dense_rank" => WinFunc::DenseRank,
        "percent_rank" => WinFunc::PercentRank,
        "cume_dist" => WinFunc::CumeDist,
        "ntile" => WinFunc::Ntile,
        "lag" => WinFunc::Lag,
        "lead" => WinFunc::Lead,
        "first_value" => WinFunc::FirstValue,
        "last_value" => WinFunc::LastValue,
        "nth_value" => WinFunc::NthValue,
        _ => return None,
    })
}

struct Grouping {
    from: Scope,
    group: Vec<Expr>,
    group_types: Vec<Option<DataType>>,
    aggs: Vec<Agg>,
    agg_types: Vec<Option<DataType>>,
    /// Grouping sets: each its keys' positions in `group`, whose last key
    /// is then the sets' mask ([`crate::grouping_sets`]).
    sets: Option<Vec<Vec<usize>>>,
}

/// The binder.
pub struct Binder<'a> {
    txn: &'a dyn KvTxn,
    registry: &'a Registry,
    /// Enclosing queries' scopes, innermost last.
    outer: Vec<Scope>,
    /// The `FROM` items before one being bound that is not lateral:
    /// not visible to it, named in the hint of a reference to them.
    unseen: Vec<Scope>,
    /// Inferred parameter types, by `$n - 1`.
    pub params: Vec<Option<DataType>>,
    /// The CTEs in scope, innermost last.
    ctes: Vec<CteDef>,
    /// The target column types of `INSERT … VALUES`, for the `VALUES`.
    values_targets: Option<Vec<DataType>>,
    /// The privilege checks of a user's statement (`None`: internal
    /// binding — constraints, defaults, mappings — which checks nothing).
    checker: Option<crate::privileges::Checker>,
    /// The table column the last column read is ([`ScopeCol::origin`]):
    /// an operator on it may take an operand from its index
    /// ([`crate::index_method::IndexMethod::operand`]).
    last_origin: std::cell::RefCell<Option<(String, String)>>,
    /// The table column the left operand of the last operator bound is,
    /// if a column: a function of the operator's call may be bound by its
    /// index ([`crate::index_method::IndexMethod::function`]).
    operator_origin: std::cell::RefCell<Option<(String, String)>>,
    /// The arguments of the query a `FROM` function is bound as
    /// (`recall`, [`crate::memory::recall_query`]), innermost last: its
    /// `$n` are they, bound where the call is.
    expansions: Vec<Vec<ast::Expr>>,
    /// The real-time views being bound as their rows and their changed
    /// buckets' (§M17 TS5): a reference to one inside is to its rows.
    realtime: Vec<u32>,
    /// The locking clauses of the query whose `FROM` is being bound, and
    /// what they hold so far.
    locks: Option<Locks>,
    /// A locking clause of the query around, for the `FROM` subquery
    /// bound next: as if written in it.
    lock_within: Option<ast::Locking>,
    /// What that subquery holds, its rows' keys hidden columns of its
    /// output — unless it holds them itself (it has a `LIMIT`).
    lock_out: Vec<Locked>,
    /// Hidden key columns named so far.
    lock_names: usize,
    /// The view whose query is being bound.
    viewing: Option<Viewing>,
    /// How high the views being expanded are ([`crate::views::MAX_HEIGHT`]).
    within: usize,
    /// How many times the statement read a view so far.
    expanded: std::rc::Rc<std::cell::Cell<usize>>,
    /// The types of the set-returning calls of the selects being bound,
    /// innermost last ([`sets`]).
    set_types: Vec<Vec<Option<DataType>>>,
    /// Beneath a view: who calls the functions its query names.
    callers: Option<std::rc::Rc<crate::privileges::Checker>>,
}

/// A view's query being bound: what it reads, by the names it was
/// written with ([`crate::views`]).
struct Viewing {
    bases: std::cell::RefCell<Vec<crate::views::Base>>,
    /// The view is being made: what it reads is noted, not looked up.
    recording: bool,
}

/// The locking clauses of a query, while its `FROM` is bound.
struct Locks {
    clauses: Vec<ast::Locking>,
    /// The names of their `OF`s found.
    found: Vec<String>,
    held: Vec<Locked>,
    /// How many items were held, subqueries too.
    items: usize,
}

impl Locks {
    /// How the item `name` is held: the strongest clause, and the wait
    /// that prevails (PostgreSQL's rule).
    fn on(&mut self, name: &str) -> Option<(Strength, ast::LockWait)> {
        let mut how = None;
        for c in &self.clauses {
            if c.of.iter().any(|n| n == name) {
                self.found.push(name.to_string());
            } else if !c.of.is_empty() {
                continue;
            }
            how = Some(match how {
                None => (c.strength, c.wait),
                Some((s, w)) => (c.strength.max(s), c.wait.max(w)),
            });
        }
        how
    }

    /// The clause that names `name`.
    fn naming(&self, name: &str) -> Option<&ast::Locking> {
        self.clauses.iter().find(|c| c.of.iter().any(|n| n == name))
    }
}

/// A table whose rows a locking clause holds.
struct Locked {
    table: Table,
    strength: Strength,
    wait: ast::LockWait,
    key: LockedKey,
}

/// Where a held row's key is in the scope.
enum LockedKey {
    /// The primary key's columns of the item of this name.
    Of(String),
    /// Hidden columns of these names, the primary key's.
    Columns(Vec<String>),
    /// The hidden column of this name: the stored key whole.
    Whole(String),
}

impl LockedKey {
    /// The key's columns in `scope`.
    fn at(&self, table: &Table, scope: &Scope) -> Result<Vec<Expr>> {
        let find = |f: &dyn Fn(&ScopeCol) -> bool| {
            scope
                .cols
                .iter()
                .position(f)
                .map(Expr::Column)
                .ok_or_else(|| Error::internal("a held row's key is not in its query's scope"))
        };
        match self {
            LockedKey::Of(item) => table
                .primary_key
                .iter()
                .map(|&k| {
                    let from = (table.name.clone(), table.columns[k].name.clone());
                    find(&|c| c.of_table(item) && c.origin.as_ref() == Some(&from))
                })
                .collect(),
            LockedKey::Columns(names) => names.iter().map(|n| find(&|c| c.name == *n)).collect(),
            LockedKey::Whole(name) => Ok(vec![find(&|c| c.name == *name)?]),
        }
    }
}

/// A CTE visible to the query being bound.
#[derive(Clone)]
struct CteDef {
    name: String,
    /// Its columns.
    scope: Scope,
    /// A reference reads this plan, or (inside its own recursive term) the
    /// work table.
    plan: Option<Plan>,
    /// The work table id while its recursive term is being bound.
    work: usize,
    /// `outer.len()` where it was defined: a recursive reference must be
    /// at that level, not in a subquery.
    level: usize,
    /// Whether the recursive term referred to the work table.
    used: bool,
    /// `USING KEY`: the keyed table's work table id (`recurring.name`)
    /// while the recursive term is being bound, else 0.
    recurring: usize,
    /// Whether the recursive term referred to `recurring.name`.
    recurring_used: bool,
    /// A data-modifying CTE without `RETURNING`: no rows to read.
    unreturning: bool,
}

/// A CTE of a statement's own `WITH` (a [`ast::Statement::WithStatement`]),
/// given to the binder of each part bound after it: the data-modifying
/// CTEs' statements and the statement after them.
#[derive(Clone, Debug)]
pub enum GivenCte {
    /// A query, bound where it is given.
    Query {
        /// The CTE.
        cte: ast::Cte,
        /// Under `WITH RECURSIVE`.
        recursive: bool,
    },
    /// A data-modifying CTE's `RETURNING` rows (none when only described).
    Rows {
        /// Its name.
        name: String,
        /// Its column aliases.
        aliases: Vec<String>,
        /// `RETURNING`'s columns.
        columns: Vec<(String, Option<DataType>)>,
        /// The rows.
        rows: Vec<crate::types::Row>,
    },
    /// A data-modifying CTE without `RETURNING`: a reference is an error.
    Unreturning(String),
}

/// CTE and work table ids, unique in the process.
static NEXT_CTE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

fn next_cte_id() -> usize {
    NEXT_CTE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// `USING KEY (…)` of the recursive query `name` with columns `scope`.
fn using_key(
    name: &str,
    items: &[ast::CteKey],
    scope: &Scope,
) -> Result<crate::plan::RecursiveKey> {
    use crate::plan::Combine;
    let width = scope.cols.len();
    let mut columns = Vec::new();
    let mut combine = vec![Combine::Last; width];
    let mut named = vec![false; width];
    for item in items {
        let Some(i) = scope.cols.iter().position(|c| c.name == item.column) else {
            return Err(Error::undefined_column(format!(
                "column \"{}\" of USING KEY is not a column of \"{name}\"",
                item.column
            )));
        };
        if std::mem::replace(&mut named[i], true) {
            return Err(Error::duplicate_column(format!(
                "column \"{}\" appears more than once in USING KEY",
                item.column
            )));
        }
        let ty = scope.cols[i].ty;
        match item.agg.as_deref() {
            None => {
                require(ty, &[Need::Equality, Need::Hashing], "USING KEY")?;
                columns.push(i);
            }
            Some(f) => {
                combine[i] = match f {
                    "min" => Combine::Min,
                    "max" => Combine::Max,
                    "sum" => Combine::Sum,
                    _ => {
                        return Err(Error::feature(format!(
                            "USING KEY combines a column by min, max or sum, not {f}"
                        )));
                    }
                };
                if combine[i] == Combine::Sum {
                    if ty.is_some_and(|t| t != DataType::BigInt) {
                        return Err(Error::type_mismatch(format!(
                            "USING KEY sums a bigint column: \"{}\" is {}",
                            item.column,
                            ty.map(|t| t.name()).unwrap_or_default()
                        )));
                    }
                } else {
                    require(ty, &[Need::Ordering], f)?;
                }
            }
        }
    }
    if columns.is_empty() {
        return Err(Error::syntax("USING KEY needs a key column"));
    }
    Ok(crate::plan::RecursiveKey {
        columns,
        combine,
        recurring: None,
    })
}

/// Whether `plan` reads a work table of a recursive CTE it is not itself.
pub(crate) fn reads_work_table(plan: &Plan) -> bool {
    fn open(plan: &Plan, closed: &mut Vec<usize>) -> bool {
        match plan {
            Plan::WorkTable { id, .. } => !closed.contains(id),
            Plan::Recursive {
                id,
                base,
                step,
                key,
                ..
            } => {
                let mark = closed.len();
                closed.push(*id);
                closed.extend(key.as_ref().and_then(|k| k.recurring));
                let r = open(base, closed) || open(step, closed);
                closed.truncate(mark);
                r
            }
            p => p.children().into_iter().any(|c| open(c, closed)),
        }
    }
    open(plan, &mut Vec::new())
}

type Typed = (Expr, Option<DataType>);

/// Whether `e` calls an aggregate of `r` (not looking into subqueries; a
/// window call's own function is not one, its arguments may hold one).
/// `x`, bound over the rows a grouping takes, over its groups: each
/// column it reads — its correlated subqueries' too — the group key that
/// is that column.
fn regrouped(g: &Grouping, x: &Expr) -> Result<Expr> {
    let missing = std::cell::Cell::new(None);
    let y = x.map_columns(&|c| group_key(g, c, &missing));
    match missing.get() {
        None => Ok(y),
        Some(c) => Err(not_grouped(g, c)),
    }
}

/// A correlated subquery's plan, bound over the rows a grouping takes,
/// reading its groups instead ([`regrouped`]).
fn regrouped_plan(g: &Grouping, plan: &Plan) -> Result<Plan> {
    let missing = std::cell::Cell::new(None);
    let mut plan = plan.clone();
    plan.remap_level(1, &|c| group_key(g, c, &missing));
    match missing.get() {
        None => Ok(plan),
        Some(c) => Err(not_grouped(g, c)),
    }
}

fn group_key(g: &Grouping, c: usize, missing: &std::cell::Cell<Option<usize>>) -> Expr {
    if c >= sets::SET_MARK {
        return Expr::Column(c);
    }
    match g.group.iter().position(|k| *k == Expr::Column(c)) {
        Some(gi) => Expr::Column(gi),
        None => {
            missing.set(Some(c));
            Expr::Column(c)
        }
    }
}

fn not_grouped(g: &Grouping, c: usize) -> Error {
    Error::grouping(format!(
        "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
        g.from.cols[c].name
    ))
}

fn contains_agg(r: &Registry, e: &ast::Expr) -> bool {
    any_node(
        e,
        &|n| matches!(n, ast::Expr::Function { name, .. } if r.aggregate(name).is_some() || is_grouping(r, name)),
    )
}

/// Whether a call of `name` is SQL's `GROUPING(…)` (a grouping's, as an
/// aggregate is) — unless a function of that name was registered.
fn is_grouping(r: &Registry, name: &str) -> bool {
    name == "grouping" && r.function(name).is_none()
}

/// Whether `e` holds a window function call (not looking into
/// subqueries).
fn contains_window(e: &ast::Expr) -> bool {
    any_node(e, &|n| matches!(n, ast::Expr::Window { .. }))
}

/// Whether `f` holds for `e` or a node below it (not looking into
/// subqueries; below a window call: its function's arguments and its
/// window's expressions).
fn any_node(e: &ast::Expr, f: &dyn Fn(&ast::Expr) -> bool) -> bool {
    use ast::Expr as A;
    if f(e) {
        return true;
    }
    let any = |e: &ast::Expr| any_node(e, f);
    match e {
        A::Function { args, order_by, .. } => {
            args.iter().any(any) || order_by.iter().any(|o| any(&o.expr))
        }
        A::Window { func, over, .. } => {
            let args = match &**func {
                A::Function { args, .. } => args.iter().any(any),
                other => any(other),
            };
            args || match over {
                ast::Over::Named(_) => false,
                ast::Over::Spec(w) => {
                    w.partition.iter().any(any)
                        || w.order.iter().any(|o| any(&o.expr))
                        || w.frame.as_ref().is_some_and(|fr| {
                            [&fr.start, &fr.end].into_iter().any(|b| match b {
                                ast::FrameBound::Preceding(x) | ast::FrameBound::Following(x) => {
                                    any(x)
                                }
                                _ => false,
                            })
                        })
                }
            }
        }
        A::Unary { expr, .. }
        | A::IsNull { expr, .. }
        | A::Cast { expr, .. }
        | A::Collate { expr, .. } => any(expr),
        A::Binary { left, right, .. } | A::Operator { left, right, .. } => any(left) || any(right),
        A::Between {
            expr, low, high, ..
        } => any(expr) || any(low) || any(high),
        A::InList { expr, list, .. } => any(expr) || list.iter().any(any),
        A::InSubquery { expr, .. } => any(expr),
        A::Like { expr, pattern, .. } => any(expr) || any(pattern),
        A::Case {
            operand,
            whens,
            otherwise,
        } => {
            operand.as_deref().is_some_and(any)
                || whens.iter().any(|(w, t)| any(w) || any(t))
                || otherwise.as_deref().is_some_and(any)
        }
        A::Array(items) | A::Row(items) => items.iter().any(any),
        A::Subscript { expr, index } => any(expr) || any(index),
        A::Slice { expr, lower, upper } => {
            any(expr) || lower.as_deref().is_some_and(any) || upper.as_deref().is_some_and(any)
        }
        A::WithElement { expr, index, value } => any(expr) || any(index) || any(value),
        A::Field { expr, .. } => any(expr),
        A::WithField { expr, value, .. } => any(expr) || any(value),
        A::AnyAll { left, right, .. } => any(left) || any(right),
        A::Literal(_)
        | A::Column { .. }
        | A::Variable { .. }
        | A::Param(_)
        | A::Default
        | A::Exists { .. }
        | A::Subquery(_)
        | A::ArraySubquery(_) => false,
    }
}

/// The element type of a type that has elements by position: an array's,
/// or a registered type's with [`crate::ext::Elements`] (a vector's
/// `real`); an error for any other.
fn elements_of(t: DataType) -> Result<Option<DataType>> {
    if let Some(e) = t.element() {
        return Ok(Some(e));
    }
    if let DataType::Ext(r) = t
        && let Some(e) = r.imp().elements()
    {
        return Ok(Some(e.element_type()));
    }
    Err(Error::type_mismatch(format!(
        "cannot subscript type {t} because it is not an array"
    )))
}

/// `e`, the name of a column that a variable has too read as the
/// column's: where output columns are named.
fn as_column(e: &ast::Expr) -> &ast::Expr {
    match e {
        ast::Expr::Variable { column, .. } => column,
        _ => e,
    }
}

/// The name of a scalar subquery's column, its value's as PostgreSQL's.
fn first_name(body: &ast::SetExpr) -> String {
    match body {
        ast::SetExpr::Select(s) => match s.items.first() {
            Some(ast::SelectItem::Expr { alias: Some(a), .. }) => a.clone(),
            Some(ast::SelectItem::Expr { expr, .. }) => default_name(expr),
            _ => "?column?".into(),
        },
        ast::SetExpr::Values(_) => "column1".into(),
        ast::SetExpr::SetOp { left, .. } => first_name(left),
    }
}

/// The output name of a select-list expression without an alias.
pub(crate) fn default_name(e: &ast::Expr) -> String {
    match e {
        ast::Expr::Column { name, .. } => name.clone(),
        ast::Expr::Variable { column, .. } => default_name(column),
        ast::Expr::Function { name, .. } if !name.starts_with("__") => {
            crate::schemas::plain(name).to_string()
        }
        ast::Expr::Cast { expr, .. } => default_name(expr),
        ast::Expr::Field { field, .. } => field.clone(),
        ast::Expr::Row(_) => "row".into(),
        ast::Expr::Case { .. } => "case".into(),
        ast::Expr::Exists { .. } => "exists".into(),
        ast::Expr::Array(_) | ast::Expr::ArraySubquery(_) => "array".into(),
        ast::Expr::Subquery(q) => first_name(&q.body),
        ast::Expr::Subscript { expr, .. } | ast::Expr::Slice { expr, .. } => default_name(expr),
        _ => "?column?".into(),
    }
}

/// `x AND y AND …` split into conjuncts.
pub fn conjuncts(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Binary(BinaryOp::And, l, r) => {
            conjuncts(*l, out);
            conjuncts(*r, out);
        }
        e => out.push(e),
    }
}

/// Conjuncts joined back with `AND`.
pub fn conjunction(mut es: Vec<Expr>) -> Option<Expr> {
    let first = if es.is_empty() {
        return None;
    } else {
        es.remove(0)
    };
    Some(es.into_iter().fold(first, |a, b| {
        Expr::Binary(BinaryOp::And, Box::new(a), Box::new(b))
    }))
}

impl<'a> Binder<'a> {
    /// A binder reading the catalog through `txn`.
    pub fn new(txn: &'a dyn KvTxn, registry: &'a Registry) -> Self {
        Self {
            txn,
            registry,
            outer: Vec::new(),
            unseen: Vec::new(),
            params: crate::routines::frame().map_or_else(Vec::new, |f| f.types()),
            ctes: Vec::new(),
            locks: None,
            lock_within: None,
            lock_out: Vec::new(),
            lock_names: 0,
            values_targets: None,
            checker: None,
            last_origin: Default::default(),
            operator_origin: Default::default(),
            expansions: Vec::new(),
            realtime: Vec::new(),
            viewing: None,
            within: 0,
            expanded: Default::default(),
            callers: None,
            set_types: Vec::new(),
        }
    }

    /// Binds a view's query as it is made: its output, and what it reads.
    pub fn view_made(mut self, q: &ast::Query) -> Result<(Bound, Vec<crate::views::Base>)> {
        self.viewing = Some(Viewing {
            bases: Default::default(),
            recording: true,
        });
        let b = self.query(q)?;
        if !self.params.is_empty() {
            return Err(Error::undefined_parameter("there is no parameter $1")
                .with_hint("A view's query takes no parameters."));
        }
        let bases = self.viewing.take().map(|v| v.bases.into_inner());
        Ok((b, bases.unwrap_or_default()))
    }

    /// The relation a view's text names `written`: the name it has now
    /// (`None`: no relation of the user's was meant).
    fn meant(&self, written: &str) -> Option<String> {
        match &self.viewing {
            Some(v) if !v.recording => v
                .bases
                .borrow()
                .iter()
                .find(|b| b.written == written)
                .map(|b| b.now.clone()),
            _ => Some(written.to_string()),
        }
    }

    /// The columns of a relation a view's query reads, as the view knows
    /// them: noted while it is made (`all`: every one as used); later by
    /// the names written, those it never saw out of its sight.
    fn viewed(&self, written: &str, now: &str, scope: &mut Scope, all: bool) {
        let Some(v) = &self.viewing else { return };
        let mut bases = v.bases.borrow_mut();
        if v.recording {
            match bases.iter_mut().find(|b| b.written == written) {
                Some(b) if all => b.cols.iter_mut().for_each(|c| c.used = true),
                Some(_) => {}
                None => bases.push(crate::views::Base {
                    written: written.to_string(),
                    now: now.to_string(),
                    cols: scope
                        .cols
                        .iter()
                        .map(|c| crate::views::BaseColumn {
                            written: c.name.clone(),
                            now: c.name.clone(),
                            used: all,
                        })
                        .collect(),
                }),
            }
            return;
        }
        let Some(b) = bases.iter().find(|b| b.written == written) else {
            return;
        };
        for c in &mut scope.cols {
            match b.cols.iter().find(|x| x.now == c.name) {
                Some(x) => c.name = x.written.clone(),
                None => {
                    c.name = "\u{1}unseen".into();
                    c.hidden = true;
                }
            }
        }
    }

    /// A view read: its query bound in its place, beneath as the one it
    /// reads as ([`crate::views::reader`]).
    fn view_ref(
        &mut self,
        view: &crate::views::View,
        written: &str,
        qual: &str,
        columns: &[String],
    ) -> Result<Bound> {
        use crate::privileges::{Checker, Kind, SELECT, UPDATE, denied};
        // (Views that each read another twice are many soon.)
        crate::budget::check_deadline()?;
        crate::budget::check_cancelled()?;
        self.expanded.set(self.expanded.get() + 1);
        if self.expanded.get() > crate::views::MAX_EXPANDED {
            return Err(Error::statement_too_complex(format!(
                "the statement reads views more than {} times, those its views read counted",
                crate::views::MAX_EXPANDED
            )));
        }
        let (query, height) = crate::parser::parse_view(&view.query)?;
        let height = self.within + height + crate::parser::QUERY_WEIGHT;
        if height > crate::views::MAX_HEIGHT {
            return Err(Error::statement_too_complex(format!(
                "view \"{}\" is read through too many views, or its query nests too deeply",
                view.name
            )));
        }
        let lock = self.locks.as_mut().and_then(|l| {
            let on = l.on(qual);
            l.items += usize::from(on.is_some());
            on
        });
        if let Some(c) = &self.checker {
            for (asked, privilege) in [(true, SELECT), (lock.is_some(), UPDATE)] {
                if asked && !c.has_any_column(self.txn, &view.name, privilege)? {
                    return Err(denied(Kind::Table, &view.name, privilege, None));
                }
            }
        }
        let mut inner = Binder::new(self.txn, self.registry);
        inner.viewing = Some(Viewing {
            bases: std::cell::RefCell::new(view.bases.clone()),
            recording: false,
        });
        inner.within = height;
        inner.expanded = self.expanded.clone();
        inner.lock_names = self.lock_names;
        inner.lock_within = lock.map(|(strength, wait)| ast::Locking {
            strength,
            of: Vec::new(),
            wait,
        });
        let mut b = if self.checker.is_some() {
            inner.callers = Some(match &self.callers {
                Some(c) => c.clone(),
                None => std::rc::Rc::new(Checker::new()),
            });
            match crate::views::reader(self.txn, view)? {
                Some(owner) => crate::access::with_who(&owner, || {
                    inner.checker = Some(Checker::new());
                    inner.query(&query)
                })?,
                None => {
                    inner.checker = Some(Checker::new());
                    inner.query(&query)?
                }
            }
        } else {
            inner.query(&query)?
        };
        self.lock_names = inner.lock_names;
        if lock.is_some()
            && let Some(l) = &mut self.locks
        {
            l.held.append(&mut inner.lock_out);
        }
        // What the view reads gives the columns it was made with.
        let mut names = view.columns.iter();
        for c in b.scope.cols.iter_mut() {
            c.table = Some(qual.to_string());
            if c.hidden {
                c.origin = None;
                continue;
            }
            let Some((name, ty)) = names.next() else {
                return Err(changed(view));
            };
            if c.ty.unwrap_or(DataType::Text) != *ty {
                return Err(changed(view));
            }
            c.name = name.clone();
            c.origin = Some((view.name.clone(), name.clone()));
        }
        if names.next().is_some() {
            return Err(changed(view));
        }
        self.viewed(written, &view.name, &mut b.scope, !columns.is_empty());
        rename_columns(&mut b.scope, qual, columns)?;
        if view.barrier {
            b.plan = Plan::Secure {
                input: Box::new(b.plan),
                policy: Expr::Literal(Value::Bool(true)),
            };
        }
        Ok(b)
    }

    /// Checks the current role's privileges on what the statement reads
    /// and calls (a user's statement).
    pub fn checked(mut self) -> Self {
        self.checker = Some(crate::privileges::Checker::new());
        self
    }

    /// The privilege checks, if this binding checks.
    pub fn checker(&self) -> Option<&crate::privileges::Checker> {
        self.checker.as_ref()
    }

    /// A row-level security condition over `table`'s row, bound without
    /// privilege checks (a policy is the owner's).
    pub fn policy_condition(&self, table: &Table, text: &str) -> Result<Expr> {
        let e = crate::parser::parse_expr(text)?;
        Binder::new(self.txn, self.registry).condition(&e, &crate::dml::table_scope(table))
    }

    /// `SELECT` on a column of a table, if this binding checks.
    pub(crate) fn read_column(&self, col: &ScopeCol) -> Result<()> {
        if let Some(why) = &col.denied {
            return Err((**why).clone());
        }
        self.last_origin.replace(col.origin.clone());
        if let (Some(v), Some((t, name))) = (&self.viewing, &col.origin)
            && v.recording
        {
            for b in v.bases.borrow_mut().iter_mut().filter(|b| b.now == *t) {
                for c in b.cols.iter_mut().filter(|c| c.now == *name) {
                    c.used = true;
                }
            }
        }
        if let (Some(c), Some((t, name))) = (&self.checker, &col.origin) {
            c.require(
                self.txn,
                crate::privileges::Kind::Table,
                t,
                crate::privileges::SELECT,
                Some(name),
            )?;
        }
        Ok(())
    }

    /// `EXECUTE` on a function or aggregate, if this binding checks.
    fn execute(&self, name: &str) -> Result<()> {
        if let Some(c) = self.callers.as_deref().or(self.checker.as_ref()) {
            c.require(
                self.txn,
                crate::privileges::Kind::Function,
                name,
                crate::privileges::EXECUTE,
                None,
            )?;
        }
        Ok(())
    }

    /// An `INSERT`'s source.  A plain `VALUES` list is bound against the
    /// target columns' types, as PostgreSQL does: an untyped literal takes
    /// its column's type, and each value is converted as it is stored
    /// rather than unified with the other rows (`('-inf'), (1.5)` into a
    /// `real`).
    pub fn insert_source(&mut self, source: &ast::Query, targets: Vec<DataType>) -> Result<Bound> {
        let plain = source.with.is_none()
            && source.order_by.is_empty()
            && source.limit.is_none()
            && source.offset.is_none();
        if plain && let SetExpr::Values(rows) = &source.body {
            // One row that calls a set-returning function: as many rows as
            // it returns, as a `SELECT` of it.
            if let [row] = rows.as_slice()
                && row.iter().any(|e| sets::contains_set(self, e))
            {
                let items = row.iter().map(|e| SelectItem::Expr {
                    expr: e.clone(),
                    alias: None,
                });
                let mut q = source.clone();
                q.body = SetExpr::Select(Box::new(ast::Select {
                    distinct: false,
                    distinct_on: Vec::new(),
                    items: items.collect(),
                    from: Vec::new(),
                    filter: None,
                    group_by: Vec::new(),
                    grouping_sets: None,
                    having: None,
                    windows: Vec::new(),
                }));
                return self.query(&q);
            }
            self.values_targets = Some(targets);
        }
        let b = self.query(source);
        self.values_targets = None;
        b
    }

    /// The registry functions and views are found in.
    pub fn registry(&self) -> &'a Registry {
        self.registry
    }

    /// The transaction the binder reads the catalog through.
    pub fn txn(&self) -> &'a dyn KvTxn {
        self.txn
    }

    fn table(&self, name: &str) -> Result<Table> {
        catalog::table(self.txn, name)
    }

    /// Records the type of parameter `$n+1`, unless already known.
    pub fn note_param(&mut self, n: usize, ty: Option<DataType>) {
        if self.params.len() <= n {
            self.params.resize(n + 1, None);
        }
        if self.params[n].is_none() {
            self.params[n] = ty;
        }
    }

    // ---------------------------------------------------------------- queries

    /// Puts `given` in scope for everything bound after.
    pub fn give_ctes(&mut self, given: &[GivenCte]) -> Result<()> {
        for g in given {
            let def = match g {
                GivenCte::Query { cte, recursive } => {
                    if *recursive {
                        self.recursive_cte(cte)?
                    } else {
                        self.plain_cte(cte)?
                    }
                }
                GivenCte::Rows {
                    name,
                    aliases,
                    columns,
                    rows,
                } => {
                    let mut scope = Scope {
                        cols: columns
                            .iter()
                            .map(|(n, ty)| ScopeCol {
                                table: None,
                                name: n.clone(),
                                ty: *ty,
                                hidden: false,
                                origin: None,
                                denied: None,
                                not_null: false,
                            })
                            .collect(),
                        star: Vec::new(),
                    };
                    rename_columns(&mut scope, name, aliases)?;
                    let rows = rows
                        .iter()
                        .map(|r| r.iter().cloned().map(Expr::Literal).collect())
                        .collect();
                    CteDef {
                        name: name.clone(),
                        scope,
                        plan: Some(Plan::Values {
                            rows,
                            width: columns.len(),
                        }),
                        work: 0,
                        recurring: 0,
                        recurring_used: false,
                        level: self.outer.len(),
                        used: false,
                        unreturning: false,
                    }
                }
                GivenCte::Unreturning(name) => CteDef {
                    name: name.clone(),
                    scope: Scope::default(),
                    plan: Some(Plan::Values {
                        rows: vec![],
                        width: 0,
                    }),
                    work: 0,
                    recurring: 0,
                    recurring_used: false,
                    level: self.outer.len(),
                    used: false,
                    unreturning: true,
                },
            };
            self.ctes.push(def);
        }
        Ok(())
    }

    /// Binds a query.
    pub fn query(&mut self, q: &ast::Query) -> Result<Bound> {
        let mark = self.ctes.len();
        let within = self.lock_within.take();
        let around = self.locks.take();
        let r = self.with_and_body(q, within);
        self.locks = around;
        self.ctes.truncate(mark);
        r
    }

    fn with_and_body(&mut self, q: &ast::Query, within: Option<ast::Locking>) -> Result<Bound> {
        if let Some(w) = &q.with {
            for (i, cte) in w.ctes.iter().enumerate() {
                if w.ctes[..i].iter().any(|c| c.name == cte.name) {
                    return Err(Error::duplicate_alias(format!(
                        "WITH query name \"{}\" specified more than once",
                        cte.name
                    )));
                }
                let def = if w.recursive {
                    self.recursive_cte(cte)?
                } else {
                    self.plain_cte(cte)?
                };
                self.ctes.push(def);
            }
        }
        self.query_body(q, within)
    }

    fn cte_def(&self, cte: &ast::Cte, mut scope: Scope, plan: Plan) -> Result<CteDef> {
        if plan.outer_depth() > 0 {
            return Err(Error::feature(
                "a WITH query referring to columns of an enclosing query is not supported",
            ));
        }
        for c in &mut scope.cols {
            c.table = None;
        }
        rename_columns(&mut scope, &cte.name, &cte.columns)?;
        let plan = crate::optimizer::optimize(plan, self.txn);
        // Computed once and shared — unless it reads a work table, whose
        // rows change from round to round.
        let plan = if reads_work_table(&plan) {
            plan
        } else {
            Plan::Cte {
                id: next_cte_id(),
                name: cte.name.clone(),
                plan: Box::new(plan),
            }
        };
        Ok(CteDef {
            name: cte.name.clone(),
            scope,
            plan: Some(plan),
            work: 0,
            recurring: 0,
            recurring_used: false,
            level: self.outer.len(),
            used: false,
            unreturning: false,
        })
    }

    fn plain_cte(&mut self, cte: &ast::Cte) -> Result<CteDef> {
        if cte.search.is_some() || cte.cycle.is_some() {
            return Err(Error::syntax("WITH query is not recursive"));
        }
        if cte.key.is_some() {
            return Err(Error::syntax(format!(
                "USING KEY needs a recursive query: WITH RECURSIVE {} … AS (base UNION [ALL] step)",
                cte.name
            )));
        }
        let b = self.query(&cte.query)?;
        self.cte_def(cte, b.scope, b.plan)
    }

    /// `name AS (base UNION [ALL] step)` where `step` may read `name`.
    fn recursive_cte(&mut self, cte: &ast::Cte) -> Result<CteDef> {
        let q = &cte.query;
        let SetExpr::SetOp {
            op: ast::SetOp::Union,
            left,
            right,
            all,
        } = &q.body
        else {
            return self.plain_cte(cte);
        };
        if q.with.is_some()
            || !q.order_by.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
            || !q.locking.is_empty()
        {
            return self.plain_cte(cte);
        }
        if cte.key.is_some() && (cte.search.is_some() || cte.cycle.is_some()) {
            return Err(Error::feature(
                "USING KEY with SEARCH or CYCLE is not supported",
            ));
        }
        let base = self.set_expr(left)?;
        let mut scope = base.scope.clone();
        for c in &mut scope.cols {
            c.table = None;
        }
        rename_columns(&mut scope, &cte.name, &cte.columns)?;
        // SEARCH / CYCLE: columns added to both terms.
        let mut right = right;
        let added;
        let (base, scope) = if cte.search.is_some() || cte.cycle.is_some() {
            let mark = match &cte.cycle {
                Some(c) => {
                    let empty = Scope::default();
                    let mut items = [self.expr(&c.to, &empty)?, self.expr(&c.default, &empty)?];
                    let ty = self.unify_items(&mut items)?;
                    let [_, (default, _)] = items;
                    Some((default, ty))
                }
                None => None,
            };
            let a = crate::search_cycle::apply(cte, base, &scope, right, mark)?;
            if let Err(e) = crate::search_cycle::check_names(&scope.cols, &a.added) {
                // An added column named as one of the query's own: as
                // PostgreSQL's, the term as written is bound first,
                // seeing both, so its own reference to the name is the
                // error where it has one.
                self.ctes.push(CteDef {
                    name: cte.name.clone(),
                    scope: a.base.scope.clone(),
                    plan: None,
                    work: next_cte_id(),
                    recurring: 0,
                    recurring_used: false,
                    level: self.outer.len(),
                    used: false,
                    unreturning: false,
                });
                let at = self.ctes.len() - 1;
                let written = self.set_expr(right);
                self.ctes.truncate(at);
                written?;
                return Err(e);
            }
            added = Box::new(a.step);
            right = &added;
            let scope = a.base.scope.clone();
            (a.base, scope)
        } else {
            (base, scope)
        };
        let key = match &cte.key {
            Some(items) => Some(using_key(&cte.name, items, &scope)?),
            None => None,
        };
        let work = next_cte_id();
        let recurring = if key.is_some() { next_cte_id() } else { 0 };
        self.ctes.push(CteDef {
            name: cte.name.clone(),
            scope: scope.clone(),
            plan: None,
            work,
            recurring,
            recurring_used: false,
            level: self.outer.len(),
            used: false,
            unreturning: false,
        });
        let at = self.ctes.len() - 1;
        let step = self.set_expr(right);
        let used = self.ctes[at].used;
        let recurring_used = self.ctes[at].recurring_used;
        self.ctes.truncate(at);
        let step = step?;
        if step.scope.cols.len() != base.scope.cols.len() {
            return Err(Error::syntax(
                "each UNION query must have the same number of columns",
            ));
        }
        for (i, (b, s)) in base.scope.cols.iter().zip(&step.scope.cols).enumerate() {
            if unify(b.ty, s.ty)? != b.ty && b.ty.is_some() {
                return Err(Error::type_mismatch(format!(
                    "recursive query \"{}\" column {} has type {} in non-recursive term but type {} overall",
                    cte.name,
                    i + 1,
                    name(b.ty),
                    name(unify(b.ty, s.ty)?)
                )));
            }
        }
        // A column is never NULL only if neither term makes one.
        let mut scope = base.scope;
        for (c, st) in scope.cols.iter_mut().zip(&step.scope.cols) {
            c.not_null &= st.not_null;
        }
        // (A keyed one is run by rounds even when its step reads neither
        // table: its rows are kept by key.)
        let plan = if used || key.is_some() {
            Plan::Recursive {
                id: work,
                base: Box::new(crate::optimizer::optimize(base.plan, self.txn)),
                step: Box::new(crate::optimizer::optimize(step.plan, self.txn)),
                all: *all,
                key: key.map(|mut k| {
                    k.recurring = recurring_used.then_some(recurring);
                    Box::new(k)
                }),
            }
        } else {
            Plan::SetOp {
                op: ast::SetOp::Union,
                left: Box::new(base.plan),
                right: Box::new(step.plan),
                all: *all,
            }
        };
        self.cte_def(cte, scope, plan)
    }

    /// A function in `FROM`.
    fn function_ref(
        &mut self,
        name: &str,
        args: &[ast::Expr],
        ordinality: bool,
        alias: Option<&str>,
        columns: &[String],
    ) -> Result<Bound> {
        if name == "recall" && self.registry.table_function(name).is_none() {
            return self.recall_ref(args, alias, columns);
        }
        let empty = Scope::default();
        // The columns: one named after the function (or its alias) — unless
        // the function names it otherwise (`json_array_elements`'s
        // `value`, as PostgreSQL's out parameter) —, or those the
        // function names.
        let (func, bound, outs) = match self.registry.table_function(name).cloned() {
            Some(f) => {
                if !f.arity().contains(&args.len()) {
                    return Err(Error::undefined_function(format!(
                        "function {name} with {} arguments does not exist",
                        args.len()
                    )));
                }
                let mut typed = Vec::new();
                for a in args {
                    typed.push(self.expr(a, &empty)?);
                }
                let sig = f.resolve(&arg_info(&typed))?;
                let outs: Vec<(Option<String>, Option<DataType>)> = match sig.columns.as_slice() {
                    [(n, ty)] if n == name || n == f.name() => vec![(None, *ty)],
                    many => many.iter().map(|(n, t)| (Some(n.clone()), *t)).collect(),
                };
                let (bound, _) = self.apply_signature(name, sig.args, typed)?;
                (TableFunc::Call(f), bound, outs)
            }
            None if self.is_stored(name)? => {
                let (given, values) = stored::given(args)?;
                let mut typed = Vec::new();
                for a in values {
                    typed.push(self.expr(a, &empty)?);
                }
                let (f, bound) = self.stored_rows(name, &given, typed, false)?;
                let own = crate::schemas::plain(name);
                let outs = match f.resolve(&[])?.columns.as_slice() {
                    [(n, ty)] if n == own || n == f.name() => vec![(None, *ty)],
                    many => many.iter().map(|(n, t)| (Some(n.clone()), *t)).collect(),
                };
                (TableFunc::Call(f), bound, outs)
            }
            None => {
                // A scalar function: one row.
                let call = ast::Expr::Function {
                    name: name.to_string(),
                    args: args.to_vec(),
                    distinct: false,
                    star: false,
                    order_by: vec![],
                    within_group: false,
                    filter: None,
                };
                let (x, t) = self.expr(&call, &empty)?;
                (TableFunc::Scalar, vec![x], vec![(None, t)])
            }
        };
        let qual = alias.unwrap_or(crate::schemas::plain(name)).to_string();
        let mut cols: Vec<ScopeCol> = outs
            .into_iter()
            .map(|(n, ty)| ScopeCol {
                table: Some(qual.clone()),
                name: n.unwrap_or_else(|| qual.clone()),
                ty,
                hidden: false,
                origin: None,
                denied: None,
                not_null: false,
            })
            .collect();
        if ordinality {
            cols.push(ScopeCol {
                table: Some(qual.clone()),
                name: "ordinality".into(),
                ty: Some(DataType::BigInt),
                hidden: false,
                origin: None,
                denied: None,
                not_null: true,
            });
        }
        // One column named otherwise (`json_array_elements`'s `value`):
        // the alias names it too, as PostgreSQL's whole-row reference to
        // a scalar result is the value — `FROM json_array_elements(x) e
        // WHERE e ->> 'k' = …` — a hidden copy, out of `*`.
        let alias_too = cols.len() == 1 && cols[0].name != qual && columns.is_empty();
        let mut scope = Scope::of(cols);
        rename_columns(&mut scope, &qual, columns)?;
        let width = scope.cols.len();
        let mut plan = Plan::Function {
            func,
            args: bound,
            width,
            ordinality,
        };
        if alias_too {
            let mut copy = scope.cols[0].clone();
            copy.name = qual.clone();
            copy.hidden = true;
            scope.cols.push(copy);
            plan = Plan::Project {
                input: Box::new(plan),
                exprs: vec![Expr::Column(0), Expr::Column(0)],
            };
        }
        Ok(Bound { plan, scope })
    }

    /// A file read by name (PLAN.md §M24): `read_<connector>(location
    /// [, option => value, …])`, or `read_file(location)` (the parser's
    /// form of `FROM 'location'`), its connector by the extension.  `None`
    /// when `name` is no such function (a registered table function of
    /// the name wins).
    fn file_ref(
        &mut self,
        name: &str,
        args: &[ast::Expr],
        named: &[(String, ast::Expr)],
        alias: Option<&str>,
        columns: &[String],
    ) -> Result<Option<Bound>> {
        let Some(kind) = name.strip_prefix("read_") else {
            return Ok(None);
        };
        if self.registry.table_function(name).is_some() {
            return Ok(None);
        }
        let connector = if kind == "file" {
            None
        } else {
            match crate::foreign::connector(kind) {
                Ok(c) => Some(c),
                Err(_) => return Ok(None),
            }
        };
        let [location] = args else {
            return Err(Error::undefined_function(format!(
                "function {name} takes one location and named options"
            )));
        };
        let location = match self.constant(location)? {
            Value::Text(s) => s,
            _ => {
                return Err(Error::type_mismatch(format!(
                    "the location {name} reads must be text"
                )));
            }
        };
        let connector = match connector {
            Some(c) => c,
            None => crate::foreign::by_extension(&location).ok_or_else(|| {
                Error::undefined_object(format!(
                    "no connector reads \"{location}\" (by its extension)"
                ))
                .with_hint("name it: read_csv('…'), read_parquet('…'), read_ndjson('…')")
            })?,
        };
        let mut options = Vec::new();
        for (k, v) in named {
            let v = match self.constant(v)? {
                Value::Null => continue,
                Value::Text(s) => s,
                Value::Bool(b) => b.to_string(),
                v => v.to_string(),
            };
            options.push((k.to_ascii_lowercase(), v));
        }
        let call = crate::ext::CallContext::new(self.txn, self.registry);
        let source = crate::foreign::Source::of_file(&call, connector.name(), &location, options)?;
        let qual = alias.map(str::to_string).unwrap_or_else(|| {
            // The file's name without its directory and extensions.
            let base = location.rsplit(['/', '\\']).next().unwrap_or(&location);
            base.split('.').next().unwrap_or(base).to_string()
        });
        self.foreign_ref(source, &qual, columns).map(Some)
    }

    /// The value of a constant argument (`22023` for one that is not).
    fn constant(&mut self, e: &ast::Expr) -> Result<Value> {
        let (x, _) = self.expr(e, &Scope::default())?;
        if !crate::optimizer::constant(&x) || x.has_subquery() {
            return Err(Error::invalid_parameter(
                "a file read's arguments must be constants",
            ));
        }
        let ctx = crate::expr::Ctx::new(self.txn, self.registry, &[]);
        x.eval(&crate::exec::env(&[], &ctx, None))
    }

    /// A foreign source's rows under `qual`.
    fn foreign_ref(
        &mut self,
        source: crate::foreign::Source,
        qual: &str,
        columns: &[String],
    ) -> Result<Bound> {
        // (Its rows are another system's: read, not held.)
        self.not_held(qual, "a foreign table")?;
        if let Some((s, ast::LockWait::Skip)) = self.locks.as_mut().and_then(|l| l.on(qual)) {
            return Err(Error::feature(format!(
                "{} SKIP LOCKED cannot be applied to a foreign table",
                s.sql()
            )));
        }
        let mut scope = Scope {
            cols: source
                .columns
                .iter()
                .map(|c| ScopeCol {
                    table: Some(qual.to_string()),
                    name: c.name.clone(),
                    ty: Some(c.ty),
                    hidden: false,
                    origin: None,
                    denied: None,
                    not_null: !c.nullable,
                })
                .collect(),
            star: Vec::new(),
        };
        rename_columns(&mut scope, qual, columns)?;
        Ok(Bound {
            plan: Plan::Foreign {
                source: Box::new(source),
                pushed: Vec::new(),
                filter: None,
                limit: None,
                order: Vec::new(),
                estimate: None,
            },
            scope,
        })
    }

    /// A reference to CTE `name`, if one is in scope.
    fn cte_ref(&mut self, name: &str, qual: &str, columns: &[String]) -> Result<Option<Bound>> {
        let Some(i) = self.ctes.iter().rposition(|c| c.name == name) else {
            return Ok(None);
        };
        let def = &self.ctes[i];
        if def.unreturning {
            return Err(Error::feature(format!(
                "WITH query \"{name}\" does not have a RETURNING clause"
            )));
        }
        let mut scope = def.scope.clone();
        for c in &mut scope.cols {
            c.table = Some(qual.to_string());
        }
        rename_columns(&mut scope, qual, columns)?;
        let plan = match &def.plan {
            Some(p) => p.clone(),
            None => {
                if self.outer.len() != def.level {
                    return Err(Error::invalid_recursion(format!(
                        "recursive reference to query \"{name}\" must not appear within a subquery"
                    )));
                }
                let p = Plan::WorkTable {
                    id: def.work,
                    name: name.to_string(),
                    width: def.scope.cols.len(),
                };
                self.ctes[i].used = true;
                p
            }
        };
        Ok(Some(Bound { plan, scope }))
    }

    /// `recurring.name` inside the recursive term of `name … USING KEY`:
    /// its table by key as the round began (PLAN.md §M14.34 G3).
    fn recurring_ref(
        &mut self,
        name: &str,
        qual: &str,
        columns: &[String],
    ) -> Result<Option<Bound>> {
        let Some(i) = self
            .ctes
            .iter()
            .rposition(|c| c.name == name && c.plan.is_none())
        else {
            return Ok(None);
        };
        let def = &self.ctes[i];
        if def.recurring == 0 {
            return Err(Error::feature(format!(
                "recurring.{name} is only for a recursive query with USING KEY"
            )));
        }
        if self.outer.len() != def.level {
            return Err(Error::invalid_recursion(format!(
                "recursive reference to query \"recurring.{name}\" must not appear within a subquery"
            )));
        }
        let mut scope = def.scope.clone();
        for c in &mut scope.cols {
            c.table = Some(qual.to_string());
        }
        rename_columns(&mut scope, qual, columns)?;
        let plan = Plan::WorkTable {
            id: def.recurring,
            name: format!("recurring.{name}"),
            width: def.scope.cols.len(),
        };
        self.ctes[i].recurring_used = true;
        Ok(Some(Bound { plan, scope }))
    }

    fn query_body(&mut self, q: &ast::Query, within: Option<ast::Locking>) -> Result<Bound> {
        if let SetExpr::Select(s) = &q.body {
            return self.select(
                s,
                &q.order_by,
                q.limit.as_ref(),
                q.offset.as_ref(),
                &q.locking,
                within,
            );
        }
        if let Some(l) = q.locking.first() {
            return Err(Error::feature(match &q.body {
                SetExpr::Values(_) => format!("{} cannot be applied to VALUES", l.strength.sql()),
                _ => lock_not_allowed(l, "UNION/INTERSECT/EXCEPT"),
            }));
        }
        if let (Some(l), SetExpr::SetOp { .. }) = (&within, &q.body) {
            return Err(Error::feature(lock_not_allowed(
                l,
                "UNION/INTERSECT/EXCEPT",
            )));
        }
        let mut bound = self.set_expr(&q.body)?;
        if !q.order_by.is_empty() {
            let mut keys = Vec::new();
            for item in &q.order_by {
                if item.using.is_some() || collation(&item.expr).is_some() {
                    return Err(Error::feature(
                        "ORDER BY … USING or COLLATE on a set operation is not supported yet",
                    ));
                }
                let i = self
                    .output_position(&item.expr, &bound.scope)?
                    .ok_or_else(|| {
                        Error::feature(
                            "ORDER BY on a set operation or VALUES must name an output column or position",
                        )
                    })?;
                require(bound.scope.cols[i].ty, &[Need::Ordering], "ORDER BY")?;
                keys.push(SortKey {
                    expr: Expr::Column(i),
                    desc: item.desc,
                    nulls_first: item.nulls_first.unwrap_or(item.desc),
                });
            }
            bound.plan = Plan::Sort {
                input: Box::new(bound.plan),
                keys,
            };
        }
        self.limit(bound, q.limit.as_ref(), q.offset.as_ref())
    }

    fn limit(
        &mut self,
        mut b: Bound,
        limit: Option<&ast::Expr>,
        offset: Option<&ast::Expr>,
    ) -> Result<Bound> {
        if limit.is_some() || offset.is_some() {
            let empty = Scope::default();
            let mut bind = |e: &ast::Expr| -> Result<Expr> {
                let (x, t) = self.expr(e, &empty)?;
                if let Expr::Param(n) = x {
                    self.note_param(n, Some(DataType::BigInt));
                } else if t.is_some_and(|t| !t.is_integer()) {
                    return Err(Error::type_mismatch("LIMIT and OFFSET take integers"));
                }
                Ok(x)
            };
            let limit = limit.map(&mut bind).transpose()?;
            let offset = offset.map(&mut bind).transpose()?;
            b.plan = Plan::Limit {
                input: Box::new(b.plan),
                limit,
                offset,
            };
        }
        Ok(b)
    }

    /// An `ORDER BY` item naming an output column: a position or a name.
    fn output_position(&self, e: &ast::Expr, scope: &Scope) -> Result<Option<usize>> {
        match as_column(e) {
            ast::Expr::Literal(Value::Int(n)) => {
                let n = *n;
                if n < 1 || n as usize > scope.cols.len() {
                    return Err(Error::undefined_column(format!(
                        "ORDER BY position {n} is not in select list"
                    )));
                }
                Ok(Some(n as usize - 1))
            }
            ast::Expr::Column { table: None, name } => {
                Ok(scope.cols.iter().position(|c| &c.name == name))
            }
            _ => Ok(None),
        }
    }

    fn set_expr(&mut self, body: &SetExpr) -> Result<Bound> {
        match body {
            SetExpr::Select(s) => {
                if let Some(l) = member_locking(s) {
                    return Err(Error::feature(lock_not_allowed(
                        l,
                        "UNION/INTERSECT/EXCEPT",
                    )));
                }
                self.select(s, &[], None, None, &[], None)
            }
            SetExpr::Values(rows) => self.values(rows),
            SetExpr::SetOp {
                op,
                left,
                right,
                all,
            } => {
                let l = self.set_expr(left)?;
                let r = self.set_expr(right)?;
                if l.scope.cols.len() != r.scope.cols.len() {
                    return Err(Error::syntax(format!(
                        "each {} query must have the same number of columns",
                        op.keyword()
                    )));
                }
                let mut scope = l.scope.clone();
                for (c, rc) in scope.cols.iter_mut().zip(&r.scope.cols) {
                    c.ty = unify(c.ty, rc.ty)?;
                    c.table = None;
                    c.not_null &= rc.not_null;
                    if !*all || *op != ast::SetOp::Union {
                        require(c.ty, &[Need::Equality, Need::Hashing], op.keyword())?;
                    }
                }
                Ok(Bound {
                    plan: Plan::SetOp {
                        op: *op,
                        left: Box::new(l.plan),
                        right: Box::new(r.plan),
                        all: *all,
                    },
                    scope,
                })
            }
        }
    }

    fn values(&mut self, rows: &[Vec<ast::Expr>]) -> Result<Bound> {
        let targets = self.values_targets.take();
        let width = rows.first().map_or(0, Vec::len);
        let empty = Scope::default();
        let mut cells: Vec<Vec<Typed>> = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != width {
                return Err(Error::syntax("VALUES lists must all be the same length"));
            }
            cells.push(
                row.iter()
                    .map(|e| self.expr(e, &empty))
                    .collect::<Result<_>>()?,
            );
        }
        // Each column takes the common type of its cells — or, in an
        // INSERT, its target's.
        let mut types: Vec<Option<DataType>> = vec![None; width];
        for (i, ty) in types.iter_mut().enumerate() {
            if let Some(&target) = targets.as_ref().and_then(|t| t.get(i)) {
                for r in cells.iter_mut() {
                    let (x, t) = std::mem::replace(&mut r[i], (Expr::Literal(Value::Null), None));
                    r[i] = self.coerce(Some(target), x, t)?.1;
                }
                *ty = Some(target);
                continue;
            }
            let mut column: Vec<Typed> = cells.iter_mut().map(|r| r[i].clone()).collect();
            *ty = self.unify_items(&mut column)?;
            for (r, c) in cells.iter_mut().zip(column) {
                r[i] = c;
            }
        }
        let out: Vec<Vec<Expr>> = cells
            .into_iter()
            .map(|r| r.into_iter().map(|(x, _)| x).collect())
            .collect();
        let scope = Scope {
            cols: types
                .iter()
                .enumerate()
                .map(|(i, t)| ScopeCol {
                    table: None,
                    name: format!("column{}", i + 1),
                    ty: *t,
                    hidden: false,
                    origin: None,
                    denied: None,
                    not_null: false,
                })
                .collect(),
            star: Vec::new(),
        };
        Ok(Bound {
            plan: Plan::Values { rows: out, width },
            scope,
        })
    }

    // ------------------------------------------------------------------ FROM

    /// `42712` if a table's name or an alias is written twice in one
    /// `FROM`.  Two tables of one name in two schemas may stand together:
    /// the schema tells them apart.
    fn each_name_once(&self, items: &[TableRef]) -> Result<()> {
        // (name, the table unless it is an alias)
        // (its database, its schema, its name)
        type Table<'a> = (Option<&'a str>, Option<&'a str>, &'a str);
        type Name<'a> = (&'a str, Option<Table<'a>>);
        fn names<'a>(t: &'a TableRef, out: &mut Vec<Name<'a>>) {
            match t {
                TableRef::Table {
                    schema,
                    name,
                    alias,
                    ..
                } => out.push(match alias {
                    Some(a) => (a, None),
                    None => (name, Some((None, schema.as_deref(), name))),
                }),
                TableRef::Subquery { alias, .. } => out.push((alias, None)),
                TableRef::Function { name, alias, .. } => {
                    out.push((alias.as_ref().unwrap_or(name), None));
                }
                TableRef::Lateral(t) => names(t, out),
                TableRef::Beside { database, table } => {
                    names(table, out);
                    if let Some((_, Some(of))) = out.last_mut() {
                        of.0 = Some(database);
                    }
                }
                TableRef::Join { left, right, .. } => {
                    names(left, out);
                    names(right, out);
                }
                TableRef::GraphTable(_) | TableRef::GraphCall(_) => {}
            }
        }
        // A view made before this was asked goes on working.
        if self.within > 0 {
            return Ok(());
        }
        let mut all = Vec::new();
        items.iter().for_each(|t| names(t, &mut all));
        for (i, (name, table)) in all.iter().enumerate() {
            for (other, before) in &all[..i] {
                if name != other {
                    continue;
                }
                if let (Some(a), Some(b)) = (table, before)
                    && a != b
                {
                    // (This one's by its whole name is this one's.)
                    let other = |t: &Table| -> Result<bool> {
                        Ok(match t.0 {
                            Some(d) => crate::databases::current_name()? != d,
                            None => false,
                        })
                    };
                    if other(a)? || other(b)? {
                        continue;
                    }
                    let id = |(_, schema, name): Table| {
                        catalog::get_table(self.txn, &crate::schemas::with_schema(schema, name))
                            .map(|t| t.map(|t| t.id))
                    };
                    let (a, b) = (id(*a)?, id(*b)?);
                    if a.is_none() || a != b {
                        continue;
                    }
                }
                return Err(Error::duplicate_alias(format!(
                    "table name \"{name}\" specified more than once"
                ))
                .with_hint("Give each its own alias: FROM t AS a JOIN t AS b."));
            }
        }
        Ok(())
    }

    pub(crate) fn from(&mut self, items: &[TableRef]) -> Result<Bound> {
        self.each_name_once(items)?;
        let mut acc: Option<Bound> = None;
        for item in items {
            acc = Some(match acc {
                None => self.table_ref(item)?,
                Some(a) => {
                    let (b, lateral) = self.item_after(item, &a.scope)?;
                    let mut j = self.join(a, b, JoinType::Inner, None)?;
                    if lateral {
                        j.plan = lateral_join(j.plan);
                    }
                    j
                }
            });
        }
        // No FROM: one empty row.
        Ok(acc.unwrap_or(Bound {
            plan: Plan::Values {
                rows: vec![vec![]],
                width: 0,
            },
            scope: Scope::default(),
        }))
    }

    fn join(&mut self, l: Bound, r: Bound, kind: JoinType, on: Option<Expr>) -> Result<Bound> {
        let mut scope = l.scope;
        if !scope.star.is_empty() || !r.scope.star.is_empty() {
            let lw = scope.cols.len();
            scope.star = scope.starred();
            scope
                .star
                .extend(r.scope.starred().into_iter().map(|c| lw + c));
        }
        scope.cols.extend(r.scope.cols);
        Ok(Bound {
            plan: Plan::Join {
                left: Box::new(l.plan),
                right: Box::new(r.plan),
                kind,
                on,
                algo: JoinAlgo::NestedLoop,
            },
            scope,
        })
    }

    /// `plan` (a table's rows) under its `TABLESAMPLE` filter
    /// ([`crate::sample`]): by the primary key's hash with `REPEATABLE`,
    /// else by chance.
    fn sampled(
        &mut self,
        plan: Plan,
        table: &Table,
        sample: Option<&ast::TableSample>,
    ) -> Result<Plan> {
        let Some(s) = sample else {
            return Ok(plan);
        };
        if !matches!(s.method.as_str(), "bernoulli" | "system") {
            return Err(Error::undefined_object(format!(
                "tablesample method {} does not exist",
                s.method
            )));
        }
        if s.args.len() != 1 {
            return Err(Error::invalid_tablesample(format!(
                "tablesample method {} requires 1 argument, not {}",
                s.method,
                s.args.len()
            )));
        }
        let none = Scope::of(Vec::new());
        let mut args = vec![self.expr(&s.args[0], &none)?];
        let name = match &s.seed {
            Some(seed) => {
                args.push(self.expr(seed, &none)?);
                let keys: Vec<usize> = if table.primary_key.is_empty() {
                    (0..table.columns.len()).collect()
                } else {
                    table.primary_key.clone()
                };
                args.extend(
                    keys.into_iter()
                        .map(|i| (Expr::Column(i), Some(table.columns[i].ty))),
                );
                "__tablesample_repeatable"
            }
            None => "__tablesample",
        };
        let f = self
            .registry
            .function(name)
            .cloned()
            .ok_or_else(|| Error::internal("the sampling functions are not registered"))?;
        let (predicate, _) = self.call(f, args)?;
        Ok(Plan::Filter {
            input: Box::new(plan),
            predicate,
        })
    }

    /// A `FROM` item after (on the right of) items whose columns are
    /// `left`, and whether it reads them: a lateral one — `LATERAL`, or
    /// a function (as PostgreSQL's are) — bound with them visible as the
    /// row it runs for (`Outer` at depth 1, the enclosing rows a level
    /// further).
    fn item_after(&mut self, t: &TableRef, left: &Scope) -> Result<(Bound, bool)> {
        let inner = match t {
            TableRef::Lateral(inner) => &**inner,
            TableRef::Function { .. } => t,
            _ => {
                self.unseen.push(left.clone());
                let b = self.table_ref(t);
                self.unseen.pop();
                return Ok((b?, false));
            }
        };
        self.outer.push(left.clone());
        let b = self.table_ref(inner);
        self.outer.pop();
        let b = b?;
        // Reading no row around it, it is an item like any other.
        let lateral = b.plan.outer_depth() > 0;
        Ok((b, lateral))
    }

    /// `recall('store', subject, query [, k])` (PLAN.md §M14.24 R1): the
    /// store's query ([`crate::memory::recall_query`]) bound as a
    /// subquery, its parameters the call's arguments.
    fn recall_ref(
        &mut self,
        args: &[ast::Expr],
        alias: Option<&str>,
        columns: &[String],
    ) -> Result<Bound> {
        if !(3..=4).contains(&args.len()) {
            return Err(Error::undefined_function(format!(
                "function recall with {} arguments does not exist: recall(store, subject, query [, k])",
                args.len()
            )));
        }
        let ast::Expr::Literal(Value::Text(store)) = &args[0] else {
            return Err(Error::type_mismatch(
                "recall's first argument names a memory store, as a text literal",
            ));
        };
        let q = crate::memory::recall_query(self.txn, store)?;
        let k = args
            .get(3)
            .cloned()
            .unwrap_or(ast::Expr::Literal(Value::Int(10)));
        self.expansions
            .push(vec![args[1].clone(), args[2].clone(), k]);
        let b = self.query(&q);
        self.expansions.pop();
        let mut b = b?;
        let alias = alias.unwrap_or("recall").to_string();
        for c in &mut b.scope.cols {
            c.table = Some(alias.clone());
        }
        rename_columns(&mut b.scope, &alias, columns)?;
        Ok(b)
    }

    /// `t AS OF …` (PLAN.md §M14.14): the table bound against the catalog
    /// of the snapshot named — its definition, privileges and policies of
    /// then — and read in a transaction at it ([`Plan::Past`]).  A table
    /// still there needs the privilege to read it now as well.  Its
    /// columns name no table column of the present (no column privilege
    /// is checked against today's table, no index operand taken from it).
    fn past_table(&mut self, t: &TableRef, as_of: &ast::AsOf) -> Result<Bound> {
        let TableRef::Table {
            schema,
            name,
            alias,
            columns,
            sample,
            ..
        } = t
        else {
            unreachable!("a table reference")
        };
        if self.viewing.is_some() {
            return Err(Error::feature("AS OF in a view's query")
                .with_hint("Read the view itself AS OF a time."));
        }
        if let Some(l) = &mut self.locks
            && l.on(alias.as_deref().unwrap_or(crate::schemas::plain(name)))
                .is_some()
        {
            return Err(Error::feature(format!(
                "{} cannot be applied to a table read AS OF the past",
                l.clauses[0].strength.sql()
            )));
        }
        let qual = alias
            .clone()
            .unwrap_or_else(|| crate::schemas::plain(name).to_string());
        if schema.is_none() && self.ctes.iter().any(|c| c.name == *name) {
            return Err(Error::feature(
                "AS OF applies to a table, not to a WITH query",
            ));
        }
        // (`now()` is another time in the next run.)
        crate::matview::not_kept();
        let (_, kv) = crate::datetime::current()
            .ok_or_else(|| Error::internal("AS OF outside a statement"))?;
        let at = crate::time_travel::snapshot(&kv, self.registry, as_of)?;
        let past = kv.begin(nucleus_kv::TxnOptions {
            at: Some(at),
            ..nucleus_kv::TxnOptions::read_only()
        })?;
        if let Some(c) = &self.checker
            && let name = &crate::schemas::with_schema(schema.as_deref(), name)
            && (catalog::get_table(self.txn, name)?.is_some()
                || crate::views::get(self.txn, name)?.is_some())
            && !c.has_any_column(self.txn, name, crate::privileges::SELECT)?
        {
            return Err(crate::privileges::denied(
                crate::privileges::Kind::Table,
                name,
                crate::privileges::SELECT,
                None,
            ));
        }
        let (checker, mut b) = crate::time_travel::past(|| {
            let mut then = Binder::new(&*past, self.registry);
            if self.checker.is_some() {
                then = then.checked();
            }
            let b = then.table_ref(&TableRef::Table {
                schema: schema.clone(),
                name: name.clone(),
                alias: Some(qual),
                columns: columns.clone(),
                sample: sample.clone(),
                as_of: None,
            })?;
            Ok::<_, Error>((then.checker.take(), b))
        })?;
        closed(checker.as_ref(), &*past, &mut b.scope)?;
        Ok(Bound {
            plan: Plan::Past {
                at,
                plan: Box::new(b.plan),
            },
            scope: b.scope,
        })
    }

    /// `database.schema.t` (PLAN.md §M30 A8): of another database, bound
    /// against its catalog as the reader is there ([`crate::beside`]) and
    /// read there ([`Plan::Beside`]); of this one, as `schema.t`.
    fn beside_ref(&mut self, database: &str, t: &TableRef) -> Result<Bound> {
        let TableRef::Table {
            name, alias, as_of, ..
        } = t
        else {
            unreachable!("a table reference")
        };
        // What is kept in this database holds no name of another, which
        // may be renamed or dropped, nor reads it as its owner.
        if self.viewing.is_some() || self.checker.is_none() {
            return Err(
                Error::feature("a table named with its database in a stored definition").with_hint(
                    "Only a query reads other databases (database.schema.table), and a routine's. \
                 In this one, leave the database out.",
                ),
            );
        }
        let mut b = match crate::beside::There::find(self.txn, database)? {
            None => self.table_ref(t)?,
            Some(_) if as_of.is_some() => {
                return Err(Error::feature("AS OF on a table of another database")
                    .with_hint("Connect to it and read it AS OF that time."));
            }
            Some(there) => {
                let qual = alias.as_deref().unwrap_or(name);
                self.not_held(qual, "a table of another database")?;
                let all = |l: &ast::Locking| l.of.is_empty();
                if let Some(l) = self
                    .locks
                    .as_ref()
                    .and_then(|l| l.clauses.iter().find(|l| all(l)))
                {
                    return Err(Error::feature(format!(
                        "{} cannot be applied to a table of another database",
                        l.strength.sql()
                    ))
                    .with_hint("Name the tables of this one: FOR UPDATE OF t."));
                }
                // (Its catalog, its grants and its rules are not watched
                // from here.)
                crate::matview::not_kept();
                let b = there.read(|txn| {
                    let mut then = Binder::new(txn, self.registry).checked();
                    let mut b = then.table_ref(t)?;
                    closed(then.checker.as_ref(), txn, &mut b.scope)?;
                    as_text(&mut b);
                    Ok(b)
                });
                let b = b.map_err(|mut e| {
                    e.message = format!("{} (in database \"{database}\")", e.message);
                    e
                })?;
                Bound {
                    plan: Plan::Beside {
                        there: std::sync::Arc::new(there),
                        plan: Box::new(b.plan),
                        estimate: None,
                        ready: false,
                    },
                    scope: b.scope,
                }
            }
        };
        if alias.is_none() {
            for c in &mut b.scope.cols {
                if let Some(t) = &mut c.table {
                    *t = format!("{database}{}{t}", crate::schemas::SEPARATOR);
                }
            }
        }
        Ok(b)
    }

    fn table_ref(&mut self, t: &TableRef) -> Result<Bound> {
        let mut b = self.table_ref_plain(t).map_err(|e| match t {
            // `a.t` is schema `a`, never database `a`: said where there is
            // one, to who may enter it.
            TableRef::Table {
                schema: Some(a),
                name,
                ..
            } if e.code == "42P01"
                && !crate::beside::inside()
                && crate::schemas::exists(self.txn, a).is_ok_and(|there| !there)
                && crate::databases::entered(self.txn, a) =>
            {
                e.with_hint(format!(
                    "There is no schema {a}; {a} is a database: {a}.public.{name} is its table."
                ))
            }
            _ => e,
        })?;
        // A table without an alias keeps its schema: `schema.t.column` means
        // it — in a view's query as written, wherever the table has gone —
        // and no alias, subquery or `WITH` query called `t`.
        if let TableRef::Table {
            schema,
            name,
            alias: None,
            ..
        } = t
            && (schema.is_some() || !self.ctes.iter().any(|c| c.name == *name))
        {
            // (One of a searched schema's views is that schema's.)
            let found = match &b.plan {
                Plan::View { .. } => self.registry.view(None, name).map(|v| v.schema()),
                _ => None,
            };
            let schema = schema.as_deref().or(found);
            let schema = schema.unwrap_or(crate::schemas::PUBLIC);
            let full = format!("{schema}{}{name}", crate::schemas::SEPARATOR);
            for c in &mut b.scope.cols {
                if c.table.as_ref() == Some(name) {
                    c.table = Some(full.clone());
                }
            }
        }
        Ok(b)
    }

    fn table_ref_plain(&mut self, t: &TableRef) -> Result<Bound> {
        match t {
            TableRef::Lateral(inner) => self.table_ref(inner),
            TableRef::Beside { database, table } => self.beside_ref(database, table),
            TableRef::Function {
                name,
                args,
                ordinality,
                alias,
                columns,
                named,
            } => {
                self.not_held(alias.as_deref().unwrap_or(name), "a function")?;
                if let Some(b) = self.file_ref(name, args, named, alias.as_deref(), columns)? {
                    if *ordinality {
                        return Err(Error::feature("WITH ORDINALITY on a file read"));
                    }
                    return Ok(b);
                }
                if !named.is_empty() {
                    if !self.is_stored(name)? {
                        return Err(Error::undefined_function(format!(
                            "function {name} takes no named arguments"
                        )));
                    }
                    let named = named.iter().map(|(n, e)| e.clone().marked(Some(n)));
                    let args: Vec<ast::Expr> = args.iter().cloned().chain(named).collect();
                    return self.function_ref(name, &args, *ordinality, alias.as_deref(), columns);
                }
                self.function_ref(name, args, *ordinality, alias.as_deref(), columns)
            }
            TableRef::Table {
                as_of: Some(as_of), ..
            } => self.past_table(t, as_of),
            TableRef::Table {
                schema,
                name,
                alias,
                columns,
                sample,
                as_of: None,
            } => {
                let qual = alias
                    .clone()
                    .unwrap_or_else(|| crate::schemas::plain(name).to_string());
                let not_a_table = || {
                    Error::wrong_object_type(
                        "TABLESAMPLE clause can only be applied to tables and materialized views",
                    )
                };
                if schema.is_none()
                    && let Some(b) = self.cte_ref(name, &qual, columns)?
                {
                    self.not_held(&qual, "a WITH query")?;
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    return Ok(b);
                }
                if schema.is_none()
                    && let Some((fields, f)) = crate::triggers::transition(name)
                {
                    self.not_held(&qual, "a transition table")?;
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    let mut scope = Scope {
                        cols: (fields.iter())
                            .map(|a| ScopeCol {
                                table: Some(qual.clone()),
                                name: a.name.clone(),
                                ty: Some(a.ty),
                                hidden: false,
                                origin: None,
                                denied: None,
                                not_null: false,
                            })
                            .collect(),
                        star: Vec::new(),
                    };
                    rename_columns(&mut scope, &qual, columns)?;
                    let plan = Plan::Function {
                        func: TableFunc::Call(f),
                        args: Vec::new(),
                        width: fields.len(),
                        ordinality: false,
                    };
                    return Ok(Bound { plan, scope });
                }
                if schema.as_deref() == Some("recurring")
                    && let Some(b) = self.recurring_ref(name, &qual, columns)?
                {
                    self.not_held(&qual, "a WITH query")?;
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    return Ok(b);
                }
                // Views of searched schemas (pg_catalog, with pg-compat)
                // after the user's tables; others only by schema.
                // A foreign table (PLAN.md §M24) where no table is.
                let written = crate::schemas::with_schema(schema.as_deref(), name);
                // (In a view's query, by the name it has now.)
                let meant = self.meant(&written);
                let full = meant.clone().unwrap_or_else(|| written.clone());
                let is_table = catalog::get_table(self.txn, &full)?.is_some();
                if !is_table
                    && meant.is_some()
                    && let Some(view) = crate::views::get(self.txn, &full)?
                {
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    return self.view_ref(&view, &written, &qual, columns);
                }
                if !is_table
                    && meant.is_some()
                    && let Some(ft) = crate::foreign::table(self.txn, &full)?
                {
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    if let Some(c) = &self.checker {
                        c.require(
                            self.txn,
                            crate::privileges::Kind::Table,
                            &ft.name,
                            crate::privileges::SELECT,
                            None,
                        )?;
                    }
                    let source = crate::foreign::Source::of_table(self.txn, &ft)?;
                    let mut b = self.foreign_ref(source, &qual, &[])?;
                    self.viewed(&written, &ft.name, &mut b.scope, true);
                    rename_columns(&mut b.scope, &qual, columns)?;
                    return Ok(b);
                }
                // A table of an attached server's schema (§M24.5 Y8).
                if let Some(sch) = schema.as_deref()
                    && let Some(a) = crate::foreign::attached(self.txn, sch)?
                {
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    let call = crate::ext::CallContext::new(self.txn, self.registry);
                    let source =
                        crate::foreign::attached_source(&call, &a, name)?.ok_or_else(|| {
                            Error::undefined_table(format!(
                                "relation \"{sch}.{name}\" does not exist"
                            ))
                            .with_hint(format!(
                                "{sch} is server {}'s schema {}: its tables are those it has",
                                a.server,
                                a.schema()
                            ))
                        })?;
                    return self.foreign_ref(source, &qual, columns);
                }
                let user = match schema.as_deref() {
                    _ if is_table && meant.is_some() => Some(self.table(&full)?),
                    None => None,
                    Some("public") => Some(self.table(name)?),
                    Some(s) if self.registry.schema(s).is_none() => Some(self.table(&full)?),
                    Some(_) => None,
                };
                let table = match user {
                    Some(t) => t,
                    None => match self.registry.view(schema.as_deref(), name) {
                        Some(_) if sample.is_some() => return Err(not_a_table()),
                        Some(view) => {
                            self.not_held(&qual, "a catalog view")?;
                            let mut scope = Scope {
                                cols: view
                                    .columns()
                                    .into_iter()
                                    .map(|(name, ty)| ScopeCol {
                                        table: Some(qual.clone()),
                                        name,
                                        ty: Some(ty),
                                        hidden: false,
                                        origin: None,
                                        denied: None,
                                        not_null: false,
                                    })
                                    .collect(),
                                star: Vec::new(),
                            };
                            rename_columns(&mut scope, &qual, columns)?;
                            return Ok(Bound {
                                plan: Plan::View { view: view.clone() },
                                scope,
                            });
                        }
                        None => {
                            let full = match schema {
                                Some(s) => format!("{s}.{name}"),
                                None => name.clone(),
                            };
                            let views: Vec<String> = self
                                .registry
                                .views()
                                .iter()
                                .map(|v| format!("{}.{}", v.schema(), v.name()))
                                .collect();
                            return Err(catalog::no_such_table(self.txn, &full, &views));
                        }
                    },
                };
                // A table read needs SELECT on it, or on some column of it
                // (each column read is checked on its own).
                if let Some(c) = &self.checker
                    && !c.has_any_column(self.txn, &table.name, crate::privileges::SELECT)?
                {
                    return Err(crate::privileges::denied(
                        crate::privileges::Kind::Table,
                        &table.name,
                        crate::privileges::SELECT,
                        None,
                    ));
                }
                let lock = self.locks.as_mut().and_then(|l| l.on(&qual));
                if lock.is_some() {
                    if crate::matview::is_view(&table) {
                        return Err(Error::wrong_object_type(format!(
                            "cannot lock rows in materialized view \"{}\"",
                            table.name
                        )));
                    }
                    // A read for a write to come needs the right to it.
                    if let Some(c) = &self.checker
                        && !c.has_any_column(self.txn, &table.name, crate::privileges::UPDATE)?
                    {
                        return Err(crate::privileges::denied(
                            crate::privileges::Kind::Table,
                            &table.name,
                            crate::privileges::UPDATE,
                            None,
                        ));
                    }
                }
                // A real-time continuous view: its rows, and its changed
                // buckets computed from its table — as its owner reads.
                if !self.realtime.contains(&table.id)
                    && let Some(query) = crate::matview::realtime(self.txn, &table)?
                {
                    if sample.is_some() {
                        return Err(not_a_table());
                    }
                    self.realtime.push(table.id);
                    let checker = self.checker.take();
                    let viewing = self.viewing.take();
                    let names: Vec<String> = if columns.is_empty() {
                        table.columns.iter().map(|c| c.name.clone()).collect()
                    } else {
                        columns.clone()
                    };
                    let bound = self.table_ref(&TableRef::Subquery {
                        query: Box::new(query),
                        alias: qual.clone(),
                        columns: names,
                    });
                    self.checker = checker;
                    self.viewing = viewing;
                    self.realtime.pop();
                    let mut bound = bound?;
                    self.viewed(&written, &table.name, &mut bound.scope, true);
                    return Ok(bound);
                }
                let mut scope = Scope {
                    cols: table
                        .columns
                        .iter()
                        .map(|c| ScopeCol {
                            table: Some(qual.clone()),
                            name: c.name.clone(),
                            ty: Some(c.ty),
                            hidden: false,
                            origin: Some((table.name.clone(), c.name.clone())),
                            denied: None,
                            not_null: !c.nullable,
                        })
                        .collect(),
                    star: Vec::new(),
                };
                self.viewed(&written, &table.name, &mut scope, !columns.is_empty());
                rename_columns(&mut scope, &qual, columns)?;
                // Its rows held: the keys are its columns, or a hidden one.
                let whole = lock.is_some()
                    && (table.primary_key.is_empty() || table.partition_by.is_some());
                if let Some((strength, wait)) = lock {
                    let key = if whole {
                        let name = self.lock_name();
                        scope.cols.push(hidden_key(name.clone()));
                        LockedKey::Whole(name)
                    } else {
                        LockedKey::Of(qual.clone())
                    };
                    let locks = self.locks.as_mut().expect("held by a clause");
                    if locks.held.iter().any(|h| {
                        matches!(&h.key, LockedKey::Of(n) if *n == qual)
                            && h.table.name == table.name
                    }) {
                        return Err(Error::duplicate_alias(format!(
                            "table name \"{qual}\" specified more than once"
                        )));
                    }
                    locks.items += 1;
                    locks.held.push(Locked {
                        table: table.clone(),
                        strength,
                        wait,
                        key,
                    });
                }
                // Row-level security: the rows its policies let through,
                // under a barrier.
                let applied = match &self.checker {
                    Some(_) => crate::policies::applied(
                        self.txn,
                        &table,
                        crate::policies::Command::Select,
                    )?,
                    None => None,
                };
                let mut policy = match &applied {
                    Some(a) => Some(self.policy_condition(&table, &a.using)?),
                    None => None,
                };
                // The past is read under today's policies as well: rows
                // closed to a role since stay so.
                if self.checker.is_some()
                    && crate::time_travel::in_the_past()
                    && !crate::access::current().superuser
                {
                    let now = crate::time_travel::present()?;
                    if let Some(t) = crate::time_travel::table_now(&*now, self.txn, &table.name)?
                        && let Some(a) =
                            crate::policies::applied(&*now, &t, crate::policies::Command::Select)?
                    {
                        let today = self.policy_condition(&table, &a.using).map_err(|e| {
                            Error::insufficient_privilege(format!(
                                "the row-level security policies of table \"{}\" cannot be \
                                 applied to it as it was: {}",
                                t.name, e.message
                            ))
                        })?;
                        policy = conjunction(policy.into_iter().chain([today]).collect());
                    }
                }
                // (Held, those it may update: PostgreSQL's rule.)
                if lock.is_some()
                    && self.checker.is_some()
                    && let Some(a) = crate::policies::applied(
                        self.txn,
                        &table,
                        crate::policies::Command::Update,
                    )?
                {
                    let update = self.policy_condition(&table, &a.using)?;
                    policy = conjunction(policy.into_iter().chain([update]).collect());
                }
                let secured = |table: Table| {
                    // `embedding.pending = skip`: rows with a pending
                    // vector left out (§M14.22 E4b).
                    let skip = crate::embedding::skip_condition(&table);
                    let (access, filter, estimate) = (Access::Full, None, None);
                    let scan = if whole {
                        Plan::Keyed {
                            table,
                            access,
                            filter,
                            estimate,
                        }
                    } else {
                        Plan::Scan {
                            table,
                            access,
                            filter,
                            estimate,
                        }
                    };
                    let scan = match skip {
                        Some(predicate) => Plan::Filter {
                            input: Box::new(scan),
                            predicate,
                        },
                        None => scan,
                    };
                    match &policy {
                        Some(policy) => Plan::Secure {
                            input: Box::new(scan),
                            policy: policy.clone(),
                        },
                        None => scan,
                    }
                };
                // A partitioned table: its partitions in turn, under its
                // policies.
                if let Some(spec) = table.partition_by.clone() {
                    let parts = crate::partition::partitions(self.txn, &table)?;
                    let plan = if parts.is_empty() {
                        Plan::Values {
                            rows: Vec::new(),
                            width: table.columns.len() + usize::from(whole),
                        }
                    } else {
                        Plan::Append {
                            guards: vec![None; parts.len()],
                            parts: parts
                                .iter()
                                .map(|p| {
                                    let (_, b) = p.partition_of.clone().expect("a partition");
                                    (b, p.name.clone())
                                })
                                .collect(),
                            inputs: parts.into_iter().map(secured).collect(),
                            spec,
                        }
                    };
                    let plan = self.sampled(plan, &table, sample.as_ref())?;
                    return Ok(Bound { plan, scope });
                }
                let plan = secured(table.clone());
                let plan = self.sampled(plan, &table, sample.as_ref())?;
                Ok(Bound { plan, scope })
            }
            TableRef::Subquery {
                query,
                alias,
                columns,
            } => {
                let lock = self.locks.as_mut().and_then(|l| {
                    let on = l.on(alias);
                    l.items += usize::from(on.is_some());
                    on
                });
                self.lock_within = lock.map(|(strength, wait)| ast::Locking {
                    strength,
                    of: Vec::new(),
                    wait,
                });
                self.lock_out.clear();
                let mut b = self.query(query)?;
                if lock.is_some()
                    && let Some(l) = &mut self.locks
                {
                    l.held.append(&mut self.lock_out);
                }
                for c in &mut b.scope.cols {
                    c.table = Some(alias.clone());
                }
                rename_columns(&mut b.scope, alias, columns)?;
                Ok(b)
            }
            TableRef::GraphCall(call) => self.graph_call(call),
            TableRef::GraphTable(gt) => {
                self.not_held(gt.alias.as_deref().unwrap_or("graph_table"), "a graph")?;
                // The query the patterns mean, bound as a subquery.
                let query = crate::graphs::rewrite(self.txn, gt)?;
                let alias = gt.alias.as_deref().unwrap_or("graph_table");
                let mut b = self.query(&query)?;
                for c in &mut b.scope.cols {
                    c.table = Some(alias.to_string());
                }
                rename_columns(&mut b.scope, alias, &gt.column_aliases)?;
                Ok(b)
            }
            TableRef::Join {
                left,
                right,
                kind,
                on,
                using,
                natural,
            } => {
                let items = |b: &Self| b.locks.as_ref().map_or(0, |l| l.items);
                let none = items(self);
                let l = self.table_ref(left)?;
                let lefts = items(self);
                let (r, lateral) = self.item_after(right, &l.scope)?;
                let rights = items(self);
                let nullable = match kind {
                    JoinKind::Left | JoinKind::AsOfLeft => rights > lefts,
                    JoinKind::Right => lefts > none,
                    JoinKind::Full => rights > none,
                    JoinKind::Inner | JoinKind::AsOf => false,
                };
                if nullable {
                    return Err(Error::feature(format!(
                        "{} cannot be applied to the nullable side of an outer join",
                        self.locks
                            .as_ref()
                            .and_then(|l| l.clauses.first())
                            .map_or("FOR UPDATE", |c| c.strength.sql())
                    )));
                }
                // (In the left side's order; one there twice on a side is
                // ambiguous, as in `USING`.)
                let common: Vec<String>;
                let using = if *natural {
                    let mut names: Vec<String> = Vec::new();
                    for c in l.scope.cols.iter().filter(|c| !c.hidden) {
                        let there = |r: &ScopeCol| !r.hidden && r.name == c.name;
                        if r.scope.cols.iter().any(there) && !names.contains(&c.name) {
                            names.push(c.name.clone());
                        }
                    }
                    common = names;
                    &common
                } else {
                    using
                };
                if matches!(kind, JoinKind::AsOf | JoinKind::AsOfLeft) {
                    if lateral {
                        return Err(Error::feature("an ASOF JOIN cannot be LATERAL"));
                    }
                    return self.asof_join(l, r, *kind == JoinKind::AsOfLeft, on.as_ref(), using);
                }
                // A lateral item runs for each left row: the left side is
                // the one kept whole (PostgreSQL's rule).
                if lateral && matches!(kind, JoinKind::Right | JoinKind::Full) {
                    return Err(Error::invalid_column_reference(
                        "the combining JOIN type must be INNER or LEFT for a LATERAL reference",
                    ));
                }
                // RIGHT JOIN = LEFT JOIN with the sides swapped, then the
                // columns put back in order.
                let (l, r, swapped) = if *kind == JoinKind::Right {
                    (r, l, true)
                } else {
                    (l, r, false)
                };
                let (lw, rw) = (l.scope.cols.len(), r.scope.cols.len());
                let jt = match kind {
                    JoinKind::Inner => JoinType::Inner,
                    JoinKind::Left | JoinKind::Right => JoinType::Left,
                    JoinKind::Full => JoinType::Full,
                    JoinKind::AsOf | JoinKind::AsOfLeft => unreachable!("bound above"),
                };
                let mut combined = l.scope.clone();
                combined.cols.extend(r.scope.cols.clone());
                combined.star.clear();
                let ordered =
                    !using.is_empty() || !l.scope.star.is_empty() || !r.scope.star.is_empty();
                let (of_l, of_r) = (l.scope.starred(), r.scope.starred());
                let mut lead = Vec::new();
                // The sides an outer join pads with NULLs.
                let padded = match jt {
                    JoinType::Left => lw..lw + rw,
                    JoinType::Full => 0..lw + rw,
                    _ => 0..0,
                };
                for c in &mut combined.cols[padded] {
                    c.not_null = false;
                }
                let mut merged = Vec::new();
                let cond = if !using.is_empty() {
                    let mut parts = Vec::new();
                    for col in using {
                        let li = l.scope.find(None, col)?.ok_or_else(|| Error::undefined_column(format!("column \"{col}\" specified in USING clause does not exist in left table")))?;
                        let ri = r.scope.find(None, col)?.ok_or_else(|| Error::undefined_column(format!("column \"{col}\" specified in USING clause does not exist in right table")))?;
                        self.read_column(&l.scope.cols[li])?;
                        self.read_column(&r.scope.cols[ri])?;
                        let (lt, rt) = (l.scope.cols[li].ty, r.scope.cols[ri].ty);
                        comparable(lt, rt)?;
                        require(lt.or(rt), &[Need::Equality], "JOIN USING")?;
                        parts.push(Expr::Binary(
                            BinaryOp::Eq,
                            Box::new(Expr::Column(li)),
                            Box::new(Expr::Column(lw + ri)),
                        ));
                        // The copy from the (possibly NULL-padded) inner
                        // side stays addressable by its table but leaves
                        // `*` and unqualified names.
                        combined.cols[lw + ri].hidden = true;
                        lead.push(li);
                        if jt == JoinType::Full {
                            // Both sides may be NULL-padded: the merged
                            // column is the first non-NULL of the two.
                            combined.cols[li].hidden = true;
                            merged.push((col.clone(), li, lw + ri, unify(lt, rt)?));
                        }
                    }
                    conjunction(parts)
                } else {
                    on.as_ref()
                        .map(|e| self.condition(e, &combined))
                        .transpose()?
                };
                let mut b = Bound {
                    plan: Plan::Join {
                        left: Box::new(l.plan),
                        right: Box::new(r.plan),
                        kind: jt,
                        on: cond,
                        algo: JoinAlgo::NestedLoop,
                    },
                    scope: combined,
                };
                if lateral {
                    b.plan = lateral_join(b.plan);
                }
                if !merged.is_empty() {
                    // FULL JOIN … USING: the merged columns first, then
                    // every input column (the USING copies hidden).
                    let mut exprs = Vec::new();
                    let mut cols = Vec::new();
                    for (name, li, ri, ty) in &merged {
                        let side = |i: usize| convert(Expr::Column(i), b.scope.cols[i].ty, *ty);
                        exprs.push(Expr::Call(
                            builtin::func(Func::Coalesce),
                            vec![side(*li), side(*ri)],
                        ));
                        cols.push(ScopeCol {
                            table: None,
                            name: name.clone(),
                            ty: *ty,
                            hidden: false,
                            origin: None,
                            denied: None,
                            not_null: false,
                        });
                    }
                    exprs.extend((0..lw + rw).map(Expr::Column));
                    cols.extend(b.scope.cols.iter().cloned());
                    b = Bound {
                        plan: Plan::Project {
                            input: Box::new(b.plan),
                            exprs,
                        },
                        scope: Scope::of(cols),
                    };
                }
                if swapped {
                    let exprs: Vec<Expr> = (rw..rw + lw).chain(0..rw).map(Expr::Column).collect();
                    let cols: Vec<ScopeCol> = exprs
                        .iter()
                        .map(|e| match e {
                            Expr::Column(i) => b.scope.cols[*i].clone(),
                            _ => unreachable!(),
                        })
                        .collect();
                    b = Bound {
                        plan: Plan::Project {
                            input: Box::new(b.plan),
                            exprs,
                        },
                        scope: Scope::of(cols),
                    };
                }
                if ordered {
                    // The merged ones, the left side's rest, the right's.
                    let n = merged.len();
                    let at_l = |c: usize| if swapped { rw + c } else { n + c };
                    let at_r = |c: usize| if swapped { c } else { n + lw + c };
                    let of_l = of_l.into_iter().map(at_l);
                    let of_r = of_r.into_iter().map(at_r);
                    let rest: Vec<usize> = match swapped {
                        true => of_r.chain(of_l).collect(),
                        false => of_l.chain(of_r).collect(),
                    };
                    let mut star: Vec<usize> = match n {
                        0 => lead.into_iter().map(at_l).collect(),
                        n => (0..n).collect(),
                    };
                    let led = star.len();
                    star.extend(rest);
                    let mut i = 0;
                    let first: Vec<usize> = star[..led].to_vec();
                    star.retain(|c| {
                        i += 1;
                        i <= led || !first.contains(c)
                    });
                    b.scope.star = star;
                }
                Ok(b)
            }
        }
    }

    // ---------------------------------------------------------------- SELECT

    fn select(
        &mut self,
        s: &ast::Select,
        order_by: &[ast::OrderItem],
        limit: Option<&ast::Expr>,
        offset: Option<&ast::Expr>,
        locking: &[ast::Locking],
        within: Option<ast::Locking>,
    ) -> Result<Bound> {
        let clauses: Vec<ast::Locking> = locking.iter().cloned().chain(within.clone()).collect();
        if let Some(l) = clauses.first() {
            self.lockable(s, order_by, l)?;
            self.locks = Some(Locks {
                clauses,
                found: Vec::new(),
                held: Vec::new(),
                items: 0,
            });
        }
        let from = self.from(&s.from);
        let locks = self.locks.take();
        let from = from?;
        let mut plan = from.plan;
        let mut scope = from.scope;
        // The rows held, with where their keys are.
        let mut held = Vec::new();
        if let Some(l) = locks {
            for c in &l.clauses {
                if let Some(n) = c.of.iter().find(|n| !l.found.contains(n)) {
                    return Err(Error::undefined_table(format!(
                        "relation \"{n}\" in {} clause not found in FROM clause",
                        c.strength.sql()
                    )));
                }
            }
            for h in l.held {
                let key = h.key.at(&h.table, &scope)?;
                held.push((h, key));
            }
        }
        // Held by the query around, which gives the keys on — but behind
        // a limit, whose rows are held here.
        let outward = within.is_some() && locking.is_empty() && limit.is_none() && offset.is_none();
        // The WHERE's condition, bound: a gap filling's range may come
        // from it (§M17 TS2).
        let mut where_bound = None;
        if let Some(w) = &s.filter {
            if contains_agg(self.registry, w) {
                return Err(Error::grouping(
                    "aggregate functions are not allowed in WHERE",
                ));
            }
            let predicate = self.condition(w, &scope)?;
            where_bound = Some(predicate.clone());
            plan = Plan::Filter {
                input: Box::new(plan),
                predicate,
            };
        }

        let grouped = !s.group_by.is_empty()
            || s.grouping_sets.is_some()
            || s.having.is_some()
            || s.items.iter().any(
                |i| matches!(i, SelectItem::Expr { expr, .. } if contains_agg(self.registry, expr)),
            )
            || order_by
                .iter()
                .any(|o| contains_agg(self.registry, &o.expr));
        let windowed = s
            .items
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_window(expr)))
            || order_by.iter().any(|o| contains_window(&o.expr));
        // Set-returning functions: `GROUP BY`'s run on the rows grouped,
        // the others on what the list is computed from.
        let is_set = |e: &ast::Expr| sets::contains_set(self, e);
        let with_sets = s
            .items
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if is_set(expr)))
            || order_by.iter().any(|o| is_set(&o.expr))
            || s.group_by.iter().chain(&s.distinct_on).any(is_set);
        let mut taken = Vec::new();
        let mut calls: Vec<sets::Set> = Vec::new();
        let (without, order_without);
        let (mut s, mut order_by) = (s, order_by);
        if with_sets {
            let mut s2 = s.clone();
            let mut o2 = order_by.to_vec();
            let mut keys = Vec::new();
            let mut below = Vec::new();
            for e in &mut s2.group_by {
                let mut key = self.group_item(e, &s.items, &scope)?.clone();
                if sets::contains_set(self, &key) {
                    sets::take(self, &mut key, &mut below, &[], true)?;
                    *e = key;
                }
            }
            if !below.is_empty() {
                self.set_types.push(Vec::new());
                let mut run = Vec::new();
                for t in &below {
                    let mut args = Vec::new();
                    for a in &t.args {
                        args.push(self.expr(a, &scope)?);
                    }
                    let (c, ty) = self.set_call(t, args)?;
                    self.set_types.last_mut().expect("pushed").push(ty);
                    run.push(c);
                }
                let types = self.set_types.pop().unwrap_or_default();
                let width = scope.cols.len();
                let mut columns: Vec<Expr> = (0..width)
                    .chain((0..run.len()).map(|i| sets::SET_MARK + i))
                    .map(Expr::Column)
                    .collect();
                let mut targets: Vec<&mut Expr> = columns.iter_mut().collect();
                plan = sets::expand(plan, run, &mut targets);
                plan = Plan::Project {
                    input: Box::new(plan),
                    exprs: columns,
                };
                for (i, (t, ty)) in below.iter().zip(types).enumerate() {
                    let c = ScopeCol {
                        table: Some(format!("\u{1}set{i}")),
                        name: t.name.clone(),
                        ty,
                        hidden: true,
                        origin: None,
                        denied: None,
                        not_null: false,
                    };
                    keys.push((
                        t.call.clone(),
                        ast::Expr::Column {
                            table: c.table.clone(),
                            name: c.name.clone(),
                        },
                    ));
                    scope.cols.push(c);
                }
                for e in &mut s2.group_by {
                    sets::place_keys(e, &keys);
                }
            }
            sets::take_items(self, &mut s2.items, &mut taken, &keys)?;
            for o in &mut o2 {
                sets::take(self, &mut o.expr, &mut taken, &keys, true)?;
            }
            for e in &mut s2.distinct_on {
                sets::take(self, e, &mut taken, &keys, true)?;
            }
            without = s2;
            order_without = o2;
            s = &without;
            order_by = &order_without;
        }
        let mut grouping = None;
        if grouped {
            let mut g = Grouping {
                from: scope.clone(),
                group: vec![],
                group_types: vec![],
                aggs: vec![],
                agg_types: vec![],
                sets: None,
            };
            for e in &s.group_by {
                // GROUP BY 1 / GROUP BY alias: select-list items.
                let resolved = self.group_item(e, &s.items, &scope)?;
                let (x, t) = self.expr(resolved, &scope)?;
                require(t, &[Need::Equality, Need::Hashing], "GROUP BY")?;
                g.group.push(x);
                g.group_types.push(t);
            }
            if let Some(sets) = &s.grouping_sets {
                g.group.push(crate::grouping_sets::MASK);
                g.group_types.push(Some(DataType::BigInt));
                g.sets = Some(sets.clone());
            }
            grouping = Some(g);
        }
        let mut windowing = Windowing {
            defs: s.windows.clone(),
            funcs: Vec::new(),
        };
        self.set_types.push(Vec::new());
        for t in &taken {
            let mut args = Vec::new();
            for a in &t.args {
                args.push(match &mut grouping {
                    _ if windowed => {
                        self.windowed_expr(a, &scope, &mut grouping, &mut windowing)?
                    }
                    Some(g) => self.grouped_expr(a, g)?,
                    None => self.expr(a, &scope)?,
                });
            }
            let (c, ty) = self.set_call(t, args)?;
            self.set_types.last_mut().expect("pushed").push(ty);
            calls.push(c);
        }

        // The select list.
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        for item in &s.items {
            // `database.schema.t.*`, which reads as a column's fields.
            let whole = match item {
                SelectItem::Fields(ast::Expr::Column {
                    table: Some(t),
                    name,
                }) => Some(format!("{t}{}{name}", crate::schemas::SEPARATOR))
                    .filter(|t| scope.has_table(t))
                    .map(SelectItem::QualifiedWildcard),
                _ => None,
            };
            let item = whole.as_ref().unwrap_or(item);
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    let only = match item {
                        SelectItem::QualifiedWildcard(t) => {
                            if !scope.has_table(t) {
                                return Err(Error::undefined_table(format!(
                                    "missing FROM-clause entry for table \"{t}\""
                                )));
                            }
                            Some(t.as_str())
                        }
                        _ => None,
                    };
                    if s.from.is_empty() {
                        return Err(Error::syntax(
                            "SELECT * with no tables specified is not valid",
                        ));
                    }
                    let order = match only {
                        Some(_) => (0..scope.cols.len()).collect(),
                        None => scope.starred(),
                    };
                    for i in order {
                        let c = &scope.cols[i];
                        // (A table's own column merged by `USING` is
                        // among its `t.*`.)
                        let there = match only {
                            Some(t) => c.of_table(t) && !c.unseen(),
                            None => !c.hidden,
                        };
                        if !there {
                            continue;
                        }
                        self.read_column(c)?;
                        let e = match &mut grouping {
                            Some(g) => self.grouped_column(g, i)?,
                            None => Expr::Column(i),
                        };
                        exprs.push(e);
                        cols.push(ScopeCol {
                            table: c.table.clone(),
                            name: c.name.clone(),
                            ty: c.ty,
                            hidden: false,
                            origin: None,
                            denied: None,
                            not_null: grouping.is_none() && c.not_null,
                        });
                    }
                }
                SelectItem::Fields(e) => {
                    let fields = self.fields_of(e, |b, e| match &mut grouping {
                        _ if windowed => b.windowed_expr(e, &scope, &mut grouping, &mut windowing),
                        Some(g) => b.grouped_expr(e, g),
                        None => b.expr(e, &scope),
                    })?;
                    for (x, name, ty) in fields {
                        exprs.push(x);
                        cols.push(ScopeCol {
                            table: None,
                            name,
                            ty: Some(ty),
                            hidden: false,
                            origin: None,
                            denied: None,
                            not_null: false,
                        });
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let (x, t) = match &mut grouping {
                        _ if windowed => {
                            self.windowed_expr(expr, &scope, &mut grouping, &mut windowing)?
                        }
                        Some(g) => self.grouped_expr(expr, g)?,
                        None => self.expr(expr, &scope)?,
                    };
                    let table = match expr {
                        ast::Expr::Column { .. } if alias.is_none() => match &x {
                            Expr::Column(i) if grouping.is_none() => scope.cols[*i].table.clone(),
                            _ => None,
                        },
                        _ => None,
                    };
                    // A grouped column is its key's (no grouping sets make
                    // NULL keys); `count` is never NULL.
                    let not_null = matches!(expr, ast::Expr::Function { name, .. } if name.eq_ignore_ascii_case("count"))
                        || match (&x, &grouping) {
                            (Expr::Column(i), None) => {
                                scope.cols.get(*i).is_some_and(|c| c.not_null)
                            }
                            (Expr::Column(i), Some(g)) => {
                                g.sets.is_none()
                                    && matches!(
                                        g.group.get(*i),
                                        Some(Expr::Column(j)) if g.from.cols.get(*j).is_some_and(|c| c.not_null)
                                    )
                            }
                            (Expr::Literal(v), _) => !v.is_null(),
                            _ => false,
                        };
                    exprs.push(x);
                    cols.push(ScopeCol {
                        table,
                        name: alias.clone().unwrap_or_else(|| default_name(expr)),
                        ty: t,
                        hidden: false,
                        origin: None,
                        denied: None,
                        not_null,
                    });
                }
            }
        }
        if outward {
            for (h, key) in std::mem::take(&mut held) {
                let mut names = Vec::new();
                for e in key {
                    let name = self.lock_name();
                    exprs.push(e);
                    cols.push(hidden_key(name.clone()));
                    names.push(name);
                }
                self.lock_out.push(Locked {
                    key: match h.key {
                        LockedKey::Whole(_) => LockedKey::Whole(names.remove(0)),
                        _ => LockedKey::Columns(names),
                    },
                    ..h
                });
            }
        }
        let visible = exprs.len();

        // HAVING, over the aggregate output.
        let mut having = None;
        if let (Some(h), Some(g)) = (&s.having, &mut grouping) {
            let (x, t) = self.grouped_expr(h, g)?;
            if t.is_some_and(|t| t != DataType::Bool) {
                return Err(Error::type_mismatch(
                    "argument of HAVING must be type boolean",
                ));
            }
            having = Some(x);
        }

        // ORDER BY: output columns by name or position, else expressions
        // over the input, carried as hidden extra columns.
        let mut keys = Vec::new();
        // DISTINCT ON's keys bound as ORDER BY's are (PostgreSQL's rule),
        // after them.
        let on_items: Vec<ast::OrderItem> = s
            .distinct_on
            .iter()
            .map(|e| ast::OrderItem {
                expr: e.clone(),
                desc: false,
                nulls_first: None,
                using: None,
            })
            .collect();
        for item in order_by.iter().chain(&on_items) {
            let nulls_first = item.nulls_first.unwrap_or(item.desc);
            // `x COLLATE name` sorts as `x USING name`.
            let (key, using) = match (&item.expr, &item.using) {
                (ast::Expr::Collate { expr, collation }, None) => {
                    (&**expr, Some(collation.as_str()))
                }
                (e, u) => (e, u.as_deref()),
            };
            let output = self.output_position(key, &Scope::of(cols.clone()))?;
            if let (Some(i), None) = (output, using) {
                self.require_order(cols[i].ty, "ORDER BY")?;
                keys.push(SortKey {
                    expr: Expr::Column(i),
                    desc: item.desc,
                    nulls_first,
                });
                continue;
            }
            let (x, t) = match (output, &mut grouping) {
                (Some(i), _) => (exprs[i].clone(), cols[i].ty),
                (None, _) if contains_window(key) => {
                    self.windowed_expr(key, &scope, &mut grouping, &mut windowing)?
                }
                (None, Some(g)) => self.grouped_expr(key, g)?,
                (None, None) => self.expr(key, &scope)?,
            };
            let x = self.sort_key(x, t, using)?;
            let i = match exprs.iter().position(|e| *e == x) {
                Some(i) => i,
                None => {
                    if s.distinct {
                        return Err(Error::feature(
                            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                        ));
                    }
                    exprs.push(x);
                    exprs.len() - 1
                }
            };
            keys.push(SortKey {
                expr: Expr::Column(i),
                desc: item.desc,
                nulls_first,
            });
        }
        let on = distinct_on_keys(&mut keys, order_by.len())?;
        self.set_types.pop();

        let mut filled = false;
        if let Some(g) = grouping {
            // A bucket by time_bucket_gapfill: its gaps filled (§M17 TS2).
            let gap = crate::gapfill::find(&g.group);
            if gap.is_some() && g.sets.is_some() {
                return Err(Error::feature(
                    "time_bucket_gapfill cannot be grouped by grouping sets",
                ));
            }
            let ngroup = g.group.len();
            plan = match &g.sets {
                Some(sets) => crate::grouping_sets::plan(plan, g.group, g.aggs, sets),
                None => Plan::Aggregate {
                    input: Box::new(plan),
                    group: g.group,
                    aggs: g.aggs,
                },
            };
            if let Some(h) = having {
                plan = Plan::Filter {
                    input: Box::new(plan),
                    predicate: h,
                };
            }
            if let Some((b, args)) = gap {
                let mut targets: Vec<&mut Expr> = exprs.iter_mut().collect();
                targets.extend(calls.iter_mut().flat_map(|c| &mut c.args));
                for f in &mut windowing.funcs {
                    targets.extend(f.exprs_mut());
                }
                plan = crate::gapfill::plan(
                    plan,
                    b,
                    ngroup,
                    &args,
                    where_bound.as_ref(),
                    &mut targets,
                )?;
                filled = true;
            }
        }
        if !filled
            && (exprs.iter().any(crate::gapfill::fills_in)
                || windowing
                    .funcs
                    .iter()
                    .any(|f| f.exprs().any(crate::gapfill::fills_in)))
        {
            return Err(Error::feature(
                "locf and interpolate are allowed only in a query grouped by time_bucket_gapfill",
            ));
        }
        // The order the windows leave their rows in: the last sort's.
        let mut ordered: Vec<SortKey> = Vec::new();
        if !windowing.funcs.is_empty() {
            // One window's functions at a time (in the order the windows
            // first appear), each window over its rows sorted by its
            // partition, then its order; the functions' columns follow
            // their input's.
            let funcs = windowing.funcs;
            let mut stages: Vec<Vec<usize>> = Vec::new();
            for (i, f) in funcs.iter().enumerate() {
                match stages.iter_mut().find(|st| {
                    let g = &funcs[st[0]];
                    g.partition == f.partition && g.order == f.order
                }) {
                    Some(st) => st.push(i),
                    None => stages.push(vec![i]),
                }
            }
            let base = plan.width();
            let mut column = vec![0; funcs.len()];
            for (k, &f) in stages.iter().flatten().enumerate() {
                column[f] = base + k;
            }
            for e in exprs
                .iter_mut()
                .chain(calls.iter_mut().flat_map(|c| &mut c.args))
            {
                e.walk_mut(&mut |x| {
                    if let Expr::Column(i) = x
                        && *i >= WINDOW_MARK
                    {
                        *i = column[*i - WINDOW_MARK];
                    }
                });
            }
            let mut funcs: Vec<Option<WindowFunc>> = funcs.into_iter().map(Some).collect();
            for st in stages {
                let stage: Vec<WindowFunc> = st.iter().filter_map(|&f| funcs[f].take()).collect();
                let mut keys: Vec<SortKey> = stage[0]
                    .partition
                    .iter()
                    .map(|p| SortKey {
                        expr: p.clone(),
                        desc: false,
                        nulls_first: false,
                    })
                    .collect();
                keys.extend(stage[0].order.iter().cloned());
                if !keys.is_empty() {
                    ordered = keys.clone();
                    plan = Plan::Sort {
                        input: Box::new(plan),
                        keys,
                    };
                }
                plan = Plan::Window {
                    input: Box::new(plan),
                    funcs: stage,
                };
            }
        }
        // An ORDER BY the last window's sort already gives (PostgreSQL
        // leaves it out too): no sort of its own.
        if !s.distinct
            && on.is_empty()
            && keys.len() <= ordered.len()
            && keys.iter().zip(&ordered).all(|(k, o)| {
                matches!(&k.expr, Expr::Column(i) if exprs.get(*i) == Some(&o.expr))
                    && k.desc == o.desc
                    && k.nulls_first == o.nulls_first
            })
        {
            keys.clear();
        }
        if !calls.is_empty() {
            // An order that is not of what the functions return: the rows
            // are sorted before they are multiplied, each one's in the
            // order the functions gave them.
            let of_sets = |e: &Expr| {
                e.columns()
                    .iter()
                    .any(|c| (sets::SET_MARK..WINDOW_MARK).contains(c))
            };
            let earlier: Option<Vec<SortKey>> = keys
                .iter()
                .map(|k| match &k.expr {
                    Expr::Column(i) if !of_sets(&exprs[*i]) => Some(SortKey {
                        expr: exprs[*i].clone(),
                        ..k.clone()
                    }),
                    _ => None,
                })
                .collect();
            if let Some(earlier) = earlier
                && !earlier.is_empty()
                && !s.distinct
                && on.is_empty()
            {
                plan = Plan::Sort {
                    input: Box::new(plan),
                    keys: earlier,
                };
                keys.clear();
            }
            let mut targets: Vec<&mut Expr> = exprs.iter_mut().collect();
            plan = sets::expand(plan, calls, &mut targets);
        }
        // The keys of the rows held: hidden columns too.
        let rows: Vec<crate::plan::LockRows> = held
            .into_iter()
            .map(|(h, key)| crate::plan::LockRows {
                key: key
                    .into_iter()
                    .map(|e| {
                        let i = exprs.iter().position(|x| *x == e).unwrap_or_else(|| {
                            exprs.push(e);
                            exprs.len() - 1
                        });
                        Expr::Column(i)
                    })
                    .collect(),
                whole: matches!(h.key, LockedKey::Whole(_)),
                table: h.table,
                strength: h.strength,
                wait: h.wait,
            })
            .collect();
        plan = Plan::Project {
            input: Box::new(plan),
            exprs,
        };
        if s.distinct {
            for c in &cols {
                require(c.ty, &[Need::Equality, Need::Hashing], "DISTINCT")?;
            }
            plan = Plan::Distinct {
                input: Box::new(plan),
            };
        }
        if !keys.is_empty() {
            plan = Plan::Sort {
                input: Box::new(plan),
                keys: keys.clone(),
            };
        }
        if !on.is_empty() {
            // Sorted by the keys first: each value's rows together, its
            // first numbered 1 and kept.
            let numbered = plan.width();
            plan = Plan::Filter {
                input: Box::new(Plan::Window {
                    input: Box::new(plan),
                    funcs: vec![WindowFunc {
                        func: WinFunc::RowNumber,
                        args: vec![],
                        partition: on.iter().map(|k| k.expr.clone()).collect(),
                        order: keys[on.len()..].to_vec(),
                        frame: WinFrame {
                            units: ast::FrameUnits::Rows,
                            start: WinBound::UnboundedPreceding,
                            end: WinBound::CurrentRow,
                            exclude: ast::FrameExclude::NoOthers,
                        },
                        ignore_nulls: false,
                    }],
                }),
                predicate: Expr::Binary(
                    BinaryOp::Eq,
                    Box::new(Expr::Column(numbered)),
                    Box::new(Expr::Literal(Value::Int(1))),
                ),
            };
        }
        let mut bound = self.limit(
            Bound {
                plan,
                scope: Scope::of(cols.clone()),
            },
            limit,
            offset,
        )?;
        if !rows.is_empty() {
            bound.plan = Plan::Lock {
                input: Box::new(bound.plan),
                rows,
            };
        }
        if bound.plan.width() > visible {
            bound.plan = Plan::Project {
                input: Box::new(bound.plan),
                exprs: (0..visible).map(Expr::Column).collect(),
            };
        }
        bound.scope = Scope::of(cols);
        Ok(bound)
    }

    /// Refuses a locking clause on a `SELECT` whose rows are not its
    /// tables' (PostgreSQL's rules and messages).
    fn lockable(
        &self,
        s: &ast::Select,
        order_by: &[ast::OrderItem],
        l: &ast::Locking,
    ) -> Result<()> {
        let exprs = || {
            s.items
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .chain(order_by.iter().map(|o| &o.expr))
        };
        let with = if s.distinct || !s.distinct_on.is_empty() {
            "DISTINCT clause"
        } else if !s.group_by.is_empty() || s.grouping_sets.is_some() {
            "GROUP BY clause"
        } else if s.having.is_some() {
            "HAVING clause"
        } else if exprs().any(|e| contains_agg(self.registry, e)) {
            "aggregate functions"
        } else if exprs().any(contains_window) {
            "window functions"
        } else if exprs().any(|e| sets::contains_set(self, e)) {
            "set-returning functions in the target list"
        } else {
            return Ok(());
        };
        Err(Error::feature(lock_not_allowed(l, with)))
    }

    /// A hidden key column's name, no other's.
    fn lock_name(&mut self) -> String {
        self.lock_names += 1;
        format!("\u{1}key{}", self.lock_names)
    }

    /// Refuses a locking clause that names the `FROM` item `name`, which
    /// is `what`: one that names none passes it by.
    fn not_held(&self, name: &str, what: &str) -> Result<()> {
        match self.locks.as_ref().and_then(|l| l.naming(name)) {
            Some(l) => Err(Error::feature(format!(
                "{} cannot be applied to {what}",
                l.strength.sql()
            ))),
            None => Ok(()),
        }
    }

    /// A graph algorithm's call (§M17 GR1): its vertex and edge tables'
    /// queries bound as the reader's, under a [`Plan::Graph`].
    fn graph_call(&mut self, call: &ast::GraphCall) -> Result<Bound> {
        use crate::graph_algo::{Algorithm, GraphRun};
        let algorithm = Algorithm::named(&call.function)
            .ok_or_else(|| Error::undefined_function(call.function.clone()))?;
        let g = crate::graphs::get(self.txn, &call.graph)?.ok_or_else(|| {
            Error::undefined_object(format!("property graph \"{}\" does not exist", call.graph))
        })?;
        use crate::graph_algo::{Col, Opt};
        let (mut vertices, mut edges, mut weight) = (None, None, None);
        let mut keyed: Vec<(String, &ast::Expr)> = Vec::new();
        let mut options: Vec<(String, Expr)> = Vec::new();
        let mut given: Vec<&str> = Vec::new();
        // A label's or property's name, a string: folded to lower case
        // unless in double quotes (as PostgreSQL reads a regclass).
        let name_of = |opt: &str, e: &ast::Expr| -> Result<String> {
            let ast::Expr::Literal(Value::Text(l)) = e else {
                return Err(Error::invalid_parameter(format!(
                    "{}'s {opt} is a name, a string",
                    call.function
                )));
            };
            Ok(
                match l.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
                    Some(q) => q.replace("\"\"", "\""),
                    None => l.to_lowercase(),
                },
            )
        };
        for (name, e) in &call.args {
            if given.contains(&name.as_str()) {
                return Err(Error::syntax(format!(
                    "{}'s option \"{name}\" is given twice",
                    call.function
                )));
            }
            given.push(name);
            let kind = algorithm
                .options()
                .iter()
                .find(|(o, _)| o == name)
                .map(|o| o.1);
            match (name.as_str(), kind) {
                ("vertices", _) => vertices = Some(name_of(name, e)?),
                ("edges", _) => edges = Some(name_of(name, e)?),
                (_, Some(Opt::Property)) => weight = Some(name_of(name, e)?),
                (_, Some(Opt::Key)) => keyed.push((name.clone(), e)),
                (_, Some(Opt::Number(_))) => {
                    let (x, t) = self.expr(e, &Scope::default())?;
                    if !matches!(
                        t,
                        None | Some(
                            DataType::SmallInt
                                | DataType::Integer
                                | DataType::BigInt
                                | DataType::Float
                                | DataType::Real
                                | DataType::Numeric
                        )
                    ) {
                        return Err(Error::type_mismatch(format!(
                            "{}'s {name} is a number",
                            call.function
                        )));
                    }
                    options.push((name.clone(), x));
                }
                (_, None) => {
                    return Err(Error::invalid_parameter(format!(
                        "{} takes no option \"{name}\"",
                        call.function
                    )));
                }
            }
        }
        if let Some(r) = algorithm.required().iter().find(|r| !given.contains(r)) {
            return Err(Error::invalid_parameter(format!(
                "{} needs its {r} (`{r} => …`)",
                call.function
            )));
        }
        let (vin, ein) = crate::graphs::algorithm_inputs(
            &g,
            vertices.as_deref(),
            edges.as_deref(),
            weight.as_deref(),
        )?;
        let mut inputs = Vec::new();
        let mut key_types = Vec::new();
        let mut vs = Vec::new();
        for (sql, vi) in vin {
            let b = self.query(&parse_query(&sql)?)?;
            key_types.push((vi.key == 1).then(|| b.scope.cols[0].ty).flatten());
            inputs.push(b.plan);
            vs.push(vi);
        }
        let mut es = Vec::new();
        for (sql, ei) in ein {
            inputs.push(self.query(&parse_query(&sql)?)?.plan);
            es.push(ei);
        }
        let key_ty = match key_types.first() {
            Some(Some(t)) if key_types.iter().all(|k| *k == Some(*t)) => Some(*t),
            _ => None,
        };
        // A vertex named by its key's value: of a vertex table's one key
        // column, converted to it.
        let one_key = key_types.iter().flatten().next().copied();
        for (name, e) in keyed {
            let (x, t) = self.expr(e, &Scope::default())?;
            let x = match one_key {
                Some(k) if t != Some(k) => Expr::Cast(Box::new(x), k),
                _ => x,
            };
            options.push((name, x));
        }
        let alias = call.alias.clone().unwrap_or_else(|| call.function.clone());
        let col = |name: &str, ty| ScopeCol {
            table: Some(alias.clone()),
            name: name.into(),
            ty: Some(ty),
            hidden: false,
            origin: None,
            denied: None,
            not_null: false,
        };
        let cols = algorithm
            .columns()
            .into_iter()
            .map(|(n, c)| {
                col(
                    n,
                    match c {
                        Col::Element => DataType::Text,
                        Col::Key => key_ty.unwrap_or(DataType::Text),
                        Col::Float => DataType::Float,
                        Col::BigInt => DataType::BigInt,
                    },
                )
            })
            .collect();
        let mut scope = Scope::of(cols);
        rename_columns(&mut scope, &alias, &call.columns)?;
        Ok(Bound {
            plan: Plan::Graph {
                inputs,
                run: Box::new(GraphRun {
                    algorithm,
                    graph: g.name,
                    options,
                    vertices: vs,
                    edges: es,
                    key_text: key_ty.is_none(),
                }),
            },
            scope,
        })
    }

    /// `l ASOF [LEFT] JOIN r ON … | USING (…)` (§M17 TS3).
    fn asof_join(
        &mut self,
        l: Bound,
        r: Bound,
        outer: bool,
        on: Option<&ast::Expr>,
        using: &[String],
    ) -> Result<Bound> {
        let (lw, rw) = (l.scope.cols.len(), r.scope.cols.len());
        let mut combined = l.scope.clone();
        combined.cols.extend(r.scope.cols.clone());
        if outer {
            for c in &mut combined.cols[lw..lw + rw] {
                c.not_null = false;
            }
        }
        let cond = if !using.is_empty() {
            let mut parts = Vec::new();
            for (n, col) in using.iter().enumerate() {
                let li = l.scope.find(None, col)?.ok_or_else(|| {
                    Error::undefined_column(format!(
                        "column \"{col}\" specified in USING clause does not exist in left table"
                    ))
                })?;
                let ri = r.scope.find(None, col)?.ok_or_else(|| {
                    Error::undefined_column(format!(
                        "column \"{col}\" specified in USING clause does not exist in right table"
                    ))
                })?;
                self.read_column(&l.scope.cols[li])?;
                self.read_column(&r.scope.cols[ri])?;
                comparable(l.scope.cols[li].ty, r.scope.cols[ri].ty)?;
                // The last column is the time: the latest at or before.
                let op = if n + 1 == using.len() {
                    BinaryOp::GtEq
                } else {
                    BinaryOp::Eq
                };
                parts.push(Expr::Binary(
                    op,
                    Box::new(Expr::Column(li)),
                    Box::new(Expr::Column(lw + ri)),
                ));
                combined.cols[lw + ri].hidden = true;
            }
            conjunction(parts)
        } else {
            on.map(|e| self.condition(e, &combined)).transpose()?
        };
        let Some(cond) = cond else {
            return Err(Error::syntax("an ASOF JOIN takes ON or USING"));
        };
        let join = crate::asof::AsOfJoin::from_condition(cond, lw, outer)?;
        Ok(Bound {
            plan: Plan::AsOf {
                left: Box::new(l.plan),
                right: Box::new(r.plan),
                join: Box::new(join),
            },
            scope: combined,
        })
    }

    /// `GROUP BY` items that are positions or aliases of the select list —
    /// a bare name an alias only when no column of the `FROM` has it, as
    /// in SQL-92 and PostgreSQL (its `findTargetlistEntrySQL92`).
    fn group_item<'e>(
        &self,
        e: &'e ast::Expr,
        items: &'e [SelectItem],
        scope: &Scope,
    ) -> Result<&'e ast::Expr> {
        let exprs: Vec<(&ast::Expr, Option<&String>)> = items
            .iter()
            .filter_map(|i| match i {
                SelectItem::Expr { expr, alias } => Some((expr, alias.as_ref())),
                _ => None,
            })
            .collect();
        Ok(match as_column(e) {
            ast::Expr::Literal(Value::Int(n)) => {
                let n = *n;
                if n < 1 || n as usize > exprs.len() {
                    return Err(Error::undefined_column(format!(
                        "GROUP BY position {n} is not in select list"
                    )));
                }
                exprs[n as usize - 1].0
            }
            ast::Expr::Column { table: None, name }
                if !scope.cols.iter().any(|c| c.name == *name) =>
            {
                exprs
                    .iter()
                    .find(|(_, a)| a.is_some_and(|a| a == name))
                    .map_or(e, |(x, _)| x)
            }
            _ => e,
        })
    }

    fn grouped_column(&mut self, g: &mut Grouping, i: usize) -> Result<Expr> {
        match g.group.iter().position(|x| *x == Expr::Column(i)) {
            Some(gi) => Ok(Expr::Column(gi)),
            None => Err(not_grouped(g, i)),
        }
    }

    /// An ordered-set aggregate's call, `name(args) WITHIN GROUP (ORDER BY
    /// x)`: the aggregate called with `[x, args…, descending]`
    /// ([`crate::ext::Aggregate::ordered_set`]).
    /// `GROUPING(k, …)`: a bit per argument, set when the row's grouping
    /// set leaves that key out (0 without grouping sets).
    fn grouping_call(&mut self, args: &[ast::Expr], g: &mut Grouping) -> Result<Typed> {
        let n = g.group.len() - usize::from(g.sets.is_some());
        if args.is_empty() || args.len() > 31 {
            return Err(Error::undefined_function(
                "GROUPING takes 1 to 31 grouping expressions",
            ));
        }
        let from = g.from.clone();
        let mut keys = Vec::new();
        for a in args {
            if contains_agg(self.registry, a) {
                return Err(Error::grouping(
                    "arguments to GROUPING must be grouping expressions of the associated query level",
                ));
            }
            let (x, _) = self.expr(a, &from)?;
            match g.group[..n].iter().position(|y| *y == x) {
                Some(k) => keys.push(k),
                None => {
                    return Err(Error::grouping(
                        "arguments to GROUPING must be grouping expressions of the associated query level",
                    ));
                }
            }
        }
        Ok(match g.sets {
            Some(_) => (
                crate::grouping_sets::grouping_call(g.group.len() - 1, &keys),
                Some(DataType::Integer),
            ),
            None => (Expr::Literal(Value::Int(0)), Some(DataType::Integer)),
        })
    }

    /// An aggregate's `FILTER (WHERE c)`: `c` bound by `bind`, a boolean
    /// with no aggregate or window call in it (as PostgreSQL's).
    fn filter_condition(
        &mut self,
        c: &ast::Expr,
        bind: impl FnOnce(&mut Self) -> Result<Typed>,
    ) -> Result<Expr> {
        if contains_agg(self.registry, c) {
            return Err(Error::grouping(
                "aggregate functions are not allowed in FILTER",
            ));
        }
        if contains_window(c) {
            return Err(Error::windowing(
                "window functions are not allowed in FILTER",
            ));
        }
        let (x, t) = bind(self)?;
        expect(t, DataType::Bool, "FILTER")?;
        Ok(x)
    }

    fn ordered_set_call(
        &mut self,
        name: &str,
        func: crate::ext::AggRef,
        args: &[ast::Expr],
        order_by: &[ast::OrderItem],
        filter: Option<&ast::Expr>,
        g: &mut Grouping,
    ) -> Result<Typed> {
        let from = g.from.clone();
        let [o] = order_by else {
            return Err(Error::undefined_function(format!(
                "function {name} WITHIN GROUP of {} values does not exist",
                order_by.len()
            ))
            .with_hint(format!("{name} orders one value.")));
        };
        if o.using.is_some() || matches!(o.expr, ast::Expr::Collate { .. }) {
            return Err(Error::feature(format!(
                "COLLATE and USING are not implemented for {name}"
            )));
        }
        let mut bound = Vec::with_capacity(args.len() + 2);
        for a in std::iter::once(&o.expr).chain(args) {
            if contains_agg(self.registry, a) {
                return Err(Error::grouping("aggregate function calls cannot be nested"));
            }
            bound.push(self.expr(a, &from)?);
        }
        bound.push((Expr::Literal(Value::Bool(o.desc)), Some(DataType::Bool)));
        if !func.arity().contains(&bound.len()) {
            return Err(Error::undefined_function(format!(
                "function {name} with {} direct arguments does not exist",
                args.len()
            ))
            .with_hint(match func.arity().start() - 2 {
                1 => format!("{name} takes one direct argument."),
                n => format!("{name} takes {n} direct arguments."),
            }));
        }
        let sig = func.resolve(&arg_info(&bound))?;
        let (args, common) = self.apply_signature(name, sig.args, bound)?;
        let ty = match sig.returns {
            Returns::Type(t) => t,
            Returns::Common => common,
            Returns::Constant(_) => {
                return Err(Error::internal(format!(
                    "aggregate {name} resolved to a constant"
                )));
            }
        };
        let ctx = crate::expr::Ctx::new(self.txn, self.registry, &[]);
        let env = crate::exec::env(&[], &ctx, None);
        let direct: Vec<Option<Value>> = args[1..args.len() - 1]
            .iter()
            .map(|a| {
                crate::optimizer::constant(a)
                    .then(|| a.eval(&env).ok())
                    .flatten()
            })
            .collect();
        func.check_direct(&direct)?;
        let cond = match filter {
            Some(c) => Some(self.filter_condition(c, |me| me.expr(c, &from))?),
            None => None,
        };
        let (func, args) = with_filter(func, args, cond);
        let agg = Agg {
            func,
            args,
            distinct: false,
            order: Vec::new(),
        };
        let slot = match g.aggs.iter().position(|a| *a == agg) {
            Some(j) => j,
            None => {
                g.aggs.push(agg);
                g.agg_types.push(ty);
                g.aggs.len() - 1
            }
        };
        Ok((Expr::Column(g.group.len() + slot), ty))
    }

    /// Binds an expression over a grouped input: aggregate calls become
    /// aggregate outputs, grouped expressions group outputs, and any other
    /// column reference is an error.
    fn grouped_expr(&mut self, e: &ast::Expr, g: &mut Grouping) -> Result<Typed> {
        use ast::Expr as A;
        if let A::Window { .. } = e {
            return Err(Error::windowing("window functions are not allowed here"));
        }
        if sets::referred(e).is_some() {
            return self.expr(e, &Scope::default());
        }
        if let A::Function { name, args, .. } = e
            && is_grouping(self.registry, name)
        {
            return self.grouping_call(args, g);
        }
        if let A::Function {
            name,
            args,
            distinct,
            star,
            order_by,
            within_group,
            filter,
        } = e
            && let Some(func) = self.registry.aggregate(name).cloned()
        {
            self.execute(name)?;
            if func.ordered_set() != *within_group {
                return Err(Error::wrong_object_type(if *within_group {
                    format!(
                        "{name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP"
                    )
                } else {
                    format!("WITHIN GROUP is required for ordered-set aggregate {name}")
                }));
            }
            if *within_group {
                return self.ordered_set_call(name, func, args, order_by, filter.as_deref(), g);
            }
            let from = g.from.clone();
            let mut order = Vec::new();
            for o in order_by {
                if contains_agg(self.registry, &o.expr) {
                    return Err(Error::grouping("aggregate function calls cannot be nested"));
                }
                let (key, using) = match (&o.expr, &o.using) {
                    (ast::Expr::Collate { expr, collation }, None) => {
                        (&**expr, Some(collation.as_str()))
                    }
                    (e, u) => (e, u.as_deref()),
                };
                let (x, t) = self.expr(key, &from)?;
                let x = self.sort_key(x, t, using)?;
                order.push(SortKey {
                    expr: x,
                    desc: o.desc,
                    nulls_first: o.nulls_first.unwrap_or(o.desc),
                });
            }
            let shape_ok = if *star {
                args.is_empty() && func.accepts_star()
            } else {
                func.arity().contains(&args.len())
            };
            if !shape_ok {
                return Err(Error::undefined_function(format!(
                    "function {name} with {} arguments does not exist",
                    args.len()
                )));
            }
            let mut bound = Vec::new();
            for a in args {
                if contains_agg(self.registry, a) {
                    return Err(Error::grouping("aggregate function calls cannot be nested"));
                }
                let (x, t) = self.expr(a, &from)?;
                if *distinct {
                    require(t, &[Need::Equality, Need::Hashing], "DISTINCT")?;
                }
                bound.push((x, t));
            }
            // A type's own aggregate of the name (`avg` of vectors).
            let func = match bound.first().and_then(|b| b.1) {
                Some(DataType::Ext(t)) => t
                    .imp()
                    .aggregate(name)
                    .map(crate::ext::AggRef::new)
                    .unwrap_or(func),
                _ => func,
            };
            let sig = func.resolve(&arg_info(&bound))?;
            let (args, common) = self.apply_signature(name, sig.args, bound)?;
            let ty = match sig.returns {
                Returns::Type(t) => t,
                Returns::Common => common,
                Returns::Constant(_) => {
                    return Err(Error::internal(format!(
                        "aggregate {name} resolved to a constant"
                    )));
                }
            };
            let cond = match filter {
                Some(c) => Some(self.filter_condition(c, |me| me.expr(c, &from))?),
                None => None,
            };
            let (func, args) = with_filter(func, args, cond);
            let agg = Agg {
                func,
                args,
                distinct: *distinct,
                order,
            };
            let slot = match g.aggs.iter().position(|a| *a == agg) {
                Some(j) => j,
                None => {
                    g.aggs.push(agg);
                    g.agg_types.push(ty);
                    g.aggs.len() - 1
                }
            };
            return Ok((Expr::Column(g.group.len() + slot), ty));
        }
        if !contains_agg(self.registry, e) {
            let from = g.from.clone();
            let (x, t) = self.expr(e, &from)?;
            if let Some(gi) = g.group.iter().position(|y| *y == x) {
                return Ok((Expr::Column(gi), g.group_types[gi]));
            }
            if x.has_subquery() {
                // Its correlated subqueries read the group's row.
                return regrouped(g, &x).map(|x| (x, t));
            }
            let cols = x.columns();
            if cols.is_empty() {
                return Ok((x, t)); // constants, parameters, outer references
            }
            if let (A::Column { .. }, Expr::Call(row, fields)) = (e, &x) {
                let mut grouped = Vec::with_capacity(fields.len());
                for f in fields {
                    grouped.push(match f {
                        Expr::Column(i) => self.grouped_column(g, *i)?,
                        f => f.clone(),
                    });
                }
                return Ok((Expr::Call(row.clone(), grouped), t));
            }
            if let A::Column { .. } | A::Variable { .. } = e {
                return self.grouped_column(g, cols[0]).map(|x| (x, t));
            }
        }
        // `x IN (query)` over groups: `x` a group's key or aggregate, the
        // query bound as everywhere else (`expr_with` would hand the whole
        // of it back here, never its parts).
        if let A::InSubquery {
            expr,
            query,
            negated,
        } = e
        {
            let from = g.from.clone();
            if let A::Row(fields) = &**expr {
                let (_, s, _) = self.subquery(query, &from)?;
                if s.cols.len() != fields.len() {
                    return Err(Error::syntax(if s.cols.len() > fields.len() {
                        "subquery has too many columns"
                    } else {
                        "subquery has too few columns"
                    }));
                }
                let x = crate::rows::in_subquery(fields, query, *negated);
                return self.grouped_expr(&x, g);
            }
            // The operand holds an aggregate (else bound above).
            let x = self.grouped_expr(expr, g)?;
            let (mut x, t) = self.in_subquery(x, query, *negated, &from)?;
            if let Expr::Subquery(s) = &mut x
                && s.correlated
            {
                let p = regrouped_plan(g, &s.plan)?;
                s.plan = p;
            }
            return Ok((x, t));
        }
        // Rebuild from grouped parts.
        let mut sub = |p: &ast::Expr, me: &mut Self| me.grouped_expr(p, g);
        self.expr_with(e, &mut sub)
    }

    /// An expression of a select list or `ORDER BY` that may call window
    /// functions: each call becomes its column (numbered from
    /// [`WINDOW_MARK`]), the rest bound over the grouped or plain input.
    fn windowed_expr(
        &mut self,
        e: &ast::Expr,
        scope: &Scope,
        g: &mut Option<Grouping>,
        w: &mut Windowing,
    ) -> Result<Typed> {
        match e {
            ast::Expr::Window {
                func,
                over,
                ignore_nulls,
            } => self.window_call(func, over, *ignore_nulls, scope, g, w),
            ast::Expr::Function { name, .. }
                if contains_window(e) && self.registry.aggregate(name).is_some() =>
            {
                Err(Error::grouping(
                    "aggregate function calls cannot contain window function calls",
                ))
            }
            _ if contains_window(e) => {
                let mut sub = |p: &ast::Expr, me: &mut Self| me.windowed_expr(p, scope, g, w);
                self.expr_with(e, &mut sub)
            }
            _ => self.base_expr(e, scope, g),
        }
    }

    /// An expression over a window's input: the grouping's output when
    /// there is one, else the `FROM` rows.
    fn base_expr(
        &mut self,
        e: &ast::Expr,
        scope: &Scope,
        g: &mut Option<Grouping>,
    ) -> Result<Typed> {
        if contains_window(e) {
            return Err(Error::windowing("window function calls cannot be nested"));
        }
        match g {
            Some(g) => self.grouped_expr(e, g),
            None => self.expr(e, scope),
        }
    }

    /// The window `over` names or writes out, its named bases resolved.
    fn window_spec(&self, over: &ast::Over, w: &Windowing) -> Result<ast::WindowSpec> {
        let named = |name: &str| -> Result<ast::WindowSpec> {
            w.defs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, d)| d.clone())
                .ok_or_else(|| Error::undefined_object(format!("window \"{name}\" does not exist")))
        };
        let mut spec = match over {
            ast::Over::Named(n) => named(n)?,
            ast::Over::Spec(s) => s.clone(),
        };
        // `(base …)`: the base's partition, its order unless one is given;
        // a base with a frame cannot be refined.
        for _ in 0..w.defs.len() + 1 {
            let Some(name) = spec.base.take() else {
                return Ok(spec);
            };
            let base = named(&name)?;
            if !spec.partition.is_empty() {
                return Err(Error::windowing(format!(
                    "cannot override PARTITION BY clause of window \"{name}\""
                )));
            }
            if !spec.order.is_empty() && !base.order.is_empty() {
                return Err(Error::windowing(format!(
                    "cannot override ORDER BY clause of window \"{name}\""
                )));
            }
            if base.frame.is_some() {
                return Err(Error::windowing(format!(
                    "cannot copy window \"{name}\" because it has a frame clause"
                )));
            }
            spec.partition = base.partition;
            if spec.order.is_empty() {
                spec.order = base.order;
            }
            spec.base = base.base;
        }
        Err(Error::windowing("windows refer to each other in a cycle"))
    }

    /// A window function call: bound, added to `w`, its column returned.
    fn window_call(
        &mut self,
        func: &ast::Expr,
        over: &ast::Over,
        ignore_nulls: bool,
        scope: &Scope,
        g: &mut Option<Grouping>,
        w: &mut Windowing,
    ) -> Result<Typed> {
        let ast::Expr::Function {
            name,
            args,
            distinct,
            star,
            order_by,
            within_group,
            filter,
        } = func
        else {
            return Err(Error::syntax("OVER follows a function call"));
        };
        if *within_group
            || self
                .registry
                .aggregate(name)
                .is_some_and(|a| a.ordered_set())
        {
            return Err(Error::feature(format!(
                "OVER is not supported for ordered-set aggregate {name}"
            )));
        }
        if *distinct {
            return Err(Error::feature(
                "DISTINCT is not implemented for window functions",
            ));
        }
        if !order_by.is_empty() {
            return Err(Error::feature(
                "aggregate ORDER BY is not implemented for window functions",
            ));
        }
        let spec = self.window_spec(over, w)?;
        let mut partition = Vec::new();
        for p in &spec.partition {
            let (x, t) = self.base_expr(p, scope, g)?;
            require(t, &[Need::Equality, Need::Hashing], "PARTITION BY")?;
            partition.push(x);
        }
        let mut order = Vec::new();
        let mut order_types = Vec::new();
        for o in &spec.order {
            let (key, using) = match (&o.expr, &o.using) {
                (ast::Expr::Collate { expr, collation }, None) => {
                    (&**expr, Some(collation.as_str()))
                }
                (e, u) => (e, u.as_deref()),
            };
            let (x, t) = self.base_expr(key, scope, g)?;
            let x = self.sort_key(x, t, using)?;
            order_types.push(t);
            order.push(SortKey {
                expr: x,
                desc: o.desc,
                nulls_first: o.nulls_first.unwrap_or(o.desc),
            });
        }
        let frame = self.window_frame(spec.frame.as_ref(), &order, &order_types, scope)?;
        let mut bound = Vec::new();
        for a in args {
            bound.push(self.base_expr(a, scope, g)?);
        }
        let (func, args, ty) = if let Some(wf) = window_only(name) {
            if *star {
                return Err(Error::undefined_function(format!(
                    "function {name}(*) does not exist"
                )));
            }
            let arity = match wf {
                WinFunc::Ntile => 1..=1,
                WinFunc::Lag | WinFunc::Lead => 1..=3,
                WinFunc::FirstValue | WinFunc::LastValue => 1..=1,
                WinFunc::NthValue => 2..=2,
                _ => 0..=0,
            };
            if !arity.contains(&bound.len()) {
                return Err(Error::undefined_function(format!(
                    "function {name} with {} arguments does not exist",
                    bound.len()
                )));
            }
            let int = |me: &mut Self, (x, t): Typed, what: &str| -> Result<Expr> {
                if t.is_some_and(|t| !t.is_integer()) {
                    return Err(Error::undefined_function(format!(
                        "function {name}({what}) does not exist: its {what} must be an integer"
                    )));
                }
                let (_, (x, t)) = me.coerce(Some(DataType::BigInt), x, t)?;
                Ok(convert(x, t, Some(DataType::BigInt)))
            };
            match wf {
                WinFunc::Ntile => {
                    let n = int(self, bound.remove(0), "bucket count")?;
                    (wf, vec![n], Some(DataType::BigInt))
                }
                WinFunc::NthValue => {
                    let n = int(self, bound.remove(1), "position")?;
                    let (x, t) = bound.remove(0);
                    (wf, vec![x, n], t)
                }
                WinFunc::Lag | WinFunc::Lead => {
                    let mut it = bound.into_iter();
                    let value = it.next().expect("one argument");
                    let offset = match it.next() {
                        Some(o) => int(self, o, "offset")?,
                        None => Expr::Literal(Value::Int(1)),
                    };
                    let default = it.next();
                    let (x, d, t) = match default {
                        Some(d) => {
                            let mut items = vec![value, d];
                            let t = self.unify_items(&mut items)?;
                            let d = items.pop().expect("two").0;
                            (items.pop().expect("one").0, d, t)
                        }
                        None => (value.0, Expr::Literal(Value::Null), value.1),
                    };
                    (wf, vec![x, offset, d], t)
                }
                WinFunc::FirstValue | WinFunc::LastValue => {
                    let (x, t) = bound.remove(0);
                    (wf, vec![x], t)
                }
                WinFunc::PercentRank | WinFunc::CumeDist => (wf, vec![], Some(DataType::Float)),
                _ => (wf, vec![], Some(DataType::BigInt)),
            }
        } else if let Some(agg) = self.registry.aggregate(name).cloned() {
            self.execute(name)?;
            let shape_ok = if *star {
                args.is_empty() && agg.accepts_star()
            } else {
                agg.arity().contains(&args.len())
            };
            if !shape_ok {
                return Err(Error::undefined_function(format!(
                    "function {name} with {} arguments does not exist",
                    args.len()
                )));
            }
            let agg = match bound.first().and_then(|b| b.1) {
                Some(DataType::Ext(t)) => t
                    .imp()
                    .aggregate(name)
                    .map(crate::ext::AggRef::new)
                    .unwrap_or(agg),
                _ => agg,
            };
            let sig = agg.resolve(&arg_info(&bound))?;
            let (args, common) = self.apply_signature(name, sig.args, bound)?;
            let ty = match sig.returns {
                Returns::Type(t) => t,
                Returns::Common => common,
                Returns::Constant(_) => {
                    return Err(Error::internal(format!(
                        "aggregate {name} resolved to a constant"
                    )));
                }
            };
            let cond = match filter {
                Some(c) => Some(self.filter_condition(c, |me| me.base_expr(c, scope, g))?),
                None => None,
            };
            let (agg, args) = with_filter(agg, args, cond);
            (WinFunc::Agg(agg), args, ty)
        } else {
            return Err(Error::wrong_object_type(format!(
                "OVER specified, but {name} is not a window function nor an aggregate function"
            )));
        };
        if ignore_nulls
            && !matches!(
                func,
                WinFunc::Lag
                    | WinFunc::Lead
                    | WinFunc::FirstValue
                    | WinFunc::LastValue
                    | WinFunc::NthValue
            )
        {
            return Err(Error::syntax(format!(
                "IGNORE NULLS is not allowed for {name}: only lag, lead, first_value, \
                 last_value and nth_value take it"
            )));
        }
        w.funcs.push(WindowFunc {
            func,
            args,
            partition,
            order,
            frame,
            ignore_nulls,
        });
        Ok((Expr::Column(WINDOW_MARK + w.funcs.len() - 1), ty))
    }

    /// A window's frame, checked as PostgreSQL checks it; without a frame
    /// clause, from the partition's start to the row's last peer (all of
    /// the partition when it is not ordered).
    fn window_frame(
        &mut self,
        frame: Option<&ast::Frame>,
        order: &[SortKey],
        order_types: &[Option<DataType>],
        scope: &Scope,
    ) -> Result<WinFrame> {
        use ast::{FrameBound as F, FrameUnits as U};
        let Some(f) = frame else {
            return Ok(WinFrame {
                units: U::Range,
                start: WinBound::UnboundedPreceding,
                end: if order.is_empty() {
                    WinBound::UnboundedFollowing
                } else {
                    WinBound::CurrentRow
                },
                exclude: ast::FrameExclude::NoOthers,
            });
        };
        if matches!(f.start, F::UnboundedFollowing) {
            return Err(Error::windowing(
                "frame start cannot be UNBOUNDED FOLLOWING",
            ));
        }
        if matches!(f.end, F::UnboundedPreceding) {
            return Err(Error::windowing("frame end cannot be UNBOUNDED PRECEDING"));
        }
        match (&f.start, &f.end) {
            (F::CurrentRow, F::Preceding(_)) => {
                return Err(Error::windowing(
                    "frame starting from current row cannot have preceding rows",
                ));
            }
            (F::Following(_), F::Preceding(_) | F::CurrentRow) => {
                return Err(Error::windowing(
                    "frame starting from following row cannot have preceding rows",
                ));
            }
            _ => {}
        }
        if f.units == U::Groups && order.is_empty() {
            return Err(Error::windowing("GROUPS mode requires an ORDER BY clause"));
        }
        let offsets = matches!(f.start, F::Preceding(_) | F::Following(_))
            || matches!(f.end, F::Preceding(_) | F::Following(_));
        if f.units == U::Range && offsets {
            if order.len() != 1 {
                return Err(Error::windowing(
                    "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
                ));
            }
            let t = order_types[0];
            if t.is_some_and(|t| !t.is_number() && !t.is_temporal()) {
                return Err(Error::feature(format!(
                    "RANGE with offset PRECEDING/FOLLOWING is not supported for column type {}",
                    t.unwrap()
                )));
            }
        }
        let units_name = match f.units {
            U::Rows => "ROWS",
            U::Range => "RANGE",
            U::Groups => "GROUPS",
        };
        let mut bound = |b: &F| -> Result<WinBound> {
            let offset = |me: &mut Self, x: &ast::Expr| -> Result<Expr> {
                let (x, t) = me.expr(x, scope)?;
                if !x.columns().is_empty() {
                    return Err(Error::invalid_column_reference(format!(
                        "argument of {units_name} must not contain variables"
                    )));
                }
                if f.units == U::Range {
                    return Ok(x);
                }
                if t.is_some_and(|t| !t.is_integer()) {
                    return Err(Error::type_mismatch(format!(
                        "argument of {units_name} must be type bigint, not type {}",
                        t.unwrap()
                    )));
                }
                let (_, (x, t)) = me.coerce(Some(DataType::BigInt), x, t)?;
                Ok(convert(x, t, Some(DataType::BigInt)))
            };
            Ok(match b {
                F::UnboundedPreceding => WinBound::UnboundedPreceding,
                F::Preceding(x) => WinBound::Preceding(offset(self, x)?),
                F::CurrentRow => WinBound::CurrentRow,
                F::Following(x) => WinBound::Following(offset(self, x)?),
                F::UnboundedFollowing => WinBound::UnboundedFollowing,
            })
        };
        let start = bound(&f.start)?;
        let end = bound(&f.end)?;
        Ok(WinFrame {
            units: f.units,
            start,
            end,
            exclude: f.exclude,
        })
    }

    // ----------------------------------------------------------- expressions

    /// Binds a boolean condition.
    pub fn condition(&mut self, e: &ast::Expr, scope: &Scope) -> Result<Expr> {
        self.condition_of("WHERE", e, scope)
    }

    /// The same, of the clause `of`.
    pub fn condition_of(&mut self, of: &str, e: &ast::Expr, scope: &Scope) -> Result<Expr> {
        let (x, t) = self.expr(e, scope)?;
        if let Expr::Param(n) = x {
            self.note_param(n, Some(DataType::Bool));
        } else if t.is_some_and(|t| t != DataType::Bool) {
            return Err(Error::type_mismatch(format!(
                "argument of {of} must be type boolean, not type {}",
                t.unwrap()
            )));
        }
        Ok(x)
    }

    /// Binds an expression against `scope` (and the enclosing scopes).
    pub fn expr(&mut self, e: &ast::Expr, scope: &Scope) -> Result<Typed> {
        // A parameter of an expanded function's query: its argument,
        // bound where the call is (seeing only what the call sees).
        if let ast::Expr::Param(n) = e
            && let Some(args) = self.expansions.last()
        {
            let arg = args
                .get(n - 1)
                .cloned()
                .ok_or_else(|| Error::internal("a parameter beyond an expansion's arguments"))?;
            let these = self.expansions.pop();
            let r = self.expr(&arg, &Scope::default());
            self.expansions.extend(these);
            return r;
        }
        // `v <=> embed($q)`: the query embedded by `v`'s model.
        if let ast::Expr::Operator { op, left, right } = e {
            let l = self.embed_by_column(left, right, scope)?;
            let r = self.embed_by_column(right, left, scope)?;
            if l.is_some() || r.is_some() {
                let e = ast::Expr::Operator {
                    op: op.clone(),
                    left: Box::new(l.unwrap_or_else(|| (**left).clone())),
                    right: Box::new(r.unwrap_or_else(|| (**right).clone())),
                };
                return self.expr(&e, scope);
            }
        }
        let mut sub = |p: &ast::Expr, me: &mut Self| me.expr(p, scope);
        if let Some(i) = sets::referred(e)
            && let Some(ty) = self.set_types.last().and_then(|t| t.get(i))
        {
            return Ok((Expr::Column(sets::SET_MARK + i), *ty));
        }
        if let ast::Expr::Column { table, name } = e {
            return self.column(table.as_deref(), name, scope);
        }
        if let ast::Expr::Variable {
            column,
            place,
            conflict,
        } = e
        {
            return self.variable(column, place, *conflict, scope);
        }
        // What a `MERGE` did, in its `RETURNING`.
        if let ast::Expr::Function { name, args, .. } = e
            && name == "merge_action"
            && args.is_empty()
        {
            return match scope.find(Some(crate::joined::ACTION), "merge_action")? {
                Some(c) => Ok((Expr::Column(c), Some(DataType::Text))),
                None => Err(Error::syntax(
                    "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command",
                )),
            };
        }
        if let ast::Expr::Function { name, .. } = e
            && self.registry.aggregate(name).is_some()
        {
            return Err(Error::grouping(format!(
                "aggregate function {name} is not allowed here"
            )));
        }
        if let ast::Expr::Window { .. } = e {
            return Err(Error::windowing("window functions are not allowed here"));
        }
        if let Some(r) = self.subquery_expr(e, scope)? {
            return Ok(r);
        }
        self.expr_with(e, &mut sub)
    }

    /// `call`, an `embed(text)` without a model, beside `other`, a column
    /// generated by an embedding: the call with that column's model and
    /// `'query'` (PLAN.md §M14.22 E4b).
    fn embed_by_column(
        &self,
        call: &ast::Expr,
        other: &ast::Expr,
        scope: &Scope,
    ) -> Result<Option<ast::Expr>> {
        let (
            ast::Expr::Function {
                name,
                args,
                distinct,
                star,
                order_by,
                within_group,
                filter,
            },
            ast::Expr::Column { table, name: col },
        ) = (call, other)
        else {
            return Ok(None);
        };
        if name != "embed" || args.len() != 1 {
            return Ok(None);
        }
        let Some(i) = scope.find(table.as_deref(), col)? else {
            return Ok(None);
        };
        let Some((t, c)) = &scope.cols[i].origin else {
            return Ok(None);
        };
        let Some(t) = catalog::get_table(self.txn, t)? else {
            return Ok(None);
        };
        let Some(model) = t
            .column(c)
            .and_then(|c| t.columns[c].generated.as_ref())
            .and_then(|g| g.model())
        else {
            return Ok(None);
        };
        let mut args = args.clone();
        args.push(ast::Expr::Literal(Value::Text(model.into())));
        args.push(ast::Expr::Literal(Value::Text("query".into())));
        Ok(Some(ast::Expr::Function {
            name: name.clone(),
            args,
            distinct: *distinct,
            star: *star,
            order_by: order_by.clone(),
            within_group: *within_group,
            filter: filter.clone(),
        }))
    }

    /// The last thing read is no table's column.
    fn unread_origin(&self) {
        self.last_origin.replace(None);
    }

    /// A name of a statement of PL/pgSQL: its variable's value, or the
    /// column of that name.
    fn variable(
        &mut self,
        column: &ast::Expr,
        place: &crate::parser::Place,
        conflict: crate::plpgsql::Conflict,
        scope: &Scope,
    ) -> Result<Typed> {
        use crate::plpgsql::Conflict;
        let ast::Expr::Column { table, name } = column else {
            return Err(Error::internal("a variable's name is no column's"));
        };
        let (table, name) = (table.as_deref(), name.as_str());
        if conflict != Conflict::Variable || place.is_err() {
            let mut there = scope.find(table, name)?.is_some();
            for s in &self.outer {
                there = there || s.find(table, name)?.is_some();
            }
            if there && conflict == Conflict::Refused && place.is_ok() {
                let written = match table {
                    Some(t) => format!("{t}.{name}"),
                    None => name.to_string(),
                };
                return Err(Error::ambiguous_column(format!(
                    "column reference \"{written}\" is ambiguous"
                ))
                .with_detail("It could refer to either a PL/pgSQL variable or a table column."));
            }
            if there {
                return self.column(table, name, scope);
            }
        }
        match place {
            Ok(i) => {
                self.unread_origin();
                Ok((Expr::Param(*i), self.params.get(*i).copied().flatten()))
            }
            Err(e) => Err((**e).clone()),
        }
    }

    /// The whole row of the table or alias `name`, a record: what its name
    /// means where no column has it.
    fn whole_row(&self, name: &str, scope: &Scope) -> Result<Option<Typed>> {
        let has = |s: &Scope| s.cols.iter().any(|c| !c.hidden && c.of_table(name));
        let there = std::iter::once((0, scope))
            .chain(self.outer.iter().rev().enumerate().map(|(d, s)| (d + 1, s)))
            .find(|(_, s)| has(s));
        let Some((depth, s)) = there else {
            return Ok(None);
        };
        let (mut fields, mut names) = (Vec::new(), Vec::new());
        for (index, c) in s.cols.iter().enumerate() {
            if c.hidden || !c.of_table(name) {
                continue;
            }
            self.read_column(c)?;
            fields.push(match depth {
                0 => Expr::Column(index),
                depth => Expr::Outer { depth, index },
            });
            names.push(crate::composites::Attribute {
                name: c.name.clone(),
                ty: c.ty.unwrap_or(DataType::Text),
                max_len: None,
                numeric: None,
            });
        }
        let row = crate::rows::whole(fields, names);
        Ok(Some((row, Some(DataType::Record))))
    }

    /// Whether `t` is a table or alias of `scope` or one around it.
    fn any_scope(&self, scope: &Scope, t: &str) -> bool {
        scope.has_table(t) || self.outer.iter().any(|s| s.has_table(t))
    }

    fn column(&mut self, table: Option<&str>, name: &str, scope: &Scope) -> Result<Typed> {
        if let Some(i) = scope.find(table, name)? {
            self.read_column(&scope.cols[i])?;
            return Ok((Expr::Column(i), scope.cols[i].ty));
        }
        for (d, s) in self.outer.iter().rev().enumerate() {
            if let Some(i) = s.find(table, name)? {
                self.read_column(&s.cols[i])?;
                return Ok((
                    Expr::Outer {
                        depth: d + 1,
                        index: i,
                    },
                    s.cols[i].ty,
                ));
            }
        }
        // An argument of the routine whose body this is: after any column.
        if let Some((i, ty)) = crate::routines::frame().and_then(|f| f.argument(table, name)) {
            self.unread_origin();
            return Ok((Expr::Param(i), Some(ty)));
        }
        if table.is_none()
            && let Some(row) = self.whole_row(name, scope)?
        {
            return Ok(row);
        }
        // `schema.t.column.field`, which the parser cannot tell from
        // `database.schema.t.column`.
        if let Some(((s, t), c)) = table
            .and_then(|t| t.rsplit_once(crate::schemas::SEPARATOR))
            .and_then(|(t, c)| Some((t.split_once(crate::schemas::SEPARATOR)?, c)))
            && !self.any_scope(scope, table.unwrap_or_default())
        {
            let base = ast::Expr::Column {
                table: Some(format!("{s}{}{t}", crate::schemas::SEPARATOR)),
                name: c.to_string(),
            };
            let field = ast::Expr::Field {
                expr: Box::new(base),
                field: name.to_string(),
            };
            return self.expr(&field, scope);
        }
        // The names that are there, for the hint.
        let visible = |of: Option<&str>| -> Vec<&str> {
            let mut v: Vec<&str> = std::iter::once(scope)
                .chain(self.outer.iter())
                .flat_map(|s| s.cols.iter())
                .filter(|c| !c.hidden && of.is_none_or(|t| c.of_table(t)))
                .map(|c| c.name.as_str())
                .collect();
            v.dedup();
            v
        };
        if let Some(t) = table {
            if !scope.has_table(t) && !self.outer.iter().any(|s| s.has_table(t)) {
                let mut tables: Vec<&str> = std::iter::once(scope)
                    .chain(self.outer.iter())
                    .flat_map(|s| s.cols.iter())
                    .filter_map(|c| c.table.as_deref().map(crate::schemas::plain))
                    .collect();
                tables.dedup();
                let e =
                    Error::undefined_table(format!("missing FROM-clause entry for table \"{t}\""));
                if self.unseen.iter().any(|s| s.has_table(t)) {
                    return Err(e.with_hint(format!(
                        "\"{t}\" is a FROM item before this one: to read it, mark this subquery with LATERAL"
                    )));
                }
                return Err(
                    match crate::hint::names("table or alias", t, &tables, None) {
                        Some(h) => e.with_hint(h),
                        None => e,
                    },
                );
            }
            let e = Error::undefined_column(format!("column {t}.{name} does not exist"));
            return Err(
                match crate::hint::names("column", name, &visible(Some(t)), None) {
                    Some(h) => e.with_hint(h),
                    None => e,
                },
            );
        }
        let e = Error::undefined_column(format!("column \"{name}\" does not exist"));
        Err(
            match crate::hint::names("column", name, &visible(None), None) {
                Some(h) => e.with_hint(h),
                None => e,
            },
        )
    }

    /// The routine `CALL name(args)` means and its arguments' values.
    pub fn procedure(
        &mut self,
        name: &str,
        args: &[ast::Expr],
    ) -> Result<(std::sync::Arc<crate::routines::Routine>, Vec<Expr>)> {
        let (given, values) = stored::given(args)?;
        let mut bound = Vec::new();
        for a in values {
            bound.push(self.expr(a, &Scope::default())?);
        }
        let kind = crate::routines::RoutineKind::Procedure;
        let (r, args) = self.stored_call(kind, name, &given, bound)?;
        Ok((r, args.into_iter().map(|(x, _)| x).collect()))
    }

    fn subquery(&mut self, q: &ast::Query, scope: &Scope) -> Result<(Plan, Scope, bool)> {
        self.outer.push(scope.clone());
        let r = self.query(q);
        self.outer.pop();
        let b = r?;
        let correlated = b.plan.outer_depth() > 0;
        Ok((
            crate::optimizer::optimize(b.plan, self.txn),
            b.scope,
            correlated,
        ))
    }

    fn subquery_expr(&mut self, e: &ast::Expr, scope: &Scope) -> Result<Option<Typed>> {
        use ast::Expr as A;
        Ok(Some(match e {
            A::Exists { query, negated } => {
                let (plan, _, correlated) = self.subquery(query, scope)?;
                let x = Expr::Subquery(Box::new(SubPlan::new(SubKind::Exists, plan, correlated)));
                (
                    if *negated {
                        Expr::Unary(UnaryOp::Not, Box::new(x))
                    } else {
                        x
                    },
                    Some(DataType::Bool),
                )
            }
            A::ArraySubquery(query) => {
                let (plan, s, correlated) = self.subquery(query, scope)?;
                if s.cols.len() != 1 {
                    return Err(Error::syntax("subquery must return only one column"));
                }
                let ty = s.cols[0]
                    .ty
                    .unwrap_or(DataType::Text)
                    .array_of()
                    .ok_or_else(|| Error::feature("arrays of arrays are not supported"))?;
                (
                    Expr::Subquery(Box::new(SubPlan::new(SubKind::Array, plan, correlated))),
                    Some(ty),
                )
            }
            A::Subquery(query) => {
                let (plan, s, correlated) = self.subquery(query, scope)?;
                if s.cols.len() != 1 {
                    return Err(Error::syntax("subquery must return only one column"));
                }
                (
                    Expr::Subquery(Box::new(SubPlan::new(SubKind::Scalar, plan, correlated))),
                    s.cols[0].ty,
                )
            }
            A::InSubquery {
                expr,
                query,
                negated,
            } => {
                if let A::Row(fields) = &**expr {
                    // As many columns as fields (bound here to count them).
                    let (_, s, _) = self.subquery(query, scope)?;
                    if s.cols.len() != fields.len() {
                        return Err(Error::syntax(if s.cols.len() > fields.len() {
                            "subquery has too many columns"
                        } else {
                            "subquery has too few columns"
                        }));
                    }
                    let x = crate::rows::in_subquery(fields, query, *negated);
                    return Ok(Some(self.expr(&x, scope)?));
                }
                let x = self.expr(expr, scope)?;
                self.in_subquery(x, query, *negated, scope)?
            }
            _ => return Ok(None),
        }))
    }

    /// `x IN (query)`, its operand `x` bound already: over the rows of a
    /// query, or over its groups (where `x` is a group's key or aggregate).
    fn in_subquery(
        &mut self,
        (x, xt): Typed,
        query: &ast::Query,
        negated: bool,
        scope: &Scope,
    ) -> Result<Typed> {
        let (plan, s, correlated) = self.subquery(query, scope)?;
        if s.cols.len() != 1 {
            return Err(Error::syntax("subquery has too many columns"));
        }
        comparable(xt, s.cols[0].ty)?;
        require(xt.or(s.cols[0].ty), &[Need::Equality], "IN")?;
        Ok((
            Expr::Subquery(Box::new(SubPlan::new(
                SubKind::In(Box::new(x), negated),
                plan,
                correlated,
            ))),
            Some(DataType::Bool),
        ))
    }

    /// The structural part of binding: children through `sub`.
    fn expr_with(
        &mut self,
        e: &ast::Expr,
        sub: &mut dyn FnMut(&ast::Expr, &mut Self) -> Result<Typed>,
    ) -> Result<Typed> {
        use ast::Expr as A;
        if let Some(x) = crate::rows::expand(e)? {
            return self.expr_with(&x, sub);
        }
        Ok(match e {
            A::Literal(v) => (Expr::Literal(v.clone()), literal_type(v)),
            A::Row(fields) => {
                let mut bound = Vec::with_capacity(fields.len());
                for f in fields {
                    if let A::Function { name, args, .. } = f
                        && name == crate::rows::FIELDS
                    {
                        let of = self.fields_of(&args[0], |b, e| sub(e, b))?;
                        bound.extend(of.into_iter().map(|(x, _, _)| x));
                        continue;
                    }
                    bound.push(sub(f, self)?.0);
                }
                (crate::rows::record(bound), Some(DataType::Record))
            }
            A::Column { .. }
            | A::Variable { .. }
            | A::Exists { .. }
            | A::Subquery(_)
            | A::InSubquery { .. }
            | A::ArraySubquery(_)
            | A::Window { .. } => sub(e, self)?,
            A::Array(items) => {
                let mut bound = Vec::new();
                for i in items {
                    bound.push(sub(i, self)?);
                }
                let ty = self.unify_items(&mut bound)?.unwrap_or(DataType::Text);
                let ty = ty
                    .array_of()
                    .ok_or_else(|| Error::feature("arrays of arrays are not supported"))?;
                (
                    Expr::Array(bound.into_iter().map(|(x, _)| x).collect()),
                    Some(ty),
                )
            }
            A::Subscript { expr, index } => {
                let (a, at) = sub(expr, self)?;
                let (i, it) = sub(index, self)?;
                let i = self.subscript(i, it)?;
                let element = at.map(elements_of).transpose()?.flatten();
                (Expr::Subscript(Box::new(a), Box::new(i)), element)
            }
            A::Slice { expr, lower, upper } => {
                let (a, at) = sub(expr, self)?;
                if let Some(t) = at {
                    elements_of(t)?;
                }
                let mut bound = |x: &Option<Box<ast::Expr>>| -> Result<Option<Box<Expr>>> {
                    x.as_deref()
                        .map(|x| {
                            let (i, it) = sub(x, self)?;
                            Ok(Box::new(self.subscript(i, it)?))
                        })
                        .transpose()
                };
                let (lo, hi) = (bound(lower)?, bound(upper)?);
                (Expr::Slice(Box::new(a), lo, hi), at)
            }
            A::WithElement { expr, index, value } => {
                let (a, at) = sub(expr, self)?;
                let (i, it) = sub(index, self)?;
                let i = self.subscript(i, it)?;
                let element = at.map(elements_of).transpose()?.flatten();
                let (v, vt) = sub(value, self)?;
                let (v, (_, vt)) = self.coerce(element, v, vt)?;
                // Stored as the element type (`2.5` into a vector: a real).
                let v = match (element, vt) {
                    (Some(e), Some(t)) if e != t => Expr::Cast(Box::new(v), e),
                    _ => v,
                };
                (Expr::WithElement(Box::new(a), Box::new(i), Box::new(v)), at)
            }
            A::Field { expr, field } => {
                let (x, t) = sub(expr, self)?;
                if let Some(f) = crate::routines::record_fields(self.txn, &x, t)
                    && let Some(i) = f.iter().position(|a| a.name == *field)
                {
                    return Ok((crate::composites::field(x, i), Some(f[i].ty)));
                }
                let (i, _, a) = crate::composites::attribute(self.txn, t, field)?;
                (crate::composites::field(x, i), Some(a.ty))
            }
            A::WithField { expr, field, value } => {
                let (x, t) = sub(expr, self)?;
                let (i, n, a) = crate::composites::attribute(self.txn, t, field)?;
                let (v, vt) = sub(value, self)?;
                let (v, (_, vt)) = self.coerce(Some(a.ty), v, vt)?;
                let v = convert(v, vt, Some(a.ty));
                // (The column's own cast makes it fit the attribute.)
                (crate::composites::with_field(x, i, n, v), t)
            }
            A::AnyAll {
                left,
                op,
                right,
                all,
            } => {
                let (l, lt) = sub(left, self)?;
                let (r, rt) = sub(right, self)?;
                // An untyped array takes the left side's array type.
                let want = lt.and_then(DataType::array_of);
                let (r, (_, rt)) = self.coerce(want, r, rt)?;
                if rt.is_some_and(|t| t.element().is_none()) {
                    return Err(Error::type_mismatch(format!(
                        "op ANY/ALL (array) requires array on right side, not {}",
                        rt.unwrap()
                    )));
                }
                let et = rt.and_then(DataType::element);
                let (l, (_, lt)) = self.coerce(et, l, lt)?;
                if !matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::NotEq
                        | BinaryOp::Lt
                        | BinaryOp::LtEq
                        | BinaryOp::Gt
                        | BinaryOp::GtEq
                        | BinaryOp::Match
                        | BinaryOp::NotMatch
                        | BinaryOp::IMatch
                        | BinaryOp::NotIMatch
                ) {
                    return Err(Error::type_mismatch(
                        "op ANY/ALL (array) requires an operator yielding boolean",
                    ));
                }
                comparable(lt, et)?;
                let need = if matches!(op, BinaryOp::Eq | BinaryOp::NotEq) {
                    Need::Equality
                } else {
                    Need::Ordering
                };
                require(lt.or(et), &[need], op.symbol())?;
                (
                    Expr::AnyAll {
                        left: Box::new(l),
                        op: *op,
                        right: Box::new(r),
                        all: *all,
                    },
                    Some(DataType::Bool),
                )
            }
            A::Default => {
                return Err(Error::syntax("DEFAULT is not allowed in this context"));
            }
            A::Param(n) => {
                self.note_param(n - 1, None);
                (Expr::Param(n - 1), self.params[n - 1])
            }
            A::Unary { op, expr } => {
                let (x, t) = sub(expr, self)?;
                match op {
                    UnaryOp::Not => {
                        expect(t, DataType::Bool, "NOT")?;
                        (Expr::Unary(UnaryOp::Not, Box::new(x)), Some(DataType::Bool))
                    }
                    UnaryOp::BitNot => {
                        if let Some(t) = t.filter(|t| !t.is_integer()) {
                            return Err(Error::undefined_function(format!(
                                "operator does not exist: ~ {t}"
                            )));
                        }
                        (Expr::Unary(UnaryOp::BitNot, Box::new(x)), t)
                    }
                    _ => {
                        if t.is_some_and(|t| !t.is_number() && t != DataType::Interval) {
                            return Err(Error::undefined_function(format!(
                                "operator does not exist: -{}",
                                t.unwrap()
                            )));
                        }
                        (narrow(Expr::Unary(*op, Box::new(x)), t), t)
                    }
                }
            }
            A::Binary { op, left, right } => {
                let (l, lt) = sub(left, self)?;
                let (r, rt) = sub(right, self)?;
                let comparison = matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::NotEq
                        | BinaryOp::Lt
                        | BinaryOp::LtEq
                        | BinaryOp::Gt
                        | BinaryOp::GtEq
                );
                match (comparison, collation(left).or(collation(right))) {
                    (true, Some(name)) => {
                        // Compared in a text ordering: as their mappings.
                        let (l, lt) = self.coerce(Some(DataType::Text), l, lt)?.1;
                        let (r, rt) = self.coerce(Some(DataType::Text), r, rt)?.1;
                        match self.ordering(lt.or(rt), name)? {
                            OrderingUse::Native => self.binary(*op, l, lt, r, rt)?,
                            OrderingUse::Mapped { mapping, result } => {
                                let (ml, mr) = (apply(&mapping, &l), apply(&mapping, &r));
                                self.binary(*op, ml, result, mr, result)?
                            }
                        }
                    }
                    _ => self.binary(*op, l, lt, r, rt)?,
                }
            }
            A::Operator { op, left, right } => {
                self.last_origin.replace(None);
                let (l, lt) = sub(left, self)?;
                let origin = match l {
                    Expr::Column(_) => self.last_origin.take(),
                    _ => None,
                };
                let (r, rt) = sub(right, self)?;
                // An untyped right side takes the type of the operator's
                // right operand when the left's type has it only for other
                // types (`doc -> 'k'`: text), as PostgreSQL's `unknown`
                // prefers text; else an untyped side takes the other
                // side's type.
                let untyped =
                    matches!(r, Expr::Param(_) | Expr::Literal(Value::Null)) || is_text_literal(&r);
                let (l, lt, r, rt) = match lt
                    .filter(|_| untyped)
                    .and_then(|a| self.registry.operand_for(op, a))
                {
                    Some(want) => {
                        let (r, rt) = self.coerce(Some(want), r, rt)?.1;
                        (l, lt, r, rt)
                    }
                    None => {
                        let (l, lt) = self.coerce(rt, l, lt)?.1;
                        let (r, rt) = self.coerce(lt, r, rt)?.1;
                        (l, lt, r, rt)
                    }
                };
                let (mut e, ty) = self.operator(op, (l, lt), (r, rt))?;
                // An index on the left column may say what the operator
                // means there (a text index's analyzer for `@@`).
                if let Some((table, column)) = &origin
                    && let Some(v) = self.index_operand(table, column, op)?
                    && let Expr::Call(f, args) = &mut e
                    && f.arity().contains(&(args.len() + 1))
                {
                    args.push(Expr::Literal(v));
                }
                self.operator_origin.replace(origin);
                (e, ty)
            }
            A::Collate { expr, collation } => {
                // The value itself; its comparisons and sorts use the
                // ordering (above, and in ORDER BY).
                let (x, t) = sub(expr, self)?;
                if t.is_some_and(|t| t != DataType::Text) {
                    return Err(Error::type_mismatch(format!(
                        "collations are not supported by type {}",
                        t.unwrap()
                    )));
                }
                self.ordering(Some(DataType::Text), collation)?;
                (x, t)
            }
            A::IsNull { expr, negated } => {
                let (x, t) = sub(expr, self)?;
                let e = match t {
                    Some(DataType::Composite(_) | DataType::Record) => {
                        crate::composites::is_null(x, *negated)
                    }
                    _ => Expr::IsNull(Box::new(x), *negated),
                };
                (e, Some(DataType::Bool))
            }
            A::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let (x, xt) = sub(expr, self)?;
                let (lo, lot) = sub(low, self)?;
                let (hi, hit) = sub(high, self)?;
                let (ge, _) = self.binary(BinaryOp::GtEq, x.clone(), xt, lo, lot)?;
                let (le, _) = self.binary(BinaryOp::LtEq, x, xt, hi, hit)?;
                let both = Expr::Binary(BinaryOp::And, Box::new(ge), Box::new(le));
                (
                    if *negated {
                        Expr::Unary(UnaryOp::Not, Box::new(both))
                    } else {
                        both
                    },
                    Some(DataType::Bool),
                )
            }
            A::InList {
                expr,
                list,
                negated,
            } => {
                let (x, xt) = sub(expr, self)?;
                let mut items = Vec::new();
                for item in list {
                    let (i, it) = sub(item, self)?;
                    let (_, i) = self.coerce(xt, i, it)?;
                    comparable(xt, i.1)?;
                    require(xt.or(i.1), &[Need::Equality], "IN")?;
                    items.push(i.0);
                }
                (
                    Expr::InList(Box::new(x), items, *negated),
                    Some(DataType::Bool),
                )
            }
            A::Like {
                expr,
                pattern,
                negated,
                case_insensitive,
            } => {
                let (x, xt) = sub(expr, self)?;
                let (p, pt) = sub(pattern, self)?;
                let (x, _) = self.text_operand(x, xt, "LIKE")?;
                let (p, _) = self.text_operand(p, pt, "LIKE")?;
                (
                    Expr::Like {
                        expr: Box::new(x),
                        pattern: Box::new(p),
                        negated: *negated,
                        case_insensitive: *case_insensitive,
                    },
                    Some(DataType::Bool),
                )
            }
            A::Case {
                operand,
                whens,
                otherwise,
            } => {
                let op = operand.as_ref().map(|o| sub(o, self)).transpose()?;
                let mut conds = Vec::new();
                let mut results = Vec::new();
                for (w, t) in whens {
                    let (wx, wt) = sub(w, self)?;
                    let wx = match &op {
                        Some((_, ot)) => {
                            let (wx, (_, wt)) = self.coerce(*ot, wx, wt)?;
                            comparable(*ot, wt)?;
                            require(ot.or(wt), &[Need::Equality], "CASE")?;
                            wx
                        }
                        None => {
                            expect(wt, DataType::Bool, "CASE WHEN")?;
                            wx
                        }
                    };
                    conds.push(wx);
                    results.push(sub(t, self)?);
                }
                let has_else = otherwise.is_some();
                if let Some(o) = otherwise {
                    results.push(sub(o, self)?);
                }
                let ty = self.unify_items(&mut results)?;
                let other = if has_else {
                    results.pop().map(|(x, _)| Box::new(x))
                } else {
                    None
                };
                (
                    Expr::Case {
                        operand: op.map(|(x, _)| Box::new(x)),
                        whens: conds
                            .into_iter()
                            .zip(results.into_iter().map(|(x, _)| x))
                            .collect(),
                        otherwise: other,
                    },
                    ty,
                )
            }
            A::Cast { expr, ty, typmod }
                if let Some(d) = crate::usertypes::named_domain(self.txn, ty)? =>
            {
                // As a value of its base type, held to its conditions.
                if typmod.max_len.is_some() {
                    return Err(Error::syntax(format!(
                        "type modifier is not allowed for type \"{}\"",
                        crate::schemas::shown(&d.name)
                    )));
                }
                let base = A::Cast {
                    expr: expr.clone(),
                    ty: ast::SqlType::builtin(d.domain.ty),
                    typmod: ast::TypeMod {
                        max_len: d.domain.max_len,
                        numeric: d.domain.numeric,
                    },
                };
                let (e, t) = sub(&base, self)?;
                (
                    crate::usertypes::cast_to(self.txn, self.registry, &d.name, e)?,
                    t,
                )
            }
            A::Cast { expr, ty, typmod } => {
                let Some(ty) = &resolve_type(self.txn, self.registry, ty)? else {
                    // Not a type: a cast function (`::regclass`), or nothing.
                    let ast::SqlType::Named { name, array, .. } = ty else {
                        unreachable!("built-in types resolve")
                    };
                    if *array {
                        return Err(Error::undefined_object(format!(
                            "type {name}[] does not exist"
                        )));
                    }
                    let Some(f) = self.registry.function(&format!("__{name}")).cloned() else {
                        return Err(Error::undefined_object(format!(
                            "type {name} does not exist"
                        )));
                    };
                    let arg = sub(expr, self)?;
                    return self.call(f, vec![arg]);
                };
                let (x, xt) = sub(expr, self)?;
                if let Some(cast) = self.taught_cast(xt, *ty)? {
                    return self.call(cast, vec![(x, xt)]);
                }
                if let Expr::Param(n) = x {
                    self.note_param(n, Some(*ty));
                }
                let mut e = Expr::Cast(Box::new(x), *ty);
                let lit = |n: u32| Expr::Literal(Value::Int(i64::from(n)));
                if let (DataType::Numeric, Some((p, s))) = (ty, typmod.numeric) {
                    e = Expr::Call(builtin::func(Func::NumericFit), vec![e, lit(p), lit(s)]);
                }
                if let (DataType::Text, Some(n)) = (ty, typmod.max_len) {
                    // An explicit cast to varchar(n) truncates.
                    e = Expr::Call(builtin::func(Func::Substr), vec![e, lit(1), lit(n)]);
                }
                if let (DataType::Char, Some(n)) = (ty, typmod.max_len) {
                    // … and to char(n) truncates or pads.
                    e = Expr::Call(builtin::func(Func::CharFit), vec![e, lit(n)]);
                }
                if let (DataType::Ext(_), Some(n)) = (ty, typmod.max_len) {
                    // A registered type's modifier, which it checks.
                    check_modifier(*ty, Some(n))?;
                    e = Expr::Call(crate::ext::FitFn::of(*ty, n), vec![e]);
                }
                (e, Some(*ty))
            }
            A::Function {
                name,
                args,
                distinct,
                star,
                order_by,
                within_group,
                filter,
            } => {
                let f = match self.registry.function(name) {
                    Some(_) if filter.is_some() => {
                        return Err(Error::wrong_object_type(format!(
                            "FILTER specified, but {name} is not an aggregate function"
                        )));
                    }
                    Some(_) if *within_group => {
                        return Err(Error::wrong_object_type(format!(
                            "WITHIN GROUP specified, but {name} is not an aggregate function"
                        )));
                    }
                    Some(_) if *star || *distinct || !order_by.is_empty() => {
                        return Err(Error::syntax(format!(
                            "{name}(*), DISTINCT and ORDER BY are only for aggregates"
                        )));
                    }
                    Some(f) => f.clone(),
                    None if self.is_stored(name)? => {
                        if filter.is_some()
                            || *within_group
                            || *star
                            || *distinct
                            || !order_by.is_empty()
                        {
                            return Err(Error::wrong_object_type(format!(
                                "DISTINCT, ORDER BY, FILTER or WITHIN GROUP specified, but {} is \
                                 not an aggregate function",
                                crate::schemas::shown(name)
                            )));
                        }
                        let (given, values) = stored::given(args)?;
                        let mut bound = Vec::new();
                        for a in values {
                            bound.push(sub(a, self)?);
                        }
                        return self.stored_scalar(name, &given, bound);
                    }
                    None if sets::is_set(self, name, args.len()) => {
                        return Err(Error::feature(format!(
                            "set-returning functions are not allowed here: {name}"
                        ))
                        .with_hint("Call it in the select list, or in FROM."));
                    }
                    None => {
                        let e = Error::undefined_function(format!(
                            "function {} does not exist",
                            crate::schemas::shown(name)
                        ));
                        let names = self.registry.function_names();
                        let aggs = self.registry.aggregate_names();
                        let known = names
                            .iter()
                            .chain(&aggs)
                            .copied()
                            .filter(|n| !n.starts_with("__"));
                        return Err(match crate::hint::closest(name, known) {
                            Some(c) => e.with_hint(format!("Perhaps you meant {c}().")),
                            None => e,
                        });
                    }
                };
                if !f.arity().contains(&args.len()) {
                    let a = f.arity();
                    let takes = match (*a.start(), *a.end()) {
                        (x, y) if x == y => format!("{x}"),
                        (x, usize::MAX) => format!("{x} or more"),
                        (x, y) => format!("{x} to {y}"),
                    };
                    return Err(Error::undefined_function(format!(
                        "function {name} with {} arguments does not exist",
                        args.len()
                    ))
                    .with_hint(format!("{name}() takes {takes} arguments.")));
                }
                self.operator_origin.replace(None);
                let mut bound = Vec::new();
                for a in args {
                    bound.push(sub(a, self)?);
                }
                // A type's own function of the name (`lower` of a range).
                if let Some((_, Some(DataType::Ext(t)))) = bound.first()
                    && let Some(own) = t.imp().function(name)
                {
                    return self.call(FnRef::new(own), bound);
                }
                // A function of a condition on an indexed column, which the
                // index may compute (`score(body @@ q)`).
                if let [(arg @ Expr::Call(_, a), _)] = bound.as_slice()
                    && let Some(Expr::Column(_)) = a.first()
                    && let Some((table, column)) = self.operator_origin.take()
                    && let Some(e) = self.index_function(&table, &column, name, arg)?
                {
                    return Ok((e.0, Some(e.1)));
                }
                // A function of an operator's condition, bound as a call
                // of its operands (`highlight(body @@ q)`).
                if let Some(want) = f.of_condition()
                    && let Some((Expr::Call(op, operands), _)) = bound.first()
                    && op.name() == want
                {
                    let info = vec![
                        crate::ext::ArgInfo {
                            ty: None,
                            text_literal: false,
                        };
                        operands.len()
                    ];
                    let sig = op.resolve(&info)?;
                    let typed: Vec<Typed> = operands
                        .iter()
                        .zip(&sig.args)
                        .map(|(e, a)| match a {
                            Arg::Convert(t) | Arg::Untyped(t) => (e.clone(), Some(*t)),
                            _ => (e.clone(), None),
                        })
                        .collect();
                    let (g, args) = f.bind_condition(&typed, &bound[1..])?;
                    return self.call(FnRef::new(g), args);
                }
                self.call(f, bound)?
            }
        })
    }

    /// The ordering `name` of `ty`: text's own (`C`, `default`, …) or one
    /// taught to the type (`ALTER TYPE … ADD ORDERING`).
    pub fn ordering(&mut self, ty: Option<DataType>, name: &str) -> Result<OrderingUse> {
        let Some(ty) = ty else {
            return Err(Error::feature(format!(
                "ordering {name} needs a typed value"
            )));
        };
        if ty == DataType::Text && BYTE_ORDER.contains(&name.to_lowercase().as_str()) {
            return Ok(OrderingUse::Native);
        }
        let t = crate::builtin::type_of(ty);
        match catalog::get_ordering(self.txn, t.name(), name)? {
            Some(o) => {
                let (mapping, result) = self.bind_mapping(ty, &o.mapping)?;
                Ok(OrderingUse::Mapped { mapping, result })
            }
            None => {
                let taught = self.taught_orderings(t.name())?;
                Err(Error::undefined_object(format!(
                    "type {} has no ordering {name}{}",
                    t.name(),
                    if taught.is_empty() {
                        String::new()
                    } else {
                        format!("; it has: {}", taught.join(", "))
                    }
                )))
            }
        }
    }

    /// The operand an index of `table` on `column` gives operator `op`
    /// ([`crate::index_method::IndexMethod::operand`]), the first index's
    /// that gives one.
    fn index_operand(&self, table: &str, column: &str, op: &str) -> Result<Option<Value>> {
        let Some(t) = catalog::get_table(self.txn, table)? else {
            return Ok(None);
        };
        let Some(c) = t.columns.iter().position(|c| c.name == column) else {
            return Ok(None);
        };
        for ix in t.indexes.iter().filter(|ix| ix.columns.first() == Some(&c)) {
            if let Some(m) = crate::index_method::of(ix)?
                && let Some(v) = m.operand(ix, op)
            {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// `function(arg)` as an index of `table` on `column` computes it
    /// ([`crate::index_method::IndexMethod::function`]), the first index's
    /// that does.
    fn index_function(
        &self,
        table: &str,
        column: &str,
        function: &str,
        arg: &Expr,
    ) -> Result<Option<(Expr, DataType)>> {
        let Some(t) = catalog::get_table(self.txn, table)? else {
            return Ok(None);
        };
        let Some(c) = t.columns.iter().position(|c| c.name == column) else {
            return Ok(None);
        };
        let mut parts = None;
        for (i, ix) in t.indexes.iter().enumerate() {
            if ix.columns.first() == Some(&c)
                && let Some(m) = crate::index_method::of(ix)?
            {
                if parts.is_none() {
                    parts = Some(self.readable_parts(&t)?);
                }
                if let Some(e) = m.function(
                    &t,
                    i,
                    function,
                    arg,
                    parts.as_ref().and_then(|p| p.as_ref()),
                )? {
                    return Ok(Some(e));
                }
            }
        }
        Ok(None)
    }

    /// Of a partitioned table under row-level security for this binding,
    /// the partitions its policies let a statement read: a `text[]` of
    /// their names, each `NULL` where the policies' condition rules the
    /// partition out by its bound (`partition::guard`, evaluated when the
    /// statement runs: `current_setting` and the like).  `None` otherwise.
    fn readable_parts(&self, t: &Table) -> Result<Option<Expr>> {
        let Some(spec) = &t.partition_by else {
            return Ok(None);
        };
        if self.checker.is_none() {
            return Ok(None);
        }
        let Some(applied) =
            crate::policies::applied(self.txn, t, crate::policies::Command::Select)?
        else {
            return Ok(None);
        };
        let mut preds = Vec::new();
        conjuncts(self.policy_condition(t, &applied.using)?, &mut preds);
        let mut names = Vec::new();
        for p in crate::partition::partitions(self.txn, t)? {
            let Some((_, bound)) = &p.partition_of else {
                continue;
            };
            let name = Expr::Literal(Value::Text(p.name.clone()));
            names.push(match crate::partition::guard(spec, bound, &preds) {
                None => name,
                Some(g) => Expr::Case {
                    operand: None,
                    whens: vec![(g, name)],
                    otherwise: None,
                },
            });
        }
        Ok(Some(Expr::Array(names)))
    }

    /// An operator outside the grammar's own: a type's distance, a
    /// module's operator, or one taught in SQL — found by symbol and the
    /// operands' types.
    fn operator(&mut self, op: &str, l: Typed, r: Typed) -> Result<Typed> {
        let name = |t: Option<DataType>| t.map_or("unknown", |t| crate::builtin::type_of(t).name());
        // An untyped side (`NULL`) takes the other's type.
        let (lt, rt) = match (l.1, r.1) {
            (Some(a), None) => (Some(a), Some(a)),
            (None, Some(b)) => (Some(b), Some(b)),
            t => t,
        };
        if let (Some(a), Some(b)) = (lt, rt) {
            if a == b
                && crate::builtin::type_of(a)
                    .distance()
                    .is_some_and(|d| d.operator() == op)
            {
                let f = crate::ext::DistanceFn::of(a);
                return Ok((Expr::Call(f, vec![l.0, r.0]), Some(DataType::Float)));
            }
            if let Some(f) = self.registry.operator(op, a, b).cloned() {
                return self.call(f, vec![l, r]);
            }
            // An array's containment and overlap (PostgreSQL's `anyarray`
            // operators: both sides of one type).
            if a == b
                && a.element().is_some()
                && let Some(f) = match op {
                    "@>" => Some(crate::expr::Func::ArrayContains),
                    "<@" => Some(crate::expr::Func::ArrayContained),
                    "&&" => Some(crate::expr::Func::ArrayOverlap),
                    _ => None,
                }
            {
                return self.call(crate::builtin::func(f), vec![l, r]);
            }
            if let Some(o) = catalog::get_operator(self.txn, op, name(Some(a)), name(Some(b)))? {
                let f = self
                    .registry
                    .function(&o.function)
                    .cloned()
                    .ok_or_else(|| {
                        Error::undefined_function(format!(
                            "operator {op} calls function {}, which this session does not have",
                            o.function
                        ))
                    })?;
                return self.call(f, vec![l, r]);
            }
        }
        // `x ^ y` of numbers: power(x, y), PostgreSQL's operator (a module
        // may define `^` for its own types, found above).
        if op == "^" && [lt, rt].iter().all(|t| t.is_none_or(DataType::is_number)) {
            return self.call(crate::builtin::func(crate::expr::Func::Power), vec![l, r]);
        }
        Err(Error::undefined_function(format!(
            "operator does not exist: {} {op} {}",
            name(l.1),
            name(r.1)
        )))
    }

    /// The function of a cast taught from `from` to `to` (only between
    /// types one of which is registered: the built-in casts are fixed).
    fn taught_cast(&self, from: Option<DataType>, to: DataType) -> Result<Option<FnRef>> {
        let Some(from) = from else { return Ok(None) };
        if from == to || !(matches!(from, DataType::Ext(_)) || matches!(to, DataType::Ext(_))) {
            return Ok(None);
        }
        let name = |t: DataType| crate::builtin::type_of(t).name();
        let Some(c) = catalog::get_cast(self.txn, name(from), name(to))? else {
            return Ok(None);
        };
        self.registry
            .function(&c.function)
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                Error::undefined_function(format!(
                    "the cast to {} calls function {}, which this session does not have",
                    name(to),
                    c.function
                ))
            })
    }

    /// The orderings taught to the type called `type_name`.
    fn taught_orderings(&self, type_name: &str) -> Result<Vec<String>> {
        Ok(catalog::orderings(self.txn)?
            .into_iter()
            .filter(|o| o.type_name == type_name)
            .map(|o| o.name)
            .collect())
    }

    /// Binds an ordering's mapping of a `ty` value (`value`, column 0):
    /// it must be immutable — no subqueries, parameters or functions that
    /// may vary — and its result ordered.
    pub fn bind_mapping(&mut self, ty: DataType, text: &str) -> Result<(Expr, Option<DataType>)> {
        let scope = Scope {
            cols: vec![ScopeCol {
                table: None,
                name: "value".into(),
                ty: Some(ty),
                hidden: false,
                origin: None,
                denied: None,
                not_null: false,
            }],
            star: Vec::new(),
        };
        let ast = crate::parser::parse_expr(text)?;
        let (x, t) = Binder::new(self.txn, self.registry).expr(&ast, &scope)?;
        let mut problem = None;
        x.walk(&mut |e| match e {
            Expr::Subquery(_) | Expr::Param(_) | Expr::Outer { .. } => {
                problem = Some("a subquery, a parameter or an outer reference".to_string());
            }
            Expr::Call(f, _) if f.volatility() != crate::ext::Volatility::Immutable => {
                problem = Some(format!("{}(), which is not immutable", f.name()));
            }
            _ => {}
        });
        if let Some(p) = problem {
            return Err(Error::invalid_parameter(format!(
                "an ordering's mapping must be immutable; {text} uses {p}"
            )));
        }
        require(t, &[Need::Ordering], "an ordering's mapping")?;
        Ok((x, t))
    }

    /// A sort key: `x` itself, or `x` in the ordering `using` names.
    fn sort_key(&mut self, x: Expr, t: Option<DataType>, using: Option<&str>) -> Result<Expr> {
        let Some(name) = using else {
            self.require_order(t, "ORDER BY")?;
            return Ok(x);
        };
        Ok(match self.ordering(t, name)? {
            OrderingUse::Native => {
                require(t, &[Need::Ordering], "ORDER BY")?;
                x
            }
            OrderingUse::Mapped { mapping, .. } => apply(&mapping, &x),
        })
    }

    /// [`require`] for an order, naming the orderings taught to the type
    /// when it has none of its own.
    fn require_order(&self, t: Option<DataType>, what: &str) -> Result<()> {
        require(t, &[Need::Ordering], what).map_err(|mut e| {
            if let Some(ty) = t
                && let Ok(taught) = self.taught_orderings(crate::builtin::type_of(ty).name())
                && !taught.is_empty()
            {
                e.message.push_str(&format!(
                    "; or a taught ordering: ORDER BY x USING {}",
                    taught.join(" | ")
                ));
            }
            e
        })
    }

    /// `(e).*`: each field's expression, name and type; `bind` binds `e`.
    pub(crate) fn fields_of(
        &mut self,
        e: &ast::Expr,
        bind: impl FnOnce(&mut Self, &ast::Expr) -> Result<Typed>,
    ) -> Result<Vec<(Expr, String, DataType)>> {
        let (x, t) = bind(self, e)?;
        if let Some(f) = crate::routines::record_fields(self.txn, &x, t) {
            let one = |(i, a): (usize, &crate::composites::Attribute)| {
                let x = crate::composites::field(x.clone(), i);
                (x, a.name.clone(), a.ty)
            };
            return Ok(f.iter().enumerate().map(one).collect());
        }
        let Some(DataType::Composite(c)) = t else {
            return Err(Error::wrong_object_type(format!(
                "type {} is not composite",
                t.map_or("unknown".into(), crate::ncatalog::sql_name)
            )));
        };
        Ok(crate::composites::of(self.txn, c)?
            .attributes
            .iter()
            .enumerate()
            .map(|(i, a)| (crate::composites::field(x.clone(), i), a.name.clone(), a.ty))
            .collect())
    }

    /// A call of `f` with bound arguments, typed by its signature.
    fn call(&mut self, f: FnRef, args: Vec<Typed>) -> Result<Typed> {
        self.execute(f.name())?;
        let sig = f.resolve(&arg_info(&args))?;
        if let Returns::Constant(v) = sig.returns {
            let t = v.data_type();
            return Ok((Expr::Literal(v), t));
        }
        let (args, ty) = self.apply_signature(f.name(), sig.args, args)?;
        let ty = match sig.returns {
            Returns::Type(t) => t,
            Returns::Common => ty,
            Returns::Constant(_) => unreachable!("returned above"),
        };
        if let Some(e) = f.rewrite(&args) {
            return Ok((e, ty));
        }
        // A range the call implies on its first argument: as comparisons
        // beside it, for the optimizer's index ranges.
        if let (Some((low, high)), [a, b]) = (f.implied_range(), &args[..]) {
            let bound = |g: std::sync::Arc<dyn crate::ext::ScalarFunction>| {
                Expr::Call(FnRef::new(g), vec![b.clone()])
            };
            let ge = Expr::Binary(BinaryOp::GtEq, Box::new(a.clone()), Box::new(bound(low)));
            let le = Expr::Binary(BinaryOp::LtEq, Box::new(a.clone()), Box::new(bound(high)));
            let call = Expr::Call(f, args.clone());
            let and = |x, y| Expr::Binary(BinaryOp::And, Box::new(x), Box::new(y));
            return Ok((and(call, and(ge, le)), ty));
        }
        // A function computes integers in 64 bits; a narrower result type
        // is checked (`abs(-32768::smallint)` is out of range).
        Ok((narrow(Expr::Call(f, args), ty), ty))
    }

    /// Converts bound arguments as a signature says; returns them and the
    /// common type of the [`Arg::Common`] ones.
    fn apply_signature(
        &mut self,
        name: &str,
        sig: Vec<Arg>,
        mut args: Vec<Typed>,
    ) -> Result<(Vec<Expr>, Option<DataType>)> {
        if sig.len() != args.len() {
            return Err(Error::internal(format!(
                "{name} resolved {} arguments of {}",
                sig.len(),
                args.len()
            )));
        }
        if crate::composites::writes_json(name) {
            for (x, t) in &mut args {
                let e = std::mem::replace(x, Expr::Literal(Value::Null));
                *x = match crate::routines::record_fields(self.txn, &e, *t) {
                    Some(f) => crate::composites::record_for_json(self.txn, e, &f)?,
                    None => crate::composites::for_json(self.txn, e, *t)?,
                };
            }
        }
        for (a, arg) in args.iter_mut().zip(&sig) {
            let (x, t) = std::mem::replace(a, (Expr::Literal(Value::Null), None));
            *a = match *arg {
                Arg::Keep | Arg::Common => (x, t),
                Arg::Untyped(ty) => self.coerce(Some(ty), x, t)?.1,
                Arg::Convert(ty) => {
                    let (x, t) = self.coerce(Some(ty), x, t)?.1;
                    (convert(x, t, Some(ty)), Some(ty))
                }
            };
        }
        let common: Vec<usize> = (0..args.len()).filter(|&i| sig[i] == Arg::Common).collect();
        let mut common_ty = None;
        if !common.is_empty() {
            let mut items: Vec<Typed> = common
                .iter()
                .map(|&i| std::mem::replace(&mut args[i], (Expr::Literal(Value::Null), None)))
                .collect();
            common_ty = self.unify_items(&mut items)?;
            for (&i, item) in common.iter().zip(items) {
                args[i] = item;
            }
        }
        Ok((args.into_iter().map(|(x, _)| x).collect(), common_ty))
    }

    /// The common type of `items`, each converted to it.  Text literals and
    /// parameters are untyped here: they take the others' type (as
    /// PostgreSQL's `unknown`).
    fn unify_items(&mut self, items: &mut [Typed]) -> Result<Option<DataType>> {
        let mut ty = None;
        for (x, t) in items.iter() {
            if !is_text_literal(x) {
                ty = unify(ty, *t)?;
            }
        }
        if ty.is_none() && items.iter().any(|(x, _)| is_text_literal(x)) {
            ty = Some(DataType::Text);
        }
        for item in items.iter_mut() {
            let (x, t) = std::mem::replace(item, (Expr::Literal(Value::Null), None));
            let (x, (_, t2)) = self.coerce(ty, x, t)?;
            *item = (convert(x, t2, ty), ty);
        }
        Ok(ty)
    }

    fn text_operand(&mut self, x: Expr, t: Option<DataType>, what: &str) -> Result<Typed> {
        if let Expr::Param(n) = x {
            self.note_param(n, Some(DataType::Text));
            return Ok((x, Some(DataType::Text)));
        }
        if t.is_some_and(|t| t != DataType::Text && t != DataType::Char) {
            return Err(Error::undefined_function(format!(
                "operator does not exist: {} {what} text",
                t.unwrap()
            )));
        }
        Ok((x, Some(DataType::Text)))
    }

    /// A subscript's position: an integer (an untyped one made one).
    fn subscript(&mut self, i: Expr, it: Option<DataType>) -> Result<Expr> {
        let (i, (_, it)) = self.coerce(Some(DataType::Integer), i, it)?;
        if let Some(t) = it.filter(|t| !t.is_integer()) {
            return Err(Error::type_mismatch(format!(
                "array subscript must have type integer, not type {t}"
            )));
        }
        Ok(i)
    }

    /// Gives an untyped side (a text literal, `NULL`, a parameter) the type
    /// of the other side.
    fn coerce(
        &mut self,
        target: Option<DataType>,
        x: Expr,
        t: Option<DataType>,
    ) -> Result<(Expr, Typed)> {
        let Some(target) = target else {
            return Ok((x.clone(), (x, t)));
        };
        Ok(match &x {
            // A parameter for an enum arrives as its label: converted as
            // the statement runs, through the catalog.
            Expr::Param(n) if target.in_catalog() => {
                self.note_param(*n, Some(target));
                let e = Expr::Cast(Box::new(x.clone()), target);
                (e.clone(), (e, Some(target)))
            }
            Expr::Param(n) => {
                // One type for the statement: a parameter's first place
                // gave it (`date - $1`: a number of days), a later
                // coercion does not change it (it made `date - $1` a date
                // less a date, an integer, while it ran as days).
                self.note_param(*n, Some(target));
                let t = self.params[*n].or(Some(target));
                (x.clone(), (x, t))
            }
            Expr::Literal(Value::Text(_)) if target != DataType::Text => {
                let v = match &x {
                    Expr::Literal(v) => crate::enums::cast(self.txn, v.clone(), target)?,
                    _ => unreachable!(),
                };
                let e = Expr::Literal(v);
                (e.clone(), (e, Some(target)))
            }
            _ => (x.clone(), (x, t)),
        })
    }

    fn binary(
        &mut self,
        op: BinaryOp,
        l: Expr,
        lt: Option<DataType>,
        r: Expr,
        rt: Option<DataType>,
    ) -> Result<Typed> {
        use BinaryOp::*;
        // An untyped side takes the other side's type — for comparisons and
        // arithmetic.  `||` yields text whatever its operands are, so
        // `'n' || 3` keeps 'n' as text (as PostgreSQL does).
        // `timestamp + '1 day'`: the untyped side is an interval; `date ±
        // $1`: a number of days.
        let untyped = |x: &Expr| matches!(x, Expr::Param(_)) || is_text_literal(x);
        let stamp = |t: Option<DataType>| {
            matches!(
                t,
                Some(DataType::Timestamp | DataType::TimestampTz | DataType::Time)
            )
        };
        let (l, lt, r, rt) = if op == Add && stamp(lt) && untyped(&r) {
            let (r, (_, rt)) = self.coerce(Some(DataType::Interval), r, rt)?;
            (l, lt, r, rt)
        } else if op == Add && stamp(rt) && untyped(&l) {
            let (l, (_, lt)) = self.coerce(Some(DataType::Interval), l, lt)?;
            (l, lt, r, rt)
        } else if matches!(op, Add | Sub)
            && lt == Some(DataType::Date)
            && matches!(r, Expr::Param(_))
        {
            let (r, (_, rt)) = self.coerce(Some(DataType::Integer), r, rt)?;
            (l, lt, r, rt)
        } else if matches!(op, Mul | Div) && lt == Some(DataType::Interval) && untyped(&r) {
            // interval × number: an untyped number is a float.
            let (r, (_, rt)) = self.coerce(Some(DataType::Float), r, rt)?;
            (l, lt, r, rt)
        } else if op == Mul && rt == Some(DataType::Interval) && untyped(&l) {
            let (l, (_, lt)) = self.coerce(Some(DataType::Float), l, lt)?;
            (l, lt, r, rt)
        } else {
            (l, lt, r, rt)
        };
        // A registered type's operator whose right side is of another type
        // (`json - text`, `json - 2`): that type, an untyped side taking it.
        if let Some(t @ DataType::Ext(e)) = lt
            && let Some(a) = e.imp().arithmetic()
            && let Some(o) = a.operators().iter().find(|o| **o == op.symbol()).copied()
            && let Some(want) = a.other_operand(o, if untyped(&r) { None } else { rt })
        {
            let (r, _) = self.coerce(Some(want), r, rt)?;
            let f = crate::ext::ArithmeticFn::mixed(t, o, want);
            return Ok((Expr::Call(f, vec![l, r]), Some(t)));
        }
        // A registered type's own arithmetic (a vector's `+`, `||`).
        let own = |t: Option<DataType>| match t {
            Some(t @ DataType::Ext(e)) => e
                .imp()
                .arithmetic()
                .and_then(|a| a.operators().iter().find(|o| **o == op.symbol()).copied())
                .map(|o| (t, o)),
            _ => None,
        };
        let (l, lt, r, rt) = if op == Concat && own(lt).is_none() && own(rt).is_none() {
            (l, lt, r, rt)
        } else {
            let (l, (_, lt)) = self.coerce(rt, l, lt)?;
            let (r, (_, rt)) = self.coerce(lt, r, rt)?;
            (l, lt, r, rt)
        };
        if let Some((t, o)) = own(lt)
            && rt == lt
        {
            let f = crate::ext::ArithmeticFn::of(t, o);
            return Ok((Expr::Call(f, vec![l, r]), Some(t)));
        }
        let ty = match op {
            And | Or => {
                expect(lt, DataType::Bool, op.symbol())?;
                expect(rt, DataType::Bool, op.symbol())?;
                Some(DataType::Bool)
            }
            Eq | NotEq | Lt | LtEq | Gt | GtEq => {
                comparable(lt, rt)?;
                let need = if matches!(op, Eq | NotEq) {
                    Need::Equality
                } else {
                    Need::Ordering
                };
                require(lt.or(rt), &[need], op.symbol())?;
                Some(DataType::Bool)
            }
            Match | NotMatch | IMatch | NotIMatch => {
                let (l2, _) = self.text_operand(l, lt, op.symbol())?;
                let (r2, _) = self.text_operand(r, rt, op.symbol())?;
                return Ok((
                    Expr::Binary(op, Box::new(l2), Box::new(r2)),
                    Some(DataType::Bool),
                ));
            }
            Concat
                if lt.is_some_and(|t| t.element().is_some())
                    || rt.is_some_and(|t| t.element().is_some()) =>
            {
                // array || array, array || element, element || array.
                let arr = lt.filter(|t| t.element().is_some()).or(rt);
                let et = arr.and_then(DataType::element);
                // (`tags || '{a,b}'`: an untyped side written as an array
                // is one.)
                let side = |x: &Expr, t: Option<DataType>| {
                    let written = matches!(x, Expr::Literal(Value::Text(s))
                        if s.trim_start().starts_with('{'));
                    if t == arr || (written && et != Some(DataType::Text)) {
                        arr
                    } else {
                        et
                    }
                };
                let (l, (_, lt2)) = self.coerce(side(&l, lt), l, lt)?;
                let (r, (_, rt2)) = self.coerce(side(&r, rt), r, rt)?;
                for t in [lt2, rt2] {
                    if t.is_some_and(|t| t != arr.expect("an array side") && Some(t) != et) {
                        return Err(Error::undefined_function(format!(
                            "operator does not exist: {} || {}",
                            name(lt2),
                            name(rt2)
                        )));
                    }
                }
                return Ok((Expr::Binary(op, Box::new(l), Box::new(r)), arr));
            }
            // bytea || bytea (an untyped side: bytea).
            Concat
                if (lt == Some(DataType::Bytea) && (rt == lt || untyped(&r)))
                    || (rt == Some(DataType::Bytea) && untyped(&l)) =>
            {
                let (l, _) = self.coerce(Some(DataType::Bytea), l, lt)?;
                let (r, _) = self.coerce(Some(DataType::Bytea), r, rt)?;
                return Ok((
                    Expr::Binary(op, Box::new(l), Box::new(r)),
                    Some(DataType::Bytea),
                ));
            }
            Concat => {
                let text = |t: Option<DataType>| matches!(t, Some(DataType::Text | DataType::Char));
                if text(lt) || text(rt) || (lt.is_none() && rt.is_none()) {
                    Some(DataType::Text)
                } else {
                    return Err(Error::undefined_function(format!(
                        "operator does not exist: {} || {}",
                        name(lt),
                        name(rt)
                    )));
                }
            }
            Add | Sub | Mul | Div | Mod => {
                let ty = arith_type(op, lt, rt).ok_or_else(|| {
                    Error::undefined_function(format!(
                        "operator does not exist: {} {} {}",
                        name(lt),
                        op.symbol(),
                        name(rt)
                    ))
                })?;
                return Ok((narrow(Expr::Binary(op, Box::new(l), Box::new(r)), ty), ty));
            }
        };
        Ok((Expr::Binary(op, Box::new(l), Box::new(r)), ty))
    }
}

/// The result type of an arithmetic operator, if it applies to these
/// operand types (`None` operands: untyped).
pub(crate) fn arith_type(
    op: BinaryOp,
    lt: Option<DataType>,
    rt: Option<DataType>,
) -> Option<Option<DataType>> {
    use BinaryOp::*;
    use DataType::*;
    let num = |t: Option<DataType>| t.is_none_or(DataType::is_number);
    let int = |t: Option<DataType>| t.is_some_and(DataType::is_integer);
    Some(match (op, lt, rt) {
        // real op real is real; real with another number is a double
        // (PostgreSQL has no mixed real operators, and widens to its
        // preferred type).
        (_, Some(Real), Some(Real)) | (_, Some(Real), None) | (_, None, Some(Real)) => Some(Real),
        (_, l, r) if num(l) && num(r) && (l == Some(Real) || r == Some(Real)) => Some(Float),
        // The wider of the two (integers: the wider width).
        (_, l, r) if num(l) && num(r) => unify(l, r).ok()?,
        (Add | Sub, Some(Date), r) if int(r) => Some(Date),
        (Add, l, Some(Date)) if int(l) => Some(Date),
        (Sub, Some(Date), Some(Date)) => Some(Integer),
        (Add, Some(Date), Some(Time)) | (Add, Some(Time), Some(Date)) => Some(Timestamp),
        (Add | Sub, Some(Time), Some(Interval)) | (Add, Some(Interval), Some(Time)) => Some(Time),
        (Sub, Some(Time), Some(Time)) => Some(Interval),
        (Add, Some(Date | Timestamp), Some(Interval))
        | (Add, Some(Interval), Some(Date | Timestamp))
        | (Sub, Some(Date | Timestamp), Some(Interval)) => Some(Timestamp),
        (Add, Some(TimestampTz), Some(Interval))
        | (Add, Some(Interval), Some(TimestampTz))
        | (Sub, Some(TimestampTz), Some(Interval)) => Some(TimestampTz),
        (Sub, Some(a), Some(b)) if a.is_datetime() && b.is_datetime() => Some(Interval),
        (Add | Sub, Some(Interval), Some(Interval)) => Some(Interval),
        (Mul, Some(Interval), r) | (Mul, r, Some(Interval)) | (Div, Some(Interval), r)
            if num(r) =>
        {
            Some(Interval)
        }
        _ => return None,
    })
}

/// Applies a `FROM` item's column alias list.
fn hidden_key(name: String) -> ScopeCol {
    ScopeCol {
        table: None,
        name,
        ty: None,
        hidden: true,
        origin: None,
        denied: None,
        not_null: false,
    }
}

fn lock_not_allowed(l: &ast::Locking, with: &str) -> String {
    format!("{} is not allowed with {with}", l.strength.sql())
}

/// The locking clause of a set operation's member, parenthesised
/// (`(SELECT … FOR UPDATE) UNION …`: the parser's `__member`).
fn member_locking(s: &ast::Select) -> Option<&ast::Locking> {
    match s.from.as_slice() {
        [TableRef::Subquery { query, alias, .. }] if alias == "__member" => query.locking.first(),
        _ => None,
    }
}

/// `42P16`: what a view reads gives other columns than it did (another
/// server's table, a function).
fn changed(v: &crate::views::View) -> Error {
    Error::invalid_table_definition(format!(
        "what view \"{}\" reads has other columns than when it was made",
        v.name
    ))
    .with_hint("CREATE OR REPLACE VIEW, or DROP VIEW and CREATE VIEW, make it anew.")
}

fn rename_columns(scope: &mut Scope, alias: &str, names: &[String]) -> Result<()> {
    if names.len() > scope.cols.len() {
        return Err(Error::invalid_column_reference(format!(
            "table \"{alias}\" has {} columns available but {} columns specified",
            scope.cols.len(),
            names.len()
        )));
    }
    for (c, n) in scope.cols.iter_mut().zip(names) {
        c.name = n.clone();
    }
    Ok(())
}

fn name(t: Option<DataType>) -> &'static str {
    t.map_or("unknown", DataType::name)
}

/// An aggregate call with its `FILTER`'s condition, if any: the call
/// wrapped to be fed the condition first ([`crate::agg_filter`]).
fn with_filter(
    func: crate::ext::AggRef,
    args: Vec<Expr>,
    cond: Option<Expr>,
) -> (crate::ext::AggRef, Vec<Expr>) {
    match cond {
        Some(c) => (
            crate::agg_filter::filtered(func),
            std::iter::once(c).chain(args).collect(),
        ),
        None => (func, args),
    }
}

fn expect(t: Option<DataType>, want: DataType, what: &str) -> Result<()> {
    match t {
        Some(t) if t != want => Err(Error::type_mismatch(format!(
            "argument of {what} must be type {want}, not type {t}"
        ))),
        _ => Ok(()),
    }
}

/// An ability a construct needs of a type (PLAN.md §M14.19, "Type
/// capabilities").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// `=`, `IN`, `DISTINCT`, grouping, set operations, `UNIQUE`.
    Equality,
    /// Hash joins and aggregation, `DISTINCT`, grouping, set operations.
    Hashing,
    /// `<` …, `ORDER BY`, `min` / `max`.
    Ordering,
    /// Primary keys and indexes.
    KeyEncoding,
}

impl Need {
    fn name(self) -> &'static str {
        match self {
            Need::Equality => "equality",
            Need::Hashing => "hashing",
            Need::Ordering => "ordering",
            Need::KeyEncoding => "key encoding",
        }
    }
}

/// Refuses `t` for `what` unless it has the abilities `needs`, naming the
/// one missing (and what the type offers instead).
pub fn require(t: Option<DataType>, needs: &[Need], what: &str) -> Result<()> {
    let Some(t) = t else { return Ok(()) };
    let ty = crate::builtin::type_of(t);
    for &need in needs {
        let has = match need {
            Need::Equality => ty.equality().is_some(),
            Need::Hashing => ty.hashing().is_some(),
            Need::Ordering => ty.ordering().is_some(),
            Need::KeyEncoding => ty.key_encoding().is_some(),
        };
        if has {
            continue;
        }
        let hint = match (need, ty.distance()) {
            (Need::Ordering, Some(d)) => {
                format!("; it has a distance: ORDER BY x {} value", d.operator())
            }
            _ => String::new(),
        };
        let message = format!(
            "type {} has no {}, which {what} needs{hint}",
            ty.name(),
            need.name()
        );
        return Err(if need == Need::KeyEncoding {
            Error::undefined_object(message)
        } else {
            Error::undefined_function(message)
        });
    }
    Ok(())
}

/// Whether two types can be compared.
fn comparable(a: Option<DataType>, b: Option<DataType>) -> Result<()> {
    match (a, b) {
        (None, _) | (_, None) => Ok(()),
        (Some(x), Some(y))
            if x == y
                || (x.is_number() && y.is_number())
                || (x.is_datetime() && y.is_datetime())
                || (x.is_text() && y.is_text())
                || (x.is_net() && y.is_net())
                || one_shape(x, y).is_some() =>
        {
            Ok(())
        }
        (Some(x), Some(y)) => Err(Error::undefined_function(format!(
            "operator does not exist: {x} = {y}"
        ))
        .with_hint(format!(
            "Compare values of one type: cast one side, as CAST(… AS {x}) or …::{y}."
        ))),
    }
}

/// A literal's type: an integer one is `integer` if it fits (PostgreSQL's
/// rule).
pub(crate) fn literal_type(v: &Value) -> Option<DataType> {
    match v {
        Value::Int(i) => Some(DataType::of_int_literal(*i)),
        v => v.data_type(),
    }
}

/// The composite type of two of which one is a row constructor's record.
fn one_shape(a: DataType, b: DataType) -> Option<DataType> {
    match (a, b) {
        (t @ DataType::Composite(_), DataType::Record)
        | (DataType::Record, t @ DataType::Composite(_)) => Some(t),
        _ => None,
    }
}

/// The common type of two branches (`CASE`, `UNION`, `VALUES`): numbers
/// widen from `smallint` to `integer`, `bigint`, `numeric`, `real`, then
/// `double precision`; dates to `timestamp`, then `timestamptz`.
pub fn unify(a: Option<DataType>, b: Option<DataType>) -> Result<Option<DataType>> {
    use DataType::*;
    let rank = |t: DataType| match t {
        SmallInt | Date => 0,
        Integer | Timestamp => 1,
        BigInt | TimestampTz => 2,
        Numeric => 3,
        Real => 4,
        Float => 5,
        _ => 0,
    };
    Ok(match (a, b) {
        (None, t) | (t, None) => t,
        (Some(x), Some(y)) if x == y => Some(x),
        (Some(x), Some(y))
            if (x.is_number() && y.is_number()) || (x.is_datetime() && y.is_datetime()) =>
        {
            Some(if rank(x) >= rank(y) { x } else { y })
        }
        // char(n) with text: text (PostgreSQL's preferred string type);
        // cidr with inet: inet.
        (Some(x), Some(y)) if x.is_text() && y.is_text() => Some(Text),
        (Some(x), Some(y)) if x.is_net() && y.is_net() => Some(Inet),
        (Some(x), Some(y)) if one_shape(x, y).is_some() => one_shape(x, y),
        (Some(x), Some(y)) => {
            return Err(Error::type_mismatch(format!(
                "types {x} and {y} cannot be matched"
            )));
        }
    })
}

/// An integer result `e` of type `ty` (computed in 64 bits), checked
/// against a narrower type's range: `smallint` and `integer` arithmetic
/// overflows at its own width (`22003`).
pub(crate) fn narrow(e: Expr, ty: Option<DataType>) -> Expr {
    match ty {
        Some(t @ (DataType::SmallInt | DataType::Integer)) => Expr::Cast(Box::new(e), t),
        _ => e,
    }
}

/// `x` (of type `from`) converted to `to` where they differ.
fn convert(x: Expr, from: Option<DataType>, to: Option<DataType>) -> Expr {
    match (from, to) {
        (Some(f), Some(t)) if f != t => Expr::Cast(Box::new(x), t),
        _ => x,
    }
}

/// The type `t` names in `registry` — or, if none, an enum of the
/// database's (`None`: a name that is no type).  A schema before it must
/// exist: `public`, or a registered one.
pub fn resolve_type(
    txn: &dyn KvTxn,
    registry: &Registry,
    t: &ast::SqlType,
) -> Result<Option<DataType>> {
    let (schema, found) = match t {
        ast::SqlType::Builtin { schema, ty } => (schema, Some(*ty)),
        ast::SqlType::Named {
            schema,
            name,
            array: true,
        } => {
            let one = ast::SqlType::Named {
                schema: schema.clone(),
                name: name.clone(),
                array: false,
            };
            return resolve_type(txn, registry, &one)?
                .map(|t| {
                    t.array_of().ok_or_else(|| {
                        Error::feature(format!("arrays of type {name} are not supported yet"))
                    })
                })
                .transpose();
        }
        ast::SqlType::Named { schema, name, .. } => {
            let own = crate::schemas::with_schema(schema.as_deref(), name);
            if crate::usertypes::get(txn, &own)?.is_some() {
                return Err(Error::feature(format!(
                    "domain {} is not supported here",
                    crate::schemas::shown(&own)
                ))
                .with_hint("Use its base type."));
            }
            let made = |own: &str| -> Result<Option<DataType>> {
                Ok(crate::enums::get(txn, own)?
                    .map(|_| DataType::Enum(crate::enums::EnumRef::named(own)))
                    .or(crate::composites::get(txn, own)?
                        .map(|_| DataType::Composite(crate::composites::CompositeRef::named(own)))))
            };
            match schema {
                Some(s) if s != crate::schemas::PUBLIC && crate::schemas::exists(txn, s)? => {
                    return made(&own);
                }
                _ => match registry.type_named(name) {
                    Some(t) => (schema, Some(t)),
                    None => (schema, made(name)?),
                },
            }
        }
    };
    if let Some(s) = schema
        && s != "public"
        && registry.schema(s).is_none()
    {
        return Err(Error::invalid_schema(format!(
            "schema \"{s}\" does not exist"
        )));
    }
    Ok(found)
}

/// [`resolve_type`] for a column: the name must be a type.
pub fn column_type(txn: &dyn KvTxn, registry: &Registry, t: &ast::SqlType) -> Result<DataType> {
    resolve_type(txn, registry, t)?.ok_or_else(|| {
        let ast::SqlType::Named { name, array, .. } = t else {
            unreachable!("built-in types resolve")
        };
        let a = if *array { "[]" } else { "" };
        Error::undefined_object(format!("type \"{name}{a}\" does not exist"))
    })
}

/// [`column_type`] with the modifier written after it (`vector(3)`),
/// checked by the type.
pub fn column_type_with(
    txn: &dyn KvTxn,
    registry: &Registry,
    t: &ast::SqlType,
    modifier: Option<u32>,
) -> Result<DataType> {
    let ty = column_type(txn, registry, t)?;
    check_modifier(ty, modifier)?;
    Ok(ty)
}

/// A registered type's modifier checked by the type (the built-in types'
/// are checked by the grammar).
pub fn check_modifier(ty: DataType, modifier: Option<u32>) -> Result<()> {
    match (ty, modifier) {
        (DataType::Ext(t), Some(n)) => t.imp().modifier(n),
        _ => Ok(()),
    }
}

/// The collation of `e` written at its top (`x COLLATE name`).
fn collation(e: &ast::Expr) -> Option<&str> {
    match e {
        ast::Expr::Collate { collation, .. } => Some(collation),
        _ => None,
    }
}

/// `mapping` (over column 0, `value`) applied to `x`.
pub fn apply(mapping: &Expr, x: &Expr) -> Expr {
    mapping.map_columns(&|i| if i == 0 { x.clone() } else { Expr::Column(i) })
}

/// The names of text's own ordering, byte order (PostgreSQL's collation
/// names for it included).
pub(crate) const BYTE_ORDER: &[&str] = &["c", "default", "posix", "ucs_basic"];

/// What `USING name` / `COLLATE name` means for a type.
#[derive(Clone, Debug)]
pub enum OrderingUse {
    /// The type's own order.
    Native,
    /// A taught ordering: values sort as their mapping does.
    Mapped {
        /// The mapping, over column 0 (`value`).
        mapping: Expr,
        /// Its result type.
        result: Option<DataType>,
    },
}

/// What a function's `resolve` learns of bound arguments.
fn arg_info(args: &[Typed]) -> Vec<ArgInfo> {
    args.iter()
        .map(|(x, t)| ArgInfo {
            ty: *t,
            text_literal: is_text_literal(x),
        })
        .collect()
}

fn is_text_literal(x: &Expr) -> bool {
    matches!(x, Expr::Literal(Value::Text(_)))
}

/// A join whose right side reads the left row (a lateral item): run for
/// each left row, as an index nested loop's lookups are
/// ([`JoinAlgo::Lookup`]; PLAN.md §M14.12 V7).
fn lateral_join(plan: Plan) -> Plan {
    match plan {
        Plan::Join {
            left,
            right,
            kind,
            on,
            ..
        } => Plan::Join {
            left,
            right,
            kind,
            on,
            algo: JoinAlgo::Lookup,
        },
        p => p,
    }
}

/// `DISTINCT ON`'s keys (bound after ORDER BY's, the last `keys` past
/// `ordered`): taken off `keys` and returned, `keys` then the query's sort
/// — the ON keys first, as PostgreSQL requires ORDER BY to begin with
/// them (in any order), those ORDER BY leaves out after it.
fn distinct_on_keys(keys: &mut Vec<SortKey>, ordered: usize) -> Result<Vec<SortKey>> {
    let mut on: Vec<SortKey> = Vec::new();
    for k in keys.split_off(ordered) {
        if !on.iter().any(|o| o.expr == k.expr) {
            on.push(k);
        }
    }
    if on.is_empty() {
        return Ok(on);
    }
    let lead = keys.len().min(on.len());
    if keys[..lead]
        .iter()
        .any(|k| !on.iter().any(|o| o.expr == k.expr))
    {
        return Err(Error::invalid_column_reference(
            "SELECT DISTINCT ON expressions must match initial ORDER BY expressions",
        ));
    }
    let rest: Vec<SortKey> = on
        .iter()
        .filter(|o| !keys[..lead].iter().any(|k| k.expr == o.expr))
        .cloned()
        .collect();
    let tail = keys.split_off(lead);
    keys.extend(rest);
    keys.extend(tail);
    // The partition is the ON keys as the sort has them (their direction
    // does not matter to whether rows are together).
    Ok(keys[..on.len()].to_vec())
}

/// A query written as SQL by the binder itself (a graph's inputs).
fn parse_query(sql: &str) -> Result<ast::Query> {
    match crate::parser::parse_one(sql)? {
        ast::Statement::Query(q) => Ok(q),
        _ => Err(Error::internal("a query written by the binder")),
    }
}

/// Columns of types of a database's own, which mean nothing in another, as
/// their text.
pub(crate) fn as_text(b: &mut Bound) {
    let own = |c: &ScopeCol| c.ty.is_some_and(DataType::in_catalog);
    if !b.scope.cols.iter().any(own) {
        return;
    }
    let mut exprs = Vec::with_capacity(b.scope.cols.len());
    for (i, c) in b.scope.cols.iter_mut().enumerate() {
        exprs.push(match own(c) {
            true => {
                c.ty = Some(DataType::Text);
                Expr::Cast(Box::new(Expr::Column(i)), DataType::Text)
            }
            false => Expr::Column(i),
        });
    }
    let input = std::mem::replace(
        &mut b.plan,
        Plan::Values {
            rows: Vec::new(),
            width: 0,
        },
    );
    b.plan = Plan::Project {
        input: Box::new(input),
        exprs,
    };
}

/// Each column of `scope`, of tables read through `txn` in another
/// catalog than the statement's, checked there now: told when it is read,
/// as its origin says nothing here.
fn closed(
    checker: Option<&crate::privileges::Checker>,
    txn: &dyn KvTxn,
    scope: &mut Scope,
) -> Result<()> {
    for c in &mut scope.cols {
        if let (Some(checker), Some((t, col))) = (checker, &c.origin) {
            let kind = crate::privileges::Kind::Table;
            match checker.require(txn, kind, t, crate::privileges::SELECT, Some(col)) {
                Err(e) if e.code == "42501" => c.denied = Some(Box::new(e)),
                r => r?,
            }
        }
        c.origin = None;
    }
    Ok(())
}
