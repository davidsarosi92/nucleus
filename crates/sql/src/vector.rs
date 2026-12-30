// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Vectorized execution (PLAN.md §M14.20 V2): operators that pass batches
//! of rows — a typed vector per column and a selection of the rows still
//! in play — instead of one row of values at a time.
//!
//! A *pipeline* runs a table scan and the filters and projections above it
//! a batch at a time; its batches go to a vectorized aggregate, or become
//! rows for the operators above.  Expressions are evaluated a batch per
//! call: typed kernels for the built-in types' arithmetic, comparisons and
//! logic, a value at a time for everything else (so nothing is refused,
//! only slower).  Aggregates are fed a batch per call through
//! [`GroupAccumulator`] — a capability; one without it is fed row by row.
//!
//! The result is the row-at-a-time executor's, errors included: an
//! evaluation that fails on a batch is run again a row at a time, which
//! yields the rows before the first failing one and then its error — or,
//! should the batch have failed where rows would not (an operand
//! evaluated that a row would have skipped), the batch's rows.  `AND` and
//! `OR` evaluate their right side only on the rows that need it, so this
//! is rare.  `batch_size = 0` turns the executor off (the test kit runs
//! both ways).

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::ast::{BinaryOp, UnaryOp};
use crate::catalog::Table;
use crate::encoding::OUT_OF_LINE;
use crate::enums::Labels;
use crate::error::{Error, Result};
use crate::exec::{Entries, Rows, env};
use crate::expr::{Ctx, Env, Expr};
use crate::ext::{Accumulator, AggRef, CallContext, GroupAccumulator};
use crate::kernels::{self, Arith, Cmp, FArith, MixState, Rhs};
use crate::members::{self, Members};
use crate::plan::{Access, Agg, JoinAlgo, JoinType, Plan};
use crate::types::{DataType, Row, Value};

/// The first batch of a pipeline: small, so a query that needs only its
/// first rows reads few ahead; each next one twice the last, up to
/// `batch_size`.
const FIRST_BATCH: usize = 64;

/// A column of a batch.  Positions outside the batch's selection hold
/// arbitrary values.
#[derive(Clone, Debug, PartialEq)]
pub enum Vector {
    /// The same value in every row.
    Const(Value),
    /// Integers, and which are `NULL` (`None`: none).
    Int(Vec<i64>, Option<Vec<bool>>),
    /// Doubles, and which are `NULL`.
    Float(Vec<f64>, Option<Vec<bool>>),
    /// Booleans, and which are `NULL`.
    Bool(Vec<bool>, Option<Vec<bool>>),
    /// Text: row `i`'s bytes `bytes[offsets[i]..offsets[i + 1]]` (UTF-8),
    /// and which are `NULL`.
    Text(Vec<u32>, Vec<u8>, Option<Vec<bool>>),
    /// `char(n)` values as stored (blank-padded), laid out as
    /// [`Vector::Text`]: compared without their trailing blanks.
    Char(Vec<u32>, Vec<u8>, Option<Vec<bool>>),
    /// Dates, times or timestamps as their integers (days or µs), and which
    /// are `NULL`.
    Time(TimeKind, Vec<i64>, Option<Vec<bool>>),
    /// Decimals at one scale: their mantissas (each within
    /// [`crate::decimal::MAX_DIGITS`] digits; a `NULL`'s 0), and which are
    /// `NULL`.
    Dec(u32, Mantissas, Option<Vec<bool>>),
    /// Any values.
    Values(Vec<Value>),
    /// Text or `char(n)` values by their codes in a dictionary (its
    /// entries a [`Vector::Text`] or [`Vector::Char`] without `NULL`s),
    /// and which are `NULL`: a column store's dictionary segment as it is
    /// stored.  Only between a scan and the filter that asked for it
    /// ([`DictFilter`]), which tests the entries rather than the rows.
    Dict(std::sync::Arc<Vector>, Vec<u32>, Option<Vec<bool>>),
}

/// A decimal vector's mantissas: 64-bit ones while each fits — as a column
/// segment stores them, so a cached column takes half the memory and a
/// scan reads half the bytes (§M14.20 W5) —, else 128-bit (a product's,
/// a sum's).  Read a row at a time widened ([`at`](Self::at)).
#[derive(Clone, Debug, PartialEq)]
pub enum Mantissas {
    /// Each fits 64 bits.
    Narrow(Vec<i64>),
    /// Any.
    Wide(Vec<i128>),
}

impl Mantissas {
    /// How many.
    pub fn len(&self) -> usize {
        match self {
            Mantissas::Narrow(d) => d.len(),
            Mantissas::Wide(d) => d.len(),
        }
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Row `i`'s.
    #[inline]
    pub fn at(&self, i: usize) -> i128 {
        match self {
            Mantissas::Narrow(d) => i128::from(d[i]),
            Mantissas::Wide(d) => d[i],
        }
    }

    /// Narrow when every one fits.
    pub fn of(wide: Vec<i128>) -> Self {
        if wide.iter().all(|&m| i64::try_from(m).is_ok()) {
            Mantissas::Narrow(wide.into_iter().map(|m| m as i64).collect())
        } else {
            Mantissas::Wide(wide)
        }
    }

    fn slice(&self, range: std::ops::Range<usize>) -> Self {
        match self {
            Mantissas::Narrow(d) => Mantissas::Narrow(d[range].to_vec()),
            Mantissas::Wide(d) => Mantissas::Wide(d[range].to_vec()),
        }
    }

    fn pick(&self, rows: &[u32]) -> Self {
        match self {
            Mantissas::Narrow(d) => {
                Mantissas::Narrow(rows.iter().map(|&i| d[i as usize]).collect())
            }
            Mantissas::Wide(d) => Mantissas::Wide(rows.iter().map(|&i| d[i as usize]).collect()),
        }
    }

    /// The first `len` as an operand, borrowed.
    fn rows(&self, len: usize) -> DecRows<'_> {
        match self {
            Mantissas::Narrow(d) => DecRows::Narrow(&d[..len]),
            Mantissas::Wide(d) => DecRows::Col(d[..len].into()),
        }
    }
}

/// Which kind of date / time a [`Vector::Time`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeKind {
    /// `date`.
    Date,
    /// `time`.
    Time,
    /// `timestamp`.
    Timestamp,
    /// `timestamptz`.
    TimestampTz,
}

impl TimeKind {
    pub(crate) fn of(v: &Value) -> Option<(TimeKind, i64)> {
        Some(match v {
            Value::Date(d) => (TimeKind::Date, i64::from(*d)),
            Value::Time(t) => (TimeKind::Time, *t),
            Value::Timestamp(t) => (TimeKind::Timestamp, *t),
            Value::TimestampTz(t) => (TimeKind::TimestampTz, *t),
            _ => return None,
        })
    }

    /// The value of this kind an integer stands for.
    pub(crate) fn value(self, x: i64) -> Value {
        match self {
            TimeKind::Date => Value::Date(x as i32),
            TimeKind::Time => Value::Time(x),
            TimeKind::Timestamp => Value::Timestamp(x),
            TimeKind::TimestampTz => Value::TimestampTz(x),
        }
    }
}

fn is_null_at(nulls: &Option<Vec<bool>>, i: usize) -> bool {
    nulls.as_ref().is_some_and(|n| n[i])
}

/// Which rows are `NULL` (`None`: none).
pub(crate) fn nulls_from(n: Vec<bool>) -> Option<Vec<bool>> {
    n.contains(&true).then_some(n)
}

impl Vector {
    /// Row `i`'s value.
    pub fn value(&self, i: usize) -> Value {
        match self {
            Vector::Const(v) => v.clone(),
            Vector::Int(d, n) if !is_null_at(n, i) => Value::Int(d[i]),
            Vector::Float(d, n) if !is_null_at(n, i) => Value::Float(d[i]),
            Vector::Bool(d, n) if !is_null_at(n, i) => Value::Bool(d[i]),
            Vector::Text(o, b, n) if !is_null_at(n, i) => Value::Text(
                String::from_utf8_lossy(&b[o[i] as usize..o[i + 1] as usize]).into_owned(),
            ),
            Vector::Char(o, b, n) if !is_null_at(n, i) => Value::Char(
                String::from_utf8_lossy(&b[o[i] as usize..o[i + 1] as usize]).into_owned(),
            ),
            Vector::Time(k, d, n) if !is_null_at(n, i) => k.value(d[i]),
            Vector::Dec(s, d, n) if !is_null_at(n, i) => {
                Value::Numeric(crate::decimal::Decimal::raw(d.at(i), *s))
            }
            Vector::Values(v) => v[i].clone(),
            Vector::Dict(d, c, n) if !is_null_at(n, i) => d.value(c[i] as usize),
            _ => Value::Null,
        }
    }

    /// Whether row `i` is `NULL`.
    pub fn is_null(&self, i: usize) -> bool {
        match self {
            Vector::Const(v) => v.is_null(),
            Vector::Int(_, n)
            | Vector::Float(_, n)
            | Vector::Bool(_, n)
            | Vector::Text(_, _, n)
            | Vector::Char(_, _, n)
            | Vector::Time(_, _, n)
            | Vector::Dec(_, _, n)
            | Vector::Dict(_, _, n) => is_null_at(n, i),
            Vector::Values(v) => v[i].is_null(),
        }
    }

    /// A [`Vector::Dict`]'s rows as text (or `char(n)`), the bytes of only
    /// the rows `sel` (the others empty, never read); `None` for any other
    /// vector.
    pub(crate) fn undict(&self, sel: &Sel) -> Option<Vector> {
        let Vector::Dict(d, codes, nulls) = self else {
            return None;
        };
        let (Vector::Text(eo, eb, _) | Vector::Char(eo, eb, _)) = &**d else {
            return None;
        };
        let mut offsets = vec![0u32; codes.len() + 1];
        let mut bytes = Vec::new();
        let mut at = 0;
        for i in sel.iter() {
            // (The rows before `i` not in play: empty.)
            for o in &mut offsets[at + 1..=i] {
                *o = bytes.len() as u32;
            }
            if !is_null_at(nulls, i) {
                let c = codes[i] as usize;
                bytes.extend_from_slice(&eb[eo[c] as usize..eo[c + 1] as usize]);
            }
            offsets[i + 1] = bytes.len() as u32;
            at = i + 1;
        }
        for o in &mut offsets[at + 1..] {
            *o = bytes.len() as u32;
        }
        Some(d.same_text(offsets, bytes, nulls.clone()))
    }

    /// Rows `range` of it, as a vector of their own.
    pub fn slice(&self, range: std::ops::Range<usize>) -> Vector {
        let nulls = |n: &Option<Vec<bool>>| {
            n.as_ref()
                .and_then(|n| nulls_from(n[range.clone()].to_vec()))
        };
        match self {
            Vector::Const(v) => Vector::Const(v.clone()),
            Vector::Int(d, n) => Vector::Int(d[range.clone()].to_vec(), nulls(n)),
            Vector::Float(d, n) => Vector::Float(d[range.clone()].to_vec(), nulls(n)),
            Vector::Bool(d, n) => Vector::Bool(d[range.clone()].to_vec(), nulls(n)),
            Vector::Time(k, d, n) => Vector::Time(*k, d[range.clone()].to_vec(), nulls(n)),
            Vector::Dec(s, d, n) => Vector::Dec(*s, d.slice(range.clone()), nulls(n)),
            Vector::Text(o, b, n) | Vector::Char(o, b, n) => {
                let (lo, hi) = (o[range.start] as usize, o[range.end] as usize);
                let offsets = o[range.start..=range.end]
                    .iter()
                    .map(|&x| x - lo as u32)
                    .collect();
                self.same_text(offsets, b[lo..hi].to_vec(), nulls(n))
            }
            Vector::Values(v) => Vector::Values(v[range].to_vec()),
            Vector::Dict(d, c, n) => Vector::Dict(d.clone(), c[range.clone()].to_vec(), nulls(n)),
        }
    }

    /// Rows `sel` of it, in order, as a vector of their own.
    pub fn gather(&self, sel: &Sel) -> Vector {
        let rows = match sel {
            Sel::All(n) => return self.slice(0..*n),
            Sel::Rows(r) => r,
        };
        let nulls = |n: &Option<Vec<bool>>| {
            n.as_ref()
                .and_then(|n| nulls_from(rows.iter().map(|&i| n[i as usize]).collect()))
        };
        fn pick<T: Copy>(d: &[T], rows: &[u32]) -> Vec<T> {
            rows.iter().map(|&i| d[i as usize]).collect()
        }
        match self {
            Vector::Const(v) => Vector::Const(v.clone()),
            Vector::Int(d, n) => Vector::Int(pick(d, rows), nulls(n)),
            Vector::Float(d, n) => Vector::Float(pick(d, rows), nulls(n)),
            Vector::Bool(d, n) => Vector::Bool(pick(d, rows), nulls(n)),
            Vector::Time(k, d, n) => Vector::Time(*k, pick(d, rows), nulls(n)),
            Vector::Dec(s, d, n) => Vector::Dec(*s, d.pick(rows), nulls(n)),
            Vector::Text(o, b, n) | Vector::Char(o, b, n) => {
                let mut offsets = Vec::with_capacity(rows.len() + 1);
                let mut bytes = Vec::new();
                offsets.push(0);
                for &i in rows {
                    let i = i as usize;
                    bytes.extend_from_slice(&b[o[i] as usize..o[i + 1] as usize]);
                    offsets.push(bytes.len() as u32);
                }
                self.same_text(offsets, bytes, nulls(n))
            }
            Vector::Values(v) => {
                Vector::Values(rows.iter().map(|&i| v[i as usize].clone()).collect())
            }
            Vector::Dict(d, c, n) => Vector::Dict(d.clone(), pick(c, rows), nulls(n)),
        }
    }

    /// Which rows are `NULL`, for a typed vector (`None`: none, or not
    /// typed).
    pub fn nulls(&self) -> Option<&[bool]> {
        match self {
            Vector::Int(_, n)
            | Vector::Float(_, n)
            | Vector::Bool(_, n)
            | Vector::Text(_, _, n)
            | Vector::Char(_, _, n)
            | Vector::Time(_, _, n)
            | Vector::Dec(_, _, n)
            | Vector::Dict(_, _, n) => n.as_deref(),
            _ => None,
        }
    }

    /// A text vector of the same kind as this one (`text` or `char(n)`).
    fn same_text(&self, offsets: Vec<u32>, bytes: Vec<u8>, nulls: Option<Vec<bool>>) -> Vector {
        match self {
            Vector::Char(..) => Vector::Char(offsets, bytes, nulls),
            _ => Vector::Text(offsets, bytes, nulls),
        }
    }

    /// `values` as a typed vector when they are all of one kind a vector
    /// types (or `NULL`).
    pub fn typed(values: Vec<Value>) -> Vector {
        let nulls = |values: &[Value]| nulls_from(values.iter().map(Value::is_null).collect());
        let all = |f: fn(&Value) -> bool| values.iter().all(|v| v.is_null() || f(v));
        match values.iter().find(|v| !v.is_null()) {
            Some(Value::Int(_)) if all(|v| matches!(v, Value::Int(_))) => {
                let data = values
                    .iter()
                    .map(|v| if let Value::Int(i) = v { *i } else { 0 })
                    .collect();
                Vector::Int(data, nulls(&values))
            }
            Some(Value::Float(_)) if all(|v| matches!(v, Value::Float(_))) => {
                let data = values
                    .iter()
                    .map(|v| if let Value::Float(f) = v { *f } else { 0.0 })
                    .collect();
                Vector::Float(data, nulls(&values))
            }
            Some(Value::Bool(_)) if all(|v| matches!(v, Value::Bool(_))) => {
                let data = values
                    .iter()
                    .map(|v| matches!(v, Value::Bool(true)))
                    .collect();
                Vector::Bool(data, nulls(&values))
            }
            Some(first @ (Value::Text(_) | Value::Char(_)))
                if values.iter().all(|v| {
                    v.is_null() || std::mem::discriminant(v) == std::mem::discriminant(first)
                }) =>
            {
                let char = matches!(first, Value::Char(_));
                let mut offsets = Vec::with_capacity(values.len() + 1);
                let mut bytes = Vec::new();
                offsets.push(0);
                for v in &values {
                    if let Value::Text(s) | Value::Char(s) = v {
                        bytes.extend_from_slice(s.as_bytes());
                    }
                    offsets.push(bytes.len() as u32);
                }
                if char {
                    Vector::Char(offsets, bytes, nulls(&values))
                } else {
                    Vector::Text(offsets, bytes, nulls(&values))
                }
            }
            Some(first) if TimeKind::of(first).is_some() => {
                let kind = TimeKind::of(first).expect("a time").0;
                if !values
                    .iter()
                    .all(|v| v.is_null() || TimeKind::of(v).is_some_and(|(k, _)| k == kind))
                {
                    return Vector::Values(values);
                }
                let data = values
                    .iter()
                    .map(|v| TimeKind::of(v).map_or(0, |(_, x)| x))
                    .collect();
                Vector::Time(kind, data, nulls(&values))
            }
            Some(Value::Numeric(first))
                if values.iter().all(|v| match v {
                    Value::Numeric(d) => d.scale() == first.scale(),
                    v => v.is_null(),
                }) =>
            {
                let data = values
                    .iter()
                    .map(|v| match v {
                        Value::Numeric(d) => d.mantissa(),
                        _ => 0,
                    })
                    .collect();
                Vector::Dec(first.scale(), Mantissas::of(data), nulls(&values))
            }
            _ => Vector::Values(values),
        }
    }
}

/// The rows of a batch in play.
#[derive(Clone, Debug, PartialEq)]
pub enum Sel {
    /// Rows `0..n`.
    All(usize),
    /// These rows, ascending.
    Rows(Vec<u32>),
}

impl Sel {
    /// How many.
    pub fn len(&self) -> usize {
        match self {
            Sel::All(n) => *n,
            Sel::Rows(r) => r.len(),
        }
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The `k`-th row in play.
    pub fn nth(&self, k: usize) -> usize {
        match self {
            Sel::All(_) => k,
            Sel::Rows(r) => r[k] as usize,
        }
    }

    /// The rows in play, ascending.
    pub fn iter(&self) -> SelIter<'_> {
        match self {
            Sel::All(n) => SelIter::All(0..*n),
            Sel::Rows(r) => SelIter::Rows(r.iter()),
        }
    }

    /// The rows of these for which `keep` holds.
    fn keep(&self, mut keep: impl FnMut(usize) -> bool) -> Sel {
        Sel::Rows(self.iter().filter(|&i| keep(i)).map(|i| i as u32).collect())
    }
}

/// [`Sel::iter`].
pub enum SelIter<'a> {
    /// A range.
    All(std::ops::Range<usize>),
    /// A list.
    Rows(std::slice::Iter<'a, u32>),
}

impl Iterator for SelIter<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            SelIter::All(r) => r.next(),
            SelIter::Rows(r) => r.next().map(|&i| i as usize),
        }
    }
}

/// Rows as columns: `len` positions, of which `sel` are in play.
#[derive(Clone, Debug)]
pub struct Batch {
    /// Positions.
    pub len: usize,
    /// A vector per column (a column nothing reads is a `NULL` constant).
    pub cols: Vec<Rc<Vector>>,
    /// The rows in play.
    pub sel: Sel,
}

impl Batch {
    /// Row `i` as values.
    pub fn row(&self, i: usize) -> Row {
        self.cols.iter().map(|c| c.value(i)).collect()
    }

    /// Row `i` with room for `spare` more values (a window's results: the
    /// row not grown again, a reallocation a row).
    pub fn row_spare(&self, i: usize, spare: usize) -> Row {
        let mut row = Vec::with_capacity(self.cols.len() + spare);
        row.extend(self.cols.iter().map(|c| c.value(i)));
        row
    }
}

/// What expressions are evaluated in besides the batch.
#[derive(Clone, Copy)]
struct Cx<'a> {
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
}

impl<'a> Cx<'a> {
    fn env(&self, row: &'a [Value]) -> Env<'a> {
        env(row, self.ctx, self.outer)
    }
}

// ------------------------------------------------------------ expressions

/// `e` over the rows `sel` of `b`.
fn eval(e: &Expr, b: &Batch, sel: &Sel, cx: Cx) -> Result<Rc<Vector>> {
    if sel.is_empty() {
        return Ok(Rc::new(Vector::Const(Value::Null)));
    }
    Ok(match e {
        // The plan's value is every worker's: its count bumped by all of
        // them a row at a time made each bump a cache miss (a containment
        // scan spent half its time there).  Copied once a batch instead.
        Expr::Literal(v) => Rc::new(Vector::Const(private(v))),
        Expr::Param(_) | Expr::Outer { .. } => Rc::new(Vector::Const(e.eval(&cx.env(&[]))?)),
        // An uncorrelated subquery runs once per statement (its rows
        // cached): its value is the same for every row — evaluated here,
        // with rows in play, as a row would evaluate it.
        Expr::Subquery(s)
            if !s.correlated
                && matches!(
                    s.kind,
                    crate::expr::SubKind::Scalar
                        | crate::expr::SubKind::Exists
                        | crate::expr::SubKind::Array
                ) =>
        {
            Rc::new(Vector::Const(e.eval(&cx.env(&[]))?))
        }
        // An uncorrelated `IN (subquery)`: its rows (run once) as a list.
        Expr::Subquery(s) if !s.correlated && matches!(s.kind, crate::expr::SubKind::In(..)) => {
            let crate::expr::SubKind::In(operand, negated) = &s.kind else {
                unreachable!("matched above")
            };
            let rows = crate::expr::uncorrelated_rows(s, &cx.env(&[]))?;
            let x = eval(operand, b, sel, cx)?;
            let over = |m: &Members| m.over(&x, *negated, b.len, sel);
            Rc::new(cx.ctx.members.rows(s.id, &rows, over)??)
        }
        Expr::Column(i) => b
            .cols
            .get(*i)
            .cloned()
            .ok_or_else(|| Error::internal("column out of range"))?,
        Expr::Binary(op @ (BinaryOp::And | BinaryOp::Or), l, r) => {
            Rc::new(logic(*op == BinaryOp::And, l, r, b, sel, cx)?)
        }
        Expr::Binary(op, l, r) => {
            let (x, y) = (eval(l, b, sel, cx)?, eval(r, b, sel, cx)?);
            // Of constants, a constant: computed once, not per row.
            if let (Vector::Const(a), Vector::Const(c)) = (&*x, &*y) {
                return Ok(Rc::new(Vector::Const(crate::expr::binary(
                    *op,
                    a.clone(),
                    c.clone(),
                )?)));
            }
            Rc::new(binary(*op, &x, &y, b.len, sel)?)
        }
        Expr::Unary(op, x) => {
            let x = eval(x, b, sel, cx)?;
            Rc::new(unary(*op, &x, b.len, sel)?)
        }
        Expr::IsNull(x, negated) => {
            let x = eval(x, b, sel, cx)?;
            let mut out = vec![false; b.len];
            for i in sel.iter() {
                out[i] = x.is_null(i) != *negated;
            }
            Rc::new(Vector::Bool(out, None))
        }
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive: false,
        } if matches!(&**pattern, Expr::Literal(Value::Text(_))) => {
            let x = eval(expr, b, sel, cx)?;
            let Expr::Literal(Value::Text(p)) = &**pattern else {
                unreachable!("matched above")
            };
            // A char(n) matches as stored, blanks included (as a row does).
            match (&*x, like_shape(p)) {
                (Vector::Text(o, bytes, n) | Vector::Char(o, bytes, n), Some(shape)) => {
                    let mut out = vec![false; b.len];
                    match shape {
                        LikeShape::Whole(needle) => {
                            kernels::eq_bytes(o, bytes, needle.as_bytes(), &mut out)
                        }
                        LikeShape::At(needle, a) => {
                            kernels::like_bytes(o, bytes, needle.as_bytes(), a, &mut out)
                        }
                        LikeShape::Parts(parts) => {
                            let parts: Vec<&[u8]> = parts.iter().map(|p| p.as_bytes()).collect();
                            kernels::like_parts(o, bytes, &parts, &mut out)
                        }
                    }
                    if *negated {
                        out.iter_mut().for_each(|v| *v = !*v);
                    }
                    Rc::new(Vector::Bool(out, n.clone()))
                }
                _ => by_rows(e, b, sel, cx)?,
            }
        }
        Expr::InList(x, list, negated) => {
            let x = eval(x, b, sel, cx)?;
            if list.len() > members::SCAN && members::all_given(list) {
                let items = || Ok(Some(crate::expr::eval_all(list, &cx.env(&[]))?));
                let over = |m: &Members| m.over(&x, *negated, b.len, sel);
                return Ok(Rc::new(cx.ctx.members.list(list.id(), items, over)??));
            }
            let items = list
                .iter()
                .map(|item| eval(item, b, sel, cx))
                .collect::<Result<Vec<_>>>()?;
            Rc::new(in_list(&x, &items, *negated, b.len, sel)?)
        }
        Expr::Cast(x, ty) => {
            let x = eval(x, b, sel, cx)?;
            if let Vector::Const(v) = &*x {
                return Ok(Rc::new(Vector::Const(crate::enums::cast(
                    cx.ctx.txn,
                    v.clone(),
                    *ty,
                )?)));
            }
            // Integers to an integer type: the same vector when every row
            // taken fits the type (else the first that does not fails as
            // its own cast does) — not a value at a time (§M14.33 R3).
            if let (Vector::Int(xs, nulls), Some((lo, hi))) = (&*x, ty.int_range()) {
                if let Some(i) = sel
                    .iter()
                    .find(|&i| !is_null_at(nulls, i) && !(lo..=hi).contains(&xs[i]))
                {
                    crate::enums::cast(cx.ctx.txn, Value::Int(xs[i]), *ty)?;
                    return Err(Error::internal("an integer out of its type's range cast"));
                }
                return Ok(x);
            }
            // Integers to an integer type: the same vector when every row
            // taken fits the type (else the first that does not fails as
            // its own cast does) — not a value at a time (§M14.33 R3).
            if let (Vector::Int(xs, nulls), Some((lo, hi))) = (&*x, ty.int_range()) {
                if let Some(i) = sel
                    .iter()
                    .find(|&i| !is_null_at(nulls, i) && !(lo..=hi).contains(&xs[i]))
                {
                    crate::enums::cast(cx.ctx.txn, Value::Int(xs[i]), *ty)?;
                    return Err(Error::internal("an integer out of its type's range cast"));
                }
                return Ok(x);
            }
            each(b.len, sel, |i| {
                crate::enums::cast(cx.ctx.txn, x.value(i), *ty)
            })?
        }
        Expr::Call(f, args) => {
            let args = args
                .iter()
                .map(|a| eval(a, b, sel, cx))
                .collect::<Result<Vec<_>>>()?;
            let call = CallContext::new(cx.ctx.txn, cx.ctx.registry);
            // An immutable call of constants is a constant.
            if f.volatility() == crate::ext::Volatility::Immutable
                && let Some(vals) = args
                    .iter()
                    .map(|a| match &**a {
                        Vector::Const(v) => Some(v.clone()),
                        _ => None,
                    })
                    .collect::<Option<Vec<Value>>>()
            {
                return Ok(Rc::new(Vector::Const(
                    if f.strict() && vals.iter().any(Value::is_null) {
                        Value::Null
                    } else {
                        f.call(&call, &vals)?
                    },
                )));
            }
            // The function's batch kernel, when it has one for these.
            let refs: Vec<&Vector> = args.iter().map(|a| &**a).collect();
            if let Some(v) = f.call_batch(&call, &refs, b.len, sel) {
                return Ok(Rc::new(v?));
            }
            let mut vals = Vec::with_capacity(args.len());
            each(b.len, sel, |i| {
                vals.clear();
                vals.extend(args.iter().map(|a| a.value(i)));
                if f.strict() && vals.iter().any(Value::is_null) {
                    Ok(Value::Null)
                } else {
                    f.call(&call, &vals)
                }
            })?
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => Rc::new(case(
            operand.as_deref(),
            whens,
            otherwise.as_deref(),
            b,
            sel,
            cx,
        )?),
        // `x = ANY (array)`, `x <> ALL (array)` of an array the same for
        // every row: looked up in it (gh #88).
        Expr::AnyAll {
            left,
            op,
            right,
            all,
        } if crate::expr::membership(*op, *all).is_some() && members::same_for_all(right) => {
            let negated = crate::expr::membership(*op, *all).expect("matched above");
            let x = eval(left, b, sel, cx)?;
            let over = |m: &Members| m.over(&x, negated, b.len, sel);
            let items = || members::items_of(right.eval(&cx.env(&[]))?);
            Rc::new(cx.ctx.members.list(right.id(), items, over)??)
        }
        // A constant (`ARRAY[0.5, 0.95]`, say): evaluated once, not per row.
        _ if crate::optimizer::constant(e) => Rc::new(Vector::Const(e.eval(&cx.env(&[]))?)),
        // The rest a row at a time.
        _ => by_rows(e, b, sel, cx)?,
    })
}

/// `e` a row at a time over the rows `sel` of `b`, each row holding only
/// the columns `e` reads (the others `NULL`: a long text it does not read
/// is not copied).
#[inline(never)]
fn by_rows(e: &Expr, b: &Batch, sel: &Sel, cx: Cx) -> Result<Rc<Vector>> {
    let reads: Vec<usize> = e
        .reads()
        .into_iter()
        .filter(|&c| c < b.cols.len())
        .collect();
    let mut row = vec![Value::Null; b.cols.len()];
    each(b.len, sel, |i| {
        for &c in &reads {
            row[c] = b.cols[c].value(i);
        }
        e.eval(&cx.env(&row))
    })
}

/// `CASE` over the rows `sel` of `b`: each `WHEN` evaluated over the rows
/// no earlier one took, its `THEN` over the rows it takes, `ELSE` over
/// the rest — what a row evaluates, and no more.
#[inline(never)]
fn case(
    operand: Option<&Expr>,
    whens: &[(Expr, Expr)],
    otherwise: Option<&Expr>,
    b: &Batch,
    sel: &Sel,
    cx: Cx,
) -> Result<Vector> {
    let operand = operand.map(|o| eval(o, b, sel, cx)).transpose()?;
    let mut out = vec![Value::Null; b.len];
    let mut rest = sel.clone();
    for (when, then) in whens {
        if rest.is_empty() {
            break;
        }
        let w = eval(when, b, &rest, cx)?;
        let hit = match &operand {
            Some(x) => {
                let mut hit = vec![false; b.len];
                for i in rest.iter() {
                    hit[i] = x.value(i).sql_eq(&w.value(i))? == Some(true);
                }
                hit
            }
            None => truths(&w, b.len, &rest)?
                .into_iter()
                .map(|t| t == 1)
                .collect(),
        };
        let taken = rest.keep(|i| hit[i]);
        if !taken.is_empty() {
            let v = eval(then, b, &taken, cx)?;
            for i in taken.iter() {
                out[i] = v.value(i);
            }
            rest = rest.keep(|i| !hit[i]);
        }
    }
    if let Some(o) = otherwise
        && !rest.is_empty()
    {
        let v = eval(o, b, &rest, cx)?;
        for i in rest.iter() {
            out[i] = v.value(i);
        }
    }
    Ok(Vector::typed(out))
}

/// How a kernel matches a `LIKE` pattern.
enum LikeShape<'p> {
    /// No wildcard: the whole string.
    Whole(&'p str),
    /// `%` only at an end, or both.
    At(&'p str, kernels::Anchor),
    /// `%` within too: the text between them.
    Parts(Vec<&'p str>),
}

/// The kernel for a `LIKE` pattern — for patterns whose only wildcard is
/// `%`, with no escapes.
fn like_shape(p: &str) -> Option<LikeShape<'_>> {
    if p.contains(['_', '\\']) {
        return None;
    }
    let lead = p.starts_with('%');
    let trail = p.len() > 1 && p.ends_with('%') || (p == "%");
    let inner = p.trim_matches('%');
    if inner.contains('%') {
        return Some(LikeShape::Parts(p.split('%').collect()));
    }
    Some(match (lead, trail) {
        (false, false) => LikeShape::Whole(inner),
        (false, true) => LikeShape::At(inner, kernels::Anchor::Prefix),
        (true, false) => LikeShape::At(inner, kernels::Anchor::Suffix),
        (true, true) => LikeShape::At(inner, kernels::Anchor::Contains),
    })
}

/// A vector of `f(i)` over the rows `sel` (typed when it can be).
/// `v`, its shared bytes copied: a value of this thread's own.
fn private(v: &Value) -> Value {
    match v {
        Value::Ext(t, b) => Value::Ext(*t, std::sync::Arc::from(&b[..])),
        Value::Bytea(b) => Value::Bytea(std::sync::Arc::from(&b[..])),
        v => v.clone(),
    }
}

fn each(len: usize, sel: &Sel, mut f: impl FnMut(usize) -> Result<Value>) -> Result<Rc<Vector>> {
    let mut out = vec![Value::Null; len];
    for i in sel.iter() {
        out[i] = f(i)?;
    }
    Ok(Rc::new(Vector::typed(out)))
}

/// Three-valued truth per row: 0 false, 1 true, 2 `NULL`.
fn truths(v: &Vector, len: usize, sel: &Sel) -> Result<Vec<u8>> {
    let mut out = vec![2u8; len];
    match v {
        Vector::Bool(d, n) => {
            for i in sel.iter() {
                if !is_null_at(n, i) {
                    out[i] = u8::from(d[i]);
                }
            }
        }
        _ => {
            for i in sel.iter() {
                out[i] = match v.value(i).truth()? {
                    None => 2,
                    Some(t) => u8::from(t),
                };
            }
        }
    }
    Ok(out)
}

/// `l AND r` / `l OR r`, the right side evaluated only where the left one
/// does not decide (as a row does).
fn logic(and: bool, l: &Expr, r: &Expr, b: &Batch, sel: &Sel, cx: Cx) -> Result<Vector> {
    let decides = u8::from(!and); // AND: false decides; OR: true
    let x = truths(&*eval(l, b, sel, cx)?, b.len, sel)?;
    let rest = sel.keep(|i| x[i] != decides);
    let y = truths(&*eval(r, b, &rest, cx)?, b.len, &rest)?;
    let mut data = vec![false; b.len];
    let mut nulls = vec![false; b.len];
    for i in sel.iter() {
        let t = if x[i] == decides || y[i] == decides {
            decides
        } else if x[i] == 2 || y[i] == 2 {
            2
        } else {
            1 - decides
        };
        data[i] = t == 1;
        nulls[i] = t == 2;
    }
    Ok(Vector::Bool(data, nulls.contains(&true).then_some(nulls)))
}

fn is_cmp(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Eq | NotEq | Lt | LtEq | Gt | GtEq)
}

/// The kernels' comparison for `op`.
fn cmp_of(op: BinaryOp) -> Cmp {
    match op {
        BinaryOp::Eq => Cmp::Eq,
        BinaryOp::NotEq => Cmp::Ne,
        BinaryOp::Lt => Cmp::Lt,
        BinaryOp::LtEq => Cmp::Le,
        BinaryOp::Gt => Cmp::Gt,
        _ => Cmp::Ge,
    }
}

/// `x op y` as `y op' x`.
fn flipped(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        op => op,
    }
}

