// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A scan's fragment (PLAN.md §M22 Q1): what a range of a cluster runs on
//! the rows it read before it sends them — the scan's conditions, each
//! row passed over that fails one, and the columns not wanted left out.
//!
//! A fragment narrows, never decides: every row it would keep comes (a
//! row it cannot judge — a condition that fails with an error, a value
//! stored out of line — comes whole), and the executor checks every row
//! it reads as it always does.  So a store may run it, run part of it, or
//! leave it out, and the answer is the same; only what crosses the
//! network changes.  What it carries is what a node can run alone: a
//! table's columns by position, constants, operators, and built-in
//! functions that give the same result for the same arguments always —
//! nothing of the session's (its time zone, its parameters resolved
//! here), nothing that reads the database.
//!
//! The encoding (version 1): `u8` 1, `u32` the table's columns, the wanted
//! columns (`u8` 0: all; 1 and a bit each), `u32` conditions and each
//! condition as an expression: a tag (0 a constant and its value, 1 a
//! column, 2 unary, 3 binary, 4 `IS [NOT] NULL`, 5 `[NOT] IN`, 6 `LIKE`,
//! 7 `CASE`, 8 a built-in function by name, 9 `ARRAY[…]`, 10 a cast to a
//! type cast the same whatever the session) and its parts.
//!
//! A fragment may end with a hash join's key filters on the scan's rows
//! (§M22 Q3): `u8` 3, `u32` filters and each as a column and the filter
//! ([`KeyFilter::write`](crate::keyfilter::KeyFilter)) — a row whose
//! column the filter does not hold is passed over, as the executor passes
//! it over first.
//!
//! A fragment may end with what the rows' reader keeps of them (§M22
//! Q2): `u8` 1 and `u32` expressions, a `DISTINCT` over the rows those
//! make — a row repeating one before it in the page, both surely passing
//! every condition, is passed over; or `u8` 2, `u64` n and `u32` sort
//! keys, each an expression and `u8` flags (1 descending, 2 `NULL`s
//! first), a top-n — a row with n rows of the page before it in that
//! order, all surely passing, is passed over.  It comes only when the
//! fragment carries every condition of the rows' way up, so a row passed
//! over is one the reader would drop too.  A node that does not read it
//! does not read the fragment, and keeps every row.
//!
//! An **aggregating** fragment (version 2, §M22 Q2) decides: a range
//! sends, for the rows of a page that pass every condition, each group's
//! key and its aggregates' partial states
//! ([`GroupAccumulator::partial`](crate::ext::GroupAccumulator::partial)),
//! which the executor combines as a parallel aggregation combines its
//! morsels'.  So it carries every condition of the statement's scan, its
//! `GROUP BY` and its aggregates' arguments (or it is not made), and a
//! node that cannot run it on a page — a value stored out of line, an
//! error — says so, and the executor aggregates the statement's rows
//! itself, as if no fragment had been: errors are raised where they are
//! now.  Its encoding: version 1's, `2` for `1`, then `u32` group
//! expressions and each, `u32` aggregates and each as its name and `u32`
//! arguments and each.  A group a node sends is an entry: the key of its
//! first row in the page (so groups come in the order their first rows
//! do, as one pass sees them), and `u32` values, the key's and the
//! states', each as [`Writer::value`] writes it.  An entry whose value is
//! empty: not aggregated.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::ast::{BinaryOp, UnaryOp};
use crate::catalog::Table;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::expr::{Ctx, Env, Expr};
use crate::ext::{Registry, Volatility};
use crate::plan::Plan;
use crate::types::{DataType, Value};

const VERSION: u8 = 1;
/// An aggregating fragment's version (§M22 Q2).
const AGGREGATING: u8 = 2;

const UNARY: [UnaryOp; 4] = [UnaryOp::Neg, UnaryOp::Plus, UnaryOp::Not, UnaryOp::BitNot];

const BINARY: [BinaryOp; 18] = [
    BinaryOp::Or,
    BinaryOp::And,
    BinaryOp::Eq,
    BinaryOp::NotEq,
    BinaryOp::Lt,
    BinaryOp::LtEq,
    BinaryOp::Gt,
    BinaryOp::GtEq,
    BinaryOp::Add,
    BinaryOp::Sub,
    BinaryOp::Mul,
    BinaryOp::Div,
    BinaryOp::Mod,
    BinaryOp::Concat,
    BinaryOp::Match,
    BinaryOp::NotMatch,
    BinaryOp::IMatch,
    BinaryOp::NotIMatch,
];

/// What the reader of a scan's rows keeps of them (§M22 Q2).
#[derive(Clone, Debug)]
pub enum Keep {
    /// One of each row (`DISTINCT`).
    Distinct,
    /// The first n in this order (a sort under a `LIMIT`).
    Top(Vec<crate::plan::SortKey>, usize),
}

