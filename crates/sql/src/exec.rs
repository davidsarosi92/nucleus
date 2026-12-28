// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The executor: plans run as iterators over rows (Volcano style).
//! Joins materialise their right input once; sorts and aggregates their
//! whole input.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ops::Bound;
use std::rc::Rc;

use nucleus_kv::prefix_end;

use crate::ast::SetOp;
use crate::catalog::{Table, row_key};
use crate::encoding::encode_key_value;
use crate::error::{Error, Result};
use crate::expr::{Ctx, Env, Expr};
use crate::ext::{Accumulator, CallContext};
use crate::plan::{Access, Agg, JoinAlgo, JoinType, Plan, SortKey, TableFunc};
use crate::types::{DataType, Row, Value};

/// A stream of rows.
pub type Rows<'a> = Box<dyn Iterator<Item = Result<Row>> + 'a>;

/// Runs `plan` to completion.
pub fn collect(plan: &Plan, ctx: &Ctx, outer: Option<&Env>) -> Result<Vec<Row>> {
    build(plan, ctx, outer)?.collect()
}

/// The environment a row is evaluated in.
pub fn env<'a>(row: &'a [Value], ctx: &'a Ctx<'a>, outer: Option<&'a Env<'a>>) -> Env<'a> {
    Env { row, outer, ctx }
}

/// `e` with each call that reads no row — of constants, parameters and
/// the enclosing rows (fixed while this plan runs: it is built again for
/// each), not volatile — evaluated now, once for a plan's run rather than
/// once a row: a stable function is the same within a statement (an
/// `embed('…', m)` beside each row's vector in a ranking's projection was
/// a model-cache lookup a row, a third of `recall()`'s time; PLAN.md
/// §M14.24 R4).  A call that fails now is left to fail on its row.
/// `None` when there is none to evaluate, or when `e` holds a subquery:
/// a copy's plan is not the plan the statement's maps know by address
/// (its columns needed, its measurements, its cached rows).
fn row_free_evaluated(e: &Expr, ctx: &Ctx, outer: Option<&Env>) -> Option<Expr> {
    let fixed = |x: &Expr| {
        matches!(x, Expr::Call(f, args)
            if f.volatility() != crate::ext::Volatility::Volatile
                && !args.is_empty()
                && args
                    .iter()
                    .all(|a| matches!(a, Expr::Literal(_) | Expr::Param(_) | Expr::Outer { .. })))
    };
    let (mut any, mut sub) = (false, false);
    e.walk(&mut |x| {
        any |= fixed(x);
        sub |= matches!(x, Expr::Subquery(_));
    });
    if !any || sub {
        return None;
    }
    let mut e = e.clone();
    let none = env(&[], ctx, outer);
    e.walk_mut(&mut |x| {
        if fixed(x)
            && let Ok(v) = x.eval(&none)
        {
            *x = Expr::Literal(v);
        }
    });
    Some(e)
}

/// What a foreign scan `plan` (a [`Plan::Foreign`]) asks of its source:
/// its sent conjuncts and a join's keys handed down (a bind join's, a
/// dynamic filter), the columns read, its limit and order.
pub(crate) fn foreign_request(plan: &Plan, ctx: &Ctx) -> crate::foreign::Request {
    let Plan::Foreign {
        pushed,
        limit,
        order,
        ..
    } = plan
    else {
        return crate::foreign::Request::default();
    };
    // A join's keys handed down (a bind join's, a dynamic filter).
    let bound = ctx
        .foreign_keys
        .borrow()
        .get(&(plan as *const Plan as usize))
        .cloned()
        .unwrap_or_default();
    let pushed: Vec<crate::foreign::Conjunct> = pushed.iter().cloned().chain(bound).collect();
    // Only the columns the plan reads (`prune`), and those the
    // sent conjuncts test.
    let columns = ctx
        .needed
        .get(&(plan as *const Plan as usize))
        .map(|wanted| {
            let mut cs: Vec<usize> = wanted
                .iter()
                .enumerate()
                .filter(|(i, w)| {
                    **w || pushed.iter().any(|c| c.column() == *i)
                        || order.iter().any(|o| o.column() == *i)
                })
                .map(|(i, _)| i)
                .collect();
            cs.dedup();
            cs
        });
    crate::foreign::Request {
        columns,
        conjuncts: pushed,
        limit: *limit,
        order: if limit.is_some() {
            order.clone()
        } else {
            Vec::new()
        },
        aggregate: None,
        join: None,
        sample: None,
    }
}

/// Builds the iterator for `plan` (measured under `EXPLAIN ANALYZE`).
pub fn build<'a>(plan: &'a Plan, ctx: &'a Ctx<'a>, outer: Option<&'a Env<'a>>) -> Result<Rows<'a>> {
    match ctx.profile {
        Some(p) => p.measure(plan, || build_node(plan, ctx, outer)),
        None => build_node(plan, ctx, outer),
    }
}

fn build_node<'a>(
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    // A batch at a time where it can be (PLAN.md §M14.20).
    match plan {
        Plan::Scan { .. }
        | Plan::Filter { .. }
        | Plan::Secure { .. }
        | Plan::Project { .. }
        | Plan::Foreign { .. } => {
            if let Some(rows) = crate::vector::rows(plan, ctx, outer)? {
                return Ok(rows);
            }
        }
        Plan::Aggregate { input, group, aggs } => {
            // Where the rows are kept, if the store aggregates (§M22 Q2).
            if let Some(rows) = crate::fragment::aggregate(input, group, aggs, ctx, outer)? {
                return Ok(rows);
            }
            if let Some(rows) = crate::vector::aggregate(input, plan, group, aggs, ctx, outer)? {
                return Ok(rows);
            }
        }
        _ => {}
    }
    Ok(match plan {
        Plan::Scan {
            table,
            access,
            filter,
            ..
        } => {
            // Only the columns the plan reads (`prune`).
            let wanted = ctx.needed.get(&(plan as *const Plan as usize));
            // The hash joins' key filters first, as a pipeline has them.
            let keys = crate::keyfilter::of_scan(ctx, plan);
            // The ranked value past the table's columns (§M14.21 T5c):
            // the index's, or computed where it did not rank.
            let value = match access {
                Access::Method {
                    rank: Some(crate::plan::MethodRank { value: Some(v), .. }),
                    ..
                } => Some(v),
                _ => None,
            };
            let valued = move |rows: Rows<'a>| -> Rows<'a> {
                let Some(v) = value else { return rows };
                Box::new(rows.map(move |r| {
                    let mut row = r?;
                    let x = v.eval(&env(&row, ctx, outer))?;
                    row.push(x);
                    Ok(row)
                }))
            };
            if let Some((rows, ranked)) = method_rows(
                table,
                access,
                filter.as_ref(),
                keys.clone(),
                wanted,
                ctx,
                outer,
            )? {
                return Ok(if ranked { rows } else { valued(rows) });
            }
            // Where the index could not tell the rows: the filter's
            // B-tree range when it has one, else every row (and the
            // condition a method's index would have served).
            let (access, served) = unserved(access);
            let filter = match (served, filter) {
                (Some(c), Some(f)) => Some(Expr::Binary(
                    crate::ast::BinaryOp::And,
                    Box::new(c.clone()),
                    Box::new(f.clone()),
                )),
                (Some(c), None) => Some(c.clone()),
                (None, f) => f.clone(),
            };
            // The conditions a key range applies exactly are not checked
            // again (`prune` read no columns for them) — unless a value
            // would not make them exact: then all, on whole rows.
            // So too a multi-valued condition its marked entries answer
            // (gh #22): the rows of the others are checked as read.
            let (filter, wanted) = match access {
                Access::Key { exact, marked, .. } if !exact.is_empty() || marked.is_some() => {
                    let e = env(&[], ctx, outer);
                    if exact.is_empty()
                        || key_range_exact(table, access, &e)?.is_none_or(|(_, x)| x)
                    {
                        (access.rest(filter.as_ref()), wanted)
                    } else {
                        (filter, None)
                    }
                }
                _ => (filter, wanted),
            };
            let rows = scan_where(
                table,
                access,
                ctx,
                outer,
                wanted.map(Vec::as_slice),
                filter.as_ref(),
                &keys,
            )?;
            let rows: Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>>> = if keys.is_empty() {
                Box::new(rows)
            } else {
                Box::new(rows.filter(move |r| {
                    r.as_ref()
                        .map_or(true, |(_, row)| crate::keyfilter::passes(&keys, row))
                }))
            };
            valued(match filter {
                None => Box::new(rows.map(|r| r.map(|(_, row)| row))),
                Some(f) => Box::new(rows.filter_map(move |r| match r {
                    Err(e) => Some(Err(e)),
                    Ok((_, row)) => match f.holds(&env(&row, ctx, outer)) {
                        Ok(true) => Some(Ok(row)),
                        Ok(false) => None,
                        Err(e) => Some(Err(e)),
                    },
                })),
            })
        }
        Plan::Values { rows, .. } => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let e = env(&[], ctx, outer);
                out.push(r.iter().map(|x| x.eval(&e)).collect::<Result<Row>>());
            }
            Box::new(out.into_iter())
        }
        Plan::Filter { input, predicate }
        | Plan::Secure {
            input,
            policy: predicate,
        } => {
            let rows = build(input, ctx, outer)?;
            if let Some((shared, workers)) = rows_on_workers(&[predicate], ctx, outer) {
                let each = move |wctx: &Ctx, row: Row| match predicate.holds(&env(&row, wctx, None))
                {
                    Ok(true) => vec![Ok(row)],
                    Ok(false) => vec![],
                    Err(e) => vec![Err(e)],
                };
                return Ok(Box::new(OnWorkers::new(
                    rows,
                    ctx,
                    shared,
                    workers,
                    Box::new(each),
                    RowCost::of(ctx, predicate as *const Expr as usize),
                )));
            }
            Box::new(rows.filter_map(move |r| match r {
                Err(e) => Some(Err(e)),
                Ok(row) => match predicate.holds(&env(&row, ctx, outer)) {
                    Ok(true) => Some(Ok(row)),
                    Ok(false) => None,
                    Err(e) => Some(Err(e)),
                },
            }))
        }
        Plan::Project { input, exprs } => {
            let rows = build(input, ctx, outer)?;
            let all: Vec<&Expr> = exprs.iter().collect();
            if let Some((shared, workers)) = rows_on_workers(&all, ctx, outer) {
                let each = move |wctx: &Ctx, row: Row| {
                    let e = env(&row, wctx, None);
                    vec![exprs.iter().map(|x| x.eval(&e)).collect()]
                };
                return Ok(Box::new(OnWorkers::new(
                    rows,
                    ctx,
                    shared,
                    workers,
                    Box::new(each),
                    RowCost::of(ctx, exprs.as_ptr() as usize),
                )));
            }
            // Calls that read no row, once — on the first row, so a
            // projection of none calls nothing.
            let once = std::cell::OnceCell::new();
            // A column passed on as it is moved out of the row at its
            // last use, cloned before it (a text not copied a projection);
            // worked out on the first row, as the calls above (a lookup
            // join builds its right side a left row).
            let plan: std::cell::OnceCell<(Vec<Option<(usize, bool)>>, bool)> =
                std::cell::OnceCell::new();
            Box::new(rows.map(move |r| {
                let mut row = r?;
                let (taken, computed) = plan.get_or_init(|| {
                    let taken: Vec<Option<(usize, bool)>> = exprs
                        .iter()
                        .enumerate()
                        .map(|(k, x)| match x {
                            Expr::Column(i) => Some((
                                *i,
                                !exprs[k + 1..]
                                    .iter()
                                    .any(|y| matches!(y, Expr::Column(j) if j == i)),
                            )),
                            _ => None,
                        })
                        .collect();
                    let computed = taken.iter().any(Option::is_none);
                    (taken, computed)
                });
                let mut out: Vec<Value> = if *computed {
                    let folded: &Vec<Option<Expr>> = once.get_or_init(|| {
                        exprs
                            .iter()
                            .map(|x| row_free_evaluated(x, ctx, outer))
                            .collect()
                    });
                    let e = env(&row, ctx, outer);
                    exprs
                        .iter()
                        .zip(folded)
                        .zip(taken)
                        .map(|((x, f), t)| match t {
                            Some(_) => Ok(Value::Null),
                            None => f.as_ref().unwrap_or(x).eval(&e),
                        })
                        .collect::<Result<_>>()?
                } else {
                    vec![Value::Null; exprs.len()]
                };
                for (slot, t) in out.iter_mut().zip(taken) {
                    if let Some((i, last)) = *t {
                        let v = row
                            .get_mut(i)
                            .ok_or_else(|| Error::internal("column out of range"))?;
                        *slot = if last {
                            std::mem::replace(v, Value::Null)
                        } else {
                            v.clone()
                        };
                    }
                }
                Ok(out)
            }))
        }
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo,
        } => join(plan, left, right, *kind, on.as_ref(), algo, ctx, outer)?,
        Plan::Aggregate { input, group, aggs } => {
            aggregate(build(input, ctx, outer)?, group, aggs, ctx, outer, 0)?
        }
        Plan::Sort { input, keys } => {
            // Under a LIMIT: only the rows it takes kept (a top-N).
            let bound = ctx
                .bounds
                .borrow_mut()
                .remove(&(plan as *const Plan as usize));
            // A store narrowing its rows may keep only a top-N's.
            if let Some(n) = bound
                && ctx.txn.takes_fragments()
            {
                ctx.keeps.borrow_mut().insert(
                    &**input as *const Plan as usize,
                    crate::fragment::Keep::Top(keys.clone(), n),
                );
            }
            // A pipeline's rows: sorted in parallel, morsels merged.
            if let Some(rows) = crate::vector::sorted(input, keys, bound, ctx, outer)? {
                return Ok(rows);
            }
            // In memory while it fits in work_mem, else by runs merged.
            let keyed = build(input, ctx, outer)?.map(|r| {
                let row = r?;
                let e = env(&row, ctx, outer);
                let k = keys
                    .iter()
                    .map(|k| k.expr.eval(&e))
                    .collect::<Result<Vec<_>>>()?;
                Ok((k, row))
            });
            crate::spill::sort(
                keyed,
                keys.iter().map(|k| (k.desc, k.nulls_first)).collect(),
                bound,
            )?
        }
        Plan::Limit {
            input,
            limit,
            offset,
        } => {
            let taken = ctx
                .takes
                .borrow_mut()
                .remove(&(plan as *const Plan as usize));
            let (limit, offset) = match taken {
                Some(n) => (n, 0),
                None => row_counts(limit.as_ref(), offset.as_ref(), ctx, outer)?,
            };
            // The rows it takes, for its input: a sort keeps only those (a
            // top-N), a scan reads on one thread (it stops early).
            if let Some(n) = limit
                && let Some(k) = n.checked_add(offset)
            {
                let mut bounds = ctx.bounds.borrow_mut();
                bounds.insert(&**input as *const Plan as usize, k);
                // Down a chain, each of its nodes is read row by row too.
                let mut node = &**input;
                while let Plan::Project { input, .. }
                | Plan::Filter { input, .. }
                | Plan::Secure { input, .. } = node
                {
                    node = input;
                    bounds.insert(node as *const Plan as usize, k);
                }
            }
            let rows = build(input, ctx, outer)?.skip(offset);
            match limit {
                Some(n) => Box::new(rows.take(n)),
                None => Box::new(rows),
            }
        }
        Plan::Lock { input, rows } => crate::locking::run(input, rows, ctx, outer)?,
        Plan::Keyed {
            table,
            access,
            filter,
            ..
        } => Box::new(scan(table, access, ctx, outer)?.filter_map(move |r| {
            let (k, mut row) = match r {
                Ok(x) => x,
                Err(e) => return Some(Err(e)),
            };
            match filter
                .as_ref()
                .map_or(Ok(true), |f| f.holds(&env(&row, ctx, outer)))
            {
                Ok(true) => {
                    row.push(Value::Bytea(k.into()));
                    Some(Ok(row))
                }
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            }
        })),
        Plan::Distinct { input } => {
            // A store narrowing its rows may pass over a page's repeats.
            if ctx.txn.takes_fragments() {
                ctx.keeps.borrow_mut().insert(
                    &**input as *const Plan as usize,
                    crate::fragment::Keep::Distinct,
                );
            }
            Box::new(Distinct::new(build(input, ctx, outer)?, 0))
        }
        Plan::AsOf { left, right, join } => crate::asof::run(
            build(left, ctx, outer)?,
            build(right, ctx, outer)?,
            right.width(),
            join,
            ctx,
            outer,
        )?,
        Plan::Graph { inputs, run } => {
            let rows = inputs
                .iter()
                .map(|p| build(p, ctx, outer))
                .collect::<Result<Vec<_>>>()?;
            crate::graph_algo::run(rows, run, ctx, outer)?
        }
        Plan::GapFill { input, fill } => {
            crate::gapfill::run(build(input, ctx, outer)?, input.width(), fill, ctx, outer)?
        }
        Plan::Window { input, funcs } => {
            // Rows with room for the functions' values and the computed
            // keys (a reallocation a row: a quarter of `row_number()` over
            // ten million rows).
            let w = &funcs[0];
            let spare = funcs.len() + w.partition.len() + w.order.len();
            let vectorized = match &**input {
                Plan::Scan { .. }
                | Plan::Filter { .. }
                | Plan::Secure { .. }
                | Plan::Project { .. }
                    if ctx.profile.is_none() =>
                {
                    crate::vector::rows_spare(input, ctx, outer, spare)?
                }
                _ => None,
            };
            let rows = match vectorized {
                Some(rows) => rows,
                None => build(input, ctx, outer)?,
            };
            crate::window::run(rows, input.width(), funcs, ctx, outer)?
        }
        Plan::View { view } => Box::new(
            view.rows(&CallContext::new(ctx.txn, ctx.registry))?
                .into_iter()
                .map(Ok),
        ),
        Plan::Foreign { source, filter, .. } => {
            let request = foreign_request(plan, ctx);
            let rows = source.scan(&CallContext::new(ctx.txn, ctx.registry), &request)?;
            let rows = rows.map(|r| {
                crate::budget::charge_scan()?;
                r
            });
            match filter {
                None => Box::new(rows),
                Some(predicate) => Box::new(rows.filter_map(move |r| match r {
                    Err(e) => Some(Err(e)),
                    Ok(row) => match predicate.holds(&env(&row, ctx, outer)) {
                        Ok(true) => Some(Ok(row)),
                        Ok(false) => None,
                        Err(e) => Some(Err(e)),
                    },
                })),
            }
        }
        Plan::Function {
            func,
            args,
            ordinality,
            ..
        } => {
            let e = env(&[], ctx, outer);
            let vals = args
                .iter()
                .map(|a| a.eval(&e))
                .collect::<Result<Vec<_>>>()?;
            let rows: Box<dyn Iterator<Item = Result<Row>>> = match func {
                TableFunc::Scalar => Box::new(std::iter::once(Ok(vec![vals[0].clone()]))),
                TableFunc::Call(f) => f.stream(&CallContext::new(ctx.txn, ctx.registry), &vals)?,
                TableFunc::Together(funcs) => {
                    let cx = CallContext::new(ctx.txn, ctx.registry);
                    let mut vals = vals.as_slice();
                    let mut calls = Vec::with_capacity(funcs.len());
                    for (f, n) in funcs {
                        let (mine, rest) = vals.split_at(*n);
                        vals = rest;
                        calls.push(Some(f.stream(&cx, mine)?));
                    }
                    Box::new(std::iter::from_fn(move || {
                        let mut row = Vec::with_capacity(calls.len());
                        for c in &mut calls {
                            match c.as_mut().and_then(Iterator::next) {
                                Some(Ok(r)) => row.extend(r),
                                Some(Err(e)) => return Some(Err(e)),
                                None => {
                                    *c = None;
                                    row.push(Value::Null);
                                }
                            }
                        }
                        calls.iter().any(Option::is_some).then_some(Ok(row))
                    }))
                }
            };
            // Each row counts as read (generate_series counts its own).
            let charged = !matches!(func, TableFunc::Call(f) if f.name() == "generate_series");
            let ordinality = *ordinality;
            Box::new(rows.enumerate().map(move |(i, r)| {
                let mut row = r?;
                if charged {
                    crate::budget::charge_scan()?;
                }
                if ordinality {
                    row.push(Value::Int(i as i64 + 1));
                }
                Ok(row)
            }))
        }
        Plan::Cte { id, plan, .. } => {
            let cached = ctx.ctes.borrow().get(id).cloned();
            let rows = match cached {
                Some(rows) => rows,
                None => {
                    // Materialised once: in memory, or past work_mem in
                    // scratch space.
                    let rows = Rc::new(stash(build(plan, ctx, outer)?)?);
                    ctx.ctes.borrow_mut().insert(*id, Rc::clone(&rows));
                    rows
                }
            };
            rows.iter()
        }
        Plan::Past { at, plan } => {
            // In a read-only transaction at the snapshot, materialized (in
            // memory, or past work_mem in scratch space) before it ends.
            let (_, kv) = crate::datetime::current()
                .ok_or_else(|| Error::internal("AS OF outside a statement"))?;
            let txn = kv.begin(nucleus_kv::TxnOptions {
                at: Some(*at),
                ..nucleus_kv::TxnOptions::read_only()
            })?;
            let past = Ctx::new(&*txn, ctx.registry, ctx.params);
            let rows = crate::time_travel::past(|| {
                crate::routines::apart(|| stash(build(plan, &past, outer)?))
            });
            let rows = Rc::new(rows?);
            rows.iter()
        }
        Plan::Beside { there, plan, .. } => Rc::new(read_beside(there, plan, ctx)?).iter(),
        Plan::WorkTable { id, .. } => match ctx.work.borrow().get(id).cloned() {
            Some(rows) => rows.iter(),
            None => Box::new(std::iter::empty()),
        },
        Plan::Recursive {
            id,
            base,
            step,
            all,
            key: Some(key),
        } => keyed_rounds(*id, base, step, *all, key, ctx, outer)?,
        Plan::Recursive {
            id,
            base,
            step,
            all,
            key: None,
        } => {
            let mut seen = Seen::new();
            // The rows of a round not seen before (all of them for UNION
            // ALL), into the result and the next round.
            let mut out = crate::spill::Stash::new();
            let mut fresh = |rows: Rows, out: &mut crate::spill::Stash, counted: bool| {
                let mut round = crate::spill::Stash::new();
                let mut give = |r: Row| -> Result<()> {
                    out.push(r.clone())?;
                    round.push(r)
                };
                // Each row a round makes counts as read: an endless
                // recursion runs into the statement's budget (charged 64
                // rows at a time: a thread-local's look a row was a tenth
                // of a breadth-first walk, gh #45).
                let mut uncharged = 0;
                for r in rows {
                    let r = r?;
                    if counted {
                        uncharged += 1;
                        if uncharged == 64 {
                            crate::budget::charge_scans(64)?;
                            uncharged = 0;
                        }
                    }
                    if *all {
                        give(r)?;
                    } else {
                        seen.offer(r, &mut give)?;
                    }
                }
                crate::budget::charge_scans(uncharged)?;
                seen.end_round(&mut give)?;
                round.seal()
            };
            let mut round = fresh(build(base, ctx, outer)?, &mut out, false)?;
            while !round.is_empty() {
                // (The step reads the work table only outside subqueries
                // and cached CTEs, so no cache holds an earlier round.)
                ctx.work.borrow_mut().insert(*id, Rc::new(round));
                round = fresh(build(step, ctx, outer)?, &mut out, true)?;
            }
            ctx.work.borrow_mut().remove(id);
            out.seal()?.into_iter()
        }
        Plan::Append { inputs, guards, .. } => {
            // The partitions whose guards hold, each read when reached.
            let e = env(&[], ctx, outer);
            let mut keep = Vec::new();
            for (p, g) in inputs.iter().zip(guards) {
                if g.as_ref().map_or(Ok(true), |g| g.holds(&e))? {
                    keep.push(p);
                }
            }
            let mut keep = keep.into_iter();
            let mut cur: Option<Rows<'a>> = None;
            Box::new(std::iter::from_fn(move || {
                loop {
                    if let Some(rows) = &mut cur
                        && let Some(r) = rows.next()
                    {
                        return Some(r);
                    }
                    let p = keep.next()?;
                    match build(p, ctx, outer) {
                        Ok(rows) => cur = Some(rows),
                        Err(e) => {
                            cur = None;
                            return Some(Err(e));
                        }
                    }
                }
            }))
        }
        Plan::SetOp {
            op: SetOp::Union,
            left,
            right,
            all,
        } => {
            let rows = build(left, ctx, outer)?.chain(build(right, ctx, outer)?);
            if *all {
                Box::new(rows)
            } else {
                Box::new(Distinct::new(Box::new(rows), 0))
            }
        }
        Plan::SetOp {
            op,
            left,
            right,
            all,
        } => set_op(
            *op,
            *all,
            build(left, ctx, outer)?,
            build(right, ctx, outer)?,
            0,
        )?,
    })
}