/// The rows where either side is `NULL`.
fn either_null(a: Option<&[bool]>, b: Option<&[bool]>, len: usize) -> Option<Vec<bool>> {
    match (a, b) {
        (None, None) => None,
        (Some(n), None) | (None, Some(n)) => Some(n[..len].to_vec()),
        (Some(a), Some(b)) => nulls_from(a.iter().zip(b).map(|(x, y)| x | y).collect()),
    }
}

/// An integer operand: its column (a constant spread over `len`) and its
/// `NULL`s; `None` for anything else.
fn int_col(v: &Vector, len: usize) -> Option<(std::borrow::Cow<'_, [i64]>, Option<&[bool]>)> {
    match v {
        Vector::Int(d, n) => Some((d[..len].into(), n.as_deref())),
        Vector::Const(Value::Int(i)) => Some((vec![*i; len].into(), None)),
        _ => None,
    }
}

fn int_rhs(v: &Vector) -> Option<(Rhs<'_, i64>, Option<&[bool]>)> {
    match v {
        Vector::Int(d, n) => Some((Rhs::Col(d), n.as_deref())),
        Vector::Const(Value::Int(i)) => Some((Rhs::Const(*i), None)),
        _ => None,
    }
}

/// A double operand (an integer widened, as a row widens it against a
/// double).
fn float_col(v: &Vector, len: usize) -> Option<(std::borrow::Cow<'_, [f64]>, Option<&[bool]>)> {
    match v {
        Vector::Float(d, n) => Some((d[..len].into(), n.as_deref())),
        Vector::Int(d, n) => Some((d[..len].iter().map(|&i| i as f64).collect(), n.as_deref())),
        Vector::Const(Value::Float(f)) => Some((vec![*f; len].into(), None)),
        Vector::Const(Value::Int(i)) => Some((vec![*i as f64; len].into(), None)),
        _ => None,
    }
}

/// `x op y` over the rows `sel`.
fn binary(op: BinaryOp, x: &Vector, y: &Vector, len: usize, sel: &Sel) -> Result<Vector> {
    use BinaryOp::*;
    let arith = matches!(op, Add | Sub | Mul | Div | Mod);
    if arith || is_cmp(op) {
        if let (Some(a), Some(b)) = (int_col(x, len), int_rhs(y)) {
            return int_kernel(op, a, b, len, sel);
        }
        let float_like =
            |v: &Vector| matches!(v, Vector::Float(..) | Vector::Const(Value::Float(_)));
        if (float_like(x) || float_like(y))
            && let (Some(a), Some(b)) = (float_col(x, len), float_col(y, len))
        {
            return float_kernel(op, a, b, len, sel);
        }
        let dec_like = |v: &Vector| matches!(v, Vector::Dec(..) | Vector::Const(Value::Numeric(_)));
        if (dec_like(x) || dec_like(y))
            && let (Some(a), Some(b)) = (dec_operand(x, len), dec_operand(y, len))
            && let Some(v) = dec_kernel(op, a, b, len, sel)?
        {
            return Ok(v);
        }
    }
    if is_cmp(op) {
        if let Some(v) = cmp_text(op, x, y, len)? {
            return Ok(v);
        }
        if let Some(v) = cmp_text(flipped(op), y, x, len)? {
            return Ok(v);
        }
        if let Some(v) = cmp_time(op, x, y, len) {
            return Ok(v);
        }
        if let Some(v) = cmp_time(flipped(op), y, x, len) {
            return Ok(v);
        }
    }
    let out = each(len, sel, |i| {
        crate::expr::binary(op, x.value(i), y.value(i))
    })?;
    Ok(Rc::try_unwrap(out).unwrap_or_else(|v| (*v).clone()))
}

fn int_kernel(
    op: BinaryOp,
    (a, an): (std::borrow::Cow<[i64]>, Option<&[bool]>),
    (b, bn): (Rhs<i64>, Option<&[bool]>),
    len: usize,
    sel: &Sel,
) -> Result<Vector> {
    use BinaryOp::*;
    let nulls = either_null(an, bn, len);
    let null = |i: usize| nulls.as_ref().is_some_and(|n| n[i]);
    if is_cmp(op) {
        let mut out = vec![false; len];
        kernels::cmp_i64(cmp_of(op), &a, b, &mut out);
        return Ok(Vector::Bool(out, nulls));
    }
    let mut out = vec![0i64; len];
    let over = |_| Error::out_of_range("bigint out of range");
    match op {
        Add | Sub | Mul => {
            let k = match op {
                Add => Arith::Add,
                Sub => Arith::Sub,
                _ => Arith::Mul,
            };
            let mut overflow = vec![false; len];
            kernels::arith_i64(k, &a, b, &mut out, &mut overflow);
            if let Some(i) = sel.iter().find(|&i| overflow[i] && !null(i)) {
                return Err(over(i));
            }
        }
        _ => {
            for i in sel.iter().filter(|&i| !null(i)) {
                let (x, y) = (
                    a[i],
                    match b {
                        Rhs::Col(b) => b[i],
                        Rhs::Const(c) => c,
                    },
                );
                if y == 0 {
                    return Err(Error::division_by_zero("division by zero"));
                }
                out[i] = match op {
                    Div => x.checked_div(y).ok_or_else(|| over(i))?,
                    _ => x.checked_rem(y).unwrap_or(0),
                };
            }
        }
    }
    Ok(Vector::Int(out, nulls))
}

fn float_kernel(
    op: BinaryOp,
    (a, an): (std::borrow::Cow<[f64]>, Option<&[bool]>),
    (b, bn): (std::borrow::Cow<[f64]>, Option<&[bool]>),
    len: usize,
    sel: &Sel,
) -> Result<Vector> {
    use BinaryOp::*;
    let nulls = either_null(an, bn, len);
    let null = |i: usize| nulls.as_ref().is_some_and(|n| n[i]);
    if is_cmp(op) {
        let mut out = vec![false; len];
        kernels::cmp_f64(cmp_of(op), &a, Rhs::Col(&b), &mut out);
        return Ok(Vector::Bool(out, nulls));
    }
    let mut out = vec![0f64; len];
    match op {
        Add => kernels::arith_f64(FArith::Add, &a, Rhs::Col(&b), &mut out),
        Sub => kernels::arith_f64(FArith::Sub, &a, Rhs::Col(&b), &mut out),
        Mul => kernels::arith_f64(FArith::Mul, &a, Rhs::Col(&b), &mut out),
        Div => kernels::arith_f64(FArith::Div, &a, Rhs::Col(&b), &mut out),
        _ => {
            for i in sel.iter() {
                out[i] = a[i] % b[i];
            }
        }
    }
    // What a row would refuse, on the rows in play.
    for i in sel.iter().filter(|&i| !null(i)) {
        let (x, y, r) = (a[i], b[i], out[i]);
        if matches!(op, Div | Mod) && y == 0.0 {
            return Err(Error::division_by_zero("division by zero"));
        }
        crate::expr::check_float(
            op,
            r.is_infinite(),
            r == 0.0,
            [x.is_infinite(), y.is_infinite()],
            [x == 0.0, y == 0.0],
        )?;
    }
    Ok(Vector::Float(out, nulls))
}

/// A decimal operand's mantissas: a row's each (128-bit, or 64-bit read
/// widened — a narrow column's or an integer column's, not copied), or one
/// for all.
enum DecRows<'a> {
    Col(std::borrow::Cow<'a, [i128]>),
    Narrow(&'a [i64]),
    One(i128),
}

impl<'a> DecRows<'a> {
    #[inline]
    fn at(&self, i: usize) -> i128 {
        match self {
            DecRows::Col(d) => d[i],
            DecRows::Narrow(d) => i128::from(d[i]),
            DecRows::One(m) => *m,
        }
    }

    /// Each mantissa times `f` (raised to a larger scale), and whether that
    /// overflowed, by row (`None`: no row did).  Times 1, as they are.
    fn raised(self, f: i128, len: usize) -> (DecRows<'a>, Option<Vec<bool>>) {
        if f == 1 {
            return (self, None);
        }
        let column = |m: &mut dyn Iterator<Item = i128>| {
            let mut over = vec![false; len];
            let out = m
                .zip(&mut over)
                .map(|(m, o)| {
                    m.checked_mul(f).unwrap_or_else(|| {
                        *o = true;
                        0
                    })
                })
                .collect::<Vec<_>>();
            let over = over.contains(&true).then_some(over);
            (DecRows::Col(out.into()), over)
        };
        match self {
            DecRows::One(m) => match m.checked_mul(f) {
                Some(r) => (DecRows::One(r), None),
                None => (DecRows::One(0), Some(vec![true; len])),
            },
            DecRows::Col(d) => column(&mut d[..len].iter().copied()),
            DecRows::Narrow(d) => column(&mut d[..len].iter().map(|&m| i128::from(m))),
        }
    }
}

/// A decimal operand: its mantissas, their scale, and its `NULL`s — an
/// integer a decimal of scale 0, as a row widens it ([`Decimal::from_i64`]);
/// `None` for anything else.
///
/// [`Decimal::from_i64`]: crate::decimal::Decimal::from_i64
fn dec_operand(v: &Vector, len: usize) -> Option<(DecRows<'_>, u32, Option<&[bool]>)> {
    match v {
        Vector::Dec(s, d, n) => Some((d.rows(len), *s, n.as_deref())),
        Vector::Int(d, n) => Some((DecRows::Narrow(&d[..len]), 0, n.as_deref())),
        Vector::Const(Value::Numeric(d)) => Some((DecRows::One(d.mantissa()), d.scale(), None)),
        Vector::Const(Value::Int(i)) => Some((DecRows::One(i128::from(*i)), 0, None)),
        _ => None,
    }
}

/// `x op y` on decimals, as [`crate::decimal::Decimal`] computes it a row
/// at a time: `+` and `-` at the larger scale (raising the other side
/// first), `*` at the sum of the scales, a result past the digits a
/// decimal may have an error on a row in play; a comparison at the larger
/// scale.  `None`: not one it computes (`/`, `%`, or a comparison whose
/// raising overflows — the digits compare then).
fn dec_kernel(
    op: BinaryOp,
    (a, sa, an): (DecRows, u32, Option<&[bool]>),
    (b, sb, bn): (DecRows, u32, Option<&[bool]>),
    len: usize,
    sel: &Sel,
) -> Result<Option<Vector>> {
    use crate::decimal::{LIMIT, MAX_DIGITS, overflow, pow10};
    use BinaryOp::*;
    if !matches!(op, Add | Sub | Mul) && !is_cmp(op) {
        return Ok(None);
    }
    let nulls = either_null(an, bn, len);
    let live = |i: usize| !nulls.as_ref().is_some_and(|n| n[i]);
    let fits = |r: Option<i128>| r.filter(|r| r.unsigned_abs() <= LIMIT);
    if op == Mul {
        let s = sa + sb;
        let mut out = vec![0i128; len];
        let mut over = false;
        for (i, o) in out.iter_mut().enumerate() {
            match fits(a.at(i).checked_mul(b.at(i))) {
                Some(r) => *o = r,
                None => over = true,
            }
        }
        let past = |i: usize| s > MAX_DIGITS || fits(a.at(i).checked_mul(b.at(i))).is_none();
        if (over || s > MAX_DIGITS) && sel.iter().any(|i| live(i) && past(i)) {
            return Err(overflow());
        }
        return Ok(Some(Vector::Dec(
            s.min(MAX_DIGITS),
            Mantissas::Wide(out),
            nulls,
        )));
    }
    // At the larger scale (at most `MAX_DIGITS`: a power of ten that fits).
    let s = sa.max(sb);
    let up = |d: u32| pow10(s - d).expect("within the digits");
    let (a, a_over) = a.raised(up(sa), len);
    let (b, b_over) = b.raised(up(sb), len);
    let raised_over =
        |i: usize| a_over.as_ref().is_some_and(|o| o[i]) || b_over.as_ref().is_some_and(|o| o[i]);
    let any_over = a_over.is_some() || b_over.is_some();
    if is_cmp(op) {
        if any_over && sel.iter().any(|i| live(i) && raised_over(i)) {
            return Ok(None);
        }
        // A narrow column against a constant that fits it: compared as
        // 64-bit integers, by the integers' kernel.
        let narrow = match (&a, &b) {
            (DecRows::Narrow(d), DecRows::One(m)) => Some((*d, *m, op)),
            (DecRows::One(m), DecRows::Narrow(d)) => Some((*d, *m, flipped(op))),
            _ => None,
        };
        if let Some((d, m, op)) = narrow
            && let Ok(m) = i64::try_from(m)
        {
            let mut out = vec![false; len];
            kernels::cmp_i64(cmp_of(op), &d[..len], Rhs::Const(m), &mut out);
            return Ok(Some(Vector::Bool(out, nulls)));
        }
        let want = |o: std::cmp::Ordering| match op {
            Eq => o.is_eq(),
            NotEq => o.is_ne(),
            Lt => o.is_lt(),
            LtEq => o.is_le(),
            Gt => o.is_gt(),
            _ => o.is_ge(),
        };
        let out = (0..len).map(|i| want(a.at(i).cmp(&b.at(i)))).collect();
        return Ok(Some(Vector::Bool(out, nulls)));
    }
    let mut out = vec![0i128; len];
    let mut over = any_over;
    for (i, o) in out.iter_mut().enumerate() {
        let r = if op == Add {
            a.at(i).checked_add(b.at(i))
        } else {
            a.at(i).checked_sub(b.at(i))
        };
        match fits(r) {
            Some(r) => *o = r,
            None => over = true,
        }
    }
    if over {
        let past = |i: usize| {
            raised_over(i)
                || fits(if op == Add {
                    a.at(i).checked_add(b.at(i))
                } else {
                    a.at(i).checked_sub(b.at(i))
                })
                .is_none()
        };
        if sel.iter().any(|i| live(i) && past(i)) {
            return Err(overflow());
        }
    }
    Ok(Some(Vector::Dec(s, Mantissas::Wide(out), nulls)))
}

/// A text or `char(n)` vector's layout, and whether it is `char(n)` (its
/// rows compared without their trailing blanks).
pub(crate) fn text_view(v: &Vector) -> Option<(&[u32], &[u8], &Option<Vec<bool>>, bool)> {
    match v {
        Vector::Text(o, b, n) => Some((o, b, n, false)),
        Vector::Char(o, b, n) => Some((o, b, n, true)),
        _ => None,
    }
}

/// A text or `char(n)` constant's bytes as a comparison sees them.
fn text_const(v: &Value) -> Option<&[u8]> {
    match v {
        Value::Text(s) => Some(s.as_bytes()),
        Value::Char(s) => Some(crate::types::unpadded(s).as_bytes()),
        _ => None,
    }
}

/// Row `i` of a text layout, a `char(n)`'s without its trailing blanks.
pub(crate) fn text_at<'b>(o: &[u32], b: &'b [u8], char: bool, i: usize) -> &'b [u8] {
    let s = &b[o[i] as usize..o[i + 1] as usize];
    if char {
        let end = s.iter().rposition(|&c| c != b' ').map_or(0, |p| p + 1);
        &s[..end]
    } else {
        s
    }
}

/// `x op y` for a text or `char(n)` vector `x` and text `y` (a vector or a
/// constant) — a `char(n)` side without its trailing blanks, as a row
/// compares it.
fn cmp_text(op: BinaryOp, x: &Vector, y: &Vector, len: usize) -> Result<Option<Vector>> {
    let Some((o, b, xn, xc)) = text_view(x) else {
        return Ok(None);
    };
    let mut out = vec![false; len];
    let k = cmp_of(op);
    let nulls = match y {
        Vector::Const(c) if text_const(c).is_some() => {
            let c = text_const(c).expect("text");
            if !xc && matches!(op, BinaryOp::Eq | BinaryOp::NotEq) {
                kernels::eq_bytes(o, b, c, &mut out);
                if op == BinaryOp::NotEq {
                    out.iter_mut().for_each(|v| *v = !*v);
                }
            } else {
                for (i, v) in out.iter_mut().enumerate() {
                    *v = cmp_holds(k, text_at(o, b, xc, i).cmp(c));
                }
            }
            xn.clone()
        }
        y => {
            let Some((p, c, yn, yc)) = text_view(y) else {
                return Ok(None);
            };
            for (i, v) in out.iter_mut().enumerate() {
                *v = cmp_holds(k, text_at(o, b, xc, i).cmp(text_at(p, c, yc, i)));
            }
            either_null(xn.as_deref(), yn.as_deref(), len)
        }
    };
    Ok(Some(Vector::Bool(out, nulls)))
}

/// `x [NOT] IN (consts)` by a kernel — a text or integer vector, and
/// values of its kind, none `NULL` (a `NULL` item makes a miss `NULL`) —
/// the values in a hash set when there are many; `None` when it cannot.
fn in_consts(
    x: &Vector,
    consts: &[&Value],
    negated: bool,
    len: usize,
    sel: &Sel,
) -> Option<Vector> {
    /// More items than this are looked up in a hash set.
    const SCAN: usize = 8;
    if consts.iter().any(|c| c.is_null()) {
        return None;
    }
    // An empty subquery's: false (`NOT IN`: true) for every row, NULLs too.
    if consts.is_empty() {
        return Some(Vector::Bool(vec![negated; len], None));
    }
    let mut out = vec![false; len];
    let nulls = if let Some((o, b, n, char)) = text_view(x) {
        let needles: Vec<&[u8]> = consts
            .iter()
            .map(|c| text_const(c))
            .collect::<Option<_>>()?;
        if needles.len() > SCAN {
            let set: std::collections::HashSet<&[u8], crate::fasthash::FastBuild> =
                needles.into_iter().collect();
            for i in sel.iter() {
                out[i] = set.contains(text_at(o, b, char, i));
            }
        } else {
            for i in sel.iter() {
                out[i] = needles.contains(&text_at(o, b, char, i));
            }
        }
        n.clone()
    } else if let Vector::Int(d, n) = x {
        let ints: Vec<i64> = consts
            .iter()
            .map(|c| {
                if let Value::Int(i) = c {
                    Some(*i)
                } else {
                    None
                }
            })
            .collect::<Option<_>>()?;
        if ints.len() > SCAN {
            let set: std::collections::HashSet<i64, crate::fasthash::FastBuild> =
                ints.into_iter().collect();
            for i in sel.iter() {
                out[i] = set.contains(&d[i]);
            }
        } else {
            for i in sel.iter() {
                out[i] = ints.contains(&d[i]);
            }
        }
        n.clone()
    } else {
        return None;
    };
    if negated {
        out.iter_mut().for_each(|v| *v = !*v);
    }
    Some(Vector::Bool(out, nulls))
}

/// `x [NOT] IN (items)` over the rows `sel`, the items evaluated as
/// vectors: kernels for a text, `char(n)` or integer `x` against
/// constants of its kind, else a value at a time — `x` and the items only,
/// as a row compares them.
fn in_list(
    x: &Vector,
    items: &[Rc<Vector>],
    negated: bool,
    len: usize,
    sel: &Sel,
) -> Result<Vector> {
    let consts: Option<Vec<&Value>> = items
        .iter()
        .map(|v| match &**v {
            Vector::Const(c) => Some(c),
            _ => None,
        })
        .collect();
    if let Some(c) = consts {
        if let Some(v) = in_consts(x, &c, negated, len, sel) {
            return Ok(v);
        }
        return Members::new(Some(c.into_iter().cloned().collect())).over(x, negated, len, sel);
    }
    let out = each(len, sel, |i| {
        crate::expr::in_values(
            &x.value(i),
            items.iter().map(|v| v.value(i)).collect::<Vec<_>>().iter(),
            negated,
        )
    })?;
    Ok(Rc::try_unwrap(out).unwrap_or_else(|v| (*v).clone()))
}

/// `x op y` for a date / time vector `x` and a value of its kind — or a
/// date against a timestamp, as microseconds (the date at midnight), as
/// [`Value::sql_cmp`] compares them (TPC-H Q6's `l_shipdate < date
/// '1994-01-01' + interval '1' year`).
fn cmp_time(op: BinaryOp, x: &Vector, y: &Vector, len: usize) -> Option<Vector> {
    let Vector::Time(kind, d, xn) = x else {
        return None;
    };
    let (other, rhs, yn) = match y {
        Vector::Time(k, e, yn) => (*k, Rhs::Col(&e[..]), yn.as_deref()),
        Vector::Const(v) => {
            let (k, c) = TimeKind::of(v)?;
            (k, Rhs::Const(c), None)
        }
        _ => return None,
    };
    let mut out = vec![false; len];
    if other == *kind {
        kernels::cmp_i64(cmp_of(op), &d[..len], rhs, &mut out);
    } else if *kind != TimeKind::Time && other != TimeKind::Time {
        // Against a timestamptz, a date's or timestamp's local time in
        // the session's zone.
        let mixed = (*kind == TimeKind::TimestampTz) != (other == TimeKind::TimestampTz);
        let tz = mixed.then(crate::tz::session);
        let micros = |k: TimeKind, v: i64| {
            let t = match k {
                TimeKind::Date => crate::datetime::date_to_ts(v as i32),
                _ => v,
            };
            match &tz {
                Some(tz) if k != TimeKind::TimestampTz => tz.to_utc(t),
                _ => t,
            }
        };
        let a: Vec<i64> = d[..len].iter().map(|&v| micros(*kind, v)).collect();
        match rhs {
            Rhs::Const(c) => {
                kernels::cmp_i64(cmp_of(op), &a, Rhs::Const(micros(other, c)), &mut out)
            }
            Rhs::Col(e) => {
                let b: Vec<i64> = e[..len].iter().map(|&v| micros(other, v)).collect();
                kernels::cmp_i64(cmp_of(op), &a, Rhs::Col(&b), &mut out)
            }
        }
    } else {
        return None;
    }
    Some(Vector::Bool(out, either_null(xn.as_deref(), yn, len)))
}

fn cmp_holds(k: Cmp, o: std::cmp::Ordering) -> bool {
    match k {
        Cmp::Eq => o.is_eq(),
        Cmp::Ne => o.is_ne(),
        Cmp::Lt => o.is_lt(),
        Cmp::Le => o.is_le(),
        Cmp::Gt => o.is_gt(),
        Cmp::Ge => o.is_ge(),
    }
}

/// `op x` over the rows `sel`.
fn unary(op: UnaryOp, x: &Vector, len: usize, sel: &Sel) -> Result<Vector> {
    match (op, x) {
        (UnaryOp::Not, Vector::Bool(d, n)) => {
            let mut out = vec![false; len];
            for i in sel.iter() {
                out[i] = !d[i];
            }
            Ok(Vector::Bool(out, n.clone()))
        }
        (UnaryOp::Neg, Vector::Int(d, n)) => {
            let mut out = vec![0i64; len];
            for i in sel.iter() {
                if !is_null_at(n, i) {
                    out[i] = d[i]
                        .checked_neg()
                        .ok_or_else(|| Error::out_of_range("bigint out of range"))?;
                }
            }
            Ok(Vector::Int(out, n.clone()))
        }
        _ => {
            let out = each(len, sel, |i| crate::expr::unary(op, x.value(i)))?;
            Ok(Rc::try_unwrap(out).unwrap_or_else(|v| (*v).clone()))
        }
    }
}

/// How many of the `n` rows of the columns `cols` `p` holds for,
/// evaluated as a batch (the statistics' estimates on a sample).
pub(crate) fn count_true(p: &Expr, cols: Vec<Vector>, n: usize, ctx: &Ctx) -> Result<usize> {
    let b = Batch {
        len: n,
        cols: cols.into_iter().map(Rc::new).collect(),
        sel: Sel::All(n),
    };
    Ok(filter(p, b, Cx { ctx, outer: None })?.sel.len())
}

/// The rows of `b` for which `p` holds.  A conjunction narrows the rows
/// a conjunct at a time, without the three-valued `AND` built over them
/// all: each conjunct is evaluated over the rows none before it held
/// FALSE for — what a row's `AND` evaluates, so no conjunct's error is
/// skipped where a row's would raise it — and a row any held `NULL` for
/// is dropped at the end.
fn filter(p: &Expr, b: Batch, cx: Cx) -> Result<Batch> {
    let mut conjuncts = Vec::new();
    and_terms(p, &mut conjuncts);
    if conjuncts.len() == 1 {
        return filter_one(p, b, cx);
    }
    let mut b = b;
    // The rows some conjunct held NULL for.
    let mut null: Option<Vec<bool>> = None;
    for c in conjuncts {
        let v = eval(c, &b, &b.sel, cx)?;
        let sel = match &*v {
            Vector::Bool(d, None) => match &b.sel {
                Sel::All(len) => {
                    let mut rows = Vec::new();
                    kernels::select(&d[..*len], &mut rows);
                    Sel::Rows(rows)
                }
                sel => sel.keep(|i| d[i]),
            },
            Vector::Bool(d, Some(n)) => {
                let null = null.get_or_insert_with(|| vec![false; b.len]);
                b.sel.keep(|i| {
                    null[i] |= n[i];
                    d[i] || n[i]
                })
            }
            v => {
                let t = truths(v, b.len, &b.sel)?;
                let null = null.get_or_insert_with(|| vec![false; b.len]);
                b.sel.keep(|i| {
                    null[i] |= t[i] == 2;
                    t[i] != 0
                })
            }
        };
        b = Batch { sel, ..b };
        if b.sel.is_empty() {
            return Ok(b);
        }
    }
    if let Some(null) = null {
        let sel = b.sel.keep(|i| !null[i]);
        b = Batch { sel, ..b };
    }
    Ok(b)
}

/// The terms of `p`'s `AND`s, left to right.
fn and_terms<'e>(p: &'e Expr, out: &mut Vec<&'e Expr>) {
    match p {
        Expr::Binary(BinaryOp::And, l, r) => {
            and_terms(l, out);
            and_terms(r, out);
        }
        p => out.push(p),
    }
}

/// [`filter`] of a predicate that is not an `AND`.
fn filter_one(p: &Expr, b: Batch, cx: Cx) -> Result<Batch> {
    let v = eval(p, &b, &b.sel, cx)?;
    if let (Vector::Bool(d, n), Sel::Rows(rows)) = (&*v, &b.sel) {
        let rows = rows
            .iter()
            .copied()
            .filter(|&i| d[i as usize] && !n.as_ref().is_some_and(|n| n[i as usize]))
            .collect();
        return Ok(Batch {
            sel: Sel::Rows(rows),
            ..b
        });
    }
    if let (Vector::Bool(d, n), Sel::All(len)) = (&*v, &b.sel) {
        let mut rows = Vec::new();
        match n {
            None => kernels::select(&d[..*len], &mut rows),
            Some(n) => {
                let mask: Vec<bool> = d.iter().zip(n).map(|(&x, &null)| x & !null).collect();
                kernels::select(&mask[..*len], &mut rows);
            }
        }
        return Ok(Batch {
            sel: Sel::Rows(rows),
            ..b
        });
    }
    let t = truths(&v, b.len, &b.sel)?;
    let sel = b.sel.keep(|i| t[i] == 1);
    Ok(Batch { sel, ..b })
}

/// The rows of `b` whose key columns pass their filters.
fn keep_keys(filters: &[(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)], b: Batch) -> Batch {
    let mut sel = b.sel;
    for (c, f) in filters {
        let v = &b.cols[*c];
        sel = match &**v {
            Vector::Int(d, n) => sel.keep(|i| !is_null_at(n, i) && f.contains(d[i])),
            v => sel.keep(|i| f.holds(&v.value(i))),
        };
    }
    Batch { sel, ..b }
}