/// The fragment of a scan of `table`'s rows that keeps those passing each
/// of `filters` it can carry (the others left to the executor), its
/// columns but `wanted`'s left out — `None` when it would narrow nothing,
/// or the table's rows are not as a node can read them alone.
pub(crate) fn of(
    table: &Table,
    wanted: Option<&[bool]>,
    filters: &[&Expr],
    keys: &[(usize, std::sync::Arc<crate::keyfilter::KeyFilter>)],
    keep: Option<(&Plan, &Keep)>,
    ctx: &Ctx,
) -> Option<Vec<u8>> {
    // Rows a node decodes as they are stored: no column dropped, added
    // since or changing its type.
    if !table.gone.is_empty() || !table.missing.is_empty() || table.converting.is_some() {
        return None;
    }
    let columns = table.columns.len();
    // What the reader keeps, with every condition on the rows' way up.
    let kept = keep.and_then(|(plan, k)| keeping(plan, k, table, ctx));
    let mut conditions = Vec::new();
    match &kept {
        Some((all, _)) => conditions.clone_from(all),
        None => {
            for f in filters {
                let mut parts = Vec::new();
                conjuncts(f, &mut parts);
                for p in parts {
                    let mut w = Writer(Vec::new());
                    if expr(p, table, ctx, &mut w).is_some() {
                        conditions.push(w.0);
                    }
                }
            }
        }
    }
    let narrowed = wanted.is_some_and(|w| w.len() >= columns && w.iter().take(columns).any(|x| !x));
    // A hash join's key filters, written.
    let mut keyed = Writer(Vec::new());
    let mut keys_written = 0u32;
    for (c, f) in keys {
        if *c >= columns {
            continue;
        }
        let mut w = Writer(Vec::new());
        w.u32(u32::try_from(*c).ok()?);
        if f.write(&mut w).is_some() {
            keyed.0.extend_from_slice(&w.0);
            keys_written += 1;
        }
    }
    if conditions.is_empty() && !narrowed && kept.is_none() && keys_written == 0 {
        return None;
    }
    let mut w = Writer(Vec::new());
    w.u8(VERSION).u32(u32::try_from(columns).ok()?);
    write_wanted(&mut w, columns, wanted.filter(|_| narrowed));
    w.u32(u32::try_from(conditions.len()).ok()?);
    for c in conditions {
        w.0.extend_from_slice(&c);
    }
    if keys_written > 0 {
        w.u8(3).u32(keys_written);
        w.0.extend_from_slice(&keyed.0);
    }
    if let Some((_, k)) = kept {
        w.0.extend_from_slice(&k);
    }
    Some(w.0)
}

/// `keep` of the rows `plan` makes of `table`'s, written: every condition
/// on their way up (each encoded), and the keep section — `None` unless a
/// node can run all of it.
fn keeping(plan: &Plan, keep: &Keep, table: &Table, ctx: &Ctx) -> Option<(Vec<Vec<u8>>, Vec<u8>)> {
    let (_, conditions, out) = source(plan)?;
    let mut all = Vec::new();
    let mut parts = Vec::new();
    for c in &conditions {
        conjuncts(c, &mut parts);
    }
    for p in parts {
        let mut w = Writer(Vec::new());
        expr(p, table, ctx, &mut w)?;
        all.push(w.0);
    }
    let over = |e: &Expr| e.map_columns(&|c| out[c].clone());
    let mut w = Writer(Vec::new());
    match keep {
        Keep::Distinct => {
            w.u8(1).u32(u32::try_from(out.len()).ok()?);
            for e in &out {
                expr(e, table, ctx, &mut w)?;
            }
        }
        Keep::Top(keys, n) => {
            w.u8(2).u64(u64::try_from(*n).ok()?);
            w.u32(u32::try_from(keys.len()).ok()?);
            for k in keys {
                expr(&over(&k.expr), table, ctx, &mut w)?;
                w.u8(u8::from(k.desc) | u8::from(k.nulls_first) << 1);
            }
        }
    }
    Some((all, w.0))
}

/// The wanted columns: `0`, all; `1` and a bit each.
fn write_wanted(w: &mut Writer, columns: usize, wanted: Option<&[bool]>) {
    match wanted {
        None => {
            w.u8(0);
        }
        Some(m) => {
            w.u8(1);
            let mut bits = vec![0u8; columns.div_ceil(8)];
            for (i, &x) in m.iter().take(columns).enumerate() {
                if x {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            w.0.extend_from_slice(&bits);
        }
    }
}

fn conjuncts<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::Binary(BinaryOp::And, l, r) => {
            conjuncts(l, out);
            conjuncts(r, out);
        }
        _ => out.push(e),
    }
}

/// `e` written to `w`, if a node can run it alone.
fn expr(e: &Expr, table: &Table, ctx: &Ctx, w: &mut Writer) -> Option<()> {
    let n = |len: usize| u32::try_from(len).ok();
    match e {
        Expr::Literal(v) => {
            w.u8(0).value(v);
        }
        Expr::Param(i) => {
            w.u8(0).value(ctx.params.get(*i)?);
        }
        Expr::Column(c) => {
            // An enum's value is stored as its label's number: a node
            // has no labels to compare.
            if matches!(table.columns.get(*c)?.ty, DataType::Enum(_)) {
                return None;
            }
            w.u8(1).u32(n(*c)?);
        }
        Expr::Unary(op, x) => {
            w.u8(2)
                .u8(u8::try_from(UNARY.iter().position(|o| o == op)?).ok()?);
            expr(x, table, ctx, w)?;
        }
        Expr::Binary(op, l, r) => {
            w.u8(3)
                .u8(u8::try_from(BINARY.iter().position(|o| o == op)?).ok()?);
            expr(l, table, ctx, w)?;
            expr(r, table, ctx, w)?;
        }
        Expr::IsNull(x, negated) => {
            w.u8(4);
            expr(x, table, ctx, w)?;
            w.u8(u8::from(*negated));
        }
        Expr::InList(x, list, negated) => {
            w.u8(5);
            expr(x, table, ctx, w)?;
            w.u32(n(list.len())?);
            for i in list {
                expr(i, table, ctx, w)?;
            }
            w.u8(u8::from(*negated));
        }
        Expr::Like {
            expr: x,
            pattern,
            negated,
            case_insensitive,
        } => {
            w.u8(6);
            expr(x, table, ctx, w)?;
            expr(pattern, table, ctx, w)?;
            w.u8(u8::from(*negated)).u8(u8::from(*case_insensitive));
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
        } => {
            w.u8(7);
            optional(operand.as_deref(), table, ctx, w)?;
            w.u32(n(whens.len())?);
            for (c, t) in whens {
                expr(c, table, ctx, w)?;
                expr(t, table, ctx, w)?;
            }
            optional(otherwise.as_deref(), table, ctx, w)?;
        }
        Expr::Call(f, args) => {
            // A built-in (a module cannot take a built-in's name), the
            // same for the same arguments always.
            let name = f.name();
            let same = ctx
                .registry
                .function(name)
                .is_some_and(|g| std::ptr::addr_eq(&**g, &**f));
            let builtin = Registry::shared_builtin().function(name).is_some();
            if !same || !builtin || f.volatility() != Volatility::Immutable {
                return None;
            }
            w.u8(8).str(name).u32(n(args.len())?);
            for a in args {
                expr(a, table, ctx, w)?;
            }
        }
        Expr::Array(items) => {
            w.u8(9).u32(n(items.len())?);
            for i in items {
                expr(i, table, ctx, w)?;
            }
        }
        Expr::Cast(x, ty) => {
            let to = u8::try_from(CASTS.iter().position(|t| t == ty)?).ok()?;
            w.u8(10).u8(to);
            expr(x, table, ctx, w)?;
        }
        _ => return None,
    }
    Some(())
}

