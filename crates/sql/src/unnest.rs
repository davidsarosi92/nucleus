// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Subqueries unnested into joins (PLAN.md §M14.20 V10): a `WHERE` (or
//! scan filter) conjunct `EXISTS (…)`, `NOT EXISTS (…)` or `x IN (…)`
//! becomes a semi or anti join of the rows it filters with the subquery's
//! rows — one pass over each, hashed on the correlation's equalities —
//! instead of the subquery run once per row.
//!
//! A subquery unnests when its rows do not depend on the row it runs for
//! (uncorrelated — `IN` only: an uncorrelated `EXISTS` is one value, run
//! once), or when it reads one table, a CTE's rows or a derived table's
//! cut by `LIMIT` / `OFFSET` (under projections,
//! `DISTINCT` and sorts, which cannot change whether a row exists) and
//! refers to the row only in its filter's top-level conjuncts: those
//! become the join condition, the rest stays its filter.  `NOT IN` stays a subquery (its
//! NULLs differ from an anti join's).  The right side keeps only the
//! columns the condition reads, so a join holds little of each row.
//!
//! A comparison with a scalar subquery that aggregates one table's rows
//! matching the row — `ps_availqty > (SELECT 0.5 * sum(l_quantity) FROM
//! lineitem WHERE l_partkey = ps_partkey AND l_suppkey = ps_suppkey …)`,
//! TPC-H Q20 — becomes a join and a grouping when those columns of the
//! row are its own (a primary key: [`crate::eager::unique`]): the rows
//! joined with the table's on the equalities, grouped by the row, the
//! comparison on each group's aggregate (Galindo-Legaria and Joshi's
//! Apply removal, SIGMOD 2001; Neumann and Kemper's unnesting, BTW 2015).
//! A row no table row matches has no group, as it would have NULL: only
//! for aggregates that give NULL over no rows (`sum`, `avg`, `min`,
//! `max` — not `count`, the "COUNT bug") and a value that stays NULL
//! (arithmetic on them).  Where the row's columns repeat, the subquery
//! stays, its results kept by those values (`exec`).

use crate::ast::{BinaryOp, UnaryOp};
use crate::binder::{conjunction, conjuncts};
use crate::expr::{Expr, SubKind, SubPlan};
use crate::plan::{Access, JoinAlgo, JoinType, Plan};

/// `plan` with its unnestable subquery conjuncts as joins.
pub fn unnest(mut plan: Plan) -> Plan {
    for c in plan.children_mut() {
        let child = std::mem::replace(c, placeholder());
        *c = unnest(child);
    }
    match plan {
        Plan::Filter { input, predicate } => {
            let (input, rest) = joins(*input, predicate);
            match conjunction(rest) {
                Some(predicate) => Plan::Filter {
                    input: Box::new(input),
                    predicate,
                },
                None => input,
            }
        }
        Plan::Scan {
            table,
            access,
            filter: Some(filter),
            estimate,
        } if has_candidate(&filter) => {
            let scan = Plan::Scan {
                table,
                access,
                filter: None,
                estimate,
            };
            let (input, rest) = joins(scan, filter);
            match conjunction(rest) {
                Some(predicate) => Plan::Filter {
                    input: Box::new(input),
                    predicate,
                },
                None => input,
            }
        }
        other => other,
    }
}

fn placeholder() -> Plan {
    Plan::Values {
        rows: Vec::new(),
        width: 0,
    }
}

fn has_candidate(e: &Expr) -> bool {
    let mut parts = Vec::new();
    conjuncts(e.clone(), &mut parts);
    parts
        .iter()
        .any(|p| candidate(p).is_some() || scalar_side(p).is_some())
}

/// The subquery of a conjunct that may unnest, and the join it would be.
fn candidate(p: &Expr) -> Option<(&SubPlan, JoinType)> {
    match p {
        Expr::Subquery(s) if matches!(s.kind, SubKind::Exists) => Some((s, JoinType::Semi)),
        Expr::Subquery(s) if matches!(s.kind, SubKind::In(_, false)) => Some((s, JoinType::Semi)),
        Expr::Unary(UnaryOp::Not, e) => match &**e {
            Expr::Subquery(s) if matches!(s.kind, SubKind::Exists) => Some((s, JoinType::Anti)),
            _ => None,
        },
        _ => None,
    }
}