static DICT_TESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many dictionaries' entries this process has tested a filter's
/// conjunct on ([`DictFilter`]; for tests and diagnostics).
pub fn dictionary_tests() -> u64 {
    DICT_TESTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// A filter right above a scan whose leading conjuncts each test one text
/// column against constants, and cannot fail (PLAN.md §M14.20 V13): on a
/// dictionary segment's rows ([`Vector::Dict`]) a conjunct is tested on
/// the dictionary's entries — once a segment — and the rows whose entry
/// it holds FALSE for are dropped before the filter runs: they would
/// leave at it, an `AND` whose left part is false reading no further (so
/// no error of a later conjunct is skipped).  The dictionaries' text is
/// then made for the rows left only, and the filter runs as it would.
struct DictFilter<'a> {
    /// The step it goes before.
    step: usize,
    /// The conjuncts: the column each tests, and it.
    preds: Vec<(usize, &'a Expr)>,
    /// The filter's other conjuncts, in order (`None`: none) — what is
    /// left to test of a row every conjunct above held TRUE for.
    rest: Option<Expr>,
    /// Each conjunct's last dictionary, and its entries' truth (1, 0;
    /// -1: `NULL`).
    seen: std::cell::RefCell<Vec<Option<(std::sync::Arc<Vector>, Rc<Vec<i8>>)>>>,
}

impl<'a> DictFilter<'a> {
    /// The one for `steps`: their first filter, if only key filters come
    /// before it, and its leading conjuncts that qualify.
    fn of(steps: &[(Step<'a>, &'a Plan)]) -> Option<Self> {
        let (step, p) = steps.iter().enumerate().find_map(|(i, (s, _))| match s {
            Step::Keys(_) => None,
            Step::Filter(p) => Some(Some((i, *p))),
            Step::Project(_) | Step::Probe(_) | Step::Lookup(_) => Some(None),
        })??;
        let mut preds = Vec::new();
        Self::leading(p, &mut preds);
        if preds.is_empty() {
            return None;
        }
        let mut all = Vec::new();
        crate::binder::conjuncts(p.clone(), &mut all);
        let rest = all
            .into_iter()
            .skip(preds.len())
            .reduce(|a, b| Expr::Binary(BinaryOp::And, Box::new(a), Box::new(b)));
        Some(DictFilter {
            step,
            seen: std::cell::RefCell::new(vec![None; preds.len()]),
            preds,
            rest,
        })
    }

    /// The conjuncts of `e` that qualify, from the first on (whether all
    /// did).
    fn leading(e: &'a Expr, out: &mut Vec<(usize, &'a Expr)>) -> bool {
        if let Expr::Binary(BinaryOp::And, l, r) = e {
            return Self::leading(l, out) && Self::leading(r, out);
        }
        let mut col = None;
        match Self::tests(e, &mut col) {
            true if let Some(c) = col => {
                out.push((c, e));
                true
            }
            _ => false,
        }
    }

    /// Whether `e` tests the one column `col` against constants, by what
    /// cannot fail (comparisons, `IN`, `LIKE`, `IS NULL`, `NOT`, `AND`,
    /// `OR`).
    fn tests(e: &Expr, col: &mut Option<usize>) -> bool {
        use BinaryOp::*;
        match e {
            Expr::Column(c) => *col.get_or_insert(*c) == *c,
            Expr::Literal(_) => true,
            Expr::Binary(Eq | NotEq | Lt | LtEq | Gt | GtEq | And | Or, a, b) => {
                Self::tests(a, col) && Self::tests(b, col)
            }
            Expr::Unary(crate::ast::UnaryOp::Not, a) | Expr::IsNull(a, _) => Self::tests(a, col),
            Expr::InList(a, list, _) => {
                list.iter().all(|x| matches!(x, Expr::Literal(_))) && Self::tests(a, col)
            }
            Expr::Like { expr, pattern, .. } => {
                matches!(**pattern, Expr::Literal(_)) && Self::tests(expr, col)
            }
            _ => false,
        }
    }

    /// The text columns it tests.
    fn columns(&self) -> Vec<usize> {
        let mut cols: Vec<usize> = self.preds.iter().map(|(c, _)| *c).collect();
        cols.sort_unstable();
        cols.dedup();
        cols
    }

    /// `b` with the rows a conjunct's entry holds FALSE for dropped, and
    /// its dictionaries made text — gathered into a batch of their own
    /// when at most half are left (the kernels after it then compute
    /// those alone).
    ///
    /// With it, whether every conjunct was tested so and held TRUE for
    /// every row left (then only [`rest`](Self::rest) remains to test).
    /// `compact` false: never gathered, the rows where they were (a
    /// column source's test of its rows, late materialization).
    fn apply(&self, mut b: Batch, cx: Cx, compact: bool) -> (Batch, bool) {
        let mut dropped = false;
        let mut decided = true;
        if !b.sel.is_empty() {
            for (k, (c, e)) in self.preds.iter().enumerate() {
                let v = b.cols[*c].clone();
                let Vector::Dict(d, codes, nulls) = &*v else {
                    decided = false;
                    continue;
                };
                let Some(truth) = self.truth(k, d, *c, e, b.cols.len(), cx) else {
                    decided = false;
                    continue;
                };
                let mut unsure = false;
                b.sel = b.sel.keep(|i| {
                    if is_null_at(nulls, i) {
                        unsure = true;
                        return true;
                    }
                    match truth[codes[i] as usize] {
                        0 => false,
                        1 => true,
                        _ => {
                            unsure = true;
                            true
                        }
                    }
                });
                decided &= !unsure;
                dropped = true;
            }
        }
        if compact && dropped && b.sel.len() * 2 <= b.len {
            let n = b.sel.len();
            let cols = b
                .cols
                .iter()
                .map(|c| {
                    let v = c.gather(&b.sel);
                    Rc::new(v.undict(&Sel::All(n)).unwrap_or(v))
                })
                .collect();
            let b = Batch {
                len: n,
                cols,
                sel: Sel::All(n),
            };
            return (b, decided);
        }
        for col in &mut b.cols {
            if let Some(v) = col.undict(&b.sel) {
                *col = Rc::new(v);
            }
        }
        (b, decided)
    }

    /// Conjunct `k`'s truth on dictionary `d`'s entries (`None` when it
    /// fails on them: then the filter alone decides).
    fn truth(
        &self,
        k: usize,
        d: &std::sync::Arc<Vector>,
        col: usize,
        e: &Expr,
        width: usize,
        cx: Cx,
    ) -> Option<Rc<Vec<i8>>> {
        let mut seen = self.seen.borrow_mut();
        if let Some((last, truth)) = &seen[k]
            && std::sync::Arc::ptr_eq(last, d)
        {
            return Some(truth.clone());
        }
        let (Vector::Text(o, _, _) | Vector::Char(o, _, _)) = &**d else {
            return None;
        };
        let m = o.len() - 1;
        let entries = Batch {
            len: m,
            cols: (0..width)
                .map(|j| {
                    Rc::new(if j == col {
                        (**d).clone()
                    } else {
                        Vector::Const(Value::Null)
                    })
                })
                .collect(),
            sel: Sel::All(m),
        };
        let r = eval(e, &entries, &entries.sel, cx).ok()?;
        let truth: Rc<Vec<i8>> = Rc::new(
            (0..m)
                .map(|i| match r.value(i) {
                    Value::Bool(true) => 1,
                    Value::Bool(false) => 0,
                    _ => -1,
                })
                .collect(),
        );
        seen[k] = Some((d.clone(), truth.clone()));
        DICT_TESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(truth)
    }
}

/// `exprs` over the rows of `b`.
fn project(exprs: &[Expr], b: Batch, cx: Cx) -> Result<Batch> {
    let cols = exprs
        .iter()
        .map(|e| eval(e, &b, &b.sel, cx))
        .collect::<Result<_>>()?;
    Ok(Batch {
        len: b.len,
        cols,
        sel: b.sel,
    })
}

// ------------------------------------------------------------------ scans

/// How a column is decoded into a vector.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Skip,
    Int,
    Float,
    Bool,
    Text,
    Char,
    Time(TimeKind),
    Values,
    Enum,
    /// Decimals: as values, then one scale's mantissas when they share one.
    Numeric,
}

impl Kind {
    /// A column of type `ty`'s.
    fn of(ty: DataType) -> Kind {
        match ty {
            DataType::SmallInt | DataType::Integer | DataType::BigInt => Kind::Int,
            DataType::Float => Kind::Float,
            DataType::Bool => Kind::Bool,
            DataType::Text => Kind::Text,
            DataType::Char => Kind::Char,
            DataType::Date => Kind::Time(TimeKind::Date),
            DataType::Time => Kind::Time(TimeKind::Time),
            DataType::Timestamp => Kind::Time(TimeKind::Timestamp),
            DataType::TimestampTz => Kind::Time(TimeKind::TimestampTz),
            _ if ty.in_catalog() => Kind::Enum,
            DataType::Numeric => Kind::Numeric,
            _ => Kind::Values,
        }
    }
}

/// A vector of a column of one type built a value at a time — typed as a
/// table scan's vectors are — for a connector's columns
/// ([`crate::foreign::Columns`]).
pub struct VectorBuilder {
    builder: Builder,
    kind: Kind,
    ty: DataType,
}

impl VectorBuilder {
    /// A builder for a column of type `ty`, room for `cap` values.
    pub fn new(ty: DataType, cap: usize) -> Self {
        let kind = match Kind::of(ty) {
            // (An enum's labels are the catalog's: values.)
            Kind::Enum => Kind::Values,
            k => k,
        };
        VectorBuilder {
            builder: Builder::new(kind, cap),
            kind,
            ty,
        }
    }

    /// A value of the column's type (another kind of value makes the
    /// vector values).
    pub fn push(&mut self, v: Value) {
        self.builder.push(v);
    }

    /// A `NULL`.
    pub fn push_null(&mut self) {
        self.builder.push_null();
    }

    /// `text` as a value of the column's type, as a cast from text makes
    /// it (an integer's, a double's and a date's parsed without a value
    /// made); its error, `22P02` and the like, if it is not one.
    pub fn push_text(&mut self, text: &str) -> Result<()> {
        match &mut self.builder {
            Builder::Text(o, b, n) => Builder::push_text(o, b, n, text.as_bytes()),
            Builder::Int(d, n) => {
                d.push(crate::types::parse_int(text, self.ty)?);
                n.push(false);
            }
            Builder::Float(d, n) => {
                d.push(crate::types::parse_double(text)?);
                n.push(false);
            }
            Builder::Time(TimeKind::Date, d, n) => {
                d.push(i64::from(crate::datetime::parse_date(text)?));
                n.push(false);
            }
            _ => {
                let v = Value::Text(text.to_string()).cast(self.ty)?;
                self.builder.push(v);
            }
        }
        Ok(())
    }

    /// The values pushed so far.
    pub fn len(&self) -> usize {
        self.builder.len()
    }

    /// Whether none was pushed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The vector.
    pub fn finish(self) -> Vector {
        match self.builder.finish() {
            Vector::Values(vals) if self.kind == Kind::Numeric => Vector::typed(vals),
            v => v,
        }
    }
}

/// A vector being built.
enum Builder {
    Skip,
    Int(Vec<i64>, Vec<bool>),
    Float(Vec<f64>, Vec<bool>),
    Bool(Vec<bool>, Vec<bool>),
    Text(Vec<u32>, Vec<u8>, Vec<bool>),
    Char(Vec<u32>, Vec<u8>, Vec<bool>),
    Time(TimeKind, Vec<i64>, Vec<bool>),
    /// Decimals of one scale (`None` until the first), mantissas of 64
    /// bits — no value built for them (PLAN.md §M14.33 R4); a row of
    /// another scale or a wider one makes it values.
    Dec(Option<u32>, Vec<i64>, Vec<bool>),
    Values(Vec<Value>),
}

impl Builder {
    fn new(kind: Kind, cap: usize) -> Self {
        let nulls = || Vec::with_capacity(cap);
        match kind {
            Kind::Skip => Builder::Skip,
            Kind::Int => Builder::Int(Vec::with_capacity(cap), nulls()),
            Kind::Float => Builder::Float(Vec::with_capacity(cap), nulls()),
            Kind::Bool => Builder::Bool(Vec::with_capacity(cap), nulls()),
            Kind::Text | Kind::Char => {
                let mut offsets = Vec::with_capacity(cap + 1);
                offsets.push(0);
                let bytes = Vec::with_capacity(cap * 16);
                if kind == Kind::Char {
                    Builder::Char(offsets, bytes, nulls())
                } else {
                    Builder::Text(offsets, bytes, nulls())
                }
            }
            Kind::Time(k) => Builder::Time(k, Vec::with_capacity(cap), nulls()),
            Kind::Numeric => Builder::Dec(None, Vec::with_capacity(cap), nulls()),
            Kind::Values | Kind::Enum => Builder::Values(Vec::with_capacity(cap)),
        }
    }

    /// A decimal: its mantissa where it fits the vector's scale and 64
    /// bits, else as a value (the builder then values).
    fn push_decimal(&mut self, d: crate::decimal::Decimal) {
        if let Builder::Dec(scale, m, n) = self
            && scale.is_none_or(|s| s == d.scale())
            && let Ok(x) = i64::try_from(d.mantissa())
        {
            *scale = Some(d.scale());
            m.push(x);
            n.push(false);
            return;
        }
        self.push(Value::Numeric(d));
    }

    fn push_null(&mut self) {
        match self {
            Builder::Skip => {}
            Builder::Int(d, n) | Builder::Time(_, d, n) | Builder::Dec(_, d, n) => {
                d.push(0);
                n.push(true);
            }
            Builder::Float(d, n) => {
                d.push(0.0);
                n.push(true);
            }
            Builder::Bool(d, n) => {
                d.push(false);
                n.push(true);
            }
            Builder::Text(o, b, n) | Builder::Char(o, b, n) => {
                o.push(b.len() as u32);
                n.push(true);
            }
            Builder::Values(v) => v.push(Value::Null),
        }
    }

    fn push_text(o: &mut Vec<u32>, b: &mut Vec<u8>, n: &mut Vec<bool>, s: &[u8]) {
        b.extend_from_slice(s);
        o.push(b.len() as u32);
        n.push(false);
    }

    fn push(&mut self, v: Value) {
        match (&mut *self, v) {
            (Builder::Skip, _) => {}
            (_, Value::Null) => self.push_null(),
            (Builder::Int(d, n), Value::Int(i)) => {
                d.push(i);
                n.push(false);
            }
            (Builder::Float(d, n), Value::Float(f)) => {
                d.push(f);
                n.push(false);
            }
            (Builder::Bool(d, n), Value::Bool(b)) => {
                d.push(b);
                n.push(false);
            }
            (Builder::Text(o, b, n), Value::Text(s)) | (Builder::Char(o, b, n), Value::Char(s)) => {
                Self::push_text(o, b, n, s.as_bytes())
            }
            (Builder::Time(k, d, n), v) if TimeKind::of(&v).is_some_and(|(kv, _)| kv == *k) => {
                d.push(TimeKind::of(&v).expect("a time").1);
                n.push(false);
            }
            (Builder::Values(vals), v) => vals.push(v),
            (Builder::Dec(scale, m, n), Value::Numeric(d))
                if scale.is_none_or(|s| s == d.scale()) && i64::try_from(d.mantissa()).is_ok() =>
            {
                *scale = Some(d.scale());
                m.push(d.mantissa() as i64);
                n.push(false);
            }
            (_, v) => {
                // Not the column's usual kind: values from here on.
                let mut vals = std::mem::replace(self, Builder::Skip).into_values();
                vals.push(v);
                *self = Builder::Values(vals);
            }
        }
    }

    /// Its first `n` rows only (a row's columns taken back).
    fn truncate(&mut self, n: usize) {
        match self {
            Builder::Skip => {}
            Builder::Int(d, x) | Builder::Time(_, d, x) | Builder::Dec(_, d, x) => {
                d.truncate(n);
                x.truncate(n);
            }
            Builder::Float(d, x) => {
                d.truncate(n);
                x.truncate(n);
            }
            Builder::Bool(d, x) => {
                d.truncate(n);
                x.truncate(n);
            }
            Builder::Text(o, b, x) | Builder::Char(o, b, x) => {
                o.truncate(n + 1);
                b.truncate(o.get(n).map_or(0, |&e| e as usize));
                x.truncate(n);
            }
            Builder::Values(v) => v.truncate(n),
        }
    }

    fn len(&self) -> usize {
        match self {
            Builder::Skip => 0,
            Builder::Int(_, n)
            | Builder::Float(_, n)
            | Builder::Bool(_, n)
            | Builder::Text(_, _, n)
            | Builder::Char(_, _, n)
            | Builder::Time(_, _, n)
            | Builder::Dec(_, _, n) => n.len(),
            Builder::Values(v) => v.len(),
        }
    }

    fn into_values(self) -> Vec<Value> {
        let n = self.len();
        match self.finish() {
            Vector::Values(v) => v,
            v => (0..n).map(|i| v.value(i)).collect(),
        }
    }

    fn finish(self) -> Vector {
        match self {
            Builder::Skip => Vector::Const(Value::Null),
            Builder::Int(d, n) => Vector::Int(d, nulls_from(n)),
            Builder::Float(d, n) => Vector::Float(d, nulls_from(n)),
            Builder::Bool(d, n) => Vector::Bool(d, nulls_from(n)),
            Builder::Text(o, b, n) => Vector::Text(o, b, nulls_from(n)),
            Builder::Char(o, b, n) => Vector::Char(o, b, nulls_from(n)),
            Builder::Time(k, d, n) => Vector::Time(k, d, nulls_from(n)),
            // Every one NULL: as values were.
            Builder::Dec(None, _, n) => Vector::Values(vec![Value::Null; n.len()]),
            Builder::Dec(Some(s), d, n) => Vector::Dec(s, Mantissas::Narrow(d), nulls_from(n)),
            Builder::Values(v) => Vector::Values(v),
        }
    }
}

/// A primary key range: from, to (`None`: the index's end).
type KeyRange = (Vec<u8>, Option<Vec<u8>>, Option<usize>);

/// A morsel of a parallel run: a table scan's key range, or a part of a
/// foreign scan's read as columns ([`crate::foreign::Part`]), taken by
/// the pipeline that reads it.
#[derive(Clone)]
pub(crate) enum Morsel {
    /// A key range.
    Keys(KeyRange),
    /// A foreign scan's part.
    Part(std::sync::Arc<std::sync::Mutex<Option<crate::foreign::Part>>>),
}

/// A foreign scan's parts read in turn, as batches.
struct ForeignBatches {
    parts: std::vec::IntoIter<crate::foreign::Part>,
    current: Option<crate::foreign::Part>,
}

impl crate::storage::BatchSource for ForeignBatches {
    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>> {
        // (A part's batches are as the connector cuts them: a Parquet
        // row group's are one.)
        let _ = max;
        loop {
            let Some(part) = &mut self.current else {
                match self.parts.next() {
                    Some(p) => self.current = Some(p),
                    None => return Ok(None),
                }
                continue;
            };
            match part.next() {
                None => self.current = None,
                Some(Err(e)) => return Err(e),
                Some(Ok(c)) if c.sel.is_empty() => {
                    // (None kept: the statement's deadline still looked
                    // at, a source's whole read perhaps dropped.)
                    crate::budget::charge_work(c.len as u64)?;
                }
                Some(Ok(c)) => {
                    // The rows the connector's conjuncts kept in play, as
                    // a filter's are (not gathered: the steps above take a
                    // selection).
                    return Ok(Some(Batch {
                        len: c.len,
                        cols: c.vectors.into_iter().map(Rc::new).collect(),
                        sel: c.sel,
                    }));
                }
            }
        }
    }
}

/// The row storage's rows a batch at a time, decoded from their encoding
/// straight into vectors ([`crate::storage::RowStorage::batches`]).
pub struct RowBatches<'a> {
    table: &'a Table,
    entries: Entries<'a>,
    kinds: Vec<Kind>,
    labels: Labels,
    txn: &'a dyn nucleus_kv::KvTxn,
    /// The values stored out of line, read beside the rows.
    large: crate::large::Chunks<'a>,
    /// Those of the columns decoded after a test
    /// ([`BatchSource::next_batch_tested`]): read beside the rows that
    /// passed, as `large` is beside every row.
    large_rest: crate::large::Chunks<'a>,
    /// A wide row copied out of its page to be decoded.
    copy: Vec<u8>,
}

impl<'a> RowBatches<'a> {
    /// Over `scan`'s range.
    pub fn new(scan: crate::storage::Scan<'a>) -> Result<Self> {
        let end = scan
            .end
            .as_deref()
            .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        let mut entries = Entries::over_where(
            scan.txn,
            scan.validated,
            std::ops::Bound::Included(&scan.start),
            end,
            scan.fragment.as_deref(),
        )?;
        let wanted = scan.wanted;
        if wanted.is_some_and(|w| !w.contains(&true)) {
            // No column read (`count(*)`): how many rows is all a batch
            // holds — neither their keys nor their values read (PLAN.md
            // §M14.33 R3).
            entries.count_only();
        }
        // A row's key is read only to find its values stored out of line:
        // the keys may stay as the store keeps them (PLAN.md §M14.33 R4).
        entries.escaped_keys();
        let kinds = scan
            .table
            .columns
            .iter()
            .enumerate()
            .map(|(c, col)| {
                if !wanted.is_none_or(|w| w.get(c).copied().unwrap_or(false)) {
                    return Kind::Skip;
                }
                Kind::of(col.ty)
            })
            .collect();
        Ok(Self {
            table: scan.table,
            entries,
            kinds,
            labels: Labels::default(),
            txn: scan.txn,
            large: crate::large::Chunks::new(
                scan.txn,
                scan.table,
                scan.validated,
                scan.end.as_deref(),
            ),
            large_rest: crate::large::Chunks::new(
                scan.txn,
                scan.table,
                scan.validated,
                scan.end.as_deref(),
            ),
            copy: Vec::new(),
        })
    }

    /// The builders' vectors: typed where the values are, enums' labels
    /// read.
    fn finish(&mut self, cols: Vec<Builder>) -> Result<Vec<Rc<Vector>>> {
        finish_columns(&self.kinds, &mut self.labels, self.txn, self.table, cols)
    }
}

/// [`RowBatches::finish`], its parts apart (for while the rows are lent).
fn finish_columns(
    kinds: &[Kind],
    labels: &mut Labels,
    txn: &dyn nucleus_kv::KvTxn,
    table: &Table,
    cols: Vec<Builder>,
) -> Result<Vec<Rc<Vector>>> {
    let mut out: Vec<Rc<Vector>> = Vec::with_capacity(cols.len());
    // The columns not read: one vector of NULL for all (a hundred columns
    // a batch, a vector each, were the allocator's work).
    let mut null: Option<Rc<Vector>> = None;
    for (c, b) in cols.into_iter().enumerate() {
        if matches!(b, Builder::Skip) {
            out.push(
                null.get_or_insert_with(|| Rc::new(Vector::Const(Value::Null)))
                    .clone(),
            );
            continue;
        }
        let mut v = b.finish();
        if kinds[c] == Kind::Numeric
            && let Vector::Values(vals) = v
        {
            v = Vector::typed(vals);
        }
        if kinds[c] == Kind::Enum
            && let Vector::Values(vals) = &mut v
        {
            for x in vals {
                labels.fill(txn, table.columns[c].ty, x)?;
            }
        }
        out.push(Rc::new(v));
    }
    Ok(out)
}

/// Builders for the columns of `kinds` that `take` holds (the others
/// skipped), and how far a row is read for them.
fn builders(kinds: &[Kind], take: impl Fn(usize) -> bool, cap: usize) -> (Vec<Builder>, usize) {
    let cols: Vec<Builder> = kinds
        .iter()
        .enumerate()
        .map(|(c, &k)| Builder::new(if take(c) { k } else { Kind::Skip }, cap))
        .collect();
    let upto = cols
        .iter()
        .rposition(|c| !matches!(c, Builder::Skip))
        .map_or(0, |c| c + 1);
    (cols, upto)
}

/// Columns of fixed width a scan reads besides its filter's for late
/// materialization to pay ([`RowBatches::next_batch_tested`]).
pub(crate) const LATE_COLUMNS: usize = 4;

impl crate::storage::BatchSource for RowBatches<'_> {
    fn next_batch_tested(
        &mut self,
        max: usize,
        first: &[bool],
        test: &mut dyn FnMut(&Batch) -> Result<Sel>,
    ) -> Result<Option<(Batch, usize, bool)>> {
        let first_of = |c: usize| first.get(c).copied().unwrap_or(false);
        // Only when what it spares costs: a value of variable length (or
        // looked up), or a few columns — a number or two decoded costs
        // less than a second look at the rows kept (a decimal counts as
        // two: TPC-H Q6's one, after its filter's three, is decoded with
        // them; Q14's and Q15's integer and two decimals after the test).
        let (rest, costly) = self
            .kinds
            .iter()
            .enumerate()
            .filter(|&(c, k)| *k != Kind::Skip && !first_of(c))
            .fold((0, false), |(n, costly), (_, k)| {
                let varying = matches!(k, Kind::Text | Kind::Char | Kind::Values | Kind::Enum);
                let weight = if *k == Kind::Numeric { 2 } else { 1 };
                (n + weight, costly || varying)
            });
        if !costly && rest < LATE_COLUMNS {
            return Ok(self.next_batch(max)?.map(|b| {
                let n = b.len;
                (b, n, false)
            }));
        }
        // Every column wanted, of the rows that go on.
        let mut cols: Vec<Builder> = self.kinds.iter().map(|&k| Builder::new(k, max)).collect();
        let upto = cols
            .iter()
            .rposition(|c| !matches!(c, Builder::Skip))
            .map_or(0, |c| c + 1);
        let mut read = 0;
        let mut len = 0;
        let mut tested = true;
        // A chunk's rows at a time (they are lent until the next), until
        // `max` are read.
        while read < max {
            let Some((chunk, run)) = self.entries.next_run(max - read)? else {
                break;
            };
            read += run.len();
            let (mut firsts, first_upto) = builders(&self.kinds, first_of, run.len());
            for i in run.clone() {
                decode_into(
                    &mut self.large,
                    self.table,
                    chunk.key(i),
                    chunk.escaped(),
                    chunk.value(i),
                    &mut firsts[..first_upto],
                    false,
                )?;
            }
            let firsts =
                finish_columns(&self.kinds, &mut self.labels, self.txn, self.table, firsts)?;
            let probe = Batch {
                len: run.len(),
                cols: firsts,
                sel: Sel::All(run.len()),
            };
            // Failed: these rows whole, the batch not tested — its steps
            // test again the rows kept (they pass as before) and fail, or
            // decide a row at a time, as they would.
            let kept = test(&probe).unwrap_or_else(|_| {
                tested = false;
                Sel::All(run.len())
            });
            len += kept.len();
            for j in kept.iter() {
                let i = run.start + j;
                decode_into(
                    &mut self.large_rest,
                    self.table,
                    chunk.key(i),
                    chunk.escaped(),
                    chunk.value(i),
                    &mut cols[..upto],
                    false,
                )?;
            }
            if !tested {
                break;
            }
        }
        if read == 0 {
            return Ok(None);
        }
        let cols = self.finish(cols)?;
        Ok(Some((
            Batch {
                len,
                cols,
                sel: Sel::All(len),
            },
            read,
            tested,
        )))
    }

    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>> {
        let mut cols: Vec<Builder> = self.kinds.iter().map(|&k| Builder::new(k, max)).collect();
        // Past the last column wanted, a row is not read at all.
        let upto = cols
            .iter()
            .rposition(|c| !matches!(c, Builder::Skip))
            .map_or(0, |c| c + 1);
        let mut n = 0;
        while n < max {
            // Where the store is read alone: each row decoded where it lies
            // in its page, not copied into a chunk — a wide one copied
            // first ([`WIDE_ROW`]); one with a value stored out of line
            // refused, its columns taken back: read below.
            let mut failed = None;
            let mut got = n;
            let (large, table, copy) = (&mut self.large, self.table, &mut self.copy);
            let given = self.entries.visit(max - n, &mut |key, bytes| {
                let bytes: &[u8] = if bytes.len() > WIDE_ROW {
                    copy.clear();
                    copy.extend_from_slice(bytes);
                    copy
                } else {
                    bytes
                };
                match decode_into(large, table, key, true, bytes, &mut cols[..upto], true) {
                    Ok(true) => {
                        got += 1;
                        true
                    }
                    taken_back => {
                        for c in &mut cols[..upto] {
                            c.truncate(got);
                        }
                        failed = taken_back.err();
                        false
                    }
                }
            })?;
            if let Some(e) = failed {
                return Err(e);
            }
            n = got;
            if given.is_some_and(|g| g > 0) {
                continue;
            }
            let Some((key, bytes, escaped)) = self.entries.next_entry()? else {
                break;
            };
            decode_into(
                &mut self.large,
                self.table,
                key,
                escaped,
                bytes,
                &mut cols[..upto],
                false,
            )?;
            n += 1;
        }
        if n == 0 {
            return Ok(None);
        }
        let out = self.finish(cols)?;
        Ok(Some(Batch {
            len: n,
            cols: out,
            sel: Sel::All(n),
        }))
    }
}

/// The bytes past which a row is copied out of its page before it is
/// decoded: a wide row's columns are found by walking its encoding, and
/// over its page's bytes that missed the cache — a copy streams it in
/// (ClickBench's 105 columns, ~700 bytes a row: decoded in the page 10 %
/// slower than from a chunk, copied one at a time 10 % faster; TPC-H's
/// `lineitem`, ~150 bytes, faster in its page — PLAN.md §M14.33 R4).
const WIDE_ROW: usize = 256;

/// Rows as a batch (a vector per column, typed where the values are);
/// `None` for no rows.
pub fn batch_of_rows(rows: Vec<Row>) -> Option<Batch> {
    let n = rows.len();
    let width = rows.first()?.len();
    let mut cols: Vec<Vec<Value>> = (0..width).map(|_| Vec::with_capacity(n)).collect();
    for row in rows {
        for (c, v) in row.into_iter().enumerate() {
            if let Some(col) = cols.get_mut(c) {
                col.push(v);
            }
        }
    }
    Some(Batch {
        len: n,
        cols: cols
            .into_iter()
            .map(|c| Rc::new(Vector::typed(c)))
            .collect(),
        sel: Sel::All(n),
    })
}

/// Appends a stored row's columns to `cols` (a value stored out of line
/// fetched only for a column read).
fn decode_into(
    large: &mut crate::large::Chunks,
    t: &Table,
    key: &[u8],
    escaped: bool,
    b: &[u8],
    cols: &mut [Builder],
    in_page: bool,
) -> Result<bool> {
    if cols.is_empty() {
        return Ok(true); // no column read (`count(*)`): the row is not looked at
    }
    // A column's type changed and this row not rewritten yet: its hidden
    // value is the column's (`crate::retype`) — read a value at a time.
    if let Some(cv) = &t.converting
        && cv.phase == crate::catalog::ConversionPhase::Rewrite
        && crate::encoding::row_header(b)?.n > t.columns.len()
    {
        if in_page {
            return Ok(false);
        }
        let wanted: Vec<bool> = (0..t.columns.len())
            .map(|c| cols.get(c).is_some_and(|b| !matches!(b, Builder::Skip)))
            .collect();
        let user = crate::exec::user_key(key, escaped)?;
        let pk = crate::exec::pk_suffix(t, &user);
        let row = crate::retype::read_some(t, cv, b, Some(&wanted), &mut |c, len| {
            large.fetch(t, pk, c, len)
        })?;
        for (col, v) in cols.iter_mut().zip(row) {
            if !matches!(col, Builder::Skip) {
                col.push(v);
            }
        }
        return Ok(true);
    }
    let bad = |_| Error::internal("malformed row encoding");
    let h = crate::encoding::row_header(b)?;
    let n = h.n;
    let mut r = h.reader();
    let mut at = 0;
    // Columns dropped in the stored row ([`Table::gone`]): each column read
    // at its place, theirs passed over.
    let gone = !t.gone.is_empty();
    for (l, col) in cols.iter_mut().enumerate() {
        let c = if gone { t.stored_at(l) } else { l };
        if c >= n {
            break;
        }
        // Columns not read are passed over, to the offset before the next
        // one read when the row has one (stored past the columns wanted, or
        // the table's: not read).
        if matches!(col, Builder::Skip) {
            continue;
        }
        if at != c {
            h.seek(&mut at, &mut r, c)?;
        }
        at = c + 1;
        let tag = r.peek();
        if tag == Some(OUT_OF_LINE) {
            if in_page {
                return Ok(false);
            }
            r.u8().map_err(bad)?;
            let len = r.u32().map_err(bad)?;
            let user = crate::exec::user_key(key, escaped)?;
            let pk = crate::exec::pk_suffix(t, &user);
            col.push(large.fetch(t, pk, c, len)?);
            continue;
        }
        match (col, tag) {
            (col, Some(0)) => {
                r.u8().map_err(bad)?;
                col.push_null();
            }
            (Builder::Int(d, nulls), Some(12)) => {
                r.u8().map_err(bad)?;
                d.push(i64::from(r.u16().map_err(bad)? as i16));
                nulls.push(false);
            }
            (Builder::Int(d, nulls), Some(13)) => {
                r.u8().map_err(bad)?;
                d.push(i64::from(r.u32().map_err(bad)? as i32));
                nulls.push(false);
            }
            (Builder::Int(d, nulls), Some(2)) => {
                r.u8().map_err(bad)?;
                d.push(r.u64().map_err(bad)? as i64);
                nulls.push(false);
            }
            (Builder::Float(d, nulls), Some(3)) => {
                r.u8().map_err(bad)?;
                d.push(f64::from_bits(r.u64().map_err(bad)?));
                nulls.push(false);
            }
            (Builder::Text(o, bytes, nulls), Some(4))
            | (Builder::Char(o, bytes, nulls), Some(18)) => {
                r.u8().map_err(bad)?;
                let len = r.u32().map_err(bad)? as usize;
                Builder::push_text(o, bytes, nulls, r.take(len).map_err(bad)?);
            }
            (Builder::Text(o, bytes, nulls), Some(22))
            | (Builder::Char(o, bytes, nulls), Some(23)) => {
                r.u8().map_err(bad)?;
                let len = usize::from(r.u8().map_err(bad)?);
                Builder::push_text(o, bytes, nulls, r.take(len).map_err(bad)?);
            }
            (Builder::Time(k, d, nulls), Some(tag @ (6 | 7 | 8 | 17)))
                if matches!(
                    (*k, tag),
                    (TimeKind::Date, 6)
                        | (TimeKind::Timestamp, 7)
                        | (TimeKind::TimestampTz, 8)
                        | (TimeKind::Time, 17)
                ) =>
            {
                r.u8().map_err(bad)?;
                d.push(if tag == 6 {
                    i64::from(r.u32().map_err(bad)? as i32)
                } else {
                    r.u64().map_err(bad)? as i64
                });
                nulls.push(false);
            }
            (col @ Builder::Dec(..), Some(tag @ (26 | 27))) => {
                r.u8().map_err(bad)?;
                let scale = r.u8().map_err(bad)?;
                let m = if tag == 26 {
                    i64::from(r.u32().map_err(bad)? as i32)
                } else {
                    r.u64().map_err(bad)? as i64
                };
                if let Builder::Dec(s, d, nulls) = col
                    && u32::from(scale) <= crate::decimal::MAX_DIGITS
                    && s.is_none_or(|s| s == u32::from(scale))
                {
                    *s = Some(u32::from(scale));
                    d.push(m);
                    nulls.push(false);
                    continue;
                }
                let d =
                    crate::decimal::Decimal::new(i128::from(m), u32::from(scale)).map_err(bad)?;
                col.push_decimal(d);
            }
            (col @ Builder::Dec(..), Some(5)) => {
                r.u8().map_err(bad)?;
                let lo = r.u64().map_err(bad)?;
                let hi = r.u64().map_err(bad)?;
                let m = (i128::from(hi as i64) << 64) | i128::from(lo);
                let scale = r.u8().map_err(bad)?;
                // A mantissa of 64 bits at the column's scale goes in as it
                // is (checked when the row was written; a scale in range).
                if let Builder::Dec(s, d, nulls) = col
                    && hi as i64 == (lo as i64) >> 63
                    && u32::from(scale) <= crate::decimal::MAX_DIGITS
                    && s.is_none_or(|s| s == u32::from(scale))
                {
                    *s = Some(u32::from(scale));
                    d.push(lo as i64);
                    nulls.push(false);
                    continue;
                }
                let d = crate::decimal::Decimal::new(m, u32::from(scale)).map_err(bad)?;
                col.push_decimal(d);
            }
            (col, _) => col.push(crate::encoding::decode_value(&mut r)?),
        }
    }
    // Columns added since the row was stored: their value for it.
    if gone {
        for (l, col) in cols.iter_mut().enumerate() {
            let c = t.stored_at(l);
            if c >= n {
                col.push(t.missing_value(n, c));
            }
        }
    } else {
        for (c, col) in cols.iter_mut().enumerate().skip(n) {
            col.push(t.missing_value(n, c));
        }
    }
    Ok(true)
}