/// The types a fragment casts to: those a value casts to the same way
/// whatever the session (not text, whose form of a float or a date is
/// the session's; not an enum, whose labels a node has not).
const CASTS: [DataType; 7] = [
    DataType::Bool,
    DataType::SmallInt,
    DataType::Integer,
    DataType::BigInt,
    DataType::Real,
    DataType::Float,
    DataType::Numeric,
];

fn optional(e: Option<&Expr>, table: &Table, ctx: &Ctx, w: &mut Writer) -> Option<()> {
    match e {
        None => {
            w.u8(0);
        }
        Some(e) => {
            w.u8(1);
            expr(e, table, ctx, w)?;
        }
    }
    Some(())
}

/// A fragment read back.
struct Fragment {
    columns: usize,
    wanted: Option<Vec<bool>>,
    conditions: Vec<Expr>,
    /// What the rows' reader keeps of them.
    keep: Option<Kept>,
    /// A hash join's key filters: a column each.
    keys: Vec<(usize, crate::keyfilter::KeyFilter)>,
}

/// A keep section read back.
enum Kept {
    Distinct(Vec<Expr>),
    Top(Vec<crate::plan::SortKey>, usize),
}

fn decode(b: &[u8]) -> Result<Fragment> {
    let mut r = Reader::new(b);
    if r.u8()? != VERSION {
        return Err(Error::internal("a malformed scan fragment"));
    }
    let mut f = header(&mut r)?;
    if r.peek() == Some(3) {
        r.u8()?;
        let n = r.u32()? as usize;
        for _ in 0..n.min(1024) {
            let c = r.u32()? as usize;
            if c >= f.columns {
                return Err(Error::internal("a malformed scan fragment"));
            }
            f.keys.push((c, crate::keyfilter::KeyFilter::read(&mut r)?));
        }
        if f.keys.len() != n {
            return Err(Error::internal("a malformed scan fragment"));
        }
    }
    if !r.is_empty() {
        f.keep = Some(match r.u8()? {
            1 => Kept::Distinct(read_exprs(&mut r, f.columns)?),
            2 => {
                let n = usize::try_from(r.u64()?).unwrap_or(usize::MAX);
                let count = r.u32()? as usize;
                let mut keys = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    let expr = read_expr(&mut r, f.columns, 0)?;
                    let flags = r.u8()?;
                    keys.push(crate::plan::SortKey {
                        expr,
                        desc: flags & 1 != 0,
                        nulls_first: flags & 2 != 0,
                    });
                }
                Kept::Top(keys, n)
            }
            _ => return Err(Error::internal("a malformed scan fragment")),
        });
    }
    if !r.is_empty() {
        return Err(Error::internal("a malformed scan fragment"));
    }
    Ok(f)
}

/// A fragment's columns, wanted columns and conditions, after its version.
fn header(r: &mut Reader) -> Result<Fragment> {
    let bad = || Error::internal("a malformed scan fragment");
    let columns = r.u32()? as usize;
    let wanted = match r.u8()? {
        0 => None,
        1 => {
            let bits = r.take(columns.div_ceil(8))?;
            Some(
                (0..columns)
                    .map(|i| bits[i / 8] & (1 << (i % 8)) != 0)
                    .collect(),
            )
        }
        _ => return Err(bad()),
    };
    let conditions = read_exprs(r, columns)?;
    Ok(Fragment {
        columns,
        wanted,
        conditions,
        keep: None,
        keys: Vec::new(),
    })
}

/// How deep an expression a node reads.
const DEPTH: usize = 256;

/// A count, then that many expressions.
fn read_exprs(r: &mut Reader, columns: usize) -> Result<Vec<Expr>> {
    let count = r.u32()? as usize;
    let mut out = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        out.push(read_expr(r, columns, 0)?);
    }
    Ok(out)
}

