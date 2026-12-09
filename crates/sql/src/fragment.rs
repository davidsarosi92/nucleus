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
//! 7 `CASE`, 8 a built-in function by name, 9 `ARRAY[…]`) and its parts.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::ast::{BinaryOp, UnaryOp};
use crate::catalog::Table;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::expr::{Ctx, Env, Expr};
use crate::ext::{Registry, Volatility};
use crate::types::{DataType, Value};

const VERSION: u8 = 1;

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

/// The fragment of a scan of `table`'s rows that keeps those passing each
/// of `filters` it can carry (the others left to the executor), its
/// columns but `wanted`'s left out — `None` when it would narrow nothing,
/// or the table's rows are not as a node can read them alone.
pub(crate) fn of(
    table: &Table,
    wanted: Option<&[bool]>,
    filters: &[&Expr],
    ctx: &Ctx,
) -> Option<Vec<u8>> {
    // Rows a node decodes as they are stored: no column dropped, added
    // since or changing its type.
    if !table.gone.is_empty() || !table.missing.is_empty() || table.converting.is_some() {
        return None;
    }
    let columns = table.columns.len();
    let mut conditions = Vec::new();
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
    let narrowed = wanted.is_some_and(|w| w.len() >= columns && w.iter().take(columns).any(|x| !x));
    if conditions.is_empty() && !narrowed {
        return None;
    }
    let mut w = Writer(Vec::new());
    w.u8(VERSION).u32(u32::try_from(columns).ok()?);
    match wanted.filter(|_| narrowed) {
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
    w.u32(u32::try_from(conditions.len()).ok()?);
    for c in conditions {
        w.0.extend_from_slice(&c);
    }
    Some(w.0)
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
        _ => return None,
    }
    Some(())
}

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
}

fn decode(b: &[u8]) -> Result<Fragment> {
    let bad = || Error::internal("a malformed scan fragment");
    let mut r = Reader::new(b);
    if r.u8()? != VERSION {
        return Err(bad());
    }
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
    let count = r.u32()? as usize;
    let mut conditions = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        conditions.push(read_expr(&mut r, columns, 0)?);
    }
    if !r.is_empty() {
        return Err(bad());
    }
    Ok(Fragment {
        columns,
        wanted,
        conditions,
    })
}

/// How deep an expression a node reads.
const DEPTH: usize = 256;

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
    // What a row is decoded for: the wanted columns and the conditions'.
    let mut read = f.wanted.clone();
    if let Some(m) = &mut read {
        for c in &f.conditions {
            mark(c, m);
        }
    }
    let kept: Vec<_> = rows
        .into_iter()
        .filter_map(|(k, v)| match narrow(&f, read.as_deref(), &ctx, &v) {
            Narrowed::Drop => None,
            Narrowed::Keep(None) => Some((k, v)),
            Narrowed::Keep(Some(v)) => Some((k, v)),
        })
        .collect();
    KEPT.fetch_add(kept.len() as u64, Ordering::Relaxed);
    kept
}

static READ: AtomicU64 = AtomicU64::new(0);
static KEPT: AtomicU64 = AtomicU64::new(0);

/// Rows this process's fragments have read, and kept, so far.
pub fn counts() -> (u64, u64) {
    (READ.load(Ordering::Relaxed), KEPT.load(Ordering::Relaxed))
}

enum Narrowed {
    Drop,
    /// Kept: as stored (`None`) or narrowed.
    Keep(Option<Vec<u8>>),
}

fn narrow(f: &Fragment, read: Option<&[bool]>, ctx: &Ctx, stored: &[u8]) -> Narrowed {
    // (A value stored out of line: the row comes whole.)
    let mut resolve = |_, _| Err(Error::internal("stored out of line"));
    let Ok(row) = crate::encoding::decode_some(stored, f.columns, read, &mut resolve) else {
        return Narrowed::Keep(None);
    };
    let env = Env {
        row: &row,
        outer: None,
        ctx,
    };
    for c in &f.conditions {
        match c.holds(&env) {
            Ok(true) => {}
            Ok(false) => return Narrowed::Drop,
            // Its error is the executor's to raise.
            Err(_) => return Narrowed::Keep(None),
        }
    }
    let Some(wanted) = &f.wanted else {
        return Narrowed::Keep(None);
    };
    let out: Vec<Value> = row
        .into_iter()
        .enumerate()
        .map(|(i, v)| {
            if wanted.get(i).copied().unwrap_or(false) {
                v
            } else {
                Value::Null
            }
        })
        .collect();
    Narrowed::Keep(Some(crate::encoding::encode_row(&out)))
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