// --------------------------------------------------------------- pipelines

/// A step of a pipeline above its scan.
enum Step<'a> {
    Filter(&'a Expr),
    Project(&'a [Expr]),
    /// The hash joins' key filters on the scan (`crate::keyfilter`):
    /// each column's.
    Keys(Vec<(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)>),
    /// A hash join's probe of its table (made before the pipeline runs:
    /// [`prepare`]).
    Probe(Box<Probe<'a>>),
    /// An index nested loop's lookups, a left row at a time.
    Lookup(Box<Lookup<'a>>),
}

/// An index nested loop (`JoinAlgo::Lookup`) as a pipeline's step: each
/// left row's lookup run as the row-at-a-time join runs it
/// ([`crate::exec::look_up`]), the rows it gives made a batch again — so
/// the steps above it, and an aggregate over it, run on the workers with
/// the scan below it (HyPer's index nested loop within a pipeline).
struct Lookup<'a> {
    right: &'a Plan,
    kind: JoinType,
    on: Option<&'a Expr>,
    algo: &'a JoinAlgo,
    widths: (usize, usize),
    /// The right side as a read by its whole primary key, if it is one
    /// (a `get` a left row, no plan built: [`crate::exec::KeyLookup`]).
    point: Option<crate::exec::KeyLookup<'a>>,
    /// What a left row's lookup costs, measured (gh #31): found on the
    /// first batch (kept with the plan, if it is).
    cost: std::sync::OnceLock<crate::exec::RowCost>,
}

impl Lookup<'_> {
    /// A left row's rows, then the error that stopped them.
    fn rows(&self, l: Row, cx: Cx) -> Vec<Result<Row>> {
        crate::exec::look_up(
            l,
            self.right,
            self.kind,
            self.on,
            self.algo,
            self.widths,
            cx.ctx,
            cx.outer,
            self.point.as_ref(),
        )
    }

    /// A left row's rows pushed onto `out` (no enclosing row), then the
    /// error that stopped them.
    fn into(&self, l: Row, ctx: &Ctx, out: &mut Vec<Row>) -> Result<()> {
        crate::exec::look_up_into(
            l,
            self.right,
            self.kind,
            self.on,
            self.algo,
            self.widths,
            ctx,
            self.point.as_ref(),
            out,
        )
    }

    /// A batch of left rows' lookups, as a batch (an error sends the batch
    /// a row at a time, as a pipeline's errors do).  A pipeline on one
    /// thread — its scan not cut into morsels: few rows, or one key —
    /// looks the batch's rows up on the workers, as the row-at-a-time
    /// join does (`exec::OnWorkers`): a lateral item's searches cost
    /// more than many rows' scan.
    fn apply(&self, b: Batch, cx: Cx) -> Result<Batch> {
        let mut left: Vec<Row> = b.sel.iter().map(|i| b.row(i)).collect();
        let mut out = Vec::new();
        let all = crate::budget::workers();
        // Whether the workers may look up (walks the right side's plan:
        // asked only when a row's cost is not known or threads are due).
        let may = all > 1 && cx.outer.is_none() && cx.ctx.profile.is_none();
        let safe = std::cell::OnceCell::new();
        let parallel = || {
            *safe.get_or_init(|| {
                may && crate::exec::lookups_parallel_safe(self.right, self.on, cx.ctx)
            })
        };
        let cost = self
            .cost
            .get_or_init(|| crate::exec::RowCost::of(cx.ctx, self.right as *const Plan as usize));
        // While a row's cost is not known, the first rows looked up here,
        // timed, until they took a thread's start: the threads for the
        // rest are sized by them (gh #31, `exec::OnWorkers` alike).
        if may && cost.unknown() && left.len() > 1 && parallel() {
            let mut prefix = crate::exec::Prefix::default();
            let mut rest = left.into_iter();
            for l in rest.by_ref() {
                let started = std::time::Instant::now();
                self.into(l, cx.ctx, &mut out)?;
                if prefix.ran(started.elapsed()) {
                    break;
                }
            }
            prefix.into(cost);
            left = rest.collect();
        }
        let workers = cost.threads(left.len(), all);
        let (started, n) = (std::time::Instant::now(), left.len());
        let shared = (workers > 1 && parallel())
            .then(|| cx.ctx.txn.shared())
            .flatten();
        if let Some(shared) = shared {
            note_parallel_run();
            let per = left.len().div_ceil((workers * 4).min(left.len()));
            // Each piece's rows taken by the worker that looks them up
            // (each piece is run once).
            let mut pieces = Vec::new();
            while !left.is_empty() {
                let rest = left.split_off(per.min(left.len()));
                pieces.push(std::sync::Mutex::new(std::mem::replace(&mut left, rest)));
            }
            // The pieces' own time, without the threads' start.
            let work = std::sync::atomic::AtomicU64::new(0);
            let done = on_workers(cx.ctx, shared, workers, pieces.len(), true, &|wctx, m| {
                let started = std::time::Instant::now();
                let piece =
                    std::mem::take(&mut *pieces[m].lock().unwrap_or_else(|e| e.into_inner()));
                let mut rows = Vec::with_capacity(piece.len());
                for l in piece {
                    self.into(l, wctx, &mut rows)?;
                }
                work.fetch_add(
                    started.elapsed().as_nanos() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
                Ok(rows)
            });
            cost.measured(std::time::Duration::from_nanos(work.into_inner()), n);
            for piece in done {
                out.extend(piece.ok_or_else(|| Error::internal("a piece of rows not run"))??);
            }
        } else if cx.outer.is_none() {
            out.reserve(left.len());
            match &self.point {
                // On a store whose reads go far (a cluster's ranges): the
                // batch's rows read at once (§M22 Q3).
                Some(p) if p.reads_many() && cx.ctx.txn.takes_fragments() => {
                    crate::exec::look_up_many(
                        left,
                        self.right,
                        self.kind,
                        self.on,
                        self.algo,
                        self.widths,
                        cx.ctx,
                        p,
                        &mut out,
                    )?;
                }
                _ => {
                    for l in left {
                        self.into(l, cx.ctx, &mut out)?;
                    }
                }
            }
            if may {
                cost.measured(started.elapsed(), n);
            }
        } else {
            for l in left {
                for r in self.rows(l, cx) {
                    out.push(r?);
                }
            }
        }
        Ok(batch_of_rows(out).unwrap_or_else(|| {
            let width = match self.kind {
                JoinType::Semi | JoinType::Anti => self.widths.0,
                _ => self.widths.0 + self.widths.1,
            };
            Batch {
                len: 0,
                cols: (0..width)
                    .map(|_| Rc::new(Vector::Const(Value::Null)))
                    .collect(),
                sel: Sel::All(0),
            }
        }))
    }
}

/// What a pipeline produced.
enum Out {
    /// A batch.
    Batch(Batch),
    /// A batch whose evaluation failed, run again a row at a time: the rows
    /// it produced, and the error it stopped at (`None`: it did not fail
    /// a row at a time).
    Rows(Vec<Row>, Option<Error>),
}

/// A table scan and the filters and projections above it, run a batch at
/// a time.
pub struct Pipeline<'a> {
    /// The scan's batches (`None`: an empty key range).
    source: Option<Box<dyn crate::storage::BatchSource + 'a>>,
    /// The scan's node.
    scan: &'a Plan,
    /// The steps, bottom up, each with its plan node.
    steps: Vec<(Step<'a>, &'a Plan)>,
    /// The node the pipeline was built for (measured by its caller).
    top: &'a Plan,
    cx: Cx<'a>,
    batch: usize,
    max: usize,
    /// Its first filter's tests of dictionaries' entries.
    dict: Option<DictFilter<'a>>,
    /// The columns its first step, a filter, reads — when the scan reads
    /// others too: those are decoded for the rows it keeps only (late
    /// materialization, [`crate::storage::BatchSource::next_batch_tested`]).
    late: Option<Late>,
    /// A hash join's left rows not probed yet, each with the step that
    /// probes them: a batch whose matches pass [`probe_limit`] gives them
    /// a part at a time, before the next batch is read (the last part
    /// left first: the rows in order).
    pending: std::cell::RefCell<Vec<(Batch, usize)>>,
    /// Rows read from the scan so far.
    read: u64,
}

/// A pipeline's filter run on the columns it reads before the others are
/// decoded — while it keeps few enough rows for that to pay.
struct Late {
    first: Vec<bool>,
    /// Rows tested, and kept.
    tested: u64,
    kept: u64,
}

impl Late {
    /// Rows tested before the share kept decides: a pipeline's first two
    /// batches (64 and 128 rows) — a parallel scan's morsel is a few
    /// thousand rows, and a pipeline is built for each.
    const TRIAL: u64 = 128;

    /// Whether to go on testing first: off for good once more than half
    /// the rows tried pass (then the second pass over each row's bytes,
    /// and the filter's columns gathered, cost more than the columns it
    /// spares).
    fn on(&self) -> bool {
        self.tested < Self::TRIAL || self.kept * 2 <= self.tested
    }

    /// The columns `p`, the first step, reads — when it can go first: the
    /// scan reads (`wanted`, of `width`; `None`: every column) others too.
    fn of(p: &Expr, wanted: Option<&Vec<bool>>, width: usize) -> Option<Self> {
        if p.has_subquery() {
            return None;
        }
        let mut first = vec![false; width];
        for c in p.columns() {
            match first.get_mut(c) {
                Some(f) if wanted.is_none_or(|w| w.get(c) == Some(&true)) => *f = true,
                _ => return None,
            }
        }
        let read = wanted.map_or(width, |w| w.iter().filter(|&&x| x).count());
        let firsts = first.iter().filter(|&&x| x).count();
        (firsts < read).then_some(Self {
            first,
            tested: 0,
            kept: 0,
        })
    }
}

/// Whether `plan` is a chain the vectorized executor runs as a pipeline
/// (a scan through filters and projections).
pub(crate) fn pipelined(plan: &Plan) -> bool {
    chain(plan, None).is_some()
}

/// The scan, and the filters and projections above it, of a chain that
/// ends in a table scan by the primary key (or every row) — and the hash
/// joins probing `tables` above it, for their left sides; `None` for
/// anything else.
fn chain<'p>(
    plan: &'p Plan,
    tables: Option<&Tables>,
) -> Option<(&'p Plan, Vec<(Step<'p>, &'p Plan)>)> {
    match plan {
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo:
                JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    build_left: false,
                    ..
                },
        } if probing(*kind) => {
            let Some(Built::Table(table)) = tables?.get(&address(plan)) else {
                return None;
            };
            let (scan, mut steps) = chain(left, tables)?;
            let probe = Probe::new(
                table.clone(),
                left.width(),
                left_keys,
                right_keys,
                *kind,
                on.as_ref(),
                right.width(),
            );
            steps.push((Step::Probe(Box::new(probe)), plan));
            Some((scan, steps))
        }
        Plan::Join {
            left,
            right,
            kind,
            on,
            algo: algo @ JoinAlgo::Lookup,
        } if probing(*kind) => {
            tables?;
            let (scan, mut steps) = chain(left, tables)?;
            let lookup = Lookup {
                right,
                kind: *kind,
                on: on.as_ref(),
                algo,
                widths: (left.width(), right.width()),
                point: crate::exec::KeyLookup::of(right),
                cost: std::sync::OnceLock::new(),
            };
            steps.push((Step::Lookup(Box::new(lookup)), plan));
            Some((scan, steps))
        }
        // A foreign scan whose connector reads columns (PLAN.md §M24, gh
        // #54); not under a limit (sent to the source, read as rows).
        Plan::Foreign {
            source,
            filter,
            limit: None,
            ..
        } if source.batches() => {
            let steps = filter.iter().map(|f| (Step::Filter(f), plan)).collect();
            Some((plan, steps))
        }
        // Another database's rows, collected.
        Plan::Beside { .. } => Some((plan, Vec::new())),
        Plan::Scan { access, filter, .. } => {
            // (A backward scan is read row by row: `exec::scan_where`.)
            if access.secondary().is_some() || access.is_backward() {
                return None;
            }
            let steps = filter.iter().map(|f| (Step::Filter(f), plan)).collect();
            Some((plan, steps))
        }
        Plan::Filter { input, predicate }
        | Plan::Secure {
            input,
            policy: predicate,
        } => {
            let (scan, mut steps) = chain(input, tables)?;
            steps.push((Step::Filter(predicate), plan));
            Some((scan, steps))
        }
        Plan::Project { input, exprs } => {
            let (scan, mut steps) = chain(input, tables)?;
            steps.push((Step::Project(exprs), plan));
            Some((scan, steps))
        }
        _ => None,
    }
}

/// A scan's key ranges read in turn (`part IN (…)`, gh #42): each
/// range's batches begun as the one before ends.
struct InTurn<'a> {
    storage: std::sync::Arc<dyn crate::storage::TableStorage>,
    /// The scan, its range the next's to be set.
    scan: crate::storage::Scan<'a>,
    current: Box<dyn crate::storage::BatchSource + 'a>,
    more: std::vec::IntoIter<KeyRange>,
}

impl<'a> InTurn<'a> {
    /// The next range's batches; `false` past the last.
    fn advance(&mut self) -> Result<bool> {
        let Some((start, end, _)) = self.more.next() else {
            return Ok(false);
        };
        let s = &self.scan;
        self.current = self.storage.batches(crate::storage::Scan {
            txn: s.txn,
            table: s.table,
            start,
            end,
            wanted: s.wanted,
            validated: s.validated,
            bounds: s.bounds.clone(),
            dicts: s.dicts.clone(),
            fragment: s.fragment.clone(),
        })?;
        Ok(true)
    }
}

impl crate::storage::BatchSource for InTurn<'_> {
    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.current.next_batch(max)? {
                return Ok(Some(b));
            }
            if !self.advance()? {
                return Ok(None);
            }
        }
    }

    fn next_batch_tested(
        &mut self,
        max: usize,
        first: &[bool],
        test: &mut dyn FnMut(&Batch) -> Result<Sel>,
    ) -> Result<Option<(Batch, usize, bool)>> {
        loop {
            if let Some(b) = self.current.next_batch_tested(max, first, test)? {
                return Ok(Some(b));
            }
            if !self.advance()? {
                return Ok(None);
            }
        }
    }
}

/// Another database's rows as batches: read there when the first is asked
/// for.
struct BesideBatches<'a> {
    there: &'a crate::beside::There,
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    rows: Option<Box<dyn Iterator<Item = Result<Row>>>>,
}

impl crate::storage::BatchSource for BesideBatches<'_> {
    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>> {
        let rows = match &mut self.rows {
            Some(rows) => rows,
            none => {
                let read = crate::exec::read_beside(self.there, self.plan, self.ctx)?;
                none.insert(Rc::new(read).iter())
            }
        };
        let some = rows.take(max).collect::<Result<Vec<Row>>>()?;
        Ok(batch_of_rows(some))
    }
}

/// The column ranges the filters right above a scan imply (before any
/// projection): conjuncts `column op constant`.
fn scan_bounds(steps: &[(Step, &Plan)], ctx: &Ctx) -> Vec<crate::storage::ColumnBound> {
    let mut out = Vec::new();
    for (step, _) in steps {
        match step {
            Step::Filter(p) => bounds_of(p, ctx, &mut out),
            Step::Keys(filters) => out.extend(filters.iter().map(|(c, f)| f.bound(*c))),
            Step::Project(_) | Step::Probe(_) | Step::Lookup(_) => break,
        }
    }
    out
}

fn bounds_of(e: &Expr, ctx: &Ctx, out: &mut Vec<crate::storage::ColumnBound>) {
    use std::ops::Bound::*;
    let constant = |e: &Expr| match e {
        Expr::Literal(v) => Some(v.clone()),
        Expr::Param(i) => ctx.params.get(*i).cloned(),
        _ => None,
    };
    match e {
        Expr::Binary(BinaryOp::And, l, r) => {
            bounds_of(l, ctx, out);
            bounds_of(r, ctx, out);
        }
        Expr::Binary(op, l, r) => {
            let (col, v, op) = match (&**l, &**r) {
                (Expr::Column(c), x) => match constant(x) {
                    Some(v) => (*c, v, *op),
                    None => return,
                },
                (x, Expr::Column(c)) => match constant(x) {
                    Some(v) => (*c, v, flipped(*op)),
                    None => return,
                },
                _ => return,
            };
            if v.is_null() {
                return;
            }
            let (lower, upper) = match op {
                BinaryOp::Eq => (Included(v.clone()), Included(v)),
                BinaryOp::Lt => (Unbounded, Excluded(v)),
                BinaryOp::LtEq => (Unbounded, Included(v)),
                BinaryOp::Gt => (Excluded(v), Unbounded),
                BinaryOp::GtEq => (Included(v), Unbounded),
                _ => return,
            };
            out.push(crate::storage::ColumnBound {
                column: col,
                lower,
                upper,
            });
        }
        _ => {}
    }
}

impl<'a> Pipeline<'a> {
    /// A pipeline for `plan` — when it is a chain that can run so, and
    /// vectorized execution is on.  `rows`: whether its output becomes
    /// rows (so a chain without a filter gains nothing — but a morsel of
    /// a parallel run, `range`).
    fn new(
        plan: &'a Plan,
        top: &'a Plan,
        ctx: &'a Ctx<'a>,
        outer: Option<&'a Env<'a>>,
        rows: bool,
        range: Option<Morsel>,
    ) -> Result<Option<Self>> {
        let max = crate::budget::batch_size();
        if max == 0 {
            return Ok(None);
        }
        let Some((scan, mut steps)) = chain(plan, Some(&ctx.join_tables.borrow())) else {
            return Ok(None);
        };
        // The key filters first: what they drop no step above sees.
        let keys = crate::keyfilter::of_scan(ctx, scan);
        let keyed = !keys.is_empty();
        if keyed {
            steps.insert(0, (Step::Keys(keys), scan));
        }
        // What a DISTINCT or a top-N above keeps (§M22 Q2): rows a store
        // narrowing them may pass over — none when key filters drop rows
        // it cannot see.
        let keep = (!keyed && ctx.txn.takes_fragments())
            .then(|| ctx.keeps.borrow().get(&address(plan)).cloned())
            .flatten();
        if rows
            && range.is_none()
            && keep.is_none()
            && !steps.iter().any(|(s, _)| {
                matches!(
                    s,
                    Step::Filter(_) | Step::Keys(_) | Step::Probe(_) | Step::Lookup(_)
                )
            })
        {
            return Ok(None);
        }
        let cx = Cx { ctx, outer };
        let (source, dict, late) = match scan {
            Plan::Beside { there, plan, .. } => {
                let source: Box<dyn crate::storage::BatchSource + 'a> = Box::new(BesideBatches {
                    there,
                    plan,
                    ctx,
                    rows: None,
                });
                (Some(source), None, None)
            }
            Plan::Foreign { source, .. } => {
                let parts = match range {
                    Some(Morsel::Part(p)) => {
                        let part = p.lock().unwrap_or_else(|e| e.into_inner()).take();
                        vec![part.ok_or_else(|| Error::internal("a part read twice"))?]
                    }
                    Some(Morsel::Keys(_)) => {
                        return Err(Error::internal("a foreign scan given a key range"));
                    }
                    None => {
                        let request = crate::exec::foreign_request(scan, ctx);
                        let call = CallContext::new(ctx.txn, ctx.registry);
                        match source.scan_columns(&call, &request)? {
                            Some(parts) => parts,
                            None => return Ok(None),
                        }
                    }
                };
                let source: Box<dyn crate::storage::BatchSource + 'a> = Box::new(ForeignBatches {
                    parts: parts.into_iter(),
                    current: None,
                });
                (Some(source), None, None)
            }
            Plan::Scan { table, access, .. } => {
                let dict = DictFilter::of(&steps);
                let wanted = ctx.needed.get(&(scan as *const Plan as usize));
                let late = match steps.first() {
                    // (A source that tests first has no dictionaries: a column
                    // table's does not test first, and the filter on dictionaries
                    // runs as before.)
                    Some((Step::Filter(p), _)) if ctx.profile.is_none() => {
                        Late::of(p, wanted, table.columns.len())
                    }
                    _ => None,
                };
                // Several ranges (`part IN (…)`, gh #42): read in turn.
                let (range, more) = match range {
                    Some(Morsel::Keys(r)) => (Some(r), Vec::new()),
                    Some(Morsel::Part(_)) => {
                        return Err(Error::internal("a table scan given a part"));
                    }
                    None => match crate::exec::key_ranges(table, access, &cx.env(&[]))? {
                        None => (None, Vec::new()),
                        Some((mut rs, _)) => {
                            let more = rs.split_off(rs.len().min(1));
                            (rs.pop(), more)
                        }
                    },
                };
                // The filters on the scan's own columns (those before the first
                // step that changes its rows), for a store that runs them where
                // the rows are kept (§M22 Q1).
                let fragment = match &range {
                    Some((_, _, None)) if ctx.txn.takes_fragments() => {
                        let filters: Vec<&Expr> = steps
                            .iter()
                            .map_while(|(s, _)| match s {
                                Step::Filter(p) => Some(Some(*p)),
                                Step::Keys(_) => Some(None),
                                Step::Project(_) | Step::Probe(_) | Step::Lookup(_) => None,
                            })
                            .flatten()
                            .collect();
                        let keep = keep.as_ref().map(|k| (plan, k));
                        let keys = match steps.first() {
                            Some((Step::Keys(keys), _)) => keys.as_slice(),
                            _ => &[],
                        };
                        crate::fragment::of(
                            table,
                            wanted.map(Vec::as_slice),
                            &filters,
                            keys,
                            keep,
                            ctx,
                        )
                    }
                    _ => None,
                };
                let source = match range {
                    None => None,
                    Some((start, end, _)) => {
                        let storage = crate::storage::of(table)?;
                        let scan = crate::storage::Scan {
                            txn: ctx.txn,
                            table,
                            start,
                            end,
                            wanted: wanted.map(Vec::as_slice),
                            validated: ctx.validated,
                            bounds: scan_bounds(&steps, ctx),
                            dicts: dict.as_ref().map(DictFilter::columns).unwrap_or_default(),
                            fragment,
                        };
                        if more.is_empty() {
                            Some(storage.batches(scan)?)
                        } else {
                            let first = storage.batches(crate::storage::Scan {
                                start: scan.start.clone(),
                                end: scan.end.clone(),
                                bounds: scan.bounds.clone(),
                                dicts: scan.dicts.clone(),
                                fragment: scan.fragment.clone(),
                                ..scan
                            })?;
                            Some(Box::new(InTurn {
                                storage,
                                scan,
                                current: first,
                                more: more.into_iter(),
                            })
                                as Box<dyn crate::storage::BatchSource + 'a>)
                        }
                    }
                };
                (source, dict, late)
            }
            _ => unreachable!("a chain ends in a scan"),
        };
        if let Some(p) = ctx.profile {
            let mut nodes: Vec<&Plan> = vec![scan];
            for (_, n) in &steps {
                if !nodes.iter().any(|m| std::ptr::eq(*m, *n)) {
                    nodes.push(n);
                }
            }
            for node in nodes {
                if !std::ptr::eq(node, top) {
                    p.record(node, Duration::ZERO, 0, 1);
                }
            }
        }
        Ok(Some(Self {
            source,
            scan,
            steps,
            top,
            cx,
            batch: FIRST_BATCH.min(max),
            max,
            dict,
            late,
            pending: std::cell::RefCell::new(Vec::new()),
            read: 0,
        }))
    }

    fn next(&mut self) -> Result<Option<Out>> {
        loop {
            let started = self.cx.ctx.profile.and_then(|p| p.clock());
            if let Some((input, from)) = self.pending.get_mut().pop() {
                return Ok(Some(match self.ran(&input, started, from) {
                    Some(out) => out,
                    None => continue,
                }));
            }
            let Some(source) = &mut self.source else {
                return Ok(None);
            };
            let next = match (&mut self.late, self.steps.first()) {
                (Some(late), Some((Step::Filter(p), _))) if late.on() => {
                    let cx = self.cx;
                    // The filter on dictionaries first, as the steps run it.
                    let dict = self.dict.as_ref().filter(|d| d.step == 0);
                    let got = source.next_batch_tested(self.batch, &late.first, &mut |b| {
                        let Some(d) = dict else {
                            return filter(p, b.clone(), cx).map(|f| f.sel);
                        };
                        let (b, all) = d.apply(b.clone(), cx, false);
                        match (all, &d.rest) {
                            (true, None) => Ok(b.sel),
                            (true, Some(rest)) => filter(rest, b, cx).map(|f| f.sel),
                            (false, _) => filter(p, b, cx).map(|f| f.sel),
                        }
                    })?;
                    if let Some((b, read, true)) = &got {
                        late.tested += *read as u64;
                        late.kept += b.len as u64;
                    }
                    got
                }
                _ => source.next_batch(self.batch)?.map(|b| {
                    let n = b.len;
                    (b, n, false)
                }),
            };
            let Some((input, read, tested)) = next else {
                return Ok(None);
            };
            crate::budget::charge_scans(read as u64)?;
            self.read += read as u64;
            self.batch = (self.batch * 2).min(self.max);
            // A batch tested by its first step goes on from the next.
            let from = usize::from(tested);
            match self.ran(&input, started, from) {
                Some(out) => return Ok(Some(out)),
                None => continue,
            }
        }
    }

    /// `input` through the steps from `from` on: a batch, or the rows of
    /// [`Pipeline::redo`] after an error (the parts it left pending
    /// dropped: the redo makes them), `None` when no row is left.
    fn ran(&self, input: &Batch, started: Option<Duration>, from: usize) -> Option<Out> {
        let mark = self.pending.borrow().len();
        match self.run(input, started, from) {
            Ok(b) if b.sel.is_empty() => None,
            Ok(b) => Some(Out::Batch(b)),
            Err(_) => {
                self.pending.borrow_mut().truncate(mark);
                Some(self.redo(input, from))
            }
        }
    }

    /// The steps over `input`, each node's rows (and time, its inputs'
    /// included) recorded under `EXPLAIN ANALYZE`.
    /// `from`: the first step to run (those before it ran as the batch was
    /// read).
    fn run(&self, input: &Batch, started: Option<Duration>, from: usize) -> Result<Batch> {
        let profile = self.cx.ctx.profile;
        let record = |node: &Plan, b: &Batch| {
            if let Some(p) = profile
                && !std::ptr::eq(node, self.top)
            {
                let spent = match (started, p.clock()) {
                    (Some(a), Some(b)) => b.saturating_sub(a),
                    _ => Duration::ZERO,
                };
                p.record(node, spent, b.sel.len() as u64, 0);
            }
        };
        let mut b = input.clone();
        let mut steps = self.steps.iter().enumerate().skip(from).peekable();
        if steps
            .peek()
            .is_none_or(|(_, (_, n))| !std::ptr::eq(*n, self.scan))
        {
            record(self.scan, &b);
        }
        while let Some((i, (step, node))) = steps.next() {
            let mut decided = None;
            if let Some(d) = &self.dict
                && d.step == i
            {
                let (tested, all) = d.apply(b, self.cx, true);
                b = tested;
                decided = all.then_some(&d.rest);
            }
            b = match (step, decided) {
                // Its leading conjuncts TRUE for every row left.
                (Step::Filter(_), Some(None)) => b,
                (Step::Filter(_), Some(Some(rest))) => filter(rest, b, self.cx)?,
                (Step::Filter(p), None) => filter(p, b, self.cx)?,
                (Step::Project(exprs), _) => project(exprs, b, self.cx)?,
                (Step::Keys(filters), _) => keep_keys(filters, b),
                (Step::Probe(p), _) => {
                    let (joined, rest) = p.apply(b, self.cx, probe_limit())?;
                    if let Some(rest) = rest {
                        self.pending.borrow_mut().push((rest, i));
                    }
                    joined
                }
                (Step::Lookup(l), _) => l.apply(b, self.cx)?,
            };
            if steps
                .peek()
                .is_none_or(|(_, (_, n))| !std::ptr::eq(*n, *node))
            {
                record(node, &b);
            }
        }
        Ok(b)
    }

    /// `input` through the steps a row at a time (after an error on the
    /// batch: a row at a time decides).
    fn redo(&self, input: &Batch, from: usize) -> Out {
        let mut rows = Vec::new();
        for i in input.sel.iter() {
            if let Err(e) = self.through(input.row(i), from, &mut rows) {
                return Out::Rows(rows, Some(e));
            }
        }
        Out::Rows(rows, None)
    }

    /// `row` through the steps from `from` on, the rows it gives appended
    /// to `out` (a join's, each in turn, before the error that stopped
    /// it).
    fn through(&self, mut row: Row, from: usize, out: &mut Vec<Row>) -> Result<()> {
        for (k, (step, _)) in self.steps.iter().enumerate().skip(from) {
            match step {
                Step::Keys(filters) => {
                    if !crate::keyfilter::passes(filters, &row) {
                        return Ok(());
                    }
                }
                Step::Filter(p) => {
                    if !p.holds(&self.cx.env(&row))? {
                        return Ok(());
                    }
                }
                Step::Project(exprs) => {
                    let e = self.cx.env(&row);
                    row = exprs.iter().map(|x| x.eval(&e)).collect::<Result<Row>>()?;
                }
                Step::Probe(p) => {
                    let mut joined = Vec::new();
                    let r = p.rows(vec![row], self.cx, &mut joined);
                    for j in joined {
                        self.through(j, k + 1, out)?;
                    }
                    return r;
                }
                Step::Lookup(l) => {
                    for j in l.rows(row, self.cx) {
                        self.through(j?, k + 1, out)?;
                    }
                    return Ok(());
                }
            }
        }
        out.push(row);
        Ok(())
    }
}

