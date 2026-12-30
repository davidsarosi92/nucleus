// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The optimizer: rewrites a bound plan into a cheaper one with the same
//! result.
//!
//! - **Predicate pushdown**: filter conjuncts move as close to the scans as
//!   their columns allow — through projections, into join sides (respecting
//!   outer-join semantics) and into join conditions.
//! - **Subqueries unnested** (`unnest`): `EXISTS`, `NOT EXISTS` and `IN`
//!   conjuncts become semi and anti joins where they can.
//! - **Join algorithm**: a join whose condition has `left = right`
//!   conjuncts becomes a hash join on them (the right input is the build
//!   side).
//! - **Access paths**: a scan whose filter pins a prefix of the primary key
//!   or of an index (`=` on leading columns, then a range on the next) can
//!   read only that key range.  The filter is kept, so the access path only
//!   has to include the matching rows.
//! - **Costs** (§M13): for tables with statistics (`ANALYZE`), the access
//!   path is the cheapest of a full scan and every usable index, and chains
//!   of inner joins are reordered by dynamic programming over their inputs
//!   (up to 8) over the subsets the conditions connect (a cross product
//!   only where they leave the chain in pieces), with the smaller input as
//!   the hash build side.  Without statistics, the rule-based choice and the written
//!   join order are kept.

use std::ops::Bound;

use nucleus_kv::KvTxn;

use crate::ast::BinaryOp;
use crate::binder::{conjunction, conjuncts};
use crate::catalog::Table;
use crate::expr::Expr;
use crate::plan::{Access, JoinAlgo, JoinType, Plan};
use crate::stats::Stats;

/// Optimizes a plan; statistics are read through `txn`.
pub fn optimize(plan: Plan, txn: &dyn KvTxn) -> Plan {
    let stats = Stats::new(txn);
    let plan = push(crate::unnest::unnest(plan), &stats);
    let plan = sink(reorder(plan, &stats), &stats);
    let plan = lookups(crate::eager::eager(plan, &stats), &stats);
    let plan = crate::narrow::narrow(sorted(crate::distinct::two_level(plan)));
    let plan = crate::hybrid::fused(plan);
    beside(foreign_limits(foreign_aggregates(foreign_joins(
        postponed(ranked(
            method_filters(adaptive(same_rows(plan), &stats)),
            &stats,
        )),
    ))))
}

/// The reads of other databases ([`Plan::Beside`]) optimized as those
/// databases would: by their indexes and statistics.
fn beside(plan: Plan) -> Plan {
    match map_children(plan, &beside) {
        Plan::Beside {
            there,
            plan,
            estimate,
            ready: false,
        } => {
            let plan = there
                .read(|txn| Ok(optimize((*plan).clone(), txn)))
                .map_or(plan, Box::new);
            Plan::Beside {
                there,
                plan,
                estimate,
                ready: true,
            }
        }
        p => p,
    }
}

/// Whether `e` means in another database what it means here: made of its
/// row's columns, constants, parameters and what no catalog defines.
fn portable(e: &Expr) -> bool {
    let mut ok = !e.has_subquery();
    e.walk(&mut |x| match x {
        Expr::Outer { .. } => ok = false,
        Expr::Call(f, _) => {
            ok &= f.routine().is_none() && f.volatility() == crate::ext::Volatility::Immutable;
        }
        Expr::Cast(_, t) => ok &= !t.in_catalog(),
        Expr::Literal(v) => ok &= v.data_type().is_none_or(|t| !t.in_catalog()),
        _ => {}
    });
    ok
}

/// A join of two foreign tables of one server (inner or left, on
/// equalities of their columns, each side's conditions all sent, a
/// projection of columns between allowed) sent to it when its connector
/// takes it (PLAN.md §M24.5 Y4): one scan of the joined rows, a
/// projection above in the join's own column order.  An inner join's
/// other conditions are checked above it; a left join's must all be
/// sent.
fn foreign_joins(plan: Plan) -> Plan {
    let plan = map_children(plan, &foreign_joins);
    // A projection over the joined scan's: one (a limit's order then
    // reaches the scan, `foreign_top_n` looking through one).
    if let Plan::Project { input, exprs } = plan {
        return match *input {
            Plan::Project {
                input: scan,
                exprs: under,
            } if matches!(&*scan, Plan::Foreign { source, .. } if source.join.is_some()) => {
                Plan::Project {
                    input: scan,
                    exprs: exprs
                        .iter()
                        .map(|e| e.map_columns(&|i| under[i].clone()))
                        .collect(),
                }
            }
            input => Plan::Project {
                input: Box::new(input),
                exprs,
            },
        };
    }
    let Plan::Join {
        left,
        right,
        kind,
        on,
        algo,
    } = plan
    else {
        return plan;
    };
    match joined_scan(&left, &right, kind, on.as_ref()) {
        Some(p) => p,
        None => Plan::Join {
            left,
            right,
            kind,
            on,
            algo,
        },
    }
}

/// A foreign scan as a join's side: the columns it gives the join (by
/// position among the table's), the scan's source and conditions sent.
type ForeignSide<'a> = (
    Vec<usize>,
    &'a crate::foreign::Source,
    &'a [crate::foreign::Conjunct],
    Option<f64>,
);

fn foreign_side(p: &Plan) -> Option<ForeignSide<'_>> {
    let (exprs, scan) = match p {
        Plan::Project { input, exprs } => (Some(exprs), &**input),
        p => (None, p),
    };
    let Plan::Foreign {
        source,
        pushed,
        filter: None,
        limit: None,
        order,
        estimate,
    } = scan
    else {
        return None;
    };
    if !order.is_empty() || source.aggregate.is_some() || source.join.is_some() {
        return None;
    }
    let cols = match exprs {
        Some(es) => es
            .iter()
            .map(|e| match e {
                Expr::Column(c) if *c < source.columns.len() => Some(*c),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        None => (0..source.columns.len()).collect(),
    };
    Some((cols, source, pushed, *estimate))
}

fn joined_scan(left: &Plan, right: &Plan, kind: JoinType, on: Option<&Expr>) -> Option<Plan> {
    use crate::foreign::{Join, JoinKind};
    let kind = match kind {
        JoinType::Inner => JoinKind::Inner,
        JoinType::Left => JoinKind::Left,
        _ => return None,
    };
    let (lcols, ls, lpushed, lest) = foreign_side(left)?;
    let (rcols, rs, rpushed, rest) = foreign_side(right)?;
    if ls.wrapper != rs.wrapper || ls.server.is_none() || ls.server != rs.server {
        return None;
    }
    let lw = lcols.len();
    let width = ls.columns.len();
    // A join output column's position among the joined columns.
    let at = |i: usize| -> Option<usize> {
        if i < lw {
            lcols.get(i).copied()
        } else {
            rcols.get(i - lw).map(|c| c + width)
        }
    };
    let mut keys = Vec::new();
    let mut rest_on = Vec::new();
    let mut preds = Vec::new();
    if let Some(on) = on {
        conjuncts(on.clone(), &mut preds);
    }
    for p in preds {
        if let Expr::Binary(BinaryOp::Eq, a, b) = &p
            && let (Expr::Column(a), Expr::Column(b)) = (&**a, &**b)
        {
            let (a, b) = if a < b { (*a, *b) } else { (*b, *a) };
            if a < lw && b >= lw {
                keys.push((at(a)?, at(b)?));
                continue;
            }
        }
        rest_on.push(p);
    }
    if keys.is_empty() || (kind == JoinKind::Left && !rest_on.is_empty()) {
        return None;
    }
    let mut columns = ls.columns.clone();
    columns.extend(rs.columns.iter().cloned());
    if keys.iter().any(|&(l, r)| columns[l].ty != columns[r].ty) {
        return None;
    }
    let join = Join {
        kind,
        right: crate::foreign::Options(rs.options.clone()),
        right_name: rs.name.clone(),
        left_width: width,
        keys,
        right_conjuncts: rpushed.iter().map(|c| c.moved(width)).collect(),
    };
    if !ls.joins(&columns, &join) {
        return None;
    }
    let mut source = ls.clone();
    source.columns = columns;
    source.join = Some(join);
    let estimate = match (lest, rest) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    };
    let scan = Plan::Foreign {
        source: Box::new(source),
        pushed: lpushed.to_vec(),
        filter: None,
        limit: None,
        order: Vec::new(),
        estimate,
    };
    let exprs = (0..lw + rcols.len())
        .map(|i| at(i).map(Expr::Column))
        .collect::<Option<Vec<_>>>()?;
    Some(filtered(
        Plan::Project {
            input: Box::new(scan),
            exprs,
        },
        rest_on,
    ))
}

/// `GROUP BY` and aggregates right above a foreign table (a projection
/// of its columns between) sent to its connector when it takes them
/// (PLAN.md §M24.5 Y4): `count`, `sum`, `min`, `max` of columns, grouped
/// by columns, every condition sent before (none checked here) — the
/// scan then returns the groups.
fn foreign_aggregates(plan: Plan) -> Plan {
    let plan = map_children(plan, &foreign_aggregates);
    let Plan::Aggregate { input, group, aggs } = plan else {
        return plan;
    };
    match aggregated(&input, &group, &aggs) {
        Some(p) => p,
        None => Plan::Aggregate { input, group, aggs },
    }
}

/// The foreign scan computing `group` and `aggs` over `input`, if its
/// connector takes them.
fn aggregated(input: &Plan, group: &[Expr], aggs: &[crate::plan::Agg]) -> Option<Plan> {
    use crate::foreign::{AggCall, AggFunc, Aggregation, SourceColumn};
    let (exprs, scan) = match input {
        Plan::Project { input, exprs } => (Some(exprs), &**input),
        p => (None, p),
    };
    let Plan::Foreign {
        source,
        pushed,
        filter: None,
        limit: None,
        order,
        estimate,
    } = scan
    else {
        return None;
    };
    if !order.is_empty() || source.aggregate.is_some() || source.join.is_some() {
        return None;
    }
    let column = |e: &Expr| -> Option<usize> {
        let e = match exprs {
            Some(es) => match e {
                Expr::Column(i) => es.get(*i)?,
                _ => return None,
            },
            None => e,
        };
        match e {
            Expr::Column(c) if *c < source.columns.len() => Some(*c),
            _ => None,
        }
    };
    let groups: Vec<usize> = group.iter().map(column).collect::<Option<_>>()?;
    let mut calls = Vec::with_capacity(aggs.len());
    let mut out: Vec<SourceColumn> = groups.iter().map(|&g| source.columns[g].clone()).collect();
    for a in aggs {
        if a.distinct || !a.order.is_empty() {
            return None;
        }
        let func = match a.func.name() {
            "count" => AggFunc::Count,
            "sum" => AggFunc::Sum,
            "min" => AggFunc::Min,
            "max" => AggFunc::Max,
            _ => return None,
        };
        let col = match (func, a.args.as_slice()) {
            (AggFunc::Count, []) => None,
            (_, [arg]) => Some(column(arg)?),
            _ => return None,
        };
        let info: Vec<crate::ext::ArgInfo> = col
            .iter()
            .map(|&c| crate::ext::ArgInfo {
                ty: Some(source.columns[c].ty),
                text_literal: false,
            })
            .collect();
        let ty = match a.func.resolve(&info).ok()?.returns {
            crate::ext::Returns::Type(Some(t)) => t,
            crate::ext::Returns::Common => source.columns[col?].ty,
            _ => return None,
        };
        out.push(SourceColumn {
            name: func.sql().to_string(),
            ty,
            nullable: true,
        });
        calls.push(AggCall { func, column: col });
    }
    let aggregation = Aggregation {
        group: groups,
        aggs: calls,
    };
    if !source.aggregates(&aggregation) {
        return None;
    }
    let estimate = if aggregation.group.is_empty() {
        Some(1.0)
    } else {
        estimate.map(|e| (e * 0.1).max(1.0))
    };
    let mut source = source.clone();
    source.aggregate = Some((aggregation, out));
    Some(Plan::Foreign {
        source,
        pushed: pushed.clone(),
        filter: None,
        limit: None,
        order: Vec::new(),
        estimate,
    })
}

/// The values only the output needs computed after the limit, on the
/// rows it keeps: under `LIMIT`, a projection's expressions the sort does
/// not order by — `ts_headline(body, q)` beside `ORDER BY ts_rank(…)
/// LIMIT 10` — move above it, the sort carrying the columns they read
/// (PostgreSQL's `make_sort_input_target`; PLAN.md §M14.21 T8b).  A
/// projection right above takes them in.
fn postponed(plan: Plan) -> Plan {
    let plan = map_children(plan, &postponed);
    match plan {
        Plan::Limit {
            input,
            limit: Some(limit),
            offset,
        } => match postpone(*input) {
            Ok((sort, above)) => Plan::Project {
                input: Box::new(Plan::Limit {
                    input: Box::new(sort),
                    limit: Some(limit),
                    offset,
                }),
                exprs: above,
            },
            Err(sort) => Plan::Limit {
                input: sort,
                limit: Some(limit),
                offset,
            },
        },
        // The projection the limit's output had, over the one it has now.
        Plan::Project { input, exprs } => match *input {
            Plan::Project {
                input: limit,
                exprs: above,
            } if matches!(*limit, Plan::Limit { .. }) => {
                let mut uses = vec![0usize; above.len()];
                for e in &exprs {
                    for c in e.columns() {
                        uses[c] += 1;
                    }
                }
                if uses
                    .iter()
                    .zip(&above)
                    .any(|(&n, e)| n > 1 && !matches!(e, Expr::Column(_)))
                {
                    return Plan::Project {
                        input: Box::new(Plan::Project {
                            input: limit,
                            exprs: above,
                        }),
                        exprs,
                    };
                }
                Plan::Project {
                    input: limit,
                    exprs: exprs
                        .iter()
                        .map(|e| e.map_columns(&|c| above[c].clone()))
                        .collect(),
                }
            }
            other => Plan::Project {
                input: Box::new(other),
                exprs,
            },
        },
        other => other,
    }
}

