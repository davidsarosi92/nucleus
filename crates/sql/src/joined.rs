// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Writes of a table by the rows of others (PLAN.md §M30 A2): `UPDATE …
//! FROM`, `DELETE … USING` and `MERGE`.
//!
//! The source — the `FROM` items, or `MERGE`'s data source — is a query of
//! its own, planned and run as one, its rows taken in chunks of at most
//! half the statement's `work_mem`.  Each chunk is matched with the target
//! ([`Pairs`]) in one of two ways, by their costs: each source row's
//! matches looked up by the target's key or index the join condition
//! binds, or the target scanned once and each of its rows looked up in a
//! hash table of the chunk's (by the condition's equalities; with none,
//! compared with every one).  Not a join of the planner's: a target row is
//! written by its key, which its columns do not tell where the table has
//! no primary key, and a partitioned table's by its partition.
//!
//! Every match is found, and every new row made, before the first is
//! written: the statement reads what was there when it began.

use std::collections::{HashMap, HashSet};
use std::mem::discriminant;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::ast::{self, BinaryOp, MergeAction, MergeKind, MergeWhen, SelectItem, TableRef};
use crate::binder::{Binder, GivenCte, Scope, ScopeCol, conjunction, conjuncts, default_name};
use crate::catalog::{self, Table};
use crate::dml::{self, CHUNK, Finish, Writer, Written};
use crate::error::{Error, Result};
use crate::exec;
use crate::expr::{Ctx, Expr};
use crate::ext::{Registry, Volatility};
use crate::optimizer::choose_access;
use crate::plan::{Access, Plan};
use crate::policies::Command;
use crate::privileges::{DELETE, INSERT, Kind, UPDATE};
use crate::session::OutColumn;
use crate::spill::{Stash, row_bytes};
use crate::stats::Stats;
use crate::triggers::{self, Event, OnTable, Operation};
use crate::types::{DataType, Row, Value};

/// The table `merge_action()` is a column of, in a `MERGE`'s `RETURNING`
/// scope: no name a statement can write.
pub(crate) const ACTION: &str = "\u{1}merge";

/// The rows a `MERGE` inserts, as the CTE its `INSERT` reads.
const INSERTED: &str = "\u{1}inserted";

type Columns = Vec<(String, Option<DataType>)>;

/// The target's columns, then the source's.
struct Sides {
    /// The source's plan.
    source: Plan,
    /// Both sides' columns.
    scope: Scope,
    /// How many are the target's.
    width: usize,
}

impl Sides {
    fn bind(
        binder: &mut Binder,
        t: &Table,
        alias: Option<&str>,
        from: &[TableRef],
    ) -> Result<Self> {
        let source = binder.from(from)?;
        let mut scope = dml::table_scope_as(t, alias);
        let name = alias.unwrap_or(crate::schemas::plain(&t.name));
        if source
            .scope
            .cols
            .iter()
            // (One of the same name in another schema stands beside it.)
            .filter_map(|c| c.table.as_deref())
            .any(|item| {
                use crate::schemas::{SEPARATOR, plain, split};
                plain(item) == name
                    && (alias.is_some()
                        || !item.contains(SEPARATOR)
                        || split(item) == split(&t.name))
            })
        {
            return Err(Error::duplicate_alias(format!(
                "table name \"{name}\" specified more than once"
            )));
        }
        let width = scope.cols.len();
        scope.cols.extend(source.scope.cols);
        Ok(Self {
            source: source.plan,
            scope,
            width,
        })
    }

    /// The source's columns alone.
    fn source_scope(&self) -> Scope {
        Scope {
            cols: self.scope.cols[self.width..].to_vec(),
            star: Vec::new(),
        }
    }
}

/// Whether `e` may be evaluated in another place or another number of
/// times than it is written: no subquery, nothing volatile.
fn movable(e: &Expr) -> bool {
    let mut ok = !e.has_subquery();
    e.walk(&mut |x| {
        if let Expr::Call(f, _) = x {
            ok &= f.volatility() != Volatility::Volatile;
        }
    });
    ok
}

/// `e` over the source's columns alone, their positions its own.
fn of_source(e: &Expr, width: usize) -> Expr {
    e.map_columns(&|c| Expr::Column(c - width))
}

/// How the rows of a target and a chunk of source rows are matched.
struct Pairs<'a> {
    targets: Vec<&'a Table>,
    /// The target's row policies: what the statement may see of it.
    policy: Option<Expr>,
    /// The condition's conjuncts, over both sides' row.
    conds: Vec<Expr>,
    /// The conjuncts over the target's columns alone.
    own: Option<Expr>,
    /// The path of a target's rows for a source row (its columns
    /// [`Expr::Outer`]s), and what one such lookup costs in scanned rows.
    lookup: Option<(Access, f64)>,
    /// The path of all the target's rows that may match.
    scan: Access,
    /// What a scan costs, in rows (`None`: not known).
    rows: Option<f64>,
    /// The equalities of a target's expression and a source's.
    equal: Vec<(Expr, Expr)>,
}

/// What a match is given to: the target's number, the row's key, the row,
/// the source row's place in the chunk, and both rows as one.
type Match<'m> = &'m mut dyn FnMut(usize, &[u8], &Row, usize, &Row) -> Result<()>;