/// Whether the chain `plan` gains from running on workers: it filters or
/// joins, or many of its rows are read (no `LIMIT` stops it within
/// [`SERIAL_ROWS`]: decoding them is the work).  A filter of the key
/// range's own conditions ([`Access::serves`]) drops no row: under a
/// `LIMIT` the range is read on one thread, as far as the limit (a
/// parallel round would read a morsel a worker first: §M14.28 L5's
/// YCSB E, 50 rows from a key in 2.5 ms instead of ~60 µs).
fn filters_or_probes(plan: &Plan, ctx: &Ctx) -> bool {
    let bounded = ctx
        .bounds
        .borrow()
        .get(&(plan as *const Plan as usize))
        .is_some_and(|&k| k <= SERIAL_ROWS);
    chain(plan, Some(&ctx.join_tables.borrow())).is_some_and(|(scan, steps)| {
        let served = |f: &Expr| {
            let Plan::Scan { table, access, .. } = scan else {
                return false;
            };
            let mut parts = Vec::new();
            crate::binder::conjuncts(f.clone(), &mut parts);
            parts.iter().all(|p| access.serves(table, p))
        };
        !bounded
            || steps.iter().any(|(s, _)| match s {
                Step::Filter(f) => !served(f),
                Step::Probe(_) | Step::Lookup(_) => true,
                _ => false,
            })
    })
}

/// `plan` run vectorized, as rows — when it can be (see [`Pipeline`]).
pub fn rows<'a>(
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Rows<'a>>> {
    rows_spare(plan, ctx, outer, 0)
}

/// [`rows`], each row with room for `spare` more values.
pub fn rows_spare<'a>(
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    spare: usize,
) -> Result<Option<Rows<'a>>> {
    if outer.is_some() && looks_up(plan) || reads_one(plan) {
        return Ok(None);
    }
    let tables = prepare(plan, ctx, outer)?;
    let filters = filters_or_probes(plan, ctx);
    if filters
        && crate::budget::batch_size() > 0
        && let Some(work) = Morsels::new(plan, &[], ctx, outer, ROW_MORSELS_PER_WORKER)?
    {
        count_parallel_run();
        return Ok(Some(Box::new(ParallelRows {
            work,
            plan,
            spare,
            next: 0,
            rows: std::collections::VecDeque::new(),
            err: None,
            done: false,
            serial: None,
        })));
    }
    let Some(pipe) = Pipeline::new(plan, plan, ctx, outer, true, None)? else {
        tables.keep();
        return Ok(None);
    };
    Ok(Some(Box::new(BatchRows {
        pipe,
        spare,
        batch: None,
        pos: 0,
        pending: std::collections::VecDeque::new(),
        err: None,
        done: false,
    })))
}

/// Whether `plan` is a chain over a scan that reads one row at most, by its
/// whole key: got, not scanned, by the row path (gh #74).
fn reads_one(plan: &Plan) -> bool {
    chain(plan, None).is_some_and(|(scan, _)| {
        matches!(scan, Plan::Scan { table, access, .. } if crate::exec::by_whole_key(table, access))
    })
}

/// Whether `plan` is a chain over a scan by key values read from the row
/// around it — an index nested loop's lookup, a few rows a time: what a
/// pipeline costs to set up (a builder a column, a batch's room each) is
/// more than they take, so a row at a time reads them (PLAN.md §M14.33
/// R4).
fn looks_up(plan: &Plan) -> bool {
    let outer = |e: &Expr| {
        let mut found = false;
        e.walk(&mut |x| found |= matches!(x, Expr::Outer { .. }));
        found
    };
    chain(plan, None).is_some_and(|(scan, _)| {
        matches!(
            scan,
            Plan::Scan { access: Access::Key { prefix, .. }, .. } if prefix.iter().any(outer)
        )
    })
}

/// A result as batches ([`batches`]).
pub type Batches<'a> = Box<dyn Iterator<Item = Result<Batch>> + 'a>;

/// `plan` run vectorized, as batches — when it can be (see [`Pipeline`];
/// not row by row, `batch_size` 0): the rows, their order and the errors
/// of [`rows`], for a sink that takes columns (a columnar result) without
/// a value per cell.  A batch run again row by row comes as a batch of
/// those rows; the batches of a parallel run come in key order.
pub fn batches<'a>(
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Batches<'a>>> {
    if crate::budget::batch_size() == 0 {
        return Ok(None);
    }
    let tables = prepare(plan, ctx, outer)?;
    let filters = filters_or_probes(plan, ctx);
    if filters && let Some(work) = Morsels::new(plan, &[], ctx, outer, ROW_MORSELS_PER_WORKER)? {
        count_parallel_run();
        return Ok(Some(Box::new(ParallelBatches {
            work,
            plan,
            next: 0,
            batches: std::collections::VecDeque::new(),
            err: None,
            done: false,
            serial: None,
        })));
    }
    let Some(pipe) = Pipeline::new(plan, plan, ctx, outer, false, None)? else {
        tables.keep();
        return Ok(None);
    };
    Ok(Some(Box::new(PipeBatches {
        pipe,
        err: None,
        done: false,
    })))
}

/// A pipeline's batches, those run again row by row as batches of their
/// rows.
struct PipeBatches<'a> {
    pipe: Pipeline<'a>,
    err: Option<Error>,
    done: bool,
}