/// `input` joined with each unnestable subquery of `predicate`'s
/// conjuncts; the conjuncts left.
fn joins(mut input: Plan, predicate: Expr) -> (Plan, Vec<Expr>) {
    let mut parts = Vec::new();
    conjuncts(predicate, &mut parts);
    let mut rest = Vec::new();
    for p in parts {
        let lw = input.width();
        match candidate(&p).and_then(|(s, kind)| right_side(s, lw).map(|r| (r, kind))) {
            // (Placed among the joins once they are ordered: `optimizer`.)
            Some(((right, on), kind)) => input = semi(input, unnest(right), on, kind),
            None => rest.push(p),
        }
    }
    // Then the scalar subqueries, over the rows the semi joins kept.
    let mut left = Vec::new();
    for p in rest {
        match grouped(&input, &p) {
            Some(plan) => input = plan,
            None => left.push(p),
        }
    }
    (input, left)
}

/// The scalar subquery of a comparison `x op (SELECT …)` or `(SELECT …)
/// op x`, and whether it is on the right.
fn scalar_side(p: &Expr) -> Option<(&SubPlan, bool)> {
    let Expr::Binary(op, l, r) = p else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    ) {
        return None;
    }
    let sub = |e: &Expr| {
        matches!(e, Expr::Subquery(s)
            if matches!(s.kind, SubKind::Scalar) && s.correlated && s.plan.outer_depth() == 1)
    };
    let plain = |e: &Expr| depth(e) == 0 && !e.has_subquery();
    match (&**l, &**r) {
        (x, Expr::Subquery(s)) if sub(r) && plain(x) => Some((s, true)),
        (Expr::Subquery(s), x) if sub(l) && plain(x) => Some((s, false)),
        _ => None,
    }
}

/// Whether `f`, over aggregates' values, is NULL when they all are: an
/// aggregate's value, or arithmetic on one with constants or others
/// (division only by a constant other than zero — no division by zero for
/// a row the subquery would not have run for).
fn stays_null(f: &Expr) -> bool {
    let constant = |e: &Expr| matches!(e, Expr::Literal(v) if !v.is_null());
    let operand = |e: &Expr| constant(e) || stays_null(e);
    match f {
        Expr::Column(_) => true,
        Expr::Unary(UnaryOp::Neg, e) | Expr::Cast(e, _) => stays_null(e),
        Expr::Binary(BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul, a, b) => {
            (stays_null(a) && operand(b)) || (operand(a) && stays_null(b))
        }
        Expr::Binary(BinaryOp::Div | BinaryOp::Mod, a, b) => match &**b {
            Expr::Literal(v) => {
                stays_null(a)
                    && matches!(
                        v.sql_cmp(&crate::types::Value::Int(0)),
                        Ok(Some(o)) if o != std::cmp::Ordering::Equal
                    )
            }
            _ => false,
        },
        _ => false,
    }
}