impl<'a> Pairs<'a> {
    fn new(
        txn: &dyn KvTxn,
        t: &Table,
        targets: Vec<&'a Table>,
        width: usize,
        conds: Vec<Expr>,
        policy: Option<Expr>,
    ) -> Self {
        let st = Stats::new(txn);
        let (mut own, mut bound, mut equal) = (Vec::new(), Vec::new(), Vec::new());
        for c in conds.iter().filter(|c| movable(c)) {
            let cols = c.columns();
            if cols.iter().all(|&c| c < width) {
                own.push(c.clone());
            }
            bound.push(c.map_columns(&|c| {
                if c < width {
                    Expr::Column(c)
                } else {
                    Expr::Outer {
                        depth: 1,
                        index: c - width,
                    }
                }
            }));
            if let Expr::Binary(BinaryOp::Eq, a, b) = c {
                let side = |e: &Expr| {
                    let cols = e.columns();
                    match (
                        cols.iter().any(|&c| c < width),
                        cols.iter().any(|&c| c >= width),
                    ) {
                        (true, false) => Some(true),
                        (false, true) => Some(false),
                        _ => None,
                    }
                };
                match (side(a), side(b)) {
                    (Some(true), Some(false)) => {
                        equal.push(((**a).clone(), of_source(b, width)));
                    }
                    (Some(false), Some(true)) => {
                        equal.push(((**b).clone(), of_source(a, width)));
                    }
                    _ => {}
                }
            }
        }
        let rows = st.of(t).map(|s| s.rows as f64);
        let access = choose_access(t, &bound, Some(&st));
        let lookup = by_source(&access).then(|| {
            let found = conjunction(bound).map_or(1.0, |p| st.selectivity(t, &p));
            // A seek, then the entry and the row of each match.
            (access, 10.0 + 12.0 * rows.unwrap_or(0.0) * found)
        });
        Self {
            targets,
            policy,
            scan: choose_access(t, &own, Some(&st)),
            own: conjunction(own),
            conds,
            lookup,
            rows,
            equal,
        }
    }

    /// Whether `n` source rows are looked up one by one.
    fn looks_up(&self, n: usize) -> Option<&Access> {
        let (access, each) = self.lookup.as_ref()?;
        self.rows
            .is_none_or(|rows| n as f64 * each < rows)
            .then_some(access)
    }

    /// Gives every match of the target's rows with `chunk`'s to `found`.
    fn each(&self, ctx: &Ctx, chunk: &[Row], found: Match) -> Result<()> {
        let visible = |old: &Row| {
            self.policy
                .as_ref()
                .map_or(Ok(true), |p| p.holds(&exec::env(old, ctx, None)))
        };
        let mut both: Row = Vec::new();
        let mut try_pair = |ti: usize, key: &[u8], old: &Row, j: usize| -> Result<()> {
            both.clear();
            both.extend_from_slice(old);
            both.extend_from_slice(&chunk[j]);
            for c in &self.conds {
                if !c.holds(&exec::env(&both, ctx, None))? {
                    return Ok(());
                }
            }
            found(ti, key, old, j, &both)
        };
        if let Some(access) = self.looks_up(chunk.len()) {
            for (j, src) in chunk.iter().enumerate() {
                let outer = exec::env(src, ctx, None);
                for (ti, target) in self.targets.iter().enumerate() {
                    for r in exec::scan(target, access, ctx, Some(&outer))? {
                        let (key, old) = r?;
                        if visible(&old)? {
                            try_pair(ti, &key, &old, j)?;
                        }
                    }
                }
            }
            return Ok(());
        }
        let hashed = self.hash(ctx, chunk)?;
        // The policy before the statement's own conditions: they may tell
        // of a row's values (by an error).
        let first = self.policy.as_ref().or(self.own.as_ref());
        let mut n = 0u64;
        for (ti, target) in self.targets.iter().enumerate() {
            for r in exec::matching(target, &self.scan, first, ctx)? {
                let (key, old) = r?;
                let some = match &hashed {
                    None => None,
                    Some(h) => match h.of(self, ctx, &old)? {
                        Found::Rows(js) => Some(js),
                        Found::Any => None,
                    },
                };
                let mut pair = |j: usize| -> Result<()> {
                    n += 1;
                    if n.is_multiple_of(4096) {
                        crate::budget::check_deadline()?;
                    }
                    try_pair(ti, &key, &old, j)
                };
                match some {
                    Some(js) => js.iter().try_for_each(|&j| pair(j as usize))?,
                    None => (0..chunk.len()).try_for_each(&mut pair)?,
                }
            }
        }
        Ok(())
    }

    /// The chunk's rows by their sides of the equalities; `None` where
    /// there is none, or their values are of several kinds.
    fn hash(&self, ctx: &Ctx, chunk: &[Row]) -> Result<Option<Hashed>> {
        if self.equal.is_empty() {
            return Ok(None);
        }
        let mut kinds = vec![None; self.equal.len()];
        let mut rows: HashMap<Vec<u8>, Vec<u32>> = HashMap::with_capacity(chunk.len());
        'rows: for (j, src) in chunk.iter().enumerate() {
            let env = exec::env(src, ctx, None);
            let mut key = Vec::new();
            for ((_, e), kind) in self.equal.iter().zip(&mut kinds) {
                let v = e.eval(&env)?;
                if v.is_null() {
                    continue 'rows; // equals nothing
                }
                if !keyed_as_equal(&v) || *kind.get_or_insert(discriminant(&v)) != discriminant(&v)
                {
                    return Ok(None);
                }
                crate::encoding::encode_key_value(&mut key, &v);
            }
            rows.entry(key).or_default().push(j as u32);
        }
        Ok(Some(Hashed { kinds, rows }))
    }
}

/// Whether two values of `v`'s kind are equal exactly where their keys
/// are.
fn keyed_as_equal(v: &Value) -> bool {
    matches!(
        v,
        Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::Real(_)
            | Value::Numeric(_)
            | Value::Text(_)
            | Value::Bytea(_)
            | Value::Date(_)
            | Value::Time(_)
            | Value::Timestamp(_)
            | Value::TimestampTz(_)
            | Value::Enum(_)
    )
}

/// A chunk's rows by their equalities' values.
struct Hashed {
    kinds: Vec<Option<std::mem::Discriminant<Value>>>,
    rows: HashMap<Vec<u8>, Vec<u32>>,
}

enum Found<'h> {
    /// Only these may match.
    Rows(&'h [u32]),
    /// Its values are of another kind: any may.
    Any,
}