fn read_expr(r: &mut Reader, columns: usize, depth: usize) -> Result<Expr> {
    let bad = || Error::internal("a malformed scan fragment");
    if depth > DEPTH {
        return Err(bad());
    }
    let sub = |r: &mut Reader| read_expr(r, columns, depth + 1).map(Box::new);
    Ok(match r.u8()? {
        0 => Expr::Literal(r.value()?),
        1 => {
            let c = r.u32()? as usize;
            if c >= columns {
                return Err(bad());
            }
            Expr::Column(c)
        }
        2 => {
            let op = *UNARY.get(usize::from(r.u8()?)).ok_or_else(bad)?;
            Expr::Unary(op, sub(r)?)
        }
        3 => {
            let op = *BINARY.get(usize::from(r.u8()?)).ok_or_else(bad)?;
            let l = sub(r)?;
            Expr::Binary(op, l, sub(r)?)
        }
        4 => {
            let x = sub(r)?;
            Expr::IsNull(x, r.u8()? != 0)
        }
        5 => {
            let x = sub(r)?;
            let n = r.u32()? as usize;
            let mut list = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                list.push(*sub(r)?);
            }
            Expr::InList(x, list, r.u8()? != 0)
        }
        6 => {
            let expr = sub(r)?;
            let pattern = sub(r)?;
            Expr::Like {
                expr,
                pattern,
                negated: r.u8()? != 0,
                case_insensitive: r.u8()? != 0,
            }
        }
        7 => {
            let operand = match r.u8()? {
                0 => None,
                _ => Some(sub(r)?),
            };
            let n = r.u32()? as usize;
            let mut whens = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                let c = *sub(r)?;
                whens.push((c, *sub(r)?));
            }
            let otherwise = match r.u8()? {
                0 => None,
                _ => Some(sub(r)?),
            };
            Expr::Case {
                operand,
                whens,
                otherwise,
            }
        }
        8 => {
            let name = r.str()?;
            let f = Registry::shared_builtin()
                .function(&name)
                .cloned()
                .ok_or_else(bad)?;
            let n = r.u32()? as usize;
            let mut args = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                args.push(*sub(r)?);
            }
            Expr::Call(f, args)
        }
        9 => {
            let n = r.u32()? as usize;
            let mut items = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                items.push(*sub(r)?);
            }
            Expr::Array(items)
        }
        10 => {
            let ty = *CASTS.get(usize::from(r.u8()?)).ok_or_else(bad)?;
            Expr::Cast(sub(r)?, ty)
        }
        _ => return Err(bad()),
    })
}

/// `rows` (keys and stored rows) narrowed by `fragment`: those it keeps,
/// their columns not wanted left out.  A fragment this node cannot read
/// keeps every row as it is.
pub fn run(fragment: &[u8], rows: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(f) = decode(fragment) else {
        return rows;
    };
    READ.fetch_add(rows.len() as u64, Ordering::Relaxed);
    let registry = Registry::shared_builtin();
    let txn = Detached;
    let ctx = Ctx::new(&txn, &registry, &[]);
    // What a row is decoded for: the wanted columns, the conditions' and
    // what the keep section reads.
    let mut read = f.wanted.clone();
    if let Some(m) = &mut read {
        for c in &f.conditions {
            mark(c, m);
        }
        for (c, _) in &f.keys {
            m[*c] = true;
        }
        match &f.keep {
            Some(Kept::Distinct(out)) => out.iter().for_each(|e| mark(e, m)),
            Some(Kept::Top(keys, _)) => keys.iter().for_each(|k| mark(&k.expr, m)),
            None => {}
        }
    }
    // Each row: kept or not, and — when it surely passes — what the keep
    // section orders or compares it by.
    let judged: Vec<_> = rows
        .into_iter()
        .filter_map(|(k, v)| match narrow(&f, read.as_deref(), &ctx, &v) {
            (Narrowed::Drop, _) => None,
            (Narrowed::Keep(None), sure) => Some((k, v, sure)),
            (Narrowed::Keep(Some(n)), sure) => Some((k, n, sure)),
        })
        .collect();
    let kept = match &f.keep {
        None => judged.into_iter().map(|(k, v, _)| (k, v)).collect(),
        Some(keep) => {
            let before = judged.len();
            let kept = passed_over(keep, judged, &ctx);
            PASSED.fetch_add((before - kept.len()) as u64, Ordering::Relaxed);
            kept
        }
    };
    KEPT.fetch_add(kept.len() as u64, Ordering::Relaxed);
    kept
}

/// `rows` without those `keep` passes over: a row surely passing (its
/// decoded row given) that repeats one before it, or that has n before it
/// in the top-n's order.  A row whose values fail to compute stays.
fn passed_over(
    keep: &Kept,
    rows: Vec<(Vec<u8>, Vec<u8>, Option<Vec<Value>>)>,
    ctx: &Ctx,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let values = |row: &Option<Vec<Value>>, exprs: &mut dyn Iterator<Item = &Expr>| {
        let row = row.as_ref()?;
        let env = Env {
            row,
            outer: None,
            ctx,
        };
        exprs.map(|e| e.eval(&env)).collect::<Result<Vec<_>>>().ok()
    };
    match keep {
        Kept::Distinct(out) => {
            let mut seen = std::collections::HashSet::new();
            rows.into_iter()
                .filter(|(_, _, row)| {
                    values(row, &mut out.iter()).is_none_or(|key| seen.insert(key))
                })
                .map(|(k, v, _)| (k, v))
                .collect()
        }
        Kept::Top(keys, n) => {
            let ranked: Vec<_> = rows
                .into_iter()
                .map(|(k, v, row)| {
                    let key = values(&row, &mut keys.iter().map(|k| &k.expr));
                    (k, v, key)
                })
                .collect();
            let mut sure: Vec<&Vec<Value>> = ranked.iter().filter_map(|r| r.2.as_ref()).collect();
            if sure.len() <= *n {
                return ranked.into_iter().map(|(k, v, _)| (k, v)).collect();
            }
            if *n == 0 {
                return ranked
                    .into_iter()
                    .filter(|r| r.2.is_none())
                    .map(|(k, v, _)| (k, v))
                    .collect();
            }
            // The n-th in order: a row after it has n before it.
            let (_, nth, _) =
                sure.select_nth_unstable_by(*n - 1, |a, b| crate::exec::compare_keys(keys, a, b));
            let nth = (*nth).clone();
            ranked
                .into_iter()
                .filter(|(_, _, key)| {
                    key.as_ref().is_none_or(|key| {
                        crate::exec::compare_keys(keys, key, &nth) != std::cmp::Ordering::Greater
                    })
                })
                .map(|(k, v, _)| (k, v))
                .collect()
        }
    }
}

