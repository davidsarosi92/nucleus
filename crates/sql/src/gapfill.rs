// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Gap filling (PLAN.md §M17 TS2): a query grouped by
//! `time_bucket_gapfill(width, ts [, start, finish])` gets a row for each
//! bucket of the range in which no row fell, in every group of its other
//! grouping columns; `locf(x)` carries the last value forward into those
//! rows and `interpolate(x)` draws a line between the values around them
//! (TimescaleDB's forms).
//!
//! The binder puts a [`GapFill`] node above the grouping (and `HAVING`),
//! below the windows and the projection, its input sorted by the other
//! grouping columns, then the bucket.  A filled row has the group's
//! columns, its bucket, and `NULL` for every aggregate (`count(*)` too);
//! each `locf` / `interpolate` call is a column the node appends, its
//! argument computed on the group's rows.  The range is `start` /
//! `finish` when given, else the `WHERE`'s bounds on `ts` (`>=`, `>`,
//! `<`, `<=` against a value that reads no column); a bucket the rows have
//! outside it is kept, not filled around.

use std::cmp::Ordering;

use crate::ast::BinaryOp;
use crate::error::{Error, Result};
use crate::exec::{Rows, env};
use crate::expr::{Ctx, Env, Expr};
use crate::plan::{Plan, SortKey};
use crate::timeseries::Bucket;
use crate::types::{Row, Value};

/// How a column of the node fills the rows it adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillMode {
    /// The value of the group's previous row (`locf`).
    Locf,
    /// A line between the group's previous and next values
    /// (`interpolate`).
    Interpolate,
}

impl FillMode {
    /// The function's name.
    pub fn name(self) -> &'static str {
        match self {
            FillMode::Locf => "locf",
            FillMode::Interpolate => "interpolate",
        }
    }
}

/// A column the node appends: `expr` over its input's row, filled so.
#[derive(Clone, Debug, PartialEq)]
pub struct Fill {
    /// The value on the input's rows.
    pub expr: Expr,
    /// How the added rows get one.
    pub mode: FillMode,
}

/// A [`Plan::GapFill`]'s work.
#[derive(Clone, Debug, PartialEq)]
pub struct GapFill {
    /// The bucket's column in the input.
    pub bucket: usize,
    /// The other grouping columns: a group's.
    pub keys: Vec<usize>,
    /// The buckets' width.
    pub width: Expr,
    /// The range's first time.
    pub start: Expr,
    /// The range's end.
    pub finish: Expr,
    /// Whether `finish`'s own bucket is in the range (`ts <= finish`).
    pub finish_included: bool,
    /// The columns appended.
    pub fills: Vec<Fill>,
}

impl GapFill {
    /// Every expression it evaluates.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        [&self.width, &self.start, &self.finish]
            .into_iter()
            .chain(self.fills.iter().map(|f| &f.expr))
    }

    /// The same, to change.
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        [&mut self.width, &mut self.start, &mut self.finish]
            .into_iter()
            .chain(self.fills.iter_mut().map(|f| &mut f.expr))
    }

    /// As `EXPLAIN` shows it.
    pub fn show(&self) -> String {
        let show = crate::plan::show;
        let mut s = format!(
            "GapFill: #{} by {} from {} to {}{}",
            self.bucket,
            show(&self.width),
            show(&self.start),
            if self.finish_included { "≤ " } else { "" },
            show(&self.finish),
        );
        if !self.keys.is_empty() {
            let keys: Vec<String> = self.keys.iter().map(|k| format!("#{k}")).collect();
            s.push_str(&format!(" per {}", keys.join(", ")));
        }
        for f in &self.fills {
            s.push_str(&format!(", {}({})", f.mode.name(), show(&f.expr)));
        }
        s
    }
}