impl Hashed {
    fn of(&self, pairs: &Pairs, ctx: &Ctx, old: &Row) -> Result<Found<'_>> {
        let env = exec::env(old, ctx, None);
        let mut key = Vec::new();
        for ((e, _), kind) in pairs.equal.iter().zip(&self.kinds) {
            let v = e.eval(&env)?;
            if v.is_null() {
                return Ok(Found::Rows(&[]));
            }
            match kind {
                None => return Ok(Found::Rows(&[])),
                Some(k) if *k != discriminant(&v) => return Ok(Found::Any),
                Some(_) => crate::encoding::encode_key_value(&mut key, &v),
            }
        }
        Ok(Found::Rows(self.rows.get(&key).map_or(&[], Vec::as_slice)))
    }
}

/// Whether `access` is a key range bound by the source row.
fn by_source(access: &Access) -> bool {
    let Access::Key {
        prefix,
        any,
        lower,
        upper,
        ..
    } = access
    else {
        return false;
    };
    let bounds = [lower, upper].into_iter().filter_map(|b| match b {
        std::ops::Bound::Included(e) | std::ops::Bound::Excluded(e) => Some(e),
        std::ops::Bound::Unbounded => None,
    });
    let mut found = false;
    for e in prefix.iter().chain(any).chain(bounds) {
        e.walk(&mut |x| found |= matches!(x, Expr::Outer { .. }));
    }
    found
}

/// Runs `source`, its rows given in chunks.
fn chunks(source: &Plan, ctx: &Ctx, each: &mut dyn FnMut(Vec<Row>) -> Result<()>) -> Result<()> {
    let most = crate::budget::work_mem() / 2;
    let (mut chunk, mut bytes) = (Vec::new(), 0);
    for r in exec::build(source, ctx, None)? {
        let r = r?;
        bytes += row_bytes(&r);
        chunk.push(r);
        if bytes > most {
            each(std::mem::take(&mut chunk))?;
            bytes = 0;
        }
    }
    if chunk.is_empty() {
        return Ok(());
    }
    each(chunk)
}

/// The conjuncts of `filter`, those over the source alone put into its
/// plan; the source's plan, optimized.
fn split(
    binder: &mut Binder,
    sides: &Sides,
    filter: Option<&ast::Expr>,
) -> Result<(Plan, Vec<Expr>)> {
    let mut conds = Vec::new();
    if let Some(f) = filter {
        conjuncts(binder.condition(f, &sides.scope)?, &mut conds);
    }
    let w = sides.width;
    let (of_it, rest): (Vec<_>, Vec<_>) = conds.into_iter().partition(|c| {
        movable(c) && !c.columns().is_empty() && c.columns().iter().all(|&c| c >= w)
    });
    let of_it = of_it.iter().map(|c| of_source(c, w)).collect();
    let source = match conjunction(of_it) {
        None => sides.source.clone(),
        Some(predicate) => Plan::Filter {
            input: Box::new(sides.source.clone()),
            predicate,
        },
    };
    Ok((crate::optimizer::optimize(source, binder.txn()), rest))
}