/// A sort of a projection with the expressions it does not order by
/// taken out: the sort, and the expressions over its rows that give the
/// projection's columns (`Err`: the sort as it was).
fn postpone(sort: Plan) -> std::result::Result<(Plan, Vec<Expr>), Box<Plan>> {
    let Plan::Sort { input, keys } = sort else {
        return Err(Box::new(sort));
    };
    let Plan::Project {
        input: below,
        exprs,
    } = *input
    else {
        return Err(Box::new(Plan::Sort { input, keys }));
    };
    let mut ordered = vec![false; exprs.len()];
    for k in &keys {
        for c in k.expr.columns() {
            ordered[c] = true;
        }
    }
    let later: Vec<bool> = exprs
        .iter()
        .zip(&ordered)
        .map(|(e, &o)| !o && !matches!(e, Expr::Column(_) | Expr::Literal(_)) && !e.has_subquery())
        .collect();
    if !later.contains(&true) {
        return Err(Box::new(Plan::Sort {
            input: Box::new(Plan::Project {
                input: below,
                exprs,
            }),
            keys,
        }));
    }
    let mut inner: Vec<Expr> = Vec::new();
    let mut at = vec![0usize; exprs.len()];
    for (i, e) in exprs.iter().enumerate() {
        if !later[i] {
            at[i] = inner.len();
            inner.push(e.clone());
        }
    }
    let mut read = std::collections::HashMap::new();
    for (i, e) in exprs.iter().enumerate() {
        if later[i] {
            for c in e.columns() {
                let col = Expr::Column(c);
                let n = inner.iter().position(|x| *x == col).unwrap_or_else(|| {
                    inner.push(col);
                    inner.len() - 1
                });
                read.insert(c, n);
            }
        }
    }
    let above = exprs
        .iter()
        .enumerate()
        .map(|(i, e)| {
            if later[i] {
                e.map_columns(&|c| Expr::Column(read[&c]))
            } else {
                Expr::Column(at[i])
            }
        })
        .collect();
    let keys = keys
        .into_iter()
        .map(|k| crate::plan::SortKey {
            expr: k.expr.map_columns(&|c| Expr::Column(at[c])),
            ..k
        })
        .collect();
    Ok((
        Plan::Sort {
            input: Box::new(Plan::Project {
                input: below,
                exprs: inner,
            }),
            keys,
        },
        above,
    ))
}

/// A scan whose filter has a condition an index method finds the rows of
/// exactly — `col @@ q` with a text index on `col`, `q` fixed for the
/// scan, bound with the index's operand ([`crate::binder`]) — reads them
/// through the index ([`Access::Method`]) instead of every row (or a key
/// range of more than [`METHOD_OVER_RANGE`] rows): the condition costs an
/// analysis of each row's text, the index a read of its postings and of
/// the rows found.  Under a row-level security barrier the statement's
/// condition may choose the rows so too, as it may narrow a key range
/// (evaluated once, on no row), and stays above the barrier: where the
/// index cannot tell the rows it is not checked below it.
fn method_filters(plan: Plan) -> Plan {
    let mut plan = map_children(plan, &method_filters);
    match &mut plan {
        Plan::Scan {
            table,
            access,
            filter,
            estimate,
        } => {
            let Some(whole) = filter.as_ref() else {
                return plan;
            };
            let mut conds = Vec::new();
            conjuncts(whole.clone(), &mut conds);
            if let Some((n, served)) = served(table, access, *estimate, &conds, false) {
                // A lossy index's condition stays, checked on its rows.
                let exact = match &served {
                    Access::Method { index, .. } => crate::index_method::of(&table.indexes[*index])
                        .ok()
                        .flatten()
                        .is_none_or(|m| m.exact(&table.indexes[*index], served_name(&served))),
                    _ => true,
                };
                if exact {
                    conds.remove(n);
                }
                *access = served;
                *filter = conjunction(conds);
            }
        }
        Plan::Filter { input, predicate } => {
            let Plan::Secure { input: scan, .. } = &mut **input else {
                return plan;
            };
            let Plan::Scan {
                table,
                access,
                estimate,
                ..
            } = &mut **scan
            else {
                return plan;
            };
            let mut conds = Vec::new();
            conjuncts(predicate.clone(), &mut conds);
            if let Some((_, served)) = served(table, access, *estimate, &conds, true) {
                *access = served;
            }
        }
        _ => {}
    }
    plan
}

/// The function an [`Access::Method`] serves, if any.
fn served_name(a: &Access) -> &str {
    match a {
        Access::Method {
            served: Some(s), ..
        } => &s.function,
        _ => "",
    }
}

/// The first of `conds` an index method of `table` serves where the scan
/// reads every row (or a key range past [`METHOD_OVER_RANGE`]): its
/// position, and the access path through the index (`above`: the
/// condition stays above the scan, too).
fn served(
    table: &Table,
    access: &Access,
    estimate: Option<f64>,
    conds: &[Expr],
    above: bool,
) -> Option<(usize, Access)> {
    match access {
        Access::Full => {}
        // Without statistics, an equality on every column of an index's
        // key stays (as `choose_access` prefers it then): a method's
        // condition with a parameter has no estimate either, and ranking
        // or checking every row it matches across the table — a memory
        // store's every subject — costs what the key's few rows do not.
        Access::Key { index, prefix, .. }
            if estimate.is_none()
                && !prefix.is_empty()
                && prefix.len()
                    == index
                        .map_or(table.primary_key.len(), |i| table.indexes[i].columns.len()) =>
        {
            return None;
        }
        Access::Key { .. } if estimate.is_none_or(|e| e > METHOD_OVER_RANGE) => {}
        _ => return None,
    }
    for (n, c) in conds.iter().enumerate() {
        let Expr::Call(f, args) = c else { continue };
        let Some((Expr::Column(col), rest)) = args.split_first() else {
            continue;
        };
        if !rest.iter().all(fixed) {
            continue;
        }
        let found = table.indexes.iter().position(|ix| {
            ix.columns.first() == Some(col)
                && crate::index_method::of(ix).ok().flatten().is_some_and(|m| {
                    m.serves(ix, f.name())
                        && match m.operand(ix, f.name()) {
                            Some(v) => matches!(rest.last(), Some(Expr::Literal(x)) if *x == v),
                            None => true,
                        }
                })
        });
        let Some(index) = found else { continue };
        let served = crate::plan::Served {
            function: f.name().to_string(),
            args: rest.to_vec(),
            cond: c.clone(),
            above,
        };
        return Some((
            n,
            Access::Method {
                index,
                served: Some(served),
                rank: None,
            },
        ));
    }
    None
}

/// The rows of a key range past which a condition an index method serves
/// is found by the method instead.
const METHOD_OVER_RANGE: f64 = 1000.0;

/// `ORDER BY f(col, …) LIMIT k` (and an offset's rows) over a scan of a
/// table with an index method that ranks its rows by `f`
/// ([`crate::index_method::IndexMethod::ranks`] — HNSW by its operator
/// class's distance, nearest first; a text index by BM25's `score(col @@
/// q)`, greatest first): the index gives the first `k` rows that pass the
/// scan's conditions ([`Access::Method`] with a [`crate::plan::MethodRank`]) where
/// that costs less than the scan it has, by the method's cost
/// ([`crate::index_method::IndexMethod::rank_cost`], in rows read) against
/// the rows the scan reads.  A scan through a B-tree's range of the
/// filter, or through another method's condition, always does: its rows
/// are ranked among (PLAN.md §M14.12 V5, §M14.21 T5a), or checked where
/// they turn out many.  The sort and the limit stay: the scan gives at
/// least `k` rows, or every row where the index cannot find them.  A
/// table not analyzed has the rows its index holds.  `f`'s other values
/// must be the same for every row ([`fixed`]); a function of two (a
/// distance) may have the column on either side.  One pass for every
/// method (§M14.21 T5a).
fn ranked(plan: Plan, st: &Stats) -> Plan {
    if plan.takes_more() {
        return plan;
    }
    let mut plan = map_children(plan, &|c| ranked(c, st));
    let Plan::Limit {
        input,
        limit: Some(limit),
        offset,
    } = &mut plan
    else {
        return plan;
    };
    let Plan::Sort {
        input: sorted,
        keys,
    } = &mut **input
    else {
        return plan;
    };
    let Some(key) = keys.first() else {
        return plan;
    };
    let (exprs, below) = match &mut **sorted {
        Plan::Project { input, exprs } => (Some(&*exprs), &mut **input),
        other => (None, other),
    };
    let ranked = match (&key.expr, exprs) {
        (Expr::Column(j), Some(exprs)) => exprs.get(*j),
        (e, None) => Some(e),
        _ => None,
    };
    let Some(call @ Expr::Call(f, args)) = ranked else {
        return plan;
    };
    let call = call.clone();
    let (column, rest) = match args.as_slice() {
        [Expr::Column(c), rest @ ..] if rest.iter().all(fixed) => (*c, rest.to_vec()),
        [q, Expr::Column(c)] if fixed(q) => (*c, vec![q.clone()]),
        _ => return plan,
    };
    let count = match offset {
        None => limit.clone(),
        Some(o) => Expr::Binary(BinaryOp::Add, Box::new(limit.clone()), Box::new(o.clone())),
    };
    let k = match (&*limit, offset.as_ref()) {
        (Expr::Literal(crate::Value::Int(n)), None) => *n as f64,
        (Expr::Literal(crate::Value::Int(n)), Some(Expr::Literal(crate::Value::Int(o)))) => {
            (*n + *o) as f64
        }
        _ => 10.0,
    };
    // The ranked function's value read from the index where it gives it
    // (§M14.21 T5c): computed by a projection — of a partitioned table's
    // scans where each partition's gives it.
    let values = exprs.is_some();
    let want = Want {
        column,
        function: f.name().to_string(),
        args: rest,
        desc: key.desc,
        nulls_first: key.nulls_first,
        count,
        k,
        call: values.then(|| call.clone()),
    };
    // A partitioned table: each partition's own index searched for `k`
    // rows, the sort and the limit above taking the first of them.
    let valued = match below {
        Plan::Append { inputs, .. } => {
            let before = want.call.is_some().then(|| inputs.clone());
            let at: Vec<Option<usize>> =
                inputs.iter_mut().map(|p| rank_scan(p, &want, st)).collect();
            match (at.first().copied().flatten(), before) {
                (Some(a), _) if at.iter().all(|x| *x == Some(a)) => Some(a),
                // Not every partition gives the value (its rows would be
                // of another width): none does.
                (_, Some(before)) => {
                    *inputs = before;
                    let want = Want { call: None, ..want };
                    for p in inputs {
                        rank_scan(p, &want, st);
                    }
                    None
                }
                _ => None,
            }
        }
        other => rank_scan(other, &want, st),
    };
    // The projection reads the value where the scan's rows carry it.
    if let Some(at) = valued
        && let Plan::Limit { input, .. } = &mut plan
        && let Plan::Sort { input, .. } = &mut **input
        && let Plan::Project { exprs, .. } = &mut **input
    {
        for e in exprs {
            e.walk_mut(&mut |x| {
                if *x == call {
                    *x = Expr::Column(at);
                }
            });
        }
    }
    plan
}

/// Whether `e` is the same for every row of a scan: no column, nothing
/// volatile, no subquery that reads the scan's row (an uncorrelated one
/// runs once a statement — `(SELECT v FROM items WHERE id = $1)`, the
/// query vector of "more like this" —, a correlated one reading only
/// enclosing rows once a scan).
fn fixed(e: &Expr) -> bool {
    let mut ok = true;
    e.walk(&mut |x| match x {
        Expr::Column(_) => ok = false,
        Expr::Call(f, _) if f.volatility() == crate::ext::Volatility::Volatile => ok = false,
        Expr::Subquery(s) if !crate::expr::row_free(s) => ok = false,
        _ => {}
    });
    ok
}

/// What a ranking asks: `count` rows (`k`, as far as known) first by
/// `function` of `column` and `args`.
struct Want {
    column: usize,
    function: String,
    args: Vec<Expr>,
    desc: bool,
    nulls_first: bool,
    count: Expr,
    k: f64,
    /// The call ranked by, where the plan would read its value from the
    /// scan's rows.
    call: Option<Expr>,
}

/// A scan (under a row-level security barrier, perhaps) ranked by an
/// index for `want`, where one ranks by its order and it costs less
/// ([`ranked`]): the column its rows carry the ranked value in, where
/// they do.
fn rank_scan(node: &mut Plan, want: &Want, st: &Stats) -> Option<usize> {
    let mut scan = node;
    // Under row-level security: the policy, then the statement's filter
    // above its barrier — conditions the ranking checks its rows against
    // in that order, so it keeps going until `k` rows the session may see
    // pass, and evaluates no predicate of the statement on a row the
    // policy hides.
    let mut checks = Vec::new();
    let above =
        matches!(scan, Plan::Filter { input, .. } if matches!(**input, Plan::Secure { .. }));
    if above {
        let Plan::Filter { input, predicate } = scan else {
            return None;
        };
        checks.push(predicate.clone());
        scan = &mut **input;
    }
    if matches!(scan, Plan::Secure { .. }) {
        let Plan::Secure { input, policy } = scan else {
            return None;
        };
        checks.insert(0, policy.clone());
        scan = &mut **input;
    }
    if checks.iter().any(Expr::has_subquery) {
        return None;
    }
    let Plan::Scan {
        table,
        access,
        filter,
        estimate,
    } = scan
    else {
        return None;
    };
    // The index whose condition the scan reads: it ranks its own rows.
    let own = match access {
        Access::Method {
            index,
            served: Some(s),
            rank: None,
        } => Some((*index, s.function.clone())),
        Access::Method { .. } => return None,
        _ => None,
    };
    // A statement's condition the index serves from above a barrier: its
    // rows all pass it, so it is not checked on each again.
    if let Access::Method {
        served: Some(s), ..
    } = &*access
        && s.above
        && let Some(last) = checks.last_mut()
    {
        let mut conds = Vec::new();
        conjuncts(last.clone(), &mut conds);
        conds.retain(|c| *c != s.cond);
        match conjunction(conds) {
            Some(c) => *last = c,
            None => {
                checks.pop();
            }
        }
    }
    // The conditions the rows must pass, as conjuncts: an index of more
    // columns (a partitioned HNSW's) ranks where they hold each of its
    // other columns equal to a value fixed for the scan (a policy's, too —
    // a tenant's).
    let mut conds = Vec::new();
    for f in filter.iter().chain(&checks) {
        conjuncts(f.clone(), &mut conds);
    }
    let equal = |c: usize| {
        conds.iter().find_map(|p| match p {
            Expr::Binary(BinaryOp::Eq, a, b) => match (&**a, &**b) {
                (Expr::Column(x), v) | (v, Expr::Column(x)) if *x == c && fixed(v) => {
                    Some((v.clone(), p.clone()))
                }
                _ => None,
            },
            _ => None,
        })
    };
    // The scan's own index where it ranks, else the one with the most
    // columns fixed: the smallest graph.
    let (index, method, partition) = table
        .indexes
        .iter()
        .enumerate()
        .filter_map(|(i, ix)| {
            if ix.columns.first() != Some(&want.column) {
                return None;
            }
            let m = crate::index_method::of(ix).ok().flatten()?;
            if !m.ranks(ix, &want.function, want.desc, want.nulls_first) {
                return None;
            }
            let partition: Option<Vec<(Expr, Expr)>> =
                ix.columns[1..].iter().map(|&c| equal(c)).collect();
            Some((i, m, partition?))
        })
        .max_by_key(|(i, _, p)| {
            (
                own.as_ref().is_some_and(|o| o.0 == *i),
                p.len(),
                std::cmp::Reverse(*i),
            )
        })?;
    let own = own.filter(|o| o.0 == index);
    // The share of the table's rows the index ranks.
    let part_sel = partition
        .iter()
        .map(|(_, p)| st.selectivity(table, p))
        .product::<f64>();
    // The costs, in rows read; a table not analyzed has the rows its
    // index holds (a partitioned one's graph, many: the search finds out),
    // and keeps a key range its filter chose (as `choose_access` prefers
    // one without statistics).
    let rows = match st.of(table) {
        Some(_) => st.rows(table) * part_sel,
        None if matches!(access, Access::Key { .. }) => return None,
        None if !partition.is_empty() => 1e12,
        None => match method.rows(st.txn(), table, index) {
            Ok(Some(n)) => n as f64,
            _ => return None,
        },
    };
    let sel = (filter
        .iter()
        .chain(&checks)
        .map(|f| st.selectivity(table, f))
        .product::<f64>()
        / part_sel.max(1e-12))
    .min(1.0)
    .max(1.0 / rows.max(1.0));
    let k = want.k;
    // A B-tree's range of the filter, another method's condition: its
    // rows ranked among (their entries read, `k` rows), or checked where
    // they turn out many — never more than its scan reads.
    let within = match access {
        Access::Key { index: Some(_), .. } => Some(Box::new(access.clone())),
        Access::Method { .. } if own.is_none() => Some(Box::new(access.clone())),
        // A full scan, where a B-tree's range of the filter would fetch
        // too many rows: ranking among its rows reads only its entries
        // (their primary keys), so the range is taken still (gh #42's
        // cost of a row fetched).
        Access::Full => {
            let mut fs = Vec::new();
            if let Some(f) = filter {
                conjuncts(f.clone(), &mut fs);
            }
            match choose_access(table, &fs, None) {
                range @ Access::Key { index: Some(_), .. } => Some(Box::new(range)),
                _ => None,
            }
        }
        _ => None,
    };
    if within.is_none() {
        let scanned = match access {
            Access::Full => rows,
            Access::Key { .. } | Access::Method { .. } => estimate.unwrap_or(rows),
        };
        let cost = method.rank_cost(
            &table.indexes[index],
            &crate::index_method::RankCost {
                function: &want.function,
                served: own.as_ref().map(|o| o.1.as_str()),
                rows: if own.is_some() { scanned } else { rows },
                k,
                share: sel,
            },
        );
        if cost.is_none_or(|c| c > scanned) {
            return None;
        }
    }
    let rank = crate::plan::MethodRank {
        function: want.function.clone(),
        args: want.args.clone(),
        desc: want.desc,
        count: want.count.clone(),
        within,
        share: sel.min(1.0),
        checks,
        partition: partition.into_iter().map(|(v, _)| v).collect(),
        value: want
            .call
            .clone()
            .filter(|_| method.values(&table.indexes[index], &want.function)),
    };
    let at = rank.value.as_ref().map(|_| table.columns.len());
    match access {
        Access::Method { rank: r, .. } if own.is_some() => *r = Some(rank),
        _ => {
            *access = Access::Method {
                index,
                served: None,
                rank: Some(rank),
            }
        }
    }
    *estimate = Some(estimate.unwrap_or(rows).min(k));
    at
}