impl Iterator for PipeBatches<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        loop {
            if self.done {
                return None;
            }
            if let Some(e) = self.err.take() {
                self.done = true;
                return Some(Err(e));
            }
            match self.pipe.next() {
                Ok(Some(Out::Batch(b))) if b.sel.is_empty() => {}
                Ok(Some(Out::Batch(b))) => return Some(Ok(b)),
                Ok(Some(Out::Rows(rows, err))) => {
                    self.err = err;
                    if let Some(b) = batch_of_rows(rows) {
                        return Some(Ok(b));
                    }
                }
                Ok(None) => {
                    self.done = true;
                    return None;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// A pipeline's batches as rows.
struct BatchRows<'a> {
    pipe: Pipeline<'a>,
    spare: usize,
    batch: Option<Batch>,
    pos: usize,
    pending: std::collections::VecDeque<Row>,
    err: Option<Error>,
    done: bool,
}

impl Iterator for BatchRows<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if self.done {
                return None;
            }
            if let Some(r) = self.pending.pop_front() {
                return Some(Ok(r));
            }
            if let Some(e) = self.err.take() {
                self.done = true;
                return Some(Err(e));
            }
            if let Some(b) = &self.batch
                && self.pos < b.sel.len()
            {
                let i = b.sel.nth(self.pos);
                self.pos += 1;
                return Some(Ok(b.row_spare(i, self.spare)));
            }
            self.batch = None;
            match self.pipe.next() {
                Ok(Some(Out::Batch(b))) => {
                    self.batch = Some(b);
                    self.pos = 0;
                }
                Ok(Some(Out::Rows(rows, err))) => {
                    self.pending = rows.into();
                    self.err = err;
                }
                Ok(None) => {
                    self.done = true;
                    return None;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

// -------------------------------------------------------------- aggregates

/// An aggregate without the batch capability, fed row by row.
struct PerGroup {
    agg: AggRef,
    accs: Vec<Box<dyn Accumulator>>,
}

impl GroupAccumulator for PerGroup {
    fn resize(&mut self, groups: usize) {
        while self.accs.len() < groups {
            self.accs.push(self.agg.start());
        }
    }

    fn update(&mut self, rows: &[u32], groups: &[u32], args: &[&Vector]) -> Result<()> {
        let mut vals = Vec::with_capacity(args.len());
        for (&r, &g) in rows.iter().zip(groups) {
            vals.clear();
            vals.extend(args.iter().map(|a| a.value(r as usize)));
            self.accs[g as usize].add(&vals)?;
        }
        Ok(())
    }

    fn finish(&mut self, group: usize) -> Result<Value> {
        self.accs[group].finish()
    }
}

/// Group numbers by key.
enum Keys {
    /// No `GROUP BY`: one group.
    Total,
    /// One integer key (`NULL`'s group apart).
    Int(crate::keytable::IntKeys, Option<u32>),
    /// Any keys: found by their hashes, compared with `seen`'s.
    Any(crate::keytable::KeyTable),
}

/// A vectorized aggregate's state.
struct Grouping<'a> {
    group: &'a [Expr],
    aggs: &'a [Agg],
    keys: Keys,
    /// Each group's key, in the order the groups were first seen.
    seen: Vec<Vec<Value>>,
    accs: Vec<Box<dyn GroupAccumulator>>,
    /// The groups the accumulators have room for.
    room: usize,
    bytes: usize,
    /// The bytes a group's states take, as the accumulators tell
    /// ([`GroupAccumulator::group_bytes`]).
    state_bytes: usize,
    limit: usize,
    parts: Option<crate::spill::Partitions>,
}

use crate::keytable::KeyRef;

/// Room for at least `n` groups in `accs`, which have room for `room`:
/// grown by half again (not a group at a time, a call an accumulator).
fn make_room(accs: &mut [Box<dyn GroupAccumulator>], room: &mut usize, n: usize) {
    if n > *room {
        *room = n.max(*room + *room / 2).max(16);
        for a in accs {
            a.resize(*room);
        }
    }
}

impl<'a> Grouping<'a> {
    fn new(group: &'a [Expr], aggs: &'a [Agg]) -> Self {
        let mut g = Grouping {
            group,
            aggs,
            keys: match group.len() {
                0 => Keys::Total,
                _ => Keys::Any(Default::default()),
            },
            seen: Vec::new(),
            accs: aggs
                .iter()
                .map(|a| {
                    a.func.grouped().unwrap_or_else(|| {
                        Box::new(PerGroup {
                            agg: a.func.clone(),
                            accs: Vec::new(),
                        })
                    })
                })
                .collect(),
            room: 0,
            bytes: 0,
            state_bytes: 0,
            limit: crate::budget::work_mem(),
            parts: None,
        };
        g.state_bytes = g.accs.iter().map(|a| a.group_bytes()).sum();
        g
    }

    /// The group of the row with key `key` (made if new), or `None` when
    /// the row goes to a partition (past work_mem, as a row would).
    fn group_of(&mut self, key: KeyRef, int: Option<Option<i64>>) -> Option<u32> {
        // An integer key: looked up and placed in one probe.
        if let (Keys::Int(m, _), Some(Some(i))) = (&mut self.keys, int) {
            if let Some(g) = m.get(i) {
                return Some(g);
            }
            let size = crate::spill::INT_KEY_BYTES + self.state_bytes;
            if self.parts.is_some()
                || (self.bytes + size > self.limit && crate::spill::MAX_LEVEL > 0)
            {
                return None;
            }
            self.bytes += size;
            let g = self.seen.len() as u32;
            m.insert(i, g);
            self.seen.push(vec![Value::Int(i)]);
            make_room(&mut self.accs, &mut self.room, self.seen.len());
            return Some(g);
        }
        let mut hash = 0;
        let found = match (&self.keys, int) {
            (Keys::Total, _) => self.seen.first().map(|_| 0),
            (Keys::Int(_, null), Some(None)) => *null,
            (Keys::Any(t), _) => {
                hash = key.hash(&t.state);
                t.find(hash, |g| key.eq(&self.seen[g as usize]))
            }
            (Keys::Int(..), _) => unreachable!("an integer key"),
        };
        if found.is_some() {
            return found;
        }
        let key = key.to_vec();
        let size = crate::spill::row_bytes(&key) + self.state_bytes;
        if self.parts.is_some()
            || (self.bytes + size > self.limit
                && crate::spill::MAX_LEVEL > 0
                && !self.group.is_empty())
        {
            return None;
        }
        self.bytes += size;
        let g = self.seen.len() as u32;
        match (&mut self.keys, int) {
            (Keys::Total, _) => {}
            (Keys::Int(_, null), _) => *null = Some(g),
            (Keys::Any(t), _) => t.insert(hash),
        }
        self.seen.push(key);
        make_room(&mut self.accs, &mut self.room, self.seen.len());
        Some(g)
    }

    /// Switches integer keys to any keys.
    fn widen(&mut self) {
        if let Keys::Int(..) = self.keys {
            let mut t = crate::keytable::KeyTable::default();
            for k in &self.seen {
                t.insert(KeyRef::Values(k).hash(&t.state));
            }
            self.keys = Keys::Any(t);
        }
    }

    /// Adds the rows `sel` of a batch whose group keys and aggregate
    /// arguments are `keys` and `args`; `row` makes a row's input row (for
    /// a partition).
    fn add(
        &mut self,
        sel: &Sel,
        keys: &[Rc<Vector>],
        args: &[Vec<Rc<Vector>>],
        row: &dyn Fn(usize) -> Row,
    ) -> Result<()> {
        // A grand total over a whole batch: each aggregate fed at once.
        if let (Keys::Total, Sel::All(len)) = (&self.keys, sel) {
            let g = self
                .group_of(KeyRef::Values(&[]), None)
                .expect("a grand total stays in memory");
            for ((agg, acc), args) in self.aggs.iter().zip(&mut self.accs).zip(args) {
                let refs: Vec<&Vector> = args.iter().map(|a| &**a).collect();
                acc.update_all(*len, g, !agg.func.keeps_nulls(), &refs)?;
            }
            return Ok(());
        }
        // A single integer key: hashed as an integer.
        let int_key = match keys {
            [k] if matches!(**k, Vector::Int(..)) => {
                if self.seen.is_empty() && matches!(self.keys, Keys::Any(_)) {
                    self.keys = Keys::Int(Default::default(), None);
                }
                matches!(self.keys, Keys::Int(..))
            }
            _ => {
                self.widen();
                false
            }
        };
        let mut rows = Vec::with_capacity(sel.len());
        let mut groups = Vec::with_capacity(sel.len());
        for i in sel.iter() {
            let key = KeyRef::Batch(keys, i);
            let int = int_key.then(|| (!keys[0].is_null(i)).then(|| keys[0].value(i)));
            let int = int.map(|v| match v {
                Some(Value::Int(x)) => Some(x),
                _ => None,
            });
            match self.group_of(key, int) {
                Some(g) => {
                    rows.push(i as u32);
                    groups.push(g);
                }
                None => self
                    .parts
                    .get_or_insert_with(|| crate::spill::Partitions::new(0))
                    .push(&key.to_vec(), &row(i))?,
            }
        }
        for ((agg, acc), args) in self.aggs.iter().zip(&mut self.accs).zip(args) {
            let refs: Vec<&Vector> = args.iter().map(|a| &**a).collect();
            match refs.first() {
                Some(first) if !agg.func.keeps_nulls() => {
                    let (mut r, mut g) = (Vec::new(), Vec::new());
                    for (&row, &grp) in rows.iter().zip(&groups) {
                        if !first.is_null(row as usize) {
                            r.push(row);
                            g.push(grp);
                        }
                    }
                    acc.update(&r, &g, &refs)?;
                }
                _ => acc.update(&rows, &groups, &refs)?,
            }
        }
        // A state's kind may follow its first rows.
        self.state_bytes = self.accs.iter().map(|a| a.group_bytes()).sum();
        Ok(())
    }

    /// Adds one row, evaluated a row at a time.
    fn add_row(&mut self, row: &Row, cx: Cx) -> Result<()> {
        let e = cx.env(row);
        let keys = self
            .group
            .iter()
            .map(|g| g.eval(&e).map(|v| Rc::new(Vector::Const(v))))
            .collect::<Result<Vec<_>>>()?;
        let args = self
            .aggs
            .iter()
            .map(|a| {
                a.args
                    .iter()
                    .map(|x| x.eval(&e).map(|v| Rc::new(Vector::Const(v))))
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;
        self.widen();
        self.add(&Sel::All(1), &keys, &args, &|_| row.clone())
    }
}

/// Feeds a pipeline's rows to `g`, calling `after` after each batch.
fn feed<'a>(
    g: &mut Grouping<'a>,
    pipe: &mut Pipeline,
    cx: Cx,
    after: &mut dyn FnMut(&mut Grouping<'a>) -> Result<()>,
) -> Result<()> {
    let (group, aggs) = (g.group, g.aggs);
    while let Some(out) = pipe.next()? {
        match out {
            Out::Batch(b) => {
                let eval_all = || -> Result<(Vec<Rc<Vector>>, Vec<Vec<Rc<Vector>>>)> {
                    let keys = group
                        .iter()
                        .map(|x| eval(x, &b, &b.sel, cx))
                        .collect::<Result<Vec<_>>>()?;
                    let args = aggs
                        .iter()
                        .map(|a| {
                            a.args
                                .iter()
                                .map(|x| eval(x, &b, &b.sel, cx))
                                .collect::<Result<Vec<_>>>()
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok((keys, args))
                };
                match eval_all() {
                    Ok((keys, args)) => g.add(&b.sel, &keys, &args, &|i| b.row(i))?,
                    // A row at a time decides.
                    Err(_) => {
                        for i in b.sel.iter() {
                            g.add_row(&b.row(i), cx)?;
                        }
                    }
                }
            }
            Out::Rows(rows, err) => {
                for row in &rows {
                    g.add_row(row, cx)?;
                }
                if let Some(e) = err {
                    return Err(e);
                }
            }
        }
        after(g)?;
    }
    Ok(())
}

/// The groups' rows: key, then each aggregate's result.
fn finish(g: &mut Grouping) -> Result<Vec<Row>> {
    if g.seen.is_empty() && g.group.is_empty() {
        g.seen.push(Vec::new()); // aggregates over no rows
        for a in &mut g.accs {
            a.resize(1);
        }
    }
    let mut done = Vec::with_capacity(g.seen.len());
    for (i, key) in std::mem::take(&mut g.seen).into_iter().enumerate() {
        let mut row = key;
        for a in &mut g.accs {
            row.push(a.finish(i)?);
        }
        done.push(row);
    }
    Ok(done)
}

/// `GROUP BY group` with `aggs` over `input`, vectorized — when the input
/// is a pipeline and no aggregate has `DISTINCT` or `ORDER BY`.
pub fn aggregate<'a>(
    input: &'a Plan,
    top: &'a Plan,
    group: &'a [Expr],
    aggs: &'a [Agg],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Rows<'a>>> {
    if aggs.iter().any(|a| a.distinct || !a.order.is_empty()) {
        return distinct_aggregate(input, top, group, aggs, ctx, outer);
    }
    let tables = prepare(input, ctx, outer)?;
    if let Some(rows) = parallel_aggregate(input, top, group, aggs, ctx, outer)? {
        return Ok(Some(rows));
    }
    let Some(mut pipe) = Pipeline::new(input, top, ctx, outer, false, None)? else {
        tables.keep();
        return Ok(None);
    };
    drop(tables);
    let cx = Cx { ctx, outer };
    let mut g = Grouping::new(group, aggs);
    feed(&mut g, &mut pipe, cx, &mut |_| Ok(()))?;
    let done = finish(&mut g)?;
    let runs = match g.parts.take() {
        Some(p) => p.seal()?,
        None => Vec::new(),
    };
    Ok(Some(Box::new(done.into_iter().map(Ok).chain(
        runs.into_iter().flat_map(move |run| {
            match crate::exec::aggregate(Box::new(run.iter()), group, aggs, ctx, outer, 1) {
                Ok(rows) => rows,
                Err(e) => Box::new(std::iter::once(Err(e))),
            }
        }),
    ))))
}

/// `GROUP BY group` with `aggs` that are all `DISTINCT` over the same
/// arguments (`count(DISTINCT x)`), in two groupings: the input grouped by
/// `group` and the arguments — the distinct values, vectorized and on the
/// workers as any grouping — then those rows by `group` with the
/// aggregates over each value once.  The groups come in the order a
/// single pass sees them: the first rows grouped give each group's first
/// value first.  (DuckDB and ClickHouse rewrite a lone distinct aggregate
/// the same way.)  `None` for other aggregates (each its own set, a row
/// at a time) or when the input is not a pipeline.
fn distinct_aggregate<'a>(
    input: &'a Plan,
    top: &'a Plan,
    group: &'a [Expr],
    aggs: &'a [Agg],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Rows<'a>>> {
    let Some(first) = aggs.first() else {
        return Ok(None);
    };
    let alike =
        |a: &Agg| a.distinct && a.order.is_empty() && !a.args.is_empty() && a.args == first.args;
    if !aggs.iter().all(|a| alike(a) && a.func.order_free()) {
        return Ok(None);
    }
    let n = group.len();
    let width = first.args.len();
    let keys: Vec<Expr> = group.iter().chain(&first.args).cloned().collect();
    let Some(rows) = aggregate(input, top, &keys, &[], ctx, outer)? else {
        return Ok(None);
    };
    let rows = rows.collect::<Result<Vec<Row>>>()?;
    let by: Vec<Expr> = (0..n).map(Expr::Column).collect();
    let once: Vec<Agg> = aggs
        .iter()
        .map(|a| Agg {
            func: a.func.clone(),
            args: (n..n + width).map(Expr::Column).collect(),
            distinct: false,
            order: Vec::new(),
        })
        .collect();
    let mut g = Grouping::new(&by, &once);
    let mut rows = rows.into_iter().peekable();
    while rows.peek().is_some() {
        let chunk: Vec<Row> = rows.by_ref().take(DISTINCT_CHUNK).collect();
        let b = batch_of_rows(chunk.clone()).expect("rows");
        let keys = b.cols[..n].to_vec();
        let args: Vec<Vec<Rc<Vector>>> = once.iter().map(|_| b.cols[n..].to_vec()).collect();
        g.add(&b.sel, &keys, &args, &|i| chunk[i].clone())?;
    }
    let mut done = finish(&mut g)?;
    if let Some(p) = g.parts.take() {
        for run in p.seal()? {
            let rows = crate::exec::aggregate(Box::new(run.iter()), &by, &once, ctx, outer, 1)?;
            for r in rows {
                done.push(r?);
            }
        }
    }
    Ok(Some(Box::new(done.into_iter().map(Ok))))
}

/// The distinct rows a batch at a time into a distinct aggregate's
/// second grouping.
const DISTINCT_CHUNK: usize = 1024;

// ---------------------------------------------------------------- parallel

/// Morsels per worker: enough that one slow morsel does not keep the rest
/// waiting.
const MORSELS_PER_WORKER: usize = 4;

/// The parts of the keys' hashes the morsels' groups are merged by, on
/// the workers (ClickHouse's two-level tables have 256).
const MERGE_PARTS: usize = 64;

/// Partial groups from this many on are merged on the workers.
const PARALLEL_MERGE: usize = 16_384;

/// The merge part of key `k`: bits of its hash a hash table's slots and
/// tags do not lean on.
fn merge_part(hasher: &MixState, k: &[Value]) -> usize {
    use std::hash::BuildHasher;
    ((hasher.hash_one(k) >> 32) as usize) & (MERGE_PARTS - 1)
}

/// A morsel's groups of one merge part: their keys, each aggregate's
/// partial states, and where the morsel first saw each.
struct Bucket {
    keys: Vec<Vec<Value>>,
    states: Vec<Vec<Value>>,
    places: Vec<u32>,
    /// Each group's morsel, first seen there (with its place there, its
    /// rank); none for an ordered morsel's edges (their morsel's).
    morsels: Vec<u32>,
}

/// The morsels' groups (in key order) merged on the workers, a merge part
/// each, and finished: the rows a single pass gives, in its order — each
/// group where it was first seen (its first morsel, its place there), the
/// first error by that order.  A morsel's groups in scratch ([`Spilled`])
/// are read back by part, before those it kept.  Rows past half of
/// `work_mem` in all come a part at a time instead, each part's in that
/// order — those that did not fit beside the others' from scratch.
fn merge_parallel(
    cells: &[Vec<std::sync::Mutex<Option<Bucket>>>],
    spills: &[Option<Spilled>],
    width: usize,
    aggs: &[Agg],
    work: &Morsels,
    spend: &Spend,
) -> Result<Rows<'static>> {
    // (A rank: the morsel, the place there.  An error's: 0 while merging —
    // every merge comes before any finish — 1 while finishing.)
    type Rank = (u32, u32);
    /// A part's rows: in memory with their ranks, or in scratch.
    enum Merged {
        Memory(Vec<(Rank, Row)>),
        Run(std::sync::Arc<crate::spill::Sealed>),
    }
    type Done = (Merged, usize, Option<((u8, Rank), Error)>);
    let (ctx, shared, workers) = (work.ctx, work.shared, work.workers);
    let results = on_workers(ctx, shared, workers, MERGE_PARTS, false, &|_,
                                                                         b|
     -> Result<
        Done,
    > {
        let mut map: HashMap<Vec<Value>, u32, MixState> = HashMap::default();
        let mut ranks: Vec<Rank> = Vec::new();
        let mut accs: Vec<Box<dyn GroupAccumulator>> = aggs
            .iter()
            .map(|a| a.func.grouped().expect("combinable"))
            .collect();
        let per_group: usize = accs.iter().map(|a| a.group_bytes()).sum();
        let mut size = 0;
        let mut room = 0;
        let mut add = |m: u32,
                       key: Vec<Value>,
                       i: u32,
                       states: &mut dyn Iterator<Item = Value>|
         -> Option<((u8, Rank), Error)> {
            let next = ranks.len() as u32;
            let mut fresh = false;
            let gid = *map.entry(key).or_insert_with_key(|k| {
                fresh = true;
                size += crate::spill::row_bytes(k) + per_group;
                next
            });
            if fresh {
                ranks.push((m, i));
                make_room(&mut accs, &mut room, ranks.len());
            } else {
                // (The parts come by worker, not in rank order.)
                let r = &mut ranks[gid as usize];
                *r = (*r).min((m, i));
            }
            for acc in accs.iter_mut() {
                let st = states.next().unwrap_or(Value::Null);
                if let Err(e) = acc.combine(gid as usize, st) {
                    return Some(((0, (m, i)), e));
                }
            }
            None
        };
        for (c, cell) in cells[b].iter().enumerate() {
            if let Some(sp) = &spills[c] {
                for flush in &sp.flushes {
                    let (from, to) = flush[b];
                    for row in sp.run.range(from, to) {
                        let mut row = row?;
                        let states = row.split_off(1 + width);
                        let Value::Int(rank) = row[0] else {
                            return Err(Error::internal("a spilled group's place"));
                        };
                        row.remove(0);
                        let (m, i) = ((rank >> 32) as u32, rank as u32);
                        if let Some(err) = add(m, row, i, &mut states.into_iter()) {
                            return Ok((Merged::Memory(Vec::new()), 0, Some(err)));
                        }
                    }
                }
            }
            let Some(bucket) = cell.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                continue;
            };
            let mut states: Vec<std::vec::IntoIter<Value>> =
                bucket.states.into_iter().map(Vec::into_iter).collect();
            for ((key, &i), &m) in bucket
                .keys
                .into_iter()
                .zip(&bucket.places)
                .zip(&bucket.morsels)
            {
                let mut row_states = states.iter_mut().map(|s| s.next().unwrap_or(Value::Null));
                if let Some(err) = add(m, key, i, &mut row_states) {
                    return Ok((Merged::Memory(Vec::new()), 0, Some(err)));
                }
            }
        }
        let mut keys: Vec<Vec<Value>> = vec![Vec::new(); ranks.len()];
        for (k, g) in map {
            keys[g as usize] = k;
        }
        // In first-seen order: by rank (the parts came by morsel or by
        // worker, so the numbering may not be).
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_unstable_by_key(|&g| ranks[g]);
        let mut rows = Vec::with_capacity(keys.len());
        let mut failed = None;
        for g in order {
            let mut row = std::mem::take(&mut keys[g]);
            for a in &mut accs {
                match a.finish(g) {
                    Ok(v) => row.push(v),
                    Err(e) => {
                        failed = Some(((1, ranks[g]), e));
                        break;
                    }
                }
            }
            if failed.is_some() {
                break;
            }
            rows.push((ranks[g], row));
        }
        if failed.is_some() || spend.keep(&spend.merged, size) {
            return Ok((Merged::Memory(rows), size, failed));
        }
        let mut run = crate::spill::Run::new()?;
        for (_, row) in rows {
            run.push(&row)?;
        }
        Ok((Merged::Run(run.seal()?), size, None))
    });
    let mut parts = Vec::with_capacity(MERGE_PARTS);
    let mut total = 0;
    let mut first_err: Option<((u8, Rank), Error)> = None;
    for r in results {
        let (merged, size, err) = match r {
            Some(r) => r?,
            None => return Err(Error::internal("a merge part not run")),
        };
        total += size;
        parts.push(merged);
        if let Some((rank, e)) = err
            && first_err.as_ref().is_none_or(|(r, _)| rank < *r)
        {
            first_err = Some((rank, e));
        }
    }
    if let Some((_, e)) = first_err {
        return Err(e);
    }
    if total <= spend.half {
        // All in memory: in the order a single pass gives.
        let mut all = Vec::new();
        for p in parts {
            match p {
                Merged::Memory(rows) => all.extend(rows),
                Merged::Run(_) => return Err(Error::internal("a merge part in scratch")),
            }
        }
        all.sort_unstable_by_key(|(rank, _)| *rank);
        return Ok(Box::new(all.into_iter().map(|(_, row)| Ok(row))));
    }
    Ok(Box::new(parts.into_iter().flat_map(
        |p| -> Box<dyn Iterator<Item = Result<Row>>> {
            match p {
                Merged::Memory(rows) => Box::new(rows.into_iter().map(|(_, row)| Ok(row))),
                Merged::Run(run) => Box::new(run.iter()),
            }
        },
    )))
}

static PARALLEL_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// [`PARALLEL_RUNS`] of the statements this thread ran.
    static PARALLEL_RUNS_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// One more run in parallel.
fn count_parallel_run() {
    PARALLEL_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    PARALLEL_RUNS_HERE.with(|n| n.set(n.get() + 1));
}

/// How many aggregates and pipelines this process has run in parallel
/// (for tests and diagnostics).
pub fn parallel_runs() -> u64 {
    PARALLEL_RUNS.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`parallel_runs`] of the statements run on this thread (a test's, not
/// counting the tests beside it).
pub fn parallel_runs_here() -> u64 {
    PARALLEL_RUNS_HERE.with(std::cell::Cell::get)
}

static ADAPTIVE_LOOKUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many adaptive joins this process has run as lookups
/// ([`crate::plan::Adaptive`]; for tests and diagnostics).
pub fn adaptive_lookups() -> u64 {
    ADAPTIVE_LOOKUPS.load(std::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    /// [`ADAPTIVE_LOOKUPS`] of the statements this thread ran.
    static ADAPTIVE_LOOKUPS_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// [`adaptive_lookups`] of the statements run on this thread (a test's,
/// not counting the tests beside it).
pub fn adaptive_lookups_here() -> u64 {
    ADAPTIVE_LOOKUPS_HERE.with(std::cell::Cell::get)
}

pub(crate) fn note_adaptive_lookups() {
    ADAPTIVE_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ADAPTIVE_LOOKUPS_HERE.with(|n| n.set(n.get() + 1));
}

static PROBE_CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times a hash join's probe left a batch's rows for later, its
/// matches past [`probe_limit`] (for tests and diagnostics).
pub fn probe_cuts() -> u64 {
    PROBE_CUTS.load(std::sync::atomic::Ordering::Relaxed)
}

static SPILLED_GROUPINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many parallel aggregates this process has run with groups written
/// to scratch by their morsels (for tests and diagnostics).
pub fn spilled_groupings() -> u64 {
    SPILLED_GROUPINGS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts a run on worker threads made outside this module (tests).
pub(crate) fn note_parallel_run() {
    count_parallel_run();
}

/// What one morsel's aggregation gives the merge.
enum Part {
    /// Its groups, a merge part of the keys' hashes at a time
    /// ([`MERGE_PARTS`]; all in one when there is no `GROUP BY`) — those
    /// past its share of `work_mem` in scratch.
    Groups {
        buckets: Vec<Bucket>,
        spilled: Option<Spilled>,
    },
    /// (Rows in key order, grouped by a prefix of the key.)  Its groups no
    /// other morsel can have — of neither its first prefix nor its last —
    /// finished, each with its place, up to the first that fails, and that
    /// one's error; the others as partial states.
    Ordered {
        rows: Vec<(u32, Row)>,
        failed: Option<(u32, Error)>,
        edges: Bucket,
    },
    /// Its groups outgrew work_mem.
    TooLarge,
}

/// Whether `e` gives the same values on any thread: no subqueries (they
/// would run once per worker), no function that is not
/// [`parallel_safe`](crate::ext::ScalarFunction::parallel_safe) (a
/// volatile one's values may depend on the order of calls).
pub(crate) fn parallel_safe(e: &Expr) -> bool {
    !e.has_subquery() && !parallel_unsafe_call(e)
}

/// [`parallel_safe`] for `e` run under `ctx`: its subqueries allowed where
/// [`crate::expr::ready_subqueries`] readies them — the uncorrelated ones
/// run once here first (their rows cached, which the workers are given),
/// the correlated ones run by the workers for each row.
pub(crate) fn parallel_safe_in(e: &Expr, ctx: &Ctx) -> bool {
    !parallel_unsafe_call(e) && (!e.has_subquery() || crate::expr::ready_subqueries(e, ctx))
}

/// Whether `e` calls a function that is not parallel-safe (outside its
/// subqueries).
fn parallel_unsafe_call(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if let Expr::Call(f, _) = x
            && !f.parallel_safe()
        {
            found = true;
        }
    });
    found
}

/// Whether `access` reads one key of a unique index (the primary key's,
/// or a unique one's) — a row at most, nothing to share out.
fn one_key(table: &Table, access: &Access) -> bool {
    let Access::Key { index, prefix, .. } = access else {
        return false;
    };
    match index {
        None => !table.primary_key.is_empty() && prefix.len() == table.primary_key.len(),
        Some(i) => table.indexes[*i].unique && prefix.len() == table.indexes[*i].columns.len(),
    }
}

/// A chain's scan cut into morsels for worker threads, and what the
/// workers share.
struct Morsels<'a> {
    shared: &'a dyn nucleus_kv::KvRead,
    ctx: &'a Ctx<'a>,
    ranges: Vec<Morsel>,
    workers: usize,
    /// The join tables its pipelines probe, for the workers' contexts.
    tables: Shared,
}

impl<'a> Morsels<'a> {
    /// The morsels of `input`'s scan — about `per_worker` a worker — when
    /// the chain and `exprs` can run in parallel: more than one worker, no
    /// enclosing row, no `EXPLAIN ANALYZE`, nothing that would differ by
    /// thread ([`parallel_safe`]), a transaction that shares its reads,
    /// and a range the KV splits.
    fn new(
        input: &'a Plan,
        exprs: &[&Expr],
        ctx: &'a Ctx<'a>,
        outer: Option<&'a Env<'a>>,
        per_worker: usize,
    ) -> Result<Option<Self>> {
        let workers = crate::budget::workers();
        if workers < 2 || outer.is_some() || ctx.profile.is_some() {
            return Ok(None);
        }
        let Some((scan, steps)) = chain(input, Some(&ctx.join_tables.borrow())) else {
            return Ok(None);
        };
        // One key, or several ranges (`part IN (…)`): read in turn.
        if let Plan::Scan { table, access, .. } = scan
            && (one_key(table, access)
                || matches!(access, Access::Key { any, .. } if !any.is_empty()))
        {
            return Ok(None);
        }
        let mut all: Vec<&Expr> = exprs.to_vec();
        for (step, _) in &steps {
            match step {
                Step::Filter(p) => all.push(p),
                Step::Project(es) => all.extend(es.iter()),
                Step::Probe(p) => all.extend(p.left_keys.iter().chain(p.on)),
                Step::Lookup(l) => {
                    if !crate::exec::lookups_parallel_safe(l.right, l.on, ctx) {
                        return Ok(None);
                    }
                }
                Step::Keys(_) => {}
            }
        }
        if !all.iter().all(|e| parallel_safe_in(e, ctx)) {
            return Ok(None);
        }
        let Some(shared) = ctx.txn.shared() else {
            return Ok(None);
        };
        // A foreign scan read as columns: its parts the morsels (a
        // Parquet file's row groups, the files of a pattern).
        if let Plan::Foreign { source, .. } = scan {
            let request = crate::exec::foreign_request(scan, ctx);
            let call = CallContext::new(ctx.txn, ctx.registry);
            let Some(parts) = source.scan_columns(&call, &request)? else {
                return Ok(None);
            };
            if parts.len() < 2 {
                return Ok(None);
            }
            return Ok(Some(Morsels {
                shared,
                ctx,
                ranges: parts
                    .into_iter()
                    .map(|p| Morsel::Part(std::sync::Arc::new(std::sync::Mutex::new(Some(p)))))
                    .collect(),
                workers,
                tables: snapshot(&ctx.join_tables.borrow()),
            }));
        }
        // (Another database's rows are read by one thread.)
        let Plan::Scan { table, access, .. } = scan else {
            return Ok(None);
        };
        let Some((start, end, _)) = crate::exec::key_range(table, access, &env(&[], ctx, outer))?
        else {
            return Ok(None);
        };
        // A lookup a row: morsels of a few pages' rows are worth a thread
        // (starting the lookups' threads a batch at a time cost more).
        let fine = steps.iter().any(|(s, _)| matches!(s, Step::Lookup(_)));
        let splits = crate::storage::of(table)?.split_points(
            ctx.txn,
            table,
            &start,
            end.as_deref(),
            workers * per_worker,
            fine,
        )?;
        if splits.is_empty() {
            return Ok(None);
        }
        // A lookup step's range cut into fewer morsels than workers (a few
        // leaves of wide rows): some workers would idle — its batches'
        // lookups are shared on the workers instead (`Lookup::apply`, by
        // their measured cost; gh #31: a lateral search's 1,000 rows made
        // 4 morsels, 4 of 10 threads busy).
        if fine && splits.len() + 1 < workers {
            return Ok(None);
        }
        let mut bounds = vec![start];
        bounds.extend(splits);
        let n = bounds.len();
        let ranges = (0..n)
            .map(|i| {
                let to = if i + 1 < n {
                    Some(bounds[i + 1].clone())
                } else {
                    end.clone()
                };
                Morsel::Keys((bounds[i].clone(), to, None))
            })
            .collect();
        Ok(Some(Morsels {
            shared,
            ctx,
            ranges,
            workers,
            tables: snapshot(&ctx.join_tables.borrow()),
        }))
    }

    /// The pipeline of `plan` over the morsel `m`, here (a parallel run's
    /// serial tail, [`MorselOut`]): the join tables the workers probe are
    /// put in this context while it is made — the steps take them — and
    /// those it did not hold taken out again.
    fn serial(&self, plan: &'a Plan, rows: bool, m: usize) -> Result<Pipeline<'a>> {
        let mut added = Vec::new();
        {
            let mut held = self.ctx.join_tables.borrow_mut();
            for (j, t) in &self.tables {
                if !held.contains_key(j) {
                    held.insert(*j, Built::Table(t.clone()));
                    added.push(*j);
                }
            }
        }
        let made = Pipeline::new(
            plan,
            plan,
            self.ctx,
            None,
            rows,
            Some(self.ranges[m].clone()),
        );
        let mut held = self.ctx.join_tables.borrow_mut();
        for j in added {
            held.remove(&j);
        }
        made?.ok_or_else(|| Error::internal("a morsel's pipeline"))
    }

    /// `f` over the morsels `which`, on up to `workers` threads, each with
    /// a context of its own over the shared reads and the statement's
    /// ambient state; the results in morsel order.  `stop`: after a morsel
    /// fails, the later ones need not run (theirs are `None`).
    fn run<T: Send>(
        &self,
        which: std::ops::Range<usize>,
        stop: bool,
        f: &(dyn Fn(&Ctx, Morsel) -> Result<T> + Sync),
    ) -> Vec<Option<Result<T>>> {
        let (ranges, first) = (&self.ranges, which.start);
        on_workers_kept(
            self.ctx,
            self.shared,
            self.workers,
            which.len(),
            stop,
            Kept3 {
                init: &|| (),
                each: &|wctx, _, m| f(wctx, ranges[first + m].clone()),
                end: &|_| (),
                tables: &self.tables,
            },
        )
        .0
    }

    /// [`Morsels::run`] over all the morsels with a state each worker keeps
    /// across the morsels it takes (`init`, then `f` for each — given the
    /// morsel's number —, then `end`, on the worker): the morsels' results
    /// in morsel order, and the workers' ends.  A worker takes its morsels
    /// in increasing order.
    fn run_kept<S, T: Send, U: Send>(
        &self,
        init: &(dyn Fn() -> S + Sync),
        f: &(dyn Fn(&Ctx, &mut S, usize, Morsel) -> Result<T> + Sync),
        end: &(dyn Fn(S) -> U + Sync),
    ) -> (Vec<Option<Result<T>>>, Vec<U>) {
        let ranges = &self.ranges;
        on_workers_kept(
            self.ctx,
            self.shared,
            self.workers,
            ranges.len(),
            true,
            Kept3 {
                init,
                each: &|wctx, st, m| f(wctx, st, m, ranges[m].clone()),
                end,
                tables: &self.tables,
            },
        )
    }
}

/// `f` over the items `0..n`, on up to `workers` threads, each with a
/// context of its own over the shared reads `shared` of `ctx`'s
/// transaction and the statement's ambient state (who, the time, the
/// budget; the rows read counted for the statement); the results in item
/// order.  `stop`: after an item fails, the later ones need not run
/// (theirs are `None`).
pub(crate) fn on_workers<T: Send>(
    ctx: &Ctx,
    shared: &dyn nucleus_kv::KvRead,
    workers: usize,
    n: usize,
    stop: bool,
    f: &(dyn Fn(&Ctx, usize) -> Result<T> + Sync),
) -> Vec<Option<Result<T>>> {
    on_workers_kept(
        ctx,
        shared,
        workers,
        n,
        stop,
        Kept3 {
            init: &|| (),
            each: &|wctx, _, m| f(wctx, m),
            end: &|_| (),
            tables: &Shared::new(),
        },
    )
    .0
}

/// What a worker does with the state it keeps ([`on_workers_kept`]): makes
/// it, gives it each item, and turns it into what the worker gives back.
pub(crate) struct Kept3<'f, S, T, U> {
    pub(crate) init: &'f (dyn Fn() -> S + Sync),
    pub(crate) each: &'f (dyn Fn(&Ctx, &mut S, usize) -> Result<T> + Sync),
    pub(crate) end: &'f (dyn Fn(S) -> U + Sync),
    /// The join tables the items' pipelines probe.
    pub(crate) tables: &'f Shared,
}

/// [`on_workers`] with a state each worker keeps across the items it takes
/// (made by `init` on the worker, given to `f` with each item, and turned
/// by `end` into what the worker gives back): the items' results in item
/// order, and the workers' ends in no order.  A worker takes its items in
/// increasing order.
pub(crate) fn on_workers_kept<S, T: Send, U: Send>(
    ctx: &Ctx,
    shared: &dyn nucleus_kv::KvRead,
    workers: usize,
    n: usize,
    stop: bool,
    kept: Kept3<'_, S, T, U>,
) -> (Vec<Option<Result<T>>>, Vec<U>) {
    let Kept3 {
        init,
        each: f,
        end,
        tables,
    } = kept;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
    let ambient = crate::parallel::Ambient::capture();
    let instance = ctx.txn.instance();
    // The uncorrelated subqueries' rows run so far (`parallel_safe_in`),
    // and the hash joins' key filters.
    let cache = ctx.cache.borrow().clone();
    let key_filters = ctx.key_filters.borrow().clone();
    let lists = ctx.members.shared();
    let (registry, params, needed, validated, memoize, row_costs) = (
        ctx.registry,
        ctx.params,
        &ctx.needed,
        ctx.validated,
        ctx.memoize,
        ctx.row_costs,
    );
    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(usize::MAX);
    let scanned = AtomicU64::new(0);
    let results: Vec<Mutex<Option<Result<T>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let ends: Mutex<Vec<U>> = Mutex::new(Vec::new());
    std::thread::scope(|sc| {
        for _ in 0..workers.min(n) {
            sc.spawn(|| {
                let (u, rows) = ambient.run(|| {
                    let mut state = init();
                    loop {
                        let m = next.fetch_add(1, SeqCst);
                        if m >= n || (stop && m > failed.load(SeqCst)) {
                            break;
                        }
                        let txn = crate::parallel::SharedTxn(shared, instance);
                        let mut wctx = Ctx::new(&txn, registry, params);
                        wctx.needed = needed.clone();
                        wctx.row_costs = row_costs;
                        wctx.validated = validated;
                        wctx.memoize = memoize;
                        wctx.members = members::Cache::of(&lists);
                        if !cache.is_empty() {
                            *wctx.cache.get_mut() = cache.clone();
                        }
                        if !key_filters.is_empty() {
                            *wctx.key_filters.get_mut() = key_filters.clone();
                        }
                        if !tables.is_empty() {
                            *wctx.join_tables.get_mut() = tables
                                .iter()
                                .map(|(j, t)| (*j, Built::Table(t.clone())))
                                .collect();
                        }
                        let r = f(&wctx, &mut state, m);
                        if r.is_err() {
                            failed.fetch_min(m, SeqCst);
                        }
                        *results[m].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                    }
                    end(state)
                });
                ends.lock().unwrap_or_else(|e| e.into_inner()).push(u);
                scanned.fetch_add(rows, SeqCst);
            });
        }
    });
    crate::budget::add_scanned(scanned.into_inner());
    let results = results
        .into_iter()
        .map(|r| r.into_inner().unwrap_or_else(|e| e.into_inner()))
        .collect();
    (
        results,
        ends.into_inner().unwrap_or_else(|e| e.into_inner()),
    )
}

/// `GROUP BY group` with `aggs` over the pipeline `input`, in parallel: the
/// scan's key range cut into morsels at the KV's split points, each
/// aggregated by a worker thread on its own, the morsels' partial states
/// combined in key order — so groups come out in the order a single pass
/// sees them, with the same results (sums of doubles are exact, so their
/// order does not matter).  `None` when it cannot run so: one worker, an
/// enclosing row, `EXPLAIN ANALYZE`, a subquery or volatile function, an
/// aggregate that cannot combine states, a transaction that cannot share
/// its reads, a range too small to split — or groups past work_mem (then
/// the single pass partitions them).
fn parallel_aggregate<'a>(
    input: &'a Plan,
    top: &'a Plan,
    group: &'a [Expr],
    aggs: &'a [Agg],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Rows<'a>>> {
    let _ = top;
    if !aggs
        .iter()
        .all(|a| a.func.grouped().is_some_and(|g| g.combinable()))
    {
        return Ok(None);
    }
    let exprs: Vec<&Expr> = group
        .iter()
        .chain(aggs.iter().flat_map(|a| &a.args))
        .collect();
    let Some(work) = Morsels::new(input, &exprs, ctx, outer, MORSELS_PER_WORKER)? else {
        return Ok(None);
    };
    // The morsels in key order: the first error is the one a single pass
    // meets first.  (Groups in key order merge as they come: one bucket a
    // morsel.)
    let ordered = ordered_prefix(input, group);
    let parts = if ordered.is_none() && !group.is_empty() {
        MERGE_PARTS
    } else {
        1
    };
    let spend = Spend::new(work.workers);
    let spend = (parts == MERGE_PARTS).then_some(&spend);
    let results: Vec<Option<Result<Part>>> = match spend {
        // A table a worker ([`Kept`]).
        Some(spend) if aggs.iter().all(|a| a.func.order_free()) => {
            let (morsels, ends) = work.run_kept(
                &|| Kept::new(group, aggs),
                &|wctx, kept, m, range| kept.feed(input, wctx, (m as u32, range), spend),
                &|kept| kept.end(spend),
            );
            // A morsel's error first, in morsel order; then a worker's, the
            // one whose first morsel comes first.
            let mut parts = Vec::new();
            for r in morsels {
                match r {
                    Some(Err(e)) => return Err(e),
                    Some(Ok(handed)) => parts.extend(handed.map(Ok)),
                    None => return Err(Error::internal("a morsel not aggregated")),
                }
            }
            let mut ends = ends;
            ends.sort_by_key(|(first, _)| *first);
            parts.extend(ends.into_iter().map(|(_, part)| part));
            parts.into_iter().map(Some).collect()
        }
        _ => {
            work.run_kept(
                &|| (),
                &|wctx, _, m, range| {
                    morsel(
                        input,
                        group,
                        aggs,
                        wctx,
                        (m as u32, range),
                        ordered.as_deref(),
                        spend,
                    )
                },
                &|_| (),
            )
            .0
        }
    };
    if ordered.is_some() {
        let rows = merge_ordered(results, aggs)?;
        count_parallel_run();
        return Ok(rows.map(|rows| -> Rows<'a> { Box::new(rows.into_iter().map(Ok)) }));
    }
    // Many groups, in no order of their keys: merged on the workers, a part
    // of the keys' hashes each.
    let (partials, spilled) = results.iter().fold((0, false), |(n, s), r| match r {
        Some(Ok(Part::Groups { buckets, spilled })) => (
            n + buckets.iter().map(|b| b.keys.len()).sum::<usize>(),
            s || spilled.is_some(),
        ),
        _ => (n, s),
    });
    if let Some(spend) = spend
        && (partials >= PARALLEL_MERGE || spilled)
    {
        // Each merge part's buckets, a morsel's each, in key order.
        let mut cells: Vec<Vec<std::sync::Mutex<Option<Bucket>>>> =
            (0..MERGE_PARTS).map(|_| Vec::new()).collect();
        let mut spills = Vec::with_capacity(results.len());
        for r in results {
            match r {
                Some(Err(e)) => return Err(e),
                Some(Ok(Part::TooLarge)) => return Ok(None),
                Some(Ok(Part::Groups { buckets, spilled })) => {
                    for (cell, b) in cells.iter_mut().zip(buckets) {
                        cell.push(std::sync::Mutex::new(Some(b)));
                    }
                    spills.push(spilled);
                }
                Some(Ok(Part::Ordered { .. })) => {
                    return Err(Error::internal("an ordered morsel unordered"));
                }
                None => return Err(Error::internal("a morsel not aggregated")),
            }
        }
        if spilled {
            SPILLED_GROUPINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let rows = merge_parallel(&cells, &spills, group.len(), aggs, &work, spend)?;
        count_parallel_run();
        return Ok(Some(rows));
    }
    // Few: merged here, in the order of their ranks (a single pass's).
    type Entry = ((u32, u32), Vec<Value>, Vec<Value>);
    let mut all: Vec<Entry> = Vec::new();
    for r in results {
        match r {
            Some(Err(e)) => return Err(e),
            Some(Ok(Part::TooLarge)) => return Ok(None),
            Some(Ok(Part::Ordered { .. })) => {
                return Err(Error::internal("an ordered morsel unordered"));
            }
            Some(Ok(Part::Groups {
                spilled: Some(_), ..
            })) => {
                return Err(Error::internal("spilled groups merged in one table"));
            }
            Some(Ok(Part::Groups { buckets, .. })) => {
                for b in buckets {
                    let mut states: Vec<std::vec::IntoIter<Value>> =
                        b.states.into_iter().map(Vec::into_iter).collect();
                    for ((key, place), m) in b.keys.into_iter().zip(b.places).zip(b.morsels) {
                        let st = states
                            .iter_mut()
                            .map(|s| s.next().unwrap_or(Value::Null))
                            .collect();
                        all.push(((m, place), key, st));
                    }
                }
            }
            None => return Err(Error::internal("a morsel not aggregated")),
        }
    }
    all.sort_unstable_by_key(|(rank, _, _)| *rank);
    let mut g = Grouping::new(group, aggs);
    for (_, key, states) in all {
        let Some(gid) = g.group_of(KeyRef::Values(&key), None) else {
            return Ok(None); // past work_mem: the single pass partitions
        };
        for (acc, state) in g.accs.iter_mut().zip(states) {
            acc.combine(gid as usize, state)?;
        }
    }
    let rows = finish(&mut g)?;
    count_parallel_run();
    Ok(Some(Box::new(rows.into_iter().map(Ok))))
}

/// The ordered morsels' parts merged: their finished groups, and their
/// edge groups combined here (a few a morsel) and finished — the rows of a
/// single pass in its order (each group where first seen), and its error:
/// a morsel's own first (rows are fed before any group finishes), then a
/// combining one, then the first group by that order to fail finishing.
fn merge_ordered(results: Vec<Option<Result<Part>>>, aggs: &[Agg]) -> Result<Option<Vec<Row>>> {
    type Rank = (u32, u32);
    let mut parts = Vec::with_capacity(results.len());
    for r in results {
        match r {
            Some(Err(e)) => return Err(e),
            Some(Ok(Part::TooLarge)) => return Ok(None),
            Some(Ok(p)) => parts.push(p),
            None => return Err(Error::internal("a morsel not aggregated")),
        }
    }
    let mut out: Vec<(Rank, Row)> = Vec::new();
    let mut failed: Option<(Rank, Error)> = None;
    let mut map: HashMap<Vec<Value>, u32, MixState> = HashMap::default();
    let mut ranks: Vec<Rank> = Vec::new();
    let mut accs: Vec<Box<dyn GroupAccumulator>> = aggs
        .iter()
        .map(|a| a.func.grouped().expect("combinable"))
        .collect();
    let mut room = 0;
    for (m, p) in parts.into_iter().enumerate() {
        let m = m as u32;
        let Part::Ordered {
            rows,
            failed: f,
            edges,
        } = p
        else {
            return Err(Error::internal("an unordered morsel ordered"));
        };
        out.extend(rows.into_iter().map(|(i, r)| ((m, i), r)));
        if let Some((i, e)) = f
            && failed.is_none()
        {
            failed = Some(((m, i), e));
        }
        let mut states: Vec<std::vec::IntoIter<Value>> =
            edges.states.into_iter().map(Vec::into_iter).collect();
        for (key, &i) in edges.keys.into_iter().zip(&edges.places) {
            let next = ranks.len() as u32;
            let mut fresh = false;
            let gid = *map.entry(key).or_insert_with(|| {
                fresh = true;
                next
            });
            if fresh {
                ranks.push((m, i));
                make_room(&mut accs, &mut room, ranks.len());
            }
            for (acc, st) in accs.iter_mut().zip(&mut states) {
                acc.combine(gid as usize, st.next().unwrap_or(Value::Null))?;
            }
        }
    }
    let mut keys: Vec<Vec<Value>> = vec![Vec::new(); ranks.len()];
    for (k, g) in map {
        keys[g as usize] = k;
    }
    'groups: for (g, key) in keys.into_iter().enumerate() {
        let mut row = key;
        for a in &mut accs {
            match a.finish(g) {
                Ok(v) => row.push(v),
                Err(e) => {
                    if failed.as_ref().is_none_or(|(r, _)| ranks[g] < *r) {
                        failed = Some((ranks[g], e));
                    }
                    continue 'groups;
                }
            }
        }
        out.push((ranks[g], row));
    }
    if let Some((_, e)) = failed {
        return Err(e);
    }
    // Mostly in order already: runs a merge sort takes as they are.
    out.sort_by_key(|(rank, _)| *rank);
    Ok(Some(out.into_iter().map(|(_, row)| row).collect()))
}

/// The positions in `group` of the leading columns of the primary key
/// `input`'s scan reads in order — when `group` holds at least the first:
/// the rows of a group are then all within a run of rows sharing those.
fn ordered_prefix(input: &Plan, group: &[Expr]) -> Option<Vec<usize>> {
    let (scan, steps) = chain(input, None)?;
    let Plan::Scan { table, .. } = scan else {
        return None;
    };
    // A group key's column of the scan, through the projections.
    let of_scan = |e: &Expr| -> Option<usize> {
        let &Expr::Column(mut c) = e else { return None };
        for (step, _) in steps.iter().rev() {
            if let Step::Project(es) = step {
                match es.get(c)? {
                    Expr::Column(i) => c = *i,
                    _ => return None,
                }
            }
        }
        Some(c)
    };
    let cols: Vec<Option<usize>> = group.iter().map(of_scan).collect();
    let at: Vec<usize> = table
        .primary_key
        .iter()
        .map_while(|pk| cols.iter().position(|c| *c == Some(*pk)))
        .collect();
    (!at.is_empty()).then_some(at)
}

/// An ordered morsel's groups ([`Part::Ordered`]): those of its first
/// and last prefix (`at`: the prefix's positions in the key) as partial
/// states, the others finished.
/// (A partial state that fails fails the morsel, as an update would.)
fn edges(mut g: Grouping, aggs: usize, at: &[usize]) -> Result<Part> {
    let seen = std::mem::take(&mut g.seen);
    let mut edges = Bucket {
        keys: Vec::new(),
        states: vec![Vec::new(); aggs],
        places: Vec::new(),
        morsels: Vec::new(),
    };
    let (Some(first), Some(last)) = (seen.first().cloned(), seen.last().cloned()) else {
        return Ok(Part::Ordered {
            rows: Vec::new(),
            failed: None,
            edges,
        });
    };
    let same = |a: &[Value], b: &[Value]| at.iter().all(|&i| a[i] == b[i]);
    let mut rows = Vec::with_capacity(seen.len());
    let mut failed = None;
    for (i, key) in seen.into_iter().enumerate() {
        let place = i as u32;
        if same(&key, &first) || same(&key, &last) {
            for (a, st) in g.accs.iter_mut().zip(&mut edges.states) {
                st.push(a.partial(i)?);
            }
            edges.keys.push(key);
            edges.places.push(place);
        } else if failed.is_none() {
            let mut row = key;
            for a in &mut g.accs {
                match a.finish(i) {
                    Ok(v) => row.push(v),
                    Err(e) => {
                        failed = Some((place, e));
                        break;
                    }
                }
            }
            if failed.is_none() {
                rows.push((place, row));
            }
        }
    }
    Ok(Part::Ordered {
        rows,
        failed,
        edges,
    })
}

/// An unordered parallel aggregate's memory, `work_mem` (DuckDB's
/// radix-partitioned aggregation; Kuiper et al., ICDE 2024): the running
/// morsels' groups and those the morsels done kept — past it, a morsel
/// holding its fair share or more writes its groups to scratch
/// ([`flush`]) and goes on with none; a morsel done keeps its groups in
/// memory while those kept fit in half, and the merged parts' rows are
/// kept within the other half.
struct Spend {
    limit: usize,
    half: usize,
    /// A running morsel's fair share: half among the workers.
    share: usize,
    running: std::sync::atomic::AtomicUsize,
    kept: std::sync::atomic::AtomicUsize,
    merged: std::sync::atomic::AtomicUsize,
}

impl Spend {
    fn new(workers: usize) -> Self {
        let limit = crate::budget::work_mem();
        Spend {
            limit,
            half: limit / 2,
            share: limit / (2 * workers.max(1)),
            running: Default::default(),
            kept: Default::default(),
            merged: Default::default(),
        }
    }

    /// A running morsel's groups grown from `from` to `to` bytes: whether
    /// it is to write them to scratch.
    fn grown(&self, from: usize, to: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let running = self.running.fetch_add(to - from, Relaxed) + to - from;
        to >= self.share && running + self.kept.load(Relaxed) > self.limit
    }

    /// A running morsel's `bytes` no longer held.
    fn release(&self, bytes: usize) {
        self.running
            .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether `bytes` more fit in `of`'s half (then counted).
    fn keep(&self, of: &std::sync::atomic::AtomicUsize, bytes: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        of.try_update(Relaxed, Relaxed, |k| {
            (k + bytes <= self.half).then_some(k + bytes)
        })
        .is_ok()
    }
}

/// A morsel's groups written to scratch past its share of `work_mem`: a
/// flush at a time, each flush's groups by merge part — rows of a group's
/// place in the morsel, its key and its partial states — and each part's
/// byte range in the run.
struct Spilled {
    run: std::sync::Arc<crate::spill::Sealed>,
    flushes: Vec<Vec<(u64, u64)>>,
}

/// A [`Spilled`] being written.
struct Spilling {
    run: crate::spill::Run,
    flushes: Vec<Vec<(u64, u64)>>,
}

/// `g`'s groups as partial states, split into `parts` buckets by their
/// keys' hashes; each group's place `base` on from where `g` saw it, and
/// its morsel the one `morsel_of` gives for that place.
fn buckets(
    g: &mut Grouping,
    parts: usize,
    base: u32,
    morsel_of: &dyn Fn(u32) -> u32,
) -> Result<Vec<Bucket>> {
    let count = g.seen.len();
    let states = g
        .accs
        .iter_mut()
        .map(|a| (0..count).map(|i| a.partial(i)).collect::<Result<Vec<_>>>())
        .collect::<Result<Vec<_>>>()?;
    let seen = std::mem::take(&mut g.seen);
    if parts == 1 {
        let places: Vec<u32> = (base..base + seen.len() as u32).collect();
        return Ok(vec![Bucket {
            morsels: places.iter().map(|&p| morsel_of(p)).collect(),
            places,
            keys: seen,
            states,
        }]);
    }
    let mut buckets: Vec<Bucket> = (0..parts)
        .map(|_| Bucket {
            keys: Vec::new(),
            states: vec![Vec::new(); g.aggs.len()],
            places: Vec::new(),
            morsels: Vec::new(),
        })
        .collect();
    let hasher = MixState::default();
    let mut states: Vec<std::vec::IntoIter<Value>> =
        states.into_iter().map(Vec::into_iter).collect();
    for (i, k) in seen.into_iter().enumerate() {
        let b = merge_part(&hasher, &k);
        let bucket = &mut buckets[b];
        for (to, from) in bucket.states.iter_mut().zip(&mut states) {
            to.push(
                from.next()
                    .ok_or_else(|| Error::internal("a partial state missing"))?,
            );
        }
        bucket.keys.push(k);
        let place = base + i as u32;
        bucket.places.push(place);
        bucket.morsels.push(morsel_of(place));
    }
    Ok(buckets)
}

/// Writes `g`'s groups to `out` (a flush, by merge part; each group's rank
/// as its morsel and place — `base` on, then moved past them — one
/// integer) and empties `g`.
fn flush(
    g: &mut Grouping,
    out: &mut Option<Spilling>,
    base: &mut u32,
    morsel_of: &dyn Fn(u32) -> u32,
) -> Result<()> {
    if g.seen.is_empty() {
        return Ok(());
    }
    let w = match out {
        Some(w) => w,
        None => out.insert(Spilling {
            run: crate::spill::Run::new()?,
            flushes: Vec::new(),
        }),
    };
    let n = g.seen.len() as u32;
    let mut ranges = Vec::with_capacity(MERGE_PARTS);
    let mut row = Vec::new();
    for b in buckets(g, MERGE_PARTS, *base, morsel_of)? {
        let from = w.run.at();
        let mut states: Vec<std::vec::IntoIter<Value>> =
            b.states.into_iter().map(Vec::into_iter).collect();
        for ((key, place), m) in b.keys.into_iter().zip(b.places).zip(b.morsels) {
            row.clear();
            row.push(Value::Int((i64::from(m) << 32) | i64::from(place)));
            row.extend(key);
            for st in &mut states {
                row.push(st.next().unwrap_or(Value::Null));
            }
            w.run.push(&row)?;
        }
        ranges.push((from, w.run.at()));
    }
    w.flushes.push(ranges);
    *base += n;
    *g = Grouping::new(g.group, g.aggs);
    g.limit = usize::MAX;
    Ok(())
}

/// One morsel's aggregation, on a worker.
/// (With `spend` its groups are split into [`MERGE_PARTS`] buckets by
/// their keys' hashes, and past its share go to scratch; else into one.)
fn morsel(
    input: &Plan,
    group: &[Expr],
    aggs: &[Agg],
    ctx: &Ctx,
    (m, range): (u32, Morsel),
    ordered: Option<&[usize]>,
    spend: Option<&Spend>,
) -> Result<Part> {
    let morsel_of = |_: u32| m;
    let parts = if spend.is_some() { MERGE_PARTS } else { 1 };
    let Some(mut pipe) = Pipeline::new(input, input, ctx, None, false, Some(range))? else {
        return Err(Error::internal("a morsel's pipeline"));
    };
    let mut g = Grouping::new(group, aggs);
    let cx = Cx { ctx, outer: None };
    let mut spilling = None;
    let mut base = 0;
    match spend {
        Some(spend) => {
            g.limit = usize::MAX;
            let mut held = 0;
            let fed = feed(&mut g, &mut pipe, cx, &mut |g| {
                if spend.grown(held, g.bytes) {
                    spend.release(g.bytes);
                    held = 0;
                    flush(g, &mut spilling, &mut base, &morsel_of)?;
                } else {
                    held = g.bytes;
                }
                Ok(())
            });
            spend.release(held);
            fed?;
            if !spend.keep(&spend.kept, g.bytes) {
                flush(&mut g, &mut spilling, &mut base, &morsel_of)?;
            }
        }
        None => feed(&mut g, &mut pipe, cx, &mut |_| Ok(()))?,
    }
    if g.parts.is_some() {
        return Ok(Part::TooLarge);
    }
    if let Some(at) = ordered {
        return edges(g, aggs.len(), at);
    }
    let buckets = buckets(&mut g, parts, base, &morsel_of)?;
    let spilled = match spilling {
        Some(w) => Some(Spilled {
            run: w.run.seal()?,
            flushes: w.flushes,
        }),
        None => None,
    };
    Ok(Part::Groups { buckets, spilled })
}

/// A worker's groups across the morsels it takes ([`Morsels::run_kept`]),
/// when every aggregate's result is the same in any order of its rows
/// ([`crate::ext::Aggregate::order_free`]): a group recurring in every
/// morsel is one partial state a worker, not one a morsel (TPC-H Q13's
/// customers, ClickBench Q36's pages).  Each group keeps a single pass's
/// rank — the morsel it was first seen in, and its place among the groups
/// first seen there: a worker takes its morsels in increasing order, so
/// the first of them to hold a group is the first it sees it in, and the
/// merge takes a group's least rank.
struct Kept<'a> {
    g: Grouping<'a>,
    spilling: Option<Spilling>,
    /// The place the table's first group has (those before it written or
    /// handed over).
    base: u32,
    /// What of the workers' `work_mem` share the groups hold.
    held: usize,
    /// The place each morsel's new groups start at, with the morsel.
    starts: Vec<(u32, u32)>,
    /// Whether the groups recur, once a second morsel has told.
    recur: Option<bool>,
}

impl<'a> Kept<'a> {
    fn new(group: &'a [Expr], aggs: &'a [Agg]) -> Self {
        let mut g = Grouping::new(group, aggs);
        g.limit = usize::MAX;
        Kept {
            g,
            spilling: None,
            base: 0,
            held: 0,
            starts: Vec::new(),
            recur: None,
        }
    }

    /// The morsel a group's place belongs to.
    fn morsel_of(starts: &[(u32, u32)], place: u32) -> u32 {
        let at = starts.partition_point(|&(p, _)| p <= place);
        starts[at.saturating_sub(1)].1
    }

    /// Morsel `m`'s rows (its key range `range`) into the groups.  The
    /// worker's second morsel tells whether the groups recur: not if it
    /// brought new groups half as many as there were (ClickBench Q32's, a
    /// key a row).  Then the groups are handed over as a part after each
    /// morsel, the table started anew — as a morsel's own table would —:
    /// a table kept for groups that do not recur only grows past the
    /// caches and the worker's share of `work_mem`.
    fn feed(
        &mut self,
        input: &Plan,
        ctx: &Ctx,
        (m, range): (u32, Morsel),
        spend: &Spend,
    ) -> Result<Option<Part>> {
        let Some(mut pipe) = Pipeline::new(input, input, ctx, None, false, Some(range))? else {
            return Err(Error::internal("a morsel's pipeline"));
        };
        let Kept {
            g,
            spilling,
            base,
            held,
            starts,
            recur,
        } = self;
        let had = g.seen.len();
        starts.push((*base + had as u32, m));
        let cx = Cx { ctx, outer: None };
        let mut flushed = false;
        feed(g, &mut pipe, cx, &mut |g| {
            if spend.grown(*held, g.bytes) {
                spend.release(g.bytes);
                *held = 0;
                flushed = true;
                flush(g, spilling, base, &|p| Kept::morsel_of(starts, p))?;
            } else {
                *held = g.bytes;
            }
            Ok(())
        })?;
        if flushed {
            // The table was emptied on the way: no word on recurrence.
            return Ok(None);
        }
        if had > 0 && recur.is_none() {
            *recur = Some((g.seen.len() - had) * 2 < had);
        }
        if *recur != Some(false) {
            return Ok(None);
        }
        // Handed over, as a morsel's groups were.
        spend.release(*held);
        *held = 0;
        let morsel_of = |p| Kept::morsel_of(starts, p);
        if !spend.keep(&spend.kept, g.bytes) {
            flush(g, spilling, base, &morsel_of)?;
            return Ok(None);
        }
        let n = g.seen.len() as u32;
        let buckets = buckets(g, MERGE_PARTS, *base, &morsel_of)?;
        *base += n;
        *g = Grouping::new(g.group, g.aggs);
        g.limit = usize::MAX;
        Ok(Some(Part::Groups {
            buckets,
            spilled: None,
        }))
    }

    /// The groups as a part (the first morsel the worker took, to choose
    /// between workers' errors).
    fn end(self, spend: &Spend) -> (u32, Result<Part>) {
        let first = self.starts.first().map_or(u32::MAX, |&(_, m)| m);
        let Kept {
            mut g,
            mut spilling,
            mut base,
            held,
            starts,
            ..
        } = self;
        let part = (|| {
            spend.release(held);
            let morsel_of = |p| Kept::morsel_of(&starts, p);
            if !spend.keep(&spend.kept, g.bytes) {
                flush(&mut g, &mut spilling, &mut base, &morsel_of)?;
            }
            if g.parts.is_some() {
                return Ok(Part::TooLarge);
            }
            let buckets = buckets(&mut g, MERGE_PARTS, base, &morsel_of)?;
            let spilled = match spilling {
                Some(w) => Some(Spilled {
                    run: w.run.seal()?,
                    flushes: w.flushes,
                }),
                None => None,
            };
            Ok(Part::Groups { buckets, spilled })
        })();
        (first, part)
    }
}

/// Morsels per worker of a pipeline whose output becomes rows: small, as a
/// round holds a morsel's rows per worker.
const ROW_MORSELS_PER_WORKER: usize = 16;
/// A chain without a filter a `LIMIT` stops within this many rows is read
/// on one thread: a parallel run's first morsels would read more.
const SERIAL_ROWS: usize = 1 << 16;

/// A pipeline run in parallel, as rows: rounds of a morsel per worker,
/// each round's rows given in morsel order — the order, rows and errors of
/// a single pass (a `LIMIT` above stops after the round it needs).
struct ParallelRows<'a> {
    work: Morsels<'a>,
    plan: &'a Plan,
    spare: usize,
    next: usize,
    rows: std::collections::VecDeque<Row>,
    err: Option<Error>,
    done: bool,
    /// Run here from this morsel on, its rows as they come (a morsel's
    /// past [`MorselOut`]'s mark).
    serial: Option<(usize, Option<BatchRows<'a>>)>,
}

impl Iterator for ParallelRows<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Some(r) = self.rows.pop_front() {
                return Some(Ok(r));
            }
            if let Some(e) = self.err.take() {
                self.done = true;
                return Some(Err(e));
            }
            if self.done {
                return None;
            }
            let total = self.work.ranges.len();
            if let Some((morsel, run)) = &mut self.serial {
                if let Some(rows) = run {
                    match rows.next() {
                        Some(Ok(r)) => return Some(Ok(r)),
                        Some(Err(e)) => {
                            self.done = true;
                            return Some(Err(e));
                        }
                        None => *run = None,
                    }
                    continue;
                }
                if *morsel >= total {
                    return None;
                }
                *morsel += 1;
                match self.work.serial(self.plan, true, *morsel - 1) {
                    Ok(pipe) => {
                        *run = Some(BatchRows {
                            pipe,
                            spare: self.spare,
                            batch: None,
                            pos: 0,
                            pending: std::collections::VecDeque::new(),
                            err: None,
                            done: false,
                        })
                    }
                    Err(e) => self.err = Some(e),
                }
                continue;
            }
            if self.next >= total {
                return None;
            }
            let end = (self.next + self.work.workers).min(total);
            let (plan, spare, workers) = (self.plan, self.spare, self.work.workers);
            let results = self.work.run(self.next..end, false, &|wctx, range| {
                morsel_rows(plan, wctx, range, spare, MorselOut::new(workers))
            });
            let first = self.next;
            self.next = end;
            for (m, r) in results.into_iter().enumerate() {
                let (rows, err) = match r {
                    Some(Ok(Some(x))) => x,
                    Some(Ok(None)) => {
                        self.serial = Some((first + m, None));
                        self.next = total;
                        note_serial_tail();
                        break;
                    }
                    Some(Err(e)) => (Vec::new(), Some(e)),
                    None => (Vec::new(), Some(Error::internal("a morsel not run"))),
                };
                self.rows.extend(rows);
                if let Some(e) = err {
                    self.err = Some(e);
                    self.next = total;
                    break;
                }
            }
        }
    }
}

/// A batch a worker made, its selection applied: the rows, and a vector
/// per column (sent to the thread that gives the result).
type Dense = (usize, Vec<Vector>);

fn dense(b: &Batch) -> Dense {
    (
        b.sel.len(),
        b.cols.iter().map(|c| c.gather(&b.sel)).collect(),
    )
}

/// [`ParallelRows`] as batches.
struct ParallelBatches<'a> {
    work: Morsels<'a>,
    plan: &'a Plan,
    next: usize,
    batches: std::collections::VecDeque<Dense>,
    err: Option<Error>,
    done: bool,
    /// As [`ParallelRows`]'s.
    serial: Option<(usize, Option<PipeBatches<'a>>)>,
}

impl Iterator for ParallelBatches<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        loop {
            if let Some((len, cols)) = self.batches.pop_front() {
                return Some(Ok(Batch {
                    len,
                    cols: cols.into_iter().map(Rc::new).collect(),
                    sel: Sel::All(len),
                }));
            }
            if let Some(e) = self.err.take() {
                self.done = true;
                return Some(Err(e));
            }
            if self.done {
                return None;
            }
            let total = self.work.ranges.len();
            if let Some((morsel, run)) = &mut self.serial {
                if let Some(batches) = run {
                    match batches.next() {
                        Some(Ok(b)) => return Some(Ok(b)),
                        Some(Err(e)) => {
                            self.done = true;
                            return Some(Err(e));
                        }
                        None => *run = None,
                    }
                    continue;
                }
                if *morsel >= total {
                    return None;
                }
                *morsel += 1;
                match self.work.serial(self.plan, false, *morsel - 1) {
                    Ok(pipe) => {
                        *run = Some(PipeBatches {
                            pipe,
                            err: None,
                            done: false,
                        })
                    }
                    Err(e) => self.err = Some(e),
                }
                continue;
            }
            if self.next >= total {
                return None;
            }
            let end = (self.next + self.work.workers).min(total);
            let (plan, workers) = (self.plan, self.work.workers);
            let results = self.work.run(self.next..end, false, &|wctx, range| {
                morsel_batches(plan, wctx, range, MorselOut::new(workers))
            });
            let first = self.next;
            self.next = end;
            for (m, r) in results.into_iter().enumerate() {
                let (batches, err) = match r {
                    Some(Ok(Some(x))) => x,
                    Some(Ok(None)) => {
                        self.serial = Some((first + m, None));
                        self.next = total;
                        note_serial_tail();
                        break;
                    }
                    Some(Err(e)) => (Vec::new(), Some(e)),
                    None => (Vec::new(), Some(Error::internal("a morsel not run"))),
                };
                self.batches.extend(batches);
                if let Some(e) = err {
                    self.err = Some(e);
                    self.next = total;
                    break;
                }
            }
        }
    }
}

/// One morsel's batches, on a worker: the batches, and the error that
/// ended them (if one did).
/// `None` once they are past `held`'s mark.
fn morsel_batches(
    plan: &Plan,
    ctx: &Ctx,
    range: Morsel,
    held: MorselOut,
) -> Result<Option<(Vec<Dense>, Option<Error>)>> {
    let Some(mut pipe) = Pipeline::new(plan, plan, ctx, None, false, Some(range))? else {
        return Err(Error::internal("a morsel's pipeline"));
    };
    let mut out = Vec::new();
    let mut rows = 0;
    loop {
        match pipe.next() {
            Ok(None) => return Ok(Some((out, None))),
            Ok(Some(Out::Batch(b))) if b.sel.is_empty() => {}
            Ok(Some(Out::Batch(b))) => {
                rows += b.sel.len();
                out.push(dense(&b));
            }
            Ok(Some(Out::Rows(got, err))) => {
                if let Some(b) = batch_of_rows(got) {
                    rows += b.sel.len();
                    out.push(dense(&b));
                }
                if err.is_some() {
                    return Ok(Some((out, err)));
                }
            }
            Err(e) => return Ok(Some((out, Some(e)))),
        }
        if held.over_dense(&out, rows, pipe.read) {
            return Ok(None);
        }
    }
}

/// One morsel's rows, on a worker: the rows, and the error that ended
/// them (if one did).
/// `None` once they are past `held`'s mark.
fn morsel_rows(
    plan: &Plan,
    ctx: &Ctx,
    range: Morsel,
    spare: usize,
    mut held: MorselOut,
) -> Result<Option<(Vec<Row>, Option<Error>)>> {
    let Some(mut pipe) = Pipeline::new(plan, plan, ctx, None, true, Some(range))? else {
        return Err(Error::internal("a morsel's pipeline"));
    };
    let mut out = Vec::new();
    loop {
        match pipe.next() {
            Ok(None) => return Ok(Some((out, None))),
            Ok(Some(Out::Batch(b))) => out.extend(b.sel.iter().map(|i| b.row_spare(i, spare))),
            Ok(Some(Out::Rows(rows, err))) => {
                out.extend(rows);
                if err.is_some() {
                    return Ok(Some((out, err)));
                }
            }
            Err(e) => return Ok(Some((out, Some(e)))),
        }
        if held.over(&out, pipe.read) {
            return Ok(None);
        }
    }
}

// -------------------------------------------------------------- hash joins

/// A hash join's build side: the right rows, by key.
pub(crate) struct JoinTable {
    rows: Held,
    index: JoinIndex,
}

/// A join table's rows: as they came (rows already in memory), or a column
/// at a time (gathered from batches: no allocation per row, and a fraction
/// of a row's memory for numbers).
enum Held {
    Rows(Vec<Row>),
    Columns(crate::columns::Columns),
}

impl Held {
    fn len(&self) -> usize {
        match self {
            Held::Rows(r) => r.len(),
            Held::Columns(c) => c.len(),
        }
    }

    /// Row `r`'s values appended to `out`.
    fn extend_row(&self, r: usize, out: &mut Row) {
        match self {
            Held::Rows(rows) => out.extend_from_slice(&rows[r]),
            Held::Columns(c) => c.extend_row(r, out),
        }
    }

    /// Column `c` of rows `rows` (`None`: a `NULL`), as a vector.
    fn column(&self, c: usize, rows: &[Option<u32>]) -> Vector {
        match self {
            Held::Columns(cols) => cols.gather(c, rows),
            Held::Rows(held) => Vector::typed(
                rows.iter()
                    .map(|r| r.map_or(Value::Null, |i| held[i as usize][c].clone()))
                    .collect(),
            ),
        }
    }

    /// The rows, in order.
    fn into_rows(self) -> Vec<Row> {
        match self {
            Held::Rows(r) => r,
            Held::Columns(c) => (0..c.len())
                .map(|r| {
                    let mut row = Vec::new();
                    c.extend_row(r, &mut row);
                    row
                })
                .collect(),
        }
    }
}

/// A join table's rows by key, found as a grouping finds its groups
/// (`crate::keytable`: one key table for both).
enum JoinIndex {
    /// One key, an integer in every right row that has one: a direct index
    /// over a narrow range, hashed beyond (`IntKeys`); each group's key.
    Int(crate::keytable::IntKeys, Vec<i64>, Runs),
    /// Two keys, integers in every right row that has them.
    Pair(crate::fasthash::FastMap<(i64, i64), u32>, Runs),
    /// Anything else: by the keys' hashes, a probe's key compared from the
    /// batch's vectors as they are (no key built a probe); each group's
    /// key.
    Any(crate::keytable::KeyTable, Vec<Vec<Value>>, Runs),
}

/// Row numbers by group: each group's, ascending, side by side in one
/// array — no allocation per key, to make or to free.
struct Runs {
    /// Where each group starts in `rows` (and, one more, where it ends).
    starts: Vec<u32>,
    rows: Vec<u32>,
}

impl Runs {
    /// The rows of `keys` (one a row; `None` in no group), each key's group
    /// found or made by `group` (given the next group's number).
    fn of<K>(
        keys: impl ExactSizeIterator<Item = Option<K>>,
        mut group: impl FnMut(K, u32) -> u32,
    ) -> Self {
        const NONE: u32 = u32::MAX;
        let mut of = Vec::with_capacity(keys.len());
        let mut counts: Vec<u32> = Vec::new();
        for k in keys {
            let Some(k) = k else {
                of.push(NONE);
                continue;
            };
            let next = counts.len() as u32;
            let g = group(k, next);
            if g == next {
                counts.push(0);
            }
            counts[g as usize] += 1;
            of.push(g);
        }
        let mut starts = Vec::with_capacity(counts.len() + 1);
        let mut at = 0u32;
        for c in &counts {
            starts.push(at);
            at += c;
        }
        starts.push(at);
        let mut fill = starts[..counts.len()].to_vec();
        let mut rows = vec![0u32; at as usize];
        for (i, g) in of.into_iter().enumerate() {
            if g != NONE {
                rows[fill[g as usize] as usize] = i as u32;
                fill[g as usize] += 1;
            }
        }
        Runs { starts, rows }
    }

    /// Group `g`'s rows, ascending.
    fn get(&self, g: u32) -> &[u32] {
        let g = g as usize;
        &self.rows[self.starts[g] as usize..self.starts[g + 1] as usize]
    }
}

impl JoinTable {
    /// `rows` by their `keys` (a row with a NULL key left out: NULL equals
    /// nothing).
    fn build(rows: Vec<Row>, keys: &[Expr], ctx: &Ctx, outer: Option<&Env>) -> Result<Self> {
        let mut values = crate::columns::Columns::new(keys.len());
        for r in &rows {
            let e = env(r, ctx, outer);
            values.push_row(keys.iter().map(|k| k.eval(&e)).collect::<Result<_>>()?);
        }
        Ok(Self::of(Held::Rows(rows), values))
    }

    /// The table of the pipeline `right` (a hash join's build side), made
    /// on worker threads: morsels of its scan in key order, each collected
    /// with its keys' values by a worker, joined in order — the rows, each
    /// key's order and the error a single pass's (a scan's error before a
    /// key's).  `None` when it cannot run so ([`Morsels::new`]) or the rows
    /// pass work_mem (the caller stashes them, spilling).
    pub(crate) fn parallel(
        right: &Plan,
        keys: &[Expr],
        ctx: &Ctx,
        outer: Option<&Env>,
    ) -> Result<Option<Self>> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let exprs: Vec<&Expr> = keys.iter().collect();
        let Some(work) = Morsels::new(right, &exprs, ctx, outer, ROW_MORSELS_PER_WORKER)? else {
            return Ok(None);
        };
        count_parallel_run();
        let limit = crate::budget::work_mem();
        let bytes = AtomicUsize::new(0);
        let width = right.width();
        type Part = Option<(crate::columns::Columns, Result<crate::columns::Columns>)>;
        let results = work.run(0..work.ranges.len(), true, &|wctx, range| -> Result<Part> {
            let Some(mut pipe) = Pipeline::new(right, right, wctx, None, false, Some(range))?
            else {
                return Err(Error::internal("a morsel's pipeline"));
            };
            let cx = Cx {
                ctx: wctx,
                outer: None,
            };
            let mut rows = crate::columns::Columns::new(width);
            let mut values = crate::columns::Columns::new(keys.len());
            // The first key error, kept until the scan is done: a scan's
            // error comes first.
            let mut key_err = None;
            let mut size;
            loop {
                match pipe.next()? {
                    None => break,
                    Some(Out::Batch(b)) => {
                        if key_err.is_none() {
                            match keys
                                .iter()
                                .map(|k| eval(k, &b, &b.sel, cx))
                                .collect::<Result<Vec<_>>>()
                            {
                                Ok(vs) => values.push_vectors(&vs, &b.sel),
                                Err(e) => key_err = Some(e),
                            }
                        }
                        rows.push_batch(&b);
                    }
                    Some(Out::Rows(batch, err)) => {
                        for r in batch {
                            if key_err.is_none() {
                                let e = env(&r, wctx, None);
                                match keys.iter().map(|k| k.eval(&e)).collect::<Result<_>>() {
                                    Ok(k) => values.push_row(k),
                                    Err(e) => key_err = Some(e),
                                }
                            }
                            rows.push_row(r);
                        }
                        if let Some(e) = err {
                            return Err(e);
                        }
                    }
                }
                // The table's memory: the rows and their keys' values.
                size = rows.bytes() + values.bytes();
                if bytes.load(Relaxed) + size > limit {
                    return Ok(None);
                }
            }
            let size = rows.bytes() + values.bytes();
            if bytes.fetch_add(size, Relaxed) + size > limit {
                return Ok(None);
            }
            Ok(Some((rows, key_err.map_or(Ok(values), Err))))
        });
        let mut parts = Vec::with_capacity(results.len());
        for r in results {
            match r {
                Some(Ok(Some(part))) => parts.push(part),
                Some(Ok(None)) => return Ok(None), // past work_mem
                Some(Err(e)) => return Err(e),
                None => return Err(Error::internal("a morsel not run")),
            }
        }
        let mut rows = crate::columns::Columns::new(width);
        let mut values = crate::columns::Columns::new(keys.len());
        for (r, v) in parts {
            rows.append(r);
            values.append(v?);
        }
        Ok(Some(Self::of(Held::Columns(rows), values)))
    }

    /// The integer values of key `j` (`None`: not all integers) — those
    /// of the rows it holds (a row with a `NULL` key is in no group).
    pub(crate) fn key_ints(&self, j: usize) -> Option<Vec<i64>> {
        match &self.index {
            JoinIndex::Int(_, keys, _) if j == 0 => Some(keys.clone()),
            JoinIndex::Int(..) => None,
            JoinIndex::Pair(m, _) => match j {
                0 => Some(m.keys().map(|k| k.0).collect()),
                1 => Some(m.keys().map(|k| k.1).collect()),
                _ => None,
            },
            JoinIndex::Any(_, keys, _) => keys
                .iter()
                .map(|k| match k.get(j) {
                    Some(Value::Int(x)) => Some(*x),
                    _ => None,
                })
                .collect(),
        }
    }

    /// A hash join's build side gathered a column at a time, its keys then
    /// evaluated (after every row, as when stashed: a row's error before a
    /// key's) — or, once its columns pass work_mem, its rows stashed as
    /// [`crate::exec`] stashes them (spilling).
    pub(crate) fn gather(
        mut rows: Rows,
        width: usize,
        keys: &[Expr],
        ctx: &Ctx,
        outer: Option<&Env>,
    ) -> Result<Gathered> {
        let limit = crate::budget::work_mem();
        let mut held = crate::columns::Columns::new(width);
        while let Some(r) = rows.next() {
            held.push_row(r?);
            if held.pushed_bytes() > limit {
                let mut stash = crate::spill::Stash::new();
                for i in 0..held.len() {
                    let mut row = Vec::with_capacity(width);
                    held.extend_row(i, &mut row);
                    stash.push(row)?;
                }
                drop(held);
                for r in rows {
                    stash.push(r?)?;
                }
                return Ok(Gathered::Stored(stash.seal()?));
            }
        }
        let columns: Option<Vec<usize>> = keys
            .iter()
            .map(|k| match k {
                Expr::Column(c) => Some(*c),
                _ => None,
            })
            .collect();
        let values = match columns {
            Some(cols) => held.project(&cols),
            None => {
                let mut values = crate::columns::Columns::new(keys.len());
                let mut row = Vec::with_capacity(width);
                for i in 0..held.len() {
                    row.clear();
                    held.extend_row(i, &mut row);
                    let e = env(&row, ctx, outer);
                    values.push_row(keys.iter().map(|k| k.eval(&e)).collect::<Result<_>>()?);
                }
                values
            }
        };
        Ok(Gathered::Table(Self::of(Held::Columns(held), values)))
    }

    /// How many rows it holds.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// Its rows, in order, as rows.
    pub(crate) fn rows_in_order(&self) -> Vec<Row> {
        (0..self.rows.len())
            .map(|r| {
                let mut row = Vec::new();
                self.rows.extend_row(r, &mut row);
                row
            })
            .collect()
    }

    /// `rows` by their keys' values (`values`: a row's keys a row).
    fn of(rows: Held, values: crate::columns::Columns) -> Self {
        let index = match (values.ints(), values.int_pairs()) {
            (Some(ints), _) => {
                let (mut table, mut keys) = (crate::keytable::IntKeys::default(), Vec::new());
                let runs = Runs::of(ints, |x, next| {
                    table.get(x).unwrap_or_else(|| {
                        table.insert(x, next);
                        keys.push(x);
                        next
                    })
                });
                JoinIndex::Int(table, keys, runs)
            }
            (None, Some(pairs)) => {
                let mut map: crate::fasthash::FastMap<(i64, i64), u32> = Default::default();
                map.reserve(pairs.len());
                let runs = Runs::of(pairs, |k, next| *map.entry(k).or_insert(next));
                JoinIndex::Pair(map, runs)
            }
            (None, None) => {
                let (mut table, mut keys) = (crate::keytable::KeyTable::default(), Vec::new());
                let all = (0..values.len()).map(|r| {
                    let mut k = Vec::new();
                    values.extend_row(r, &mut k);
                    (!k.iter().any(Value::is_null)).then_some(k)
                });
                let runs = Runs::of(all, |k: Vec<Value>, next| {
                    let h = KeyRef::Values(&k).hash(&table.state);
                    match table.find(h, |g| keys[g as usize] == k) {
                        Some(g) => g,
                        None => {
                            table.insert(h);
                            keys.push(k);
                            next
                        }
                    }
                });
                JoinIndex::Any(table, keys, runs)
            }
        };
        JoinTable { rows, index }
    }
}

/// A hash join's build side gathered ([`JoinTable::gather`]).
pub(crate) enum Gathered {
    Table(JoinTable),
    /// Past work_mem: its rows, stashed.
    Stored(crate::spill::Stored),
}

/// How a hash join's left rows probe its table.
pub(crate) struct Probe<'a> {
    table: std::sync::Arc<JoinTable>,
    left_keys: &'a [Expr],
    on: Option<&'a Expr>,
    kind: crate::plan::JoinType,
    right_width: usize,
    /// Whether `on` must be checked on each candidate (not when it is just
    /// the integer keys' equality, which the table already decided).
    check: bool,
}

impl<'a> Probe<'a> {
    /// The probe of `table` by a join's left rows (`left_width` wide).
    fn new(
        table: std::sync::Arc<JoinTable>,
        left_width: usize,
        left_keys: &'a [Expr],
        right_keys: &'a [Expr],
        kind: JoinType,
        on: Option<&'a Expr>,
        right_width: usize,
    ) -> Self {
        let check = on.is_some()
            && !(keys_only(on, left_keys, right_keys, left_width)
                && matches!(table.index, JoinIndex::Int(..) | JoinIndex::Pair(..)));
        Probe {
            table,
            left_keys,
            on,
            kind,
            right_width,
            check,
        }
    }