/// A recursive query `USING KEY` ([`crate::plan::RecursiveKey`], PLAN.md
/// §M14.34 G3): `base`, then `step` round after round, each round's rows
/// applied to the table by key; its rows when a round gives the next
/// none.
#[allow(clippy::too_many_arguments)]
fn keyed_rounds<'a>(
    id: usize,
    base: &'a Plan,
    step: &'a Plan,
    all: bool,
    key: &crate::plan::RecursiveKey,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    let mut table = Keyed::new(key);
    let first = table.candidates(build(base, ctx, outer)?, all, false)?;
    let mut round = table.apply(first, all)?;
    while !round.is_empty() {
        ctx.work.borrow_mut().insert(id, Rc::new(round));
        // `recurring.name`: the table as the round begins — lent to the
        // round and taken back after it, not copied.
        if let Some(r) = key.recurring {
            let rows = std::mem::take(&mut table.rows);
            ctx.work
                .borrow_mut()
                .insert(r, Rc::new(crate::spill::Stored::Memory(rows)));
        }
        let candidates = table.candidates(build(step, ctx, outer)?, all, true)?;
        if let Some(r) = key.recurring {
            let lent = ctx.work.borrow_mut().remove(&r).expect("lent");
            table.rows = match Rc::try_unwrap(lent) {
                Ok(crate::spill::Stored::Memory(rows)) => rows,
                Ok(crate::spill::Stored::Run(_)) => unreachable!("lent from memory"),
                Err(shared) => match &*shared {
                    crate::spill::Stored::Memory(rows) => rows.clone(),
                    crate::spill::Stored::Run(_) => unreachable!("lent from memory"),
                },
            };
        }
        round = table.apply(candidates, all)?;
    }
    ctx.work.borrow_mut().remove(&id);
    Ok(Box::new(table.rows.into_iter().map(Ok)))
}

/// A [`keyed_rounds`] table: its rows, a key's in the order it first
/// came, and where each key's row is.
struct Keyed<'k> {
    key: &'k crate::plan::RecursiveKey,
    rows: Vec<Row>,
    at: HashMap<Vec<Value>, usize>,
}

/// A round's rows: by key, combined (in the order each key first came),
/// and all of them as they came (for `UNION ALL`'s next round).
struct Candidates {
    rows: Vec<Row>,
    at: HashMap<Vec<Value>, usize>,
    all: Option<crate::spill::Stash>,
}

impl<'k> Keyed<'k> {
    fn new(key: &'k crate::plan::RecursiveKey) -> Self {
        Keyed {
            key,
            rows: Vec::new(),
            at: HashMap::new(),
        }
    }

    fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.key.columns.iter().map(|&c| row[c].clone()).collect()
    }

    /// `old` and `new` rows of a key combined: each column's last value,
    /// the least or greatest of them, or their sum (NULLs left out).
    fn combine(&self, old: &mut Row, new: Row) -> Result<()> {
        use crate::plan::Combine;
        for ((o, n), how) in old.iter_mut().zip(new).zip(&self.key.combine) {
            let take = match how {
                Combine::Last => true,
                _ if n.is_null() => false,
                _ if o.is_null() => true,
                Combine::Min => n.sort_cmp(o) == std::cmp::Ordering::Less,
                Combine::Max => n.sort_cmp(o) == std::cmp::Ordering::Greater,
                Combine::Sum => {
                    let (Value::Int(a), Value::Int(b)) = (&*o, &n) else {
                        return Err(Error::internal("USING KEY sums a bigint"));
                    };
                    *o = Value::Int(
                        a.checked_add(*b)
                            .ok_or_else(|| Error::out_of_range("bigint out of range"))?,
                    );
                    false
                }
            };
            if take {
                *o = n;
            }
        }
        Ok(())
    }

    /// A round's rows, gathered by key (`counted`: as read, the step's).
    fn candidates(&self, rows: Rows, all: bool, counted: bool) -> Result<Candidates> {
        let mut c = Candidates {
            rows: Vec::new(),
            at: HashMap::new(),
            all: all.then(crate::spill::Stash::new),
        };
        for r in rows {
            let r = r?;
            if counted {
                // Each row a round makes counts as read: an endless
                // recursion runs into the statement's budget.
                crate::budget::charge_scan()?;
            }
            if let Some(all) = &mut c.all {
                all.push(r.clone())?;
            }
            let k = self.key_of(&r);
            match c.at.get(&k) {
                Some(&i) => self.combine(&mut c.rows[i], r)?,
                None => {
                    c.at.insert(k, c.rows.len());
                    c.rows.push(r);
                }
            }
        }
        Ok(c)
    }

    /// A round's rows applied to the table; the next round's: all of them
    /// (`UNION ALL`), or the keys' rows new or changed.
    fn apply(&mut self, c: Candidates, all: bool) -> Result<crate::spill::Stored> {
        let mut next = crate::spill::Stash::new();
        let mut keys: Vec<(Vec<Value>, usize)> = c.at.into_iter().collect();
        keys.sort_unstable_by_key(|&(_, i)| i);
        let mut rows = c.rows.into_iter();
        for (k, _) in keys {
            let new = rows.next().expect("a row a key");
            match self.at.get(&k) {
                Some(&i) => {
                    let mut row = self.rows[i].clone();
                    self.combine(&mut row, new)?;
                    if row != self.rows[i] {
                        if !all {
                            next.push(row.clone())?;
                        }
                        self.rows[i] = row;
                    }
                }
                None => {
                    if !all {
                        next.push(new.clone())?;
                    }
                    self.at.insert(k, self.rows.len());
                    self.rows.push(new);
                }
            }
        }
        match c.all {
            Some(all) => all.seal(),
            None => next.seal(),
        }
    }
}

/// A recursive `UNION`'s rows seen (PLAN.md §M14.34 G1): a hash set up to
/// `work_mem`, then [`crate::spill::FAN_OUT`] partitions of runs in
/// scratch space — a round's rows partitioned as they come and, at its
/// end, each partition's checked against the rows it holds, the new ones
/// added as a run of its own.  A round's new rows all come out in the
/// round (in memory as they come, past it at its end).
struct Seen {
    memory: HashSet<Row, crate::fasthash::FastBuild>,
    bytes: usize,
    limit: usize,
    /// Past the limit: each partition's runs of rows seen.
    parts: Vec<Vec<std::sync::Arc<crate::spill::Sealed>>>,
    /// Past the limit: the round's rows so far.
    pending: Option<crate::spill::Partitions>,
}

impl Seen {
    fn new() -> Self {
        Seen {
            memory: HashSet::default(),
            bytes: 0,
            limit: crate::budget::work_mem(),
            parts: Vec::new(),
            pending: None,
        }
    }

    /// Takes a round's `row`: given to `new` now if not seen before (in
    /// memory), or kept for the round's end (past it).
    fn offer(&mut self, row: Row, new: &mut dyn FnMut(Row) -> Result<()>) -> Result<()> {
        if let Some(p) = &mut self.pending {
            return p.push(&row, &row);
        }
        if self.memory.contains(&row) {
            return Ok(());
        }
        self.bytes += crate::spill::row_bytes(&row);
        self.memory.insert(row.clone());
        new(row)?;
        if self.bytes > self.limit {
            // Into scratch space: the rows seen, partitioned.
            let mut parts = crate::spill::Partitions::new(0);
            for r in std::mem::take(&mut self.memory) {
                parts.push(&r, &r)?;
            }
            self.bytes = 0;
            self.parts = parts
                .seal_all()?
                .into_iter()
                .map(|r| r.into_iter().collect())
                .collect();
            self.pending = Some(crate::spill::Partitions::new(0));
        }
        Ok(())
    }

    /// A round's end: the rows it kept (past the limit), each not seen
    /// before given to `new` once.
    fn end_round(&mut self, new: &mut dyn FnMut(Row) -> Result<()>) -> Result<()> {
        if self.pending.is_none() {
            return Ok(());
        }
        let pending = self
            .pending
            .replace(crate::spill::Partitions::new(0))
            .expect("past the limit");
        for (i, run) in pending.seal_all()?.into_iter().enumerate() {
            let Some(run) = run else { continue };
            // The partition's rows of the round, the first of equals kept
            // in order, less those it holds.
            let mut order = Vec::new();
            let mut left: HashSet<Row, crate::fasthash::FastBuild> = HashSet::default();
            for r in run.iter() {
                let r = r?;
                if left.insert(r.clone()) {
                    order.push(r);
                }
            }
            for old in &self.parts[i] {
                for r in old.iter() {
                    left.remove(&r?);
                }
                if left.is_empty() {
                    break;
                }
            }
            if left.is_empty() {
                continue;
            }
            let mut added = crate::spill::Run::new()?;
            for r in order {
                if left.contains(&r) {
                    added.push(&r)?;
                    new(r)?;
                }
            }
            self.parts[i].push(added.seal()?);
        }
        Ok(())
    }
}

/// Rows without repeats: those seen kept in memory up to work_mem; past
/// it, rows not seen go to partitions (by value), each made distinct in
/// turn after the input.  A row seen before the memory filled is never
/// in a partition, so no row comes out twice.
struct Distinct<'a> {
    input: Option<Rows<'a>>,
    seen: HashSet<Row, crate::fasthash::FastBuild>,
    bytes: usize,
    limit: usize,
    level: u32,
    parts: Option<crate::spill::Partitions>,
    pending: std::collections::VecDeque<std::sync::Arc<crate::spill::Sealed>>,
    tail: Option<Rows<'static>>,
}

impl<'a> Distinct<'a> {
    fn new(input: Rows<'a>, level: u32) -> Self {
        Distinct {
            input: Some(input),
            seen: HashSet::default(),
            bytes: 0,
            limit: crate::budget::work_mem(),
            level,
            parts: None,
            pending: Default::default(),
            tail: None,
        }
    }

    fn step(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some(input) = &mut self.input {
                let Some(row) = input.next().transpose()? else {
                    self.input = None;
                    self.seen = HashSet::default();
                    if let Some(p) = self.parts.take() {
                        self.pending = p.seal()?.into();
                    }
                    continue;
                };
                if self.seen.contains(&row) {
                    continue;
                }
                let size = crate::spill::row_bytes(&row);
                if self.parts.is_none()
                    && (self.bytes + size <= self.limit || self.level >= crate::spill::MAX_LEVEL)
                {
                    self.bytes += size;
                    self.seen.insert(row.clone());
                    return Ok(Some(row));
                }
                self.parts
                    .get_or_insert_with(|| crate::spill::Partitions::new(self.level))
                    .push(&row, &row)?;
            } else if let Some(tail) = &mut self.tail {
                match tail.next().transpose()? {
                    Some(row) => return Ok(Some(row)),
                    None => self.tail = None,
                }
            } else if let Some(run) = self.pending.pop_front() {
                self.tail = Some(Box::new(Distinct::new(
                    Box::new(run.iter()),
                    self.level + 1,
                )));
            } else {
                return Ok(None);
            }
        }
    }
}

impl Iterator for Distinct<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        self.step().transpose()
    }
}

/// `INTERSECT` / `EXCEPT` [`ALL`]: how often each right row occurs, and
/// left rows matched against it (multiset semantics for ALL, as in
/// PostgreSQL).  Past work_mem, both sides are partitioned by value and
/// each pair of partitions taken in turn.
fn set_op<'a>(
    op: SetOp,
    all: bool,
    left: Rows<'a>,
    right: Rows<'a>,
    level: u32,
) -> Result<Rows<'a>> {
    let limit = crate::budget::work_mem();
    let mut counts: HashMap<Row, usize> = HashMap::new();
    let mut bytes = 0;
    let mut right_parts: Option<crate::spill::Partitions> = None;
    for r in right {
        let row = r?;
        if let Some(p) = &mut right_parts {
            p.push(&row, &row)?;
            continue;
        }
        if let Some(n) = counts.get_mut(&row) {
            *n += 1;
            continue;
        }
        let size = crate::spill::row_bytes(&row);
        if bytes + size > limit && level < crate::spill::MAX_LEVEL {
            let mut p = crate::spill::Partitions::new(level);
            for (r, n) in counts.drain() {
                for _ in 0..n {
                    p.push(&r, &r)?;
                }
            }
            p.push(&row, &row)?;
            right_parts = Some(p);
            continue;
        }
        bytes += size;
        counts.insert(row, 1);
    }
    let Some(right_parts) = right_parts else {
        let kept = left.filter(move |r| {
            let Ok(row) = r else { return true };
            match (op, counts.get_mut(row)) {
                (SetOp::Intersect, Some(n)) if *n > 0 => {
                    *n -= 1;
                    true
                }
                (SetOp::Intersect, _) => false,
                (_, Some(n)) if *n > 0 => {
                    *n -= 1;
                    false
                }
                (_, Some(_)) => all, // EXCEPT ALL: more on the left
                (_, None) => true,
            }
        });
        // Without ALL each distinct row appears at most once, and EXCEPT
        // drops a row the right side has at all.
        return Ok(if all {
            Box::new(kept)
        } else {
            Box::new(Distinct::new(Box::new(kept), level))
        });
    };
    let mut left_parts = crate::spill::Partitions::new(level);
    for r in left {
        let row = r?;
        left_parts.push(&row, &row)?;
    }
    let pairs: Vec<_> = left_parts
        .seal_all()?
        .into_iter()
        .zip(right_parts.seal_all()?)
        .collect();
    let side = |run: Option<std::sync::Arc<crate::spill::Sealed>>| -> Rows<'static> {
        match run {
            Some(r) => Box::new(r.iter()),
            None => Box::new(std::iter::empty()),
        }
    };
    Ok(Box::new(pairs.into_iter().flat_map(
        move |(l, r)| match set_op(op, all, side(l), side(r), level + 1) {
            Ok(rows) => rows,
            Err(e) => Box::new(std::iter::once(Err(e))),
        },
    )))
}

/// `generate_series(start, stop [, step])`: numbers, or timestamps with an
/// interval step.  NULL arguments give no rows.  Its rows, materialised
/// (at most 100 million).
pub(crate) fn generate_series(vals: &[Value]) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    for r in series(vals)? {
        if out.len() >= 100_000_000 {
            return Err(Error::out_of_range("generate_series: too many rows"));
        }
        out.push(r?);
    }
    Ok(out)
}

/// `generate_series`'s rows as they are read (the built-in's stream).
pub(crate) fn series(vals: &[Value]) -> Result<Box<dyn Iterator<Item = Result<Row>>>> {
    use crate::ast::BinaryOp;
    use crate::expr::binary;
    if vals.iter().any(Value::is_null) {
        return Ok(Box::new(std::iter::empty()));
    }
    let (start, stop) = (vals[0].clone(), vals[1].clone());
    let step = match vals.get(2) {
        Some(s) => s.clone(),
        None if start.as_timestamp().is_some() => {
            return Err(Error::undefined_function(
                "generate_series over timestamps needs an interval step",
            ));
        }
        None => Value::Int(1),
    };
    let zero = match &step {
        Value::Interval(i) => i.span() == 0,
        v => v.sql_cmp(&Value::Int(0))? == Some(Ordering::Equal),
    };
    if zero {
        return Err(Error::invalid_parameter("step size cannot equal zero"));
    }
    let up = match &step {
        Value::Interval(i) => i.span() > 0,
        v => v.sql_cmp(&Value::Int(0))? == Some(Ordering::Greater),
    };
    let mut cur = Some(start);
    Ok(Box::new(std::iter::from_fn(move || {
        let c = cur.take()?;
        let o = match c.sql_cmp(&stop) {
            Ok(o) => o.expect("not null"),
            Err(e) => return Some(Err(e)),
        };
        if (up && o == Ordering::Greater) || (!up && o == Ordering::Less) {
            return None;
        }
        // Each row made counts as read (and the statement's time runs).
        if let Err(e) = crate::budget::charge_scan() {
            return Some(Err(e));
        }
        match binary(BinaryOp::Add, c.clone(), step.clone()) {
            Ok(v) => cur = Some(v),
            // Past the end of the type: this was the last.
            Err(e) if e.code == "22003" || e.code == "22008" => {}
            Err(e) => return Some(Err(e)),
        }
        Some(Ok(vec![c]))
    })))
}

/// `rows` materialised: in memory, or past work_mem in scratch space.
/// The rows of `plan`, of the database `there`.
pub(crate) fn read_beside(
    there: &crate::beside::There,
    plan: &Plan,
    ctx: &Ctx,
) -> Result<crate::spill::Stored> {
    there.read(|txn| {
        let mut here = Ctx::new(txn, ctx.registry, ctx.params);
        here.needed = ctx.needed.clone();
        stash(build(plan, &here, None)?)
    })
}

fn stash(rows: Rows) -> Result<crate::spill::Stored> {
    let mut s = crate::spill::Stash::new();
    for r in rows {
        s.push(r?)?;
    }
    s.seal()
}

/// `v` as a key bound in a column of type `t`.  A bound of the wrong type
/// would encode in the wrong place: then `None`, and the caller reads more
/// (the filter decides), never less.  Exact conversions only: a value that
/// compares equal to the column's values the way its converted form does.
fn key_bound(v: Value, t: DataType) -> Option<Value> {
    Some(match (v, t) {
        (v, t) if v.is_null() || v.data_type() == Some(t) => v,
        // Every integer width has the same key encoding; so do inet and cidr.
        (v @ Value::Int(_), t) if t.is_integer() => v,
        (v @ (Value::Inet(_) | Value::Cidr(_)), DataType::Inet | DataType::Cidr) => v,
        (Value::Int(i), DataType::Float) => Value::Float(i as f64),
        (Value::Int(i), DataType::Numeric) => Value::Numeric(crate::decimal::Decimal::from_i64(i)),
        // numeric against float compares as floats.
        (Value::Numeric(d), DataType::Float) => Value::Float(d.to_f64()),
        // Across the zone (a timestamp's or date's local time against a
        // timestamptz), the session's, as a cast would.
        (v @ (Value::Date(_) | Value::Timestamp(_)), DataType::TimestampTz) => {
            Value::TimestampTz(crate::datetime::from_local(v.as_timestamp()?))
        }
        (Value::TimestampTz(t), DataType::Timestamp) => Value::Timestamp(crate::datetime::local(t)),
        (v @ Value::Date(_), DataType::Timestamp) => Value::Timestamp(v.as_timestamp()?),
        _ => return None,
    })
}

/// The KV key range an access path reads: `(start, end, index)` — over
/// all of them where it reads several (`part IN (…)`, [`key_ranges`]).
pub(crate) fn key_range(
    table: &Table,
    access: &Access,
    e: &Env,
) -> Result<Option<(Vec<u8>, Option<Vec<u8>>, Option<usize>)>> {
    Ok(key_range_exact(table, access, e)?.map(|(r, _)| r))
}

/// A key range: `(start, end, index)`.
pub(crate) type KeyRange = (Vec<u8>, Option<Vec<u8>>, Option<usize>);