/// Inner hash joins whose left side is a table an index of the keys could
/// look up, given the lookups to choose instead as they run when the right
/// side turns out to have fewer rows than where the two cost the same
/// ([`crate::plan::Adaptive`]): a right side estimated larger than it is
/// (a `HAVING`'s third, a filter's guess) then costs what the right
/// estimate would have.  After narrowing, so the lookups read the columns
/// the join's left side has.  Not where the left side reads an enclosing
/// row (its lookups would read it a level further) or has a subquery (the
/// plan's walks do not see the lookups; `prune` does).
fn adaptive(plan: Plan, st: &Stats) -> Plan {
    match map_children(plan, &|c| adaptive(c, st)) {
        Plan::Join {
            left,
            right,
            kind: kind @ (JoinType::Inner | JoinType::Semi),
            on,
            algo:
                JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    build_left: false,
                    adaptive: None,
                },
        } => {
            let mut subquery = false;
            left.for_each_expr(&mut |e| subquery |= e.has_subquery());
            let other = (left.outer_depth() == 0 && !subquery)
                .then(|| lookup_plan(&left, &right_keys, &left_keys, false, st))
                .flatten()
                .and_then(|(lookup, costs)| {
                    let below = costs.below();
                    let (lw, rw) = (left.width(), right.width());
                    let flip = |c: usize| Expr::Column(if c < lw { c + rw } else { c - lw });
                    let on = without_keys(
                        on.as_ref().map(|e| e.map_columns(&flip)),
                        &right_keys,
                        &left_keys,
                        rw,
                    );
                    // A semi join looks each key of its right rows up
                    // once, a left row found once: only where nothing
                    // past the keys tells its right rows apart, and only
                    // over rows known as it runs (a recursive query's) —
                    // elsewhere its estimate stands (TPC-H Q18's 51 orders
                    // looked up, 11.9 → 0.6 ms, left the join above it
                    // without its pipeline: 146 → 164 ms on column
                    // tables, PLAN.md §M14.34 G1).
                    let semi = on.is_none() && rows_unknown(&right);
                    (below > 0 && (kind == JoinType::Inner || semi))
                        .then(|| Box::new(crate::plan::Adaptive { lookup, on, below }))
                });
            Plan::Join {
                left,
                right,
                kind,
                on,
                algo: JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    build_left: false,
                    adaptive: other,
                },
            }
        }
        p => p,
    }
}

/// Projections that give their input's rows as they are dropped (a sort's
/// keys taken off above it, once the sort is gone and narrowing has run,
/// leave one): each would copy every row.
fn same_rows(plan: Plan) -> Plan {
    match map_children(plan, &same_rows) {
        Plan::Project { input, exprs }
            if exprs.len() == input.width()
                && exprs.iter().enumerate().all(|(i, e)| *e == Expr::Column(i)) =>
        {
            *input
        }
        p => p,
    }
}

/// Sorts their inputs already satisfy dropped (**provided order**): a
/// table is read in primary-key order — a row table's tree, a column
/// table's segments and delta merged, a parallel scan's morsels in key
/// order —, through filters and projections that keep it, so `ORDER BY`
/// a prefix of the key, ascending (its columns are never `NULL`), is that
/// order already; ties, in a stable sort in input order, are too.  Once
/// the whole key is ordered on, the keys after it are (it is unique).
/// (PostgreSQL's pathkeys, an index scan for an ordering; DuckDB's and
/// Umbra's order properties.)  A secondary B-tree index's range is read
/// in its entries' order too: its columns, then the primary key's.
///
/// The key's order reversed — every key descending — is a row table's
/// key range read backward (gh #44; PostgreSQL's backward index scan)
/// under a `LIMIT` of a few rows: a row read backward costs a descent
/// (~2 µs against a forward scan's 0.1), so only for the few the limit
/// takes does it beat reading the range and sorting it.
fn sorted(plan: Plan) -> Plan {
    match map_children(plan, &sorted) {
        Plan::Sort { input, keys } if provides(&input, &keys, false) => *input,
        Plan::Limit {
            input,
            limit,
            offset,
        } => {
            let input = match *input {
                Plan::Sort { input: below, keys }
                    if few(limit.as_ref(), offset.as_ref())
                        && backward_readable(&below)
                        && provides(&below, &keys, true) =>
                {
                    backward(*below)
                }
                p => p,
            };
            Plan::Limit {
                input: Box::new(input),
                limit,
                offset,
            }
        }
        p => p,
    }
}

/// The most rows a `LIMIT` (and `OFFSET`) of constants may take for a
/// backward read ([`sorted`]).
const BACKWARD_MOST: i64 = 1_000;

fn few(limit: Option<&Expr>, offset: Option<&Expr>) -> bool {
    let n = |e: Option<&Expr>, none: i64| match e {
        None => Some(none),
        Some(Expr::Literal(crate::types::Value::Int(n))) => Some(*n),
        Some(_) => None,
    };
    match (n(limit, i64::MAX), n(offset, 0)) {
        (Some(l), Some(o)) => l.saturating_add(o) <= BACKWARD_MOST,
        _ => false,
    }
}

/// Whether `plan`'s scan (under filters and projections) can be read
/// backward: a row table's whole table or key range.
fn backward_readable(plan: &Plan) -> bool {
    match plan {
        Plan::Scan { table, access, .. } => {
            table.storage == crate::storage::ROW
                && matches!(access, Access::Full | Access::Key { .. })
        }
        Plan::Filter { input, .. } | Plan::Secure { input, .. } | Plan::Project { input, .. } => {
            backward_readable(input)
        }
        _ => false,
    }
}

/// `plan` with its scan read backward ([`backward_readable`]).
fn backward(plan: Plan) -> Plan {
    match plan {
        Plan::Scan {
            table,
            access,
            filter,
            estimate,
        } => {
            let access = match access {
                Access::Full => Access::Key {
                    index: None,
                    prefix: Vec::new(),
                    any: Vec::new(),
                    spread: false,
                    lower: Bound::Unbounded,
                    upper: Bound::Unbounded,
                    exact: Vec::new(),
                    marked: None,
                    backward: true,
                },
                Access::Key {
                    index,
                    prefix,
                    any,
                    spread,
                    lower,
                    upper,
                    exact,
                    marked,
                    ..
                } => Access::Key {
                    index,
                    prefix,
                    any,
                    spread,
                    lower,
                    upper,
                    exact,
                    marked,
                    backward: true,
                },
                a => a,
            };
            Plan::Scan {
                table,
                access,
                filter,
                estimate,
            }
        }
        Plan::Filter { input, predicate } => Plan::Filter {
            input: Box::new(backward(*input)),
            predicate,
        },
        Plan::Secure { input, policy } => Plan::Secure {
            input: Box::new(backward(*input)),
            policy,
        },
        Plan::Project { input, exprs } => Plan::Project {
            input: Box::new(backward(*input)),
            exprs,
        },
        p => p,
    }
}

/// Whether `input`'s rows come in `keys`' order: its key's order, each
/// key ascending — or, `reversed`, each descending (read backward).
fn provides(input: &Plan, keys: &[crate::plan::SortKey], reversed: bool) -> bool {
    let Some((order, unique)) = key_order(input) else {
        return false;
    };
    // A key column an equality pins (gh #44) has one value in every row:
    // ordering on it orders nothing, in either direction, and the order
    // goes on past it.
    let pinned = |e: &Expr| matches!(e, Expr::Column(c) if order.contains(&(*c, true)));
    let mut next = order.iter().filter(|(_, pinned)| !pinned);
    for k in keys {
        if pinned(&k.expr) {
            continue;
        }
        let Some((c, _)) = next.next() else {
            return unique;
        };
        if k.desc != reversed || k.expr != Expr::Column(*c) {
            return false;
        }
    }
    true
}

/// The output columns `plan`'s rows are in the order of (each ascending,
/// none `NULL`) — each with whether its key range pins it to one value
/// (the equalities of its prefix) —, and whether they are a key: `None`
/// if none.
fn key_order(plan: &Plan) -> Option<(Vec<(usize, bool)>, bool)> {
    use crate::types::DataType as T;
    match plan {
        Plan::Scan { table, access, .. } => {
            let primary = matches!(access, Access::Full | Access::Key { index: None, .. });
            // Kinds whose key bytes order as `ORDER BY` does.
            let ordered = |c: &usize| {
                matches!(
                    table.columns[*c].ty,
                    T::Bool
                        | T::SmallInt
                        | T::Integer
                        | T::BigInt
                        | T::Real
                        | T::Float
                        | T::Text
                        | T::Bytea
                        | T::Char
                        | T::Numeric
                        | T::Date
                        | T::Time
                        | T::Timestamp
                        | T::TimestampTz
                )
            };
            let keyed = table.partition_by.is_none()
                && !table.primary_key.is_empty()
                && table.primary_key.iter().all(ordered);
            // The key parts its range's prefix pins.
            let pins = match access {
                Access::Key { prefix, .. } => prefix.len(),
                _ => 0,
            };
            let pinned = |order: Vec<usize>| {
                order
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| (c, i < pins))
                    .collect::<Vec<_>>()
            };
            if primary {
                return keyed.then(|| (pinned(table.primary_key.clone()), true));
            }
            // A B-tree's range: its entries' order — the index's columns,
            // then (a plain index's ties) the primary key's — when each is
            // never NULL (a NULL's key sorts first, `ORDER BY`'s last) and
            // indexed by its own value.
            let Access::Key { index: Some(i), .. } = access else {
                return None;
            };
            let ix = &table.indexes[*i];
            let plain = ix.method.is_none()
                && !ix.has_exprs()
                && ix.orderings.iter().all(Option::is_none)
                && table.partition_by.is_none()
                && ix
                    .columns
                    .iter()
                    .all(|c| ordered(c) && !table.columns[*c].nullable);
            if !plain {
                return None;
            }
            let mut order = ix.columns.clone();
            if ix.unique {
                return Some((pinned(order), true));
            }
            if !keyed {
                return Some((pinned(order), false));
            }
            for c in &table.primary_key {
                if !order.contains(c) {
                    order.push(*c);
                }
            }
            Some((pinned(order), true))
        }
        Plan::Filter { input, .. } | Plan::Secure { input, .. } => key_order(input),
        Plan::Project { input, exprs } => {
            let (order, unique) = key_order(input)?;
            let mut out = Vec::new();
            for &(c, pinned) in &order {
                match exprs.iter().position(|e| *e == Expr::Column(c)) {
                    Some(j) => out.push((j, pinned)),
                    // A pinned column left out: the order goes on past it.
                    None if pinned => {}
                    None => {
                        let some = out.iter().any(|(_, p)| !p);
                        return some.then_some((out, false));
                    }
                }
            }
            Some((out, unique))
        }
        _ => None,
    }
}

/// A condition's conjuncts, the conjuncts every branch of an `OR` among
/// them has taken out of it: `(a AND b) OR (a AND c)` gives `a` and
/// `b OR c` (equal under SQL's three truth values), so a join condition
/// in each branch joins.
fn split(e: Expr, out: &mut Vec<Expr>) {
    let mut parts = Vec::new();
    conjuncts(e, &mut parts);
    for p in parts {
        factor(p, out);
    }
}

fn disjuncts(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Binary(BinaryOp::Or, l, r) => {
            disjuncts(*l, out);
            disjuncts(*r, out);
        }
        e => out.push(e),
    }
}

fn factor(e: Expr, out: &mut Vec<Expr>) {
    let mut branches = Vec::new();
    disjuncts(e.clone(), &mut branches);
    if branches.len() < 2 {
        out.push(e);
        return;
    }
    let sets: Vec<Vec<Expr>> = branches
        .into_iter()
        .map(|b| {
            let mut c = Vec::new();
            conjuncts(b, &mut c);
            c
        })
        .collect();
    // (Taken out, an expression runs once instead of in each branch: not
    // for volatile calls or subqueries.)
    let mut common: Vec<Expr> = Vec::new();
    for c in &sets[0] {
        if !common.contains(c)
            && crate::vector::parallel_safe(c)
            && sets[1..].iter().all(|s| s.contains(c))
        {
            common.push(c.clone());
        }
    }
    if common.is_empty() {
        out.push(e);
        return;
    }
    let rests: Vec<Option<Expr>> = sets
        .into_iter()
        .map(|s| conjunction(s.into_iter().filter(|c| !common.contains(c)).collect()))
        .collect();
    out.extend(common);
    // A branch of only the common conjuncts: the OR holds whenever they do.
    if rests.iter().all(Option::is_some) {
        let mut rests = rests.into_iter().flatten();
        let first = rests.next().expect("two or more");
        out.push(rests.fold(first, |a, b| {
            Expr::Binary(BinaryOp::Or, Box::new(a), Box::new(b))
        }));
    }
}