    /// A batch of left rows probed, as a batch (a pipeline's step): the
    /// rows, and their order, of [`Probe::batch`] — each left row's
    /// matches in the table's order, a left join's unmatched row with
    /// `NULL`s, a semi or anti join's rows as they were.  `on` beyond the
    /// keys is evaluated over every candidate pair at once (an error there
    /// sends the batch a row at a time, as a pipeline's errors do).
    ///
    /// The left rows whose matches pass `limit` are left for the next step
    /// (returned: `b` with them selected), at least one row probed.
    fn apply(&self, b: Batch, cx: Cx, limit: usize) -> Result<(Batch, Option<Batch>)> {
        let keys = self
            .left_keys
            .iter()
            .map(|k| eval(k, &b, &b.sel, cx))
            .collect::<Result<Vec<_>>>()?;
        let mut found: Vec<(u32, &[u32])> = b
            .sel
            .iter()
            .map(|i| (i as u32, self.candidates(KeyRef::Batch(&keys, i))))
            .collect();
        let rest = self.cut(&mut found, limit).map(|sel| Batch {
            len: b.len,
            cols: b.cols.clone(),
            sel,
        });
        Ok((self.matched(b, &found, cx)?, rest))
    }

    /// The left rows of `found` whose matches fit in `limit` rows (at least
    /// one); the others, cut off, returned as a selection — a semi or anti
    /// join gives at most a row for each, and keeps all.
    fn cut(&self, found: &mut Vec<(u32, &[u32])>, limit: usize) -> Option<Sel> {
        if matches!(self.kind, JoinType::Semi | JoinType::Anti) || found.len() <= 1 {
            return None;
        }
        let outer = self.kind == JoinType::Left;
        let mut total = 0;
        let mut take = found.len();
        for (k, (_, c)) in found.iter().enumerate() {
            total += if outer { c.len().max(1) } else { c.len() };
            if total > limit {
                take = k.max(1);
                break;
            }
        }
        if take == found.len() {
            return None;
        }
        let rest = Sel::Rows(found[take..].iter().map(|&(i, _)| i).collect());
        found.truncate(take);
        PROBE_CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(rest)
    }

    /// [`Probe::apply`]'s output for the left rows `found` of `b`.
    fn matched(&self, b: Batch, found: &[(u32, &[u32])], cx: Cx) -> Result<Batch> {
        let semi = self.kind == JoinType::Semi;
        let existence = matches!(self.kind, JoinType::Semi | JoinType::Anti);
        if !self.check {
            if existence {
                let rows = found
                    .iter()
                    .filter(|(_, c)| c.is_empty() != semi)
                    .map(|&(i, _)| i)
                    .collect();
                return Ok(Batch {
                    sel: Sel::Rows(rows),
                    ..b
                });
            }
            let outer = self.kind == JoinType::Left;
            let (mut l, mut r) = (Vec::new(), Vec::new());
            for &(i, c) in found {
                if c.is_empty() && outer {
                    l.push(i);
                    r.push(None);
                }
                for &x in c {
                    l.push(i);
                    r.push(Some(x));
                }
            }
            return Ok(self.joined(&b, l, &r));
        }
        // Every candidate pair, `on` over them all.
        let (mut l, mut r) = (Vec::new(), Vec::new());
        for &(i, c) in found {
            for &x in c {
                l.push(i);
                r.push(Some(x));
            }
        }
        let on = self.on.expect("checked: there is an `on`");
        let pairs = filter(on, self.joined(&b, l.clone(), &r), cx)?;
        if self.kind == JoinType::Inner {
            return Ok(pairs);
        }
        let mut held = vec![false; l.len()];
        for p in pairs.sel.iter() {
            held[p] = true;
        }
        // Each left row's pairs are consecutive.
        let mut at = 0;
        if existence {
            let mut rows = Vec::new();
            for &(i, c) in found {
                let matched = held[at..at + c.len()].contains(&true);
                at += c.len();
                if matched == semi {
                    rows.push(i);
                }
            }
            return Ok(Batch {
                sel: Sel::Rows(rows),
                ..b
            });
        }
        let (mut l2, mut r2) = (Vec::new(), Vec::new());
        for &(i, c) in found {
            let mut matched = false;
            for k in at..at + c.len() {
                if held[k] {
                    matched = true;
                    l2.push(i);
                    r2.push(r[k]);
                }
            }
            at += c.len();
            if !matched {
                l2.push(i);
                r2.push(None);
            }
        }
        Ok(self.joined(&b, l2, &r2))
    }

    /// The pairs of `b`'s rows `left` and the table's rows `right` (`None`:
    /// `NULL`s), as a batch.
    fn joined(&self, b: &Batch, left: Vec<u32>, right: &[Option<u32>]) -> Batch {
        let n = left.len();
        let picked = Sel::Rows(left);
        let mut cols: Vec<Rc<Vector>> = b.cols.iter().map(|c| Rc::new(c.gather(&picked))).collect();
        cols.extend((0..self.right_width).map(|c| Rc::new(self.table.rows.column(c, right))));
        Batch {
            len: n,
            cols,
            sel: Sel::All(n),
        }
    }

    /// The right rows a left key matches.
    fn candidates(&self, key: KeyRef) -> &[u32] {
        let found = match &self.table.index {
            JoinIndex::Int(t, _, runs) => key.int(0).and_then(|x| t.get(x)).map(|g| runs.get(g)),
            JoinIndex::Pair(m, runs) => match (key.int(0), key.int(1)) {
                (Some(a), Some(b)) => m.get(&(a, b)).map(|&g| runs.get(g)),
                _ => None,
            },
            JoinIndex::Any(t, keys, runs) => {
                if key.has_null() {
                    None
                } else {
                    t.find(key.hash(&t.state), |g| key.eq(&keys[g as usize]))
                        .map(|g| runs.get(g))
                }
            }
        };
        found.unwrap_or(&[])
    }

