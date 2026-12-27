// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Locking reads: `SELECT … FOR UPDATE [OF t, …] [NOWAIT | SKIP LOCKED]`
//! and the weaker forms (PLAN.md §M30 A5), a [`Plan::Lock`] run.
//!
//! Each row the query returns is, of every table the clause names,
//!
//! - *claimed* ([`crate::claims`]): the other transactions of the
//!   database can tell it is held;
//! - made a *premise* of the commit ([`KvTxn::premise`]): of this
//!   transaction and one that writes the row after its snapshot, one
//!   fails with `40001`.
//!
//! Nothing waits, so nothing deadlocks.  A row another transaction holds
//! is read by a plain `FOR UPDATE` all the same (one of the two fails at
//! its commit, if they both write), fails `NOWAIT` with `55P03`, and is
//! passed over by `SKIP LOCKED`.  A row changed since the snapshot can
//! only end in a conflict: it is one at once, or passed over.
//!
//! The claim comes first and the look for a change after it: a holder's
//! claim ends after its commit is there to be seen, so a row found free
//! is found changed too, if its last holder changed it.
//!
//! `SKIP LOCKED` under a `LIMIT` must go on past the rows it passes over,
//! and yet sort no more than it needs: the limit below takes the rows
//! asked for and as many as others hold, and four times as many while
//! that is not enough — from the start again, the rows held already being
//! its own.
//!
//! On a cluster a row's holders are in many processes and its reads are
//! validated already: `FOR UPDATE` is as strong there, `SKIP LOCKED` is
//! refused.
//!
//! [`KvTxn::premise`]: nucleus_kv::KvTxn::premise

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use crate::ast::LockWait;
use crate::catalog::Table;
use crate::claims::{self, Claimed};
use crate::error::{Error, Result};
use crate::exec::{Rows, build, env, row_counts};
use crate::expr::{Ctx, Env};
use crate::plan::{LockRows, Plan};
use crate::storage::TableStorage;
use crate::types::{Row, Value};

/// The rows of a table held one by one by a statement; past them the
/// table whole is the premise, as one row after another would take as
/// much memory as a write of them.
const ONE_BY_ONE: usize = 100_000;

/// The most rows `SKIP LOCKED` collects under a `LIMIT`; past them they
/// are read (and sorted) in one pass.
const ROUNDS: usize = 10_000;

/// The most of others' claims a first round allows for.
const OTHERS: usize = 1_000;

/// A table that stores rows, and how.
struct Part<'a> {
    table: Cow<'a, Table>,
    /// What its row keys begin with.
    prefix: Vec<u8>,
    storage: Arc<dyn TableStorage>,
}

/// The tables the rows of `t` are stored in.
fn parts_of<'a>(t: &'a Table, ctx: &Ctx) -> Result<Vec<Part<'a>>> {
    let tables: Vec<Cow<Table>> = match t.partition_by.is_some() {
        true => crate::partition::partitions(ctx.txn, t)?
            .into_iter()
            .map(Cow::Owned)
            .collect(),
        false => vec![Cow::Borrowed(t)],
    };
    tables
        .into_iter()
        .map(|table| {
            Ok(Part {
                prefix: table.index_prefix(0),
                storage: crate::storage::of(&table)?,
                table,
            })
        })
        .collect()
}

/// Holds the rows of one [`Plan::Lock`].
struct Holder<'a> {
    rows: &'a [LockRows],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
    /// Rows held of each table.
    held: Vec<usize>,
    /// Where each table's rows are: itself, or its partitions.
    parts: Vec<Vec<Part<'a>>>,
    /// Whether the store tells a change and its claims ([`KvTxn::tells_changes`]).
    ///
    /// [`KvTxn::tells_changes`]: nucleus_kv::KvTxn::tells_changes
    tells: bool,
}

impl<'a> Holder<'a> {
    fn new(rows: &'a [LockRows], ctx: &'a Ctx<'a>, outer: Option<&'a Env<'a>>) -> Result<Self> {
        Ok(Self {
            rows,
            ctx,
            outer,
            held: vec![0; rows.len()],
            parts: rows
                .iter()
                .map(|r| parts_of(&r.table, ctx))
                .collect::<Result<_>>()?,
            tells: ctx.txn.tells_changes(),
        })
    }

    /// Holds what `row` is of each table; `false`: it is passed over, as a
    /// row of it is another's or has changed — which goes to `passed`, and
    /// a row there already is passed over whatever became of it since.
    ///
    /// A premise cannot be taken back, so a claim whose row is one is kept
    /// to the transaction's end: let go of, another would take the row, and
    /// its commit would fail this one's.  So every claim comes first, and
    /// is undone only while nothing is a premise yet.
    fn hold(&mut self, row: &[Value], passed: Option<&mut HashSet<Vec<u8>>>) -> Result<bool> {
        let mark = claims::current(|c| c.made()).unwrap_or(0);
        let mut keys = Vec::with_capacity(self.rows.len());
        for ((r, held), parts) in self.rows.iter().zip(&mut self.held).zip(&self.parts) {
            if *held > ONE_BY_ONE {
                continue;
            }
            let e = env(row, self.ctx, self.outer);
            let vals = r
                .key
                .iter()
                .map(|k| k.eval(&e))
                .collect::<Result<Vec<_>>>()?;
            let key = match (r.whole, vals.as_slice()) {
                (true, [Value::Bytea(k)]) => k.to_vec(),
                (true, _) => return Err(Error::internal("a row to hold without its key")),
                (false, vals) => crate::catalog::row_key(&r.table, vals),
            };
            let part = parts
                .iter()
                .find(|p| key.starts_with(&p.prefix))
                .ok_or_else(|| Error::internal("a row to hold of no table"))?;
            let gone = passed.as_ref().is_some_and(|p| p.contains(&key));
            if gone || (self.tells && !claimed(r, &key, self.ctx)?) {
                claims::current(|c| c.undo_since(mark));
                if let Some(p) = passed {
                    p.insert(key);
                }
                return Ok(false);
            }
            keys.push((r, part, key));
            if r.wait == LockWait::Block {
                *held += 1;
                if *held > ONE_BY_ONE {
                    // Every row a premise.
                    for p in parts {
                        crate::dml::rows_are_premise(self.ctx.txn, &p.table)?;
                    }
                }
            }
        }
        for (i, (r, part, key)) in keys.into_iter().enumerate() {
            if part.storage.premise(self.ctx.txn, &part.table, &key)? {
                continue;
            }
            if r.wait != LockWait::Skip {
                // What its commit would come to.
                return Err(Error::serialization(
                    "could not serialize access due to concurrent update",
                ));
            }
            if i == 0 {
                claims::current(|c| c.undo_since(mark));
            }
            if let Some(p) = passed {
                p.insert(key);
            }
            return Ok(false);
        }
        Ok(true)
    }
}