fn push(plan: Plan, st: &Stats) -> Plan {
    match plan {
        Plan::Filter { input, predicate } => {
            let mut preds = Vec::new();
            split(predicate, &mut preds);
            push_into(*input, preds, st)
        }
        Plan::Scan { .. }
        | Plan::Keyed { .. }
        | Plan::Join { .. }
        | Plan::Secure { .. }
        | Plan::Append { .. } => push_into(plan, vec![], st),
        // A filter above stays above: it is on the rows held.
        Plan::Lock { input, rows } => Plan::Lock {
            input: Box::new(push(*input, st)),
            rows,
        },
        Plan::Project { input, exprs } => Plan::Project {
            input: Box::new(push(*input, st)),
            exprs,
        },
        Plan::Aggregate { input, group, aggs } => Plan::Aggregate {
            input: Box::new(push(*input, st)),
            group,
            aggs,
        },
        Plan::Sort { input, keys } => Plan::Sort {
            input: Box::new(push(*input, st)),
            keys,
        },
        Plan::Limit {
            input,
            limit,
            offset,
        } => Plan::Limit {
            input: Box::new(push(*input, st)),
            limit,
            offset,
        },
        Plan::Distinct { input } => Plan::Distinct {
            input: Box::new(push(*input, st)),
        },
        // (A filter above stays above: a window reads every row of its
        // partition.)
        Plan::Window { input, funcs } => Plan::Window {
            input: Box::new(push(*input, st)),
            funcs,
        },
        // A filter above stays above too: it may drop filled rows.
        Plan::GapFill { input, fill } => Plan::GapFill {
            input: Box::new(push(*input, st)),
            fill,
        },
        Plan::AsOf { .. } => push_into(plan, vec![], st),
        Plan::Beside { ready: false, .. } => push_into(plan, vec![], st),
        // Its inputs each optimized; a filter above stays above (a
        // vertex's value depends on the others').
        Plan::Graph { inputs, run } => Plan::Graph {
            inputs: inputs.into_iter().map(|p| push(p, st)).collect(),
            run,
        },
        Plan::SetOp {
            op,
            left,
            right,
            all,
        } => Plan::SetOp {
            op,
            left: Box::new(push(*left, st)),
            right: Box::new(push(*right, st)),
            all,
        },
        p @ (Plan::Values { .. }
        | Plan::Cte { .. }
        | Plan::Past { .. }
        | Plan::Beside { .. }
        | Plan::Recursive { .. }
        | Plan::WorkTable { .. }
        | Plan::Function { .. }
        | Plan::Foreign { .. }
        | Plan::View { .. }) => p,
    }
}

/// Whether `e` reads nothing that varies while a plan runs (no parameter,
/// enclosing row, subquery or volatile call): it can be evaluated now.
pub(crate) fn constant(e: &Expr) -> bool {
    let mut c = !e.has_subquery();
    e.walk(&mut |x| match x {
        Expr::Param(_) | Expr::Outer { .. } | Expr::Column(_) => c = false,
        Expr::Call(f, _) if f.volatility() != crate::ext::Volatility::Immutable => c = false,
        _ => {}
    });
    c
}

/// A constant condition's truth now (`None`: it does not evaluate).
fn fold(e: &Expr, st: &Stats) -> Option<bool> {
    let reg = crate::ext::Registry::shared_builtin();
    let ctx = crate::expr::Ctx::new(st.txn(), &reg, &[]);
    let env = crate::exec::env(&[], &ctx, None);
    match e.eval(&env).ok()? {
        crate::Value::Bool(b) => Some(b),
        crate::Value::Null => Some(false),
        _ => None,
    }
}

/// `p` with its comparisons' constant operands evaluated now
/// (`d < '1993-07-01'::date + '3 mons'::interval` becomes a comparison with
/// a value): estimated from the statistics, compared with a segment's
/// least and greatest, and computed once rather than per row.
pub(crate) fn folded(p: Expr, st: &Stats) -> Expr {
    let value = |e: Box<Expr>| -> Box<Expr> {
        if matches!(*e, Expr::Literal(_)) || !constant(&e) {
            return e;
        }
        let reg = crate::ext::Registry::shared_builtin();
        let ctx = crate::expr::Ctx::new(st.txn(), &reg, &[]);
        match e.eval(&crate::exec::env(&[], &ctx, None)) {
            Ok(v) => Box::new(Expr::Literal(v)),
            Err(_) => e,
        }
    };
    match p {
        Expr::Binary(op @ (BinaryOp::And | BinaryOp::Or), a, b) => {
            Expr::Binary(op, Box::new(folded(*a, st)), Box::new(folded(*b, st)))
        }
        Expr::Unary(crate::ast::UnaryOp::Not, e) => {
            Expr::Unary(crate::ast::UnaryOp::Not, Box::new(folded(*e, st)))
        }
        Expr::Binary(
            op @ (BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq),
            a,
            b,
        ) => Expr::Binary(op, value(a), value(b)),
        other => other,
    }
}

fn filtered(plan: Plan, preds: Vec<Expr>) -> Plan {
    match conjunction(preds) {
        None => plan,
        Some(predicate) => Plan::Filter {
            input: Box::new(plan),
            predicate,
        },
    }
}

fn shift(e: &Expr, by: isize) -> Expr {
    e.map_columns(&|i| Expr::Column((i as isize + by) as usize))
}

/// Pushes `preds` (over `plan`'s output) as far down `plan` as they go.
fn push_into(plan: Plan, mut preds: Vec<Expr>, st: &Stats) -> Plan {
    match plan {
        Plan::Scan { table, filter, .. } => {
            if let Some(f) = filter {
                conjuncts(f, &mut preds);
            }
            let preds: Vec<Expr> = preds.into_iter().map(|p| folded(p, st)).collect();
            let mut preds = preds;
            // (Pushed again — joins reordered, an OR's implications made
            // again —, a conjunct is there once.)
            let mut seen = Vec::with_capacity(preds.len());
            preds.retain(|p| {
                let new = !seen.contains(p);
                if new {
                    seen.push(p.clone());
                }
                new
            });
            let access = choose_access(&table, &preds, Some(st));
            let estimate = st.of(&table).map(|_| {
                let sel = conjunction(preds.clone()).map_or(1.0, |p| st.selectivity(&table, &p));
                (st.rows(&table) * sel).max(1.0)
            });
            Plan::Scan {
                table,
                access,
                filter: conjunction(preds),
                estimate,
            }
        }
        // (Its key column is in no predicate.)
        Plan::Keyed {
            table,
            access,
            filter,
            estimate,
        } => {
            let scan = Plan::Scan {
                table,
                access,
                filter,
                estimate,
            };
            match push_into(scan, preds, st) {
                Plan::Scan {
                    table,
                    access,
                    filter,
                    estimate,
                } => Plan::Keyed {
                    table,
                    access,
                    filter,
                    estimate,
                },
                p => p,
            }
        }
        // Asked there, where its indexes are; the rest above.
        Plan::Beside {
            there,
            plan,
            estimate: before,
            ready,
        } => {
            let (asked, stay): (Vec<Expr>, Vec<Expr>) = preds.into_iter().partition(portable);
            let ready = ready && asked.is_empty();
            let plan = filtered(*plan, asked);
            let rows = match ready {
                true => before,
                false => there
                    .read(|txn| {
                        let st = Stats::new(txn);
                        Ok(estimate(&push(plan.clone(), &st), &st))
                    })
                    .ok(),
            };
            let plan = Plan::Beside {
                there,
                plan: Box::new(plan),
                estimate: rows,
                ready,
            };
            filtered(plan, stay)
        }
        Plan::Filter { input, predicate } => {
            conjuncts(predicate, &mut preds);
            push_into(*input, preds, st)
        }
        // A partitioned table: the predicates into each partition, and the
        // partitions they rule out left out — now when the guard is a
        // constant, else when the plan runs.
        Plan::Append {
            inputs,
            spec,
            parts,
            ..
        } => {
            let (mut keep, mut kept_parts, mut kept_guards) = (Vec::new(), Vec::new(), Vec::new());
            for (input, (bound, name)) in inputs.into_iter().zip(parts) {
                let guard = crate::partition::guard(&spec, &bound, &preds);
                let guard = match guard {
                    Some(g) if constant(&g) => match fold(&g, st) {
                        Some(false) => continue,
                        Some(true) => None,
                        None => Some(g),
                    },
                    g => g,
                };
                keep.push(push_into(input, preds.clone(), st));
                kept_parts.push((bound, name));
                kept_guards.push(guard);
            }
            Plan::Append {
                inputs: keep,
                spec,
                parts: kept_parts,
                guards: kept_guards,
            }
        }
        // A barrier: the statement's predicates stay above it.  Those that
        // bound a column by a value free of the row may still narrow the
        // scan's key range — evaluated once, on no row — and the policy's
        // conjuncts may too.
        Plan::Secure { input, policy } => match *input {
            // (A keyed scan's key column is in no predicate.)
            ref scan @ (Plan::Scan { .. } | Plan::Keyed { .. }) => {
                let keyed = matches!(scan, Plan::Keyed { .. });
                let (Plan::Scan { table, filter, .. } | Plan::Keyed { table, filter, .. }) = *input
                else {
                    unreachable!("matched above")
                };
                let mut pol = Vec::new();
                conjuncts(policy, &mut pol);
                if let Some(f) = filter {
                    conjuncts(f, &mut pol);
                }
                let mut bounds = pol.clone();
                bounds.extend(preds.iter().filter(|p| column_bound(p).is_some()).cloned());
                let access = choose_access(&table, &bounds, Some(st));
                let estimate = st.of(&table).map(|_| {
                    let sel =
                        conjunction(bounds.clone()).map_or(1.0, |p| st.selectivity(&table, &p));
                    (st.rows(&table) * sel).max(1.0)
                });
                let policy =
                    conjunction(pol).unwrap_or(Expr::Literal(crate::types::Value::Bool(true)));
                let filter = None;
                let scan = match keyed {
                    true => Plan::Keyed {
                        table,
                        access,
                        filter,
                        estimate,
                    },
                    false => Plan::Scan {
                        table,
                        access,
                        filter,
                        estimate,
                    },
                };
                filtered(
                    Plan::Secure {
                        input: Box::new(scan),
                        policy,
                    },
                    preds,
                )
            }
            other => filtered(
                Plan::Secure {
                    input: Box::new(push(other, st)),
                    policy,
                },
                preds,
            ),
        },
        Plan::Project { input, exprs } => {
            // Through the projection, by substituting its expressions —
            // unless they hold subqueries (they would run more often).
            let (through, stay): (Vec<Expr>, Vec<Expr>) = preds
                .into_iter()
                .partition(|p| p.reads().iter().all(|&c| !exprs[c].has_subquery()));
            let through: Vec<Expr> = through
                .iter()
                .map(|p| p.map_columns(&|i| exprs[i].clone()))
                .collect();
            filtered(
                Plan::Project {
                    input: Box::new(push_into(*input, through, st)),
                    exprs,
                },
                stay,
            )
        }
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo,
        } => {
            let lw = left.width();
            let (mut lp, mut rp, mut onp, mut above) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let side = |e: &Expr| -> (bool, bool) {
                let cols = e.reads();
                (cols.iter().all(|&c| c < lw), cols.iter().all(|&c| c >= lw))
            };
            for p in preds {
                match (side(&p), kind) {
                    // Both sides of a full join are preserved: nothing
                    // moves below it.
                    (_, JoinType::Full) => above.push(p),
                    // A semi or anti join only drops rows: a correlated
                    // subquery runs for fewer of them after it (one that
                    // is not runs once anyway).
                    (_, JoinType::Semi | JoinType::Anti) if correlated(&p) => above.push(p),
                    ((true, _), _) => lp.push(p),
                    ((_, true), JoinType::Inner) => rp.push(shift(&p, -(lw as isize))),
                    (_, JoinType::Inner) => onp.push(p),
                    (_, JoinType::Left | JoinType::Semi | JoinType::Anti) => above.push(p),
                }
            }
            if let Some(on) = on {
                let mut parts = Vec::new();
                split(on, &mut parts);
                for p in parts {
                    match (side(&p), kind) {
                        (_, JoinType::Full) => onp.push(p),
                        // Only inner and semi joins may move ON conjuncts
                        // on the preserved side out of the condition.
                        ((true, false), JoinType::Inner | JoinType::Semi) => lp.push(p),
                        ((false, true), _) => rp.push(shift(&p, -(lw as isize))),
                        _ => onp.push(p),
                    }
                }
            }
            // What an OR across both sides implies of each: the OR of each
            // branch's conjuncts on that side, when every branch has some
            // (`(a1 AND b1) OR (a2 AND b2)` implies `a1 OR a2` of the left)
            // — pushed down besides the OR, which stays.
            if kind == JoinType::Inner {
                for p in onp.iter().chain(&above) {
                    if let Some(l) = implied(p, &|e| side(e).0) {
                        lp.push(l);
                    }
                    if let Some(r) = implied(p, &|e| side(e).1) {
                        rp.push(shift(&r, -(lw as isize)));
                    }
                }
            }
            let left = push_into(*left, lp, st);
            let right = push_into(*right, rp, st);
            // A lateral item's join runs it for each left row.
            let algo = match algo {
                JoinAlgo::Lookup => JoinAlgo::Lookup,
                _ => hash_keys(&onp, lw),
            };
            filtered(
                Plan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind,
                    on: conjunction(onp),
                    algo,
                },
                above,
            )
        }
        // An ASOF join: a condition on the left's columns alone goes
        // below it (a left row's match does not depend on the other left
        // rows); one reading the right's stays above (it would change
        // which right row is nearest).
        Plan::AsOf { left, right, join } => {
            let lw = left.width();
            let (below, above): (Vec<Expr>, Vec<Expr>) = preds
                .into_iter()
                .partition(|p| !p.has_subquery() && p.columns().iter().all(|&c| c < lw));
            filtered(
                Plan::AsOf {
                    left: Box::new(push_into(*left, below, st)),
                    right: Box::new(push(*right, st)),
                    join,
                },
                above,
            )
        }
        // A scan that aggregates: its rows are groups, checked here.
        p @ Plan::Foreign { .. } if matches!(&p, Plan::Foreign { source, .. } if source.aggregate.is_some()) => {
            filtered(p, preds)
        }
        // A foreign table: each conjunct offered to its connector (PLAN.md
        // §M24) — sent if it bids, checked here unless it bid exact.
        Plan::Foreign {
            source,
            pushed: mut sent,
            filter,
            limit,
            order,
            estimate,
        } => {
            if let Some(f) = filter {
                conjuncts(f, &mut preds);
            }
            let preds: Vec<Expr> = preds.into_iter().map(|p| folded(p, st)).collect();
            // By its statistics when it was analyzed (§M24.5 Y4).
            let analyzed = source.stats.as_ref().map(|s| {
                let all = conjunction(preds.clone());
                (s.rows as f64) * all.map_or(1.0, |p| crate::stats::foreign_selectivity(s, &p))
            });
            let mut kept = Vec::new();
            let offered: Vec<Option<crate::foreign::Conjunct>> = preds
                .iter()
                .map(|p| crate::foreign::conjunct(p, &source.columns))
                .collect();
            let candidates: Vec<crate::foreign::Conjunct> =
                offered.iter().flatten().cloned().collect();
            let mut bids = source.bid(&candidates).into_iter();
            for (p, c) in preds.into_iter().zip(offered) {
                let support = match &c {
                    Some(_) => bids.next().unwrap_or(crate::foreign::Support::No),
                    None => crate::foreign::Support::No,
                };
                match (c, support) {
                    (Some(c), crate::foreign::Support::Exact) => {
                        if !sent.contains(&c) {
                            sent.push(c);
                        }
                    }
                    (Some(c), crate::foreign::Support::Inexact) => {
                        if !sent.contains(&c) {
                            sent.push(c);
                        }
                        kept.push(p);
                    }
                    _ => kept.push(p),
                }
            }
            let estimate = estimate
                .or_else(|| analyzed.map(|e| e.max(1.0)))
                .or_else(|| {
                    source.estimate().map(|rows| {
                        // A tenth a condition, as a table without statistics.
                        (rows * 0.1f64.powi((sent.len() + kept.len()) as i32)).max(1.0)
                    })
                });
            Plan::Foreign {
                source,
                pushed: sent,
                filter: conjunction(kept),
                limit,
                order,
                estimate,
            }
        }
        other => filtered(push(other, st), preds),
    }
}

