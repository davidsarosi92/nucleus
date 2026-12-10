// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `ASOF JOIN` (PLAN.md §M17 TS3): each left row joined to the one right
//! row that is nearest in time among those its condition allows — DuckDB's
//! form, kdb+'s `aj`:
//!
//! ```sql
//! SELECT t.*, q.price FROM trades t
//! ASOF [LEFT] JOIN quotes q ON t.sym = q.sym AND t.at >= q.at
//! ```
//!
//! The condition is equalities between the sides (any number) and one
//! comparison of a left value with a right one: `l >= r` takes the right
//! row with the greatest `r` at or before `l` (the latest quote), `l > r`
//! strictly before, `l <= r` the least at or after, `l < r` strictly after.
//! `USING (k…, t)` is equalities on all but the last, `>=` on it.  An inner
//! join drops a left row without one; `ASOF LEFT JOIN` keeps it, padded
//! with `NULL`s.  `NULL` keys and times match nothing.
//!
//! The right side is read once: its rows grouped by their keys (encoded
//! as index keys are) and sorted by time in each group, so a left row
//! costs a hash lookup and a binary search, and the left side streams.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::ast::BinaryOp;
use crate::error::{Error, Result};
use crate::exec::{Rows, env};
use crate::expr::{Ctx, Env, Expr};
use crate::types::{Row, Value};

/// A [`Plan::AsOf`](crate::plan::Plan::AsOf)'s condition.
#[derive(Clone, Debug, PartialEq)]
pub struct AsOfJoin {
    /// The equalities' left sides, over a left row.
    pub left_keys: Vec<Expr>,
    /// Their right sides, over a right row.
    pub right_keys: Vec<Expr>,
    /// The time compared, over a left row.
    pub left_time: Expr,
    /// The time compared, over a right row.
    pub right_time: Expr,
    /// `left_time op right_time`: `>=`, `>`, `<=` or `<`.
    pub op: BinaryOp,
    /// `ASOF LEFT JOIN`: a left row without a match kept, padded.
    pub outer: bool,
}

impl AsOfJoin {
    /// Every expression it evaluates (left's then right's columns, as
    /// the join's output numbers them: right ones shifted by `lw`).
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.left_keys
            .iter()
            .chain(&self.right_keys)
            .chain([&self.left_time, &self.right_time])
    }

    /// The same, to change.
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.left_keys
            .iter_mut()
            .chain(&mut self.right_keys)
            .chain([&mut self.left_time, &mut self.right_time])
    }

    /// As `EXPLAIN` shows it.
    pub fn show(&self) -> String {
        let show = crate::plan::show;
        let mut parts: Vec<String> = self
            .left_keys
            .iter()
            .zip(&self.right_keys)
            .map(|(l, r)| format!("{} = right.{}", show(l), show(r)))
            .collect();
        parts.push(format!(
            "{} {} right.{}",
            show(&self.left_time),
            op_text(self.op),
            show(&self.right_time)
        ));
        format!(
            "AsOf Join{}: {}",
            if self.outer { " (left)" } else { "" },
            parts.join(" AND ")
        )
    }

    /// The condition `cond` (over the combined row: left's `lw` columns,
    /// then the right's) cut into the join's parts; `0A000` for anything
    /// else.
    pub fn from_condition(cond: Expr, lw: usize, outer: bool) -> Result<AsOfJoin> {
        let mut parts = Vec::new();
        crate::binder::conjuncts(cond, &mut parts);
        let side = |e: &Expr| -> Option<bool> {
            let cols = e.columns();
            if cols.is_empty() {
                None
            } else if cols.iter().all(|&c| c < lw) {
                Some(true)
            } else if cols.iter().all(|&c| c >= lw) {
                Some(false)
            } else {
                None
            }
        };
        let shift = |mut e: Expr| {
            e.walk_mut(&mut |x| {
                if let Expr::Column(c) = x {
                    *c -= lw;
                }
            });
            e
        };
        let (mut left_keys, mut right_keys, mut time) = (Vec::new(), Vec::new(), None);
        for p in parts {
            let refused = || {
                Error::feature(
                    "an ASOF JOIN's condition is equalities between its sides and one \
                     comparison (>=, >, <=, <) of a left value with a right one",
                )
            };
            let Expr::Binary(op, l, r) = p else {
                return Err(refused());
            };
            let (l, r, op) = match (side(&l), side(&r)) {
                (Some(true), Some(false)) => (*l, *r, op),
                (Some(false), Some(true)) => (*r, *l, flip(op)),
                _ => return Err(refused()),
            };
            match op {
                BinaryOp::Eq => {
                    left_keys.push(l);
                    right_keys.push(shift(r));
                }
                BinaryOp::GtEq | BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::Lt if time.is_none() => {
                    time = Some((l, shift(r), op));
                }
                _ => return Err(refused()),
            }
        }
        let Some((left_time, right_time, op)) = time else {
            return Err(Error::feature(
                "an ASOF JOIN needs one comparison (>=, >, <=, <) of its sides' times",
            ));
        };
        Ok(AsOfJoin {
            left_keys,
            right_keys,
            left_time,
            right_time,
            op,
            outer,
        })
    }
}