/// [`key_range`], and whether it is exactly its conditions' — every value
/// a key part's own type, or converted exactly, none `NULL`.  Where it is
/// not, the conditions it would apply exactly ([`Access::rest`]) are
/// checked on its rows after all.  Several ranges (`part IN (…)`) give
/// the one from the first's start to the last's end.
pub(crate) fn key_range_exact(
    table: &Table,
    access: &Access,
    e: &Env,
) -> Result<Option<(KeyRange, bool)>> {
    let Some((ranges, exact)) = key_ranges(table, access, e)? else {
        return Ok(None);
    };
    let mut it = ranges.into_iter();
    let Some((start, mut end, index)) = it.next() else {
        return Ok(None);
    };
    for (_, e, _) in it {
        // Each starts past the one before: the last ends farthest.
        end = e;
    }
    Ok(Some(((start, end, index), exact)))
}

/// The KV key ranges an access path reads, in key order — one, or a value
/// of `part IN (…)` each (gh #42), the same key range read once — and
/// whether they are exactly its conditions' ([`key_range_exact`]).
/// `None`: it reads nothing (`col = NULL`).
pub(crate) fn key_ranges(
    table: &Table,
    access: &Access,
    e: &Env,
) -> Result<Option<(Vec<KeyRange>, bool)>> {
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
        let p = table.index_prefix(0);
        let end = prefix_end(&p);
        return Ok(Some((vec![(p, end, None)], true)));
    };
    let columns: &[usize] = match index {
        None => &table.primary_key,
        Some(i) => &table.indexes[*i].columns,
    };
    let id = index.map_or(0, |i| table.indexes[i].id);
    let mut key = table.index_prefix(id);
    let ty = |pos: usize| {
        (pos < columns.len()).then(|| match index {
            None => table.columns[columns[pos]].ty,
            Some(i) => table.indexes[*i].key_type(table, pos),
        })
    };
    let coerce = |v: Value, pos: usize| key_bound(v, ty(pos)?);
    for (pos, p) in prefix.iter().enumerate() {
        let v = p.eval(e)?;
        if v.is_null() {
            return Ok(None); // `col = NULL` matches nothing
        }
        let Some(v) = coerce(v, pos) else {
            let end = prefix_end(&key);
            return Ok(Some((vec![(key, end, *index)], false)));
        };
        encode_key_value(&mut key, &v);
    }
    // The keys the bounds go under: the prefix's, or one a value of `any`.
    let mut bases = Vec::new();
    if any.is_empty() {
        bases.push(key);
    } else {
        let pos = prefix.len();
        // `part = ANY (array)`: the array's elements (a `NULL` array
        // matches nothing).
        let values: Vec<Value> = if *spread {
            match any[0].eval(e)? {
                Value::Array(a) => a,
                Value::Null => Vec::new(),
                _ => {
                    let end = prefix_end(&key);
                    return Ok(Some((vec![(key, end, *index)], false)));
                }
            }
        } else {
            any.iter().map(|x| x.eval(e)).collect::<Result<_>>()?
        };
        for v in values {
            if v.is_null() {
                continue; // matches nothing
            }
            let Some(v) = coerce(v, pos) else {
                // A value its part does not hold exactly: the prefix's
                // range, the condition checked on its rows.
                let end = prefix_end(&key);
                return Ok(Some((vec![(key, end, *index)], false)));
            };
            let mut k = key.clone();
            encode_key_value(&mut k, &v);
            bases.push(k);
        }
        bases.sort_unstable();
        bases.dedup();
        if bases.is_empty() {
            return Ok(None);
        }
    }
    let pos = prefix.len() + usize::from(!any.is_empty());
    let exact = std::cell::Cell::new(true);
    let mut out = Vec::with_capacity(bases.len());
    for key in bases {
        let base_end = prefix_end(&key);
        let bound_key = |b: &Expr| -> Result<Option<Vec<u8>>> {
            let v = b.eval(e)?;
            let Some(v) = coerce(v, pos).filter(|v| !v.is_null()) else {
                exact.set(false);
                return Ok(None);
            };
            let mut k = key.clone();
            encode_key_value(&mut k, &v);
            Ok(Some(k))
        };
        let start = match lower {
            // Below a bound only: past the part's `NULL`s (its key `0x00`
            // sorts first), which pass no comparison — the range is then
            // the condition's exactly ([`Access::rest`]).
            Bound::Unbounded if !matches!(upper, Bound::Unbounded) => {
                let mut k = key.clone();
                k.push(0x01);
                k
            }
            Bound::Unbounded => key.clone(),
            Bound::Included(b) => bound_key(b)?.unwrap_or_else(|| key.clone()),
            Bound::Excluded(b) => {
                bound_key(b)?.map_or_else(|| key.clone(), |k| prefix_end(&k).unwrap_or(k))
            }
        };
        let end = match upper {
            Bound::Unbounded => base_end,
            Bound::Included(b) => match bound_key(b)? {
                Some(k) => prefix_end(&k),
                None => base_end,
            },
            Bound::Excluded(b) => bound_key(b)?.or(base_end),
        };
        out.push((start, end, *index));
    }
    Ok(Some((out, exact.get())))
}

/// The access path a scan through an index method reads where the index
/// cannot tell its rows, and the condition it served, then checked on
/// each: every row, or the B-tree range or the other method's condition
/// a ranking was within.
fn unserved(access: &Access) -> (&Access, Option<&Expr>) {
    match access {
        Access::Method {
            served: Some(s), ..
        } => (&Access::Full, (!s.above).then_some(&s.cond)),
        Access::Method { rank: Some(r), .. } => match r.within.as_deref() {
            Some(w) => unserved(w),
            None => (&Access::Full, None),
        },
        Access::Method { .. } => (&Access::Full, None),
        a => (a, None),
    }
}

/// The rows of a scan through [`Access::Method`] — those its index finds
/// for the condition it serves, or first by its rank — that pass the rest
/// of the filter and the key filters, and whether they are its rank's
/// (each with the ranked value where the plan asks for it); `None` (the
/// caller reads every row) for any other access path, or where the index
/// cannot tell them for these values.
fn method_rows<'a>(
    table: &'a Table,
    access: &Access,
    filter: Option<&'a Expr>,
    keys: Vec<(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)>,
    wanted: Option<&'a Vec<bool>>,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<(Rows<'a>, bool)>> {
    let Access::Method {
        index,
        served,
        rank,
    } = access
    else {
        return Ok(None);
    };
    let Some(m) = crate::index_method::of(&table.indexes[*index])? else {
        return Ok(None);
    };
    let e = env(&[], ctx, outer);
    let served = match served {
        Some(s) => Some((
            s.function.as_str(),
            s.args
                .iter()
                .map(|a| a.eval(&e))
                .collect::<Result<Vec<_>>>()?,
        )),
        None => None,
    };
    if let Some(r) = rank {
        let ranked = ranked_rows(
            table,
            *index,
            &*m,
            served.as_ref().map(|(f, v)| (*f, v.as_slice())),
            r,
            filter,
            &keys,
            wanted,
            ctx,
            outer,
        )?;
        if let Some(rows) = ranked {
            return Ok(Some((
                Box::new(rows.into_iter().map(|(_, row)| Ok(row))),
                true,
            )));
        }
        // Not ranked: the rows of the other method's condition it was
        // within, where that tells them.
        if served.is_none() {
            return match r.within.as_deref() {
                Some(w @ Access::Method { .. }) => {
                    method_rows(table, w, filter, keys, wanted, ctx, outer)
                }
                _ => Ok(None),
            };
        }
    }
    let Some((function, values)) = served else {
        return Ok(None);
    };
    let Some(pks) = m.rows_where(ctx.txn, table, *index, function, &values)? else {
        return Ok(None);
    };
    crate::budget::charge_scans(pks.len() as u64)?;
    // No column read, nothing else to check (`count(*)`): the index is
    // exact, so its rows need not be read.
    if wanted.is_some_and(|w| !w.contains(&true)) && filter.is_none() && keys.is_empty() {
        let width = table.columns.len();
        return Ok(Some((
            Box::new(pks.into_iter().map(move |_| Ok(vec![Value::Null; width]))),
            false,
        )));
    }
    // The rows in key order, a block at a time: a merge with the table's
    // scan ([`rows_at`]).  A block with rows for more than one worker is
    // read on the workers with the condition checked there too (the
    // method's recheck, issue #10) when it may run on any thread; the
    // rest checked here.
    let prefix = table.index_prefix(0);
    let on_workers = match ctx.txn.shared() {
        Some(shared)
            if (filter.is_some() || !keys.is_empty())
                && outer.is_none()
                && ctx.profile.is_none()
                && filter.is_none_or(|f| crate::vector::parallel_safe_in(f, ctx)) =>
        {
            Some(shared)
        }
        _ => None,
    };
    let (mut at, mut block, mut density) = (0usize, FOUND_BLOCK, None);
    let keys = std::sync::Arc::new(keys);
    let blocks = std::iter::from_fn(move || -> Option<Result<Vec<Row>>> {
        if at >= pks.len() {
            return None;
        }
        let next = (block * if block < FOUND_PART { 2 } else { 4 }).min(FOUND_BLOCK_MOST);
        // What is left joins this block when the next would take it all:
        // read now on as many workers as it has rows for, not after.
        let end = if pks.len() - at <= block + next {
            pks.len()
        } else {
            at + block
        };
        let found: Vec<Vec<u8>> = pks[at..end]
            .iter()
            .map(|pk| [prefix.as_slice(), pk].concat())
            .collect();
        at = end;
        block = next;
        let missing = || Error::internal("an index method found a row its table does not have");
        let workers = crate::budget::workers().min(found.len() / FOUND_PART);
        if let Some(shared) = on_workers.filter(|_| workers > 1) {
            let part = found.len().div_ceil(workers);
            let runs: Vec<&[Vec<u8>]> = found.chunks(part).collect();
            let start = density;
            let storage = match crate::storage::of(table) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let keys = &keys;
            let got =
                crate::vector::on_workers(ctx, shared, workers, runs.len(), true, &|wctx, m| {
                    let (mut rows, mut read, mut density) = (Vec::new(), 0, start);
                    let mut failed = None;
                    storage.rows_at(
                        wctx.txn,
                        table,
                        runs[m],
                        wanted.map(Vec::as_slice),
                        &mut density,
                        &mut |_, row| {
                            read += 1;
                            if failed.is_some() || !crate::keyfilter::passes(keys, &row) {
                                return Ok(());
                            }
                            match filter.map(|f| f.holds(&env(&row, wctx, None))) {
                                None | Some(Ok(true)) => rows.push(row),
                                Some(Ok(false)) => {}
                                Some(Err(e)) => failed = Some(e),
                            }
                            Ok(())
                        },
                    )?;
                    if let Some(e) = failed {
                        return Err(e);
                    }
                    if read < runs[m].len() {
                        return Err(missing());
                    }
                    Ok(rows)
                });
            let mut out = Vec::new();
            for g in got {
                match g {
                    Some(Ok(rows)) => out.extend(rows),
                    Some(Err(e)) => return Some(Err(e)),
                    None => return Some(Err(Error::internal("a piece of rows not run"))),
                }
            }
            return Some(Ok(out));
        }
        let rows = match rows_at(
            ctx.txn,
            table,
            &found,
            wanted.map(Vec::as_slice),
            &mut density,
        ) {
            Ok(rows) if rows.len() < found.len() => return Some(Err(missing())),
            Ok(rows) => rows,
            Err(e) => return Some(Err(e)),
        };
        let mut out = Vec::with_capacity(rows.len());
        for (_, row) in rows {
            if !crate::keyfilter::passes(&keys, &row) {
                continue;
            }
            match filter.map(|f| f.holds(&env(&row, ctx, outer))) {
                None | Some(Ok(true)) => out.push(row),
                Some(Ok(false)) => {}
                Some(Err(e)) => return Some(Err(e)),
            }
        }
        Some(Ok(out))
    });
    let rows = blocks.flat_map(|b| match b {
        Ok(rows) => rows.into_iter().map(Ok).collect::<Vec<_>>(),
        Err(e) => vec![Err(e)],
    });
    Ok(Some((Box::new(rows), false)))
}

/// The found rows a scan through an index method reads first; then each
/// block twice the last while one worker reads it ([`FOUND_PART`]), four
/// times past that, up to [`FOUND_BLOCK_MOST`], what is left joining a
/// block the next would end with — a limit above stops it early, having
/// read at most about three times its rows while they are few.
const FOUND_BLOCK: usize = 8;
const FOUND_BLOCK_MOST: usize = 16_384;

/// The rows a method's rank gives ([`crate::index_method::IndexMethod::rank`]),
/// each passing the key filters, the rank's `within` condition (unless
/// the method ranked among its rows), the filter and the rank's checks,
/// in that order; `None` where the index cannot tell them.
#[allow(clippy::too_many_arguments)]
fn ranked_rows(
    table: &Table,
    index: usize,
    m: &dyn crate::index_method::IndexMethod,
    served: Option<(&str, &[Value])>,
    r: &crate::plan::MethodRank,
    filter: Option<&Expr>,
    keys: &[(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)],
    wanted: Option<&Vec<bool>>,
    ctx: &Ctx,
    outer: Option<&Env>,
) -> Result<Option<Vec<(Vec<u8>, Row)>>> {
    let e = env(&[], ctx, outer);
    let Value::Int(k) = r.count.eval(&e)? else {
        return Ok(None);
    };
    let Ok(k) = usize::try_from(k) else {
        return Ok(None);
    };
    let rank = crate::index_method::Rank {
        function: r.function.clone(),
        args: r.args.iter().map(|a| a.eval(&e)).collect::<Result<_>>()?,
        desc: r.desc,
        k,
    };
    // An index of more columns: their values (`col = NULL` matches
    // nothing — the method's to say; a value its column's key cannot
    // hold, the scan).
    let mut part = Vec::with_capacity(r.partition.len());
    for (v, &c) in r.partition.iter().zip(&table.indexes[index].columns[1..]) {
        let Some(v) = key_bound(v.eval(&e)?, table.columns[c].ty) else {
            return Ok(None);
        };
        part.push(v);
    }
    let within = r.within.as_deref();
    let chose = match within {
        Some(Access::Method {
            served: Some(s), ..
        }) => Some(&s.cond),
        _ => None,
    };
    let mut keep = |row: &Row, among: bool| -> Result<bool> {
        if !crate::keyfilter::passes(keys, row) {
            return Ok(false);
        }
        let e = env(row, ctx, outer);
        let chose = chose.filter(|_| !among);
        for c in chose.into_iter().chain(filter).chain(&r.checks) {
            if !c.holds(&e)? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let free = keys.is_empty() && chose.is_none() && filter.is_none() && r.checks.is_empty();
    let early = early_conditions(table, filter);
    let mut get = |most: usize| match within {
        Some(w) => among(table, w, most, &early, ctx, outer),
        None => Ok(None),
    };
    let mut ask = crate::index_method::RankAsk {
        rank: &rank,
        served,
        share: r.share,
        part: &part,
        among: within
            .is_some()
            .then_some(&mut get as crate::index_method::Among),
        values: r.value.is_some(),
    };
    m.rank(
        ctx.txn,
        table,
        index,
        &mut ask,
        wanted.map(Vec::as_slice),
        (!free).then_some(&mut keep as crate::index_method::Keep),
    )
}

/// The rows (primary keys) a ranking is within — a filter's B-tree key
/// range, or another method's condition (`w`) —, for a search among them:
/// `None` where they are more than `most`.
fn among(
    table: &Table,
    w: &Access,
    most: usize,
    early: &[Expr],
    ctx: &Ctx,
    outer: Option<&Env>,
) -> Result<Option<crate::index_method::Pks>> {
    let mut pks = crate::index_method::Pks::default();
    if let Access::Method {
        index,
        served: Some(s),
        ..
    } = w
    {
        let Some(m) = crate::index_method::of(&table.indexes[*index])? else {
            return Ok(None);
        };
        let e = env(&[], ctx, outer);
        let values = s
            .args
            .iter()
            .map(|a| a.eval(&e))
            .collect::<Result<Vec<_>>>()?;
        let Some(found) = m.rows_where(ctx.txn, table, *index, &s.function, &values)? else {
            return Ok(None);
        };
        crate::budget::charge_scans(found.len() as u64)?;
        if found.len() > most {
            return Ok(None);
        }
        for pk in &found {
            pks.push(pk);
        }
        return Ok(Some(pks));
    }
    let Some((ranges, _)) = key_ranges(table, w, &env(&[], ctx, outer))? else {
        return Ok(Some(pks));
    };
    // Entries the early conditions drop are read too, up to sixteen times
    // the rows searched among (an entry read is a twentieth of a distance).
    let width = if early.is_empty() {
        0
    } else {
        table.columns.len()
    };
    let mut row = vec![Value::Null; width];
    let mut read = 0u64;
    for (start, end, index) in ranges {
        if index.is_none() {
            return Ok(Some(pks));
        }
        let end = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut entries = Entries::new(ctx, Bound::Included(&start), end)?;
        // Only the values (the primary keys) are read: the keys left
        // escaped, a leaf at a time even over a load's intents not yet
        // vacuumed.
        entries.escaped_keys();
        while let Some((_, pk)) = entries.next()? {
            read += 1;
            if !early.is_empty() && !early_passes(table, pk, early, &mut row, ctx, outer) {
                if read > 16 * (most as u64 + 1) {
                    crate::budget::charge_scans(read)?;
                    return Ok(None);
                }
                continue;
            }
            pks.push(pk);
            if pks.len() > most {
                crate::budget::charge_scans(read)?;
                return Ok(None);
            }
        }
    }
    crate::budget::charge_scans(read)?;
    Ok(Some(pks))
}

/// The conjuncts of a ranked scan's `filter` that read only the table's
/// primary key, of integers: checked on the entries of the B-tree range
/// searched among ([`among`]), from the primary key each holds, before a
/// vector is compared — as PostgreSQL filters a bitmap scan's rows before
/// sorting them (`a = 7 AND id % 10 = 3` over a million rows, 1,000
/// entries: 100 distances, not 1,000).  Nothing volatile, no subquery;
/// the filter is checked again on the rows found.
fn early_conditions(table: &Table, filter: Option<&Expr>) -> Vec<Expr> {
    let pk = &table.primary_key;
    let (Some(f), false) = (filter, pk.is_empty()) else {
        return Vec::new();
    };
    if !pk.iter().all(|&c| {
        matches!(
            table.columns[c].ty,
            DataType::SmallInt | DataType::Integer | DataType::BigInt
        )
    }) {
        return Vec::new();
    }
    let mut cs = Vec::new();
    crate::binder::conjuncts(f.clone(), &mut cs);
    cs.retain(|c| {
        let mut ok = true;
        c.walk(&mut |x| match x {
            Expr::Column(i) => ok &= pk.contains(i),
            Expr::Subquery(_) => ok = false,
            Expr::Call(f, _) if f.volatility() == crate::ext::Volatility::Volatile => ok = false,
            _ => {}
        });
        ok && !c.columns().is_empty()
    });
    cs
}

/// Whether the row of primary key `pk` (its values' key encoding, as an
/// index entry holds it) can pass `early`: its
/// key's values put in `row`, each condition checked — one false, it
/// cannot; an error or a key not decoded, it is kept (the filter decides
/// on the row).
fn early_passes(
    table: &Table,
    pk: &[u8],
    early: &[Expr],
    row: &mut [Value],
    ctx: &Ctx,
    outer: Option<&Env>,
) -> bool {
    let Ok((values, _)) = crate::encoding::decode_key(pk, table.primary_key.len()) else {
        return true;
    };
    for (&c, v) in table.primary_key.iter().zip(values) {
        row[c] = v;
    }
    let e = env(row, ctx, outer);
    early.iter().all(|c| !matches!(c.holds(&e), Ok(false)))
}

/// Whether `access` is a value for each column of `table`'s primary key: a
/// row at most, kept under that key alone.
pub(crate) fn by_whole_key(table: &Table, access: &Access) -> bool {
    matches!(
        access,
        Access::Key {
            index: None,
            prefix,
            any,
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            marked: None,
            ..
        } if any.is_empty()
            && !prefix.is_empty()
            && prefix.len() == table.primary_key.len()
            && table.storage == crate::storage::ROW
    )
}

/// The row under `ranges`, [`by_whole_key`]'s, where that key is one
/// (`None`: they are to be scanned).
#[allow(clippy::type_complexity)]
fn one_row(
    table: &Table,
    access: &Access,
    ranges: &[KeyRange],
    exact: bool,
    ctx: &Ctx,
    wanted: Option<&[bool]>,
) -> Result<Option<Option<(Vec<u8>, Row)>>> {
    let [(key, ..)] = ranges else {
        return Ok(None);
    };
    if !exact || ctx.validated || ctx.txn.takes_fragments() || !by_whole_key(table, access) {
        return Ok(None);
    }
    let mut labels = crate::enums::Labels::default();
    let row = crate::storage::of(table)?.get(ctx.txn, table, key, wanted, &mut labels)?;
    if row.is_some() {
        crate::budget::charge_scan()?;
    }
    Ok(Some(row.map(|r| (key.clone(), r))))
}

/// A table's rows through an access path, with each row's primary key.
pub fn scan<'a>(
    table: &'a Table,
    access: &'a Access,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    scan_some(table, access, ctx, outer, None)
}

/// [`scan_some`], the rows to be filtered by `filter` after: a store that
/// runs a scan's fragment where its rows are kept ([`crate::fragment`])
/// sends only those it may pass.
fn scan_where<'a>(
    table: &'a Table,
    access: &'a Access,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    wanted: Option<&'a [bool]>,
    filter: Option<&Expr>,
    keys: &[(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)],
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    let Some((mut ranges, exact)) = key_ranges(table, access, &env(&[], ctx, outer))? else {
        return Ok(Box::new(std::iter::empty()));
    };
    if let Some(row) = one_row(table, access, &ranges, exact, ctx, wanted)? {
        return Ok(Box::new(row.map(Ok).into_iter()));
    }
    // A multi-valued condition out of the filter: checked here, on the
    // rows of entries that do not answer it (gh #22).
    let marked = access.marked();
    if access.is_backward() {
        ranges.reverse();
        return in_turn(ranges, move |(start, end, index)| {
            scan_range_back(table, start, end, index, ctx, wanted, marked)
        });
    }
    let fragment = if ranges.first().is_some_and(|r| r.2.is_none()) && ctx.txn.takes_fragments() {
        crate::fragment::of(
            table,
            wanted,
            &filter.into_iter().collect::<Vec<_>>(),
            keys,
            None,
            ctx,
        )
    } else {
        None
    };
    in_turn(ranges, move |(start, end, index)| {
        scan_range_where(
            table,
            start,
            end,
            index,
            ctx,
            wanted,
            fragment.clone(),
            marked,
        )
    })
}