/// `LIMIT n [OFFSET m]` right above a foreign table (a projection between)
/// whose every condition was sent exact: `n + m` rows asked of its
/// connector (PLAN.md §M24).
fn foreign_limits(plan: Plan) -> Plan {
    if plan.takes_more() {
        return plan;
    }
    let plan = map_children(plan, &foreign_limits);
    let Plan::Limit {
        mut input,
        limit: Some(limit),
        offset,
    } = plan
    else {
        return plan;
    };
    let n = |e: &Option<Expr>| match e {
        None => Some(0u64),
        Some(Expr::Literal(crate::types::Value::Int(n))) if *n >= 0 => Some(*n as u64),
        _ => None,
    };
    if let (Some(l), Some(o)) = (n(&Some(limit.clone())), n(&offset)) {
        let target = match &mut *input {
            Plan::Project { input, .. } => &mut **input,
            p => p,
        };
        if let Plan::Foreign {
            filter: None,
            limit: slot,
            ..
        } = target
        {
            *slot = Some(slot.map_or(l + o, |s| s.min(l + o)));
        } else if let Plan::Sort { input, keys } = target {
            // A top-n: the order offered to the connector; the rows it
            // returns are sorted here again (k of them: cheap), so its
            // ties may fall either way.
            foreign_top_n(input, keys, l + o);
        }
    }
    Plan::Limit {
        input,
        limit: Some(limit),
        offset,
    }
}

/// Sends `ORDER BY keys LIMIT n` to the foreign scan under `input` (a
/// projection between them looked through) when its connector takes it.
fn foreign_top_n(input: &mut Plan, keys: &[crate::plan::SortKey], n: u64) {
    use crate::foreign::{Order, OrderKey};
    let (exprs, scan) = match input {
        Plan::Project { input, exprs } => (Some(&*exprs), &mut **input),
        p => (None, p),
    };
    let Plan::Foreign {
        source,
        filter: None,
        limit,
        order,
        ..
    } = scan
    else {
        return;
    };
    if !order.is_empty() || source.aggregate.is_some() {
        return;
    }
    let resolve = |e: &Expr| -> Option<Expr> {
        match (e, exprs) {
            (Expr::Column(i), Some(es)) => es.get(*i).cloned(),
            (e, None) => Some(e.clone()),
            _ => None,
        }
    };
    let mut wanted = Vec::with_capacity(keys.len());
    for k in keys {
        let Some(e) = resolve(&k.expr) else { return };
        let key = match e {
            Expr::Column(c) => OrderKey::Column(c),
            Expr::Call(f, args) if args.len() == 2 => {
                let name = f.name();
                let Some(op) = ["<->", "<=>", "<#>", "<+>"]
                    .into_iter()
                    .find(|op| name.starts_with(op))
                else {
                    return;
                };
                match (&args[0], &args[1]) {
                    (Expr::Column(c), Expr::Literal(v)) | (Expr::Literal(v), Expr::Column(c))
                        if !v.is_null() =>
                    {
                        OrderKey::Distance {
                            column: *c,
                            op: op.to_string(),
                            to: v.clone(),
                        }
                    }
                    _ => return,
                }
            }
            _ => return,
        };
        wanted.push(Order {
            key,
            desc: k.desc,
            nulls_first: k.nulls_first,
        });
    }
    if source.sorts(&wanted) {
        *limit = Some(limit.map_or(n, |s| s.min(n)));
        *order = wanted;
    }
}

/// Whether `e` holds a subquery that refers to the row it runs for.
fn correlated(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if let Expr::Subquery(s) = x {
            found |= s.correlated;
        }
    });
    found
}

/// What the OR `p` implies of one side (`on_side` of a conjunct): the OR
/// of each branch's conjuncts on it, when every branch has one (and they
/// are safe to evaluate on their own: no volatile call, no subquery).
fn implied(p: &Expr, on_side: &dyn Fn(&Expr) -> bool) -> Option<Expr> {
    let mut branches = Vec::new();
    disjuncts(p.clone(), &mut branches);
    if branches.len() < 2 {
        return None;
    }
    let mut parts = Vec::with_capacity(branches.len());
    for b in branches {
        let mut cs = Vec::new();
        conjuncts(b, &mut cs);
        let mine: Vec<Expr> = cs
            .into_iter()
            .filter(|c| on_side(c) && !c.columns().is_empty() && crate::vector::parallel_safe(c))
            .collect();
        parts.push(conjunction(mine)?);
    }
    let mut parts = parts.into_iter();
    let first = parts.next()?;
    Some(parts.fold(first, |a, b| {
        Expr::Binary(BinaryOp::Or, Box::new(a), Box::new(b))
    }))
}

/// `left = right` conjuncts of a join condition as hash join keys.
fn hash_keys(onp: &[Expr], lw: usize) -> JoinAlgo {
    let mut left_keys = Vec::new();
    let mut right_keys = Vec::new();
    for p in onp {
        if let Expr::Binary(BinaryOp::Eq, a, b) = p {
            if a.has_subquery() || b.has_subquery() {
                continue;
            }
            let (ac, bc) = (a.columns(), b.columns());
            let all_left = |c: &[usize]| !c.is_empty() && c.iter().all(|&x| x < lw);
            let all_right = |c: &[usize]| !c.is_empty() && c.iter().all(|&x| x >= lw);
            if all_left(&ac) && all_right(&bc) {
                left_keys.push((**a).clone());
                right_keys.push(shift(b, -(lw as isize)));
            } else if all_left(&bc) && all_right(&ac) {
                left_keys.push((**b).clone());
                right_keys.push(shift(a, -(lw as isize)));
            }
        }
    }
    if left_keys.is_empty() {
        JoinAlgo::NestedLoop
    } else {
        JoinAlgo::Hash {
            left_keys,
            right_keys,
            build_left: false,
            adaptive: None,
        }
    }
}

/// `Column(c) op e` with `e` free of this row's columns (and of
/// subqueries): `(c, op, e)` with `op` as if the column were on the left.
pub(crate) fn column_bound(p: &Expr) -> Option<(usize, BinaryOp, Expr)> {
    // `c IN (e)`: `c = e` (gh #42).
    if let Expr::InList(a, list, false) = p
        && let (Expr::Column(c), [e]) = (&**a, list.as_slice())
        && e.columns().is_empty()
        && !e.has_subquery()
    {
        return Some((*c, BinaryOp::Eq, e.clone()));
    }
    let Expr::Binary(op, a, b) = p else {
        return None;
    };
    let flip = |op: BinaryOp| match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        op => op,
    };
    let free = |e: &Expr| e.columns().is_empty() && !e.has_subquery();
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
    ) {
        return None;
    }
    match (&**a, &**b) {
        (Expr::Column(c), e) if free(e) => Some((*c, *op, e.clone())),
        (e, Expr::Column(c)) if free(e) => Some((*c, flip(*op), e.clone())),
        _ => None,
    }
}

/// `key op e` with `e` free of this row's columns (and of subqueries):
/// `(op, e)` with `op` as if `key` were on the left — `key` a column, or
/// an index's expression part, matched as bound (PLAN.md §M14.15 J4).
fn key_bound(p: &Expr, key: &Expr) -> Option<(BinaryOp, Expr)> {
    if let Expr::Column(c) = key {
        return column_bound(p)
            .filter(|(col, _, _)| col == c)
            .map(|(_, op, e)| (op, e));
    }
    let Expr::Binary(op, a, b) = p else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
    ) {
        return None;
    }
    let free = |e: &Expr| e.columns().is_empty() && !e.has_subquery();
    let flip = |op: BinaryOp| match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        op => op,
    };
    if **a == *key && free(b) {
        Some((*op, (**b).clone()))
    } else if **b == *key && free(a) {
        Some((flip(*op), (**a).clone()))
    } else {
        None
    }
}

/// The access path for a scan with filter conjuncts `preds`.  With
/// statistics: the cheapest of a full scan and each usable index.
/// Without: the longest equality prefix, then a range on the next key
/// part, the primary key winning ties.  An index's key part is a column
/// or an expression (with statistics only: they bind it,
/// [`Stats::key_parts`]).  A partial index serves where `preds` imply its
/// predicate ([`crate::implied`]; with statistics only, as they bind it)
/// — on an analyzed table without a condition on its key too, its entries
/// read whole.
pub fn choose_access(table: &Table, preds: &[Expr], st: Option<&Stats>) -> Access {
    // An equality on key part `k` — or, a multi-valued part (PLAN.md
    // §M15 D5), a value a condition on its array implies.
    let eq = |k: &Expr| {
        preds
            .iter()
            .filter_map(|p| {
                key_bound(p, k)
                    .or_else(|| crate::multikey::probe(p, k))
                    .map(|b| (p, b))
            })
            .find(|(_, (op, _))| *op == BinaryOp::Eq)
    };
    let columns = |cols: &[usize]| cols.iter().map(|&c| Expr::Column(c)).collect::<Vec<_>>();
    let folded_preds = || -> Vec<Expr> {
        let st = st.expect("asked of the statistics' predicate");
        preds.iter().map(|p| folded(p.clone(), st)).collect()
    };
    let candidates = std::iter::once((None, columns(&table.primary_key))).chain(
        table
            .indexes
            .iter()
            .enumerate()
            // An index in a taught ordering holds mappings, not the
            // columns' values, and a registered method's is searched its
            // own way: no access path for predicates on them.
            .filter(|(_, ix)| ix.method.is_none() && !ix.mapped())
            .filter(|(i, ix)| {
                ix.predicate.is_none()
                    || st
                        .and_then(|s| s.predicate(table, *i))
                        .is_some_and(|p| crate::implied::all(&p, &folded_preds()))
            })
            .filter_map(|(i, ix)| {
                if !ix.has_exprs() {
                    return Some((Some(i), columns(&ix.columns)));
                }
                Some((Some(i), st?.key_parts(table, Some(i))?))
            }),
    );
    let analyzed = st.filter(|s| s.of(table).is_some());
    let rows = analyzed.map_or(0.0, |s| s.rows(table));
    // A column table scans its rows for less, the segments whose bounds
    // rule out a range on a column left out ([`column_scan`]), and fetches
    // a row by a secondary index for more (gh #43).
    let column = table.storage != crate::storage::ROW;
    // A scan of the table or of a range of its primary key runs on the
    // statement's workers; a secondary index's rows are fetched on one.
    // Every row read is checked by the filter, at its cost.
    let check = filter_cost(table, preds);
    let full = match analyzed {
        Some(s) if column => column_scan(table, preds, s, rows),
        _ => rows,
    };
    let full = full * (1.0 + check) / scan_speedup(full);
    // (score or negative cost, access)
    let mut best: Option<(f64, Access)> = None;
    for (index, keys) in candidates {
        if keys.is_empty() {
            continue; // a hidden row id
        }
        // The key part's type, for the conditions applied exactly.
        let key_ty = |pos: usize| match index {
            None => table.columns[table.primary_key[pos]].ty,
            Some(i) => table.indexes[i].key_type(table, pos),
        };
        let mut exact = Vec::new();
        let mut prefix = Vec::new();
        let mut used: Vec<Expr> = Vec::new();
        // An index of one multi-valued part: its condition, where its
        // marked entries answer it exactly (gh #22).
        let mut marked = None;
        let lone = |p: &Expr, k: &Expr| {
            (index.is_some() && keys.len() == 1)
                .then(|| crate::multikey::marked_exact(p, k))
                .flatten()
                .map(|range| (p.clone(), range))
        };
        for (pos, k) in keys.iter().enumerate() {
            let Some((p, (op, e))) = eq(k) else { break };
            // A multi-valued part's value says a row may match: its
            // condition is the filter's still, and the estimate's.
            let multi = crate::multikey::of(k).is_some();
            if multi {
                marked = lone(p, k);
            }
            if index.is_some() && !multi && applied_exactly(key_ty(pos), op, &e) {
                exact.push(p.clone());
            }
            used.push(if multi {
                p.clone()
            } else {
                bin(BinaryOp::Eq, k, &e)
            });
            prefix.push(e);
        }
        // `part IN (…)` of constants on the part after the prefix: a
        // range a value (gh #42), the condition left in the filter.
        let mut any = Vec::new();
        let mut spread = false;
        // `part = ANY (array)` of an array free of the row (`$1`): a
        // range an element, as `IN` (gh #59).
        if let Some(Expr::Column(c)) = keys.get(prefix.len())
            && let Some(p) = preds.iter().find(|p| {
                matches!(p, Expr::AnyAll { left, op: BinaryOp::Eq, right, all: false }
                    if matches!(&**left, Expr::Column(k) if k == c)
                        && right.columns().is_empty()
                        && !right.has_subquery())
            })
            && let Expr::AnyAll { right, .. } = p
        {
            any.push((**right).clone());
            spread = true;
            used.push(p.clone());
        } else if let Some(Expr::Column(c)) = keys.get(prefix.len())
            && let Some((p, list)) = preds.iter().find_map(|p| match p {
                Expr::InList(x, list, false)
                    if matches!(&**x, Expr::Column(k) if k == c)
                        && (2..=ANY_MOST).contains(&list.len())
                        && list
                            .iter()
                            .all(|e| e.columns().is_empty() && !e.has_subquery()) =>
                {
                    Some((p, list))
                }
                _ => None,
            })
        {
            // Each once: constants by hash (gh #88).
            let mut seen = std::collections::HashSet::new();
            for e in list.iter() {
                let new = match e {
                    Expr::Literal(v) => seen.insert(v),
                    e => !any.contains(e),
                };
                if new {
                    any.push(e.clone());
                }
            }
            if index.is_some()
                && list
                    .iter()
                    .all(|e| applied_exactly(key_ty(prefix.len()), BinaryOp::Eq, e))
            {
                exact.push(p.clone());
            }
            used.push(p.clone());
        }
        let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
        if let Some(next) = keys.get(prefix.len() + usize::from(!any.is_empty())) {
            let multi = crate::multikey::of(next).is_some();
            for (p, (op, e)) in preds.iter().filter_map(|p| {
                key_bound(p, next)
                    .or_else(|| crate::multikey::probe(p, next))
                    .map(|b| (p, b))
            }) {
                let slot = match op {
                    BinaryOp::Gt | BinaryOp::GtEq => &mut lower,
                    BinaryOp::Lt | BinaryOp::LtEq => &mut upper,
                    _ => continue,
                };
                if *slot == Bound::Unbounded {
                    *slot = if matches!(op, BinaryOp::Gt | BinaryOp::Lt) {
                        Bound::Excluded(e.clone())
                    } else {
                        Bound::Included(e.clone())
                    };
                    if multi {
                        // Two conditions' bounds may be met by two
                        // elements, not one: a multi-valued part takes one.
                        used.push(p.clone());
                        marked = lone(p, next);
                        break;
                    }
                    let at = prefix.len() + usize::from(!any.is_empty());
                    if index.is_some() && applied_exactly(key_ty(at), op, &e) {
                        exact.push(p.clone());
                    }
                    used.push(bin(op, next, &e));
                }
            }
        }
        let range = usize::from(lower != Bound::Unbounded) + usize::from(upper != Bound::Unbounded);
        let partial = index.and_then(|i| st?.predicate(table, i));
        if prefix.is_empty()
            && any.is_empty()
            && range == 0
            && (partial.is_none() || analyzed.is_none())
        {
            continue;
        }
        // A partial index holds its predicate's rows alone: their share, and
        // of them what the conditions on the key leave.
        let mut held = 1.0;
        if let (Some(conds), Some(s)) = (&partial, analyzed) {
            used.retain(|p| !conds.contains(p));
            held = s.share(table, conds);
        }
        let score = match analyzed {
            Some(s) => {
                let sel = held * conjunction(used).map_or(1.0, |p| s.selectivity(table, &p));
                // Seek once (a value of `any` each), then per row: 1 for
                // the primary index, 3 for a secondary one (its entry,
                // then the row).
                let read = rows * sel;
                let per_row = match (index, column) {
                    (None, false) => (1.0 + check) / scan_speedup(read),
                    (Some(_), false) => SECONDARY_FETCH + check,
                    (None, true) => (COLUMN_SCAN + check) / scan_speedup(read),
                    (Some(_), true) => COLUMN_FETCH + check,
                };
                // An array's elements are not known here: as a list of
                // ANY_GUESS.
                let seeks = if spread { ANY_GUESS } else { any.len().max(1) };
                -(10.0 * seeks as f64 + read * per_row)
            }
            None => {
                let parts = prefix.len() + usize::from(!any.is_empty());
                let full = parts == keys.len();
                (prefix.len() * 4
                    + usize::from(!any.is_empty()) * 3
                    + range
                    + usize::from(full) * 2) as f64
                    // Between two of the same conditions, the smaller one.
                    + if partial.is_some() { 0.5 } else { 0.0 }
            }
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((
                score,
                Access::Key {
                    index,
                    prefix,
                    any,
                    spread,
                    lower,
                    upper,
                    exact,
                    marked,
                    backward: false,
                },
            ));
        }
    }
    match (best, analyzed) {
        // A full scan beats an index that reads most of the table anyway.
        (Some((score, _)), Some(_)) if -score >= full => Access::Full,
        (Some((_, a)), _) => a,
        (None, _) => Access::Full,
    }
}