/// `RETURNING` over `scope`, `*` its columns in the order `all`.
pub(crate) fn returning(
    binder: &mut Binder,
    items: &[SelectItem],
    scope: &Scope,
    all: &[usize],
) -> Result<Option<(Vec<Expr>, Vec<OutColumn>)>> {
    if items.is_empty() {
        return Ok(None);
    }
    let mut out: Vec<(Expr, OutColumn)> = Vec::new();
    let whole = |c: usize| {
        let s = &scope.cols[c];
        let column = OutColumn {
            name: s.name.clone(),
            ty: s.ty.unwrap_or(DataType::Text),
            not_null: false,
        };
        (Expr::Column(c), column)
    };
    // (`*` reads every column: each needs its SELECT.)
    for item in items {
        match item {
            SelectItem::Wildcard => all
                .iter()
                .filter(|&&c| !scope.cols[c].hidden)
                .try_for_each(|&c| binder.read_column(&scope.cols[c]))?,
            SelectItem::QualifiedWildcard(q) => scope
                .cols
                .iter()
                .filter(|c| c.of_table(q))
                .try_for_each(|c| binder.read_column(c))?,
            SelectItem::Expr { .. } | SelectItem::Fields(_) => {}
        }
        match item {
            SelectItem::Wildcard => out.extend(
                all.iter()
                    .filter(|&&c| !scope.cols[c].hidden)
                    .map(|&c| whole(c)),
            ),
            SelectItem::QualifiedWildcard(q) => {
                let before = out.len();
                out.extend(
                    (0..scope.cols.len())
                        .filter(|&c| scope.cols[c].of_table(q))
                        .map(whole),
                );
                if out.len() == before {
                    return Err(Error::undefined_table(format!(
                        "missing FROM-clause entry for table \"{q}\""
                    )));
                }
            }
            SelectItem::Fields(e) => {
                for (x, name, ty) in binder.fields_of(e, |b, e| b.expr(e, scope))? {
                    let column = OutColumn {
                        name,
                        ty,
                        not_null: false,
                    };
                    out.push((x, column));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (x, ty) = binder.expr(expr, scope)?;
                let column = OutColumn {
                    name: alias.clone().unwrap_or_else(|| default_name(expr)),
                    ty: ty.unwrap_or(DataType::Text),
                    not_null: false,
                };
                out.push((x, column));
            }
        }
    }
    Ok(Some(out.into_iter().unzip()))
}

fn given_columns(cols: Vec<OutColumn>) -> Columns {
    cols.into_iter().map(|c| (c.name, Some(c.ty))).collect()
}

/// Evaluates `exprs` over each row stashed.
pub(crate) fn projected(
    txn: &dyn KvTxn,
    reg: &Registry,
    params: &[Value],
    ret: Option<(Vec<Expr>, Vec<OutColumn>)>,
    rows: Stash,
) -> Result<Option<(Columns, Vec<Row>)>> {
    let Some((exprs, cols)) = ret else {
        return Ok(None);
    };
    let ctx = Ctx::new(txn, reg, params);
    let rows = rows
        .seal()?
        .into_iter()
        .map(|r| dml::project(&exprs, &r?, &ctx))
        .collect::<Result<_>>()?;
    Ok(Some((given_columns(cols), rows)))
}

/// What the statement may see of `t`: the rows its `SELECT` policies and
/// `command`'s let it.
fn policy(binder: &Binder, t: &Table, command: Command) -> Result<Option<Expr>> {
    let of = |c| dml::row_policy(binder, t, c);
    Ok(conjunction(
        [of(Command::Select)?, of(command)?]
            .into_iter()
            .flatten()
            .collect(),
    ))
}

/// Takes the rows of an update's or a delete's stash, `CHUNK` at a time.
fn in_chunks(
    rows: Stash,
    many: usize,
    mut each: impl FnMut(Vec<(usize, Vec<u8>, Row)>) -> Result<()>,
) -> Result<()> {
    let mut chunk = Vec::with_capacity(CHUNK);
    for r in rows.seal()? {
        let mut r = r?;
        let ti = dml::table_number(&r)?;
        let key = dml::take_key(&mut r, 1)?;
        r.drain(..2);
        chunk.push((ti, key, r));
        if chunk.len() >= many {
            each(std::mem::take(&mut chunk))?;
        }
    }
    each(chunk)
}

/// An old row and its new one, stashed as `[table, key, old…, new…]`,
/// written.  Where triggers see them first, what `RETURNING` reads after
/// the row follows it, and the rows as they were written go to `out`.
/// How many were not.
fn write_updates(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    w: &Writer,
    fin: &Finish,
    rows: Stash,
    out: &mut Stash,
) -> Result<u64> {
    let width = w.table.columns.len();
    let before = w.before(Event::Update);
    let mut kept = 0;
    let many = if before { w.together() } else { CHUNK };
    in_chunks(rows, many, |chunk| {
        let mut changes = Vec::with_capacity(chunk.len());
        for (ti, key, mut old) in chunk {
            let mut new = old.split_off(width);
            if before {
                let mut rest = new.split_off(width);
                match fin.updated(txn, reg, w, ti, &old, new)? {
                    Some(n) => new = n,
                    None => {
                        kept += 1;
                        continue;
                    }
                }
                if !rest.is_empty() {
                    let mut r = new.clone();
                    r.append(&mut rest);
                    out.push(r)?;
                }
            }
            changes.push((ti, key, old, new));
        }
        dml::apply_updates(txn, reg, w, changes, fin)
    })?;
    Ok(kept)
}

/// Rows stashed as `[table, key, row…]`, deleted; the same.
fn write_deletes(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    targets: &[Table],
    rows: Stash,
    out: &mut Stash,
) -> Result<u64> {
    let on = (targets.iter())
        .map(|t| triggers::armed(&*txn, reg, t))
        .collect::<Result<Vec<_>>>()?;
    let many = deleting(&on);
    let mut kept = 0;
    in_chunks(rows, many.unwrap_or(CHUNK), |chunk| {
        let mut by: Vec<Vec<(Vec<u8>, Row)>> = vec![Vec::new(); targets.len()];
        for (ti, key, mut row) in chunk {
            if many.is_some() {
                let mut rest = row.split_off(targets[ti].columns.len());
                if !dml::may_delete(txn, reg, on[ti].as_ref(), &row)? {
                    kept += 1;
                    continue;
                }
                if !rest.is_empty() {
                    let mut r = row.clone();
                    r.append(&mut rest);
                    out.push(r)?;
                }
            }
            by[ti].push((key, row));
        }
        for (target, rows) in targets.iter().zip(&by) {
            if !rows.is_empty() {
                crate::routines::untouched(target, rows.iter().map(|(k, _)| &k[..]))?;
                dml::delete_rows(txn, reg, target, rows)?;
            }
        }
        Ok(())
    })?;
    Ok(kept)
}

/// How many rows are deleted at once where triggers see each first
/// (`None`: none does).
fn deleting(on: &[Option<Arc<OnTable>>]) -> Option<usize> {
    let of = on.iter().flatten().filter(|on| on.before(Event::Delete));
    of.map(|on| on.together()).min()
}

/// `[ti, key]`, then `rows`' values.
fn stashed(ti: usize, key: &[u8], rows: &[&[Value]]) -> Row {
    let mut out = Vec::with_capacity(2 + rows.iter().map(|r| r.len()).sum::<usize>());
    out.push(Value::Int(ti as i64));
    out.push(Value::Bytea(key.into()));
    for r in rows {
        out.extend_from_slice(r);
    }
    out
}

/// A source's run context: the columns its plan needs.
fn source_ctx<'a>(txn: &'a dyn KvTxn, reg: &'a Registry, params: &'a [Value], p: &Plan) -> Ctx<'a> {
    let mut ctx = Ctx::new(txn, reg, params);
    ctx.needed = crate::prune::needed(p);
    ctx
}