/// `input` with the comparison `p` with a scalar subquery aggregating one
/// table's rows that match it as a join and a grouping (the module's
/// doc), its rows as before; `None` where it does not apply.
fn grouped(input: &Plan, p: &Expr) -> Option<Plan> {
    let (s, on_right) = scalar_side(p)?;
    let Expr::Binary(op, l, r) = p else {
        return None;
    };
    let other = if on_right { &**l } else { &**r };
    // The value over one aggregation of all the rows (no `GROUP BY`: one
    // row, always).
    let (f, aggs, body) = match &s.plan {
        Plan::Project { input, exprs } if exprs.len() == 1 => match &**input {
            Plan::Aggregate { input, group, aggs } if group.is_empty() => {
                (exprs[0].clone(), aggs, &**input)
            }
            _ => return None,
        },
        Plan::Aggregate { input, group, aggs } if group.is_empty() && aggs.len() == 1 => {
            (Expr::Column(0), aggs, &**input)
        }
        _ => return None,
    };
    if depth(&f) > 0 || f.has_subquery() || !stays_null(&f) {
        return None;
    }
    let null_over_none = |a: &crate::plan::Agg| {
        matches!(a.func.name(), "sum" | "avg" | "min" | "max")
            && a.order.is_empty()
            && a.args.iter().all(|e| depth(e) == 0 && !e.has_subquery())
    };
    if aggs.is_empty() || !aggs.iter().all(null_over_none) {
        return None;
    }
    let (table, parts) = match body {
        Plan::Filter { input, predicate } => match &**input {
            Plan::Scan { table, filter, .. } => {
                let mut parts = Vec::new();
                conjuncts(predicate.clone(), &mut parts);
                if let Some(f) = filter {
                    conjuncts(f.clone(), &mut parts);
                }
                (table, parts)
            }
            _ => return None,
        },
        Plan::Scan { table, filter, .. } => {
            let mut parts = Vec::new();
            if let Some(f) = filter {
                conjuncts(f.clone(), &mut parts);
            }
            (table, parts)
        }
        _ => return None,
    };
    // The row's columns, each equal to an expression of the table's.
    let (corr, local): (Vec<Expr>, Vec<Expr>) = parts.into_iter().partition(|p| depth(p) > 0);
    if corr.is_empty() || local.iter().any(|p| depth(p) > 0) {
        return None;
    }
    let mut pairs = Vec::new();
    for c in &corr {
        let Expr::Binary(BinaryOp::Eq, a, b) = c else {
            return None;
        };
        let (outer, inner) = match (&**a, &**b) {
            (Expr::Outer { depth: 1, index }, e) | (e, Expr::Outer { depth: 1, index }) => {
                (*index, e)
            }
            _ => return None,
        };
        if depth(inner) > 0 || inner.has_subquery() {
            return None;
        }
        pairs.push((outer, inner.clone()));
    }
    let mut keys: Vec<usize> = pairs.iter().map(|(k, _)| *k).collect();
    keys.sort_unstable();
    keys.dedup();
    if !crate::eager::unique(input, &keys) {
        return None;
    }
    // The table's side: only the columns the equalities and the
    // aggregates read.
    let lw = input.width();
    let mut cols: Vec<usize> = pairs
        .iter()
        .map(|(_, e)| e)
        .chain(aggs.iter().flat_map(|a| a.args.iter()))
        .flat_map(Expr::columns)
        .collect();
    cols.sort_unstable();
    cols.dedup();
    let at = |c: usize| cols.iter().position(|&x| x == c).expect("a read column");
    let joined = |e: &Expr| e.map_columns(&|c| Expr::Column(lw + at(c)));
    let on = conjunction(
        pairs
            .iter()
            .map(|(k, e)| {
                Expr::Binary(
                    BinaryOp::Eq,
                    Box::new(Expr::Column(*k)),
                    Box::new(joined(e)),
                )
            })
            .collect(),
    )?;
    let right = Plan::Project {
        input: Box::new(Plan::Scan {
            table: table.clone(),
            access: Access::Full,
            filter: conjunction(local),
            estimate: None,
        }),
        exprs: cols.iter().map(|&c| Expr::Column(c)).collect(),
    };
    let aggs: Vec<crate::plan::Agg> = aggs
        .iter()
        .map(|a| crate::plan::Agg {
            args: a.args.iter().map(joined).collect(),
            ..a.clone()
        })
        .collect();
    // Grouped by the whole row (its key makes each row a group).
    let grouping = Plan::Aggregate {
        input: Box::new(Plan::Join {
            left: Box::new(input.clone()),
            right: Box::new(unnest(right)),
            kind: JoinType::Inner,
            on: Some(on),
            algo: JoinAlgo::NestedLoop,
        }),
        group: (0..lw).map(Expr::Column).collect(),
        aggs,
    };
    let value = f.map_columns(&|c| Expr::Column(lw + c));
    let (l, r) = if on_right {
        (other.clone(), value)
    } else {
        (value, other.clone())
    };
    Some(Plan::Project {
        input: Box::new(Plan::Filter {
            input: Box::new(grouping),
            predicate: Expr::Binary(*op, Box::new(l), Box::new(r)),
        }),
        exprs: (0..lw).map(Expr::Column).collect(),
    })
}

