// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Sync between devices and a server (PLAN.md §M16.7, D24).
//!
//! A device's database keeps *shapes* — one table's rows a query
//! selects on the server, read as the device's user, so its policies
//! decide what the device holds — and an outbox of its own writes.  Its
//! driver asks the device for a request (`SYNC REQUEST`), runs it on the
//! server (`SYNC $1`) and gives the answer back (`SYNC APPLY $1`); the
//! network is the driver's, so every transport carries sync as it is.
//!
//! This file is the server's half: [`exchange`] reads a request and
//! answers, at one snapshot, each shape's changes since the device's
//! position — the shape read at that commit and now, compared by
//! primary key (time travel, §M14.14); the whole shape when the history
//! no longer reaches it.  While its session lives, the rows compared are
//! those written since alone ([`rounds`], gh #76).  Prior art: ElectricSQL's shapes (one table, a
//! `WHERE`, an offset to resume from, a refetch when it is gone).
//! A shape larger than one answer is copied in parts ([`parts`], gh #79).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use nucleus_kv::{Kv, KvTxn, Timestamp, TxnOptions};

use crate::ast::{Expr, Query, SelectItem, SetExpr, Statement, TableRef};
use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::json::form::{self, Node};
use crate::live::{Asked, Context};
use crate::session::{OutColumn, Output};
use crate::types::{DataType, Row, Value};

use rounds::Rounds;

pub mod device;
mod parts;
pub(crate) mod rounds;

/// The exchange's form, as a request and its answer say it (`form`; one
/// without is 0): from 1 on, a changed row comes as its changed columns, a
/// device's update goes so, and a large shape is copied in parts (gh #79).
/// Each side uses it with a side that said it.
const FORM: i64 = 1;

/// The most shapes one request may name.
pub const SHAPES: usize = 64;

// ------------------------------------------------------------ the clock

/// The server's hybrid logical clock: microseconds since 1970, never
/// below the last given or seen (Kulkarni et al., 2014).
static CLOCK: AtomicI64 = AtomicI64::new(0);

fn wall_micros(kv: &dyn Kv) -> i64 {
    kv.wall_clock()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The clock's next value: the wall clock, or one past the last.
pub(crate) fn tick(kv: &dyn Kv) -> i64 {
    advance(wall_micros(kv))
}

/// The clock moved to `wall`, or one past its last value.
fn advance(wall: i64) -> i64 {
    let mut last = CLOCK.load(Ordering::Relaxed);
    loop {
        let next = wall.max(last.saturating_add(1));
        match CLOCK.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(l) => last = l,
        }
    }
}

/// How far a clock seen may be ahead of this wall clock: 5 minutes, the
/// skew Kerberos allows.  A hybrid logical clock is only as good as the
/// bound on its drift (Kulkarni et al.'s ε, CockroachDB's maximum
/// offset): without one, a device whose clock said the year 2300 would
/// carry every later clock there, and its writes would win every row
/// under last writer wins for as long.
pub(crate) const MOST_AHEAD: i64 = 5 * 60 * 1_000_000;

/// The clock raised to a clock seen (a device's, or the server's on a
/// device), up to [`MOST_AHEAD`] past the wall clock.
pub(crate) fn seen(kv: &dyn Kv, clock: i64) {
    let most = wall_micros(kv).saturating_add(MOST_AHEAD);
    CLOCK.fetch_max(clock.min(most), Ordering::Relaxed);
}

// ------------------------------------------------------------ json

/// A `json` document's bytes, parsed from a request's text or value.
pub(crate) fn document(v: &Value) -> Result<Vec<u8>> {
    match v {
        Value::Text(s) => Ok(crate::json::bytes(&crate::json::from_text(s)?)?.to_vec()),
        Value::Ext(t, b) if t.name() == "json" => Ok(b.to_vec()),
        Value::Null => Err(Error::invalid_parameter("SYNC: the request is NULL")),
        _ => Err(Error::invalid_parameter(
            "SYNC: the request is json or its text",
        )),
    }
}

/// An object's member (`None`: absent or `null`).
pub(crate) fn member<'a>(b: &'a [u8], key: &str) -> Result<Option<&'a [u8]>> {
    Ok(crate::json::ops::field(b, key)?.filter(|m| !matches!(form::root(m), Ok(Node::Null))))
}

/// An array's elements (an absent member: none).
pub(crate) fn elements(b: Option<&[u8]>) -> Result<Vec<&[u8]>> {
    let Some(b) = b else { return Ok(Vec::new()) };
    match form::root(b)? {
        Node::Array(a) => (0..a.len()).map(|i| a.bytes(i)).collect(),
        _ => Err(Error::invalid_parameter("SYNC: an array was expected")),
    }
}

/// A member's text (a string's own; a number's digits).
pub(crate) fn text(b: &[u8], key: &str) -> Result<Option<String>> {
    match member(b, key)? {
        Some(m) => crate::json::ops::as_text(m),
        None => Ok(None),
    }
}

/// The table a shape, a write or a result is of: `"table"`, in `"schema"`
/// (`public` without one, as every table was before there were others).
pub(crate) fn table_name(b: &[u8]) -> Result<Option<String>> {
    let schema = text(b, "schema")?;
    Ok(text(b, "table")?.map(|t| crate::schemas::with_schema(schema.as_deref(), &t)))
}

/// Table `name`'s members in the exchange, as [`table_name`] reads them.
pub(crate) fn table_members(name: &str) -> Vec<(&'static str, Vec<u8>)> {
    let (schema, table) = crate::schemas::split(name);
    let mut out = vec![("table", j_str(table))];
    if schema != crate::schemas::PUBLIC {
        out.push(("schema", j_str(schema)));
    }
    out
}

/// A member that is a whole number.
pub(crate) fn int(b: &[u8], key: &str) -> Result<Option<i64>> {
    match text(b, key)? {
        Some(t) => t
            .parse()
            .map(Some)
            .map_err(|_| Error::invalid_parameter(format!("SYNC: \"{key}\" is a whole number"))),
        None => Ok(None),
    }
}

pub(crate) fn j_str(s: &str) -> Vec<u8> {
    crate::json::ops::string(s)
}

pub(crate) fn j_int(n: i64) -> Vec<u8> {
    let mut out = Vec::new();
    form::put_int(&mut out, n);
    out
}

pub(crate) fn j_bool(b: bool) -> Vec<u8> {
    let mut out = Vec::new();
    form::put_bool(&mut out, b);
    out
}

pub(crate) fn j_null() -> Vec<u8> {
    let mut out = Vec::new();
    form::put_null(&mut out);
    out
}

/// A value of type `ty` from its `json` form ([`crate::json::ops::from_value`]'s
/// inverse): `null` is `NULL`, a `json` column keeps it, an array's
/// elements go one by one, anything else is read from its text as a
/// `CAST` would.
pub(crate) fn value_of(txn: &dyn KvTxn, b: &[u8], ty: DataType) -> Result<Value> {
    let node = form::root(b)?;
    if matches!(node, Node::Null) {
        return Ok(Value::Null);
    }
    if ty == crate::json::data_type() {
        return Ok(crate::json::value(b.to_vec()));
    }
    if let (Node::Array(a), Some(elem)) = (&node, ty.element()) {
        let mut items = Vec::with_capacity(a.len());
        for i in 0..a.len() {
            items.push(value_of(txn, a.bytes(i)?, elem)?);
        }
        return Ok(Value::Array(items));
    }
    let v = match node {
        Node::Bool(b) => Value::Bool(b),
        _ => Value::Text(crate::json::ops::as_text(b)?.unwrap_or_default()),
    };
    crate::enums::cast(txn, v, ty)
}

pub(crate) fn j_object(pairs: Vec<(&str, Vec<u8>)>) -> Result<Vec<u8>> {
    crate::json::ops::object_of(pairs)
}

pub(crate) fn j_array(items: &[Vec<u8>]) -> Result<Vec<u8>> {
    crate::json::ops::array_of(items)
}

/// A row as an object of `columns`' names.
pub(crate) fn row_object(columns: &[OutColumn], row: &[Value]) -> Result<Vec<u8>> {
    let mut pairs = Vec::with_capacity(columns.len());
    for (c, v) in columns.iter().zip(row) {
        pairs.push((c.name.as_str(), crate::json::ops::from_value(v)?));
    }
    j_object(pairs)
}

