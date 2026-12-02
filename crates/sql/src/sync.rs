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
//! no longer reaches it.  Prior art: ElectricSQL's shapes (one table, a
//! `WHERE`, an offset to resume from, a refetch when it is gone).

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
use crate::types::{Row, Value};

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
    let wall = wall_micros(kv);
    let mut last = CLOCK.load(Ordering::Relaxed);
    loop {
        let next = wall.max(last.saturating_add(1));
        match CLOCK.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(l) => last = l,
        }
    }
}

/// The clock raised to a clock seen (a device's).
pub(crate) fn seen(clock: i64) {
    CLOCK.fetch_max(clock, Ordering::Relaxed);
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
        ] if columns.is_empty() && schema.as_deref().is_none_or(|s| s == "public") => name.clone(),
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
    table: String,
    reset: bool,
    columns: Vec<OutColumn>,
    /// The table's definitions of `columns`, and its primary key.
    defined: Vec<(String, String, bool)>,
    key: Vec<String>,
    /// `(+1, row)` a row there now, `(-1, row)` one gone.
    changes: Vec<(i64, Row)>,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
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

/// Shape `s` now (`now`, the snapshot answered at) and its changes since
/// the device's position.
fn answer_shape(cx: &Context<'_>, s: &Shape, now: &mut dyn KvTxn) -> Result<ShapeAnswer> {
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
    let ran = read_shape(cx, s, now)?;
    let keys = key_positions(&t, &ran.columns)?;
    let key_of = |r: &Row| -> Row { keys.iter().map(|&i| r[i].clone()).collect() };
    let defined = ran
        .columns
        .iter()
        .map(|o| {
            let c = t.columns.iter().find(|c| c.name == o.name);
            (
                o.name.clone(),
                c.map(crate::ncatalog::type_text)
                    .unwrap_or_else(|| o.ty.to_string()),
                c.is_some_and(|c| !c.nullable),
            )
        })
        .collect();
    let key: Vec<String> = keys.iter().map(|&i| ran.columns[i].name.clone()).collect();
    let past = match s.position {
        None => None,
        Some(at) if at > now.read_ts() => {
            return Err(Error::invalid_parameter(format!(
                "SYNC: shape \"{}\"'s position is past the server's newest commit",
                s.name
            )));
        }
        Some(at) => past_rows(cx, s, &t, &ran.columns, at)?,
    };
    let mut changes = Vec::new();
    let reset = past.is_none();
    match past {
        None => changes.extend(ran.rows.iter().map(|r| (1, r.clone()))),
        Some(old) => {
            let mut before: HashMap<Row, Row> = HashMap::with_capacity(old.len());
            for r in old {
                before.insert(key_of(&r), r);
            }
            let mut came = Vec::new();
            for r in &ran.rows {
                match before.remove(&key_of(r)) {
                    Some(o) if &o == r => {}
                    _ => came.push((1, r.clone())),
                }
            }
            let mut gone: Vec<(i64, Row)> = before.into_values().map(|r| (-1, r)).collect();
            gone.sort_by(|a, b| {
                let (x, y) = (key_of(&a.1), key_of(&b.1));
                x.iter()
                    .zip(&y)
                    .map(|(u, v)| u.sort_cmp(v))
                    .find(|o| o.is_ne())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            changes.extend(gone);
            changes.extend(came);
        }
    }
    Ok(ShapeAnswer {
        name: s.name.clone(),
        table: t.name.clone(),
        reset,
        columns: ran.columns,
        defined,
        key,
        changes,
        ranges: ran.ranges,
    })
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
    match crate::catalog::get_table(&*old, &s.table)? {
        Some(o) if o.id == t.id && o.columns == t.columns && o.primary_key == t.primary_key => {}
        _ => return Ok(None),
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
    shapes: Vec<Shape>,
    wait: Duration,
}

fn request(b: &[u8]) -> Result<Request> {
    if !matches!(form::root(b)?, Node::Object(_)) {
        return Err(Error::invalid_parameter(
            "SYNC: the request is a json object",
        ));
    }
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
    if let Some(c) = int(b, "clock")? {
        seen(c);
    }
    Ok(Request { shapes, wait })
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
pub(crate) fn exchange(cx: &Context<'_>, request_value: &Value) -> Result<Output> {
    let b = document(request_value)?;
    let req = request(&b)?;
    let deadline = Instant::now() + req.wait;
    let mut watch: Option<nucleus_kv::WriteWatch> = None;
    loop {
        let mut now = cx.kv.begin(TxnOptions::read_only())?;
        let at = now.read_ts();
        let mut answers = Vec::with_capacity(req.shapes.len());
        for s in &req.shapes {
            answers.push(answer_shape(cx, s, &mut *now)?);
        }
        drop(now);
        let quiet = answers.iter().all(|a| a.changes.is_empty() && !a.reset);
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
            crate::budget::refuse_if_stopping()?;
            if w.last() <= at {
                w.wait(at, left.min(crate::live::SLICE));
            }
            continue;
        }
        return answer(cx.kv, at, &answers);
    }
}

fn answer(kv: &dyn Kv, at: Timestamp, shapes: &[ShapeAnswer]) -> Result<Output> {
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
            .map(|(d, r)| j_array(&[j_int(*d), row_object(&a.columns, r)?]))
            .collect::<Result<_>>()?;
        out.push(j_object(vec![
            ("name", j_str(&a.name)),
            ("table", j_str(&a.table)),
            ("reset", j_bool(a.reset)),
            ("columns", j_array(&columns)?),
            ("key", j_array(&key)?),
            ("changes", j_array(&changes)?),
        ])?);
    }
    let position = i64::try_from(u64::from(at)).unwrap_or(i64::MAX);
    let doc = j_object(vec![
        ("position", j_int(position)),
        ("clock", j_int(tick(kv))),
        ("shapes", j_array(&out)?),
    ])?;
    Ok(Output::Rows {
        columns: out_columns(),
        rows: vec![vec![crate::json::value(doc)]],
    })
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
pub(crate) fn run(cx: &Context<'_>, s: &crate::ast::Sync, params: &[Value]) -> Result<Output> {
    use crate::ast::Sync;
    match s {
        Sync::Exchange(a) => exchange(cx, &arg(a, params)?),
        _ => Err(Error::feature("this form of SYNC is not built yet")),
    }
}