/// The semi or anti join of `input` with `right` on `on`, moved down among
/// `input`'s inner joins (through the projections that reorder columns, and
/// the semi and anti joins already there) as far as the columns of `input`
/// it reads allow — `(A ⋈ B) ⋉ R` is `(A ⋉ R) ⋈ B` when the condition
/// reads only `A` — and while the rows it would meet there are no more
/// than here (`rows`: an estimate; `None` without statistics, when it goes
/// as deep as it can): a subquery that filters one table filters it before
/// the joins that multiply it, after those that narrow it.
pub(crate) fn place(
    input: Plan,
    right: Plan,
    on: Expr,
    kind: JoinType,
    rows: &dyn Fn(&Plan) -> Option<f64>,
) -> Plan {
    let lw = input.width();
    let reads: Vec<usize> = on.reads().into_iter().filter(|&c| c < lw).collect();
    let here = rows(&input);
    let fewer = |child: &Plan| match (here, rows(child)) {
        (Some(h), Some(c)) => c <= h,
        _ => true,
    };
    match input {
        Plan::Join {
            left,
            right: other,
            kind: inner @ JoinType::Inner,
            on: cond,
            algo,
        } if !reads.is_empty() => {
            let ll = left.width();
            if reads.iter().all(|&c| c < ll) && fewer(&left) {
                let on = on.map_columns(&|c| Expr::Column(if c >= lw { c - lw + ll } else { c }));
                return Plan::Join {
                    left: Box::new(place(*left, right, on, kind, rows)),
                    right: other,
                    kind: inner,
                    on: cond,
                    algo,
                };
            }
            // (Not into a lateral item, which runs a level below.)
            if reads.iter().all(|&c| c >= ll) && algo != JoinAlgo::Lookup && fewer(&other) {
                let rw = other.width();
                let on =
                    on.map_columns(&|c| Expr::Column(if c >= lw { c - lw + rw } else { c - ll }));
                return Plan::Join {
                    left,
                    right: Box::new(place(*other, right, on, kind, rows)),
                    kind: inner,
                    on: cond,
                    algo,
                };
            }
            let input = Plan::Join {
                left,
                right: other,
                kind: inner,
                on: cond,
                algo,
            };
            semi(input, right, on, kind)
        }
        // A projection of columns: below it, the columns it takes.
        Plan::Project {
            input: below,
            exprs,
        } if !reads.is_empty() && reads.iter().all(|&c| matches!(exprs[c], Expr::Column(_))) => {
            let bw = below.width();
            let on = on.map_columns(&|c| {
                if c >= lw {
                    Expr::Column(c - lw + bw)
                } else {
                    exprs[c].clone()
                }
            });
            Plan::Project {
                input: Box::new(place(*below, right, on, kind, rows)),
                exprs,
            }
        }
        // A semi or anti join keeps its left's columns: below it too.
        Plan::Join {
            left,
            right: other,
            kind: k @ (JoinType::Semi | JoinType::Anti),
            on: cond,
            algo,
        } if fewer(&left) => Plan::Join {
            left: Box::new(place(*left, right, on, kind, rows)),
            right: other,
            kind: k,
            on: cond,
            algo,
        },
        input => semi(input, right, on, kind),
    }
}

fn semi(input: Plan, right: Plan, on: Expr, kind: JoinType) -> Plan {
    Plan::Join {
        left: Box::new(input),
        right: Box::new(right),
        kind,
        on: Some(on),
        algo: JoinAlgo::NestedLoop,
    }
}

/// The deepest reference of `e` to rows above its own (0: none).
fn depth(e: &Expr) -> usize {
    let mut max = 0;
    e.walk(&mut |x| match x {
        Expr::Outer { depth, .. } => max = max.max(*depth),
        Expr::Subquery(s) => max = max.max(s.plan.outer_depth().saturating_sub(1)),
        _ => {}
    });
    max
}

