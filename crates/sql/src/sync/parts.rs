// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A shape larger than one answer holds (gh #79): its first copy goes in
//! parts, in the order of its keys, and the whole of it is compared by
//! merging both snapshots' rows by key, neither held in memory.
//!
//! A device that has a part says so: its position `p`, the commit the
//! rows it holds are at, and `upto`, the key of the last row it was sent.
//! An answer is then the changes since `p` of the rows up to `upto`, and
//! the next part after it, both at one snapshot: what the device holds is
//! at every moment the shape's rows up to a key, at one commit.  So a
//! copy goes on where it was, after a crash and on another session, and
//! no snapshot is held open meanwhile (what DBLog's watermarks do for a
//! table's copy beside its log, without the watermarks: the history gives
//! both snapshots).
//!
//! `upto` is a key the device was sent, never one merely looked at: of a
//! row the user may not read nothing is told, not that it is there.
//!
//! Only a shape whose rows are each their own answer
//! ([`RowwisePlans::alone`]) can be read so.

use std::collections::VecDeque;

use nucleus_kv::{KvTxn, Timestamp, TxnOptions};

use super::{Shape, Write, rounds};
use crate::catalog::{INDEX_PREFIX_LEN, Table};
use crate::error::Result;
use crate::live::{Context, ROWS, RowwisePlans};
use crate::types::{Row, Value};

/// A part's rows.
const PART: usize = 10_000;
/// And its bytes, about: the row that passes them is its last.
const PART_BYTES: usize = 8 << 20;
/// A part's rows under `sync_changes = 'parts'`, for tests.
const PART_IN_TESTS: usize = 3;
/// The rows read of the table at a time.
const BATCH: usize = 1024;

/// A part of a shape.
pub(crate) struct Part {
    pub(crate) rows: Vec<Row>,
    /// The key of the last row, if there are more.
    pub(crate) upto: Option<Vec<u8>>,
}

/// The rows that differ between two snapshots: those now, those then.
pub(crate) struct Differ {
    pub(crate) now: Vec<Row>,
    pub(crate) then: Vec<Row>,
}

/// A query's rows in the order of their keys, a batch read ahead.
struct Walk<'a> {
    cx: &'a Context<'a>,
    plans: &'a RowwisePlans,
    txn: &'a dyn KvTxn,
    ready: VecDeque<(Vec<u8>, Row)>,
    /// Where the next batch begins (`None`: nothing is left).
    next: Option<Vec<u8>>,
    /// The key it ends with.
    last: Option<&'a [u8]>,
}

impl<'a> Walk<'a> {
    /// The rows after key `after`, up to `last` and with it.
    fn new(
        cx: &'a Context<'a>,
        plans: &'a RowwisePlans,
        txn: &'a dyn KvTxn,
        after: Option<&[u8]>,
        last: Option<&'a [u8]>,
    ) -> Walk<'a> {
        let next = match after {
            // The least key past it.
            Some(k) => [k, &[0]].concat(),
            None => plans.table.index_prefix(0),
        };
        Walk {
            cx,
            plans,
            txn,
            ready: VecDeque::new(),
            next: Some(next),
            last,
        }
    }

    fn peek(&mut self) -> Result<Option<&(Vec<u8>, Row)>> {
        while self.ready.is_empty() {
            let Some(start) = self.next.take() else {
                return Ok(None);
            };
            crate::budget::check_now()?;
            let (rows, end) = self.plans.batch(self.txn, start, self.last, BATCH)?;
            self.next = end;
            self.ready = self.plans.run(self.cx, self.txn, rows)?.into();
        }
        Ok(self.ready.front())
    }

    fn take(&mut self) -> Option<(Vec<u8>, Row)> {
        self.ready.pop_front()
    }
}

/// About how much of an answer a row takes.
fn weight(row: &[Value]) -> usize {
    row.iter()
        .map(|v| match v {
            Value::Text(s) | Value::Char(s) => s.len(),
            Value::Bytea(b) => 2 * b.len(),
            Value::Ext(_, b) => b.len(),
            Value::Array(a) => weight(a),
            _ => 8,
        })
        .sum()
}