static READ: AtomicU64 = AtomicU64::new(0);
static KEPT: AtomicU64 = AtomicU64::new(0);
static PASSED: AtomicU64 = AtomicU64::new(0);
static KEYED: AtomicU64 = AtomicU64::new(0);

/// Rows this process's fragments passed over for a hash join's key
/// filters so far (§M22 Q3).
pub fn keyed_out_rows() -> u64 {
    KEYED.load(Ordering::Relaxed)
}

/// Rows this process's fragments passed over for what their reader keeps
/// (a `DISTINCT`'s repeats, rows past a top-N) so far.
pub fn passed_over_rows() -> u64 {
    PASSED.load(Ordering::Relaxed)
}

/// Rows this process's fragments have read, and kept, so far.
pub fn counts() -> (u64, u64) {
    (READ.load(Ordering::Relaxed), KEPT.load(Ordering::Relaxed))
}

enum Narrowed {
    Drop,
    /// Kept: as stored (`None`) or narrowed.
    Keep(Option<Vec<u8>>),
}

/// A stored row narrowed by `f`, and — when it surely passes every
/// condition — the row as decoded.
fn narrow(
    f: &Fragment,
    read: Option<&[bool]>,
    ctx: &Ctx,
    stored: &[u8],
) -> (Narrowed, Option<Vec<Value>>) {
    // (A value stored out of line: the row comes whole.)
    let mut resolve = |_, _| Err(Error::internal("stored out of line"));
    let Ok(row) = crate::encoding::decode_some(stored, f.columns, read, &mut resolve) else {
        return (Narrowed::Keep(None), None);
    };
    // A hash join's key filters, first: what they drop the executor drops
    // before any condition.
    if !f
        .keys
        .iter()
        .all(|(c, k)| row.get(*c).is_some_and(|v| k.holds(v)))
    {
        KEYED.fetch_add(1, Ordering::Relaxed);
        return (Narrowed::Drop, None);
    }
    let env = Env {
        row: &row,
        outer: None,
        ctx,
    };
    for c in &f.conditions {
        match c.holds(&env) {
            Ok(true) => {}
            Ok(false) => return (Narrowed::Drop, None),
            // Its error is the executor's to raise.
            Err(_) => return (Narrowed::Keep(None), None),
        }
    }
    let Some(wanted) = &f.wanted else {
        return (Narrowed::Keep(None), Some(row));
    };
    let out: Vec<Value> = row
        .iter()
        .enumerate()
        .map(|(i, v)| {
            if wanted.get(i).copied().unwrap_or(false) {
                v.clone()
            } else {
                Value::Null
            }
        })
        .collect();
    (
        Narrowed::Keep(Some(crate::encoding::encode_row(&out))),
        Some(row),
    )
}

/// `m` marked with the columns `e` reads.
fn mark(e: &Expr, m: &mut [bool]) {
    e.walk(&mut |x| {
        if let Expr::Column(c) = x
            && let Some(m) = m.get_mut(*c)
        {
            *m = true;
        }
    });
}

/// Whether `fragment` aggregates (version 2, §M22 Q2).
pub fn aggregates(fragment: &[u8]) -> bool {
    fragment.first() == Some(&AGGREGATING)
}

/// An aggregating fragment read back.
struct Aggregating {
    scan: Fragment,
    group: Vec<Expr>,
    aggs: Vec<(crate::ext::AggRef, Vec<Expr>)>,
}

fn decode_aggregating(b: &[u8]) -> Result<Aggregating> {
    let bad = || Error::internal("a malformed scan fragment");
    let mut r = Reader::new(b);
    if r.u8()? != AGGREGATING {
        return Err(bad());
    }
    let scan = header(&mut r)?;
    let group = read_exprs(&mut r, scan.columns)?;
    let n = r.u32()? as usize;
    let mut aggs = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        let name = r.str()?;
        let a = Registry::shared_builtin()
            .aggregate(&name)
            .cloned()
            .ok_or_else(bad)?;
        aggs.push((a, read_exprs(&mut r, scan.columns)?));
    }
    if !r.is_empty() {
        return Err(bad());
    }
    Ok(Aggregating { scan, group, aggs })
}

/// The most groups a page's answer holds: past them, the page ends at
/// the row before (the scan goes on from there).
const PAGE_GROUPS: usize = 4096;

/// Rows a node feeds its accumulators at once.
const FEED: usize = 1024;

/// A page's `rows` (keys and stored rows, in key order) aggregated by
/// `fragment`: an entry a group (see the module's notes), and how many of
/// the rows they hold — fewer than all when the groups grew past
/// [`PAGE_GROUPS`].  What a node cannot run comes as one entry with an
/// empty value: not aggregated.
pub fn aggregate_page(
    fragment: &[u8],
    rows: &[(Vec<u8>, Vec<u8>)],
) -> (Vec<(Vec<u8>, Vec<u8>)>, usize) {
    match try_aggregate_page(fragment, rows) {
        Ok(done) => done,
        Err(_) => (
            rows.first()
                .map(|(k, _)| vec![(k.clone(), Vec::new())])
                .unwrap_or_default(),
            rows.len(),
        ),
    }
}

/// A page's groups being fed.
struct PageGroups {
    index: crate::fasthash::FastMap<Vec<Value>, u32>,
    /// Each group's key and its first row's.
    groups: Vec<(Vec<Value>, Vec<u8>)>,
    accs: Vec<Box<dyn crate::ext::GroupAccumulator>>,
    /// Rows waiting to be fed: each one's group, and each aggregate's
    /// argument values.
    pending: Vec<u32>,
    args: Vec<Vec<Vec<Value>>>,
}