/// The subquery `s` as the right side of a join with rows `lw` wide, and
/// the join condition over the joined row.
fn right_side(s: &SubPlan, lw: usize) -> Option<(Plan, Expr)> {
    let operand = match &s.kind {
        SubKind::In(e, false) => Some(&**e),
        SubKind::Exists => None,
        _ => return None,
    };
    if !s.correlated || s.plan.outer_depth() == 0 {
        // Its rows are the same for every row: `IN` joins them as they are.
        let e = operand?;
        if s.plan.width() != 1 {
            return None;
        }
        let on = Expr::Binary(
            BinaryOp::Eq,
            Box::new(e.clone()),
            Box::new(Expr::Column(lw)),
        );
        return Some((s.plan.clone(), on));
    }
    if s.plan.outer_depth() > 1 {
        return None;
    }
    // Under what cannot change whether a row exists: one table's rows.
    let mut body = &s.plan;
    let mut value = None;
    loop {
        match body {
            Plan::Project { input, exprs } => {
                if value.is_none() {
                    value = exprs.first().cloned();
                }
                body = input;
            }
            Plan::Distinct { input } | Plan::Sort { input, .. } => body = input,
            _ => break,
        }
    }
    // One table's rows, or a CTE's (a recursive query's walk: `EXISTS
    // (SELECT 1 FROM d WHERE d.id = t.id)` over 200,000 rows 2.4 s a
    // subquery per row, 1.3 ms a join), filtered by it — rows made once a
    // statement however often they are read, so a join of them never
    // costs more.  (Not a derived table's: a join's run per row may look
    // its tables up where the join would make all of its rows — unless
    // it ends in `LIMIT` / `OFFSET`, which no condition passes, so each
    // run makes all of them: `EXISTS (SELECT 1 FROM (SELECT * FROM big
    // OFFSET 0) b WHERE b.id = s.ref)` read the whole of `big` a row.)
    let (source, mut parts) = match body {
        Plan::Filter { input, predicate } => {
            let mut parts = Vec::new();
            conjuncts(predicate.clone(), &mut parts);
            match &**input {
                Plan::Scan { table, filter, .. } => {
                    if let Some(f) = filter {
                        conjuncts(f.clone(), &mut parts);
                    }
                    (Source::Table(table), parts)
                }
                rows @ (Plan::Cte { .. }
                | Plan::Past { .. }
                | Plan::Beside { .. }
                | Plan::Limit { .. })
                    if rows.outer_depth() == 0 =>
                {
                    (Source::Rows(rows), parts)
                }
                _ => return None,
            }
        }
        Plan::Scan { table, filter, .. } => {
            let mut parts = Vec::new();
            if let Some(f) = filter {
                conjuncts(f.clone(), &mut parts);
            }
            (Source::Table(table), parts)
        }
        _ => return None,
    };
    let value = match operand {
        Some(_) => {
            let v = value.unwrap_or(Expr::Column(0));
            if depth(&v) > 0 || v.has_subquery() {
                return None;
            }
            Some(v)
        }
        None => None,
    };
    // The conjuncts on the row: plain comparisons of it and the table's.
    let (corr, local): (Vec<Expr>, Vec<Expr>) = std::mem::take(&mut parts)
        .into_iter()
        .partition(|p| depth(p) > 0);
    if corr.is_empty() || corr.iter().any(|p| p.has_subquery() || depth(p) != 1) {
        return None;
    }
    if local.iter().any(|p| depth(p) > 0) {
        return None;
    }
    // Only the columns the condition reads.
    let mut cols: Vec<usize> = corr
        .iter()
        .chain(value.iter())
        .flat_map(Expr::columns)
        .collect();
    cols.sort_unstable();
    cols.dedup();
    if cols.is_empty() {
        return None;
    }
    let at = |c: usize| cols.iter().position(|&x| x == c).expect("a read column");
    let joined = |e: &Expr| {
        let mut e = e.clone();
        e.walk_mut(&mut |x| match x {
            Expr::Column(c) => *x = Expr::Column(lw + at(*c)),
            Expr::Outer { depth: 1, index } => *x = Expr::Column(*index),
            _ => {}
        });
        e
    };
    let mut on: Vec<Expr> = corr.iter().map(joined).collect();
    if let (Some(e), Some(v)) = (operand, &value) {
        on.insert(
            0,
            Expr::Binary(BinaryOp::Eq, Box::new(e.clone()), Box::new(joined(v))),
        );
    }
    let input = match source {
        Source::Table(table) => Plan::Scan {
            table: table.clone(),
            access: Access::Full,
            filter: conjunction(local),
            estimate: None,
        },
        Source::Rows(rows) => match conjunction(local) {
            Some(predicate) => Plan::Filter {
                input: Box::new(rows.clone()),
                predicate,
            },
            None => rows.clone(),
        },
    };
    let right = Plan::Project {
        input: Box::new(input),
        exprs: cols.iter().map(|&c| Expr::Column(c)).collect(),
    };
    Some((right, conjunction(on)?))
}

/// What a correlated subquery's filter reads ([`right_side`]).
enum Source<'a> {
    /// A table's rows.
    Table(&'a crate::catalog::Table),
    /// A CTE's rows (or a past snapshot's, or a derived table's under
    /// `LIMIT` / `OFFSET`), made once a statement.
    Rows(&'a Plan),
}
