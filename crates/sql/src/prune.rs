// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Which columns each table scan of a plan needs (PLAN.md §M14.11 L7): the
//! plan is walked from the top with the output columns wanted, each node
//! adding what its expressions read; a scan decodes only its needed
//! columns, the rest reading as NULL (the row keeps its width, so no
//! position changes).  A subquery's plan is walked too, from all of its own
//! output; an expression with a correlated subquery needs the columns of
//! the row the subquery reads.  Conservative: anything that compares
//! whole rows (`DISTINCT`, set operations) or is shared (CTEs, recursion)
//! needs every column.

use std::collections::HashMap;

use crate::expr::Expr;
use crate::plan::{JoinAlgo, Plan};

/// The needed columns of each scan in `plan`, by the scan's address — only
/// scans that need fewer than all their columns.
pub fn needed(plan: &Plan) -> HashMap<usize, Vec<bool>> {
    let mut out = HashMap::new();
    walk(plan, vec![true; plan.width()], &mut out);
    out
}

/// Marks in `into` (positions shifted by `offset`) the columns `e` reads:
/// its own (an `IN (subquery)`'s operand among them) and those of the row
/// a correlated subquery in it reads ([`crate::narrow::outer_refs`]); an
/// uncorrelated one runs once and reads no row of this plan (TPC-H Q16's
/// `ps_suppkey NOT IN (SELECT …)` read every column of `partsupp`, its
/// comments too).
fn read(e: &Expr, into: &mut [bool], offset: isize) {
    let mut outer = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Subquery(s) = x
            && s.correlated
        {
            crate::narrow::outer_refs(&s.plan, 1, &mut outer);
        }
    });
    for c in e.columns().into_iter().chain(outer) {
        let at = c as isize + offset;
        if at >= 0 && (at as usize) < into.len() {
            into[at as usize] = true;
        }
    }
}