impl PageGroups {
    /// Feeds the pending rows.
    fn feed(&mut self, aggs: &[(crate::ext::AggRef, Vec<Expr>)]) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        for acc in &mut self.accs {
            acc.resize(self.groups.len());
        }
        for (((agg, _), acc), args) in aggs.iter().zip(&mut self.accs).zip(&mut self.args) {
            let vectors: Vec<crate::vector::Vector> = args
                .iter_mut()
                .map(|a| crate::vector::Vector::typed(std::mem::take(a)))
                .collect();
            let refs: Vec<&crate::vector::Vector> = vectors.iter().collect();
            let (mut rows, mut groups) = (Vec::new(), Vec::new());
            for (i, &g) in self.pending.iter().enumerate() {
                // Rows whose first argument is NULL left out, as the
                // executor leaves them.
                if agg.keeps_nulls() || refs.first().is_none_or(|a| !a.is_null(i)) {
                    rows.push(i as u32);
                    groups.push(g);
                }
            }
            acc.update(&rows, &groups, &refs)?;
        }
        self.pending.clear();
        Ok(())
    }
}

fn try_aggregate_page(
    fragment: &[u8],
    rows: &[(Vec<u8>, Vec<u8>)],
) -> Result<(Vec<(Vec<u8>, Vec<u8>)>, usize)> {
    let f = decode_aggregating(fragment)?;
    READ.fetch_add(rows.len() as u64, Ordering::Relaxed);
    let registry = Registry::shared_builtin();
    let txn = Detached;
    let ctx = Ctx::new(&txn, &registry, &[]);
    let mut read = vec![false; f.scan.columns];
    for e in f
        .scan
        .conditions
        .iter()
        .chain(&f.group)
        .chain(f.aggs.iter().flat_map(|(_, args)| args))
    {
        mark(e, &mut read);
    }
    let mut g = PageGroups {
        index: Default::default(),
        groups: Vec::new(),
        accs: f
            .aggs
            .iter()
            .map(|(a, _)| a.grouped().filter(|g| g.combinable()))
            .collect::<Option<_>>()
            .ok_or_else(|| Error::internal("an aggregate that cannot be combined"))?,
        pending: Vec::with_capacity(FEED),
        args: f
            .aggs
            .iter()
            .map(|(_, a)| vec![Vec::new(); a.len()])
            .collect(),
    };
    let mut consumed = rows.len();
    'rows: for (i, (k, v)) in rows.iter().enumerate() {
        let mut resolve = |_, _| Err(Error::internal("stored out of line"));
        let row = crate::encoding::decode_some(v, f.scan.columns, Some(&read), &mut resolve)?;
        let env = Env {
            row: &row,
            outer: None,
            ctx: &ctx,
        };
        for c in &f.scan.conditions {
            if !c.holds(&env)? {
                continue 'rows;
            }
        }
        let key = f
            .group
            .iter()
            .map(|e| e.eval(&env))
            .collect::<Result<Vec<_>>>()?;
        let group = match g.index.get(&key) {
            Some(&n) => n,
            None => {
                if g.groups.len() >= PAGE_GROUPS {
                    consumed = i;
                    break;
                }
                let n = g.groups.len() as u32;
                g.index.insert(key.clone(), n);
                g.groups.push((key, k.clone()));
                n
            }
        };
        for ((_, exprs), args) in f.aggs.iter().zip(&mut g.args) {
            for (e, a) in exprs.iter().zip(args) {
                a.push(e.eval(&env)?);
            }
        }
        g.pending.push(group);
        if g.pending.len() >= FEED {
            g.feed(&f.aggs)?;
        }
    }
    g.feed(&f.aggs)?;
    let mut out = Vec::with_capacity(g.groups.len());
    for (n, (key, first)) in g.groups.iter().enumerate() {
        let mut w = Writer(Vec::new());
        w.u32(u32::try_from(key.len() + g.accs.len()).map_err(|_| Error::internal("width"))?);
        for v in key {
            w.value(v);
        }
        for acc in &mut g.accs {
            w.value(&acc.partial(n)?);
        }
        out.push((first.clone(), w.0));
    }
    KEPT.fetch_add(out.len() as u64, Ordering::Relaxed);
    Ok((out, consumed))
}

/// What a scan feeding an aggregate reads, as a node would: its table,
/// key range, and its conditions and output as expressions over the
/// table's columns — `None` when the chain holds more than scans,
/// filters and projections.
fn source(plan: &Plan) -> Option<(&Plan, Vec<Expr>, Vec<Expr>)> {
    match plan {
        Plan::Scan {
            table,
            access,
            filter,
            ..
        } => {
            if access.secondary().is_some()
                || access.is_backward()
                || table.storage != crate::storage::ROW
            {
                return None;
            }
            let out = (0..table.columns.len()).map(Expr::Column).collect();
            Some((plan, filter.iter().cloned().collect(), out))
        }
        Plan::Filter { input, predicate }
        | Plan::Secure {
            input,
            policy: predicate,
        } => {
            let (scan, mut conditions, out) = source(input)?;
            conditions.push(predicate.map_columns(&|c| out[c].clone()));
            Some((scan, conditions, out))
        }
        Plan::Project { input, exprs } => {
            let (scan, conditions, out) = source(input)?;
            let out = exprs
                .iter()
                .map(|e| e.map_columns(&|c| out[c].clone()))
                .collect();
            Some((scan, conditions, out))
        }
        _ => None,
    }
}