/// Claims one row; `false`: it is passed over.
fn claimed(r: &LockRows, key: &[u8], ctx: &Ctx) -> Result<bool> {
    let claimed = claims::current(|c| c.claim(ctx.txn.instance(), key, r.strength));
    match (claimed, r.wait) {
        (Some(Claimed::Taken), LockWait::Skip) => Ok(false),
        (Some(Claimed::Taken), LockWait::Nowait) => Err(Error::lock_not_available(format!(
            "could not obtain lock on row in relation \"{}\"",
            r.table.name
        ))),
        (Some(Claimed::Full), LockWait::Skip | LockWait::Nowait) => {
            Err(Error::program_limit(format!(
                "the rows held by locking reads take more than {} MB of memory",
                claims::MOST >> 20
            ))
            .with_hint("take fewer rows at once: a smaller LIMIT, shorter transactions"))
        }
        // (On the statement's own thread always: `reads_context`.)
        (None, LockWait::Skip | LockWait::Nowait) => {
            Err(Error::internal("a locking read without a transaction"))
        }
        _ => Ok(true),
    }
}

/// The `LIMIT` under a [`Plan::Lock`], projections between them.
fn limit_of(mut input: &Plan) -> Option<&Plan> {
    loop {
        match input {
            Plan::Limit { .. } => return Some(input),
            Plan::Project { input: below, .. } => input = below,
            _ => return None,
        }
    }
}

/// The rows of `input`, `rows`' held.
pub(crate) fn run<'a>(
    input: &'a Plan,
    rows: &'a [LockRows],
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    if let Some(r) = rows.first() {
        // (A lock is for a write to come: PostgreSQL's refusal too.)
        crate::sequences::read_write(&format!("SELECT {}", r.strength.sql()))?;
    }
    let mut holder = Holder::new(rows, ctx, outer)?;
    if !rows.iter().any(|r| r.wait == LockWait::Skip) {
        return Ok(Box::new(build(input, ctx, outer)?.map(move |r| {
            let row = r?;
            holder.hold(&row, None)?;
            Ok(row)
        })));
    }
    if !holder.tells {
        return Err(Error::feature(
            "SKIP LOCKED is not supported on a cluster: its servers do not tell each other the rows they hold",
        )
        .with_hint("a queue's TAKE hands each task to one worker"));
    }
    let limit = limit_of(input);
    let (count, offset) = match limit {
        Some(Plan::Limit { limit, offset, .. }) => {
            row_counts(limit.as_ref(), offset.as_ref(), ctx, outer)?
        }
        _ => (None, 0),
    };
    let want = count.map(|n| n.saturating_add(offset));
    if count == Some(0) {
        return Ok(Box::new(std::iter::empty()));
    }
    let Some((node, want)) = limit.zip(want).filter(|(_, w)| *w <= ROUNDS) else {
        // One pass, as far as it is read.
        if let Some(l) = limit {
            ctx.takes
                .borrow_mut()
                .insert(l as *const Plan as usize, None);
        }
        let held = build(input, ctx, outer)?.filter_map(move |r| match r {
            Err(e) => Some(Err(e)),
            Ok(row) => match holder.hold(&row, None) {
                Ok(true) => Some(Ok(row)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            },
        });
        return Ok(Box::new(
            held.skip(offset).take(count.unwrap_or(usize::MAX)),
        ));
    };
    let others = claims::current(|c| c.of_others(ctx.txn.instance())).unwrap_or(0);
    let mut take = want + others.min(OTHERS);
    // What was passed over stays so in the rounds after, though its holder
    // let go of it meanwhile: a round then returns what the ones before it
    // held, and more.  (But for rows the order leaves equal: one held and
    // not returned is held to the end, see [`Holder::hold`].)
    let mut passed = HashSet::new();
    loop {
        crate::budget::check_cancelled()?;
        ctx.takes
            .borrow_mut()
            .insert(node as *const Plan as usize, Some(take));
        let mut out: Vec<Row> = Vec::new();
        let mut seen = 0;
        for r in build(input, ctx, outer)? {
            let row = r?;
            seen += 1;
            if holder.hold(&row, Some(&mut passed))? {
                out.push(row);
                if out.len() == want {
                    break;
                }
            }
        }
        if out.len() == want || seen < take {
            return Ok(Box::new(out.into_iter().skip(offset).map(Ok)));
        }
        take = take.saturating_mul(4).max(64);
    }
}