/// The rows of `ranges` in turn, each range's scan begun as the one
/// before ends.
fn in_turn<'a, T: 'a>(
    ranges: Vec<KeyRange>,
    scan: impl Fn(KeyRange) -> Result<Box<dyn Iterator<Item = Result<T>> + 'a>> + 'a,
) -> Result<Box<dyn Iterator<Item = Result<T>> + 'a>> {
    let mut ranges = ranges.into_iter();
    let Some(first) = ranges.next() else {
        return Ok(Box::new(std::iter::empty()));
    };
    let first = scan(first)?;
    if ranges.len() == 0 {
        return Ok(first);
    }
    let mut current = Some(first);
    Ok(Box::new(std::iter::from_fn(move || {
        loop {
            if let Some(it) = &mut current
                && let Some(x) = it.next()
            {
                return Some(x);
            }
            match scan(ranges.next()?) {
                Ok(it) => current = Some(it),
                Err(e) => {
                    current = None;
                    return Some(Err(e));
                }
            }
        }
    })))
}

/// [`scan`], decoding only the columns `wanted` marks (the others NULL).
pub fn scan_some<'a>(
    table: &'a Table,
    access: &'a Access,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    wanted: Option<&'a [bool]>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    let Some((mut ranges, exact)) = key_ranges(table, access, &env(&[], ctx, outer))? else {
        return Ok(Box::new(std::iter::empty()));
    };
    if let Some(row) = one_row(table, access, &ranges, exact, ctx, wanted)? {
        return Ok(Box::new(row.map(Ok).into_iter()));
    }
    if access.is_backward() {
        ranges.reverse();
        return in_turn(ranges, move |(start, end, index)| {
            scan_range_back(table, start, end, index, ctx, wanted, None)
        });
    }
    in_turn(ranges, move |(start, end, index)| {
        scan_range(table, start, end, index, ctx, wanted)
    })
}

/// [`scan_range`] backward, last key first (gh #44): the store's entries
/// read so where it can ([`nucleus_kv::KvTxn::scan_rev`]), else — a
/// validated read, a store that cannot, a table not stored as rows —
/// read forward and reversed.
fn scan_range_back<'a>(
    table: &'a Table,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
    index: Option<usize>,
    ctx: &'a Ctx<'a>,
    wanted: Option<&'a [bool]>,
    marked: Option<&'a (Expr, bool)>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    let rows_stored = table.storage == crate::storage::ROW;
    let end_bound = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let entries = if ctx.validated || (index.is_none() && !rows_stored) {
        None
    } else {
        ctx.txn.scan_rev(Bound::Included(&start), end_bound)?
    };
    let Some(entries) = entries else {
        let mut rows: Vec<_> =
            scan_range_where(table, start, end, index, ctx, wanted, None, marked)?
                .collect::<Result<_>>()?;
        rows.reverse();
        return Ok(Box::new(rows.into_iter().map(Ok)));
    };
    if index.is_some() {
        return Ok(Box::new(index_rows(
            table,
            index,
            IndexEntries::Owned(entries),
            ctx,
            wanted,
            marked,
        )?));
    }
    // The primary index of a row table: each entry its row.
    let mut labels = crate::enums::Labels::default();
    Ok(Box::new(entries.map(move |e| {
        crate::budget::charge_scan()?;
        let (k, v) = e?;
        let row = crate::large::read_some(ctx.txn, table, &k, &v, &mut labels, wanted)?;
        Ok((k, row))
    })))
}

/// The most entries of a secondary index's range read at once
/// ([`nucleus_kv::KvTxn::scan_few`]); the rest scanned.
const FEW_ENTRIES: usize = 64;

/// [`scan_some`]'s rows of the key range `[start, end)` of the primary
/// index (`index` `None`) or a secondary one.
fn scan_range<'a>(
    table: &'a Table,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
    index: Option<usize>,
    ctx: &'a Ctx<'a>,
    wanted: Option<&'a [bool]>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    scan_range_where(table, start, end, index, ctx, wanted, None, None)
}

/// [`scan_range`] with a scan's fragment for the primary index's rows,
/// and a secondary one's multi-valued condition out of the filter
/// (`marked`, gh #22).
#[allow(clippy::too_many_arguments)]
fn scan_range_where<'a>(
    table: &'a Table,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
    index: Option<usize>,
    ctx: &'a Ctx<'a>,
    wanted: Option<&'a [bool]>,
    fragment: Option<Vec<u8>>,
    marked: Option<&'a (Expr, bool)>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    let storage = crate::storage::of(table)?;
    if index.is_none() {
        let rows = storage.rows(crate::storage::Scan {
            txn: ctx.txn,
            table,
            start,
            end,
            wanted,
            validated: ctx.validated,
            bounds: Vec::new(),
            dicts: Vec::new(),
            fragment,
        })?;
        return Ok(Box::new(rows.map(|r| {
            crate::budget::charge_scan()?;
            r
        })));
    }
    // A secondary index: its entries hold the rows' primary key suffixes.
    let end_bound = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let entries = if ctx.validated {
        IndexEntries::Owned(ctx.txn.scan_validated(Bound::Included(&start), end_bound)?)
    } else if let Some(e) = end.as_deref() {
        // A short range (a lookup's: one value's entries) read at once
        // where the store can (gh #20); what it did not read, scanned a
        // chunk at a time, each entry lent (gh #22: two allocations an
        // entry fewer).
        let mut few = Vec::new();
        if ctx.txn.scan_few(&start, e, FEW_ENTRIES, &mut few)? {
            IndexEntries::Owned(Box::new(few.into_iter().map(Ok)))
        } else {
            let from = match few.last() {
                Some((k, _)) => Bound::Excluded(k.as_slice()),
                None => Bound::Included(start.as_slice()),
            };
            let rest = Entries::over(ctx.txn, false, from, end_bound)?;
            IndexEntries::Lent(few.into_iter(), rest)
        }
    } else {
        IndexEntries::Lent(
            Vec::new().into_iter(),
            Entries::over(ctx.txn, false, Bound::Included(&start), end_bound)?,
        )
    };
    Ok(Box::new(index_rows(
        table, index, entries, ctx, wanted, marked,
    )?))
}

/// A secondary index's rows for its `entries`, in their order.
fn index_rows<'a>(
    table: &'a Table,
    index: Option<usize>,
    entries: IndexEntries<'a>,
    ctx: &'a Ctx<'a>,
    wanted: Option<&'a [bool]>,
    marked: Option<&'a (Expr, bool)>,
) -> Result<IndexRows<'a>> {
    let storage = crate::storage::of(table)?;
    // A sealed row whose key is destroyed reads as absent: its entries
    // are passed over, and its rows are always fetched (the fetch tells
    // the destroyed).
    let sealed = table.storage == crate::sealed::SEALED;
    // (No columns marked: all of them wanted.)
    let from_entries = match index {
        Some(i) if !sealed => match wanted {
            Some(w) => FromEntries::of(table, &table.indexes[i], w),
            None => FromEntries::of(table, &table.indexes[i], &vec![true; table.columns.len()]),
        },
        _ => None,
    };
    Ok(IndexRows {
        entries,
        storage,
        table,
        ctx,
        wanted,
        base: table.index_prefix(0),
        labels: crate::enums::Labels::default(),
        sealed,
        from_entries,
        seen: index
            .filter(|&i| table.indexes[i].multi())
            .map(|_| SeenKeys::default()),
        marked,
        pending: Vec::new(),
        keys: Vec::new(),
        checked: Vec::new(),
        rows: Vec::new(),
        ready: std::collections::VecDeque::new(),
        group: INDEX_GROUP_FIRST,
        done: false,
    })
}

/// The columns a secondary index's entries give a scan, no row fetched:
/// each column wanted is one of the primary key's, which every entry
/// holds, or one the index holds by its value (not an expression's, nor
/// in a taught ordering) — of a type its key encoding gives back as it
/// was: an integer, a boolean, text, bytes, a date or a time (not a
/// `real`, read back as a `double`; a `numeric`, its scale lost; a
/// `char`, unpadded; an enum, its label not kept).  No column wanted (a
/// count of an index's range): the entries alone.  PostgreSQL's
/// index-only scan, without its visibility map: nucleus's entries are
/// versioned as its rows are.
struct FromEntries<'a> {
    /// The index's columns, decoded from the entry's key when one is
    /// wanted that the primary key does not give.
    index: Option<&'a crate::catalog::Index>,
    /// The primary key's, decoded from the entry's value when one is
    /// wanted.
    pk: bool,
}

impl<'a> FromEntries<'a> {
    fn of(table: &Table, index: &'a crate::catalog::Index, wanted: &[bool]) -> Option<Self> {
        let exact = |c: usize| {
            matches!(
                table.columns.get(c).map(|col| &col.ty),
                Some(
                    DataType::Bool
                        | DataType::SmallInt
                        | DataType::Integer
                        | DataType::BigInt
                        | DataType::Text
                        | DataType::Bytea
                        | DataType::Date
                        | DataType::Time
                        | DataType::Timestamp
                        | DataType::TimestampTz
                )
            )
        };
        let held = |c: usize| {
            index.method.is_none()
                && (0..index.columns.len()).any(|j| {
                    index.columns[j] == c
                        && index.exprs[j].is_none()
                        && index.orderings[j].is_none()
                })
        };
        let (mut pk, mut by_index) = (false, false);
        for (c, _) in wanted.iter().enumerate().filter(|(_, w)| **w) {
            if !exact(c) {
                return None;
            }
            if table.primary_key.contains(&c) {
                pk = true;
            } else if held(c) {
                by_index = true;
            } else {
                return None;
            }
        }
        Some(Self {
            index: by_index.then_some(index),
            pk,
        })
    }

    /// The row an entry gives: its columns wanted, the others NULL.
    fn row(&self, table: &Table, key: &[u8], pk: &[u8]) -> Result<Row> {
        let mut row = vec![Value::Null; table.columns.len()];
        if let Some(index) = self.index {
            let at = crate::catalog::INDEX_PREFIX_LEN.min(key.len());
            let (values, _) = crate::encoding::decode_key(&key[at..], index.columns.len())?;
            for (j, v) in values.into_iter().enumerate() {
                if index.exprs[j].is_none() && index.orderings[j].is_none() {
                    row[index.columns[j]] = v;
                }
            }
        }
        if self.pk {
            let (values, _) = crate::encoding::decode_key(pk, table.primary_key.len())?;
            for (&c, v) in table.primary_key.iter().zip(values) {
                row[c] = v;
            }
        }
        Ok(row)
    }
}

/// The bytes a json number's key starts with ([`crate::encoding::encode_key_value`]
/// of a json value, up to and with its kind): where a json integer's and
/// a json string's keys part, and the integer's next byte.
fn number_head() -> &'static [u8] {
    static HEAD: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    HEAD.get_or_init(|| {
        let key = |json: &str| {
            let mut out = Vec::new();
            let v = crate::json::from_text(json).expect("a json constant");
            crate::encoding::encode_key_value(&mut out, &v);
            out
        };
        let (int, text) = (key("1"), key("\"x\""));
        let common = int.iter().zip(&text).take_while(|(a, b)| a == b).count();
        int[..=common].to_vec()
    })
}

/// The rows a secondary index's first entries fetch together: one — a
/// lookup that wants one row (an existence check: TPC-H Q22's `NOT
/// EXISTS`, 1.43× slower with four) fetches none past it —, then
/// [`nucleus_kv::GET_MANY`] a group.
const INDEX_GROUP_FIRST: usize = 1;

/// [`scan_some`] through a secondary index: its entries read a group at a
/// time (the first of one), the group's rows fetched by their primary keys together
/// ([`crate::storage::TableStorage::get_many`]: their descents' cache misses overlap — a
/// `lineitem` lookup's ~7 rows, TPC-H Q20), handed on in the entries'
/// order.
struct IndexRows<'a> {
    entries: IndexEntries<'a>,
    storage: std::sync::Arc<dyn crate::storage::TableStorage>,
    table: &'a Table,
    ctx: &'a Ctx<'a>,
    wanted: Option<&'a [bool]>,
    base: Vec<u8>,
    labels: crate::enums::Labels,
    sealed: bool,
    /// The columns wanted are the entries' ([`FromEntries`]): no row
    /// fetched.
    from_entries: Option<FromEntries<'a>>,
    /// A multi-valued index's (PLAN.md §M15 D5): the rows' keys read,
    /// each row read once however many of its entries the range holds.
    seen: Option<SeenKeys>,
    /// The multi-valued condition out of the scan's filter (gh #22,
    /// [`Access::marked`]): a row of an entry that does not answer it
    /// is read whole and checked.
    marked: Option<&'a (Expr, bool)>,
    /// This group's rows in their entries' order: a key, and the row
    /// where the entry gave it; else whether it is to be checked.
    pending: Vec<(Vec<u8>, Option<Row>, bool)>,
    keys: Vec<Vec<u8>>,
    /// The keys of rows read whole, to be checked.
    checked: Vec<Vec<u8>>,
    rows: Vec<Option<Row>>,
    ready: std::collections::VecDeque<(Vec<u8>, Row)>,
    group: usize,
    done: bool,
}

/// The primary keys of the rows a multi-valued index's scan has read
/// ([`IndexRows`]): their bytes one after another, found by their hash
/// (a key of the same hash and other bytes, rare, in a set of its own) —
/// no allocation a key, and only the hashes' table moved as it grows
/// (gh #22: a set of the keys themselves cost a ninth of a range's scan).
#[derive(Default)]
struct SeenKeys {
    build: crate::fasthash::FastBuild,
    at: crate::fasthash::FastMap<u64, u32>,
    bytes: Vec<u8>,
    ends: Vec<u32>,
    other: std::collections::HashSet<Vec<u8>, crate::fasthash::FastBuild>,
}

impl SeenKeys {
    /// Whether `key` was not seen before (now it is).
    fn insert(&mut self, key: &[u8]) -> bool {
        use std::hash::BuildHasher;
        let h = self.build.hash_one(key);
        match self.at.entry(h) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(u32::try_from(self.ends.len()).unwrap_or(u32::MAX));
                self.bytes.extend_from_slice(key);
                self.ends
                    .push(u32::try_from(self.bytes.len()).unwrap_or(u32::MAX));
                true
            }
            std::collections::hash_map::Entry::Occupied(o) => {
                let i = *o.get() as usize;
                let start = i.checked_sub(1).map_or(0, |j| self.ends[j] as usize);
                if self.bytes.get(start..self.ends[i] as usize) == Some(key) {
                    false
                } else {
                    self.other.insert(key.to_vec())
                }
            }
        }
    }
}

/// A secondary index's entries for [`IndexRows`]: owned, or those read
/// first owned and the rest lent from the store's chunks.
enum IndexEntries<'a> {
    Owned(nucleus_kv::KvIter<'a>),
    Lent(std::vec::IntoIter<(Vec<u8>, Vec<u8>)>, Entries<'a>),
}

/// An entry of [`IndexEntries`]: its key and value (the row's primary
/// key), owned or lent.
enum IndexEntry<'e> {
    Owned(Vec<u8>, Vec<u8>),
    Lent(&'e [u8], &'e [u8]),
}

impl IndexEntry<'_> {
    fn parts(&self) -> (&[u8], &[u8]) {
        match self {
            Self::Owned(k, v) => (k, v),
            Self::Lent(k, v) => (k, v),
        }
    }
}

impl IndexEntries<'_> {
    fn next(&mut self) -> Result<Option<IndexEntry<'_>>> {
        match self {
            Self::Owned(it) => match it.next() {
                None => Ok(None),
                Some(e) => {
                    let (k, v) = e?;
                    Ok(Some(IndexEntry::Owned(k, v)))
                }
            },
            Self::Lent(first, rest) => match first.next() {
                Some((k, v)) => Ok(Some(IndexEntry::Owned(k, v))),
                None => Ok(rest.next()?.map(|(k, v)| IndexEntry::Lent(k, v))),
            },
        }
    }
}

/// Whether entry `entry` (its row's primary key `pk`) answers `marked`,
/// the multi-valued condition, if there is one: marked, and — a range's —
/// its value an integer.
fn answers_marked(marked: Option<&(Expr, bool)>, entry: &[u8], pk: &[u8]) -> bool {
    let Some((_, range)) = marked else {
        return true;
    };
    if !crate::multikey::is_marked(entry, pk) {
        return false;
    }
    if !range {
        return true;
    }
    // A marked value is a string, an integer or a boolean: a number's
    // key is an integer's.
    entry
        .get(crate::catalog::INDEX_PREFIX_LEN..)
        .is_some_and(|at| at.starts_with(number_head()))
}

impl IndexRows<'_> {
    /// The next group's rows into `ready`.
    fn fill(&mut self) -> Result<()> {
        self.pending.clear();
        let Self {
            entries,
            seen,
            pending,
            base,
            marked,
            from_entries,
            table,
            group,
            done,
            ..
        } = self;
        for _ in 0..*group {
            let Some(e) = entries.next()? else {
                *done = true;
                break;
            };
            crate::budget::charge_scan()?;
            let (entry, pk) = e.parts();
            if let Some(seen) = seen
                && !seen.insert(pk)
            {
                continue;
            }
            let mut k = Vec::with_capacity(base.len() + pk.len());
            k.extend_from_slice(base);
            k.extend_from_slice(pk);
            if !answers_marked(*marked, entry, pk) {
                pending.push((k, None, true));
                continue;
            }
            match from_entries {
                Some(f) => {
                    let row = f.row(table, entry, pk)?;
                    pending.push((k, Some(row), false));
                }
                None => pending.push((k, None, false)),
            }
        }
        self.group = nucleus_kv::GET_MANY;
        self.keys.clear();
        self.checked.clear();
        for (k, row, check) in &self.pending {
            if row.is_none() {
                if *check {
                    self.checked.push(k.clone());
                } else {
                    self.keys.push(k.clone());
                }
            }
        }
        let mut fetched = self.fetch(false)?.into_iter();
        let mut whole = self.fetch(true)?.into_iter();
        for (k, row, check) in std::mem::take(&mut self.pending) {
            let row = match (row, check) {
                (Some(row), _) => Some(row),
                (None, false) => fetched.next().flatten(),
                (None, true) => match whole.next().flatten() {
                    Some(row) => {
                        let (cond, _) = self.marked.expect("a condition to check");
                        if !cond.holds(&env(&row, self.ctx, None))? {
                            continue;
                        }
                        Some(row)
                    }
                    None => None,
                },
            };
            match row {
                Some(row) => self.ready.push_back((k, row)),
                None if self.sealed => {}
                None => return Err(Error::internal("index entry without its row")),
            }
        }
        Ok(())
    }

    /// The rows of the group's keys (`whole`: of those to be checked, all
    /// their columns), in their order.
    fn fetch(&mut self, whole: bool) -> Result<Vec<Option<Row>>> {
        let (keys, wanted) = if whole {
            (&self.checked, None)
        } else {
            (&self.keys, self.wanted)
        };
        self.rows.clear();
        match keys.as_slice() {
            [] => {}
            // One: a plain fetch, no group's set-up.
            [k] => {
                let row =
                    self.storage
                        .get(self.ctx.txn, self.table, k, wanted, &mut self.labels)?;
                self.rows.push(row);
            }
            _ => self.storage.get_many(
                self.ctx.txn,
                self.table,
                keys,
                wanted,
                &mut self.labels,
                &mut self.rows,
            )?,
        }
        Ok(std::mem::take(&mut self.rows))
    }
}

impl Iterator for IndexRows<'_> {
    type Item = Result<(Vec<u8>, Row)>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.ready.is_empty() {
            if self.done {
                return None;
            }
            if let Err(e) = self.fill() {
                self.done = true;
                return Some(Err(e));
            }
        }
        self.ready.pop_front().map(Ok)
    }
}

/// A key range's entries read a chunk at a time, each borrowed from the
/// chunk ([`nucleus_kv::KvTxn::scan_chunks`]).
pub struct Entries<'a> {
    chunks: Box<dyn nucleus_kv::KvChunks + 'a>,
    chunk: nucleus_kv::Chunk,
    pos: usize,
    done: bool,
}