/// A column table's full scan, in [`choose_access`]'s units: its rows at
/// [`COLUMN_SCAN`] each, those of the segments the scan's bounds on a
/// column cannot rule out — a range's share of the rows where the
/// column's order follows the rows' ([`crate::stats::ColumnStats::correlation`]
/// ±1: its segments hold runs of it), none where it does not (0).  The
/// tightest column's.
fn column_scan(table: &Table, preds: &[Expr], st: &Stats, rows: f64) -> f64 {
    let Some(stats) = st.of(table) else {
        return rows * COLUMN_SCAN;
    };
    // A segment is read whole, or not at all.
    let least = (crate::column_store::SEGMENT_ROWS as f64 / rows.max(1.0)).min(1.0);
    let mut kept: f64 = 1.0;
    for (c, cs) in stats.columns.iter().enumerate() {
        let bounds: Vec<Expr> = preds
            .iter()
            .filter(|p| matches!(column_bound(p), Some((col, _, _)) if col == c))
            .cloned()
            .collect();
        let Some(p) = conjunction(bounds) else {
            continue;
        };
        let sel = st.selectivity(table, &p);
        let r = cs.correlation.abs();
        kept = kept.min(sel + (1.0 - r) * (1.0 - sel));
    }
    rows * kept.max(least) * COLUMN_SCAN
}

/// What checking `preds` costs a row, in a scanned row's units
/// ([`choose_access`]): a function's or operator's call one each (a JSON
/// operator 0.09 µs: `doc -> 'tags' @> '"t0"'` added 0.18 µs a row to a
/// scan's 0.05), a comparison of a value with an array's elements or a
/// pattern two, a plain comparison a tenth — and a call that reads a
/// `json` column (its text, parsed by each call) nine: a collection's
/// documents of ~150 bytes, `doc @? 'strict $.items[*] ? (@.qty > n)'`
/// 1.0 µs a row on one thread (gh #22: at one, a seq scan was taken
/// over a multi-valued index 3.6 times faster).
fn filter_cost(table: &Table, preds: &[Expr]) -> f64 {
    let parsed = |args: &[Expr]| {
        args.iter().any(|a| {
            matches!(a, Expr::Column(c) if table.columns.get(*c).is_some_and(
                |col| matches!(col.ty, crate::types::DataType::Ext(t) if t.name() == "json")))
        })
    };
    let mut cost = 0.0;
    for p in preds {
        p.walk(&mut |x| {
            cost += match x {
                Expr::Call(_, args) if parsed(args) => 9.0,
                Expr::Call(..) => 1.0,
                Expr::AnyAll { .. } | Expr::Like { .. } => 2.0,
                Expr::Binary(..) | Expr::Unary(..) | Expr::IsNull(..) => 0.1,
                Expr::InList(_, list, _) => 0.05 * list.len() as f64,
                _ => 0.0,
            }
        });
    }
    cost
}

/// A row table's row fetched by a secondary index (its entry read, then
/// the row by its key, a group at a time), against a row its scan reads
/// on one thread: 1.29 µs against 0.109 µs (864,000 rows of TSBS's shape,
/// 23,040 of them by `hostname IN (8 hosts)` and 8 hours, gh #42).
const SECONDARY_FETCH: f64 = 12.0;

/// A column table's row fetched by a secondary index, against a row
/// table's scanned row: a segment's columns looked up and decoded per row
/// — measured 3.1 µs (TSBS `high-cpu-1`, gh #43), 2.4 times a row
/// table's fetch ([`SECONDARY_FETCH`]).
const COLUMN_FETCH: f64 = 30.0;

/// How many times faster a scan of `rows` rows runs on the statement's
/// workers than on one ([`crate::budget::workers`]): 5.9 on 10 for many
/// rows (measured on an M2 Pro's six performance and four efficiency
/// cores: 864,000 rows 94 → 16 ms), less as the threads' start (10–17 µs
/// each, gh #31) weighs against the rows' 0.109 µs, none at all for a few
/// thousand.
fn scan_speedup(rows: f64) -> f64 {
    let w = crate::budget::workers() as f64;
    if w <= 1.0 {
        return 1.0;
    }
    let shared = 1.0 + (w - 1.0) * 0.55;
    let serial = rows * 0.109;
    (serial / (serial / shared + w * 15.0)).max(1.0)
}

/// The most values of `part IN (…)` read as a range each.
const ANY_MOST: usize = 1024;

/// The values `part = ANY (array)` is costed as taking, its array's
/// length not known when it is planned (gh #59): a short list, as a
/// cache's `get_many` or an `ORM`'s `pk__in` sends.
pub(crate) const ANY_GUESS: usize = 16;

/// Whether a key range applies `key op e` exactly — every row it reads
/// passes it, none it leaves out would: a key part whose encoding orders
/// and compares as SQL does — an integer's, a boolean's; a text's for
/// equality alone (its order is the collation's) — and a value computed
/// once as the row's check would (nothing volatile).  The value's type
/// is checked when the range is made ([`crate::exec::key_range`]: one
/// that would not convert exactly, the conditions are checked after all).
fn applied_exactly(key: crate::types::DataType, op: BinaryOp, e: &Expr) -> bool {
    use crate::types::DataType;
    let mut stable = true;
    e.walk(&mut |x| {
        if let Expr::Call(f, _) = x
            && f.volatility() == crate::ext::Volatility::Volatile
        {
            stable = false;
        }
    });
    stable
        && match key {
            DataType::Bool | DataType::SmallInt | DataType::Integer | DataType::BigInt => true,
            DataType::Text => op == BinaryOp::Eq,
            _ => false,
        }
}

fn bin(op: BinaryOp, k: &Expr, e: &Expr) -> Expr {
    Expr::Binary(op, Box::new(k.clone()), Box::new(e.clone()))
}

// ------------------------------------------------------------- join order