/// `GROUP BY group` with `aggs` over `input`, aggregated where the rows are
/// kept — each range of a cluster sending its groups' partial states for
/// a page of rows, combined here (§M22 Q2) — when the store does, and the
/// whole aggregation can run so: a scan of a row table's primary key with
/// filters and projections only, every condition, group and argument as
/// a node runs it alone, every aggregate a built-in whose states
/// combine, no `DISTINCT` or `ORDER BY` in a call, this transaction's
/// own writes not in the span.  `None`: the executor aggregates.
pub(crate) fn aggregate<'a>(
    input: &'a Plan,
    group: &'a [Expr],
    aggs: &'a [crate::plan::Agg],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Option<crate::exec::Rows<'a>>> {
    if outer.is_some() || ctx.profile.is_some() || !ctx.txn.takes_fragments() {
        return Ok(None);
    }
    let builtin = Registry::shared_builtin();
    if !aggs.iter().all(|a| {
        !a.distinct
            && a.order.is_empty()
            && a.func.grouped().is_some_and(|g| g.combinable())
            && builtin
                .aggregate(a.func.name())
                .is_some_and(|b| b.same(&a.func))
    }) {
        return Ok(None);
    }
    let Some((scan, conditions, out)) = source(input) else {
        return Ok(None);
    };
    let Plan::Scan { table, access, .. } = scan else {
        return Ok(None);
    };
    if !table.gone.is_empty() || !table.missing.is_empty() || table.converting.is_some() {
        return Ok(None);
    }
    let env = Env {
        row: &[],
        outer: None,
        ctx,
    };
    // (Several ranges, `part IN (…)`: run here, in turn.)
    if matches!(access, crate::plan::Access::Key { any, .. } if !any.is_empty()) {
        return Ok(None);
    }
    let Some((start, end, None)) = crate::exec::key_range(table, access, &env)? else {
        return Ok(None);
    };
    let Some(fragment) = aggregating(table, &conditions, &out, group, aggs, ctx) else {
        return Ok(None);
    };
    let end_bound = end
        .as_deref()
        .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
    let Some(entries) =
        ctx.txn
            .scan_aggregated(std::ops::Bound::Included(&start), end_bound, &fragment)?
    else {
        return Ok(None);
    };
    combine(entries, group.len(), aggs)
}

/// The aggregating fragment of a scan of `table` whose rows pass
/// `conditions`, its output `out`, grouped by `group` with `aggs` — `None`
/// when a node could not run all of it.
fn aggregating(
    table: &Table,
    conditions: &[Expr],
    out: &[Expr],
    group: &[Expr],
    aggs: &[crate::plan::Agg],
    ctx: &Ctx,
) -> Option<Vec<u8>> {
    let columns = table.columns.len();
    let over = |e: &Expr| e.map_columns(&|c| out[c].clone());
    let mut read = vec![false; columns];
    let mut body = Writer(Vec::new());
    let mut list = |w: &mut Writer, exprs: &[Expr]| -> Option<()> {
        w.u32(u32::try_from(exprs.len()).ok()?);
        for e in exprs {
            mark(e, &mut read);
            expr(e, table, ctx, w)?;
        }
        Some(())
    };
    let mut parts = Vec::new();
    for c in conditions {
        conjuncts(c, &mut parts);
    }
    let parts: Vec<Expr> = parts.into_iter().cloned().collect();
    list(&mut body, &parts)?;
    let group: Vec<Expr> = group.iter().map(over).collect();
    list(&mut body, &group)?;
    body.u32(u32::try_from(aggs.len()).ok()?);
    for a in aggs {
        body.str(a.func.name());
        let args: Vec<Expr> = a.args.iter().map(over).collect();
        list(&mut body, &args)?;
    }
    let mut w = Writer(Vec::new());
    w.u8(AGGREGATING).u32(u32::try_from(columns).ok()?);
    write_wanted(&mut w, columns, Some(&read));
    w.0.extend_from_slice(&body.0);
    Some(w.0)
}

/// The groups' partial states `entries` hold, combined: the aggregate's
/// rows, groups in the order their first rows come — `None` when a node
/// did not aggregate, or combining them failed or grew past `work_mem`
/// (the executor then aggregates, and raises what fails).
fn combine<'a>(
    entries: nucleus_kv::KvIter<'_>,
    width: usize,
    aggs: &[crate::plan::Agg],
) -> Result<Option<crate::exec::Rows<'a>>> {
    let mut accs: Vec<Box<dyn crate::ext::GroupAccumulator>> =
        match aggs.iter().map(|a| a.func.grouped()).collect::<Option<_>>() {
            Some(a) => a,
            None => return Ok(None),
        };
    let limit = crate::budget::work_mem();
    let mut bytes = 0;
    let mut room = 0;
    let mut index: crate::fasthash::FastMap<Vec<Value>, usize> = Default::default();
    let mut keys: Vec<Vec<Value>> = Vec::new();
    for entry in entries {
        let (_, v) = entry?;
        if v.is_empty() {
            return Ok(None);
        }
        let Ok(values) = read_values(&v, width + aggs.len()) else {
            return Ok(None);
        };
        let mut values = values.into_iter();
        let key: Vec<Value> = values.by_ref().take(width).collect();
        let n = match index.get(&key) {
            Some(&n) => n,
            None => {
                bytes += crate::spill::row_bytes(&key)
                    + accs.iter().map(|a| a.group_bytes()).sum::<usize>();
                if bytes > limit {
                    return Ok(None);
                }
                let n = keys.len();
                index.insert(key.clone(), n);
                keys.push(key);
                if n + 1 > room {
                    room = (n + 1).max(room + room / 2).max(16);
                    for a in &mut accs {
                        a.resize(room);
                    }
                }
                n
            }
        };
        for (acc, state) in accs.iter_mut().zip(values) {
            if acc.combine(n, state).is_err() {
                return Ok(None);
            }
        }
    }
    // Aggregates over no rows: one group, when there is no GROUP BY.
    if keys.is_empty() && width == 0 {
        keys.push(Vec::new());
        for a in &mut accs {
            a.resize(1);
        }
    }
    let mut rows = Vec::with_capacity(keys.len());
    for (n, mut key) in keys.into_iter().enumerate() {
        for acc in &mut accs {
            match acc.finish(n) {
                Ok(v) => key.push(v),
                Err(_) => return Ok(None),
            }
        }
        rows.push(key);
    }
    COMBINED.fetch_add(1, Ordering::Relaxed);
    Ok(Some(Box::new(rows.into_iter().map(Ok))))
}