impl<'a> Entries<'a> {
    /// The entries in `(start, end)`, read as the statement reads
    /// (validated when it must be).
    pub fn new(ctx: &'a Ctx<'a>, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Self> {
        Self::over(ctx.txn, ctx.validated, start, end)
    }

    /// The entries in `(start, end)` of `txn` (`validated`: reads checked
    /// at commit).
    pub fn over(
        txn: &'a dyn nucleus_kv::KvTxn,
        validated: bool,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Self> {
        let chunks = if validated {
            txn.scan_chunks_validated(start, end)?
        } else {
            txn.scan_chunks(start, end)?
        };
        Ok(Self {
            chunks,
            chunk: nucleus_kv::Chunk::new(),
            pos: 0,
            done: false,
        })
    }

    /// [`Entries::over`], `fragment` run where the entries are kept if the
    /// store does ([`nucleus_kv::KvTxn::scan_chunks_where`]).
    pub fn over_where(
        txn: &'a dyn nucleus_kv::KvTxn,
        validated: bool,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        fragment: Option<&[u8]>,
    ) -> Result<Self> {
        if let Some(f) = fragment
            && let Some(chunks) = txn.scan_chunks_where(start, end, validated, f)?
        {
            return Ok(Self {
                chunks,
                chunk: nucleus_kv::Chunk::new(),
                pos: 0,
                done: false,
            });
        }
        Self::over(txn, validated, start, end)
    }

    /// Only how many entries there are wanted from here on: keys and
    /// values may come empty ([`nucleus_kv::KvChunks::count_only`]).
    pub fn count_only(&mut self) {
        self.chunks.count_only();
    }

    /// Keys may come escaped from here on
    /// ([`nucleus_kv::KvChunks::escaped_keys`]; [`Entries::next_entry`]
    /// says which, [`user_key`] decodes one).
    pub fn escaped_keys(&mut self) {
        self.chunks.escaped_keys();
    }

    /// The next entries handed to `each` where the store keeps them
    /// ([`nucleus_kv::KvChunks::visit`]) — once the chunk's are taken;
    /// `None`: read on with [`next_entry`](Self::next_entry).
    pub fn visit(
        &mut self,
        max: usize,
        each: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Option<usize>> {
        if self.pos < self.chunk.len() || self.done {
            return Ok(None);
        }
        Ok(self.chunks.visit(max, each)?)
    }

    /// The next entries — up to `max`, all from one chunk —, as the
    /// chunk and their positions in it: lent until the next call, so a
    /// caller can read them twice (a scan that tests some columns first,
    /// [`crate::storage::BatchSource::next_batch_tested`]).
    pub fn next_run(
        &mut self,
        max: usize,
    ) -> Result<Option<(&nucleus_kv::Chunk, std::ops::Range<usize>)>> {
        while self.pos == self.chunk.len() {
            if self.done {
                return Ok(None);
            }
            self.pos = 0;
            self.chunk.clear();
            if !self.chunks.next_chunk(&mut self.chunk)? {
                self.done = true;
                return Ok(None);
            }
        }
        let from = self.pos;
        self.pos = (from + max.max(1)).min(self.chunk.len());
        Ok(Some((&self.chunk, from..self.pos)))
    }

    /// The next entry.
    #[allow(clippy::should_implement_trait)] // it lends from the chunk
    #[inline]
    pub fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        Ok(self.next_entry()?.map(|(k, v, _)| (k, v)))
    }

    /// [`next`](Self::next), and whether its key is escaped
    /// ([`escaped_keys`](Self::escaped_keys)).
    pub fn next_entry(&mut self) -> Result<Option<(&[u8], &[u8], bool)>> {
        if self.pos == self.chunk.len() {
            if self.done {
                return Ok(None);
            }
            self.pos = 0;
            self.chunk.clear();
            if !self.chunks.next_chunk(&mut self.chunk)? {
                self.done = true;
                return Ok(None);
            }
        }
        self.pos += 1;
        let i = self.pos - 1;
        Ok(Some((
            self.chunk.key(i),
            self.chunk.value(i),
            self.chunk.escaped(),
        )))
    }
}

/// A key as a user key: decoded when `escaped`
/// ([`Entries::escaped_keys`]).
pub fn user_key(key: &[u8], escaped: bool) -> Result<std::borrow::Cow<'_, [u8]>> {
    if !escaped {
        return Ok(std::borrow::Cow::Borrowed(key));
    }
    let mut out = Vec::with_capacity(key.len());
    nucleus_kv::unescape_onto(key, &mut out)
        .ok_or_else(|| Error::internal("an undecodable escaped key"))?;
    Ok(std::borrow::Cow::Owned(out))
}

/// The entries under `keys` (sorted, each once) of `txn`, below `end`,
/// read by a merge with the store's scan (PLAN.md §M14.21 T5b): `f` gets
/// each key's position, the key and its value (keys with no entry are
/// left out).  Where the keys lie far apart each is looked up — a
/// descent; where they lie close the scan reads on through the entries
/// between, a chunk at a time, as a scan does, passing the unwanted by
/// their keys — PostgreSQL's bitmap heap scan, Lucene's `advance`.  Which
/// is cheaper depends on the share of the entries passed that are
/// wanted: a lookup costs about what reading [`SEEK_ENTRIES`] entries
/// does, so reading on pays above one in that many.  The share is
/// measured as it goes — each chunk read on, a probe of [`PROBE`] entries
/// where it is not yet known and every [`PROBE_EVERY`]th lookup — and
/// kept in `density` for the caller's next keys (a statement's blocks of
/// found rows share it), so where it is known to be low no scan is
/// opened.
pub fn entries_at(
    txn: &dyn nucleus_kv::KvTxn,
    validated: bool,
    keys: &[Vec<u8>],
    end: Bound<&[u8]>,
    density: &mut Option<f64>,
    f: &mut dyn FnMut(usize, &[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let Some(last) = keys.last() else {
        return Ok(());
    };
    // The scan ends at the last key: past it, reading on would pass
    // entries none wanted.
    let end = match end {
        Bound::Excluded(e) if e <= last.as_slice() => end,
        Bound::Included(e) if e < last.as_slice() => end,
        _ => Bound::Included(last.as_slice()),
    };
    let dense_at = |d: f64| d * SEEK_ENTRIES as f64 > 1.0;
    let mut chunks: Option<Box<dyn nucleus_kv::KvChunks + '_>> = None;
    let mut chunk = nucleus_kv::Chunk::new();
    let mut i = 0;
    // The keys wanted from the next one on: the scan passes over the
    // others by their keys, their values not read.
    let next = std::cell::Cell::new(0usize);
    let want = |k: &[u8]| {
        let mut j = next.get();
        while j < keys.len() && keys[j].as_slice() < k {
            j += 1;
        }
        next.set(j);
        j < keys.len() && keys[j] == k
    };
    // Reading on, or looking each key up, a probe where the share is not
    // known and every [`PROBE_EVERY`]th lookup; the scan, opened at the
    // first key that reads it, is behind after lookups and sought on (one
    // that cannot seek reads on).
    let mut dense = density.is_some_and(dense_at);
    let (mut probe_due, mut lookups, mut behind, mut can_seek) =
        (density.is_none(), 0usize, false, true);
    let (mut group, mut found): (Vec<&[u8]>, Vec<Option<Vec<u8>>>) = (Vec::new(), Vec::new());
    while i < keys.len() {
        // Lookups a group at a time, up to the next probe: their descents'
        // cache misses overlap ([`nucleus_kv::KvTxn::get_many`]; a JSON
        // index's 2,000 rows of 200,000, PLAN.md §M14.33 S19).
        let n = (PROBE_EVERY - lookups % PROBE_EVERY)
            .min(nucleus_kv::GET_MANY)
            .min(keys.len() - i);
        if !dense && !probe_due && !validated && n > 1 {
            group.clear();
            group.extend(keys[i..i + n].iter().map(Vec::as_slice));
            txn.get_many(&group, &mut found)?;
            for (j, v) in found.drain(..).enumerate() {
                if let Some(v) = v {
                    f(i + j, &keys[i + j], &v)?;
                }
            }
            i += n;
            lookups += n;
            probe_due = lookups % PROBE_EVERY == 0;
            behind = true;
            continue;
        }
        if !dense && !probe_due {
            let k = keys[i].as_slice();
            let v = if validated {
                txn.get_validated(k)?
            } else {
                txn.get(k)?
            };
            if let Some(v) = v {
                f(i, k, &v)?;
            }
            i += 1;
            lookups += 1;
            probe_due = lookups % PROBE_EVERY == 0;
            behind = true;
            continue;
        }
        let fresh = chunks.is_none();
        let c = match chunks.as_mut() {
            Some(c) => c,
            None => {
                let from = Bound::Included(keys[i].as_slice());
                behind = false;
                chunks.insert(if validated {
                    txn.scan_chunks_validated(from, end)?
                } else {
                    txn.scan_chunks(from, end)?
                })
            }
        };
        let behind_was = behind || fresh;
        if behind {
            behind = false;
            can_seek = c.seek(&keys[i])?;
            dense |= !can_seek;
        }
        // Reading on, and a probe, pass over at most what the lookups of
        // the keys they may find would cost (a scan that cannot seek,
        // anything).
        let n = if dense {
            nucleus_kv::CHUNK_ENTRIES
        } else {
            PROBE
        }
        .min(keys.len() - i);
        let most = if !can_seek {
            usize::MAX
        } else if dense {
            n * SEEK_ENTRIES
        } else {
            2 * SEEK_ENTRIES
        };
        // The scan is at a key wanted (opened or sought to it), or reads
        // on: the entry it starts at is not a sample of the share.
        let at_key = !dense || behind_was;
        probe_due = false;
        next.set(i);
        let mut skipped = 0;
        if !c.next_chunk_where(&mut chunk, n, Some(&want), &mut skipped, most)? {
            return Ok(());
        }
        // The keys this chunk holds, each found by a binary search over
        // the rest of it (a scan that cannot pass over others gives them
        // too).
        let mut pos = 0;
        let len = chunk.len();
        while len > 0 && i < keys.len() && keys[i].as_slice() <= chunk.key(len - 1) {
            let k = keys[i].as_slice();
            let (mut lo, mut hi) = (pos, len);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if chunk.key(mid) < k {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            pos = lo;
            if pos < len && chunk.key(pos) == k {
                f(i, k, chunk.value(pos))?;
                pos += 1;
            }
            i += 1;
        }
        let first = usize::from(at_key && len > 0);
        if can_seek && len + skipped > first {
            // The share wanted of the entries passed: reading on pays
            // above one in what a lookup costs.
            let d = (len - first) as f64 / (len + skipped - first) as f64;
            *density = Some(d);
            dense = dense_at(d);
        }
    }
    Ok(())
}

/// The rows of `t` under `keys` (sorted, each once), as `txn` sees them,
/// the columns `wanted` marks decoded, each with its key's position —
/// those there are ([`crate::storage::TableStorage::rows_at`]: a merge
/// with the table's scan).  Many are read on the statement's workers, the
/// keys cut into as many runs, each merged with a scan of its own over
/// the transaction's shared reads — PostgreSQL's parallel bitmap heap
/// scan; the rows come back in key order.
pub fn rows_at(
    txn: &dyn nucleus_kv::KvTxn,
    t: &Table,
    keys: &[Vec<u8>],
    wanted: Option<&[bool]>,
    density: &mut Option<f64>,
) -> Result<Vec<(usize, Row)>> {
    let storage = crate::storage::of(t)?;
    let workers = crate::budget::workers().min(keys.len() / FOUND_PART);
    let shared = match txn.shared() {
        Some(s) if workers > 1 => s,
        _ => {
            let mut out = Vec::with_capacity(keys.len());
            storage.rows_at(txn, t, keys, wanted, density, &mut |i, row| {
                out.push((i, row));
                Ok(())
            })?;
            return Ok(out);
        }
    };
    let part = keys.len().div_ceil(workers);
    // Each worker from the share known so far, measuring its own.
    let start = *density;
    let ambient = crate::parallel::Ambient::capture();
    let instance = txn.instance();
    let parts: Vec<Result<Vec<(usize, Row)>>> = std::thread::scope(|sc| {
        let handles: Vec<_> = keys
            .chunks(part)
            .enumerate()
            .map(|(m, run)| {
                let (storage, ambient) = (&storage, &ambient);
                nucleus_platform::session_thread("nucleus worker")
                    .spawn_scoped(sc, move || {
                        let (rows, scanned) = ambient.run(|| {
                            let txn = crate::parallel::SharedTxn(shared, instance);
                            let mut rows = Vec::with_capacity(run.len());
                            let mut density = start;
                            storage.rows_at(
                                &txn,
                                t,
                                run,
                                wanted,
                                &mut density,
                                &mut |i, row| {
                                    rows.push((i + m * part, row));
                                    Ok(())
                                },
                            )?;
                            Ok(rows)
                        });
                        crate::budget::add_scanned(scanned);
                        rows
                    })
                    .expect("a worker thread")
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::internal("a worker panicked")))
            })
            .collect()
    });
    let mut out = Vec::with_capacity(keys.len());
    for p in parts {
        out.extend(p?);
    }
    Ok(out)
}

/// The fewest found rows a worker reads ([`rows_at`]): a thread costs
/// tens of µs to start, a row about one to read.
const FOUND_PART: usize = 256;

/// What a lookup costs, in entries read on past (measured: PLAN.md
/// §M14.21 T5b).
const SEEK_ENTRIES: usize = 16;
/// The entries a probe takes at most.
const PROBE: usize = 16;
/// Lookups between probes.
const PROBE_EVERY: usize = 1024;

/// A `LIMIT`'s count (`None`: every row) and the rows its `OFFSET` skips.
pub(crate) fn row_counts(
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &Ctx,
    outer: Option<&Env>,
) -> Result<(Option<usize>, usize)> {
    let e = env(&[], ctx, outer);
    let count = |x: Option<&Expr>, what: &str| -> Result<Option<usize>> {
        match x.map(|x| x.eval(&e)).transpose()? {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Int(n)) if n >= 0 => Ok(Some(n as usize)),
            Some(v) => Err(Error::invalid_parameter(format!(
                "{what} must not be negative or non-integer: {v}"
            ))),
        }
    };
    Ok((
        count(limit, "LIMIT")?,
        count(offset, "OFFSET")?.unwrap_or(0),
    ))
}

/// Rows (with keys) of `table` matching `filter`, as they are read.
pub fn matching<'a>(
    table: &'a Table,
    access: &'a Access,
    filter: Option<&'a Expr>,
    ctx: &'a Ctx<'a>,
) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>> {
    Ok(Box::new(scan(table, access, ctx, None)?.filter_map(
        move |r| {
            let (k, row) = match r {
                Ok(x) => x,
                Err(e) => return Some(Err(e)),
            };
            match filter.map_or(Ok(true), |f| f.holds(&env(&row, ctx, None))) {
                Ok(true) => Some(Ok((k, row))),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            }
        },
    )))
}

/// A row with its key, as a stash keeps it: the key first, as `bytea`.
pub fn keyed(key: Vec<u8>, row: Row) -> Row {
    let mut out = Vec::with_capacity(row.len() + 1);
    out.push(Value::Bytea(key.into()));
    out.extend(row);
    out
}

/// The key and row of a [`keyed`] row.
pub fn unkeyed(mut row: Row) -> Result<(Vec<u8>, Row)> {
    let rest = row.split_off(1);
    match row.pop() {
        Some(Value::Bytea(k)) => Ok((k.to_vec(), rest)),
        _ => Err(Error::internal("a stashed row without its key")),
    }
}

/// Every keyed row of `table` matching `filter`, stashed (past work_mem in
/// scratch space): what a write that reads its own table collects first.
pub fn matching_stash(
    table: &Table,
    access: &Access,
    filter: Option<&Expr>,
    ctx: &Ctx,
) -> Result<crate::spill::Stored> {
    if let Some(s) = matching_stash_vectorized(table, access, filter, ctx)? {
        return Ok(s);
    }
    let mut s = crate::spill::Stash::new();
    for r in matching(table, access, filter, ctx)? {
        let (k, row) = r?;
        s.push(keyed(k, row))?;
    }
    s.seal()
}

/// [`matching_stash`] through the vectorized executor — the scan and the
/// filter a batch at a time, in parallel when they can be — for a table
/// whose rows are keyed by their primary key (each row's key is computed
/// from its values, so the scan need not carry it); `None` when the scan
/// cannot run so.  The rows, their order and the errors are a single
/// pass's ([`crate::vector::rows`]).
fn matching_stash_vectorized(
    table: &Table,
    access: &Access,
    filter: Option<&Expr>,
    ctx: &Ctx,
) -> Result<Option<crate::spill::Stored>> {
    if table.primary_key.is_empty() || by_whole_key(table, access) {
        return Ok(None);
    }
    let plan = Plan::Scan {
        table: table.clone(),
        access: access.clone(),
        filter: filter.cloned(),
        estimate: None,
    };
    let Some(rows) = crate::vector::rows(&plan, ctx, None)? else {
        return Ok(None);
    };
    let mut s = crate::spill::Stash::new();
    for r in rows {
        let row = r?;
        s.push(keyed(row_key_of(table, &row, None), row))?;
    }
    Ok(Some(s.seal()?))
}

/// Rows (with keys) of `table` matching `filter`.
pub fn matching_rows(
    table: &Table,
    access: &Access,
    filter: Option<&Expr>,
    ctx: &Ctx,
) -> Result<Vec<(Vec<u8>, Row)>> {
    let mut out = Vec::new();
    for r in scan(table, access, ctx, None)? {
        let (k, row) = r?;
        let keep = match filter {
            None => true,
            Some(f) => f.holds(&env(&row, ctx, None))?,
        };
        if keep {
            out.push((k, row));
        }
    }
    Ok(out)
}

/// The primary key of a row as stored (hidden row ids excluded).
pub fn pk_of(table: &Table, row: &[Value]) -> Vec<Value> {
    table.primary_key.iter().map(|&c| row[c].clone()).collect()
}

/// The key bytes after a table's primary index prefix.
pub fn pk_suffix<'k>(_table: &Table, key: &'k [u8]) -> &'k [u8] {
    &key[crate::catalog::INDEX_PREFIX_LEN..]
}

/// What a join needs besides its inputs.
#[derive(Clone, Copy)]
struct JoinSpec<'a> {
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    left_width: usize,
    right_width: usize,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
}

impl<'a> JoinSpec<'a> {
    fn matches(&self, combined: &Row) -> Result<bool> {
        match self.on {
            None => Ok(true),
            Some(on) => on.holds(&env(combined, self.ctx, self.outer)),
        }
    }

    /// A left row with NULLs for the right's columns.
    fn left_padded(&self, mut l: Row) -> Row {
        l.extend(std::iter::repeat_n(Value::Null, self.right_width));
        l
    }

    /// A right row with NULLs for the left's columns.
    fn right_padded(&self, r: &[Value]) -> Row {
        let mut padded = vec![Value::Null; self.left_width];
        padded.extend_from_slice(r);
        padded
    }

    /// What an unmatched left row gives: padded (LEFT, FULL), itself (an
    /// anti join), or nothing.
    fn unmatched(&self, l: Row) -> Option<Row> {
        match self.kind {
            JoinType::Left | JoinType::Full => Some(self.left_padded(l)),
            JoinType::Anti => Some(l),
            JoinType::Inner | JoinType::Semi => None,
        }
    }

    /// Whether a left row comes out once, by itself, when matched or not
    /// (semi and anti joins).
    fn existence(&self) -> bool {
        matches!(self.kind, JoinType::Semi | JoinType::Anti)
    }

    /// The hash join keys, if any.
    fn keys(&self) -> Option<(&'a [Expr], &'a [Expr])> {
        match self.algo {
            JoinAlgo::Hash {
                left_keys,
                right_keys,
                ..
            } => Some((left_keys, right_keys)),
            JoinAlgo::NestedLoop | JoinAlgo::Lookup => None,
        }
    }
}

/// A bind join reads at most this many rows of its local side before its
/// foreign side; more, and the foreign side is read whole.
pub(crate) const BIND_ROWS: usize = 100_000;