    /// One left row's output.
    fn emit(
        &self,
        left: &dyn Fn() -> Row,
        candidates: &[u32],
        cx: Cx,
        out: &mut Vec<Row>,
    ) -> Result<()> {
        use crate::plan::JoinType;
        let mut matched = false;
        for &r in candidates {
            if self.check {
                let mut combined = left();
                self.table.rows.extend_row(r as usize, &mut combined);
                let holds = self
                    .on
                    .map_or(Ok(true), |on| on.holds(&env(&combined, cx.ctx, cx.outer)))?;
                if !holds {
                    continue;
                }
                matched = true;
                if matches!(self.kind, JoinType::Inner | JoinType::Left) {
                    out.push(combined);
                    continue;
                }
            } else {
                matched = true;
                if matches!(self.kind, JoinType::Inner | JoinType::Left) {
                    let mut combined = left();
                    self.table.rows.extend_row(r as usize, &mut combined);
                    out.push(combined);
                    continue;
                }
            }
            break; // semi or anti: one match decides
        }
        match self.kind {
            JoinType::Semi if matched => out.push(left()),
            JoinType::Anti if !matched => out.push(left()),
            JoinType::Left if !matched => {
                let mut row = left();
                row.extend(std::iter::repeat_n(Value::Null, self.right_width));
                out.push(row);
            }
            _ => {}
        }
        Ok(())
    }

    /// A batch of left rows: those whose matches fit in `limit` rows (at
    /// least one), the rest returned for the next call ([`Probe::cut`]).
    fn batch(&self, b: &Batch, cx: Cx, out: &mut Vec<Row>, limit: usize) -> Result<Option<Batch>> {
        let keys = self
            .left_keys
            .iter()
            .map(|k| eval(k, b, &b.sel, cx))
            .collect::<Result<Vec<_>>>()?;
        // The whole batch's lookups first, then its output: lookups that
        // depend on nothing but their keys, back to back, overlap their
        // cache misses (what prefetching in a hash probe is for).
        let mut found: Vec<(u32, &[u32])> = b
            .sel
            .iter()
            .map(|i| (i as u32, self.candidates(KeyRef::Batch(&keys, i))))
            .collect();
        let rest = self.cut(&mut found, limit).map(|sel| Batch {
            len: b.len,
            cols: b.cols.clone(),
            sel,
        });
        for (i, c) in found {
            let i = i as usize;
            if c.is_empty()
                && matches!(
                    self.kind,
                    crate::plan::JoinType::Inner | crate::plan::JoinType::Semi
                )
            {
                continue;
            }
            self.emit(&|| b.row(i), c, cx, out)?;
        }
        Ok(rest)
    }

    /// Left rows one at a time (a batch run again row by row).
    fn rows(&self, rows: Vec<Row>, cx: Cx, out: &mut Vec<Row>) -> Result<()> {
        for row in rows {
            let e = env(&row, cx.ctx, cx.outer);
            let k = self
                .left_keys
                .iter()
                .map(|k| k.eval(&e))
                .collect::<Result<Vec<_>>>()?;
            let c = self.candidates(KeyRef::Values(&k));
            self.emit(&|| row.clone(), c, cx, out)?;
        }
        Ok(())
    }

    /// A pipeline's rows probed (a morsel's, on a worker): the output, and
    /// the error that ended it — or `None` once the output is past `held`'s
    /// mark (a join that multiplies its rows: the morsel is probed again
    /// where its rows are taken as they come, [`ParallelJoin`]'s serial
    /// part).
    fn run(
        &self,
        pipe: &mut Pipeline,
        cx: Cx,
        mut held: MorselOut,
    ) -> Option<(Vec<Row>, Option<Error>)> {
        let mut out = Vec::new();
        let limit = probe_limit();
        loop {
            let step = match pipe.next() {
                Ok(None) => return Some((out, None)),
                Ok(Some(Out::Batch(mut b))) => loop {
                    match self.batch(&b, cx, &mut out, limit) {
                        Ok(Some(rest)) => b = rest,
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                    if held.over(&out, pipe.read) {
                        return None;
                    }
                },
                Ok(Some(Out::Rows(rows, err))) => match self.rows(rows, cx, &mut out) {
                    Ok(()) if err.is_some() => return Some((out, err)),
                    r => r,
                },
                Err(e) => Err(e),
            };
            if let Err(e) = step {
                return Some((out, Some(e)));
            }
            if held.over(&out, pipe.read) {
                return None;
            }
        }
    }
}

/// Whether `plan` can be read a batch at a time as it is (a pipeline with
/// no joins: a hash join's build side).
pub(crate) fn probes(plan: &Plan) -> bool {
    crate::budget::batch_size() > 0 && chain(plan, None).is_some()
}

/// Whether `left` can be a vectorized hash join's probe side: a pipeline,
/// once the tables of the hash joins in it are made ([`prepare`]).
pub(crate) fn probe_side(left: &Plan) -> bool {
    crate::budget::batch_size() > 0 && shaped(left)
}

/// A hash join of the pipeline `left` with the right rows `rows` (in
/// memory), vectorized: the right rows hashed once (an integer key as an
/// integer), the left side's keys evaluated a batch at a time and probed —
/// on worker threads, morsels of the left scan in key order, when it is
/// large enough; the rows, their order and errors those of the row-at-a-
/// time join.  `Err(rows)` when `left` is not a pipeline after all (a join
/// in it hashed a side past work_mem): the right rows back.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hash_join<'a>(
    left: &'a Plan,
    rows: Vec<Row>,
    left_keys: &'a [Expr],
    right_keys: &'a [Expr],
    kind: JoinType,
    on: Option<&'a Expr>,
    right_width: usize,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<std::result::Result<Rows<'a>, Vec<Row>>> {
    let table = JoinTable::build(rows, right_keys, ctx, outer)?;
    hash_join_table(
        left,
        std::sync::Arc::new(table),
        left_keys,
        right_keys,
        kind,
        on,
        right_width,
        ctx,
        outer,
    )
}

/// [`hash_join`] with its table made.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hash_join_table<'a>(
    left: &'a Plan,
    table: std::sync::Arc<JoinTable>,
    left_keys: &'a [Expr],
    right_keys: &'a [Expr],
    kind: JoinType,
    on: Option<&'a Expr>,
    right_width: usize,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<std::result::Result<Rows<'a>, Vec<Row>>> {
    let tables = prepare(left, ctx, outer)?;
    if chain(left, Some(&ctx.join_tables.borrow())).is_none() {
        tables.keep();
        return Ok(Err(table.rows_in_order()));
    }
    let probe = Probe::new(
        table,
        left.width(),
        left_keys,
        right_keys,
        kind,
        on,
        right_width,
    );
    let mut exprs: Vec<&Expr> = left_keys.iter().collect();
    exprs.extend(on);
    if let Some(work) = Morsels::new(left, &exprs, ctx, outer, ROW_MORSELS_PER_WORKER)? {
        count_parallel_run();
        return Ok(Ok(Box::new(ParallelJoin {
            work,
            plan: left,
            probe,
            next: 0,
            rows: std::collections::VecDeque::new(),
            err: None,
            done: false,
            serial: None,
        })));
    }
    let Some(pipe) = Pipeline::new(left, left, ctx, outer, false, None)? else {
        return Err(Error::internal("a hash join's probe pipeline"));
    };
    Ok(Ok(Box::new(JoinRows {
        pipe: Some(pipe),
        pending: None,
        left,
        probe,
        cx: Cx { ctx, outer },
        rows: std::collections::VecDeque::new(),
        err: None,
        measured: (Duration::ZERO, 0),
    })))
}

/// The hash joins' tables a pipeline probes, by the join's address
/// ([`prepare`]).
pub(crate) type Tables = crate::expr::Kept<usize, Built>;

/// A hash join's build side, made before the pipeline probing it runs.
pub(crate) enum Built {
    Table(std::sync::Arc<JoinTable>),
    /// Past work_mem: its rows, stashed, for [`crate::exec`]'s join (the
    /// pipeline above it does not run as one).
    Stored(crate::spill::Stored),
}

/// The tables a pipeline's workers probe.
type Shared = Vec<(usize, std::sync::Arc<JoinTable>)>;

fn snapshot(tables: &Tables) -> Shared {
    tables
        .iter()
        .filter_map(|(j, b)| match b {
            Built::Table(t) => Some((*j, t.clone())),
            Built::Stored(_) => None,
        })
        .collect()
}

fn address(plan: &Plan) -> usize {
    plan as *const Plan as usize
}

/// The most rows a hash join's probe gives at a time: a batch's left rows
/// whose matches pass it wait for the next step ([`Probe::cut`]) — a join
/// that multiplies its rows (many to many) gives them a few batches at a
/// time, as the row-at-a-time join gives them a row at a time, never a
/// batch's matches all at once (DuckDB's probe gives a vector at a time
/// and keeps its place; PostgreSQL's a tuple).  A batch of 1,024 left
/// rows with 5,000 matches each held 5 million rows.
fn probe_limit() -> usize {
    (crate::budget::batch_size() * 4).max(4096)
}

/// A morsel's output, held for its round, many times the rows it read —
/// the mark of a join that multiplies them (a filter's rows, or a
/// one-to-one join's, are at most the morsel's own, which its size bounds).
const MULTIPLIED: u64 = 8;

/// What a worker's morsel has given so far, against its share of
/// work_mem: past it, and [`MULTIPLIED`] times the rows the morsel read,
/// the morsel is dropped and probed again where its rows are taken as
/// they come ([`ParallelRows`], [`ParallelBatches`], [`ParallelJoin`]).
struct MorselOut {
    budget: usize,
    bytes: usize,
    counted: usize,
}

impl MorselOut {
    fn new(workers: usize) -> Self {
        MorselOut {
            budget: crate::budget::work_mem() / workers.max(1),
            bytes: 0,
            counted: 0,
        }
    }

    /// Whether `out` (from `read` rows) is past it; its bytes counted only
    /// once its rows are past the multiple.
    fn over(&mut self, out: &[Row], read: u64) -> bool {
        if out.len() as u64 <= MULTIPLIED * read.max(1) {
            return false;
        }
        self.bytes += out[self.counted..]
            .iter()
            .map(|r| crate::spill::row_bytes(r))
            .sum::<usize>();
        self.counted = out.len();
        self.bytes > self.budget
    }

    /// [`MorselOut::over`] for dense batches (`rows` in all, a value ~16 bytes).
    fn over_dense(&self, out: &[Dense], rows: usize, read: u64) -> bool {
        rows as u64 > MULTIPLIED * read.max(1)
            && out
                .iter()
                .map(|(n, cols)| n * cols.len() * 16)
                .sum::<usize>()
                > self.budget
    }
}

static SERIAL_TAILS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many parallel runs this process has gone on with on one thread, a
/// morsel's rows past [`MorselOut`]'s mark (for tests and diagnostics).
pub fn serial_tails() -> u64 {
    SERIAL_TAILS.load(std::sync::atomic::Ordering::Relaxed)
}

fn note_serial_tail() {
    SERIAL_TAILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a hash join of `kind` probes in a pipeline.
fn probing(kind: JoinType) -> bool {
    matches!(
        kind,
        JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti
    )
}

/// Whether `plan` is a chain once its hash joins' tables are made: a scan,
/// filters and projections, and hash joins on their right sides probed by
/// their left.
fn shaped(plan: &Plan) -> bool {
    match plan {
        Plan::Scan { access, .. } => access.secondary().is_none(),
        Plan::Beside { .. } => true,
        Plan::Filter { input, .. } | Plan::Secure { input, .. } | Plan::Project { input, .. } => {
            shaped(input)
        }
        Plan::Join {
            left,
            kind,
            algo: JoinAlgo::Hash {
                build_left: false, ..
            },
            ..
        } => probing(*kind) && shaped(left),
        Plan::Join {
            left,
            kind,
            algo: JoinAlgo::Lookup,
            ..
        } => probing(*kind) && shaped(left),
        _ => false,
    }
}

/// The hash joins in the chain `plan` with their tables made — each right
/// side run as [`crate::exec`]'s join runs it (on the workers when it is a
/// pipeline, else gathered), outermost first as it runs them, and its key
/// filter handed to the scans below — so a pipeline can probe them (HyPer's
/// morsel-driven pipelines, the probe a step of the pipeline: Leis et al.,
/// SIGMOD 2014).  A right side past work_mem is stashed, and the joins
/// below it are left alone: the pipeline does not run as one, and
/// `crate::exec`'s join takes the stashed rows (and the tables made above
/// them) rather than running the right side again.  Not with an enclosing
/// row (a correlated subquery's plan runs again for every row), nor when
/// vectorized execution is off.  The guard returned drops the tables once
/// the pipelines are made (they keep what they probe); kept
/// ([`Prepared::keep`]) when the caller does not run the pipeline, for the
/// row-at-a-time executor running it instead.
pub(crate) fn prepare<'a>(
    plan: &'a Plan,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Prepared<'a>> {
    let mut made = Prepared {
        ctx,
        joins: Vec::new(),
        keep: false,
    };
    if crate::budget::batch_size() > 0 && outer.is_none() && shaped(plan) {
        make(plan, ctx, &mut made.joins)?;
    }
    Ok(made)
}

fn make<'a>(plan: &'a Plan, ctx: &'a Ctx<'a>, joins: &mut Vec<usize>) -> Result<()> {
    match plan {
        Plan::Filter { input, .. } | Plan::Secure { input, .. } | Plan::Project { input, .. } => {
            make(input, ctx, joins)
        }
        Plan::Join {
            left,
            algo: JoinAlgo::Lookup,
            ..
        } => make(left, ctx, joins),
        Plan::Join {
            left,
            right,
            kind,
            algo:
                JoinAlgo::Hash {
                    left_keys,
                    right_keys,
                    build_left: false,
                    adaptive,
                },
            ..
        } => {
            // A join with a foreign side sends its keys there (PLAN.md §M24
            // X8): `crate::exec`'s join makes it, in the order that needs.
            if crate::foreign::feeds_foreign(right, right_keys)
                || crate::foreign::feeds_foreign(left, left_keys)
            {
                return Ok(());
            }
            let at = address(plan);
            joins.push(at);
            // Made by a caller that then did not run the pipeline: as made.
            let made = ctx
                .join_tables
                .borrow()
                .get(&at)
                .map(|b| matches!(b, Built::Table(_)));
            match made {
                Some(true) => return make(left, ctx, joins),
                Some(false) => return Ok(()),
                None => {}
            }
            // A recursive query's round (PLAN.md §M14.34 G1): its rows at
            // hand, counted before a table is made of them.
            let mut round = None;
            if let Some(a) = adaptive
                && crate::exec::is_round(right)
            {
                let rows = crate::exec::build(right, ctx, None)?.collect::<Result<Vec<Row>>>()?;
                if rows.len() <= a.below {
                    let rows = crate::spill::Stored::Memory(rows);
                    ctx.join_tables.borrow_mut().insert(at, Built::Stored(rows));
                    return Ok(());
                }
                round = Some(rows);
            }
            let mut table = None;
            if round.is_none() && probes(right) {
                table = JoinTable::parallel(right, right_keys, ctx, None)?;
            }
            let table = match table {
                Some(t) => t,
                None => match JoinTable::gather(
                    match round {
                        Some(rows) => Box::new(rows.into_iter().map(Ok)),
                        None => crate::exec::build(right, ctx, None)?,
                    },
                    right.width(),
                    right_keys,
                    ctx,
                    None,
                )? {
                    Gathered::Table(t) => t,
                    Gathered::Stored(rows) => {
                        ctx.join_tables.borrow_mut().insert(at, Built::Stored(rows));
                        return Ok(());
                    }
                },
            };
            // An adaptive join's few right rows look the left side up
            // instead: `crate::exec`'s join takes them.
            if let Some(a) = adaptive
                && table.len() <= a.below
            {
                let rows = crate::spill::Stored::Memory(table.rows_in_order());
                ctx.join_tables.borrow_mut().insert(at, Built::Stored(rows));
                return Ok(());
            }
            crate::keyfilter::register(ctx, left, right, *kind, left_keys, &|j| table.key_ints(j));
            ctx.join_tables
                .borrow_mut()
                .insert(at, Built::Table(std::sync::Arc::new(table)));
            make(left, ctx, joins)
        }
        _ => Ok(()),
    }
}

/// The join `node`'s build side made by a [`prepare`] whose pipeline did
/// not run, taken.
pub(crate) fn take_built(ctx: &Ctx, node: &Plan) -> Option<Built> {
    ctx.join_tables.borrow_mut().remove(&address(node))
}

/// The tables [`prepare`] made: dropped with it, unless kept.
pub(crate) struct Prepared<'a> {
    ctx: &'a Ctx<'a>,
    joins: Vec<usize>,
    keep: bool,
}

impl Prepared<'_> {
    /// The tables kept for the row-at-a-time executor (the caller does not
    /// run the pipeline).
    pub(crate) fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Prepared<'_> {
    fn drop(&mut self) {
        if !self.keep && !self.joins.is_empty() {
            let mut tables = self.ctx.join_tables.borrow_mut();
            for j in &self.joins {
                tables.remove(j);
            }
        }
    }
}

/// Whether a join's `on` is only its keys' equality (an integer table
/// decides it).
fn keys_only(on: Option<&Expr>, left_keys: &[Expr], right_keys: &[Expr], lw: usize) -> bool {
    on.is_none_or(|on| {
        let mut parts = Vec::new();
        crate::binder::conjuncts(on.clone(), &mut parts);
        parts.iter().all(|p| {
            left_keys.iter().zip(right_keys).any(|(l, r)| {
                let r = r.map_columns(&|c| Expr::Column(c + lw));
                match p {
                    Expr::Binary(BinaryOp::Eq, a, b) => {
                        (**a == *l && **b == r) || (**a == r && **b == *l)
                    }
                    _ => false,
                }
            })
        })
    })
}

/// A semi or anti join hashed on its left rows (`JoinAlgo::Hash`'s
/// `build_left`): the left rows' keys in a table, the pipeline `right`
/// probing it a batch at a time — on worker threads when it is large —
/// marking the left rows it matches; then the left rows in order, those
/// marked (semi) or not (anti): the rows and order of the join that hashes
/// its right side.
#[allow(clippy::too_many_arguments)]
pub(crate) fn existence_by_left<'a>(
    left: Vec<Row>,
    left_width: usize,
    right: &'a Plan,
    left_keys: &'a [Expr],
    right_keys: &'a [Expr],
    kind: crate::plan::JoinType,
    on: Option<&'a Expr>,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let table = JoinTable::build(left, left_keys, ctx, outer)?;
    // (`keys_only` reads its first keys as the left row's.)
    let check = on.is_some()
        && !(keys_only(on, left_keys, right_keys, left_width)
            && matches!(table.index, JoinIndex::Int(..) | JoinIndex::Pair(..)));
    let probe = Probe {
        table: std::sync::Arc::new(table),
        left_keys: right_keys,
        on,
        kind,
        right_width: right.width(),
        check,
    };
    let marks: Vec<AtomicBool> = (0..probe.table.rows.len())
        .map(|_| AtomicBool::new(false))
        .collect();
    let mark = |pipe: &mut Pipeline, cx: Cx| -> Result<()> {
        let one = |key: KeyRef, row: &dyn Fn() -> Row| -> Result<()> {
            for &c in probe.candidates(key) {
                let c = c as usize;
                if marks[c].load(Relaxed) {
                    continue;
                }
                if probe.check {
                    let mut combined = Vec::new();
                    probe.table.rows.extend_row(c, &mut combined);
                    combined.extend(row());
                    let holds =
                        on.map_or(Ok(true), |on| on.holds(&env(&combined, cx.ctx, cx.outer)))?;
                    if !holds {
                        continue;
                    }
                }
                marks[c].store(true, Relaxed);
            }
            Ok(())
        };
        loop {
            match pipe.next()? {
                None => return Ok(()),
                Some(Out::Batch(b)) => {
                    let keys = right_keys
                        .iter()
                        .map(|k| eval(k, &b, &b.sel, cx))
                        .collect::<Result<Vec<_>>>()?;
                    for i in b.sel.iter() {
                        one(KeyRef::Batch(&keys, i), &|| b.row(i))?;
                    }
                }
                Some(Out::Rows(rows, err)) => {
                    for row in rows {
                        let e = env(&row, cx.ctx, cx.outer);
                        let k = right_keys
                            .iter()
                            .map(|k| k.eval(&e))
                            .collect::<Result<Vec<_>>>()?;
                        one(KeyRef::Values(&k), &|| row.clone())?;
                    }
                    if let Some(e) = err {
                        return Err(e);
                    }
                }
            }
        }
    };
    let mut exprs: Vec<&Expr> = right_keys.iter().collect();
    exprs.extend(on);
    if let Some(work) = Morsels::new(right, &exprs, ctx, outer, ROW_MORSELS_PER_WORKER)? {
        count_parallel_run();
        let results = work.run(0..work.ranges.len(), true, &|wctx, range| {
            let Some(mut pipe) = Pipeline::new(right, right, wctx, None, false, Some(range))?
            else {
                return Err(Error::internal("a morsel's pipeline"));
            };
            mark(
                &mut pipe,
                Cx {
                    ctx: wctx,
                    outer: None,
                },
            )
        });
        let mut skipped = false;
        for r in results {
            match r {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(e),
                None => skipped = true,
            }
        }
        if skipped {
            return Err(Error::internal("a morsel not run"));
        }
    } else {
        let Some(mut pipe) = Pipeline::new(right, right, ctx, outer, false, None)? else {
            return Err(Error::internal("a semi join's probe pipeline"));
        };
        let profile = ctx.profile;
        let started = profile.and_then(|p| p.clock());
        mark(&mut pipe, Cx { ctx, outer })?;
        if let Some(p) = profile
            && let (Some(t0), Some(t1)) = (started, p.clock())
        {
            p.record(right, t1.saturating_sub(t0), 0, 1);
        }
    }
    let semi = kind == crate::plan::JoinType::Semi;
    let table = std::sync::Arc::try_unwrap(probe.table)
        .map_err(|_| Error::internal("a join table still shared"))?;
    let rows: Vec<Row> = table
        .rows
        .into_rows()
        .into_iter()
        .zip(marks)
        .filter(|(_, m)| m.load(Relaxed) == semi)
        .map(|(r, _)| r)
        .collect();
    Ok(Box::new(rows.into_iter().map(Ok)))
}

/// [`hash_join`] on one thread.
struct JoinRows<'a> {
    pipe: Option<Pipeline<'a>>,
    /// The left rows of the last batch not probed yet ([`Probe::batch`]'s
    /// rest).
    pending: Option<Batch>,
    /// The probe side's plan, measured for `EXPLAIN ANALYZE`: its time and
    /// rows so far.
    left: &'a Plan,
    measured: (Duration, u64),
    probe: Probe<'a>,
    cx: Cx<'a>,
    rows: std::collections::VecDeque<Row>,
    err: Option<Error>,
}

impl Iterator for JoinRows<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Some(r) = self.rows.pop_front() {
                return Some(Ok(r));
            }
            if let Some(e) = self.err.take() {
                self.pipe = None;
                return Some(Err(e));
            }
            let pipe = self.pipe.as_mut()?;
            let mut out = Vec::new();
            if let Some(b) = self.pending.take() {
                match self.probe.batch(&b, self.cx, &mut out, probe_limit()) {
                    Ok(rest) => self.pending = rest,
                    Err(e) => self.err = Some(e),
                }
                self.rows.extend(out);
                continue;
            }
            let profile = self.cx.ctx.profile;
            let started = profile.and_then(|p| p.clock());
            let next = pipe.next();
            if let Some(p) = profile {
                if let (Some(t0), Some(t1)) = (started, p.clock()) {
                    self.measured.0 += t1.saturating_sub(t0);
                }
                self.measured.1 += match &next {
                    Ok(Some(Out::Batch(b))) => b.sel.len() as u64,
                    Ok(Some(Out::Rows(rows, _))) => rows.len() as u64,
                    _ => 0,
                };
                if matches!(next, Ok(None) | Err(_)) {
                    p.record(self.left, self.measured.0, self.measured.1, 1);
                }
            }
            let step = match next {
                Ok(None) => {
                    self.pipe = None;
                    return None;
                }
                Ok(Some(Out::Batch(b))) => self
                    .probe
                    .batch(&b, self.cx, &mut out, probe_limit())
                    .map(|rest| self.pending = rest),
                Ok(Some(Out::Rows(rows, err))) => {
                    let r = self.probe.rows(rows, self.cx, &mut out);
                    if r.is_ok() {
                        self.err = err;
                    }
                    r
                }
                Err(e) => Err(e),
            };
            self.rows.extend(out);
            if let Err(e) = step {
                self.err = Some(e);
            }
        }
    }
}

/// [`hash_join`] on worker threads: rounds of a morsel per worker, each
/// round's rows in morsel order.  A morsel whose rows pass [`MorselOut`]'s mark
/// (a join that multiplies them) and the morsels after it are probed here,
/// their rows taken as they come, a part of a batch at a time.
struct ParallelJoin<'a> {
    work: Morsels<'a>,
    plan: &'a Plan,
    probe: Probe<'a>,
    next: usize,
    rows: std::collections::VecDeque<Row>,
    err: Option<Error>,
    done: bool,
    /// Probing here, from this morsel on: its pipeline, and the left rows
    /// of its last batch not probed yet.
    serial: Option<(usize, Option<Pipeline<'a>>, Option<Batch>)>,
}

impl ParallelJoin<'_> {
    /// The serial part's next rows into `self.rows` (or its error into
    /// `self.err`); false when it has none left.
    fn serial_step(&mut self) -> bool {
        let Some((morsel, pipe, pending)) = &mut self.serial else {
            return false;
        };
        let cx = Cx {
            ctx: self.work.ctx,
            outer: None,
        };
        let mut out = Vec::new();
        let step = if let Some(b) = pending.take() {
            self.probe
                .batch(&b, cx, &mut out, probe_limit())
                .map(|rest| *pending = rest)
        } else {
            if pipe.is_none() {
                if *morsel >= self.work.ranges.len() {
                    self.serial = None;
                    return false;
                }
                *morsel += 1;
                match self.work.serial(self.plan, false, *morsel - 1) {
                    Ok(p) => *pipe = Some(p),
                    Err(e) => {
                        self.err = Some(e);
                        return true;
                    }
                }
            }
            let p = pipe.as_mut().expect("made above");
            match p.next() {
                Ok(None) => {
                    *pipe = None;
                    Ok(())
                }
                Ok(Some(Out::Batch(b))) => self
                    .probe
                    .batch(&b, cx, &mut out, probe_limit())
                    .map(|rest| *pending = rest),
                Ok(Some(Out::Rows(rows, err))) => {
                    let r = self.probe.rows(rows, cx, &mut out);
                    match (r, err) {
                        (Ok(()), Some(e)) => Err(e),
                        (r, _) => r,
                    }
                }
                Err(e) => Err(e),
            }
        };
        self.rows.extend(out);
        if let Err(e) = step {
            self.err = Some(e);
        }
        true
    }
}

impl Iterator for ParallelJoin<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Some(r) = self.rows.pop_front() {
                return Some(Ok(r));
            }
            if let Some(e) = self.err.take() {
                self.done = true;
                return Some(Err(e));
            }
            if self.done {
                return None;
            }
            if self.serial.is_some() {
                if self.serial_step() {
                    continue;
                }
                return None;
            }
            let total = self.work.ranges.len();
            if self.next >= total {
                return None;
            }
            let end = (self.next + self.work.workers).min(total);
            let (plan, probe) = (self.plan, &self.probe);
            let workers = self.work.workers;
            let results = self.work.run(self.next..end, false, &|wctx, range| {
                let Some(mut pipe) = Pipeline::new(plan, plan, wctx, None, false, Some(range))?
                else {
                    return Err(Error::internal("a morsel's pipeline"));
                };
                Ok(probe.run(
                    &mut pipe,
                    Cx {
                        ctx: wctx,
                        outer: None,
                    },
                    MorselOut::new(workers),
                ))
            });
            let first = self.next;
            self.next = end;
            for (m, r) in results.into_iter().enumerate() {
                let (rows, err) = match r {
                    Some(Ok(Some(x))) => x,
                    Some(Ok(None)) => {
                        // Past its share of work_mem: this morsel and the
                        // rest probed here, as they are read.
                        self.serial = Some((first + m, None, None));
                        self.next = total;
                        note_serial_tail();
                        break;
                    }
                    Some(Err(e)) => (Vec::new(), Some(e)),
                    None => (Vec::new(), Some(Error::internal("a morsel not run"))),
                };
                self.rows.extend(rows);
                if let Some(e) = err {
                    self.err = Some(e);
                    self.next = total;
                    break;
                }
            }
        }
    }
}

// ------------------------------------------------------------------ sorts

/// A morsel's pairs being sorted: all of them, or (with a bound) the
/// least.
enum Sorting {
    All(crate::sorter::Sorter),
    Top(crate::spill::Top),
}

/// A morsel sorted: its parts, or its least pairs.
enum Sorted {
    All(Vec<std::sync::Arc<crate::sorter::Part>>),
    Top(Vec<(Vec<Value>, Row)>),
}

impl Sorting {
    /// A pair, its row built only when kept.
    fn take(&mut self, keys: Vec<Value>, row: impl FnOnce() -> Row) -> Result<()> {
        match self {
            Sorting::Top(t) => {
                if t.admits(&keys) {
                    t.push(keys, row());
                }
                Ok(())
            }
            Sorting::All(s) => s.push(&keys, &row()),
        }
    }
}

/// `ORDER BY keys` over the pipeline `input`, in parallel: each morsel's
/// rows sorted on a worker (their keys evaluated a batch at a time), the
/// sorted morsels merged ([`crate::sorter::merge`]; with a bound,
/// [`crate::spill::merge_sorted`]) — the order of the single pass's stable
/// sort, its first error the same.  With
/// `bound`, a morsel keeps only its first `bound` ([`crate::spill::Top`]),
/// a row built only when its keys put it among them.
pub(crate) fn sorted<'a>(
    input: &'a Plan,
    keys: &'a [crate::plan::SortKey],
    bound: Option<usize>,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<Rows<'a>>> {
    if crate::budget::batch_size() == 0 {
        return Ok(None);
    }
    let exprs: Vec<&Expr> = keys.iter().map(|k| &k.expr).collect();
    let Some(work) = Morsels::new(input, &exprs, ctx, outer, MORSELS_PER_WORKER)? else {
        return Ok(None);
    };
    let flags: Vec<(bool, bool)> = keys.iter().map(|k| (k.desc, k.nulls_first)).collect();
    let shared: std::sync::Arc<[(bool, bool)]> = flags.clone().into();
    let budget = crate::sorter::Budget::new(crate::budget::workers());
    let results = work.run(0..work.ranges.len(), true, &|wctx, range| {
        let Some(mut pipe) = Pipeline::new(input, input, wctx, None, false, Some(range))? else {
            return Err(Error::internal("a morsel's pipeline"));
        };
        let cx = Cx {
            ctx: wctx,
            outer: None,
        };
        let mut sink = match bound {
            Some(k) => Sorting::Top(crate::spill::Top::new(k, flags.clone().into())),
            None => Sorting::All(crate::sorter::Sorter::new(
                std::sync::Arc::clone(&shared),
                std::sync::Arc::clone(&budget),
            )),
        };
        let by_row = |row: Row, sink: &mut Sorting| -> Result<()> {
            let e = env(&row, wctx, None);
            let k = exprs
                .iter()
                .map(|x| x.eval(&e))
                .collect::<Result<Vec<_>>>()?;
            sink.take(k, || row)
        };
        while let Some(o) = pipe.next()? {
            match o {
                Out::Batch(b) => {
                    match exprs
                        .iter()
                        .map(|x| eval(x, &b, &b.sel, cx))
                        .collect::<Result<Vec<_>>>()
                    {
                        Ok(kv) => {
                            for i in b.sel.iter() {
                                sink.take(kv.iter().map(|k| k.value(i)).collect(), || b.row(i))?;
                            }
                        }
                        // A row at a time decides.
                        Err(_) => {
                            for i in b.sel.iter() {
                                by_row(b.row(i), &mut sink)?;
                            }
                        }
                    }
                }
                Out::Rows(rows, err) => {
                    for row in rows {
                        by_row(row, &mut sink)?;
                    }
                    if let Some(e) = err {
                        return Err(e);
                    }
                }
            }
        }
        match sink {
            Sorting::Top(t) => Ok(Sorted::Top(t.into_sorted())),
            Sorting::All(s) => Ok(Sorted::All(s.finish()?)),
        }
    });
    let mut tops = Vec::new();
    let mut parts = Vec::new();
    for r in results {
        match r {
            Some(Ok(Sorted::Top(p))) => tops.push(p),
            Some(Ok(Sorted::All(p))) => parts.extend(p),
            Some(Err(e)) => return Err(e),
            None => return Err(Error::internal("a morsel not sorted")),
        }
    }
    count_parallel_run();
    if bound.is_some() {
        return Ok(Some(crate::spill::merge_sorted(tops, flags)?));
    }
    Ok(Some(crate::sorter::merge(parts, shared)?))
}