/// The grouping key that is a `time_bucket_gapfill` call (converted to
/// its column's type, perhaps), if one is, and the call's arguments.
pub fn find(group: &[Expr]) -> Option<(usize, Vec<Expr>)> {
    group.iter().enumerate().find_map(|(i, mut e)| {
        while let Expr::Cast(x, _) = e {
            e = x;
        }
        match e {
            Expr::Call(f, args) if f.name() == "time_bucket_gapfill" => Some((i, args.clone())),
            _ => None,
        }
    })
}

/// Whether `e` calls `locf` or `interpolate`.
pub fn fills_in(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        found |= matches!(x, Expr::Call(f, _) if matches!(f.name(), "locf" | "interpolate"));
    });
    found
}

/// The plan of a grouping `grouped` (its output: `ngroup` keys, then the
/// aggregates) whose key `bucket` is `time_bucket_gapfill(args…)`, under
/// the condition `filter` (the `WHERE`'s, over the rows grouped): sorted
/// by its other keys and the bucket, then filled.  The `locf` /
/// `interpolate` calls in `exprs` (over the grouping's output) become the
/// node's columns.
pub fn plan(
    grouped: Plan,
    bucket: usize,
    ngroup: usize,
    args: &[Expr],
    filter: Option<&Expr>,
    exprs: &mut [&mut Expr],
) -> Result<Plan> {
    let ts = &args[1];
    let (start, finish, finish_included) = match args {
        [_, _, s, f] if !is_null(s) && !is_null(f) => (s.clone(), f.clone(), false),
        _ => {
            let (mut start, mut finish) = (None, None);
            let mut parts = Vec::new();
            if let Some(c) = filter {
                crate::binder::conjuncts(c.clone(), &mut parts);
            }
            for p in &parts {
                let Expr::Binary(op, l, r) = p else { continue };
                let (op, other) = if **l == *ts && fixed(r) {
                    (*op, r)
                } else if **r == *ts && fixed(l) {
                    (flip(*op), l)
                } else {
                    continue;
                };
                match op {
                    BinaryOp::GtEq | BinaryOp::Gt => start = Some((**other).clone()),
                    BinaryOp::Lt => finish = Some(((**other).clone(), false)),
                    BinaryOp::LtEq => finish = Some(((**other).clone(), true)),
                    _ => {}
                }
            }
            match (start, finish) {
                (Some(s), Some((f, inc))) => (s, f, inc),
                _ => {
                    return Err(Error::invalid_parameter(
                        "time_bucket_gapfill needs its range: start and finish arguments, \
                         or WHERE ts >= … AND ts < … on its time",
                    ));
                }
            }
        }
    };
    let base = grouped.width();
    let mut fills = Vec::new();
    for e in exprs.iter_mut() {
        let mut err = None;
        e.walk_mut(&mut |x| {
            if let Expr::Call(f, a) = x
                && let Some(mode) = match f.name() {
                    "locf" => Some(FillMode::Locf),
                    "interpolate" => Some(FillMode::Interpolate),
                    _ => None,
                }
            {
                if fills_in(&a[0]) {
                    err = Some(Error::feature(format!(
                        "{} cannot take a call of locf or interpolate",
                        mode.name()
                    )));
                    return;
                }
                fills.push(Fill {
                    expr: a[0].clone(),
                    mode,
                });
                *x = Expr::Column(base + fills.len() - 1);
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
    }
    let keys: Vec<usize> = (0..ngroup).filter(|&k| k != bucket).collect();
    let sort: Vec<SortKey> = keys
        .iter()
        .chain(std::iter::once(&bucket))
        .map(|&k| SortKey {
            expr: Expr::Column(k),
            desc: false,
            nulls_first: false,
        })
        .collect();
    Ok(Plan::GapFill {
        input: Box::new(Plan::Sort {
            input: Box::new(grouped),
            keys: sort,
        }),
        fill: Box::new(GapFill {
            bucket,
            keys,
            width: args[0].clone(),
            start,
            finish,
            finish_included,
            fills,
        }),
    })
}

fn is_null(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Value::Null))
}

/// A value that reads no row: the same for every row of the query.
fn fixed(e: &Expr) -> bool {
    e.columns().is_empty() && !e.has_subquery() && {
        let mut outer = false;
        e.walk(&mut |x| outer |= matches!(x, Expr::Outer { .. }));
        !outer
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

/// The node's rows: its input's, sorted by group and bucket, with the
/// missing buckets' rows among them and the fill columns after.
pub fn run<'a>(
    rows: Rows<'a>,
    width: usize,
    g: &'a GapFill,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    let empty: Row = Vec::new();
    let fixed = |e: &Expr| e.eval(&env(&empty, ctx, outer));
    let step = fixed(&g.width)?;
    let (start, finish) = (fixed(&g.start)?, fixed(&g.finish)?);
    if step.is_null() || start.is_null() || finish.is_null() {
        return Err(Error::invalid_parameter(
            "time_bucket_gapfill's width, start and finish cannot be NULL",
        ));
    }
    let first = crate::timeseries::bucket_of(Bucket::TimeBucket, &[step.clone(), start])?;
    let in_range = |b: &Value| -> Result<bool> {
        Ok(match b.sql_cmp(&finish)? {
            Some(Ordering::Less) => true,
            Some(Ordering::Equal) => g.finish_included,
            _ => false,
        })
    };
    // The grid, once: every group's buckets are the same.
    let mut grid = Vec::new();
    let mut b = first;
    while in_range(&b)? {
        if grid.len() >= GRID_MAX {
            return Err(Error::program_limit(format!(
                "time_bucket_gapfill would make more than {GRID_MAX} buckets a group"
            )));
        }
        let next = advance(&b, &step)?;
        grid.push(std::mem::replace(&mut b, next));
    }
    let mut input: Vec<Row> = Vec::new();
    for r in rows {
        input.push(r?);
    }
    let mut out: Vec<Row> = Vec::with_capacity(input.len().max(grid.len()));
    let mut at = 0;
    while at < input.len() {
        let end = at
            + input[at..]
                .iter()
                .position(|r| !same_group(r, &input[at], &g.keys))
                .unwrap_or(input.len() - at);
        group(&input[at..end], &grid, width, g, ctx, outer, &mut out)?;
        at = end;
    }
    Ok(Box::new(out.into_iter().map(Ok)))
}

/// The most buckets a group gets.
const GRID_MAX: usize = 10_000_000;

fn same_group(a: &Row, b: &Row, keys: &[usize]) -> bool {
    keys.iter().all(|&k| match (&a[k], &b[k]) {
        (Value::Null, Value::Null) => true,
        (x, y) => matches!(x.sql_cmp(y), Ok(Some(Ordering::Equal))),
    })
}

/// The bucket after `b`.
pub(crate) fn advance(b: &Value, step: &Value) -> Result<Value> {
    Ok(match (b, step) {
        (Value::Int(b), Value::Int(w)) => Value::Int(
            b.checked_add(*w)
                .ok_or_else(|| Error::out_of_range("bucket out of range"))?,
        ),
        (Value::Timestamp(t), Value::Interval(w)) => {
            Value::Timestamp(crate::datetime::ts_add(*t, *w)?)
        }
        (Value::TimestampTz(t), Value::Interval(w)) => {
            Value::TimestampTz(crate::datetime::tstz_add(*t, *w)?)
        }
        (Value::Date(d), Value::Interval(w)) => {
            let t = crate::datetime::ts_add(crate::datetime::date_to_ts(*d), *w)?;
            Value::Date(crate::datetime::ts_to_date(t))
        }
        (b, s) => {
            return Err(Error::internal(format!("a gap filling of {b} by {s}")));
        }
    })
}

/// A bucket as a number on its axis (for interpolating).
fn position(b: &Value) -> Option<f64> {
    match b {
        Value::Int(i) => Some(*i as f64),
        Value::Timestamp(t) | Value::TimestampTz(t) => Some(*t as f64),
        Value::Date(d) => Some(f64::from(*d)),
        _ => None,
    }
}

/// One group's rows (sorted by bucket) with the grid's missing buckets.
#[allow(clippy::too_many_arguments)]
fn group(
    rows: &[Row],
    grid: &[Value],
    width: usize,
    g: &GapFill,
    ctx: &Ctx<'_>,
    outer: Option<&Env<'_>>,
    out: &mut Vec<Row>,
) -> Result<()> {
    // The rows in bucket order, the grid's missing ones as None.
    let mut order: Vec<(Value, Option<&Row>)> = Vec::with_capacity(rows.len() + grid.len());
    let (mut i, mut j) = (0, 0);
    while i < rows.len() || j < grid.len() {
        let rb = rows.get(i).map(|r| &r[g.bucket]);
        let gb = grid.get(j);
        let take_row = match (rb, gb) {
            (Some(_), None) => true,
            (None, _) => false,
            // A NULL bucket after every other.
            (Some(Value::Null), Some(_)) => false,
            (Some(r), Some(b)) => match r.sql_cmp(b)? {
                Some(Ordering::Less) => true,
                Some(Ordering::Equal) => {
                    j += 1;
                    true
                }
                _ => false,
            },
        };
        if take_row {
            order.push((rows[i][g.bucket].clone(), Some(&rows[i])));
            i += 1;
        } else {
            order.push((grid[j].clone(), None));
            j += 1;
        }
    }
    // Each fill column's values on the group's own rows.
    let own: Vec<Vec<Option<Value>>> = g
        .fills
        .iter()
        .map(|f| {
            order
                .iter()
                .map(|(_, r)| r.map(|r| f.expr.eval(&env(r, ctx, outer))).transpose())
                .collect::<Result<Vec<_>>>()
        })
        .collect::<Result<_>>()?;
    let template = &rows[0];
    for (n, (b, row)) in order.iter().enumerate() {
        let mut r: Row = match row {
            Some(r) => {
                let mut r = (*r).clone();
                r.truncate(width);
                r
            }
            None => {
                let mut r = vec![Value::Null; width];
                for &k in &g.keys {
                    r[k] = template[k].clone();
                }
                r[g.bucket] = b.clone();
                r
            }
        };
        for (f, vals) in g.fills.iter().zip(&own) {
            r.push(match &vals[n] {
                Some(v) => v.clone(),
                None => match f.mode {
                    // The previous row's, filled or not.
                    FillMode::Locf => match out.last() {
                        Some(prev) if n > 0 => prev[r.len()].clone(),
                        _ => Value::Null,
                    },
                    FillMode::Interpolate => interpolate(&order, vals, n)?,
                },
            });
        }
        out.push(r);
    }
    Ok(())
}

/// The value at `order[n]` (a filled row) on the line between the
/// nearest own rows with a value before and after it.
fn interpolate(order: &[(Value, Option<&Row>)], vals: &[Option<Value>], n: usize) -> Result<Value> {
    let has = |k: &usize| vals[*k].as_ref().is_some_and(|v| !v.is_null());
    let (Some(p), Some(q)) = ((0..n).rev().find(has), (n + 1..order.len()).find(has)) else {
        return Ok(Value::Null);
    };
    let (Some(tp), Some(tq), Some(t)) = (
        position(&order[p].0),
        position(&order[q].0),
        position(&order[n].0),
    ) else {
        return Ok(Value::Null);
    };
    let (vp, vq) = (
        vals[p].as_ref().expect("has"),
        vals[q].as_ref().expect("has"),
    );
    let num = |v: &Value| -> Option<f64> {
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Real(f) => Some(f64::from(*f)),
            Value::Numeric(d) => Some(d.to_f64()),
            _ => None,
        }
    };
    let (Some(a), Some(b)) = (num(vp), num(vq)) else {
        return Ok(Value::Null);
    };
    let x = a + (b - a) * (t - tp) / (tq - tp);
    Ok(match vp {
        Value::Int(_) => Value::Int(x.round() as i64),
        Value::Real(_) => Value::Real(x as f32),
        Value::Numeric(_) => Value::Numeric(crate::decimal::Decimal::from_f64(x)?),
        _ => Value::Float(x),
    })
}