/// Joins `left` with `right`: the right input is stashed (past work_mem in
/// scratch space), then joined in memory, by a grace hash join (both sides
/// partitioned by key, pairs joined in turn), or by blocks of left rows
/// read against it (a block nested loop).
#[allow(clippy::too_many_arguments)]
fn join<'a>(
    node: &'a Plan,
    left: &'a Plan,
    right: &'a Plan,
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    let spec = JoinSpec {
        kind,
        on,
        algo,
        left_width: left.width(),
        right_width: right.width(),
        ctx,
        outer,
    };
    if *algo == JoinAlgo::Lookup {
        return lookup_join(build(left, ctx, outer)?, right, spec);
    }
    // A bind join (PLAN.md §M24 X8): a foreign right side, a local left one
    // read first while it is small — its keys sent with the right side's
    // read, so the source returns only the rows that can join.
    if let JoinAlgo::Hash {
        left_keys,
        right_keys,
        build_left: false,
        ..
    } = algo
        && matches!(
            kind,
            JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti
        )
        && crate::foreign::feeds_foreign(right, right_keys)
        && !crate::foreign::feeds_foreign(left, left_keys)
    {
        let mut left_rows = build(left, ctx, outer)?;
        let mut first = Vec::new();
        for r in left_rows.by_ref() {
            first.push(r?);
            if first.len() > BIND_ROWS {
                break;
            }
        }
        if first.len() <= BIND_ROWS {
            let sets = crate::foreign::key_sets(
                first.iter().map(|r| Ok(std::borrow::Cow::Borrowed(r))),
                left_keys,
                ctx,
                outer,
            );
            crate::foreign::bind_keys(ctx, right, right_keys, &sets);
        }
        let right_rows = stash(build(right, ctx, outer)?)?;
        let left_rows: Rows<'a> = Box::new(first.into_iter().map(Ok).chain(left_rows));
        return join_with(left_rows, right_rows, spec, 0);
    }
    // A probe side's run that did not become a pipeline made this join's
    // build side already (`crate::vector::prepare`): it is taken.
    let made = match algo {
        JoinAlgo::Hash {
            build_left: false, ..
        } => crate::vector::take_built(ctx, node),
        _ => None,
    };
    // An adaptive join: its right side made as the hash join makes it,
    // then looked at — few rows look the left side up instead.
    let made = match algo {
        JoinAlgo::Hash {
            left_keys,
            right_keys,
            adaptive: Some(a),
            ..
        } => {
            use crate::vector::{Built, Gathered, JoinTable};
            let (built, fresh) = match made {
                Some(b) => (b, false),
                None => {
                    // A recursive query's round (PLAN.md §M14.34 G1): its
                    // rows at hand, counted before a table is made of them.
                    let round = match right {
                        p if is_round(p) => {
                            let rows = build(right, ctx, outer)?.collect::<Result<Vec<Row>>>()?;
                            if rows.len() <= a.below {
                                return adaptive_lookups(rows, a, spec);
                            }
                            Some(rows)
                        }
                        _ => None,
                    };
                    let source = |round: Option<Vec<Row>>| -> Result<Rows<'a>> {
                        match round {
                            Some(rows) => Ok(Box::new(rows.into_iter().map(Ok))),
                            None => build(right, ctx, outer),
                        }
                    };
                    let mut table = None;
                    if round.is_none()
                        && crate::vector::probe_side(left)
                        && crate::vector::probes(right)
                    {
                        table = JoinTable::parallel(right, right_keys, ctx, outer)?;
                    }
                    let built = match table {
                        Some(t) => Built::Table(std::sync::Arc::new(t)),
                        None if crate::vector::probe_side(left) => {
                            match JoinTable::gather(
                                source(round)?,
                                right.width(),
                                right_keys,
                                ctx,
                                outer,
                            )? {
                                Gathered::Table(t) => Built::Table(std::sync::Arc::new(t)),
                                Gathered::Stored(rows) => Built::Stored(rows),
                            }
                        }
                        None => Built::Stored(stash(source(round)?)?),
                    };
                    (built, true)
                }
            };
            let built = match built {
                Built::Table(t) if t.len() <= a.below => {
                    return adaptive_lookups(t.rows_in_order(), a, spec);
                }
                Built::Stored(crate::spill::Stored::Memory(rows)) if rows.len() <= a.below => {
                    return adaptive_lookups(rows, a, spec);
                }
                b => b,
            };
            if let Built::Table(table) = &built
                && fresh
            {
                crate::keyfilter::register(ctx, left, right, kind, left_keys, &|j| {
                    table.key_ints(j)
                });
            }
            Some(built)
        }
        _ => made,
    };
    let made = match made {
        Some(crate::vector::Built::Table(table)) => {
            let JoinAlgo::Hash {
                left_keys,
                right_keys,
                ..
            } = algo
            else {
                unreachable!("a hash join's table")
            };
            return probe_or_join(
                crate::vector::hash_join_table(
                    left,
                    table,
                    left_keys,
                    right_keys,
                    kind,
                    on,
                    right.width(),
                    ctx,
                    outer,
                )?,
                left,
                spec,
            );
        }
        Some(crate::vector::Built::Stored(rows)) => Some(rows),
        None => None,
    };
    // A semi or anti join hashed on its left side (the smaller), when the
    // right is a pipeline and the left fits in memory.
    if let JoinAlgo::Hash {
        left_keys,
        right_keys,
        build_left: true,
        ..
    } = algo
        && matches!(kind, JoinType::Semi | JoinType::Anti)
        && crate::vector::probes(right)
    {
        match stash(build(left, ctx, outer)?)? {
            crate::spill::Stored::Memory(rows) => {
                return crate::vector::existence_by_left(
                    rows,
                    left.width(),
                    right,
                    left_keys,
                    right_keys,
                    kind,
                    on,
                    ctx,
                    outer,
                );
            }
            stored => {
                let left_rows = std::rc::Rc::new(stored).iter();
                let right_rows = stash(build(right, ctx, outer)?)?;
                return join_with(left_rows, right_rows, spec, 0);
            }
        }
    }
    // Both sides pipelines: the table made on worker threads, when it fits.
    if let JoinAlgo::Hash {
        left_keys,
        right_keys,
        ..
    } = algo
        && made.is_none()
        && kind != JoinType::Full
        && crate::vector::probe_side(left)
        && crate::vector::probes(right)
        && let Some(table) = crate::vector::JoinTable::parallel(right, right_keys, ctx, outer)?
    {
        if !matches!(
            algo,
            JoinAlgo::Hash {
                build_left: true,
                ..
            }
        ) {
            crate::keyfilter::register(ctx, left, right, kind, left_keys, &|j| table.key_ints(j));
        }
        return probe_or_join(
            crate::vector::hash_join_table(
                left,
                std::sync::Arc::new(table),
                left_keys,
                right_keys,
                kind,
                on,
                right.width(),
                ctx,
                outer,
            )?,
            left,
            spec,
        );
    }
    // A pipeline probing a table: its right side gathered in columns, when
    // they fit.
    let gathered = match algo {
        _ if made.is_some() => made,
        JoinAlgo::Hash {
            left_keys,
            right_keys,
            build_left: false,
            ..
        } if kind != JoinType::Full && crate::vector::probe_side(left) => {
            match crate::vector::JoinTable::gather(
                build(right, ctx, outer)?,
                right.width(),
                right_keys,
                ctx,
                outer,
            )? {
                crate::vector::Gathered::Table(table) => {
                    crate::keyfilter::register(ctx, left, right, kind, left_keys, &|j| {
                        table.key_ints(j)
                    });
                    return probe_or_join(
                        crate::vector::hash_join_table(
                            left,
                            std::sync::Arc::new(table),
                            left_keys,
                            right_keys,
                            kind,
                            on,
                            right.width(),
                            ctx,
                            outer,
                        )?,
                        left,
                        spec,
                    );
                }
                crate::vector::Gathered::Stored(stored) => Some(stored),
            }
        }
        _ => None,
    };
    let right_rows = match gathered {
        Some(stored) => stored,
        None => stash(build(right, ctx, outer)?)?,
    };
    // The key filters for the left side's scans, from the right rows.
    // (Not for a join that hashes its left side: it reads the left first.)
    if let JoinAlgo::Hash {
        left_keys,
        right_keys,
        build_left: false,
        ..
    } = algo
    {
        let values = match &right_rows {
            crate::spill::Stored::Memory(rows) => crate::keyfilter::key_values(
                rows.iter().map(|r| Ok(std::borrow::Cow::Borrowed(r))),
                right_keys,
                ctx,
                outer,
            ),
            crate::spill::Stored::Run(run) => crate::keyfilter::key_values(
                std::rc::Rc::new(crate::spill::Stored::Run(run.clone()))
                    .iter()
                    .map(|r| r.map(std::borrow::Cow::Owned)),
                right_keys,
                ctx,
                outer,
            ),
        };
        crate::keyfilter::register(ctx, left, right, kind, left_keys, &|j| values[j].clone());
        // The keys as a dynamic filter for the foreign scans of the left
        // side (PLAN.md §M24 X8): only rows that can join read there.
        if matches!(kind, JoinType::Inner | JoinType::Semi)
            && crate::foreign::feeds_foreign(left, left_keys)
        {
            let sets = match &right_rows {
                crate::spill::Stored::Memory(rows) => crate::foreign::key_sets(
                    rows.iter().map(|r| Ok(std::borrow::Cow::Borrowed(r))),
                    right_keys,
                    ctx,
                    outer,
                ),
                crate::spill::Stored::Run(run) => crate::foreign::key_sets(
                    std::rc::Rc::new(crate::spill::Stored::Run(run.clone()))
                        .iter()
                        .map(|r| r.map(std::borrow::Cow::Owned)),
                    right_keys,
                    ctx,
                    outer,
                ),
            };
            crate::foreign::bind_keys(ctx, left, left_keys, &sets);
        }
    }
    // A pipeline probing a table in memory: a batch at a time, in parallel.
    if let (
        JoinAlgo::Hash {
            left_keys,
            right_keys,
            ..
        },
        crate::spill::Stored::Memory(_),
    ) = (algo, &right_rows)
        && kind != JoinType::Full
        && crate::vector::probe_side(left)
    {
        let crate::spill::Stored::Memory(rows) = right_rows else {
            unreachable!("matched above")
        };
        return probe_or_join(
            crate::vector::hash_join(
                left,
                rows,
                left_keys,
                right_keys,
                kind,
                on,
                right.width(),
                ctx,
                outer,
            )?,
            left,
            spec,
        );
    }
    join_with(build(left, ctx, outer)?, right_rows, spec, 0)
}

/// A vectorized hash join's rows — or, when its left side did not become a
/// pipeline, the right rows it gave back joined a row at a time.
fn probe_or_join<'a>(
    probed: std::result::Result<Rows<'a>, Vec<Row>>,
    left: &'a Plan,
    spec: JoinSpec<'a>,
) -> Result<Rows<'a>> {
    match probed {
        Ok(rows) => Ok(rows),
        Err(right) => join_with(
            build(left, spec.ctx, spec.outer)?,
            crate::spill::Stored::Memory(right),
            spec,
            0,
        ),
    }
}

/// An index nested loop: for each left row, the right plan (a scan by an
/// index on the join keys, reading the left row as `Outer` at depth 1) run
/// for it, its rows joined as a nested loop's — on worker threads when it
/// can ([`OnWorkers`]).
fn lookup_join<'a>(left: Rows<'a>, right: &'a Plan, spec: JoinSpec<'a>) -> Result<Rows<'a>> {
    let point = KeyLookup::of(right);
    if let Some((shared, workers)) = parallel_lookups(right, &spec) {
        let (kind, on, algo, left_width, right_width) = (
            spec.kind,
            spec.on,
            spec.algo,
            spec.left_width,
            spec.right_width,
        );
        let each = move |wctx: &Ctx, l: Row| {
            let spec = JoinSpec {
                kind,
                on,
                algo,
                left_width,
                right_width,
                ctx: wctx,
                outer: None,
            };
            lookup_one(l, right, &spec, point.as_ref())
        };
        return Ok(Box::new(OnWorkers::new(
            left,
            spec.ctx,
            shared,
            workers,
            Box::new(each),
            RowCost::of(spec.ctx, right as *const Plan as usize),
        )));
    }
    // On a store whose reads go far (a cluster's ranges), a right side
    // read by its key: a batch of left rows' rows read at once (§M22).
    let batched = point
        .as_ref()
        .is_some_and(|p| p.reads_many() && spec.outer.is_none() && spec.ctx.txn.takes_fragments());
    if batched && let Some(point) = point {
        let mut left = left;
        let mut ready: std::collections::VecDeque<Result<Row>> = std::collections::VecDeque::new();
        let mut done = false;
        return Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if let Some(r) = ready.pop_front() {
                    return Some(r);
                }
                if done {
                    return None;
                }
                let mut batch = Vec::with_capacity(LOOKUP_BATCH);
                let mut failed = None;
                for l in left.by_ref().take(LOOKUP_BATCH) {
                    match l {
                        Ok(l) => batch.push(l),
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
                done = batch.len() < LOOKUP_BATCH || failed.is_some();
                let mut out = Vec::new();
                let r = point.join_many(batch, &spec, &mut out, &mut |l, out| {
                    for r in lookup_one(l, right, &spec, None) {
                        out.push(r?);
                    }
                    Ok(())
                });
                ready.extend(out.into_iter().map(Ok));
                if let Err(e) = r {
                    ready.push_back(Err(e));
                    done = true;
                } else if let Some(e) = failed {
                    ready.push_back(Err(e));
                }
            }
        })));
    }
    Ok(Box::new(left.flat_map(move |l| match l {
        Ok(l) => lookup_one(l, right, &spec, point.as_ref()),
        Err(e) => vec![Err(e)],
    })))
}

/// Left rows a lookup join reads its right rows for at once, on a store
/// whose reads go far ([`lookup_join`]).
const LOOKUP_BATCH: usize = 1024;

/// Whether `plan` gives a recursive query's last round, as it is or
/// through projections and filters: rows at hand, cheap to count before a
/// join's table is made of them (PLAN.md §M14.34 G1).
pub(crate) fn is_round(plan: &Plan) -> bool {
    match plan {
        Plan::WorkTable { .. } => true,
        Plan::Project { input, .. } | Plan::Filter { input, .. } => is_round(input),
        _ => false,
    }
}

/// An adaptive hash join's lookups ([`crate::plan::Adaptive`]): each of
/// its right rows `rows` looks the left side's table up, the rows put
/// back as the join gives them (its left columns first).  A semi join's
/// right rows look up each key once — a `NULL` key matches nothing —, so
/// a left row is found once, and give the left rows alone.
fn adaptive_lookups<'a>(
    mut rows: Vec<Row>,
    a: &'a crate::plan::Adaptive,
    spec: JoinSpec<'a>,
) -> Result<Rows<'a>> {
    static LOOKUP: JoinAlgo = JoinAlgo::Lookup;
    crate::vector::note_adaptive_lookups();
    let semi = spec.kind == JoinType::Semi;
    if semi {
        let (_, right_keys) = spec
            .keys()
            .ok_or_else(|| Error::internal("an adaptive join without keys"))?;
        let mut seen = HashSet::new();
        let mut kept = Vec::with_capacity(rows.len());
        for r in rows {
            let e = env(&r, spec.ctx, spec.outer);
            let key = right_keys
                .iter()
                .map(|k| k.eval(&e))
                .collect::<Result<Vec<Value>>>()?;
            if !key.iter().any(Value::is_null) && seen.insert(key) {
                kept.push(r);
            }
        }
        rows = kept;
    }
    let (right_width, left_width) = (spec.right_width, spec.left_width);
    let swapped = JoinSpec {
        kind: JoinType::Inner,
        on: a.on.as_ref(),
        algo: &LOOKUP,
        left_width: right_width,
        right_width: spec.left_width,
        ctx: spec.ctx,
        outer: spec.outer,
    };
    let joined = lookup_join(Box::new(rows.into_iter().map(Ok)), &a.lookup, swapped)?;
    Ok(Box::new(joined.map(move |r| {
        r.map(|mut row| {
            row.rotate_left(right_width);
            if semi {
                row.truncate(left_width);
            }
            row
        })
    })))
}

/// A lookup join's right side that reads its rows by a key equal to the
/// left row's values — a scan of the primary index or a secondary one at
/// a key prefix, its range open beyond it, under a projection perhaps:
/// read without its plan built for each left row.  The whole primary key
/// reads its one row with a `get`; any other prefix its range, as the
/// scan does ([`scan_range`]).  Built a left row, the scan's plan — its
/// vectorized pipeline tried, its key range made twice, the storage looked
/// up by name, the index's entry decoder made — and the transaction's
/// range scan were most of a lookup's work and its allocations (PLAN.md,
/// the perf phase's reads by key, steps 2 and 3).
pub(crate) struct KeyLookup<'a> {
    scan: &'a Plan,
    table: &'a Table,
    access: &'a Access,
    /// The index read (`None`: the primary one) and its id.
    index: Option<usize>,
    id: u32,
    /// The whole primary key: a row at most, read by a `get`.
    get: bool,
    /// The scan's filter less the conditions its key applies exactly
    /// ([`Access::rest`], as the scan has it when its key is exact).
    filter: Option<Expr>,
    exprs: Option<&'a [Expr]>,
    storage: std::sync::Arc<dyn crate::storage::TableStorage>,
    /// Whether a left row was read this way (counted when dropped:
    /// [`key_lookups`]).
    read: std::sync::atomic::AtomicBool,
}