/// Of a row, the columns `which` alone.
fn some_object(columns: &[OutColumn], row: &[Value], which: &[usize]) -> Result<Vec<u8>> {
    let mut pairs = Vec::with_capacity(which.len());
    for &i in which {
        pairs.push((
            columns[i].name.as_str(),
            crate::json::ops::from_value(&row[i])?,
        ));
    }
    j_object(pairs)
}

/// A commit.
fn j_position(at: Timestamp) -> Vec<u8> {
    j_int(i64::try_from(u64::from(at)).unwrap_or(i64::MAX))
}

// ------------------------------------------------------------ shapes

/// A shape a request names.
pub(crate) struct Shape {
    pub(crate) name: String,
    /// Its query's text, as the device keeps it.
    pub(crate) query: String,
    pub(crate) stmt: Statement,
    /// The table it reads.
    pub(crate) table: String,
    /// The commit the device holds it at (`None`: it holds none).
    pub(crate) position: Option<Timestamp>,
    /// The key it holds the rows up to ([`parts::told`]), its first copy
    /// not whole yet.
    pub(crate) upto: Option<String>,
}

/// A change a device is told.
struct Change {
    /// `1`: a row there now; `-1`: one gone; `2`: a row it has, changed.
    what: i64,
    row: Row,
    /// `2`: the columns told, the key's among them.
    columns: Vec<usize>,
}

/// The query of a shape: `SELECT columns FROM t [WHERE …]` — one table,
/// plain columns (or `*`), no grouping, ordering or limit; and the
/// table's name.  `0A000` for another form.
pub(crate) fn shape_query(text: &str) -> Result<(Statement, String)> {
    let refuse = |why: &str| Err(Error::feature(format!("a sync shape {why}")));
    let mut stmts = crate::parser::parse(text)?;
    if stmts.len() != 1 {
        return refuse("is one query");
    }
    let Statement::Query(q) = stmts.remove(0) else {
        return refuse("is a query");
    };
    let Query {
        with,
        body,
        order_by,
        limit,
        offset,
        locking: _, // (none: it were a `Locking`)
    } = &q;
    if with.is_some() || !order_by.is_empty() || limit.is_some() || offset.is_some() {
        return refuse("has no WITH, ORDER BY, LIMIT or OFFSET");
    }
    let SetExpr::Select(sel) = body else {
        return refuse("is one SELECT");
    };
    if sel.distinct
        || !sel.group_by.is_empty()
        || sel.grouping_sets.is_some()
        || sel.having.is_some()
        || !sel.windows.is_empty()
    {
        return refuse("has no DISTINCT, GROUP BY, HAVING or windows");
    }
    let table = match sel.from.as_slice() {
        [
            TableRef::Table {
                schema,
                name,
                sample: None,
                as_of: None,
                columns,
                ..
            },
        ] if columns.is_empty() => crate::schemas::with_schema(schema.as_deref(), name),
        _ => return refuse("reads one table"),
    };
    for item in &sel.items {
        match item {
            SelectItem::Wildcard => {}
            SelectItem::Expr {
                expr: Expr::Column { .. },
                alias: None,
            } => {}
            _ => return refuse("selects its table's columns, unrenamed"),
        }
    }
    Ok((Statement::Query(q), table))
}

/// Shape `s`'s rows at `txn`'s snapshot, as the session's user: its
/// columns, rows and the ranges it read.
fn read_shape(cx: &Context<'_>, s: &Shape, txn: &mut dyn KvTxn) -> Result<crate::live::Run> {
    let key = format!("\u{2}sync {}", s.query);
    let who = crate::access::current_who();
    let asked = Asked {
        stmt: &s.stmt,
        key: &key,
        params: &[],
        who: who.as_ref(),
        rowwise: false,
    };
    crate::live::run(cx, &asked, txn)
}

/// What a device is told of a shape.
struct ShapeAnswer {
    name: String,
    query: String,
    table: String,
    reset: bool,
    columns: Vec<OutColumn>,
    /// The table's definitions of `columns`, and its primary key.
    defined: Vec<(String, String, bool)>,
    key: Vec<String>,
    changes: Vec<Change>,
    /// What the device held as it asked, and how far its copy is now.
    since: Option<Timestamp>,
    from: Option<String>,
    upto: Option<Vec<u8>>,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    /// The table, and its rows now by key (kept when writes are answered).
    defined_table: Table,
    current: HashMap<Row, Row>,
}

/// The positions of `t`'s primary key's columns among `columns`, which
/// must hold them all.
fn key_positions(t: &Table, columns: &[OutColumn]) -> Result<Vec<usize>> {
    if t.primary_key.is_empty() {
        return Err(Error::feature(format!(
            "a sync shape reads a table with a primary key, and \"{}\" has none",
            t.name
        )));
    }
    t.primary_key
        .iter()
        .map(|&c| {
            let name = &t.columns[c].name;
            columns.iter().position(|o| &o.name == name).ok_or_else(|| {
                Error::feature(format!(
                    "a sync shape selects its table's primary key (\"{name}\")"
                ))
            })
        })
        .collect()
}

/// Refuses a shape of a catalog's view or another module's schema.
pub(crate) fn of_a_table(cx: &Context<'_>, table: &str) -> Result<()> {
    let schema = crate::schemas::schema_of(table);
    if schema != crate::schemas::PUBLIC && cx.reg.schema(schema).is_some() {
        return Err(Error::feature("a sync shape reads one table"));
    }
    Ok(())
}