fn op_text(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::GtEq => ">=",
        BinaryOp::Gt => ">",
        BinaryOp::LtEq => "<=",
        _ => "<",
    }
}

fn flip(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        op => op,
    }
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    a.sql_cmp(b).ok().flatten().unwrap_or(Ordering::Equal)
}

/// The keys of a row, encoded; `None` when one is `NULL` (no match).
fn keys_of(
    keys: &[Expr],
    row: &Row,
    ctx: &Ctx<'_>,
    outer: Option<&Env<'_>>,
) -> Result<Option<Vec<u8>>> {
    let mut vals = Vec::with_capacity(keys.len());
    for k in keys {
        let v = k.eval(&env(row, ctx, outer))?;
        if v.is_null() {
            return Ok(None);
        }
        vals.push(v);
    }
    Ok(Some(crate::encoding::encode_key(&vals)))
}

/// The join's rows: `left`'s, each with its right row.
pub fn run<'a>(
    left: Rows<'a>,
    right: Rows<'a>,
    rw: usize,
    j: &'a AsOfJoin,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    // The right rows by key, each group sorted by time.
    let mut groups: HashMap<Vec<u8>, Vec<(Value, Row)>> = HashMap::new();
    for r in right {
        let r = r?;
        let Some(k) = keys_of(&j.right_keys, &r, ctx, outer)? else {
            continue;
        };
        let t = j.right_time.eval(&env(&r, ctx, outer))?;
        if t.is_null() {
            continue;
        }
        groups.entry(k).or_default().push((t, r));
    }
    for g in groups.values_mut() {
        g.sort_by(|a, b| cmp(&a.0, &b.0));
    }
    let pad: Row = vec![Value::Null; rw];
    let one = move |l: Row| -> Result<Option<Row>> {
        let found = match keys_of(&j.left_keys, &l, ctx, outer)? {
            None => None,
            Some(k) => {
                let t = j.left_time.eval(&env(&l, ctx, outer))?;
                match groups.get(&k) {
                    Some(g) if !t.is_null() => {
                        // The nearest row the comparison allows.
                        let at = match j.op {
                            BinaryOp::GtEq => g
                                .partition_point(|x| cmp(&x.0, &t) != Ordering::Greater)
                                .checked_sub(1),
                            BinaryOp::Gt => g
                                .partition_point(|x| cmp(&x.0, &t) == Ordering::Less)
                                .checked_sub(1),
                            BinaryOp::LtEq => {
                                Some(g.partition_point(|x| cmp(&x.0, &t) == Ordering::Less))
                            }
                            _ => Some(g.partition_point(|x| cmp(&x.0, &t) != Ordering::Greater)),
                        };
                        at.and_then(|i| g.get(i)).map(|x| &x.1)
                    }
                    _ => None,
                }
            }
        };
        Ok(match found {
            Some(r) => {
                let mut out = l;
                out.extend(r.iter().cloned());
                Some(out)
            }
            None if j.outer => {
                let mut out = l;
                out.extend(pad.iter().cloned());
                Some(out)
            }
            None => None,
        })
    };
    Ok(Box::new(
        left.filter_map(move |l| l.and_then(&one).transpose()),
    ))
}
