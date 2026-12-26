// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The device's half of sync (PLAN.md §M16.7 Y4, D24).
//!
//! A device keeps its shapes (`SYNC SHAPE`), each a query of a server's
//! table whose rows it holds in a table of the same name here, and an
//! outbox: every write of such a table, in commit order, numbered by
//! the commit (a stream's append, §M16.5) with the device's clock.
//! `SYNC REQUEST` gives the request its driver sends the server;
//! `SYNC APPLY` takes the answer in one transaction: outcomes taken out
//! of the outbox (refusals kept in `nc_sync_refused` for the
//! application), then the shapes' changes and each write's row — every
//! row but those a write still in the outbox changed, which its own
//! answer brings later.  The answer's writes are not captured again.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Bound;

use nucleus_kv::{KvTxn, TxnOptions};

use super::{
    TRIES, delete, document, elements, int, j_array, j_int, j_null, j_object, j_str, local_clock,
    member, seen, shape_query, table_members, table_name, text, tick, upsert, values,
};
use crate::catalog::Table;
use crate::definitions::ident;
use crate::encoding::{Reader, RowWriter, Writer};
use crate::error::{Error, Result};
use crate::live::Context;
use crate::session::Output;
use crate::types::{Row, Value};

/// The shapes, by name.
const SHAPES: [u8; 2] = [0x00, 0x21];
/// The device's id, its last acknowledged write, the server's clock seen.
const STATE: [u8; 2] = [0x00, 0x22];
/// The outbox's entries, numbered by their commits.
const OUTBOX: [u8; 2] = [0x00, 0x23];
/// The outbox's head (its last number).
const OUTBOX_HEAD: [u8; 2] = [0x00, 0x24];
/// The table of the writes the server refused, for the application.
pub const REFUSED: &str = "nc_sync_refused";
/// The most writes one request carries.
pub const BATCH: usize = 1000;

thread_local! {
    /// An answer being applied: its writes are not the device's own.
    static APPLYING: Cell<bool> = const { Cell::new(false) };
}

struct Applying;

impl Applying {
    fn start() -> Applying {
        APPLYING.with(|a| a.set(true));
        Applying
    }
}

impl Drop for Applying {
    fn drop(&mut self) {
        APPLYING.with(|a| a.set(false));
    }
}

// ------------------------------------------------------------ state

/// A shape as the device keeps it.
#[derive(Clone)]
struct Kept {
    name: String,
    query: String,
    table: String,
    /// The commit its rows are at (0: none yet).
    position: u64,
}