/// An entry's `width` values.
fn read_values(b: &[u8], width: usize) -> Result<Vec<Value>> {
    let mut r = Reader::new(b);
    if r.u32()? as usize != width {
        return Err(Error::internal("a malformed group"));
    }
    let values = (0..width).map(|_| r.value()).collect::<Result<Vec<_>>>()?;
    if !r.is_empty() {
        return Err(Error::internal("a malformed group"));
    }
    Ok(values)
}

static COMBINED: AtomicU64 = AtomicU64::new(0);

/// Aggregations this process combined from the ranges' groups so far.
pub fn combined() -> u64 {
    COMBINED.load(Ordering::Relaxed)
}

/// A node's fragment runs in no transaction: what would read the
/// database fails (nothing it carries does).
struct Detached;

impl nucleus_kv::KvTxn for Detached {
    fn read_ts(&self) -> nucleus_kv::Timestamp {
        nucleus_kv::Timestamp::from(0)
    }
    fn get(&self, _: &[u8]) -> nucleus_kv::Result<Option<Vec<u8>>> {
        Err(detached())
    }
    fn scan<'a>(
        &'a self,
        _: std::ops::Bound<&[u8]>,
        _: std::ops::Bound<&[u8]>,
    ) -> nucleus_kv::Result<nucleus_kv::KvIter<'a>> {
        Err(detached())
    }
    fn get_validated(&self, _: &[u8]) -> nucleus_kv::Result<Option<Vec<u8>>> {
        Err(detached())
    }
    fn scan_validated<'a>(
        &'a self,
        _: std::ops::Bound<&[u8]>,
        _: std::ops::Bound<&[u8]>,
    ) -> nucleus_kv::Result<nucleus_kv::KvIter<'a>> {
        Err(detached())
    }
    fn put(&mut self, _: &[u8], _: &[u8]) -> nucleus_kv::Result<()> {
        Err(detached())
    }
    fn delete(&mut self, _: &[u8]) -> nucleus_kv::Result<()> {
        Err(detached())
    }
    fn commit(self: Box<Self>) -> nucleus_kv::Result<nucleus_kv::Timestamp> {
        Err(detached())
    }
    fn rollback(self: Box<Self>) {}
}

fn detached() -> nucleus_kv::Error {
    nucleus_kv::Error::Storage("a scan's fragment reads nothing".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<(Vec<u8>, Vec<u8>)> {
        (0..10i64)
            .map(|i| {
                let row = [Value::Int(i), Value::Text(format!("t{i}"))];
                (vec![i as u8], crate::encoding::encode_row(&row))
            })
            .collect()
    }

    /// A fragment: two columns, the first wanted, `#0 < 4`.
    fn small() -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(VERSION).u32(2).u8(1);
        w.0.push(0b01);
        w.u32(1);
        w.u8(3).u8(4).u8(1).u32(0).u8(0).value(&Value::Int(4));
        w.0
    }

    #[test]
    fn a_fragment_keeps_the_rows_it_passes_and_the_columns_wanted() {
        let out = run(&small(), rows());
        assert_eq!(out.len(), 4);
        for (i, (k, v)) in out.iter().enumerate() {
            assert_eq!(k, &vec![i as u8]);
            let row = crate::encoding::decode_row(v, 2).unwrap();
            assert_eq!(row, vec![Value::Int(i as i64), Value::Null]);
        }
    }

    #[test]
    fn a_fragment_not_read_keeps_every_row() {
        let f = small();
        for cut in 0..f.len() {
            assert_eq!(run(&f[..cut], rows()), rows(), "cut at {cut}");
        }
        let mut longer = f.clone();
        longer.push(0);
        assert_eq!(run(&longer, rows()), rows());
        // A column past the table's, an unknown function, a deep nest.
        let mut w = Writer(Vec::new());
        w.u8(VERSION).u32(2).u8(0).u32(1).u8(1).u32(7);
        assert_eq!(run(&w.0, rows()), rows());
        let mut w = Writer(Vec::new());
        w.u8(VERSION)
            .u32(2)
            .u8(0)
            .u32(1)
            .u8(8)
            .str("no_such_function")
            .u32(0);
        assert_eq!(run(&w.0, rows()), rows());
        let mut w = Writer(Vec::new());
        w.u8(VERSION).u32(2).u8(0).u32(1);
        for _ in 0..1000 {
            w.u8(2).u8(2);
        }
        w.u8(0).value(&Value::Bool(true));
        assert_eq!(run(&w.0, rows()), rows());
    }

    #[test]
    fn a_row_whose_condition_fails_comes_whole() {
        // `10 / (#0 - 3) > 1`: an error at 3 (the executor's to raise).
        let mut w = Writer(Vec::new());
        w.u8(VERSION).u32(2).u8(1);
        w.0.push(0b01);
        w.u32(1);
        w.u8(3).u8(6);
        w.u8(3).u8(11).u8(0).value(&Value::Int(10));
        w.u8(3).u8(9).u8(1).u32(0).u8(0).value(&Value::Int(3));
        w.u8(0).value(&Value::Int(1));
        let out = run(&w.0, rows());
        let kept: Vec<u8> = out.iter().map(|(k, _)| k[0]).collect();
        // 10/(i-3) > 1: i = 4 (10), 5 (5), 6 (3), 7 (2), 8 (2); and 3
        // whole.
        assert_eq!(kept, vec![3, 4, 5, 6, 7, 8]);
        let whole = &out[0].1;
        assert_eq!(whole, &rows()[3].1);
    }
}