/// The table column a plan's output column comes from, if any.
pub(crate) fn origin(plan: &Plan, col: usize) -> Option<(&Table, usize)> {
    match plan {
        Plan::Scan { table, .. } => Some((table, col)),
        Plan::Filter { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::Lock { input, .. }
        | Plan::Distinct { input } => origin(input, col),
        Plan::Window { input, .. } if col < input.width() => origin(input, col),
        Plan::Project { input, exprs } => match exprs.get(col)? {
            Expr::Column(i) => origin(input, *i),
            _ => None,
        },
        Plan::Join { left, right, .. } => {
            let lw = left.width();
            if col < lw {
                origin(left, col)
            } else {
                origin(right, col - lw)
            }
        }
        _ => None,
    }
}

/// What a local row costs to read, µs: the unit a foreign source's
/// measured costs are weighed in.
const LOCAL_ROW_US: f64 = 0.05;

/// A foreign scan's read (under filters and projections) in local rows:
/// its startup and a row's — `(0, 1)` while unmeasured; `None` for a
/// plan that is not one (or one its source computes groups or joins of).
fn foreign_read_cost(plan: &Plan) -> Option<(f64, f64)> {
    match plan {
        Plan::Foreign { source, .. } if source.aggregate.is_none() && source.join.is_none() => {
            Some(source.cost().map_or((0.0, 1.0), |c| {
                (
                    c.startup_us / LOCAL_ROW_US,
                    c.row_us.map_or(1.0, |r| (r / LOCAL_ROW_US).max(1.0)),
                )
            }))
        }
        Plan::Filter { input, .. } | Plan::Project { input, .. } => foreign_read_cost(input),
        _ => None,
    }
}

/// Estimated output rows of a plan.
pub(crate) fn estimate(plan: &Plan, st: &Stats) -> f64 {
    match plan {
        Plan::Scan {
            table,
            filter,
            estimate,
            ..
        } => estimate.unwrap_or_else(|| {
            st.rows(table) * filter.as_ref().map_or(1.0, |f| st.selectivity(table, f))
        }),
        Plan::Keyed {
            table,
            filter,
            estimate,
            ..
        } => estimate.unwrap_or_else(|| {
            st.rows(table) * filter.as_ref().map_or(1.0, |f| st.selectivity(table, f))
        }),
        Plan::Lock { input, .. } => estimate(input, st),
        Plan::Values { rows, .. } => rows.len() as f64,
        Plan::Append { inputs, .. } => inputs.iter().map(|p| estimate(p, st)).sum(),
        Plan::Cte { plan, .. } | Plan::Past { plan, .. } => estimate(plan, st),
        Plan::Beside { estimate, .. } => estimate.unwrap_or(1000.0),
        Plan::Recursive { base, .. } => estimate(base, st) * 10.0,
        Plan::WorkTable { .. } => 10.0,
        Plan::Function { .. } => 100.0,
        Plan::View { .. } => 100.0,
        Plan::Foreign { estimate, .. } => estimate.unwrap_or(1000.0),
        Plan::Filter { input, .. } => estimate(input, st) * 0.33,
        Plan::Secure { input, .. } => estimate(input, st) * 0.5,
        Plan::Project { input, .. } | Plan::Sort { input, .. } | Plan::Window { input, .. } => {
            estimate(input, st)
        }
        // Rows and the buckets between them: a guess.
        Plan::GapFill { input, .. } => estimate(input, st) * 2.0,
        // A left row, a match at most.
        Plan::AsOf { left, .. } => estimate(left, st),
        // A row a vertex.
        Plan::Graph { inputs, run } => inputs[..run.vertices.len()]
            .iter()
            .map(|p| estimate(p, st))
            .sum(),
        Plan::Distinct { input } => {
            let rows = estimate(input, st);
            let all: Vec<Expr> = (0..input.width()).map(Expr::Column).collect();
            groups_of(input, &all, st).map_or(rows * 0.5, |g| g.min(rows).max(1.0))
        }
        Plan::Limit { input, limit, .. } => match limit {
            Some(Expr::Literal(crate::Value::Int(n))) => estimate(input, st).min(*n as f64),
            _ => estimate(input, st),
        },
        Plan::Aggregate { input, group, .. } => {
            if group.is_empty() {
                1.0
            } else {
                let rows = estimate(input, st);
                groups_of(input, group, st)
                    .map_or(rows * 0.1, |g| g.min(rows))
                    .max(1.0)
            }
        }
        Plan::Join {
            left,
            right,
            kind,
            algo: JoinAlgo::Lookup,
            ..
        } => {
            // The right side's estimate is a lookup's: per left row.
            let (l, per) = (estimate(left, st), estimate(right, st));
            match kind {
                JoinType::Inner => l * per,
                JoinType::Left => (l * per).max(l),
                JoinType::Semi | JoinType::Anti | JoinType::Full => l,
            }
        }
        Plan::Join {
            left,
            right,
            kind,
            on,
            ..
        } => {
            let (l, r) = (estimate(left, st), estimate(right, st));
            let lw = left.width();
            let mut sel = 1.0;
            if let Some(on) = on {
                let mut parts = Vec::new();
                conjuncts(on.clone(), &mut parts);
                let origin_of = |c: usize| {
                    if c < lw {
                        origin(left, c)
                    } else {
                        origin(right, c - lw)
                    }
                };
                let each: Vec<f64> = parts
                    .iter()
                    .map(|p| join_selectivity(p, origin_of, st))
                    .collect();
                let side = |c: usize| usize::from(c >= lw);
                for s in keyed_selectivity(&parts, each, &side, &origin_of, st) {
                    sel *= s;
                }
            }
            let out = l * r * sel;
            match kind {
                JoinType::Inner => out,
                JoinType::Left => out.max(l),
                JoinType::Full => out.max(l).max(r),
                JoinType::Semi => out.min(l).max(1.0),
                JoinType::Anti => l,
            }
        }
        Plan::SetOp {
            op, left, right, ..
        } => {
            let (l, r) = (estimate(left, st), estimate(right, st));
            match op {
                crate::ast::SetOp::Union => l + r,
                crate::ast::SetOp::Intersect => l.min(r),
                crate::ast::SetOp::Except => l,
            }
        }
    }
}

/// The selectivity of a join conjunct: `1 / max(distinct)` for an equality
/// of two columns, a third otherwise.
fn join_selectivity<'p>(
    p: &Expr,
    origin_of: impl Fn(usize) -> Option<(&'p Table, usize)>,
    st: &Stats,
) -> f64 {
    if let Expr::Binary(BinaryOp::Eq, a, b) = p
        && let (Expr::Column(x), Expr::Column(y)) = (&**a, &**b)
    {
        let d = |c: usize| origin_of(c).map_or(10.0, |(t, col)| st.distinct(t, col));
        return 1.0 / d(*x).max(d(*y)).max(1.0);
    }
    0.33
}

/// Equalities between the same two inputs whose columns on one side cover
/// a key of its table (the primary key, a unique index): each row of the
/// other meets at most one of its rows, so together they select
/// 1 / its rows — not the product of their selectivities, which takes
/// them for independent (and a join on a two-column key for none).  Else,
/// where a side's columns were counted together (`Stats::group_distinct`),
/// they select 1 / the combinations of the side with more.
fn keyed_selectivity<'p>(
    conds: &[Expr],
    mut sel: Vec<f64>,
    leaf_of: &dyn Fn(usize) -> usize,
    origin_of: &dyn Fn(usize) -> Option<(&'p Table, usize)>,
    st: &Stats,
) -> Vec<f64> {
    let columns = |c: &Expr| match c {
        Expr::Binary(BinaryOp::Eq, a, b) => match (&**a, &**b) {
            (Expr::Column(x), Expr::Column(y)) if leaf_of(*x) != leaf_of(*y) => Some((*x, *y)),
            _ => None,
        },
        _ => None,
    };
    let mut groups: std::collections::BTreeMap<(usize, usize), Vec<usize>> = Default::default();
    for (k, c) in conds.iter().enumerate() {
        if let Some((x, y)) = columns(c) {
            let (a, b) = (leaf_of(x), leaf_of(y));
            groups.entry((a.min(b), a.max(b))).or_default().push(k);
        }
    }
    'groups: for ((a, b), ks) in groups {
        if ks.len() < 2 {
            continue;
        }
        let mut sides = Vec::new();
        for side in [a, b] {
            let mut table = None;
            let mut cols = Vec::new();
            for &k in &ks {
                let (x, y) = columns(&conds[k]).expect("an equality");
                let c = if leaf_of(x) == side { x } else { y };
                match origin_of(c) {
                    Some((t, col)) if table.is_none_or(|u: &Table| u.id == t.id) => {
                        table = Some(t);
                        cols.push(col);
                    }
                    _ => {
                        table = None;
                        break;
                    }
                }
            }
            let Some(t) = table else {
                sides.push(None);
                continue;
            };
            let covers = |key: &[usize]| !key.is_empty() && key.iter().all(|c| cols.contains(c));
            if covers(&t.primary_key)
                || t.indexes
                    .iter()
                    .any(|i| i.unique && i.key_columns().is_some_and(covers))
            {
                let product: f64 = ks.iter().map(|&k| sel[k]).product();
                let keyed = 1.0 / st.rows(t).max(1.0);
                if keyed > product {
                    sel[ks[0]] = keyed;
                    for &k in &ks[1..] {
                        sel[k] = 1.0;
                    }
                }
                continue 'groups;
            }
            sides.push(Some((t, cols)));
        }
        let combos: Vec<(f64, bool)> = sides
            .iter()
            .map(|s| {
                s.as_ref()
                    .map_or((1.0, false), |(t, cols)| st.group_distinct(t, cols))
            })
            .collect();
        if combos.iter().any(|c| c.1) {
            sel[ks[0]] = 1.0 / combos[0].0.max(combos[1].0).max(1.0);
            for &k in &ks[1..] {
                sel[k] = 1.0;
            }
        }
    }
    sel
}

/// The groups `exprs` (over `input`'s columns) make, if all are columns of
/// analyzed tables: their combinations per table, multiplied.
/// The groups `exprs` (columns) make of `input`'s rows, by the statistics.
pub(crate) fn groups_of_exprs(input: &Plan, exprs: &[Expr], st: &Stats) -> Option<f64> {
    groups_of(input, exprs, st)
}

fn groups_of(input: &Plan, exprs: &[Expr], st: &Stats) -> Option<f64> {
    let mut per: Vec<(&Table, Vec<usize>)> = Vec::new();
    for e in exprs {
        let Expr::Column(c) = e else { return None };
        let (t, col) = origin(input, *c)?;
        st.of(t)?;
        match per.iter_mut().find(|(u, _)| u.id == t.id) {
            Some((_, cols)) => cols.push(col),
            None => per.push((t, vec![col])),
        }
    }
    Some(
        per.iter()
            .map(|(t, cols)| st.group_distinct(t, cols).0)
            .product(),
    )
}

/// Each semi and anti join moved down among the (ordered) inner joins under
/// it to where it meets the fewest rows (`unnest::place`), hashed on its
/// equalities there.
fn sink(plan: Plan, st: &Stats) -> Plan {
    match map_children(plan, &|c| sink(c, st)) {
        Plan::Join {
            left,
            right,
            kind: kind @ (JoinType::Semi | JoinType::Anti),
            on: Some(on),
            ..
        } => {
            let known = analyzed(&left, st);
            let rows = |p: &Plan| known.then(|| estimate(p, st));
            hashed(crate::unnest::place(*left, *right, on, kind, &rows))
        }
        other => other,
    }
}

/// `plan` with its semi and anti joins without an algorithm yet (as
/// `unnest::place` makes them) hashed on their equalities.
fn hashed(plan: Plan) -> Plan {
    match map_children(plan, &hashed) {
        Plan::Join {
            left,
            right,
            kind: kind @ (JoinType::Semi | JoinType::Anti),
            on: Some(on),
            algo: JoinAlgo::NestedLoop,
        } => {
            let mut parts = Vec::new();
            conjuncts(on.clone(), &mut parts);
            let algo = hash_keys(&parts, left.width());
            Plan::Join {
                left,
                right,
                kind,
                on: Some(on),
                algo,
            }
        }
        other => other,
    }
}

/// An index lookup costs about this many rows of a scan, each row a
/// secondary index finds this many more (its fetch from the primary
/// index).  Measured on TPC-H's row tables, one thread (§M14.12 V3): a
/// lookup into `orders` by its key 2.9 µs, a row `lineitem`'s index on
/// `l_partkey` finds 5.8 µs, against 0.07–0.1 µs a hash join's row.
/// Lookups within pipelines on the workers, and scans that decode less
/// (§M14.33 R4), moved the crossing: Q3's 147,000 lookups into `lineitem`
/// beat hashing it, Q5's 227,000 do not — 55 between the two.
const LOOKUP_ROWS: f64 = 55.0;
const FETCH_ROWS: f64 = 60.0;
/// A column table's lookup against a row table's, and its scan's rows.
const COLUMN_LOOKUP: f64 = 1.2;
const COLUMN_SCAN: f64 = 0.25;

/// Hash joins whose right side is a table's scan, where an index on the
/// join keys finds a left row's matches for less than reading the whole
/// table: index nested loops (`JoinAlgo::Lookup`), the right side a scan by
/// that index of the left row's values.  Analyzed tables only.
fn lookups(plan: Plan, st: &Stats) -> Plan {
    match map_children(plan, &|c| lookups(c, st)) {
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo:
                JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    ..
                },
        } => {
            let existence = matches!(kind, JoinType::Semi | JoinType::Anti);
            let lookup = (kind != JoinType::Full)
                .then(|| lookup_side(&left, &right, &left_keys, &right_keys, existence, st))
                .flatten();
            // A semi join whose right side has each key once (its table's
            // primary key) is an inner join keeping the left's columns
            // (PostgreSQL makes it one where the inner side is unique), so
            // it may be turned the same way.
            let semi_as_inner = kind == JoinType::Semi && unique_keys(&right, &right_keys);
            // An inner join may look the left side up instead (the larger,
            // which the reordering made the probe side), the columns put
            // back in order above — unless the right side's rows are known
            // only as it runs (`rows_unknown`): the hash join stays, made
            // adaptive (`adaptive`), so it looks up where they are few and
            // hashes them where they are many (PLAN.md §M14.34 G1).
            let swapped = ((kind == JoinType::Inner || semi_as_inner)
                && lookup.is_none()
                && !rows_unknown(&right))
            .then(|| lookup_side(&right, &left, &right_keys, &left_keys, false, st))
            .flatten();
            match (lookup, swapped) {
                (Some(right), _) => Plan::Join {
                    on: without_keys(on, &left_keys, &right_keys, left.width()),
                    left,
                    right: Box::new(right),
                    kind,
                    algo: JoinAlgo::Lookup,
                },
                (None, Some(looked_up)) => {
                    let (lw, rw) = (left.width(), right.width());
                    let back = |c: usize| Expr::Column(if c < lw { c + rw } else { c - lw });
                    // A semi join gives the left's columns alone.
                    let width = if kind == JoinType::Semi { lw } else { lw + rw };
                    Plan::Project {
                        input: Box::new(Plan::Join {
                            left: right,
                            right: Box::new(looked_up),
                            kind: JoinType::Inner,
                            on: without_keys(
                                on.map(|e| e.map_columns(&back)),
                                &right_keys,
                                &left_keys,
                                rw,
                            ),
                            algo: JoinAlgo::Lookup,
                        }),
                        exprs: (0..width).map(back).collect(),
                    }
                }
                (None, None) => {
                    // A semi or anti join hashes the smaller side.
                    let build_left = existence
                        && analyzed(&left, st)
                        && analyzed(&right, st)
                        && 2.0 * estimate(&left, st) < estimate(&right, st);
                    Plan::Join {
                        left,
                        right,
                        kind,
                        on,
                        algo: JoinAlgo::Hash {
                            left_keys,
                            right_keys,
                            build_left,
                            adaptive: None,
                        },
                    }
                }
            }
        }
        other => other,
    }
}

/// Whether `plan`'s rows are known only as it runs: a recursive query's
/// last round (its work table), or a recursive query's rows — its
/// estimate a guess (the base's and the step's: 2,000,000 rows where
/// it said 10, so 2,000,000 lookups, not a hash join).
fn rows_unknown(plan: &Plan) -> bool {
    fn recursive(p: &Plan) -> bool {
        matches!(p, Plan::Recursive { .. }) || p.children().into_iter().any(recursive)
    }
    crate::binder::reads_work_table(plan) || recursive(plan)
}

/// A lookup join's condition `on` (over its left row, then its right
/// one past `lw` columns) without the equalities of its keys: its right
/// side — a scan by an index of the left row's key values — gives only
/// rows whose keys are equal, its filter holding the equalities (applied
/// by the range where it can, checked on each row where it cannot,
/// [`crate::plan::Access::rest`]).  Then a join wanting no other column
/// of the right rows reads none: a secondary index's entries alone, no
/// row fetched (PostgreSQL's index-only scan, for a count of matches).
fn without_keys(
    on: Option<Expr>,
    left_keys: &[Expr],
    right_keys: &[Expr],
    lw: usize,
) -> Option<Expr> {
    let mut parts = Vec::new();
    conjuncts(on?, &mut parts);
    parts.retain(|p| {
        !left_keys.iter().zip(right_keys).any(|(l, r)| {
            let r = r.map_columns(&|c| Expr::Column(c + lw));
            matches!(p, Expr::Binary(BinaryOp::Eq, a, b)
                if (**a == *l && **b == r) || (**a == r && **b == *l))
        })
    });
    conjunction(parts)
}

/// Whether `keys` (columns) of `plan`'s rows are each row's alone: they
/// hold the primary key of the one table it reads.
fn unique_keys(plan: &Plan, keys: &[Expr]) -> bool {
    let cols: Option<Vec<usize>> = keys
        .iter()
        .map(|k| match k {
            Expr::Column(c) => Some(*c),
            _ => None,
        })
        .collect();
    cols.is_some_and(|c| crate::eager::unique(plan, &c))
}

/// `right` (a scan, under a projection of columns) as a scan by an index
/// of `left_keys`' values — when cheaper than hashing it all.
fn lookup_side(
    left: &Plan,
    right: &Plan,
    left_keys: &[Expr],
    right_keys: &[Expr],
    existence: bool,
    st: &Stats,
) -> Option<Plan> {
    let (plan, costs) = lookup_plan(right, left_keys, right_keys, existence, st)?;
    let probes = estimate(left, st).max(1.0);
    (costs.lookup(probes) < costs.hash(probes)).then_some(plan)
}

/// What looking a table up costs against hashing it, by the rows that look
/// it up ([`lookup_plan`]).
struct LookupCosts {
    /// A lookup's cost.
    each: f64,
    /// Hashing the table, its rows read and kept.
    table: f64,
}

impl LookupCosts {
    fn lookup(&self, probes: f64) -> f64 {
        self.each * probes
    }

    fn hash(&self, probes: f64) -> f64 {
        self.table + 1.5 * probes
    }

    /// The most rows looking it up costs less for (none: 0).
    fn below(&self) -> usize {
        if self.each <= 1.5 {
            return 0;
        }
        (self.table / (self.each - 1.5)).floor() as usize
    }
}