/// `UPDATE t SET … FROM …`: each target row that matches some source row
/// updated once, by the first match found (which of several is not said,
/// as in PostgreSQL).
#[allow(clippy::too_many_arguments)]
pub(crate) fn update(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    t: &Table,
    alias: Option<&str>,
    assignments: &[(String, ast::Expr)],
    from: &[TableRef],
    filter: Option<&ast::Expr>,
    items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let width = t.columns.len();
    let (changes, writer, check, ret, mut out, count, _op) = {
        let ro: &dyn KvTxn = &*txn;
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        let sides = Sides::bind(&mut binder, t, alias, from)?;
        let sets = dml::bind_sets(&mut binder, t, assignments, &sides.scope, None)?;
        let (source, conds) = split(&mut binder, &sides, filter)?;
        let all: Vec<usize> = (0..sides.scope.cols.len()).collect();
        let ret = returning(&mut binder, items, &sides.scope, &all)?;
        let check = dml::new_row_check(&binder, t, Command::Update)?;
        let policy = policy(&binder, t, Command::Update)?;
        let writer = Writer::new(ro, reg, t.clone())?;
        let set = sets.iter().map(|s| s.0).collect();
        let op = Operation::begin(ro, reg, t, &[Event::Update], set)?;
        let before = writer.before(Event::Update);
        let ctx = Ctx::new(ro, reg, params);
        let (mut changes, mut out) = (Stash::new(), Stash::new());
        let mut done: HashSet<(usize, Vec<u8>)> = HashSet::new();
        {
            let pairs = Pairs::new(ro, t, writer.targets(), width, conds, policy);
            chunks(
                &source,
                &source_ctx(ro, reg, params, &source),
                &mut |chunk| {
                    pairs.each(&ctx, &chunk, &mut |ti, key, old, j, both| {
                        if !done.insert((ti, key.to_vec())) {
                            return Ok(());
                        }
                        let env = exec::env(both, &ctx, None);
                        let mut new = old.clone();
                        for (c, e) in &sets {
                            new[*c] = dml::assign(ro, e.eval(&env)?, t, *c)?;
                        }
                        if before {
                            let rest: &[Value] = if ret.is_some() { &chunk[j] } else { &[] };
                            return changes.push(stashed(ti, key, &[old, &new, rest]));
                        }
                        writer.complete(&mut new, &ctx)?;
                        dml::admit(&check, t, &new, &ctx)?;
                        changes.push(stashed(ti, key, &[old, &new]))?;
                        if ret.is_some() {
                            new.extend_from_slice(&chunk[j]);
                            out.push(new)?;
                        }
                        Ok(())
                    })
                },
            )?;
        }
        (changes, writer, check, ret, out, done.len() as u64, op)
    };
    crate::routines::settle(txn)?;
    let fin = Finish {
        check: &check,
        via: None,
        params,
    };
    let kept = write_updates(txn, reg, &writer, &fin, changes, &mut out)?;
    let returning = projected(&*txn, reg, params, ret, out)?;
    Ok(Written {
        count: count - kept,
        returning,
    })
}

/// `DELETE FROM t USING …`: each target row that matches some source row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn delete(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    t: &Table,
    alias: Option<&str>,
    using: &[TableRef],
    filter: Option<&ast::Expr>,
    items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let width = t.columns.len();
    let (gone, targets, ret, mut out, count, _op) = {
        let ro: &dyn KvTxn = &*txn;
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        if let Some(c) = binder.checker() {
            c.require(ro, Kind::Table, &t.name, DELETE, None)?;
        }
        let sides = Sides::bind(&mut binder, t, alias, using)?;
        let (source, conds) = split(&mut binder, &sides, filter)?;
        let all: Vec<usize> = (0..sides.scope.cols.len()).collect();
        let ret = returning(&mut binder, items, &sides.scope, &all)?;
        let policy = policy(&binder, t, Command::Delete)?;
        let targets = targets_of(ro, t)?;
        let op = Operation::begin(ro, reg, t, &[Event::Delete], Vec::new())?;
        let before = deletes_apart(ro, reg, &targets)?;
        let ctx = Ctx::new(ro, reg, params);
        let (mut gone, mut out) = (Stash::new(), Stash::new());
        let mut done: HashSet<(usize, Vec<u8>)> = HashSet::new();
        let pairs = Pairs::new(ro, t, targets.iter().collect(), width, conds, policy);
        chunks(
            &source,
            &source_ctx(ro, reg, params, &source),
            &mut |chunk| {
                pairs.each(&ctx, &chunk, &mut |ti, key, old, _, both| {
                    if !done.insert((ti, key.to_vec())) {
                        return Ok(());
                    }
                    if before && ret.is_some() {
                        return gone.push(stashed(ti, key, &[both]));
                    }
                    gone.push(stashed(ti, key, &[old]))?;
                    if ret.is_some() {
                        out.push(both.clone())?;
                    }
                    Ok(())
                })
            },
        )?;
        drop(pairs);
        (gone, targets, ret, out, done.len() as u64, op)
    };
    crate::routines::settle(txn)?;
    let kept = write_deletes(txn, reg, &targets, gone, &mut out)?;
    let returning = projected(&*txn, reg, params, ret, out)?;
    Ok(Written {
        count: count - kept,
        returning,
    })
}

/// Whether triggers see `targets`' rows before they are deleted.
fn deletes_apart(txn: &dyn KvTxn, reg: &Registry, targets: &[Table]) -> Result<bool> {
    let on = (targets.iter())
        .map(|t| triggers::armed(txn, reg, t))
        .collect::<Result<Vec<_>>>()?;
    Ok(deleting(&on).is_some())
}

/// The tables `t`'s rows are in: itself, or its partitions.
fn targets_of(txn: &dyn KvTxn, t: &Table) -> Result<Vec<Table>> {
    match &t.partition_by {
        None => Ok(vec![t.clone()]),
        Some(_) => crate::partition::partitions(txn, t),
    }
}

/// A `MERGE`'s clause, bound.
struct When {
    kind: MergeKind,
    /// Over the rows its kind has: both, the source's, or the target's.
    condition: Option<Expr>,
    action: Act,
}

enum Act {
    Nothing,
    Delete,
    Update(Vec<(usize, Expr)>),
    /// The columns given and their values, over the source's row.
    Insert {
        columns: Vec<usize>,
        values: Vec<Expr>,
        overriding: Option<ast::Overriding>,
    },
}

/// A `MERGE`, bound.
struct Merge {
    sides: Sides,
    on: Expr,
    whens: Vec<When>,
    ret: Option<(Vec<Expr>, Vec<OutColumn>)>,
}