/// Shape `s` now (`now`, the snapshot answered at) and its changes since
/// the device's position.
fn answer_shape(
    cx: &Context<'_>,
    s: &Shape,
    now: &mut dyn KvTxn,
    writes: &[Write],
    rounds: &mut Rounds,
    form: i64,
) -> Result<ShapeAnswer> {
    of_a_table(cx, &s.table)?;
    let Some(t) = crate::catalog::get_table(&*now, &s.table)? else {
        return Err(Error::undefined_table(format!(
            "relation \"{}\" does not exist",
            s.table
        )));
    };
    if t.stream.is_some() {
        return Err(Error::feature("a sync shape reads a table, not a stream"));
    }
    if !t.subject.is_empty() {
        return Err(Error::feature(
            "a sync shape cannot read a table with subject columns: its copies would outlive FORGET SUBJECT",
        ));
    }
    let bound_check = {
        let ro: &dyn KvTxn = &*now;
        crate::binder::Binder::new(ro, cx.reg)
            .checked()
            .query(match &s.stmt {
                Statement::Query(q) => q,
                _ => unreachable!(),
            })?
    };
    crate::live::refuse_timed(&bound_check.plan)?;
    if let Some(at) = s.position
        && at > now.read_ts()
    {
        return Err(Error::invalid_parameter(format!(
            "SYNC: shape \"{}\"'s position is past the server's newest commit",
            s.name
        )));
    }
    let keep = writes.iter().any(|w| w.table == s.table);
    let held = match &s.upto {
        Some(k) => Some(parts::key_told(&t, k)?),
        None => None,
    };
    let read = compared(cx, s, now, &t, &bound_check, writes, rounds, form, &held)?;
    let keys = key_positions(&t, &read.columns)?;
    let key_of = |r: &Row| -> Row { keys.iter().map(|&i| r[i].clone()).collect() };
    let defined = read
        .columns
        .iter()
        .map(|o| {
            let c = t.columns.iter().find(|c| c.name == o.name);
            (
                o.name.clone(),
                c.map(crate::ncatalog::base_text)
                    .unwrap_or_else(|| o.ty.to_string()),
                c.is_some_and(|c| !c.nullable),
            )
        })
        .collect();
    let key: Vec<String> = (keys.iter())
        .map(|&i| read.columns[i].name.clone())
        .collect();
    let mut changes = Vec::new();
    let reset = read.past.is_none();
    let there = |row: Row| Change {
        what: 1,
        row,
        columns: Vec::new(),
    };
    // (A row of the device's own write may lie past what it holds.)
    let past_held = |r: &Row| match &held {
        Some(k) => crate::catalog::row_key(&t, &key_of(r)) > *k,
        None => false,
    };
    match read.past {
        None => changes.extend(read.rows.iter().cloned().map(there)),
        Some(old) => {
            let mut before: HashMap<Row, Row> = HashMap::with_capacity(old.len());
            for r in old {
                if !past_held(&r) {
                    before.insert(key_of(&r), r);
                }
            }
            let mut came = Vec::new();
            for r in &read.rows {
                match before.remove(&key_of(r)) {
                    Some(o) if &o == r => {}
                    Some(o) if form >= 1 => {
                        let columns = columns_changed(&keys, &o, r)?;
                        came.push(match columns.len() < r.len() {
                            true => Change {
                                what: 2,
                                row: r.clone(),
                                columns,
                            },
                            false => there(r.clone()),
                        });
                    }
                    None if past_held(r) => {}
                    _ => came.push(there(r.clone())),
                }
            }
            let mut gone: Vec<Row> = before.into_values().collect();
            gone.sort_by(|a, b| {
                let (x, y) = (key_of(a), key_of(b));
                x.iter()
                    .zip(&y)
                    .map(|(u, v)| u.sort_cmp(v))
                    .find(|o| o.is_ne())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            changes.extend(gone.into_iter().map(|row| Change {
                what: -1,
                row,
                columns: Vec::new(),
            }));
            changes.extend(came);
        }
    }
    changes.extend(read.part.into_iter().map(there));
    if !read.by_keys {
        rounds.compared(s, now.read_ts(), !reset && changes.is_empty());
    } else if changes.is_empty() {
        rounds.quiet(s, now.read_ts());
    }
    let current = if keep {
        let own = read.own.as_ref().unwrap_or(&read.rows);
        own.iter().map(|r| (key_of(r), r.clone())).collect()
    } else {
        HashMap::new()
    };
    Ok(ShapeAnswer {
        current,
        name: s.name.clone(),
        query: s.query.clone(),
        table: t.name.clone(),
        reset,
        columns: read.columns,
        defined,
        key,
        changes,
        since: s.position,
        from: s.upto.clone(),
        upto: read.upto,
        ranges: read.ranges,
        defined_table: t,
    })
}

/// The columns of a row changed from `was` to `is` a device is told: the
/// key's, and those whose `json` is another now.
fn columns_changed(keys: &[usize], was: &[Value], is: &[Value]) -> Result<Vec<usize>> {
    let mut out = Vec::new();
    for (i, (a, b)) in was.iter().zip(is).enumerate() {
        if keys.contains(&i) || crate::json::ops::from_value(a)? != crate::json::ops::from_value(b)?
        {
            out.push(i);
        }
    }
    Ok(out)
}

/// What is compared of shape `s` for a device that holds it at its
/// position, up to the key `held` (`None`: all of it).
#[allow(clippy::too_many_arguments)]
fn compared(
    cx: &Context<'_>,
    s: &Shape,
    now: &mut dyn KvTxn,
    t: &Table,
    bound: &crate::binder::Bound,
    writes: &[Write],
    rounds: &mut Rounds,
    form: i64,
    held: &Option<Vec<u8>>,
) -> Result<Compared> {
    let by_keys = rounds.written(cx, s, &*now, t, bound, writes, held.as_deref())?;
    if held.is_none() {
        if let Some(c) = by_keys {
            return Ok(c);
        }
        if form < 1 || !rounds.small {
            match compared_whole(cx, s, now, t, s.position) {
                // Too large for one answer.
                Err(e) if e.code == "54000" && form >= 1 => {}
                r => return r,
            }
        }
    }
    let plans = match cx.kv.keeps_history() {
        true => rounds::rowwise(bound, &*now),
        false => None,
    };
    let Some(plans) = plans else {
        // Whole, or why not.  (A copy begun in parts begins again.)
        let position = s.position.filter(|_| held.is_none());
        return compared_whole(cx, s, now, t, position).map_err(|e| match e.code {
            "54000" => e.with_hint(
                "A larger shape is copied in parts by a server that keeps its history (--history), where each row's WHERE and policies read that row alone",
            ),
            _ => e,
        });
    };
    let now: &dyn KvTxn = now;
    let next = |after: Option<&[u8]>| parts::next(cx, &plans, now, after, rounds.small);
    let own = parts::written(cx, s, t, &plans, now, writes)?;
    let fresh = |rows, past| Compared {
        columns: rounds::columns_of(bound),
        rows,
        past,
        ranges: plans.ranges(),
        by_keys: false,
        own: Some(own),
        part: Vec::new(),
        upto: None,
    };
    let known = match (by_keys, s.position) {
        (Some(c), _) => c,
        (None, position) => {
            let differ = match position {
                Some(at) => parts::differ(cx, s, t, &plans, now, at, held.as_deref())?,
                None => None,
            };
            match differ {
                Some(d) => fresh(d.now, Some(d.then)),
                None => {
                    let part = next(None)?;
                    return Ok(Compared {
                        upto: part.upto,
                        ..fresh(part.rows, None)
                    });
                }
            }
        }
    };
    let Some(held) = held else {
        return Ok(known);
    };
    let part = next(Some(held))?;
    Ok(Compared {
        part: part.rows,
        upto: part.upto,
        ..known
    })
}

/// What is compared of a shape: its rows now and at the device's
/// position, all of them or (`by_keys`) those that may differ.
pub(crate) struct Compared {
    pub(crate) columns: Vec<OutColumn>,
    pub(crate) rows: Vec<Row>,
    /// `None`: they cannot be read.
    pub(crate) past: Option<Vec<Row>>,
    pub(crate) ranges: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) by_keys: bool,
    /// The rows of the device's own writes now, where `rows` may be
    /// without them.
    pub(crate) own: Option<Vec<Row>>,
    /// The rows of the next part of a copy, and the key it ends with
    /// (`None`: the copy is whole).
    pub(crate) part: Vec<Row>,
    pub(crate) upto: Option<Vec<u8>>,
}

/// The shape read whole, now and at the device's `position`.
fn compared_whole(
    cx: &Context<'_>,
    s: &Shape,
    now: &mut dyn KvTxn,
    t: &Table,
    position: Option<Timestamp>,
) -> Result<Compared> {
    crate::metrics::SYNC_WHOLE.inc();
    let ran = read_shape(cx, s, now)?;
    key_positions(t, &ran.columns)?;
    let past = match position {
        None => None,
        Some(at) => past_rows(cx, s, t, &ran.columns, at)?,
    };
    Ok(Compared {
        columns: ran.columns,
        rows: ran.rows,
        past,
        ranges: ran.ranges,
        by_keys: false,
        own: None,
        part: Vec::new(),
        upto: None,
    })
}

/// Whether shape `s`'s table was `t` at `old`, with the same columns and
/// key.
fn same_table(old: &dyn KvTxn, s: &Shape, t: &Table) -> Result<bool> {
    let was = crate::catalog::get_table(old, &s.table)?;
    Ok(was
        .is_some_and(|o| o.id == t.id && o.columns == t.columns && o.primary_key == t.primary_key))
}

/// The shape's rows at commit `at` — `None` where they cannot be read
/// as the device holds them: the history no longer reaches it, or its
/// table is another or was altered since.
fn past_rows(
    cx: &Context<'_>,
    s: &Shape,
    t: &Table,
    columns: &[OutColumn],
    at: Timestamp,
) -> Result<Option<Vec<Row>>> {
    let opts = TxnOptions {
        at: Some(at),
        ..TxnOptions::read_only()
    };
    let mut old = match cx.kv.begin(opts) {
        Ok(txn) => txn,
        Err(nucleus_kv::Error::SnapshotTooOld) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !same_table(&*old, s, t)? {
        return Ok(None);
    }
    match read_shape(cx, s, &mut *old) {
        Ok(ran) if ran.columns == columns => Ok(Some(ran.rows)),
        Ok(_) => Ok(None),
        Err(e) if e.code == "72000" => Ok(None),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------ the exchange

/// A request read: the shapes and how long to wait.
struct Request {
    /// [`FORM`], as the device knows it.
    form: i64,
    shapes: Vec<Shape>,
    wait: Duration,
    /// The device's clock.
    clock: Option<i64>,
    device: Option<String>,
    acked: u64,
    writes: Vec<Write>,
}

fn request(b: &[u8]) -> Result<Request> {
    if !matches!(form::root(b)?, Node::Object(_)) {
        return Err(Error::invalid_parameter(
            "SYNC: the request is a json object",
        ));
    }
    let form = int(b, "form")?.unwrap_or(0);
    let mut shapes = Vec::new();
    for s in elements(member(b, "shapes")?)? {
        let name = text(s, "name")?
            .ok_or_else(|| Error::invalid_parameter("SYNC: a shape has a \"name\""))?;
        let query = text(s, "query")?
            .ok_or_else(|| Error::invalid_parameter("SYNC: a shape has a \"query\""))?;
        let position = match int(s, "position")? {
            None => None,
            Some(n) if n > 0 => Some(
                n.to_string()
                    .parse()
                    .map_err(|_| Error::invalid_parameter("SYNC: a shape's position"))?,
            ),
            Some(_) => {
                return Err(Error::invalid_parameter(
                    "SYNC: a shape's position is a commit, above 0",
                ));
            }
        };
        let upto = match form >= 1 {
            true => text(s, "upto")?,
            false => None,
        };
        if upto.is_some() && position.is_none() {
            return Err(Error::invalid_parameter(
                "SYNC: a shape's \"upto\" goes with its position",
            ));
        }
        let (stmt, table) = shape_query(&query)?;
        if shapes
            .iter()
            .any(|o: &Shape| o.table == table || o.name == name)
        {
            return Err(Error::feature(format!(
                "SYNC: one shape a table and a name (\"{name}\" on \"{table}\")"
            )));
        }
        shapes.push(Shape {
            name,
            query,
            stmt,
            table,
            position,
            upto,
        });
    }
    if shapes.len() > SHAPES {
        return Err(Error::program_limit(format!(
            "SYNC: a request names {SHAPES} shapes at most"
        )));
    }
    let wait = match int(b, "wait")? {
        None => Duration::ZERO,
        Some(ms) if ms >= 0 => Duration::from_millis(ms as u64).min(crate::live::MOST_WAIT),
        Some(_) => return Err(Error::invalid_parameter("SYNC: \"wait\" is not below 0")),
    };
    let clock = int(b, "clock")?;
    let device = text(b, "device")?;
    if device
        .as_ref()
        .is_some_and(|d| d.is_empty() || d.len() > DEVICE_ID)
    {
        return Err(Error::invalid_parameter(format!(
            "SYNC: a device's id is 1 to {DEVICE_ID} bytes"
        )));
    }
    let writes = writes(b)?;
    if !writes.is_empty() && device.is_none() {
        return Err(Error::invalid_parameter(
            "SYNC: a request with writes names its \"device\"",
        ));
    }
    let acked = int(b, "acked")?.unwrap_or(0).max(0) as u64;
    Ok(Request {
        form,
        shapes,
        wait,
        clock,
        device,
        acked,
        writes,
    })
}

/// The column of `SYNC`'s answer.
pub(crate) fn out_columns() -> Vec<OutColumn> {
    vec![OutColumn {
        name: "sync".into(),
        ty: crate::json::data_type(),
        not_null: true,
    }]
}

/// `SYNC <request>` on a server, as the session's user: the request's
/// shapes read at one snapshot and their changes since the device's
/// positions answered — after waiting up to `wait` for a commit to their
/// tables when there are none.
pub(crate) fn exchange(
    cx: &Context<'_>,
    rounds: &mut Rounds,
    request_value: &Value,
) -> Result<Output> {
    let b = document(request_value)?;
    let req = request(&b)?;
    if let Some(c) = req.clock {
        seen(cx.kv, c);
    }
    let outcomes = match &req.device {
        Some(d) if !req.writes.is_empty() || req.acked > 0 => {
            for w in &req.writes {
                if !req.shapes.iter().any(|s| s.table == w.table) {
                    return Err(Error::invalid_parameter(format!(
                        "SYNC: a write to \"{}\", which no shape of the request reads",
                        w.table
                    )));
                }
            }
            push(cx, d, req.acked, &req.writes)?
        }
        _ => Vec::new(),
    };
    // Writes answered: no wait.
    let wait = if req.writes.is_empty() {
        req.wait
    } else {
        Duration::ZERO
    };
    let deadline = Instant::now() + wait;
    // (Before the snapshot answered at: no commit falls between.)
    rounds.follow(cx, &req.shapes)?;
    let mut watch: Option<nucleus_kv::WriteWatch> = None;
    loop {
        let mut now = cx.kv.begin(TxnOptions::read_only())?;
        let at = now.read_ts();
        let mut answers = Vec::with_capacity(req.shapes.len());
        for s in &req.shapes {
            answers.push(answer_shape(
                cx,
                s,
                &mut *now,
                &req.writes,
                rounds,
                req.form,
            )?);
        }
        let results = results(&*now, &req.writes, &outcomes, &answers, req.form)?;
        drop(now);
        let quiet = (answers.iter()).all(|a| a.changes.is_empty() && !a.reset && a.from.is_none());
        let left = deadline.saturating_duration_since(Instant::now());
        if quiet && !left.is_zero() && !answers.is_empty() {
            let w = match &watch {
                Some(w) => w,
                None => {
                    let ranges = answers
                        .iter()
                        .flat_map(|a| a.ranges.iter().cloned())
                        .collect();
                    watch.insert(cx.kv.watch_writes(ranges).ok_or_else(|| {
                        Error::feature("this database cannot wait for its commits")
                    })?)
                }
            };
            crate::live::wait_for_commit(cx.requests, w, at, left)?;
            continue;
        }
        return answer(cx.kv, at, &answers, results, req.form);
    }
}

fn answer(
    kv: &dyn Kv,
    at: Timestamp,
    shapes: &[ShapeAnswer],
    results: Vec<Vec<u8>>,
    form: i64,
) -> Result<Output> {
    let mut out = Vec::with_capacity(shapes.len());
    for a in shapes {
        let columns: Vec<Vec<u8>> = a
            .defined
            .iter()
            .map(|(n, ty, not_null)| {
                j_object(vec![
                    ("name", j_str(n)),
                    ("type", j_str(ty)),
                    ("not_null", j_bool(*not_null)),
                ])
            })
            .collect::<Result<_>>()?;
        let key: Vec<Vec<u8>> = a.key.iter().map(|k| j_str(k)).collect();
        let changes: Vec<Vec<u8>> = a
            .changes
            .iter()
            .map(|c| {
                let row = match c.what {
                    2 => some_object(&a.columns, &c.row, &c.columns)?,
                    _ => row_object(&a.columns, &c.row)?,
                };
                j_array(&[j_int(c.what), row])
            })
            .collect::<Result<_>>()?;
        let mut pairs = vec![("name", j_str(&a.name))];
        pairs.extend(table_members(&a.table));
        if form < 1 || a.reset {
            pairs.extend([
                ("reset", j_bool(a.reset)),
                ("columns", j_array(&columns)?),
                ("key", j_array(&key)?),
            ]);
        }
        if form >= 1 {
            // What it is an answer to, and how far the copy is with it.
            pairs.push(("query", j_str(&a.query)));
            if let Some(at) = a.since {
                pairs.push(("since", j_position(at)));
            }
            if let Some(k) = &a.from {
                pairs.push(("from", j_str(k)));
            }
            if let Some(k) = &a.upto {
                pairs.push(("upto", j_str(&parts::told(k))));
            }
        }
        pairs.push(("changes", j_array(&changes)?));
        out.push(j_object(pairs)?);
    }
    let mut doc = vec![
        ("position", j_position(at)),
        ("clock", j_int(tick(kv))),
        ("shapes", j_array(&out)?),
        ("results", j_array(&results)?),
    ];
    if form >= 1 {
        doc.push(("form", j_int(FORM)));
    }
    let doc = j_object(doc)?;
    Ok(Output::Rows {
        columns: out_columns(),
        rows: vec![vec![crate::json::value(doc)]],
    })
}

// ------------------------------------------------------------ the rules

/// `sync_conflict`'s value for the last writer by clock winning.
pub const LAST_WRITER_WINS: &str = "last_writer_wins";
/// `sync_conflict`'s prefix naming a merge function.
pub const MERGE: &str = "merge:";
/// The reserved index a row's clock is kept under, by the row's key.
pub const CLOCK_INDEX: u32 = u32::MAX - 8;

/// `ALTER TABLE … SET (sync_conflict = v)`'s rule: `server_wins` (the
/// default: `None`), `last_writer_wins`, or `merge:f` with `f` a module's
/// function or a stored one of three `json` that answers one.
fn rule_named(txn: &dyn KvTxn, reg: &crate::ext::Registry, v: &str) -> Result<Option<String>> {
    let f = match v {
        "server_wins" => return Ok(None),
        LAST_WRITER_WINS => return Ok(Some(v.to_string())),
        _ => v.strip_prefix(MERGE).ok_or_else(|| {
            Error::invalid_parameter(format!(
                "sync_conflict is server_wins, last_writer_wins or merge:<function>, not \"{v}\""
            ))
        })?,
    };
    if reg.function(f).is_some() {
        return Ok(Some(v.to_string()));
    }
    let name = crate::schemas::of_text(f)?;
    let json = crate::json::data_type();
    let types = [json; 3];
    let signature = || crate::routines::signature(&name, types.iter().map(|t| Some(*t)));
    let Some(r) = crate::routines::exactly(txn, &name, &types)? else {
        return Err(Error::undefined_function(format!(
            "function {} does not exist",
            signature()
        )));
    };
    crate::routines::callable(&r)?;
    if r.set || r.returns != Some(json) {
        return Err(Error::invalid_object_definition(format!(
            "function {} cannot merge: one that does returns json",
            signature()
        )));
    }
    Ok(Some(rule_calling(&name)))
}

/// The rule that calls the stored function `name` (the engine's name).
pub(crate) fn rule_calling(name: &str) -> String {
    format!("{MERGE}{name}")
}

/// Whether table `t`'s rule calls the stored function `r`.
pub(crate) fn calls(t: &Table, r: &crate::routines::Routine) -> bool {
    let json = Some(crate::json::data_type());
    t.sync_conflict
        .as_deref()
        .and_then(|v| v.strip_prefix(MERGE))
        == Some(r.name.as_str())
        && r.given().map(|a| Some(a.ty)).eq([json; 3])
}

/// Table `t`'s rule as `SET (sync_conflict = …)` takes it.
pub(crate) fn rule_text(rule: &str) -> String {
    match rule.strip_prefix(MERGE) {
        Some(f) => format!("{MERGE}{}", crate::definitions::ident(f)),
        None => rule.to_string(),
    }
}

/// Sets table `name`'s rule to the one `rule` names ([`rule_named`]), in a
/// transaction of its own.
pub(crate) fn set_rule(
    kv: &std::sync::Arc<dyn Kv>,
    reg: &crate::ext::Registry,
    name: &str,
    rule: &str,
) -> Result<()> {
    for attempt in 1..=TRIES as u32 {
        let mut txn = kv.begin(TxnOptions::serializable())?;
        let mut t = crate::catalog::table(&*txn, name)?;
        t.sync_conflict = rule_named(&*txn, reg, rule)?;
        crate::catalog::update_table(&mut *txn, &t)?;
        match txn.commit() {
            Ok(_) => return Ok(()),
            Err(e) if e.is_retryable() => kv.back_off(attempt),
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::serialization(
        "ALTER TABLE … SET (sync_conflict) met other writers",
    ))
}

/// Whether `t`'s writes are followed: its rows' clocks kept, or its
/// writes sent from a device.
pub(crate) fn follows_writes(t: &Table) -> bool {
    t.synced || t.sync_conflict.as_deref() == Some(LAST_WRITER_WINS)
}

thread_local! {
    /// The device whose write is being applied, and its clock.
    static WRITER: std::cell::RefCell<Option<(i64, String)>> = const { std::cell::RefCell::new(None) };
}

/// A device's write being applied, until dropped.
struct Writer;

impl Writer {
    fn set(clock: i64, device: &str) -> Writer {
        WRITER.with(|w| *w.borrow_mut() = Some((clock, device.to_string())));
        Writer
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        WRITER.with(|w| *w.borrow_mut() = None);
    }
}

/// The clock of a write not a device's: the server's, now.
pub(crate) fn local_clock() -> i64 {
    advance(
        crate::datetime::clock()
            .map(|t| t.saturating_add(crate::datetime::UNIX_TO_PG_MICROS))
            .unwrap_or(0),
    )
}

fn clock_key(t: &Table, row_key: &[u8]) -> Vec<u8> {
    let mut k = t.index_prefix(CLOCK_INDEX);
    k.extend_from_slice(
        row_key
            .get(crate::catalog::INDEX_PREFIX_LEN..)
            .unwrap_or_default(),
    );
    k
}

/// A row's clock and the device that wrote it (`""`: the server); `(0,
/// "")` for a row written before its table's rule was set.
fn read_clock(txn: &dyn KvTxn, t: &Table, row_key: &[u8]) -> Result<(i64, String)> {
    match txn.get(&clock_key(t, row_key))? {
        None => Ok((0, String::new())),
        Some(b) => {
            let mut r = crate::encoding::Reader::new(&b);
            Ok((r.u64()? as i64, r.str()?))
        }
    }
}

fn put_clock(
    txn: &mut dyn KvTxn,
    t: &Table,
    row_key: &[u8],
    clock: i64,
    device: &str,
    deleted: bool,
) -> Result<()> {
    let mut w = crate::encoding::Writer::default();
    w.u64(clock as u64).str(device).u8(u8::from(deleted));
    txn.put(&clock_key(t, row_key), &w.0)?;
    Ok(())
}

/// A row of `t` written (`after`; `None`: deleted) — called for every
/// write of a table [`follows_writes`]: under `last_writer_wins` its
/// clock is set (the device's being applied, else the server's now; a
/// delete keeps it as a tombstone).
pub(crate) fn written(
    txn: &mut dyn KvTxn,
    t: &Table,
    key: &[u8],
    after: Option<&Row>,
    before: Option<&Row>,
) -> Result<()> {
    if t.sync_conflict.as_deref() == Some(LAST_WRITER_WINS) {
        let (clock, device) = WRITER
            .with(|w| w.borrow().clone())
            .unwrap_or_else(|| (local_clock(), String::new()));
        put_clock(txn, t, key, clock, &device, after.is_none())?;
    }
    if t.synced {
        device::capture(txn, t, key, after, before)?;
    }
    Ok(())
}

// ------------------------------------------------------------ the writes

/// A device's record on the server, per user: the last write applied
/// and the refusals the device has not acknowledged.
const DEVICES: [u8; 2] = [0x00, 0x20];

/// The most writes one request may carry.
pub const WRITES: usize = 10_000;

/// The longest device id.
const DEVICE_ID: usize = 200;

/// How often a request's writes are tried again after a serialization
/// failure before it is answered with it.
pub(crate) const TRIES: usize = 20;

fn device_key(user: &str, device: &str) -> Vec<u8> {
    let mut k = DEVICES.to_vec();
    k.extend_from_slice(user.as_bytes());
    k.push(0);
    k.extend_from_slice(device.as_bytes());
    k
}

/// A device's record: the last `seq` applied, and the refusals kept.
#[derive(Default)]
struct Device {
    applied: u64,
    refused: Vec<(u64, String, String)>,
}

impl Device {
    fn read(txn: &dyn KvTxn, key: &[u8]) -> Result<Device> {
        let Some(b) = txn.get(key)? else {
            return Ok(Device::default());
        };
        let mut r = crate::encoding::Reader::new(&b);
        let applied = r.u64()?;
        let n = r.u32()?;
        let mut refused = Vec::with_capacity(n as usize);
        for _ in 0..n {
            refused.push((r.u64()?, r.str()?, r.str()?));
        }
        Ok(Device { applied, refused })
    }

    fn write(&self, txn: &mut dyn KvTxn, key: &[u8]) -> Result<()> {
        let mut w = crate::encoding::Writer::default();
        w.u64(self.applied);
        w.u32(self.refused.len() as u32);
        for (seq, code, msg) in &self.refused {
            w.u64(*seq).str(code).str(msg);
        }
        txn.put(key, &w.0)?;
        Ok(())
    }
}

/// A device's write, as its request carries it.
pub(crate) struct Write {
    pub(crate) seq: u64,
    pub(crate) table: String,
    pub(crate) op: Op,
    /// The row's key, an object of its primary key's columns.
    pub(crate) key: Vec<u8>,
    /// The row written (insert, update).
    pub(crate) after: Option<Vec<u8>>,
    /// The row as the device saw it (update, delete).
    pub(crate) before: Option<Vec<u8>>,
    /// The device's clock when it wrote.
    pub(crate) clock: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Insert,
    Update,
    Delete,
}

fn writes(b: &[u8]) -> Result<Vec<Write>> {
    let mut out: Vec<Write> = Vec::new();
    for w in elements(member(b, "writes")?)? {
        let seq = int(w, "seq")?
            .filter(|s| *s > 0)
            .ok_or_else(|| Error::invalid_parameter("SYNC: a write's \"seq\" is above 0"))?
            as u64;
        if out.last().is_some_and(|l| l.seq >= seq) {
            return Err(Error::invalid_parameter(
                "SYNC: a request's writes are in the order of their \"seq\"",
            ));
        }
        let table = table_name(w)?
            .ok_or_else(|| Error::invalid_parameter("SYNC: a write names its \"table\""))?;
        let op = match text(w, "op")?.as_deref() {
            Some("insert") => Op::Insert,
            Some("update") => Op::Update,
            Some("delete") => Op::Delete,
            _ => {
                return Err(Error::invalid_parameter(
                    "SYNC: a write's \"op\" is insert, update or delete",
                ));
            }
        };
        let object = |k: &str| -> Result<Option<Vec<u8>>> {
            match member(w, k)? {
                None => Ok(None),
                Some(m) if matches!(form::root(m)?, Node::Object(_)) => Ok(Some(m.to_vec())),
                Some(_) => Err(Error::invalid_parameter(format!(
                    "SYNC: a write's \"{k}\" is an object"
                ))),
            }
        };
        let key = object("key")?
            .ok_or_else(|| Error::invalid_parameter("SYNC: a write has its row's \"key\""))?;
        let after = object("after")?;
        let before = object("before")?;
        // An update may give the columns it changed alone.
        let changed = object("changed")?.filter(|_| op == Op::Update);
        let after = match (after, changed, &before) {
            (None, Some(c), Some(b)) => Some(crate::json::ops::concat(b, &c)?),
            (after, ..) => after,
        };
        if (op != Op::Delete && after.is_none()) || (op != Op::Insert && before.is_none()) {
            return Err(Error::invalid_parameter(
                "SYNC: an insert has \"after\", an update both, a delete \"before\"",
            ));
        }
        out.push(Write {
            seq,
            table,
            op,
            key,
            after,
            before,
            clock: int(w, "clock")?.unwrap_or(0),
        });
    }
    if out.len() > WRITES {
        return Err(Error::program_limit(format!(
            "SYNC: a request carries {WRITES} writes at most"
        )));
    }
    Ok(out)
}

/// What became of a write.
pub(crate) struct Outcome {
    seq: u64,
    /// `None`: applied; else the refusal's SQLSTATE and message.
    refused: Option<(String, String)>,
}

/// The columns of an object's members among `t`'s, with their values
/// read by the column's type.
pub(crate) fn values(txn: &dyn KvTxn, t: &Table, object: &[u8]) -> Result<Vec<(String, Value)>> {
    let Node::Object(o) = form::root(object)? else {
        return Err(Error::invalid_parameter("SYNC: a row is an object"));
    };
    let mut out = Vec::with_capacity(o.len());
    for i in 0..o.len() {
        let name = o.key(i)?;
        let Some(c) = t.columns.iter().find(|c| c.name == name) else {
            return Err(Error::undefined_column(format!(
                "column \"{name}\" of relation \"{}\" does not exist",
                t.name
            )));
        };
        out.push((name.to_string(), value_of(txn, o.value_bytes(i)?, c.ty)?));
    }
    Ok(out)
}

/// [`values`] but the generated columns': the server makes them of the
/// others, and what a device holds of them is as old as its last answer.
fn given(txn: &dyn KvTxn, t: &Table, object: &[u8]) -> Result<Vec<(String, Value)>> {
    let mut v = values(txn, t, object)?;
    v.retain(|(n, _)| (t.columns.iter()).any(|c| c.name == *n && c.generated.is_none()));
    Ok(v)
}

/// Whether column `n` of `t` is `GENERATED ALWAYS AS IDENTITY`: inserted
/// as the device made it, never updated.
fn numbered(t: &Table, n: &str) -> bool {
    let of = |c: &crate::catalog::Column| c.identity.as_ref().is_some_and(|i| i.always);
    t.columns.iter().any(|c| c.name == n && of(c))
}

/// `INSERT`'s words for a table with a column [`numbered`].
fn overriding(t: &Table) -> &'static str {
    match t.columns.iter().any(|c| numbered(t, &c.name)) {
        true => " OVERRIDING SYSTEM VALUE",
        false => "",
    }
}

/// The statement applying a write under the rule that the server wins:
/// an insert as it is (an existing row refuses it), an update and a
/// delete only of the row as the device saw it.
fn statement_of(txn: &dyn KvTxn, t: &Table, w: &Write) -> Result<(String, Vec<Value>)> {
    use crate::definitions::ident;
    let mut params = Vec::new();
    let p = |v: Value, params: &mut Vec<Value>| {
        params.push(v);
        format!("${}", params.len())
    };
    let table = ident(&t.name);
    let key = values(txn, t, &w.key)?;
    if key.len() != t.primary_key.len()
        || !t
            .primary_key
            .iter()
            .all(|&c| key.iter().any(|(n, _)| n == &t.columns[c].name))
    {
        return Err(Error::invalid_parameter(format!(
            "SYNC: a write's key is \"{}\"'s primary key",
            t.name
        )));
    }
    let mut cond = Vec::new();
    for (n, v) in key {
        cond.push(format!("{} = {}", ident(&n), p(v, &mut params)));
    }
    if let Some(before) = &w.before {
        for (n, v) in given(txn, t, before)? {
            if t.primary_key.iter().any(|&c| t.columns[c].name == n) {
                continue;
            }
            cond.push(format!(
                "{} IS NOT DISTINCT FROM {}",
                ident(&n),
                p(v, &mut params)
            ));
        }
    }
    let sql = match w.op {
        Op::Insert => {
            let after = given(txn, t, w.after.as_deref().unwrap_or_default())?;
            let names: Vec<String> = after.iter().map(|(n, _)| ident(n)).collect();
            params.clear();
            let vals: Vec<String> = after.into_iter().map(|(_, v)| p(v, &mut params)).collect();
            format!(
                "INSERT INTO {table} ({}){} VALUES ({})",
                names.join(", "),
                overriding(t),
                vals.join(", ")
            )
        }
        Op::Update => {
            let mut set = Vec::new();
            for (n, v) in given(txn, t, w.after.as_deref().unwrap_or_default())? {
                if numbered(t, &n) {
                    continue;
                }
                set.push(format!("{} = {}", ident(&n), p(v, &mut params)));
            }
            format!(
                "UPDATE {table} SET {} WHERE {}",
                set.join(", "),
                cond.join(" AND ")
            )
        }
        Op::Delete => format!("DELETE FROM {table} WHERE {}", cond.join(" AND ")),
    };
    Ok((sql, params))
}

/// The number of rows a statement's tag says it wrote.
fn count_of(out: &Output) -> u64 {
    match out {
        Output::Command(tag) => tag
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0),
        Output::Rows { rows, .. } => rows.len() as u64,
    }
}

/// Applies write `w` of `device` in `txn` (under a savepoint the caller
/// holds), under its table's rule.
fn apply_write(cx: &Context<'_>, txn: &mut dyn KvTxn, w: &Write, device: &str) -> Result<()> {
    let Some(t) = crate::catalog::get_table(&*txn, &w.table)? else {
        return Err(Error::undefined_table(format!(
            "relation \"{}\" does not exist",
            w.table
        )));
    };
    match t.sync_conflict.as_deref() {
        None => server_wins(cx, txn, &t, w),
        Some(LAST_WRITER_WINS) => last_writer_wins(cx, txn, &t, w, device),
        Some(rule) => match rule.strip_prefix(MERGE) {
            Some(f) => merge(cx, txn, &t, w, f),
            None => Err(Error::internal(format!("an unknown sync rule \"{rule}\""))),
        },
    }
}

/// Runs `sql` with `params` in `txn`: its output and rows.
fn execute(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    sql: &str,
    params: &[Value],
) -> Result<(Output, crate::session::Collect)> {
    let stmt = parsed(sql)?;
    let mut sink = crate::session::Collect::default();
    let out = crate::session::execute(txn, cx.reg, &stmt, params, &mut sink)?;
    Ok((out, sink))
}

thread_local! {
    /// The statements sync writes with, parsed once: a round's writes
    /// to one table are the same few texts with other parameters.
    static PARSED: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<crate::ast::Statement>>> =
        Default::default();
}

/// `sql`'s one statement, from the thread's cache of up to 256.
fn parsed(sql: &str) -> Result<std::rc::Rc<crate::ast::Statement>> {
    if let Some(s) = PARSED.with(|c| c.borrow().get(sql).cloned()) {
        return Ok(s);
    }
    let stmt = std::rc::Rc::new(crate::parser::parse(sql)?.remove(0));
    PARSED.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 256 {
            c.clear();
        }
        c.insert(sql.to_string(), stmt.clone());
    });
    Ok(stmt)
}

/// The server wins: an insert as it is, an update or a delete only of
/// the row as the device saw it.
fn server_wins(cx: &Context<'_>, txn: &mut dyn KvTxn, t: &Table, w: &Write) -> Result<()> {
    let (sql, params) = statement_of(&*txn, t, w)?;
    let (out, _) = execute(cx, txn, &sql, &params)?;
    match (w.op, count_of(&out)) {
        (_, 1) => Ok(()),
        // Deleted already: as the device wanted.
        (Op::Delete, 0) if !row_exists(cx, txn, t, w)? => Ok(()),
        _ => Err(Error::sync_conflict(format!(
            "the row of \"{}\" is not as the device saw it",
            t.name
        ))),
    }
}

/// `w`'s key, by the primary key's columns in order.
fn key_values(txn: &dyn KvTxn, t: &Table, w: &Write) -> Result<Vec<Value>> {
    let named = values(txn, t, &w.key)?;
    t.primary_key
        .iter()
        .map(|&c| {
            named
                .iter()
                .find(|(n, _)| n == &t.columns[c].name)
                .map(|(_, v)| v.clone())
                .ok_or_else(|| {
                    Error::invalid_parameter(format!(
                        "SYNC: a write's key is \"{}\"'s primary key",
                        t.name
                    ))
                })
        })
        .collect()
}

/// `INSERT … ON CONFLICT (key) DO UPDATE` of `object`'s columns.
pub(crate) fn upsert(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    t: &Table,
    object: &[u8],
) -> Result<()> {
    use crate::definitions::ident;
    let named = given(&*txn, t, object)?;
    let is_key = |n: &str| t.primary_key.iter().any(|&c| t.columns[c].name == n);
    if !t
        .primary_key
        .iter()
        .all(|&c| named.iter().any(|(n, _)| n == &t.columns[c].name))
    {
        return Err(Error::invalid_parameter(format!(
            "SYNC: a row written holds \"{}\"'s primary key",
            t.name
        )));
    }
    let names: Vec<String> = named.iter().map(|(n, _)| ident(n)).collect();
    let marks: Vec<String> = (1..=named.len()).map(|i| format!("${i}")).collect();
    let keys: Vec<String> = t
        .primary_key
        .iter()
        .map(|&c| ident(&t.columns[c].name))
        .collect();
    let set: Vec<String> = named
        .iter()
        .filter(|(n, _)| !is_key(n) && !numbered(t, n))
        .map(|(n, _)| format!("{0} = excluded.{0}", ident(n)))
        .collect();
    let then = if set.is_empty() {
        "DO NOTHING".to_string()
    } else {
        format!("DO UPDATE SET {}", set.join(", "))
    };
    let sql = format!(
        "INSERT INTO {} ({}){} VALUES ({}) ON CONFLICT ({}) {then}",
        ident(&t.name),
        names.join(", "),
        overriding(t),
        marks.join(", "),
        keys.join(", ")
    );
    let params: Vec<Value> = named.into_iter().map(|(_, v)| v).collect();
    execute(cx, txn, &sql, &params)?;
    Ok(())
}

/// `DELETE` of the row under `key` (none there: nothing).
pub(crate) fn delete(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    t: &Table,
    key: &[Value],
) -> Result<()> {
    use crate::definitions::ident;
    let cond: Vec<String> = t
        .primary_key
        .iter()
        .enumerate()
        .map(|(i, &c)| format!("{} = ${}", ident(&t.columns[c].name), i + 1))
        .collect();
    let sql = format!(
        "DELETE FROM {} WHERE {}",
        ident(&t.name),
        cond.join(" AND ")
    );
    execute(cx, txn, &sql, key)?;
    Ok(())
}

/// The last writer wins: the write is applied (an upsert, or a delete)
/// when its `(clock, device)` is past the row's; the row keeps it.
fn last_writer_wins(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    t: &Table,
    w: &Write,
    device: &str,
) -> Result<()> {
    let key = key_values(&*txn, t, w)?;
    let row_key = crate::catalog::row_key(t, &key);
    let (clock, by) = read_clock(&*txn, t, &row_key)?;
    if w.clock > wall_micros(cx.kv).saturating_add(MOST_AHEAD) {
        return Err(Error::invalid_parameter(
            "the device's clock is more than 5 minutes ahead of the server's: \
             its write cannot be ordered by it",
        ));
    }
    if (w.clock, device) <= (clock, by.as_str()) {
        return Err(Error::sync_conflict(format!(
            "a later write of the row of \"{}\" holds",
            t.name
        )));
    }
    let _writer = Writer::set(w.clock, device);
    match &w.after {
        Some(after) if w.op != Op::Delete => upsert(cx, txn, t, after),
        _ => {
            delete(cx, txn, t, &key)?;
            // A row already gone keeps the delete's clock too.
            put_clock(txn, t, &row_key, w.clock, device, true)
        }
    }
}

/// The row under `w`'s key as a `json` object of all its columns, as the
/// session's user reads it (`None`: none).
fn current_row(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    t: &Table,
    w: &Write,
) -> Result<Option<Vec<u8>>> {
    use crate::definitions::ident;
    let key = key_values(&*txn, t, w)?;
    let cond: Vec<String> = t
        .primary_key
        .iter()
        .enumerate()
        .map(|(i, &c)| format!("{} = ${}", ident(&t.columns[c].name), i + 1))
        .collect();
    let sql = format!(
        "SELECT * FROM {} WHERE {}",
        ident(&t.name),
        cond.join(" AND ")
    );
    let (_, got) = execute(cx, txn, &sql, &key)?;
    match (got.rows.first(), &got.columns) {
        (Some(r), Some(cols)) => Ok(Some(row_object(cols, r)?)),
        _ => Ok(None),
    }
}

/// Whether `server` (a row's object) holds `before`'s values.
fn as_seen(txn: &dyn KvTxn, t: &Table, before: &[u8], server: &[u8]) -> Result<bool> {
    let now = values(txn, t, server)?;
    for (n, v) in given(txn, t, before)? {
        match now.iter().find(|(m, _)| m == &n) {
            Some((_, u)) if u == &v => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// A merge function's: a write that conflicts — its row not as the device
/// saw it — goes to `f(before, server, device)`, whose answer is the row
/// to write (an object), `NULL` to delete it, or an error to refuse.
fn merge(cx: &Context<'_>, txn: &mut dyn KvTxn, t: &Table, w: &Write, f: &str) -> Result<()> {
    let server = current_row(cx, txn, t, w)?;
    let agrees = match (&w.before, &server) {
        (None, None) => true,
        (Some(b), Some(s)) => as_seen(&*txn, t, b, s)?,
        _ => false,
    };
    if agrees {
        return server_wins(cx, txn, t, w);
    }
    // An absent row as json's `null` (not SQL's `NULL`, which a strict
    // function would answer without being called).
    let json = |b: &Option<Vec<u8>>| crate::json::value(b.clone().unwrap_or_else(j_null));
    let device = if w.op == Op::Delete {
        None
    } else {
        w.after.clone()
    };
    let sql = format!(
        "SELECT {}($1::json, $2::json, $3::json)",
        crate::definitions::ident(f)
    );
    let (_, got) = execute(
        cx,
        txn,
        &sql,
        &[json(&w.before), json(&server), json(&device)],
    )?;
    let answer = got
        .rows
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next());
    let key = key_values(&*txn, t, w)?;
    match answer {
        Some(Value::Ext(ty, b))
            if ty.name() == "json" && matches!(form::root(&b)?, Node::Object(_)) =>
        {
            upsert(cx, txn, t, &b)
        }
        Some(Value::Null) | None => delete(cx, txn, t, &key),
        Some(Value::Ext(ty, b)) if ty.name() == "json" && matches!(form::root(&b)?, Node::Null) => {
            delete(cx, txn, t, &key)
        }
        Some(_) => Err(Error::type_mismatch(format!(
            "the merge function {} answers a json object or NULL",
            crate::schemas::shown(f)
        ))),
    }
}

/// Whether `w`'s row is there (whatever the device may read of it).
fn row_exists(cx: &Context<'_>, txn: &mut dyn KvTxn, t: &Table, w: &Write) -> Result<bool> {
    use crate::definitions::ident;
    let mut params = Vec::new();
    let mut cond = Vec::new();
    for (n, v) in values(&*txn, t, &w.key)? {
        params.push(v);
        cond.push(format!("{} = ${}", ident(&n), params.len()));
    }
    let sql = format!(
        "SELECT 1 FROM {} WHERE {}",
        ident(&t.name),
        cond.join(" AND ")
    );
    let stmt = crate::parser::parse(&sql)?.remove(0);
    let mut sink = crate::session::Collect::default();
    crate::session::execute(txn, cx.reg, &stmt, &params, &mut sink)?;
    Ok(!sink.rows.is_empty())
}

/// Whether `code` says something of the write that met it — a constraint,
/// a right, a type, its merge function's refusal — and not of the moment:
/// the request cancelled or its client gone (57), another transaction (40,
/// but a constraint's own; a lock, a snapshot too old), what the server or
/// another one lacks (53, 58, 08, a damaged page), a database that takes no
/// writes now.  Those the same write may pass when it is sent again.
fn of_the_write(code: &str) -> bool {
    match code {
        "40002" => true,
        "55P03" | "55006" | "72000" | "25006" | "XX001" | "XX002" => false,
        _ => !matches!(&code[..2], "08" | "40" | "53" | "57" | "58"),
    }
}

/// The writes of a request applied, exactly once for the device: each
/// past the last applied in a savepoint of one transaction, refused ones
/// taken back and kept; the record's acknowledged refusals dropped.  A
/// serialization failure runs them all again; an error that is not a
/// write's own ([`of_the_write`]) ends the request with nothing recorded.
fn push(cx: &Context<'_>, device: &str, acked: u64, ws: &[Write]) -> Result<Vec<Outcome>> {
    let user = crate::access::current_who()
        .map(|w| w.user.clone())
        .unwrap_or_default();
    crate::access::refuse_read_only()?;
    let key = device_key(&user, device);
    let mut tries = 0;
    loop {
        tries += 1;
        let mut txn = cx.kv.begin(TxnOptions::serializable())?;
        let r = (|| -> Result<Vec<Outcome>> {
            let mut d = Device::read(&*txn, &key)?;
            let mut out = Vec::with_capacity(ws.len());
            for w in ws {
                if w.seq <= d.applied {
                    let refused = d
                        .refused
                        .iter()
                        .find(|r| r.0 == w.seq)
                        .map(|r| (r.1.clone(), r.2.clone()));
                    out.push(Outcome {
                        seq: w.seq,
                        refused,
                    });
                    continue;
                }
                seen(cx.kv, w.clock);
                txn.savepoint()?;
                let budget = (cx.budget)()?;
                let r =
                    crate::budget::with_budget(budget, || apply_write(cx, &mut *txn, w, device));
                match r {
                    Ok(()) => {
                        txn.release_savepoint();
                        out.push(Outcome {
                            seq: w.seq,
                            refused: None,
                        });
                    }
                    // The whole request's to run again: here, or as the
                    // device sends it again.
                    Err(e) if !of_the_write(e.code) => return Err(e),
                    Err(e) => {
                        txn.rollback_to_savepoint()?;
                        txn.release_savepoint();
                        d.refused
                            .push((w.seq, e.code.to_string(), e.message.clone()));
                        out.push(Outcome {
                            seq: w.seq,
                            refused: Some((e.code.to_string(), e.message)),
                        });
                    }
                }
                d.applied = w.seq;
            }
            d.refused.retain(|r| r.0 > acked);
            d.write(&mut *txn, &key)?;
            Ok(out)
        })();
        match r {
            Ok(out) => match txn.commit() {
                Ok(_) => return Ok(out),
                Err(e) => {
                    let e: Error = e.into();
                    if e.code != "40001" || tries >= TRIES {
                        return Err(e);
                    }
                }
            },
            Err(e) => {
                txn.rollback();
                if e.code != "40001" || tries >= TRIES {
                    return Err(e);
                }
            }
        }
        // Devices writing the same rows at once: spread out, or they
        // collide again each time (the retries all spent at once).
        cx.kv.back_off(tries as u32);
    }
}

/// Each write's outcome, with its row as its shape reads it now (`null`:
/// the device no longer holds it).
fn results(
    txn: &dyn KvTxn,
    ws: &[Write],
    outcomes: &[Outcome],
    shapes: &[ShapeAnswer],
    form: i64,
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::with_capacity(ws.len());
    for (w, o) in ws.iter().zip(outcomes) {
        debug_assert_eq!(w.seq, o.seq);
        let Some(s) = shapes.iter().find(|s| s.table == w.table) else {
            continue;
        };
        let t = &s.defined_table;
        let named = values(txn, t, &w.key)?;
        let key: Row = t
            .primary_key
            .iter()
            .map(|&c| {
                named
                    .iter()
                    .find(|(n, _)| n == &t.columns[c].name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or(Value::Null)
            })
            .collect();
        let row = match s.current.get(&key) {
            Some(r) => row_object(&s.columns, r)?,
            None => j_null(),
        };
        let mut pairs = vec![
            ("seq", j_int(i64::try_from(w.seq).unwrap_or(i64::MAX))),
            ("key", w.key.clone()),
        ];
        if form >= 1 && w.after.as_ref() == Some(&row) {
            // As the device wrote it.
            pairs.push(("same", j_bool(true)));
        } else {
            pairs.push(("row", row));
        }
        if let Some(upto) = &s.upto
            && crate::catalog::row_key(t, &key) > *upto
        {
            // Past what the device's copy holds: a later part has it.
            pairs.push(("ahead", j_bool(true)));
        }
        pairs.extend(table_members(&w.table));
        match &o.refused {
            None => pairs.push(("outcome", j_str("applied"))),
            Some((code, message)) => {
                pairs.push(("outcome", j_str("refused")));
                pairs.push(("code", j_str(code)));
                pairs.push(("message", j_str(message)));
            }
        }
        out.push(j_object(pairs)?);
    }
    Ok(out)
}

/// A `SYNC` statement's argument's value.
pub(crate) fn arg(a: &crate::ast::SyncArg, params: &[Value]) -> Result<Value> {
    match a {
        crate::ast::SyncArg::Text(s) => Ok(Value::Text(s.clone())),
        crate::ast::SyncArg::Param(n) => params
            .get(n.wrapping_sub(1))
            .cloned()
            .ok_or_else(|| Error::invalid_parameter(format!("SYNC: no parameter ${n}"))),
    }
}

/// Runs a `SYNC` statement (outside a transaction, as the session's user).
pub(crate) fn run(
    cx: &Context<'_>,
    rounds: &mut Rounds,
    s: &crate::ast::Sync,
    params: &[Value],
) -> Result<Output> {
    use crate::ast::Sync;
    match s {
        Sync::Exchange(a) => exchange(cx, rounds, &arg(a, params)?),
        Sync::Shape { name, query } => device::shape(cx, name, query),
        Sync::DropShape(name) => device::drop_shape(cx, name),
        Sync::Request(wait) => {
            let ms = match wait {
                None => 0,
                Some(crate::ast::Wait::Ms(ms)) => *ms,
                Some(crate::ast::Wait::Param(n)) => match params.get(n.wrapping_sub(1)) {
                    Some(Value::Int(ms)) if *ms >= 0 => *ms as u64,
                    _ => {
                        return Err(Error::invalid_parameter(format!(
                            "WAIT ${n}: milliseconds, a whole number not below 0"
                        )));
                    }
                },
            };
            device::request(cx, ms, &mut rounds.takes_changed)
        }
        Sync::Apply(a) => device::apply(cx, &arg(a, params)?, &mut rounds.takes_changed),
    }
}