fn shape_key(name: &str) -> Vec<u8> {
    let mut k = SHAPES.to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

fn prefix_scan(txn: &dyn KvTxn, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = nucleus_kv::prefix_end(prefix);
    let end = match &end {
        Some(e) => Bound::Excluded(e.as_slice()),
        None => Bound::Unbounded,
    };
    txn.scan(Bound::Included(prefix), end)?
        .map(|r| r.map_err(Error::from))
        .collect()
}

fn shapes(txn: &dyn KvTxn) -> Result<Vec<Kept>> {
    prefix_scan(txn, &SHAPES)?
        .into_iter()
        .map(|(k, v)| {
            let mut r = Reader::new(&v);
            Ok(Kept {
                name: String::from_utf8_lossy(&k[SHAPES.len()..]).into_owned(),
                query: r.str()?,
                table: r.str()?,
                position: r.u64()?,
            })
        })
        .collect()
}

fn put_shape(txn: &mut dyn KvTxn, s: &Kept) -> Result<()> {
    let mut w = Writer::default();
    w.str(&s.query).str(&s.table).u64(s.position);
    txn.put(&shape_key(&s.name), &w.0)?;
    Ok(())
}

/// The device's state.
struct State {
    device: String,
    /// The last write whose outcome the device took.
    acked: u64,
    /// The server's clock, the last seen.
    seen: i64,
}

fn state(txn: &dyn KvTxn) -> Result<Option<State>> {
    let Some(b) = txn.get(&STATE)? else {
        return Ok(None);
    };
    let mut r = Reader::new(&b);
    Ok(Some(State {
        device: r.str()?,
        acked: r.u64()?,
        seen: r.u64()? as i64,
    }))
}

fn put_state(txn: &mut dyn KvTxn, s: &State) -> Result<()> {
    let mut w = Writer::default();
    w.str(&s.device).u64(s.acked).u64(s.seen as u64);
    txn.put(&STATE, &w.0)?;
    Ok(())
}

/// A new device's id: 16 random bytes in hex.
fn new_device() -> Result<String> {
    let mut b = [0u8; 16];
    crate::datetime::random_bytes(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

// ------------------------------------------------------------ the outbox

fn entries_prefix() -> Vec<u8> {
    let mut p = OUTBOX.to_vec();
    p.push(crate::stream::BIGINT_TAG);
    p
}

/// A write of a shape's table on this device, to send.
struct Entry {
    key_of_entry: Vec<u8>,
    seq: u64,
    table: String,
    op: String,
    key: Vec<u8>,
    after: Option<Vec<u8>>,
    before: Option<Vec<u8>>,
    clock: i64,
}

/// The outbox's entries in order, up to `most`.  The scan starts past
/// the last one the server answered: the entries before it are deleted,
/// and a scan from the prefix would step over every one of them.
fn entries(txn: &dyn KvTxn, most: usize) -> Result<Vec<Entry>> {
    let prefix = entries_prefix();
    let acked = state(txn)?.map_or(0, |s| s.acked);
    let start = nucleus_kv::stream_key(&prefix, acked.saturating_add(1));
    let end = nucleus_kv::prefix_end(&prefix);
    let end = match &end {
        Some(e) => Bound::Excluded(e.as_slice()),
        None => Bound::Unbounded,
    };
    let mut out = Vec::new();
    for kv in txn.scan(Bound::Included(start.as_slice()), end)? {
        let (k, v) = kv.map_err(Error::from)?;
        if out.len() == most {
            break;
        }
        let row = crate::encoding::decode_row(&v, 8)?;
        let bytes = |v: &Value| match v {
            Value::Bytea(b) => Some(b.to_vec()),
            _ => None,
        };
        let (Value::Int(seq), Value::Text(table), Value::Text(op), Value::Int(clock)) =
            (&row[0], &row[2], &row[3], &row[7])
        else {
            return Err(Error::internal("a malformed sync outbox entry"));
        };
        out.push(Entry {
            key_of_entry: k,
            seq: *seq as u64,
            table: table.clone(),
            op: op.clone(),
            key: bytes(&row[4]).unwrap_or_default(),
            after: bytes(&row[5]),
            before: bytes(&row[6]),
            clock: *clock,
        });
    }
    Ok(out)
}

/// A write of a shape's table `t` on this device (`after`: the row now;
/// `None`: deleted) into the outbox — unless it is an answer's.
pub(crate) fn capture(
    txn: &mut dyn KvTxn,
    t: &Table,
    k: &[u8],
    after: Option<&Row>,
    before: Option<&Row>,
) -> Result<()> {
    if APPLYING.with(|a| a.get()) {
        return Ok(());
    }
    let op = match (after, before) {
        (Some(_), None) => "insert",
        (Some(_), Some(_)) => "update",
        (None, _) => "delete",
    };
    let Some(either) = after.or(before) else {
        return Ok(());
    };
    let json = |v: Value| -> Result<Value> { Ok(Value::Bytea(crate::json::bytes(&v)?.into())) };
    let key = json(crate::changefeed::key(t, k, either)?)?;
    let object = |r: Option<&Row>| -> Result<Value> {
        match r {
            Some(r) => json(crate::changefeed::object(t, r)?),
            None => Ok(Value::Null),
        }
    };
    let mut w = RowWriter::new(8);
    // seq and time: the commit's (stream::fill).
    w.raw(&[2, 0, 0, 0, 0, 0, 0, 0, 0]);
    w.raw(&[8, 0, 0, 0, 0, 0, 0, 0, 0]);
    w.value(&Value::Text(t.name.clone()));
    w.value(&Value::Text(op.into()));
    w.value(&key);
    w.value(&object(after)?);
    w.value(&object(before)?);
    w.value(&Value::Int(local_clock()));
    txn.append(
        &OUTBOX_HEAD,
        &entries_prefix(),
        &w.finish(),
        crate::stream::fill,
    )?;
    Ok(())
}

// ------------------------------------------------------------ statements

/// Runs `f` in a serializable transaction of its own, again on a
/// serialization failure.
fn in_txn<T>(cx: &Context<'_>, mut f: impl FnMut(&mut dyn KvTxn) -> Result<T>) -> Result<T> {
    crate::access::refuse_read_only()?;
    let mut tries = 0;
    loop {
        tries += 1;
        let mut txn = cx.kv.begin(TxnOptions::serializable())?;
        let r = f(&mut *txn);
        let e = match r {
            Ok(v) => match txn.commit() {
                Ok(_) => return Ok(v),
                Err(e) => Error::from(e),
            },
            Err(e) => {
                txn.rollback();
                e
            }
        };
        if e.code != "40001" || tries >= TRIES {
            return Err(e);
        }
        cx.kv.back_off(tries as u32);
    }
}

fn run_sql(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    sql: &str,
    params: &[Value],
) -> Result<crate::session::Collect> {
    let stmt = super::parsed(sql)?;
    let mut sink = crate::session::Collect::default();
    crate::session::execute(txn, cx.reg, &stmt, params, &mut sink)?;
    Ok(sink)
}

/// Marks table `name`, if it is here, as a shape's (`synced`: its writes
/// go to the outbox) or not.
fn mark(txn: &mut dyn KvTxn, name: &str, synced: bool) -> Result<()> {
    if let Some(mut t) = crate::catalog::get_table(&*txn, name)?
        && t.synced != synced
    {
        t.synced = synced;
        crate::catalog::update_table(txn, &t)?;
    }
    Ok(())
}

/// `SYNC SHAPE name AS query`.
pub(crate) fn shape(cx: &Context<'_>, name: &str, query: &str) -> Result<Output> {
    let (_, table) = shape_query(query)?;
    super::of_a_table(cx, &table)?;
    in_txn(cx, |txn| {
        let all = shapes(&*txn)?;
        if let Some(o) = all.iter().find(|o| o.table == table && o.name != name) {
            return Err(Error::feature(format!(
                "table \"{table}\" is shape \"{}\"'s already",
                o.name
            )));
        }
        let old = all.iter().find(|o| o.name == name);
        if let Some(o) = old
            && o.table != table
        {
            mark(txn, &o.table, false)?;
        }
        let position = match old {
            Some(o) if o.query == query => o.position,
            _ => 0,
        };
        put_shape(
            txn,
            &Kept {
                name: name.to_string(),
                query: query.to_string(),
                table: table.clone(),
                position,
            },
        )?;
        if state(&*txn)?.is_none() {
            let device = new_device()?;
            put_state(
                txn,
                &State {
                    device,
                    acked: 0,
                    seen: 0,
                },
            )?;
        }
        mark(txn, &table, true)?;
        if crate::catalog::get_table(&*txn, REFUSED)?.is_none() {
            run_sql(
                cx,
                txn,
                &format!(
                    "CREATE TABLE {REFUSED} (seq bigint PRIMARY KEY, table_name text, op text, \
                     key json, after json, code text, message text)"
                ),
                &[],
            )?;
        }
        Ok(Output::Command("SYNC SHAPE".into()))
    })
}

/// `SYNC DROP SHAPE name`: forgotten, with its writes not yet sent; its
/// table stays, no longer sent.
pub(crate) fn drop_shape(cx: &Context<'_>, name: &str) -> Result<Output> {
    in_txn(cx, |txn| {
        let Some(old) = shapes(&*txn)?.into_iter().find(|o| o.name == name) else {
            return Err(Error::undefined_object(format!(
                "sync shape \"{name}\" does not exist"
            )));
        };
        txn.delete(&shape_key(name))?;
        mark(txn, &old.table, false)?;
        for e in entries(&*txn, usize::MAX)? {
            if e.table == old.table {
                txn.delete(&e.key_of_entry)?;
            }
        }
        Ok(Output::Command("SYNC DROP SHAPE".into()))
    })
}

/// `SYNC REQUEST [WAIT ms]`: the device's request — its shapes and
/// positions, and the outbox's first writes (then no wait).
pub(crate) fn request(cx: &Context<'_>, wait_ms: u64) -> Result<Output> {
    let txn = cx.kv.begin(TxnOptions::read_only())?;
    let Some(st) = state(&*txn)? else {
        return Err(Error::prerequisite(
            "this database has no sync shape (SYNC SHAPE)",
        ));
    };
    seen(cx.kv, st.seen);
    let shapes = shapes(&*txn)?;
    let writes = entries(&*txn, BATCH)?;
    let mut ss = Vec::with_capacity(shapes.len());
    for s in &shapes {
        let position = if s.position == 0 {
            j_null()
        } else {
            j_int(s.position as i64)
        };
        ss.push(j_object(vec![
            ("name", j_str(&s.name)),
            ("query", j_str(&s.query)),
            ("position", position),
        ])?);
    }
    let mut ws = Vec::with_capacity(writes.len());
    for e in &writes {
        let opt = |b: &Option<Vec<u8>>| b.clone().unwrap_or_else(j_null);
        let mut pairs = table_members(&e.table);
        pairs.extend([
            ("seq", j_int(e.seq as i64)),
            ("op", j_str(&e.op)),
            ("key", e.key.clone()),
            ("after", opt(&e.after)),
            ("before", opt(&e.before)),
            ("clock", j_int(e.clock)),
        ]);
        ws.push(j_object(pairs)?);
    }
    let wait = if writes.is_empty() { wait_ms } else { 0 };
    let doc = j_object(vec![
        ("device", j_str(&st.device)),
        ("acked", j_int(st.acked as i64)),
        ("clock", j_int(tick(cx.kv))),
        ("shapes", j_array(&ss)?),
        ("writes", j_array(&ws)?),
        ("wait", j_int(wait as i64)),
    ])?;
    Ok(Output::Rows {
        columns: super::out_columns(),
        rows: vec![vec![crate::json::value(doc)]],
    })
}

/// A row's key as typed values of `t`'s primary key, from an object
/// holding its columns.
fn key_row(txn: &dyn KvTxn, t: &Table, object: &[u8]) -> Result<Row> {
    let named = values(txn, t, object)?;
    Ok(t.primary_key
        .iter()
        .map(|&c| {
            named
                .iter()
                .find(|(n, _)| n == &t.columns[c].name)
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Null)
        })
        .collect())
}

/// The table of a shape's answer here, made (or made again, from the
/// server's columns, when they differ and nothing of it is pending) and
/// marked as a shape's.
fn table_for(cx: &Context<'_>, txn: &mut dyn KvTxn, answer: &[u8], pending: bool) -> Result<Table> {
    let name = table_name(answer)?
        .ok_or_else(|| Error::invalid_parameter("SYNC APPLY: a shape names its \"table\""))?;
    let mut cols = Vec::new();
    for c in elements(member(answer, "columns")?)? {
        let n = text(c, "name")?.unwrap_or_default();
        let ty = text(c, "type")?.unwrap_or_default();
        let not_null = text(c, "not_null")?.as_deref() == Some("true");
        cols.push((n, ty, not_null));
    }
    let key: Vec<String> = elements(member(answer, "key")?)?
        .into_iter()
        .map(|k| crate::json::ops::as_text(k).map(|t| t.unwrap_or_default()))
        .collect::<Result<_>>()?;
    let same = |t: &Table| {
        t.columns.len() == cols.len()
            && t.columns
                .iter()
                .zip(&cols)
                .all(|(c, (n, ty, _))| &c.name == n && &crate::ncatalog::base_text(c) == ty)
            && t.primary_key.len() == key.len()
            && t.primary_key
                .iter()
                .zip(&key)
                .all(|(&c, k)| &t.columns[c].name == k)
    };
    match crate::catalog::get_table(&*txn, &name)? {
        Some(t) if same(&t) => {}
        Some(_) if pending => {
            return Err(Error::prerequisite(format!(
                "SYNC APPLY: the server's table \"{name}\" changed while writes to it wait to be sent"
            )));
        }
        found => {
            if found.is_some() {
                run_sql(cx, txn, &format!("DROP TABLE {}", ident(&name)), &[])?;
            }
            let schema = crate::schemas::schema_of(&name);
            if !crate::schemas::exists(&*txn, schema)? {
                crate::schemas::create(txn, cx.reg, schema, None, true)?;
            }
            let mut defs: Vec<String> = cols
                .iter()
                .map(|(n, ty, not_null)| {
                    format!(
                        "{} {ty}{}",
                        ident(n),
                        if *not_null { " NOT NULL" } else { "" }
                    )
                })
                .collect();
            defs.push(format!(
                "PRIMARY KEY ({})",
                key.iter().map(|k| ident(k)).collect::<Vec<_>>().join(", ")
            ));
            run_sql(
                cx,
                txn,
                &format!("CREATE TABLE {} ({})", ident(&name), defs.join(", ")),
                &[],
            )?;
        }
    }
    mark(txn, &name, true)?;
    crate::catalog::get_table(&*txn, &name)?
        .ok_or_else(|| Error::internal("a shape's table just made is not there"))
}

/// `SYNC APPLY <answer>`: the server's answer applied in one transaction.
pub(crate) fn apply(cx: &Context<'_>, answer: &Value) -> Result<Output> {
    let b = document(answer)?;
    let clock = int(&b, "clock")?.unwrap_or(0);
    seen(cx.kv, clock);
    let position = int(&b, "position")?
        .filter(|p| *p > 0)
        .ok_or_else(|| Error::invalid_parameter("SYNC APPLY: the answer has its \"position\""))?
        as u64;
    let _applying = Applying::start();
    in_txn(cx, |txn| apply_in(cx, txn, &b, clock, position))
}

fn apply_in(
    cx: &Context<'_>,
    txn: &mut dyn KvTxn,
    b: &[u8],
    clock: i64,
    position: u64,
) -> Result<Output> {
    let Some(mut st) = state(&*txn)? else {
        return Err(Error::prerequisite(
            "this database has no sync shape (SYNC SHAPE)",
        ));
    };
    st.seen = st.seen.max(clock);
    let kept = shapes(&*txn)?;
    let results = elements(member(b, "results")?)?;
    // The outcomes: their writes out of the outbox, refusals kept.
    let mut answered = HashSet::new();
    let mut outbox = entries(&*txn, usize::MAX)?;
    let by_seq: HashMap<u64, usize> = outbox.iter().enumerate().map(|(i, e)| (e.seq, i)).collect();
    for r in &results {
        let seq = int(r, "seq")?.unwrap_or(0) as u64;
        answered.insert(seq);
        st.acked = st.acked.max(seq);
        let Some(e) = by_seq.get(&seq).map(|&i| &outbox[i]) else {
            continue;
        };
        txn.delete(&e.key_of_entry)?;
        if text(r, "outcome")?.as_deref() == Some("refused") {
            let json = |b: &Option<Vec<u8>>| match b {
                Some(b) => crate::json::value(b.clone()),
                None => Value::Null,
            };
            run_sql(
                cx,
                txn,
                &format!(
                    "INSERT INTO {REFUSED} VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING"
                ),
                &[
                    Value::Int(seq as i64),
                    Value::Text(crate::schemas::shown(&e.table)),
                    Value::Text(e.op.clone()),
                    crate::json::value(e.key.clone()),
                    json(&e.after),
                    Value::Text(text(r, "code")?.unwrap_or_default()),
                    Value::Text(text(r, "message")?.unwrap_or_default()),
                ],
            )?;
        }
    }
    outbox.retain(|e| !answered.contains(&e.seq));
    // The rows a write still to send changed: theirs come with its answer.
    let mut pending: HashSet<(String, Row)> = HashSet::new();
    let mut known: HashMap<String, Option<Table>> = HashMap::new();
    for e in &outbox {
        if !known.contains_key(&e.table) {
            known.insert(e.table.clone(), crate::catalog::get_table(&*txn, &e.table)?);
        }
        if let Some(Some(t)) = known.get(&e.table) {
            pending.insert((t.name.clone(), key_row(&*txn, t, &e.key)?));
        }
    }
    // The shapes' changes, but for those rows.
    let mut tables: Vec<Table> = Vec::new();
    let shape_answers = elements(member(b, "shapes")?)?;
    for sa in &shape_answers {
        let name = text(sa, "name")?.unwrap_or_default();
        let Some(mut k) = kept.iter().find(|k| k.name == name).cloned() else {
            continue;
        };
        let table = table_name(sa)?.unwrap_or_default();
        let waiting = outbox.iter().any(|e| e.table == table);
        let t = table_for(cx, txn, sa, waiting)?;
        // A row an answered write's result sets is set below, from the
        // same snapshot: its change is not applied twice.
        let mut resulted = HashSet::new();
        for r in &results {
            if table_name(r)?.as_deref() == Some(table.as_str())
                && let Some(key) = member(r, "key")?
            {
                resulted.insert(key_row(&*txn, &t, key)?);
            }
        }
        let held = |txn: &dyn KvTxn, row: &[u8]| -> Result<bool> {
            let key = key_row(txn, &t, row)?;
            Ok(resulted.contains(&key) || pending.contains(&(t.name.clone(), key)))
        };
        let changes = elements(member(sa, "changes")?)?;
        if text(sa, "reset")?.as_deref() == Some("true") {
            // Every row here the answer does not hold goes.
            let mut there = HashSet::new();
            for c in &changes {
                if let Some(row) = crate::json::ops::element(c, 1)? {
                    there.insert(key_row(&*txn, &t, row)?);
                }
            }
            let keys: Vec<String> = t
                .primary_key
                .iter()
                .map(|&c| ident(&t.columns[c].name))
                .collect();
            let here = run_sql(
                cx,
                txn,
                &format!("SELECT {} FROM {}", keys.join(", "), ident(&t.name)),
                &[],
            )?;
            for key in here.rows {
                if !there.contains(&key) && !pending.contains(&(t.name.clone(), key.clone())) {
                    delete(cx, txn, &t, &key)?;
                }
            }
        }
        for c in &changes {
            let diff = crate::json::ops::element(c, 0)?
                .map(crate::json::ops::as_text)
                .transpose()?
                .flatten()
                .unwrap_or_default();
            let Some(row) = crate::json::ops::element(c, 1)? else {
                continue;
            };
            if held(&*txn, row)? {
                continue;
            }
            if diff.starts_with('-') {
                let key = key_row(&*txn, &t, row)?;
                delete(cx, txn, &t, &key)?;
            } else {
                upsert(cx, txn, &t, row)?;
            }
        }
        k.position = position;
        put_shape(txn, &k)?;
        tables.push(t);
    }
    // Each answered write's row, as the server holds it.
    for r in &results {
        let table = table_name(r)?.unwrap_or_default();
        let t = match tables.iter().find(|t| t.name == table) {
            Some(t) => t.clone(),
            None => match crate::catalog::get_table(&*txn, &table)? {
                Some(t) if t.synced => t,
                _ => continue,
            },
        };
        let Some(key) = member(r, "key")? else {
            continue;
        };
        let key = key_row(&*txn, &t, key)?;
        if pending.contains(&(t.name.clone(), key.clone())) {
            continue;
        }
        match member(r, "row")? {
            Some(row) => upsert(cx, txn, &t, row)?,
            None => delete(cx, txn, &t, &key)?,
        }
    }
    put_state(txn, &st)?;
    Ok(Output::Command("SYNC APPLY".into()))
}

/// `nc_catalog.sync_shapes`: each shape's name, query, table and position
/// (`NULL`: none yet).
pub(crate) fn shape_rows(txn: &dyn KvTxn) -> Result<Vec<Row>> {
    Ok(shapes(txn)?
        .into_iter()
        .map(|s| {
            vec![
                Value::Text(s.name),
                Value::Text(s.query),
                Value::Text(s.table),
                if s.position == 0 {
                    Value::Null
                } else {
                    Value::Int(s.position as i64)
                },
            ]
        })
        .collect())
}

/// `nc_catalog.sync_outbox`: the writes not yet answered, in order.
pub(crate) fn outbox_rows(txn: &dyn KvTxn) -> Result<Vec<Row>> {
    let text = |b: &Option<Vec<u8>>| -> Result<Value> {
        match b {
            Some(b) => Ok(Value::Text(crate::json::to_text(b)?)),
            None => Ok(Value::Null),
        }
    };
    entries(txn, usize::MAX)?
        .into_iter()
        .map(|e| {
            Ok(vec![
                Value::Int(e.seq as i64),
                Value::Text(e.table),
                Value::Text(e.op),
                Value::Text(crate::json::to_text(&e.key)?),
                text(&e.after)?,
                text(&e.before)?,
                Value::Int(e.clock),
            ])
        })
        .collect()
}