fn bind_merge(
    binder: &mut Binder,
    t: &Table,
    alias: Option<&str>,
    source: &TableRef,
    on: &ast::Expr,
    clauses: &[MergeWhen],
    items: &[SelectItem],
) -> Result<Merge> {
    let sides = Sides::bind(binder, t, alias, std::slice::from_ref(source))?;
    let on = binder.condition(on, &sides.scope)?;
    let (of_target, of_source) = (dml::table_scope_as(t, alias), sides.source_scope());
    let mut whens = Vec::with_capacity(clauses.len());
    for c in clauses {
        if whens
            .iter()
            .any(|w: &When| w.kind == c.kind && w.condition.is_none())
        {
            return Err(Error::syntax(
                "unreachable WHEN clause specified after unconditional WHEN clause",
            ));
        }
        let scope = match c.kind {
            MergeKind::Matched => &sides.scope,
            MergeKind::NotMatched => &of_source,
            MergeKind::NotMatchedBySource => &of_target,
        };
        let require = |privilege, column: Option<&str>| match binder.checker() {
            Some(ch) => ch.require(binder.txn(), Kind::Table, &t.name, privilege, column),
            None => Ok(()),
        };
        let action = match &c.action {
            MergeAction::Nothing => Act::Nothing,
            MergeAction::Delete => {
                require(DELETE, None)?;
                Act::Delete
            }
            MergeAction::Update(sets) => {
                for (name, _) in sets {
                    require(UPDATE, Some(name))?;
                }
                Act::Update(dml::bind_sets(binder, t, sets, scope, None)?)
            }
            MergeAction::Insert {
                columns,
                overriding,
                values,
            } => {
                let targets = dml::target_columns(t, columns)?;
                let values = values.as_deref().unwrap_or_default();
                if values.len() > targets.len() {
                    return Err(Error::syntax(
                        "INSERT has more expressions than target columns",
                    ));
                }
                if columns.is_some() && values.len() < targets.len() {
                    return Err(Error::syntax(
                        "INSERT has more target columns than expressions",
                    ));
                }
                for &c in &targets {
                    require(INSERT, Some(&t.columns[c].name))?;
                }
                let (mut given, mut bound) = (Vec::new(), Vec::new());
                for (&c, v) in targets.iter().zip(values) {
                    // DEFAULT: as if the column were not named.
                    if matches!(v, ast::Expr::Default) {
                        continue;
                    }
                    if let ast::Expr::Param(n) = v {
                        binder.note_param(n - 1, Some(t.columns[c].ty));
                    }
                    given.push(c);
                    bound.push(binder.expr(v, scope)?.0);
                }
                Act::Insert {
                    columns: given,
                    values: bound,
                    overriding: *overriding,
                }
            }
        };
        whens.push(When {
            kind: c.kind,
            condition: c
                .condition
                .as_ref()
                .map(|e| binder.condition(e, scope))
                .transpose()?,
            action,
        });
    }
    // RETURNING: the source's columns, then the target's (as
    // PostgreSQL's `*`), and what was done.
    let mut scope = Scope {
        cols: sides.scope.cols.clone(),
        star: Vec::new(),
    };
    let n = scope.cols.len();
    scope.cols.push(ScopeCol {
        table: Some(ACTION.into()),
        name: "merge_action".into(),
        ty: Some(DataType::Text),
        hidden: true,
        origin: None,
        denied: None,
        not_null: true,
    });
    let all: Vec<usize> = (sides.width..n).chain(0..sides.width).collect();
    let ret = returning(binder, items, &scope, &all)?;
    Ok(Merge {
        sides,
        on,
        whens,
        ret,
    })
}