/// Lookup joins that read a left row's right rows without the plan
/// ([`KeyLookup`]) — counted for the tests.
static KEY_LOOKUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many lookup joins (or pipelines' lookup steps) read some left
/// row's right rows by their key, no plan built.
pub fn key_lookups() -> u64 {
    KEY_LOOKUPS.load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for KeyLookup<'_> {
    fn drop(&mut self) {
        if *self.read.get_mut() {
            KEY_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl<'a> KeyLookup<'a> {
    /// The read by key `right` is, if it is one.
    pub(crate) fn of(right: &'a Plan) -> Option<Self> {
        let (scan, exprs) = match right {
            Plan::Project { input, exprs } => (&**input, Some(exprs.as_slice())),
            p => (p, None),
        };
        let Plan::Scan {
            table,
            access,
            filter,
            ..
        } = scan
        else {
            return None;
        };
        let Access::Key {
            index,
            prefix,
            any,
            spread: _,
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            exact,
            marked: None,
            backward: false,
        } = access
        else {
            return None;
        };
        if !any.is_empty() {
            return None;
        }
        let columns = match index {
            None => table.primary_key.len(),
            // A multi-valued index's range may hold a row more than once
            // (PLAN.md §M15 D5): read through the plan, which reads it once.
            Some(i) if table.indexes.get(*i)?.multi() => return None,
            Some(i) => table.indexes.get(*i)?.columns.len(),
        };
        if prefix.is_empty() || prefix.len() > columns {
            return None;
        }
        let filter = if exact.is_empty() {
            filter.clone()
        } else {
            access.rest(filter.as_ref())
        };
        Some(Self {
            scan,
            table,
            access,
            index: *index,
            id: index.map_or(0, |i| table.indexes[i].id),
            get: index.is_none() && prefix.len() == columns,
            filter,
            exprs,
            storage: crate::storage::of(table).ok()?,
            read: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The key left row `l` reads (its range's start) — `Ok(None)` where
    /// the plan is to be built after all (a read validated at commit,
    /// `EXPLAIN ANALYZE`, a hash join's key filter on the scan, a value not
    /// its key column's type exactly), `Ok(Some(None))` where it reads
    /// nothing (a `NULL`).
    fn key(&self, l: &[Value], ctx: &Ctx, outer: Option<&Env>) -> Result<Option<Option<Vec<u8>>>> {
        if ctx.validated
            || ctx.profile.is_some()
            || !crate::keyfilter::of_scan(ctx, self.scan).is_empty()
        {
            return Ok(None);
        }
        // The key as `key_range_exact` makes a range's start, the buffer
        // made once at its size.
        let Access::Key { prefix, .. } = self.access else {
            return Ok(None);
        };
        let mut key = Vec::with_capacity(crate::catalog::INDEX_PREFIX_LEN + 9 * prefix.len() + 8);
        self.table.push_index_prefix(&mut key, self.id);
        let left = env(l, ctx, outer);
        let at = env(&[], ctx, Some(&left));
        for (pos, p) in prefix.iter().enumerate() {
            let v = p.eval(&at)?;
            if v.is_null() {
                return Ok(Some(None)); // `col = NULL` matches nothing
            }
            let ty = match self.index {
                None => self.table.columns[self.table.primary_key[pos]].ty,
                Some(i) => self.table.indexes[i].key_type(self.table, pos),
            };
            // A value its column's type does not hold exactly: read as
            // the plan reads it.
            let Some(v) = key_bound(v, ty) else {
                return Ok(None);
            };
            encode_key_value(&mut key, &v);
        }
        Ok(Some(Some(key)))
    }

    /// Right row `row` of left row `l`, through the scan's filter and
    /// projection.
    fn through(
        &self,
        l: &[Value],
        row: Row,
        ctx: &Ctx,
        outer: Option<&Env>,
    ) -> Result<Option<Row>> {
        let left = env(l, ctx, outer);
        let e = env(&row, ctx, Some(&left));
        if let Some(f) = &self.filter
            && !f.holds(&e)?
        {
            return Ok(None);
        }
        Ok(Some(match self.exprs {
            None => row,
            Some(exprs) => exprs.iter().map(|x| x.eval(&e)).collect::<Result<Row>>()?,
        }))
    }

    /// What left row `l` gives (its joined rows, or a semi or anti join's
    /// row itself, or nothing), pushed onto `out` — `Ok(Some(l))`, the row
    /// back, where the right side's plan is to be built for it after all
    /// ([`key`](Self::key)'s `None`).
    fn join(&self, l: Row, spec: &JoinSpec, out: &mut Vec<Row>) -> Result<Option<Row>> {
        let (ctx, outer) = (spec.ctx, spec.outer);
        let key = match self.key(&l, ctx, outer)? {
            None => return Ok(Some(l)),
            Some(key) => key,
        };
        let wanted = ctx
            .needed
            .get(&(self.scan as *const Plan as usize))
            .map(Vec::as_slice);
        let mut matched = false;
        if let Some(key) = key {
            // (Read before it is written: the workers write the line once.)
            if !self.read.load(std::sync::atomic::Ordering::Relaxed) {
                self.read.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if self.get {
                let mut labels = crate::enums::Labels::default();
                if let Some(row) =
                    self.storage
                        .get(ctx.txn, self.table, &key, wanted, &mut labels)?
                {
                    crate::budget::charge_scan()?;
                    if let Some(r) = self.through(&l, row, ctx, outer)? {
                        matched = self.matched(&l, r, spec, out)?;
                    }
                }
            } else {
                let end = prefix_end(&key);
                for r in scan_range(self.table, key, end, self.index, ctx, wanted)? {
                    let (_, row) = r?;
                    if let Some(r) = self.through(&l, row, ctx, outer)?
                        && self.matched(&l, r, spec, out)?
                    {
                        matched = true;
                        if spec.existence() {
                            break;
                        }
                    }
                }
            }
        }
        Self::ended(l, matched, spec, out);
        Ok(None)
    }

    /// What left row `l` gives once its right rows are read: a semi or
    /// anti join's row itself, or an outer join's padded row.
    fn ended(l: Row, matched: bool, spec: &JoinSpec, out: &mut Vec<Row>) {
        match (spec.kind, matched) {
            (JoinType::Semi, true) => out.push(l),
            (JoinType::Anti, false) => out.push(l),
            (JoinType::Semi | JoinType::Anti, _) => {}
            (_, true) => {}
            (_, false) => out.extend(spec.unmatched(l)),
        }
    }

    /// Whether many left rows' right rows may be read at once
    /// ([`join_many`](Self::join_many)): by the whole primary key, or by
    /// a prefix of it.
    pub(crate) fn reads_many(&self) -> bool {
        // (A sealed row whose key is destroyed has entries without it:
        // read as the scan reads them.)
        self.index.is_none() || self.table.storage != crate::sealed::SEALED
    }

    /// The rows of each of `fetch`'s spans of secondary index `i`, read at
    /// once: the spans' entries in one round ([`KvTxn::scan_many`]), then
    /// the columns wanted from the entries where they hold them
    /// ([`FromEntries`]), else every entry's row in one more
    /// ([`get_many`](crate::storage::TableStorage::get_many)).
    fn index_spans(
        &self,
        i: usize,
        fetch: &[Vec<u8>],
        ctx: &Ctx,
        wanted: Option<&[bool]>,
        labels: &mut crate::enums::Labels,
    ) -> Result<Vec<Vec<Row>>> {
        let spans = fetch
            .iter()
            .map(|k| prefix_end(k).map(|e| (k.clone(), e)))
            .collect::<Option<Vec<_>>>();
        let Some(spans) = spans else {
            return fetch
                .iter()
                .map(|k| {
                    scan_range(self.table, k.clone(), prefix_end(k), Some(i), ctx, wanted)?
                        .map(|r| r.map(|(_, row)| row))
                        .collect()
                })
                .collect();
        };
        let refs: Vec<(&[u8], &[u8])> = spans
            .iter()
            .map(|(a, b)| (a.as_slice(), b.as_slice()))
            .collect();
        let mut entries = Vec::with_capacity(spans.len());
        ctx.txn.scan_many(&refs, &mut entries)?;
        let all;
        let w = match wanted {
            Some(w) => w,
            None => {
                all = vec![true; self.table.columns.len()];
                &all
            }
        };
        if let Some(f) = FromEntries::of(self.table, &self.table.indexes[i], w) {
            return entries
                .iter()
                .map(|span| {
                    span.iter()
                        .map(|(e, pk)| f.row(self.table, e, pk))
                        .collect()
                })
                .collect();
        }
        let base = self.table.index_prefix(0);
        let keys: Vec<Vec<u8>> = entries
            .iter()
            .flatten()
            .map(|(_, pk)| [base.as_slice(), pk].concat())
            .collect();
        let mut rows = Vec::with_capacity(keys.len());
        if !keys.is_empty() {
            self.storage
                .get_many(ctx.txn, self.table, &keys, wanted, labels, &mut rows)?;
        }
        let mut rows = rows.into_iter();
        entries
            .iter()
            .map(|span| {
                span.iter()
                    .map(|_| {
                        rows.next()
                            .flatten()
                            .ok_or_else(|| Error::internal("index entry without its row"))
                    })
                    .collect()
            })
            .collect()
    }

    /// [`join`](Self::join) for many left rows, a right side read by its
    /// primary key or a prefix of it: every row's read at once
    /// ([`get_many`](crate::storage::TableStorage::get_many) or
    /// [`scan_many`](crate::storage::TableStorage::scan_many) — a
    /// cluster's ranges each asked once, §M22), what each gives pushed in
    /// the left rows' order.  A row whose read is the plan's goes to
    /// `planned`.
    fn join_many(
        &self,
        left: Vec<Row>,
        spec: &JoinSpec,
        out: &mut Vec<Row>,
        planned: &mut dyn FnMut(Row, &mut Vec<Row>) -> Result<()>,
    ) -> Result<()> {
        let (ctx, outer) = (spec.ctx, spec.outer);
        let keys = left
            .iter()
            .map(|l| self.key(l, ctx, outer))
            .collect::<Result<Vec<_>>>()?;
        let fetch: Vec<Vec<u8>> = keys.iter().filter_map(|k| k.clone().flatten()).collect();
        let wanted = ctx
            .needed
            .get(&(self.scan as *const Plan as usize))
            .map(Vec::as_slice);
        // Each key's right rows: one by the whole key, a span's by a
        // prefix.
        let mut found: Vec<Vec<Row>> = Vec::with_capacity(fetch.len());
        if !fetch.is_empty() {
            if !self.read.load(std::sync::atomic::Ordering::Relaxed) {
                self.read.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let mut labels = crate::enums::Labels::default();
            if self.get {
                let mut rows = Vec::with_capacity(fetch.len());
                self.storage.get_many(
                    ctx.txn,
                    self.table,
                    &fetch,
                    wanted,
                    &mut labels,
                    &mut rows,
                )?;
                found.extend(rows.into_iter().map(|r| r.into_iter().collect()));
            } else if let Some(i) = self.index {
                found = self.index_spans(i, &fetch, ctx, wanted, &mut labels)?;
            } else {
                let spans = fetch
                    .iter()
                    .map(|k| prefix_end(k).map(|e| (k.clone(), e)))
                    .collect::<Option<Vec<_>>>();
                let read = match &spans {
                    Some(spans) => self.storage.scan_many(
                        ctx.txn,
                        self.table,
                        spans,
                        wanted,
                        &mut labels,
                        &mut found,
                    )?,
                    None => false,
                };
                // Not so here: each read as one row's.
                if !read {
                    found.clear();
                    for k in &fetch {
                        let rows =
                            scan_range(self.table, k.clone(), prefix_end(k), None, ctx, wanted)?
                                .map(|r| r.map(|(_, row)| row))
                                .collect::<Result<Vec<_>>>()?;
                        found.push(rows);
                    }
                }
            }
        }
        let mut found = found.into_iter();
        for (l, key) in left.into_iter().zip(keys) {
            let Some(key) = key else {
                planned(l, out)?;
                continue;
            };
            let mut matched = false;
            if key.is_some() {
                for row in found.next().unwrap_or_default() {
                    crate::budget::charge_scan()?;
                    if let Some(r) = self.through(&l, row, ctx, outer)?
                        && self.matched(&l, r, spec, out)?
                    {
                        matched = true;
                        if spec.existence() {
                            break;
                        }
                    }
                }
            }
            Self::ended(l, matched, spec, out);
        }
        Ok(())
    }

    /// Whether right row `r` matches left row `l` by the join's condition
    /// — its joined row pushed onto `out` where the join gives it (not a
    /// semi or anti join's: those give `l` alone, or nothing).
    fn matched(&self, l: &[Value], r: Row, spec: &JoinSpec, out: &mut Vec<Row>) -> Result<bool> {
        let mut combined = Vec::with_capacity(l.len() + r.len());
        combined.extend_from_slice(l);
        combined.extend(r);
        if !spec.matches(&combined)? {
            return Ok(false);
        }
        if !spec.existence() {
            out.push(combined);
        }
        Ok(true)
    }
}

/// What one left row of an index nested loop gives: its joined rows (a
/// semi or anti join's: the row itself, or nothing), or an error.
fn lookup_one(
    l: Row,
    right: &Plan,
    spec: &JoinSpec,
    point: Option<&KeyLookup>,
) -> Vec<Result<Row>> {
    // A right side read by its whole primary key: its row, if one.
    let l = match point {
        None => l,
        Some(p) => {
            let mut out = Vec::new();
            match p.join(l, spec, &mut out) {
                Ok(None) => return out.into_iter().map(Ok).collect(),
                Ok(Some(l)) => l,
                Err(e) => return vec![Err(e)],
            }
        }
    };
    if spec.existence() {
        let e = env(&l, spec.ctx, spec.outer);
        let mut matched = false;
        match build(right, spec.ctx, Some(&e)) {
            Ok(rows) => {
                for r in rows {
                    let r = match r {
                        Ok(r) => r,
                        Err(e) => return vec![Err(e)],
                    };
                    let mut combined = l.clone();
                    combined.extend_from_slice(&r);
                    match spec.matches(&combined) {
                        Ok(true) => {
                            matched = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(e) => return vec![Err(e)],
                    }
                }
            }
            Err(e) => return vec![Err(e)],
        }
        return match (spec.kind, matched) {
            (JoinType::Semi, true) | (JoinType::Anti, false) => vec![Ok(l)],
            _ => Vec::new(),
        };
    }
    let matches = match collect(right, spec.ctx, Some(&env(&l, spec.ctx, spec.outer))) {
        Ok(rows) => rows,
        Err(e) => return vec![Err(e)],
    };
    let mut out = Vec::new();
    for r in &matches {
        let mut combined = l.clone();
        combined.extend_from_slice(r);
        match spec.matches(&combined) {
            Ok(true) if spec.existence() => {
                return match spec.kind {
                    JoinType::Semi => vec![Ok(l)],
                    _ => Vec::new(),
                };
            }
            Ok(true) => out.push(Ok(combined)),
            Ok(false) => {}
            Err(e) => return vec![Err(e)],
        }
    }
    if out.is_empty()
        && let Some(row) = spec.unmatched(l)
    {
        out.push(Ok(row));
    }
    out
}

/// The first block of left rows an index nested loop looks up on worker
/// threads; each next one twice the last, up to [`LOOKUP_BLOCK_MAX`] (so a
/// query that wants few rows looks few up ahead).
const LOOKUP_BLOCK: usize = 256;
const LOOKUP_BLOCK_MAX: usize = 16_384;

/// Whether an index nested loop's lookups — or a lateral item's runs —
/// can run on worker threads, and over what: more than one worker, no
/// enclosing row, no `EXPLAIN ANALYZE`, nothing that would differ by
/// thread in the right side or the condition (a scan — by a key range, or
/// an index method's search — under filters, projections, a sort and a
/// limit, of expressions [`crate::vector::parallel_safe_in`]), no rows a
/// statement has written and a thread of its own keeps (a column table's
/// insert buffer), and a transaction that shares its reads.  Each worker
/// runs the right side whole for its left rows (it is not cut into
/// morsels; the workers do not share it out again).
fn parallel_lookups<'a>(
    right: &Plan,
    spec: &JoinSpec<'a>,
) -> Option<(&'a dyn nucleus_kv::KvRead, usize)> {
    let workers = crate::budget::workers();
    if workers < 2
        || spec.outer.is_some()
        || spec.ctx.profile.is_some()
        || !lookups_parallel_safe(right, spec.on, spec.ctx)
    {
        return None;
    }
    Some((spec.ctx.txn.shared()?, workers))
}

/// Whether an index nested loop's right side `right` and condition `on`
/// can run on worker threads (see [`parallel_lookups`]; a pipeline's
/// lookup step too, `crate::vector`): a scan under filters, projections,
/// a sort and a limit, of expressions [`crate::vector::parallel_safe_in`],
/// and no rows a statement has written that a thread of its own keeps.
pub(crate) fn lookups_parallel_safe(right: &Plan, on: Option<&Expr>, ctx: &Ctx) -> bool {
    if crate::storage::gathered_any() {
        return false;
    }
    let safe = |e: &Expr| crate::vector::parallel_safe_in(e, ctx);
    fn runs(p: &Plan, safe: &dyn Fn(&Expr) -> bool) -> bool {
        let mut ok = true;
        p.for_each_expr(&mut |e| ok &= safe(e));
        ok && match p {
            Plan::Scan { .. } => true,
            // A lateral function of the left row (`JSON_TABLE`'s rows).
            Plan::Function { func, .. } => match func {
                crate::plan::TableFunc::Call(f) => f.parallel_safe(),
                crate::plan::TableFunc::Scalar => true,
                crate::plan::TableFunc::Together(f) => f.iter().all(|(f, _)| f.parallel_safe()),
            },
            Plan::Project { input, .. }
            | Plan::Filter { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. } => runs(input, safe),
            _ => false,
        }
    }
    runs(right, &safe) && on.is_none_or(safe)
}

/// What a left row `l` of an index nested loop (`JoinAlgo::Lookup`) gives
/// — [`lookup_one`]'s rows, then its error — for a pipeline's lookup step
/// (`crate::vector`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_up<'a>(
    l: Row,
    right: &Plan,
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    widths: (usize, usize),
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    point: Option<&KeyLookup>,
) -> Vec<Result<Row>> {
    let spec = JoinSpec {
        kind,
        on,
        algo,
        left_width: widths.0,
        right_width: widths.1,
        ctx,
        outer,
    };
    lookup_one(l, right, &spec, point)
}

/// [`look_up`]'s rows pushed onto `out`, then its error.
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_up_into<'a>(
    l: Row,
    right: &Plan,
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    widths: (usize, usize),
    ctx: &'a Ctx<'a>,
    point: Option<&KeyLookup>,
    out: &mut Vec<Row>,
) -> Result<()> {
    let spec = JoinSpec {
        kind,
        on,
        algo,
        left_width: widths.0,
        right_width: widths.1,
        ctx,
        outer: None,
    };
    let l = match point {
        Some(p) => match p.join(l, &spec, out)? {
            None => return Ok(()),
            Some(l) => l,
        },
        None => l,
    };
    for r in lookup_one(l, right, &spec, None) {
        out.push(r?);
    }
    Ok(())
}

/// [`look_up_into`] for many left rows whose right row is read by its
/// whole primary key: every row's read at once ([`KeyLookup::join_many`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_up_many<'a>(
    left: Vec<Row>,
    right: &Plan,
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    widths: (usize, usize),
    ctx: &'a Ctx<'a>,
    point: &KeyLookup,
    out: &mut Vec<Row>,
) -> Result<()> {
    let spec = JoinSpec {
        kind,
        on,
        algo,
        left_width: widths.0,
        right_width: widths.1,
        ctx,
        outer: None,
    };
    point.join_many(left, &spec, out, &mut |l, out| {
        for r in lookup_one(l, right, &spec, None) {
            out.push(r?);
        }
        Ok(())
    })
}

/// Rows made on worker threads, a row of the input at a time: the input
/// read a block at a time, the block cut into pieces, each piece's rows
/// given to `each` on a worker (with a context of its own), the results in
/// the input's order — a single pass's rows, and its error where it would
/// stop (the rows before it, then the error; one a consumer stops short of
/// is never seen).  An index nested loop's lookups ([`lookup_join`]), and
/// the filters and projections whose subqueries run for each row
/// ([`rows_on_workers`]).
struct OnWorkers<'a> {
    input: Rows<'a>,
    ctx: &'a Ctx<'a>,
    shared: &'a dyn nucleus_kv::KvRead,
    workers: usize,
    /// What a row of the input gives: rows, or an error.
    each: Box<dyn Fn(&Ctx, Row) -> Vec<Result<Row>> + Sync + 'a>,
    block: usize,
    out: std::collections::VecDeque<Result<Row>>,
    done: bool,
    /// What a row's work costs, as measured (ns; [`RowCost`]).
    cost: RowCost,
}

impl<'a> OnWorkers<'a> {
    fn new(
        input: Rows<'a>,
        ctx: &'a Ctx<'a>,
        shared: &'a dyn nucleus_kv::KvRead,
        workers: usize,
        each: Box<dyn Fn(&Ctx, Row) -> Vec<Result<Row>> + Sync + 'a>,
        cost: RowCost,
    ) -> Self {
        OnWorkers {
            input,
            ctx,
            shared,
            workers,
            each,
            block: LOOKUP_BLOCK,
            out: std::collections::VecDeque::new(),
            done: false,
            cost,
        }
    }

    /// The next block's rows into `out`.
    fn fill(&mut self) {
        let mut rows = Vec::with_capacity(self.block);
        let mut failed = None;
        while rows.len() < self.block {
            match self.input.next() {
                None => {
                    self.done = true;
                    break;
                }
                Some(Ok(r)) => rows.push(r),
                Some(Err(e)) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        self.block = (self.block * 2).min(LOOKUP_BLOCK_MAX);
        // While a row's cost is not known, the block's first rows run
        // here, timed, until they took a thread's start (one costly row, a
        // few cheap ones): the threads for the rest are sized by them
        // (gh #31).
        if self.cost.unknown() && rows.len() > 1 && self.workers > 1 {
            let mut prefix = Prefix::default();
            let mut rest = rows.into_iter();
            for r in rest.by_ref() {
                let started = std::time::Instant::now();
                let got = (self.each)(self.ctx, r);
                let enough = prefix.ran(started.elapsed());
                for row in got {
                    let failed = row.is_err();
                    self.out.push_back(row);
                    if failed {
                        self.done = true;
                        return;
                    }
                }
                if enough {
                    break;
                }
            }
            prefix.into(&self.cost);
            rows = rest.collect();
        }
        let threads = self.cost.threads(rows.len(), self.workers);
        let started = std::time::Instant::now();
        let n = rows.len();
        if threads < 2 {
            // Too few rows to pay for a thread's start: here.
            for r in rows {
                for row in (self.each)(self.ctx, r) {
                    let failed = row.is_err();
                    self.out.push_back(row);
                    if failed {
                        self.done = true;
                        return;
                    }
                }
            }
            self.cost.measured(started.elapsed(), n);
        } else {
            crate::vector::note_parallel_run();
            let pieces = (threads * 4).min(rows.len());
            let per = rows.len().div_ceil(pieces);
            let chunks: Vec<&[Row]> = rows.chunks(per).collect();
            let each = &self.each;
            // The pieces' own time, without the threads' start: what the
            // rows cost on the workers.
            let work = std::sync::atomic::AtomicU64::new(0);
            let results = crate::vector::on_workers(
                self.ctx,
                self.shared,
                threads,
                chunks.len(),
                false,
                &|wctx, m| {
                    let started = std::time::Instant::now();
                    let mut out = Vec::new();
                    for r in chunks[m] {
                        let got = each(wctx, r.clone());
                        let failed = got.iter().any(Result::is_err);
                        out.extend(got);
                        if failed {
                            break;
                        }
                    }
                    work.fetch_add(
                        started.elapsed().as_nanos() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    Ok(out)
                },
            );
            self.cost
                .measured(std::time::Duration::from_nanos(work.into_inner()), n);
            for r in results {
                let got = match r {
                    Some(Ok(got)) => got,
                    Some(Err(e)) => vec![Err(e)],
                    None => vec![Err(Error::internal("a piece of rows not run"))],
                };
                for row in got {
                    let failed = row.is_err();
                    self.out.push_back(row);
                    if failed {
                        self.done = true;
                        return;
                    }
                }
            }
        }
        if let Some(e) = failed {
            self.out.push_back(Err(e));
            self.done = true;
        }
    }
}

/// The threads worth starting for `rows` rows of per-row work (an index
/// lookup's, a correlated subquery's) — at most `workers`: `k` threads
/// cost about `k · START + rows · ROW / k`, least at `k = √(rows · ROW /
/// START)`.  Measured 2026-11-22 (Apple M-series, macOS): a scoped
/// thread's start and join 10–17 µs, an index lookup 2–2.6 µs, so `k ≈
/// √(rows / 5)`: a block of under 20 rows runs on the calling thread (a
/// recursive query's small rounds, each a block of its own, started
/// threads for one row each).  The pipelines' lookup step too
/// (`crate::vector`).
pub(crate) fn threads_for(rows: usize, workers: usize) -> usize {
    const ROWS_PER_START: usize = 5;
    (rows / ROWS_PER_START).isqrt().min(workers)
}

/// A thread's start and join, ns: measured at 10–17 µs on an idle
/// machine ([`threads_for`]), taken at 20 — on a busy one a start is
/// slower as the rows timed are, and a block of a few cheap rows should
/// not start threads on a load's noise.
const THREAD_START_NS: f64 = 20_000.0;

/// A row that took this long alone is taken as what a row costs
/// ([`Prefix`]); one cheaper is timed with two more.
const TRUSTED_ROW_NS: u64 = 250_000;

/// The timing of a block's first rows on the calling thread while a row's
/// cost is not known (gh #31): one row if it took [`TRUSTED_ROW_NS`] (a
/// costly row's parallel run waits no longer), else at least three and a
/// thread's start in all, their median the cost — one row the system
/// paused counts as no more than one.
#[derive(Default)]
pub(crate) struct Prefix {
    took: Vec<u64>,
    total: u64,
}

impl Prefix {
    /// A row took `took`: whether the rows timed are enough.
    pub(crate) fn ran(&mut self, took: std::time::Duration) -> bool {
        let ns = took.as_nanos() as u64;
        self.took.push(ns);
        self.total += ns;
        (self.took.len() == 1 && ns >= TRUSTED_ROW_NS)
            || (self.took.len() >= 3 && self.total as f64 >= THREAD_START_NS)
    }

    /// Their median into `cost`.
    pub(crate) fn into(mut self, cost: &RowCost) {
        if self.took.is_empty() {
            return;
        }
        self.took.sort_unstable();
        // Of two, the lesser.
        let median = self.took[(self.took.len() - 1) / 2];
        cost.noted(median as f64);
    }
}

/// What a row of per-row work costs, measured as it runs (gh #31): the
/// threads for a block sized by it — `√(rows · cost / start)` — not by an
/// index lookup's cost assumed ([`threads_for`]): a lateral search of
/// 850 µs a row, or a `JSON_TABLE` over a 2 MB document, gets every
/// worker for a few rows, a cheap lookup's small block none.  Lock-free,
/// for a step shared by a pipeline's workers; kept with a session's kept
/// plan ([`RowCosts`], by the node's address), so its next run starts
/// with every worker a costly row wants instead of timing a row alone.
#[derive(Default)]
pub(crate) struct RowCost(std::sync::Arc<std::sync::atomic::AtomicU64>);

/// The row costs measured in runs of a kept plan, by a node's address.
pub(crate) type RowCosts =
    std::sync::Mutex<HashMap<usize, std::sync::Arc<std::sync::atomic::AtomicU64>>>;

impl RowCost {
    /// The cost of the work at `at` (a plan node's address): the kept
    /// plan's, else this run's own.
    pub(crate) fn of(ctx: &Ctx, at: usize) -> RowCost {
        match ctx.row_costs {
            Some(kept) => RowCost(
                kept.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(at)
                    .or_default()
                    .clone(),
            ),
            None => RowCost::default(),
        }
    }

    /// Whether no row was measured yet.
    pub(crate) fn unknown(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) == 0
    }

    /// `rows` rows took `took` of work (on one thread, or the workers'
    /// own time without their start): `took / rows` each, averaged with
    /// what was known.
    pub(crate) fn measured(&self, took: std::time::Duration, rows: usize) {
        if rows == 0 {
            return;
        }
        self.noted(took.as_nanos() as f64 / rows as f64);
    }

    /// A row cost `each` ns: averaged with what was known.
    pub(crate) fn noted(&self, each: f64) {
        let each = each.max(1.0);
        let was = f64::from_bits(self.0.load(std::sync::atomic::Ordering::Relaxed));
        let now = if was > 0.0 { (was + each) / 2.0 } else { each };
        self.0
            .store(now.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    /// The threads worth starting for `rows` rows, at most `workers`:
    /// [`threads_for`]'s while nothing is measured.
    pub(crate) fn threads(&self, rows: usize, workers: usize) -> usize {
        let cost = f64::from_bits(self.0.load(std::sync::atomic::Ordering::Relaxed));
        if cost <= 0.0 {
            return threads_for(rows, workers);
        }
        ((rows as f64 * cost / THREAD_START_NS).sqrt() as usize)
            .min(workers)
            .min(rows)
    }
}

impl Iterator for OnWorkers<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Some(r) = self.out.pop_front() {
                return Some(r);
            }
            if self.done {
                return None;
            }
            self.fill();
        }
    }
}

/// Whether a filter's or projection's expressions `exprs` go to worker
/// threads ([`OnWorkers`]), and over what: a subquery among them that runs
/// for each row (correlated — the work that pays for the threads), nothing
/// that would differ by thread ([`crate::vector::parallel_safe_in`]), more
/// than one worker, no enclosing row, no `EXPLAIN ANALYZE`, and a
/// transaction that shares its reads.
fn rows_on_workers<'a>(
    exprs: &[&Expr],
    ctx: &'a Ctx<'a>,
    outer: Option<&Env>,
) -> Option<(&'a dyn nucleus_kv::KvRead, usize)> {
    let workers = crate::budget::workers();
    if workers < 2 || outer.is_some() || ctx.profile.is_some() {
        return None;
    }
    let mut correlated = false;
    for e in exprs {
        e.walk(&mut |x| correlated |= matches!(x, Expr::Subquery(s) if s.correlated));
    }
    if !correlated
        || !exprs
            .iter()
            .all(|e| crate::vector::parallel_safe_in(e, ctx))
    {
        return None;
    }
    Some((ctx.txn.shared()?, workers))
}

fn join_with<'a>(
    left: Rows<'a>,
    right: crate::spill::Stored,
    spec: JoinSpec<'a>,
    level: u32,
) -> Result<Rows<'a>> {
    match right {
        crate::spill::Stored::Memory(rows) => memory_join(left, rows, spec),
        crate::spill::Stored::Run(run) => match spec.keys() {
            Some(keys) if level < crate::spill::MAX_LEVEL => {
                grace_join(left, run, keys, spec, level)
            }
            // (`on` holds the whole condition: keys or not, it decides.)
            _ => block_join(left, run, spec),
        },
    }
}

/// The right rows of a hash join by key (rows with a NULL key left out:
/// NULL never equals anything).
fn hash_table(
    rows: &[Row],
    keys: &[Expr],
    ctx: &Ctx,
    outer: Option<&Env>,
) -> Result<crate::fasthash::FastMap<Vec<Value>, Vec<usize>>> {
    let mut table: crate::fasthash::FastMap<Vec<Value>, Vec<usize>> = Default::default();
    for (i, r) in rows.iter().enumerate() {
        if let Some(key) = probe_key(r, keys, ctx, outer)? {
            table.entry(key).or_default().push(i);
        }
    }
    Ok(table)
}

/// A row's hash join key; `None` if it has a NULL.
fn probe_key(
    row: &[Value],
    keys: &[Expr],
    ctx: &Ctx,
    outer: Option<&Env>,
) -> Result<Option<Vec<Value>>> {
    let e = env(row, ctx, outer);
    let key = keys
        .iter()
        .map(|k| k.eval(&e))
        .collect::<Result<Vec<_>>>()?;
    Ok((!key.iter().any(Value::is_null)).then_some(key))
}

/// The right side in memory: each left row probes it (by key, or every
/// row); a full join then gives the right rows nothing matched.
fn memory_join<'a>(left: Rows<'a>, right: Vec<Row>, spec: JoinSpec<'a>) -> Result<Rows<'a>> {
    let table = match spec.keys() {
        Some((_, right_keys)) => Some(hash_table(&right, right_keys, spec.ctx, spec.outer)?),
        None => None,
    };
    let right = Rc::new(right);
    let full = spec.kind == JoinType::Full;
    let matched = Rc::new(std::cell::RefCell::new(vec![
        false;
        if full {
            right.len()
        } else {
            0
        }
    ]));
    let (r, m) = (Rc::clone(&right), Rc::clone(&matched));
    let probe = left.flat_map(move |l| -> Vec<Result<Row>> {
        let l = match l {
            Ok(l) => l,
            Err(e) => return vec![Err(e)],
        };
        let by_key: Vec<usize>;
        let candidates: Box<dyn Iterator<Item = usize>> = match (&table, spec.keys()) {
            (Some(t), Some((left_keys, _))) => {
                match probe_key(&l, left_keys, spec.ctx, spec.outer) {
                    Ok(Some(k)) => {
                        by_key = t.get(&k).cloned().unwrap_or_default();
                        Box::new(by_key.into_iter())
                    }
                    Ok(None) => Box::new(std::iter::empty()),
                    Err(e) => return vec![Err(e)],
                }
            }
            _ => Box::new(0..r.len()),
        };
        // The pairs this left row tries: work no row read pays for (a
        // nested loop's are its sides' product), counted per left row.
        if let Err(e) = crate::budget::charge_work(candidates.size_hint().0 as u64) {
            return vec![Err(e)];
        }
        let mut out = Vec::new();
        for i in candidates {
            let mut combined = l.clone();
            combined.extend_from_slice(&r[i]);
            match spec.matches(&combined) {
                Ok(true) if spec.existence() => {
                    return match spec.kind {
                        JoinType::Semi => vec![Ok(l)],
                        _ => Vec::new(),
                    };
                }
                Ok(true) => {
                    if full {
                        m.borrow_mut()[i] = true;
                    }
                    out.push(Ok(combined));
                }
                Ok(false) => {}
                Err(e) => return vec![Err(e)],
            }
        }
        if out.is_empty()
            && let Some(row) = spec.unmatched(l)
        {
            out.push(Ok(row));
        }
        out
    });
    if !full {
        return Ok(Box::new(probe));
    }
    // After every left row: the right rows nothing matched.
    let mut tail = None;
    let unmatched = std::iter::from_fn(move || {
        let it = tail.get_or_insert_with(|| {
            let m = matched.borrow();
            (0..right.len())
                .filter(|&i| !m[i])
                .map(|i| Ok(spec.right_padded(&right[i])))
                .collect::<Vec<_>>()
                .into_iter()
        });
        it.next()
    });
    Ok(Box::new(probe.chain(unmatched)))
}

/// A grace hash join: both sides partitioned by key (rows with a NULL key
/// match nothing: a left one comes out padded for LEFT and FULL, a right
/// one for FULL), then each pair of partitions joined, in memory if its
/// right side fits.
fn grace_join<'a>(
    left: Rows<'a>,
    right: std::sync::Arc<crate::spill::Sealed>,
    (left_keys, right_keys): (&'a [Expr], &'a [Expr]),
    spec: JoinSpec<'a>,
    level: u32,
) -> Result<Rows<'a>> {
    let (ctx, outer) = (spec.ctx, spec.outer);
    let mut right_parts = crate::spill::Partitions::new(level);
    let mut right_nulls = crate::spill::Stash::new();
    for r in right.iter() {
        let r = r?;
        match probe_key(&r, right_keys, ctx, outer)? {
            Some(k) => right_parts.push(&k, &r)?,
            None if spec.kind == JoinType::Full => right_nulls.push(spec.right_padded(&r))?,
            None => {}
        }
    }
    let mut left_parts = crate::spill::Partitions::new(level);
    let mut left_nulls = crate::spill::Stash::new();
    for l in left {
        let l = l?;
        match probe_key(&l, left_keys, ctx, outer)? {
            Some(k) => left_parts.push(&k, &l)?,
            None => {
                if let Some(row) = spec.unmatched(l) {
                    left_nulls.push(row)?;
                }
            }
        }
    }
    let pairs: Vec<_> = left_parts
        .seal_all()?
        .into_iter()
        .zip(right_parts.seal_all()?)
        .collect();
    let joined = pairs.into_iter().flat_map(move |(l, r)| -> Rows<'a> {
        let left: Rows<'a> = match l {
            Some(run) => Box::new(run.iter()),
            None => Box::new(std::iter::empty()),
        };
        let result = (|| {
            let right = match r {
                Some(run) => stash(Box::new(run.iter()))?,
                None => crate::spill::Stored::Memory(Vec::new()),
            };
            join_with(left, right, spec, level + 1)
        })();
        match result {
            Ok(rows) => rows,
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    });
    Ok(Box::new(
        joined.chain(left_nulls.seal()?).chain(right_nulls.seal()?),
    ))
}

/// A block nested loop: left rows a work_mem's worth at a time, each block
/// read against every right row; matched right rows remembered for a full
/// join, whose unmatched right rows come after.  Its rows are given as
/// they are found, never gathered: a partition a grace hash join cannot
/// split (one key's rows past work_mem) joins its left and right rows
/// pairwise, as many rows as their product — gathered, a fuzzer's join
/// of 30,000 rows on a dozen keys wrote 2.4 GB of scratch space for a
/// `count(*)`.
fn block_join<'a>(
    left: Rows<'a>,
    right: std::sync::Arc<crate::spill::Sealed>,
    spec: JoinSpec<'a>,
) -> Result<Rows<'a>> {
    let full = spec.kind == JoinType::Full;
    let words = if full {
        (right.rows() as usize).div_ceil(64)
    } else {
        0
    };
    Ok(Box::new(BlockJoin {
        left,
        right,
        spec,
        limit: crate::budget::work_mem(),
        matched: vec![0; words],
        block: Vec::new(),
        hit: Vec::new(),
        scan: None,
        row: None,
        i: 0,
        j: 0,
        tail: None,
        rest: None,
        done: false,
    }))
}