/// The next part of `plans`' rows at `now`, after key `after`.
pub(crate) fn next(
    cx: &Context<'_>,
    plans: &RowwisePlans,
    now: &dyn KvTxn,
    after: Option<&[u8]>,
    small: bool,
) -> Result<Part> {
    let most = if small { PART_IN_TESTS } else { PART };
    within(cx, || {
        let mut walk = Walk::new(cx, plans, now, after, None);
        let (mut rows, mut bytes) = (Vec::new(), 0);
        let mut last = Vec::new();
        while walk.peek()?.is_some() {
            if rows.len() == most || bytes > PART_BYTES {
                return Ok(Part {
                    rows,
                    upto: Some(last),
                });
            }
            if let Some((key, row)) = walk.take() {
                bytes += weight(&row);
                crate::budget::charge_rows(rows.len() + 1)?;
                rows.push(row);
                last = key;
            }
        }
        Ok(Part { rows, upto: None })
    })
}

/// The rows of shape `s` up to key `upto` that differ between the commit
/// `at` and `now`.  `None` where that is not to be known: the history no
/// longer reaches `at`, the table is another or was altered since, the
/// query was not one of single rows then — or more differ than an answer
/// holds: then too the shape is copied again.
pub(crate) fn differ(
    cx: &Context<'_>,
    s: &Shape,
    t: &Table,
    plans: &RowwisePlans,
    now: &dyn KvTxn,
    at: Timestamp,
    upto: Option<&[u8]>,
) -> Result<Option<Differ>> {
    crate::metrics::SYNC_WHOLE.inc();
    let past = cx.kv.begin(TxnOptions {
        at: Some(at),
        ..TxnOptions::read_only()
    });
    let past = match past {
        Ok(txn) => txn,
        Err(nucleus_kv::Error::SnapshotTooOld) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !super::same_table(&*past, s, t)? {
        return Ok(None);
    }
    // As its policies were (a query the user could not run then: again).
    let Ok(Some(before)) = rounds::plans_of(cx, s, &*past) else {
        return Ok(None);
    };
    let r = within(cx, || {
        let mut old = Walk::new(cx, &before, &*past, None, upto);
        let mut new = Walk::new(cx, plans, now, None, upto);
        let mut out = Differ {
            now: Vec::new(),
            then: Vec::new(),
        };
        loop {
            let which = match (old.peek()?, new.peek()?) {
                (None, None) => return Ok(Some(out)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((a, _)), Some((b, _))) => a.cmp(b),
            };
            let was = if which.is_le() { old.take() } else { None };
            let is = if which.is_ge() { new.take() } else { None };
            if let (Some((_, a)), Some((_, b))) = (&was, &is)
                && a == b
            {
                continue;
            }
            out.then.extend(was.map(|(_, r)| r));
            out.now.extend(is.map(|(_, r)| r));
            if out.then.len().max(out.now.len()) > ROWS {
                return Ok(None);
            }
            crate::budget::charge_rows(out.then.len() + out.now.len())?;
        }
    });
    match r {
        Err(e) if e.code == "72000" => Ok(None),
        r => r,
    }
}

/// The rows of a device's `writes` to `t`, as the shape reads them now.
pub(crate) fn written(
    cx: &Context<'_>,
    s: &Shape,
    t: &Table,
    plans: &RowwisePlans,
    now: &dyn KvTxn,
    writes: &[Write],
) -> Result<Vec<Row>> {
    let mut keys = Vec::new();
    for w in writes.iter().filter(|w| w.table == s.table) {
        // (One that is no key of the table was refused.)
        if let Ok(k) = super::key_values(now, t, w) {
            keys.push(crate::catalog::row_key(t, &k));
        }
    }
    keys.sort();
    keys.dedup();
    let who = crate::access::current_who();
    let rows = plans.read(cx, who.as_ref(), &[], now, &keys)?;
    Ok(rows.into_iter().map(|(_, r)| r).collect())
}

/// `f` under one statement's budget.
fn within<T>(cx: &Context<'_>, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let budget = (cx.budget)()?;
    crate::budget::with_budget(budget, f)
}

/// A row's key as a device is told it: the bytes past the table's own, in
/// hex.
pub(crate) fn told(key: &[u8]) -> String {
    nucleus_crypto::keys::to_hex(key.get(INDEX_PREFIX_LEN..).unwrap_or_default())
}

/// The key of a row of `t` a device was [`told`].
pub(crate) fn key_told(t: &Table, text: &str) -> Result<Vec<u8>> {
    let own = nucleus_crypto::keys::from_hex(text).filter(|b| !b.is_empty());
    let own = own.ok_or_else(|| {
        crate::error::Error::invalid_parameter("SYNC: a shape's \"upto\" is a server's own")
    })?;
    Ok([t.index_prefix(0), own].concat())
}