fn walk(plan: &Plan, mut wanted: Vec<bool>, out: &mut HashMap<usize, Vec<bool>>) {
    let all = |p: &Plan| vec![true; p.width()];
    // The plans of this node's subqueries: each all of its own output.
    plan.for_each_expr(&mut |e| {
        e.walk(&mut |x| {
            if let crate::expr::Expr::Subquery(s) = x {
                walk(&s.plan, vec![true; s.plan.width()], out);
            }
        })
    });
    match plan {
        Plan::Scan {
            table,
            access,
            filter,
            ..
        } => {
            // (Not the conditions the key range applies exactly: its rows
            // are not checked for them.)
            if let Some(f) = access.rest(filter.as_ref()) {
                read(&f, &mut wanted, 0);
            }
            // The ranked value past the table's columns: the columns its
            // call reads where the index cannot rank (its other operands
            // are fixed for the scan, a subquery among them run once).
            if let crate::plan::Access::Method {
                rank: Some(crate::plan::MethodRank { value: Some(v), .. }),
                ..
            } = access
            {
                if wanted.get(table.columns.len()) == Some(&true) {
                    for c in v.columns() {
                        if let Some(w) = wanted.get_mut(c) {
                            *w = true;
                        }
                    }
                }
                wanted.truncate(table.columns.len());
            }
            if wanted.iter().any(|w| !w) {
                out.insert(plan as *const Plan as usize, wanted);
            }
        }
        Plan::Filter { input, predicate }
        | Plan::Secure {
            input,
            policy: predicate,
        } => {
            read(predicate, &mut wanted, 0);
            walk(input, wanted, out);
        }
        Plan::Project { input, exprs } => {
            let mut need = vec![false; input.width()];
            for (e, w) in exprs.iter().zip(&wanted) {
                if *w {
                    read(e, &mut need, 0);
                }
            }
            walk(input, need, out);
        }
        Plan::Join {
            left,
            right,
            on,
            algo,
            ..
        } => {
            let lw = left.width();
            // (A semi or anti join's condition reads the right row too.)
            wanted.resize(lw + right.width(), false);
            // The left columns read above the join: an adaptive join's
            // lookups give these and what their own condition reads (not
            // the keys, which their index range matches).
            let mut lookup_need = wanted[..lw.min(wanted.len())].to_vec();
            if let Some(on) = on {
                read(on, &mut wanted, 0);
            }
            let mut right_need = wanted.split_off(lw.min(wanted.len()));
            right_need.resize(right.width(), false);
            let mut left_need = wanted;
            left_need.resize(lw, false);
            if let JoinAlgo::Hash {
                left_keys,
                right_keys,
                adaptive,
                ..
            } = algo
            {
                for k in left_keys {
                    read(k, &mut left_need, 0);
                }
                for k in right_keys {
                    read(k, &mut right_need, 0);
                }
                // An adaptive join's lookups give the left side's columns
                // (their condition: a right row, then a left one).
                if let Some(a) = adaptive {
                    lookup_need.resize(lw, false);
                    if let Some(on) = &a.on {
                        read(on, &mut lookup_need, -(right.width() as isize));
                    }
                    walk(&a.lookup, lookup_need, out);
                }
            }
            // The right side of a lookup reads the left row.
            if *algo == JoinAlgo::Lookup {
                let mut refs = Vec::new();
                crate::narrow::outer_refs(right, 1, &mut refs);
                for c in refs {
                    if let Some(n) = left_need.get_mut(c) {
                        *n = true;
                    }
                }
            }
            walk(left, left_need, out);
            walk(right, right_need, out);
        }
        Plan::Aggregate { input, group, aggs } => {
            let mut need = vec![false; input.width()];
            for g in group {
                read(g, &mut need, 0);
            }
            for a in aggs {
                for e in &a.args {
                    read(e, &mut need, 0);
                }
                for k in &a.order {
                    read(&k.expr, &mut need, 0);
                }
            }
            walk(input, need, out);
        }
        Plan::Sort { input, keys } => {
            for k in keys {
                read(&k.expr, &mut wanted, 0);
            }
            walk(input, wanted, out);
        }
        Plan::Limit { input, .. } => walk(input, wanted, out),
        Plan::Lock { input, rows } => {
            for e in rows.iter().flat_map(|r| &r.key) {
                read(e, &mut wanted, 0);
            }
            walk(input, wanted, out);
        }
        Plan::Distinct { input } => walk(input, all(input), out),
        // Its rows are copied whole (a filled row takes the group's keys).
        Plan::GapFill { input, .. } => walk(input, all(input), out),
        // Both sides whole (its parts read each side's own row).
        Plan::AsOf { left, right, .. } => {
            walk(left, all(left), out);
            walk(right, all(right), out);
        }
        // Each input whole (its columns are the call's).
        Plan::Graph { inputs, .. } => {
            for p in inputs {
                walk(p, all(p), out);
            }
        }
        Plan::Window { input, funcs } => {
            wanted.resize(input.width(), false);
            for e in funcs.iter().flat_map(crate::plan::WindowFunc::exprs) {
                read(e, &mut wanted, 0);
            }
            walk(input, wanted, out);
        }
        Plan::SetOp { left, right, .. } => {
            walk(left, all(left), out);
            walk(right, all(right), out);
        }
        Plan::Append { inputs, .. } => {
            for p in inputs {
                walk(p, wanted.clone(), out);
            }
        }
        Plan::Cte { plan: inner, .. } | Plan::Past { plan: inner, .. } => {
            walk(inner, all(inner), out)
        }
        // (Its rows are made for this statement alone.)
        Plan::Beside { plan: inner, .. } => walk(inner, wanted, out),
        Plan::Recursive { base, step, .. } => {
            walk(base, all(base), out);
            walk(step, all(step), out);
        }
        Plan::Foreign { filter, .. } => {
            if let Some(f) = filter {
                read(f, &mut wanted, 0);
            }
            if wanted.iter().any(|w| !w) {
                out.insert(plan as *const Plan as usize, wanted);
            }
        }
        // (Read whole: the key and every column.)
        Plan::Keyed { .. }
        | Plan::Values { .. }
        | Plan::Function { .. }
        | Plan::View { .. }
        | Plan::WorkTable { .. } => {}
    }
}