/// `MERGE INTO t USING source ON … WHEN …`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    alias: Option<&str>,
    source: &TableRef,
    on: &ast::Expr,
    clauses: &[MergeWhen],
    items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let t = &catalog::table(&*txn, table)?;
    crate::chunk_tables::refuse(t, "merge into")?;
    crate::matview::refuse(t, "merge into")?;
    if crate::stream::is_stream(t) {
        return Err(Error::feature("MERGE into a stream"));
    }
    let width = t.columns.len();
    // What is to be done, found before any of it is.
    let mut updates = Stash::new();
    let mut deletes = Stash::new();
    // `[clause, source row…, values…]`.
    let mut inserts = Stash::new();
    let mut out = Stash::new();
    let mut count = 0u64;
    let (m, writer, check, targets, wide, _op) = {
        let ro: &dyn KvTxn = &*txn;
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        let m = bind_merge(&mut binder, t, alias, source, on, clauses, items)?;
        let wide = m.sides.scope.cols.len() - width;
        let source = crate::optimizer::optimize(m.sides.source.clone(), ro);
        let mut conds = Vec::new();
        conjuncts(m.on.clone(), &mut conds);
        let check = dml::new_row_check(&binder, t, Command::Update)?;
        let of_update = dml::row_policy(&binder, t, Command::Update)?;
        let of_delete = dml::row_policy(&binder, t, Command::Delete)?;
        let seen = dml::row_policy(&binder, t, Command::Select)?;
        let writer = Writer::new(ro, reg, t.clone())?;
        let targets = targets_of(ro, t)?;
        let mut events = Vec::new();
        let mut set: Vec<usize> = Vec::new();
        for e in [Event::Insert, Event::Update, Event::Delete] {
            let does = |w: &When| match &w.action {
                Act::Insert { .. } => e == Event::Insert,
                Act::Update(_) => e == Event::Update,
                Act::Delete => e == Event::Delete,
                _ => false,
            };
            if m.whens.iter().any(does) {
                events.push(e);
            }
        }
        for w in &m.whens {
            if let Act::Update(sets) = &w.action {
                set.extend(sets.iter().map(|s| s.0));
            }
        }
        let op = Operation::begin(ro, reg, t, &events, set)?;
        let updates_apart = writer.before(Event::Update);
        let deletes_apart = deletes_apart(ro, reg, &targets)?;
        let ctx = Ctx::new(ro, reg, params);
        let orphans = m
            .whens
            .iter()
            .any(|w| w.kind == MergeKind::NotMatchedBySource);
        let returned = m.ret.is_some();
        // The rows acted on; the rows matched, where those that are not
        // are asked for.
        let mut acted: HashSet<(usize, Vec<u8>)> = HashSet::new();
        let mut matched: HashSet<(usize, Vec<u8>)> = HashSet::new();
        let first = |kind: MergeKind, row: &Row| -> Result<Option<usize>> {
            for (i, w) in m.whens.iter().enumerate().filter(|(_, w)| w.kind == kind) {
                let holds = match &w.condition {
                    None => true,
                    Some(c) => c.holds(&exec::env(row, &ctx, None))?,
                };
                if holds {
                    return Ok(Some(i));
                }
            }
            Ok(None)
        };
        // Clause `i` done to a target's row: `row` what its expressions
        // read, `src` the source's part of it.
        let mut act = |i: usize, ti: usize, key: &[u8], old: &Row, row: &Row, src: &[Value]| {
            let when = &m.whens[i];
            let (policy, action) = match &when.action {
                Act::Update(_) => (&of_update, "UPDATE"),
                Act::Delete => (&of_delete, "DELETE"),
                _ => return Ok(()),
            };
            if when.kind == MergeKind::Matched && !acted.insert((ti, key.to_vec())) {
                return Err(
                    Error::cardinality("MERGE command cannot affect row a second time").with_hint(
                        "Ensure that not more than one source row matches any one target row.",
                    ),
                );
            }
            if let Some(p) = policy
                && !p.holds(&exec::env(old, &ctx, None))?
            {
                return Err(Error::insufficient_privilege(format!(
                    "target row violates row-level security policy (USING expression) for table \"{}\"",
                    t.name
                )));
            }
            count += 1;
            let apart = match &when.action {
                Act::Delete => deletes_apart,
                _ => updates_apart,
            };
            let action = Value::Text(action.into());
            let rest: Vec<Value> = match apart && returned {
                true => src.iter().cloned().chain([action.clone()]).collect(),
                false => Vec::new(),
            };
            let now = if let Act::Update(sets) = &when.action {
                let env = exec::env(row, &ctx, None);
                let mut new = old.clone();
                for (c, e) in sets {
                    new[*c] = dml::assign(ro, e.eval(&env)?, t, *c)?;
                }
                if !apart {
                    writer.complete(&mut new, &ctx)?;
                    dml::admit(&check, t, &new, &ctx)?;
                }
                updates.push(stashed(ti, key, &[old, &new, &rest]))?;
                new
            } else {
                deletes.push(stashed(ti, key, &[old, &rest]))?;
                old.clone()
            };
            if returned && !apart {
                let mut r = now;
                r.extend_from_slice(src);
                r.push(action);
                out.push(r)?;
            }
            Ok(())
        };
        {
            let pairs = Pairs::new(ro, t, targets.iter().collect(), width, conds, seen.clone());
            chunks(
                &source,
                &source_ctx(ro, reg, params, &source),
                &mut |chunk| {
                    let mut met = vec![false; chunk.len()];
                    pairs.each(&ctx, &chunk, &mut |ti, key, old, j, both| {
                        met[j] = true;
                        if orphans {
                            matched.insert((ti, key.to_vec()));
                        }
                        match first(MergeKind::Matched, both)? {
                            Some(i) => act(i, ti, key, old, both, &chunk[j]),
                            None => Ok(()),
                        }
                    })?;
                    for (src, _) in chunk.iter().zip(&met).filter(|(_, met)| !**met) {
                        let Some(i) = first(MergeKind::NotMatched, src)? else {
                            continue;
                        };
                        let Act::Insert {
                            columns, values, ..
                        } = &m.whens[i].action
                        else {
                            continue;
                        };
                        let env = exec::env(src, &ctx, None);
                        let mut r = Vec::with_capacity(1 + wide + values.len());
                        r.push(Value::Int(i as i64));
                        r.extend_from_slice(src);
                        for (&c, v) in columns.iter().zip(values) {
                            r.push(dml::assign(ro, v.eval(&env)?, t, c)?);
                        }
                        inserts.push(r)?;
                    }
                    Ok(())
                },
            )?;
        }
        if orphans {
            let nothing = vec![Value::Null; wide];
            for (ti, target) in targets.iter().enumerate() {
                for r in exec::matching(target, &Access::Full, seen.as_ref(), &ctx)? {
                    let (key, old) = r?;
                    if matched.contains(&(ti, key.clone())) {
                        continue;
                    }
                    if let Some(i) = first(MergeKind::NotMatchedBySource, &old)? {
                        act(i, ti, &key, &old, &old, &nothing)?;
                    }
                }
            }
        }
        (m, writer, check, targets, wide, op)
    };
    // The rows gone first, then those changed, then the new: a key given
    // up may be taken.
    crate::routines::settle(txn)?;
    let fin = Finish {
        check: &check,
        via: None,
        params,
    };
    count -= write_deletes(txn, reg, &targets, deletes, &mut out)?;
    count -= write_updates(txn, reg, &writer, &fin, updates, &mut out)?;
    let mut waiting: Vec<Row> = Vec::new();
    let mut clause = 0;
    // (A row left out by a trigger is told from the others: one at a time.)
    let many = match writer.before(Event::Insert) {
        true => 1,
        false => CHUNK,
    };
    let mut insert = |txn: &mut dyn KvTxn, i: usize, rows: Vec<Row>| -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let action = &m.whens[i].action;
        let (n, done) = insert_clause(txn, reg, t, action, &rows, wide, m.ret.is_some())?;
        count += n;
        for (mut r, src) in done.into_iter().zip(rows) {
            r.extend(src.into_iter().take(wide));
            r.push(Value::Text("INSERT".into()));
            out.push(r)?;
        }
        Ok(())
    };
    for r in inserts.seal()? {
        let mut r = r?;
        let i = dml::table_number(&r)?;
        r.remove(0);
        if i != clause || waiting.len() == many {
            insert(txn, clause, std::mem::take(&mut waiting))?;
            clause = i;
        }
        waiting.push(r);
    }
    insert(txn, clause, waiting)?;
    let returning = projected(&*txn, reg, params, m.ret, out)?;
    Ok(Written { count, returning })
}