/// [`block_join`]'s rows, a step at a time.
struct BlockJoin<'a> {
    left: Rows<'a>,
    right: std::sync::Arc<crate::spill::Sealed>,
    spec: JoinSpec<'a>,
    limit: usize,
    /// A full join's right rows matched, a bit each.
    matched: Vec<u64>,
    /// The left rows of the block being read, and which matched.
    block: Vec<Row>,
    hit: Vec<bool>,
    /// The right rows read against the block: the right row at `i`, the
    /// block's next row to try against it at `j`.
    scan: Option<crate::spill::RunIter>,
    row: Option<Row>,
    i: usize,
    j: usize,
    /// The block's rows after its scan: semi's matched, the unmatched.
    tail: Option<std::iter::Zip<std::vec::IntoIter<Row>, std::vec::IntoIter<bool>>>,
    /// A full join's right rows after the last block: the unmatched.
    rest: Option<std::iter::Enumerate<crate::spill::RunIter>>,
    done: bool,
}

impl BlockJoin<'_> {
    fn step(&mut self) -> Result<Option<Row>> {
        let spec = self.spec;
        loop {
            if let Some(tail) = &mut self.tail {
                for (l, h) in tail.by_ref() {
                    if h && spec.kind == JoinType::Semi {
                        return Ok(Some(l));
                    } else if !h && let Some(row) = spec.unmatched(l) {
                        return Ok(Some(row));
                    }
                }
                self.tail = None;
                continue;
            }
            if let Some(rest) = &mut self.rest {
                for (i, r) in rest.by_ref() {
                    let r = r?;
                    if self.matched[i / 64] & (1 << (i % 64)) == 0 {
                        return Ok(Some(spec.right_padded(&r)));
                    }
                }
                return Ok(None);
            }
            if let Some(scan) = &mut self.scan {
                if self.row.is_none() {
                    match scan.next() {
                        Some(r) => {
                            self.row = Some(r?);
                            self.j = 0;
                        }
                        None => {
                            self.scan = None;
                            let block = std::mem::take(&mut self.block);
                            let hit = std::mem::take(&mut self.hit);
                            self.tail = Some(block.into_iter().zip(hit));
                            continue;
                        }
                    }
                }
                let r = self.row.as_ref().expect("a right row");
                if self.j == 0 {
                    // The pairs this right row tries against the block.
                    crate::budget::charge_work(self.block.len() as u64)?;
                }
                while self.j < self.block.len() {
                    let j = self.j;
                    self.j += 1;
                    if self.hit[j] && spec.existence() {
                        continue;
                    }
                    let mut combined = self.block[j].clone();
                    combined.extend_from_slice(r);
                    if spec.matches(&combined)? {
                        self.hit[j] = true;
                        if spec.kind == JoinType::Full {
                            self.matched[self.i / 64] |= 1 << (self.i % 64);
                        }
                        if !spec.existence() {
                            return Ok(Some(combined));
                        }
                    }
                }
                self.row = None;
                self.i += 1;
                continue;
            }
            // The next block of left rows.
            let mut bytes = 0;
            for l in self.left.by_ref() {
                let l = l?;
                bytes += crate::spill::row_bytes(&l);
                self.block.push(l);
                if bytes > self.limit {
                    break;
                }
            }
            if self.block.is_empty() {
                if spec.kind != JoinType::Full {
                    return Ok(None);
                }
                self.rest = Some(self.right.iter().enumerate());
                continue;
            }
            self.hit = vec![false; self.block.len()];
            self.scan = Some(self.right.iter());
            self.i = 0;
        }
    }
}

impl Iterator for BlockJoin<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// One aggregate's state in one group.
struct AggState {
    acc: Box<dyn Accumulator>,
    /// `DISTINCT`: the arguments seen.
    seen: Option<HashSet<Vec<Value>, crate::fasthash::FastBuild>>,
    /// `ORDER BY` in the call: (sort keys, arguments) until the end.
    buffer: Option<Vec<(Vec<Value>, Vec<Value>)>>,
}

/// Adds one row's arguments to an aggregate.
fn feed(agg: &Agg, st: &mut AggState, args: Vec<Value>) -> Result<()> {
    if !agg.func.keeps_nulls() && args.first().is_some_and(Value::is_null) {
        return Ok(());
    }
    if let Some(seen) = &mut st.seen
        && !seen.insert(args.clone())
    {
        return Ok(());
    }
    st.acc.add(&args)
}

/// Adds a row's arguments to an aggregate (or to its `ORDER BY` buffer),
/// counting the memory a buffer or a `DISTINCT` set grows by.
fn feed_row(agg: &Agg, st: &mut AggState, e: &Env, bytes: &mut usize) -> Result<()> {
    // One argument or none, added as it is (no vector a row: a sixth of
    // `max` over ten million rows' window results).
    if st.buffer.is_none() && st.seen.is_none() && agg.args.len() <= 1 {
        let Some(a) = agg.args.first() else {
            return st.acc.add(&[]);
        };
        let v = a.eval(e)?;
        if !agg.func.keeps_nulls() && v.is_null() {
            return Ok(());
        }
        return st.acc.add(std::slice::from_ref(&v));
    }
    let args = agg
        .args
        .iter()
        .map(|a| a.eval(e))
        .collect::<Result<Vec<_>>>()?;
    if let Some(buffer) = &mut st.buffer {
        let keys = agg
            .order
            .iter()
            .map(|k| k.expr.eval(e))
            .collect::<Result<Vec<_>>>()?;
        *bytes += crate::spill::row_bytes(&keys) + crate::spill::row_bytes(&args);
        buffer.push((keys, args));
        return Ok(());
    }
    if st.seen.is_some() {
        *bytes += crate::spill::row_bytes(&args);
    }
    feed(agg, st, args)
}

/// Groups and their aggregates.  The groups are kept in memory up to
/// work_mem; past it, rows of groups already there still go to them, and
/// rows of new groups to partitions (by group key), each aggregated in
/// turn after the input — so no accumulator ever leaves memory.
pub(crate) fn aggregate<'a>(
    rows: Rows<'a>,
    group: &'a [Expr],
    aggs: &'a [Agg],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    level: u32,
) -> Result<Rows<'a>> {
    let limit = crate::budget::work_mem();
    let mut bytes = 0;
    let mut parts: Option<crate::spill::Partitions> = None;
    let fresh = || -> Vec<AggState> {
        aggs.iter()
            .map(|a| AggState {
                acc: a.func.start(),
                seen: a.distinct.then(HashSet::default),
                buffer: (!a.order.is_empty()).then(Vec::new),
            })
            .collect()
    };
    let mut index: crate::fasthash::FastMap<Vec<Value>, usize> = Default::default();
    let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();
    for r in rows {
        let row = r?;
        let e = Env {
            row: &row,
            outer,
            ctx,
        };
        // A grand total is one group: no key to hash.
        if group.is_empty() && !groups.is_empty() {
            for (agg, st) in aggs.iter().zip(groups[0].1.iter_mut()) {
                feed_row(agg, st, &e, &mut bytes)?;
            }
            continue;
        }
        let key = group
            .iter()
            .map(|g| g.eval(&e))
            .collect::<Result<Vec<_>>>()?;
        let gi = match index.get(&key) {
            Some(&i) => i,
            None => {
                let size = crate::spill::row_bytes(&key) + 96 * aggs.len();
                // (A grand total is one group: it never partitions.)
                if parts.is_some()
                    || (bytes + size > limit
                        && level < crate::spill::MAX_LEVEL
                        && !group.is_empty())
                {
                    parts
                        .get_or_insert_with(|| crate::spill::Partitions::new(level))
                        .push(&key, &row)?;
                    continue;
                }
                bytes += size;
                index.insert(key.clone(), groups.len());
                groups.push((key, fresh()));
                groups.len() - 1
            }
        };
        for (agg, st) in aggs.iter().zip(groups[gi].1.iter_mut()) {
            feed_row(agg, st, &e, &mut bytes)?;
        }
    }
    if groups.is_empty() && group.is_empty() && level == 0 {
        groups.push((Vec::new(), fresh())); // aggregates over no rows
    }
    let done: Vec<Row> = groups
        .into_iter()
        .map(|(mut key, states)| {
            for (agg, mut st) in aggs.iter().zip(states) {
                if let Some(mut buffer) = st.buffer.take() {
                    buffer.sort_by(|a, b| compare_keys(&agg.order, &a.0, &b.0));
                    for (_, args) in buffer {
                        feed(agg, &mut st, args)?;
                    }
                }
                key.push(st.acc.finish()?);
            }
            Ok(key)
        })
        .collect::<Result<_>>()?;
    let runs = match parts {
        Some(p) => p.seal()?,
        None => Vec::new(),
    };
    Ok(Box::new(done.into_iter().map(Ok).chain(
        runs.into_iter().flat_map(move |run| {
            match aggregate(Box::new(run.iter()), group, aggs, ctx, outer, level + 1) {
                Ok(rows) => rows,
                Err(e) => Box::new(std::iter::once(Err(e))),
            }
        }),
    )))
}

/// The order of two rows' sort key values.
pub(crate) fn compare_keys(keys: &[SortKey], a: &[Value], b: &[Value]) -> Ordering {
    for (i, k) in keys.iter().enumerate() {
        let (x, y) = (&a[i], &b[i]);
        let o = match (x.is_null(), y.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if k.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, true) => {
                if k.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            _ => {
                let o = x.sort_cmp(y);
                if k.desc { o.reverse() } else { o }
            }
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// The encoded primary key of a row (hidden row ids passed in `rowid`).
pub fn row_key_of(table: &Table, row: &[Value], rowid: Option<i64>) -> Vec<u8> {
    match rowid {
        Some(id) => row_key(table, &[Value::Int(id)]),
        None => row_key(table, &pk_of(table, row)),
    }
}

/// The index entry key for index values `vals` (the columns' values, or
/// their mappings in taught orderings) in `table.indexes[i]`.
pub fn index_key(table: &Table, i: usize, vals: Vec<Value>, pk_bytes: &[u8]) -> (Vec<u8>, bool) {
    let index = &table.indexes[i];
    let all_set = !vals.iter().any(Value::is_null);
    // One allocation: the prefix, the values (most a tag and eight bytes)
    // and the primary key.
    let mut k = Vec::with_capacity(9 + 9 * vals.len() + pk_bytes.len());
    table.push_index_prefix(&mut k, index.id);
    for v in &vals {
        crate::encoding::encode_key_value(&mut k, v);
    }
    // Unique entries are keyed by the index values alone, so two
    // transactions inserting the same value write the same key and the
    // second to commit conflicts; others carry the primary key too.
    if !(index.unique && all_set) {
        k.extend_from_slice(pk_bytes);
    }
    (k, index.unique && all_set)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The row keys a multi-valued scan has seen: each new once, as a
    /// set of the keys says — a key whose hash another holds too told
    /// apart from it.
    #[test]
    fn seen_keys_as_a_set() {
        use std::hash::BuildHasher;
        let mut seen = SeenKeys::default();
        let mut set = std::collections::HashSet::new();
        let mut x = 7u64;
        for _ in 0..20_000 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let n = (x >> 40) % 3000;
            let key: Vec<u8> = n.to_be_bytes()[..(1 + n % 8) as usize].to_vec();
            assert_eq!(seen.insert(&key), set.insert(key.clone()), "{key:?}");
        }
        // Two keys of one hash (made so): both seen, each once.
        let mut seen = SeenKeys::default();
        assert!(seen.insert(b"a"));
        let h = seen.build.hash_one(&b"b"[..]);
        seen.at.insert(h, 0);
        assert!(seen.insert(b"b"), "b is not a");
        assert!(!seen.insert(b"b"));
        assert!(!seen.insert(b"a"));
    }

    #[test]
    fn threads_started_by_the_rows_they_share() {
        // Under 20 rows: none started, the block runs where it is.
        assert_eq!(threads_for(1, 10), 0);
        assert_eq!(threads_for(19, 10), 1);
        assert_eq!(threads_for(20, 10), 2);
        assert_eq!(threads_for(320, 10), 8);
        assert_eq!(threads_for(16_384, 10), 10);
        assert_eq!(threads_for(16_384, 4), 4);
    }

    #[test]
    fn key_bounds_across_integer_widths() {
        // An integer of any width bounds a key of any width: the same bytes.
        for t in [DataType::SmallInt, DataType::Integer, DataType::BigInt] {
            assert_eq!(key_bound(Value::Int(5), t), Some(Value::Int(5)));
        }
        assert_eq!(
            key_bound(Value::Int(2), DataType::Float),
            Some(Value::Float(2.0))
        );
        assert_eq!(key_bound(Value::Text("5".into()), DataType::Integer), None);
    }
}