/// `right` (a scan, under a projection of columns) as a scan by an index
/// of `left_keys`' values (the left row `Outer` at depth 1), and what it
/// costs against hashing it.
fn lookup_plan(
    right: &Plan,
    left_keys: &[Expr],
    right_keys: &[Expr],
    existence: bool,
    st: &Stats,
) -> Option<(Plan, LookupCosts)> {
    // Its references to enclosing rows one level further: the left row is
    // the nearest now.
    let mut right = right.clone();
    right.deepen(1, 1);
    let (scan, cols) = match right {
        Plan::Project { input, exprs } if exprs.iter().all(|e| matches!(e, Expr::Column(_))) => {
            (*input, Some(exprs))
        }
        p => (p, None),
    };
    let Plan::Scan { table, filter, .. } = scan else {
        return None;
    };
    st.of(&table)?;

    let column = |e: &Expr| match (e, &cols) {
        (Expr::Column(c), None) => Some(*c),
        (Expr::Column(c), Some(x)) => match x.get(*c) {
            Some(Expr::Column(i)) => Some(*i),
            _ => None,
        },
        _ => None,
    };
    let mut preds = Vec::new();
    if let Some(f) = filter {
        conjuncts(f, &mut preds);
    }
    let local = conjunction(preds.clone());
    let mut keys = Vec::new();
    for (l, r) in left_keys.iter().zip(right_keys) {
        if l.has_subquery() {
            return None;
        }
        keys.push(Expr::Binary(
            BinaryOp::Eq,
            Box::new(Expr::Column(column(r)?)),
            Box::new(l.lifted(1)),
        ));
    }
    preds.extend(keys.iter().cloned());
    let access = choose_access(&table, &preds, Some(st));
    let by_row = |e: &Expr| {
        let mut found = false;
        e.walk(&mut |x| found |= matches!(x, Expr::Outer { depth: 1, .. }));
        found
    };
    let secondary = match &access {
        Access::Key { index, prefix, .. } if prefix.iter().any(by_row) => index.is_some(),
        _ => return None,
    };
    // A lookup reads the rows of one key value — all of them, the filter
    // only drops some after — and gives those the filter keeps.
    let rows = st.rows(&table).max(1.0);
    let read = conjunction(keys)
        .map_or(rows, |p| rows * st.selectivity(&table, &p))
        .max(1.0);
    let matches = conjunction(preds.clone())
        .map_or(read, |p| rows * st.selectivity(&table, &p))
        .max(1.0);
    // A semi or anti join's lookup stops at its first match.
    let read = if existence {
        (read / matches).clamp(1.0, read)
    } else {
        read
    };
    // A column table scans for less (its batches, the columns read) and
    // looks a row up for more (segments' columns read).
    let (look, scan) = if table.storage == crate::storage::ROW {
        (1.0, 1.0)
    } else {
        (COLUMN_LOOKUP, COLUMN_SCAN)
    };
    let each = look * (LOOKUP_ROWS + read * if secondary { FETCH_ROWS } else { 1.0 });
    let filtered = local.map_or(rows, |p| rows * st.selectivity(&table, &p));
    let costs = LookupCosts {
        each,
        table: scan * (rows + filtered),
    };
    let scan = Plan::Scan {
        table,
        access,
        filter: conjunction(preds),
        estimate: Some(matches),
    };
    let plan = match cols {
        Some(exprs) => Plan::Project {
            input: Box::new(scan),
            exprs,
        },
        None => scan,
    };
    Some((plan, costs))
}

fn analyzed(plan: &Plan, st: &Stats) -> bool {
    match plan {
        Plan::Scan { table, .. } => st.of(table).is_some(),
        p => p.children().into_iter().any(|c| analyzed(c, st)),
    }
}

/// Reorders chains of inner joins (bottom-up through the plan).
fn reorder(plan: Plan, st: &Stats) -> Plan {
    if !inner_chain(&plan) {
        return map_children(plan, &|c| reorder(c, st));
    }
    // The whole chain at once (top-down): reordering an inner part first
    // would wrap it in a projection and hide it from the chain.
    let mut leaves = Vec::new();
    let mut conds = Vec::new();
    collect(plan.clone(), 0, &mut leaves, &mut conds);
    let leaves: Vec<(Plan, usize)> = leaves
        .into_iter()
        .map(|(p, off)| (reorder(p, st), off))
        .collect();
    if leaves.len() > 8 || !leaves.iter().any(|(p, _)| analyzed(p, st)) {
        return map_children(plan, &|c| reorder(c, st));
    }
    let fallback = plan.clone();
    reorder_leaves(leaves, conds, st).unwrap_or_else(|| map_children(fallback, &|c| reorder(c, st)))
}

pub(crate) fn map_children(plan: Plan, f: &dyn Fn(Plan) -> Plan) -> Plan {
    let b = |p: Box<Plan>| Box::new(f(*p));
    match plan {
        Plan::Filter { input, predicate } => Plan::Filter {
            input: b(input),
            predicate,
        },
        Plan::Secure { input, policy } => Plan::Secure {
            input: b(input),
            policy,
        },
        Plan::Project { input, exprs } => Plan::Project {
            input: b(input),
            exprs,
        },
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo,
        } => Plan::Join {
            left: b(left),
            right: b(right),
            kind,
            on,
            algo,
        },
        Plan::Aggregate { input, group, aggs } => Plan::Aggregate {
            input: b(input),
            group,
            aggs,
        },
        Plan::Sort { input, keys } => Plan::Sort {
            input: b(input),
            keys,
        },
        Plan::Limit {
            input,
            limit,
            offset,
        } => Plan::Limit {
            input: b(input),
            limit,
            offset,
        },
        Plan::Distinct { input } => Plan::Distinct { input: b(input) },
        Plan::Window { input, funcs } => Plan::Window {
            input: b(input),
            funcs,
        },
        Plan::GapFill { input, fill } => Plan::GapFill {
            input: b(input),
            fill,
        },
        Plan::AsOf { left, right, join } => Plan::AsOf {
            left: b(left),
            right: b(right),
            join,
        },
        Plan::Graph { inputs, run } => Plan::Graph {
            inputs: inputs.into_iter().map(f).collect(),
            run,
        },
        Plan::SetOp {
            op,
            left,
            right,
            all,
        } => Plan::SetOp {
            op,
            left: b(left),
            right: b(right),
            all,
        },
        Plan::Append {
            inputs,
            spec,
            parts,
            guards,
        } => Plan::Append {
            inputs: inputs.into_iter().map(f).collect(),
            spec,
            parts,
            guards,
        },
        Plan::Lock { input, rows } => Plan::Lock {
            input: b(input),
            rows,
        },
        p @ (Plan::Scan { .. }
        | Plan::Keyed { .. }
        | Plan::Values { .. }
        | Plan::Cte { .. }
        | Plan::Past { .. }
        | Plan::Beside { .. }
        | Plan::Recursive { .. }
        | Plan::WorkTable { .. }
        | Plan::Function { .. }
        | Plan::Foreign { .. }
        | Plan::View { .. }) => p,
    }
}

/// Whether `plan` is an inner join a chain may reorder: not a lateral
/// item's, whose right side reads the left row (it stays a leaf).
fn inner_chain(plan: &Plan) -> bool {
    matches!(
        plan,
        Plan::Join {
            kind: JoinType::Inner,
            algo: JoinAlgo::NestedLoop | JoinAlgo::Hash { .. },
            ..
        }
    )
}

/// The inputs of a chain of inner joins (with their column offsets) and
/// its conditions, in the chain's combined column numbering.
fn collect(plan: Plan, offset: usize, leaves: &mut Vec<(Plan, usize)>, conds: &mut Vec<Expr>) {
    match plan {
        Plan::Join {
            left,
            right,
            kind: JoinType::Inner,
            on,
            algo: JoinAlgo::NestedLoop | JoinAlgo::Hash { .. },
        } => {
            let lw = left.width();
            collect(*left, offset, leaves, conds);
            collect(*right, offset + lw, leaves, conds);
            if let Some(on) = on {
                let mut parts = Vec::new();
                conjuncts(on, &mut parts);
                conds.extend(parts.iter().map(|p| shift(p, offset as isize)));
            }
        }
        leaf => leaves.push((leaf, offset)),
    }
}

#[derive(Clone)]
enum Tree {
    Leaf(usize),
    Node(Box<Tree>, Box<Tree>),
}

fn reorder_leaves(leaves: Vec<(Plan, usize)>, conds: Vec<Expr>, st: &Stats) -> Option<Plan> {
    let n = leaves.len();
    let total: usize = leaves.iter().map(|(p, _)| p.width()).sum();
    let leaf_of = |col: usize| {
        leaves
            .iter()
            .rposition(|(_, off)| *off <= col)
            .expect("column inside the chain")
    };
    let cond_mask: Vec<usize> = conds
        .iter()
        .map(|c| c.reads().iter().fold(0, |m, &col| m | (1 << leaf_of(col))))
        .collect();
    let cond_sel: Vec<f64> = conds
        .iter()
        .map(|c| {
            join_selectivity(
                c,
                |col| {
                    let l = leaf_of(col);
                    origin(&leaves[l].0, col - leaves[l].1)
                },
                st,
            )
        })
        .collect();
    let cond_sel = keyed_selectivity(
        &conds,
        cond_sel,
        &leaf_of,
        &|col| {
            let l = leaf_of(col);
            origin(&leaves[l].0, col - leaves[l].1)
        },
        st,
    );
    let leaf_rows: Vec<f64> = leaves
        .iter()
        .map(|(p, _)| estimate(p, st).max(1.0))
        .collect();
    // A foreign leaf's read, in local rows (PLAN.md §M24.5 Y9): its
    // measured time until its first row and a row after, against a local
    // row's; unmeasured, a row a row.
    let foreign: Vec<Option<(f64, f64)>> =
        leaves.iter().map(|(p, _)| foreign_read_cost(p)).collect();
    let foreign_mask: usize = (0..n)
        .filter(|&i| foreign[i].is_some())
        .fold(0, |m, i| m | (1 << i));
    let leaf_cost = |i: usize, rows: f64| match foreign[i] {
        Some((startup, per_row)) => startup + rows * per_row,
        None => rows,
    };
    let full = (1usize << n) - 1;
    let rows_of = |mask: usize| -> f64 {
        let mut r: f64 = (0..n)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| leaf_rows[i])
            .product();
        for (m, s) in cond_mask.iter().zip(&cond_sel) {
            if *m & mask == *m && m.count_ones() >= 2 {
                r *= s;
            }
        }
        r.max(1.0)
    };
    let connected = |a: usize, b: usize| {
        cond_mask
            .iter()
            .any(|m| m & a != 0 && m & b != 0 && m & !(a | b) == 0)
    };
    let mut masks: Vec<usize> = (1..=full).filter(|m| m.count_ones() >= 2).collect();
    masks.sort_by_key(|m| m.count_ones());
    // Connected subsets only (DPccp's space, PostgreSQL's
    // `have_relevant_joinclause`): a cross product of two inputs the
    // conditions join only through a third is never planned.  Only a
    // chain the conditions leave in pieces joins them by cross products.
    let mut tree = None;
    for allow_cross in [false, true] {
        let mut best: Vec<Option<(f64, Tree)>> = vec![None; full + 1];
        for i in 0..n {
            best[1 << i] = Some((leaf_cost(i, leaf_rows[i]), Tree::Leaf(i)));
        }
        for &mask in &masks {
            let out = rows_of(mask);
            for cross in [false, true] {
                if cross && !allow_cross {
                    break;
                }
                let mut a = (mask - 1) & mask;
                while a > 0 {
                    let b = mask & !a;
                    if let (Some((ca, ta)), Some((cb, tb))) = (&best[a], &best[b]) {
                        let joined = connected(a, b);
                        if joined || cross {
                            let (ra, mut rb) = (rows_of(a), rows_of(b));
                            let mut cb = *cb;
                            // A bind join (§M24 X8): a foreign leaf
                            // joined to local rows few enough is sent
                            // their keys — it reads the rows that join.
                            if joined
                                && b.is_power_of_two()
                                && b & foreign_mask != 0
                                && a & foreign_mask == 0
                                && ra <= crate::exec::BIND_ROWS as f64
                            {
                                let j = b.trailing_zeros() as usize;
                                rb = rb.min(out);
                                cb = leaf_cost(j, rb);
                            }
                            let step = if joined { ra + 1.5 * rb + out } else { ra * rb };
                            let cost = ca + cb + step;
                            if best[mask].as_ref().is_none_or(|(c, _)| cost < *c) {
                                best[mask] = Some((
                                    cost,
                                    Tree::Node(Box::new(ta.clone()), Box::new(tb.clone())),
                                ));
                            }
                        }
                    }
                    a = (a - 1) & mask;
                }
                if best[mask].is_some() {
                    break;
                }
            }
        }
        if let Some((_, t)) = best[full].take() {
            tree = Some(t);
            break;
        }
    }
    let tree = tree?;
    let mut assigned = vec![false; conds.len()];
    let leaves: Vec<(Plan, usize, usize)> = leaves
        .into_iter()
        .map(|(p, off)| {
            let w = p.width();
            (p, off, w)
        })
        .collect();
    let (plan, layout) = build(&tree, &leaves, &conds, &cond_mask, &mut assigned, st);
    // Conditions on no leaf (constants) at the top.
    let rest: Vec<Expr> = conds
        .iter()
        .zip(&assigned)
        .filter(|(_, a)| !**a)
        .map(|(c, _)| c.clone())
        .collect();
    let pos = |g: usize| {
        layout
            .iter()
            .position(|&x| x == g)
            .expect("every column placed")
    };
    let plan = filtered(
        plan,
        rest.iter()
            .map(|c| c.map_columns(&|g| Expr::Column(pos(g))))
            .collect(),
    );
    Some(Plan::Project {
        input: Box::new(plan),
        exprs: (0..total).map(|g| Expr::Column(pos(g))).collect(),
    })
}

fn tree_mask(t: &Tree) -> usize {
    match t {
        Tree::Leaf(i) => 1 << i,
        Tree::Node(a, b) => tree_mask(a) | tree_mask(b),
    }
}

fn build(
    t: &Tree,
    leaves: &[(Plan, usize, usize)],
    conds: &[Expr],
    masks: &[usize],
    assigned: &mut [bool],
    st: &Stats,
) -> (Plan, Vec<usize>) {
    match t {
        Tree::Leaf(i) => {
            let (p, off, w) = &leaves[*i];
            (p.clone(), (*off..off + w).collect())
        }
        Tree::Node(a, b) => {
            let (pa, la) = build(a, leaves, conds, masks, assigned, st);
            let (pb, lb) = build(b, leaves, conds, masks, assigned, st);
            let (ma, mb) = (tree_mask(a), tree_mask(b));
            let mut layout = la;
            layout.extend(lb);
            let pos = |g: usize| {
                layout
                    .iter()
                    .position(|&x| x == g)
                    .expect("column in this join")
            };
            let mut on = Vec::new();
            for (i, c) in conds.iter().enumerate() {
                let m = masks[i];
                if !assigned[i] && m != 0 && m & !(ma | mb) == 0 {
                    assigned[i] = true;
                    on.push(c.map_columns(&|g| Expr::Column(pos(g))));
                }
            }
            let join = Plan::Join {
                left: Box::new(pa),
                right: Box::new(pb),
                kind: JoinType::Inner,
                on: conjunction(on),
                algo: JoinAlgo::NestedLoop,
            };
            (push_into(join, vec![], st), layout)
        }
    }
}