/// Inserts `rows` (each the source's row, `wide` values, then the
/// clause's) as `INSERT` does: how many, and the rows as stored where they
/// are asked for.
fn insert_clause(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    t: &Table,
    action: &Act,
    rows: &[Row],
    wide: usize,
    returned: bool,
) -> Result<(u64, Vec<Row>)> {
    let Act::Insert {
        columns,
        overriding,
        ..
    } = action
    else {
        return Err(Error::internal("a MERGE's insert without its clause"));
    };
    let items = if returned {
        vec![SelectItem::Wildcard]
    } else {
        Vec::new()
    };
    let names = Some(columns.iter().map(|&c| t.columns[c].name.clone()).collect());
    let (names, source, given) = if columns.is_empty() {
        let q = ast::Query {
            with: None,
            body: ast::SetExpr::Values(vec![vec![]; rows.len()]),
            order_by: vec![],
            limit: None,
            offset: None,
            locking: Vec::new(),
        };
        (None, q, Vec::new())
    } else {
        let given = GivenCte::Rows {
            name: INSERTED.into(),
            aliases: Vec::new(),
            columns: columns
                .iter()
                .map(|&c| (t.columns[c].name.clone(), Some(t.columns[c].ty)))
                .collect(),
            rows: rows.iter().map(|r| r[wide..].to_vec()).collect(),
        };
        let read = crate::parser::parse_one(&format!("SELECT * FROM \"{INSERTED}\""))?;
        let ast::Statement::Query(q) = read else {
            return Err(Error::internal("the rows a MERGE inserts"));
        };
        (names, q, vec![given])
    };
    let w = dml::insert(
        txn,
        reg,
        &t.name,
        None,
        &names,
        *overriding,
        &source,
        None,
        &items,
        &[],
        &given,
    )?;
    let rows = w.returning.map_or_else(Vec::new, |(_, rows)| rows);
    Ok((w.count, rows))
}

/// The columns `stmt` returns, its parameters' types noted: an `UPDATE …
/// FROM`, a `DELETE … USING` or a `MERGE`.
pub(crate) fn describe(
    binder: &mut Binder,
    stmt: &ast::Statement,
) -> Result<Option<Vec<OutColumn>>> {
    use ast::Statement as S;
    let ret = match stmt {
        S::Update {
            table,
            alias,
            assignments,
            from,
            filter,
            returning: items,
        } => {
            let t = catalog::table(binder.txn(), table)?;
            let sides = Sides::bind(binder, &t, alias.as_deref(), from)?;
            dml::bind_sets(binder, &t, assignments, &sides.scope, None)?;
            split(binder, &sides, filter.as_ref())?;
            let all: Vec<usize> = (0..sides.scope.cols.len()).collect();
            returning(binder, items, &sides.scope, &all)?
        }
        S::Delete {
            table,
            alias,
            using,
            filter,
            returning: items,
        } => {
            let t = catalog::table(binder.txn(), table)?;
            let sides = Sides::bind(binder, &t, alias.as_deref(), using)?;
            split(binder, &sides, filter.as_ref())?;
            let all: Vec<usize> = (0..sides.scope.cols.len()).collect();
            returning(binder, items, &sides.scope, &all)?
        }
        S::Merge {
            table,
            alias,
            source,
            on,
            clauses,
            returning: items,
        } => {
            let t = catalog::table(binder.txn(), table)?;
            bind_merge(binder, &t, alias.as_deref(), source, on, clauses, items)?.ret
        }
        _ => return Err(Error::internal("not a write joined with other tables")),
    };
    Ok(ret.map(|(_, cols)| cols))
}

/// `EXPLAIN` of the same statements: how the source is read and how the
/// target's rows are found, as for the source's estimated rows.
pub(crate) fn explain(
    txn: &dyn KvTxn,
    reg: &Registry,
    stmt: &ast::Statement,
) -> Result<Vec<String>> {
    use ast::Statement as S;
    let mut binder = Binder::new(txn, reg).checked();
    let (verb, table, alias, from, filter, merge) = match stmt {
        S::Update {
            table,
            alias,
            from,
            filter,
            ..
        } => ("Update", table, alias, &from[..], filter.as_ref(), false),
        S::Delete {
            table,
            alias,
            using,
            filter,
            ..
        } => ("Delete", table, alias, &using[..], filter.as_ref(), false),
        S::Merge {
            table,
            alias,
            source,
            on,
            ..
        } => (
            "Merge",
            table,
            alias,
            std::slice::from_ref(&**source),
            Some(on),
            true,
        ),
        _ => return Err(Error::internal("not a write joined with other tables")),
    };
    let t = catalog::table(txn, table)?;
    let sides = Sides::bind(&mut binder, &t, alias.as_deref(), from)?;
    let (source, conds) = if merge {
        let mut conds = Vec::new();
        if let Some(on) = filter {
            conjuncts(binder.condition(on, &sides.scope)?, &mut conds);
        }
        (crate::optimizer::optimize(sides.source.clone(), txn), conds)
    } else {
        split(&mut binder, &sides, filter)?
    };
    let source = crate::stats::annotate(txn, source)?;
    let n = crate::optimizer::estimate(&source, &Stats::new(txn));
    let pairs = Pairs::new(txn, &t, vec![&t], sides.width, conds, None);
    let (how, access, filter) = match pairs.looks_up(n as usize) {
        Some(a) => ("looked up by each source row", a.clone(), None),
        None if pairs.equal.is_empty() => (
            "each compared with the source's rows",
            pairs.scan,
            pairs.own,
        ),
        None => (
            "looked up in a hash table of the source's",
            pairs.scan,
            pairs.own,
        ),
    };
    let scan = Plan::Scan {
        table: t.clone(),
        access,
        filter,
        estimate: None,
    };
    let mut out = vec![format!("{verb} on {}: its rows {how}", t.name)];
    let indented = |p: &Plan| p.explain().into_iter().map(|l| format!("  {l}"));
    out.extend(indented(&scan));
    out.extend(indented(&source));
    Ok(out)
}
