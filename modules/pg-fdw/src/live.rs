// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A PostgreSQL table's live copy (PLAN.md §M24.5 Y10): its rows held
//! here and kept by its logical replication's changes.
//!
//! A foreign table with `live_slot 'slot'` and `publication 'pub'` is read
//! from a copy in this process's memory.  Its first read makes the slot
//! (`pg_create_logical_replication_slot(slot, 'pgoutput')`) when there is
//! none, reads the table whole, then takes the slot's changes; a read
//! after takes the changes when the copy is older than `freshness_ms`
//! (1000) — so a read sees the table as it was at most that long ago, and
//! the reads between ask PostgreSQL nothing.
//!
//! The changes are taken by SQL, `pg_logical_slot_get_binary_changes(slot,
//! NULL, NULL, 'proto_version', '1', 'publication_names', pub)`: one row a
//! `pgoutput` message — a relation's columns (`R`), a row inserted (`I`),
//! updated (`U`) or deleted (`D`), tables truncated (`T`), transactions'
//! bounds (`B`, `C`) — of committed transactions, in commit order.  Each
//! is a whole row put or a key removed, so applying them is idempotent: a
//! change the snapshot already holds, applied again, leaves the row as the
//! last change made it — the copy is the table as of the last change
//! taken.  Rows are found by the table's primary key (its replica
//! identity; a table without one is refused).  A change that cannot be
//! applied (an unchanged TOAST value of a row the copy does not have)
//! drops the copy: the next read reads the table anew.
//!
//! The slot is the copy's: taking its changes consumes them, and the
//! changes of other tables in the publication are let go — a slot and a
//! publication a copy.  The copy lives as long as the process (a restart
//! reads the table anew, the slot's changes since applied to it).  The
//! login needs `REPLICATION` (or to own the slot) and the server
//! `wal_level = logical`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use nucleus_sql::ext::foreign::{Options, SourceColumn};
use nucleus_sql::ext::{Error, Result, Value};

use crate::client::Client;
use crate::quote::quote_ident;

/// What the copy is read by: its slot, its publication, its freshness.
pub(crate) struct Live {
    pub slot: String,
    pub publication: String,
    pub freshness: Duration,
}

impl Live {
    /// The table's options' live copy, if it has one (`None`: read
    /// PostgreSQL itself).
    pub fn of(o: &Options) -> Result<Option<Live>> {
        let Some(slot) = o.get("live_slot") else {
            if o.get("publication").is_some() {
                return Err(Error::invalid_parameter(
                    "option publication is a live copy's: live_slot names its slot",
                ));
            }
            return Ok(None);
        };
        if slot.is_empty()
            || slot.len() > 63
            || !slot
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(Error::invalid_parameter(format!(
                "live_slot {slot:?}: a replication slot's name is lower-case letters, digits and _, at most 63"
            )));
        }
        let publication = o
            .get("publication")
            .ok_or_else(|| {
                Error::invalid_parameter(
                    "a live copy needs OPTIONS (live_slot '…', publication '…'): the publication of the table",
                )
            })?
            .to_string();
        let ms = o.number("freshness_ms", 0..=86_400_000)?.unwrap_or(1000);
        Ok(Some(Live {
            slot: slot.to_string(),
            publication,
            freshness: Duration::from_millis(ms),
        }))
    }
}

/// A table's rows as they were when `at`: by their key's texts.
struct Copy {
    /// Its columns (the foreign table's).
    columns: Vec<SourceColumn>,
    /// The key's columns' positions among them.
    key: Vec<usize>,
    rows: HashMap<Vec<Option<String>>, Vec<Value>>,
    at: Instant,
    /// The table's relation id, once a change named it.
    relation: Option<u32>,
    /// A relation's columns' positions among the copy's (`None`: not
    /// one of them), by relation id — this table's alone kept.
    layout: Vec<Option<usize>>,
}

type Copies = Mutex<HashMap<String, Arc<Mutex<Option<Copy>>>>>;

fn copies() -> &'static Copies {
    static C: OnceLock<Copies> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// The copy of `id` (its server, database, table and slot).
fn slot_of(id: &str) -> Arc<Mutex<Option<Copy>>> {
    copies()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(id.to_string())
        .or_default()
        .clone()
}

/// The copy made stale (a write through this process: the next read
/// takes the changes whatever its freshness).
pub(crate) fn touched(id: &str) {
    if let Some(c) = copies()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
    {
        let mut g = c.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(copy) = g.as_mut() {
            copy.at = Instant::now() - Duration::from_secs(86_400 * 2);
        }
    }
}

/// The copy's rows (`columns` the foreign table's), fresh within
/// `live.freshness`; `connect` gives a connection when PostgreSQL is to be
/// asked.  `schema`, `name`: the table's.
pub(crate) fn rows(
    id: &str,
    live: &Live,
    schema: &str,
    name: &str,
    columns: &[SourceColumn],
    connect: &mut dyn FnMut() -> Result<Client>,
) -> Result<Vec<Vec<Value>>> {
    let cell = slot_of(id);
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|c| c.columns != columns) {
        // The foreign table's columns changed: read anew.
        *g = None;
    }
    let fresh = g.as_ref().is_some_and(|c| c.at.elapsed() < live.freshness);
    if !fresh {
        let mut client = connect()?;
        let r = match g.take() {
            Some(c) => catch_up(&mut client, live, schema, name, c).map(Some),
            None => Ok(None),
        };
        let copy = match r {
            Ok(Some(c)) => c,
            // A copy that could not take its changes, or none: anew.
            Ok(None) | Err(Error { code: "55000", .. }) => {
                let c = snapshot(&mut client, live, schema, name, columns)?;
                catch_up(&mut client, live, schema, name, c)?
            }
            Err(e) => return Err(e),
        };
        client.close();
        *g = Some(copy);
    }
    Ok(g.as_ref()
        .map_or_else(Vec::new, |c| c.rows.values().cloned().collect()))
}

/// The table read whole (its slot made first when there is none), keyed
/// by its primary key.
fn snapshot(
    client: &mut Client,
    live: &Live,
    schema: &str,
    name: &str,
    columns: &[SourceColumn],
) -> Result<Copy> {
    let has = client.query(
        "SELECT 1 FROM pg_replication_slots WHERE slot_name = $1",
        &[Some(&live.slot)],
    )?;
    if has.rows.is_empty() {
        client.query(
            "SELECT 1 FROM pg_create_logical_replication_slot($1, 'pgoutput')",
            &[Some(&live.slot)],
        )?;
    }
    let table = format!("{}.{}", quote_ident(schema), quote_ident(name));
    let pk = client.query(
        "SELECT a.attname FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid \
         AND a.attnum = ANY (i.indkey) WHERE i.indrelid = $1::regclass AND i.indisprimary \
         ORDER BY array_position(i.indkey::int2[], a.attnum)",
        &[Some(&table)],
    )?;
    let mut key = Vec::new();
    for r in &pk.rows {
        let n = r[0].as_deref().unwrap_or("");
        let at = columns.iter().position(|c| c.name == n).ok_or_else(|| {
            Error::invalid_parameter(format!(
                "a live copy keeps its table's key: column {n:?} of {schema}.{name} is not one of the foreign table's"
            ))
        })?;
        key.push(at);
    }
    if key.is_empty() {
        return Err(Error::feature(format!(
            "a live copy of {schema}.{name} finds its rows by the table's primary key, and it has none"
        )));
    }
    let list = columns
        .iter()
        .map(|c| format!("{}::text", quote_ident(&c.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let all = client.query(&format!("SELECT {list} FROM {table}"), &[])?;
    let mut rows = HashMap::with_capacity(all.rows.len());
    for r in all.rows {
        let k: Vec<Option<String>> = key.iter().map(|&i| r[i].clone()).collect();
        rows.insert(k, typed(columns, r)?);
    }
    Ok(Copy {
        columns: columns.to_vec(),
        key,
        rows,
        at: Instant::now(),
        relation: None,
        layout: Vec::new(),
    })
}

/// Texts as the columns' values.
fn typed(columns: &[SourceColumn], texts: Vec<Option<String>>) -> Result<Vec<Value>> {
    texts
        .into_iter()
        .zip(columns)
        .map(|(t, c)| match t {
            None => Ok(Value::Null),
            Some(s) => crate::convert::text_to_value(&s, c.ty),
        })
        .collect()
}

/// The slot's changes applied to `copy`; `55000` when one cannot be (the
/// copy is then read anew).
fn catch_up(
    client: &mut Client,
    live: &Live,
    schema: &str,
    name: &str,
    mut copy: Copy,
) -> Result<Copy> {
    let started = Instant::now();
    let changes = client.query(
        "SELECT data FROM pg_logical_slot_get_binary_changes($1, NULL, NULL, \
         'proto_version', '1', 'publication_names', $2)",
        &[Some(&live.slot), Some(&live.publication)],
    )?;
    for r in changes.rows {
        let hex = r[0].as_deref().unwrap_or("");
        let bytes =
            unhex(hex).ok_or_else(|| Error::internal("a change's bytes as PostgreSQL's hex"))?;
        apply(&mut copy, schema, name, &bytes)?;
    }
    copy.at = started;
    Ok(copy)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.strip_prefix("\\x")?;
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// A message's fields, in order.
struct Msg<'a> {
    b: &'a [u8],
    at: usize,
}

fn bad() -> Error {
    Error::prerequisite("a change this live copy cannot apply: the table is read anew")
}

impl<'a> Msg<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self.b.get(self.at..self.at + n).ok_or_else(bad)?;
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<String> {
        let rest = &self.b[self.at.min(self.b.len())..];
        let end = rest.iter().position(|&c| c == 0).ok_or_else(bad)?;
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        self.at += end + 1;
        Ok(s)
    }
    /// A tuple's columns: `None` NULL, `Some(None)` an unchanged TOAST
    /// value, `Some(Some(text))`.
    #[allow(clippy::type_complexity)]
    fn tuple(&mut self) -> Result<Vec<Option<Option<String>>>> {
        let n = self.u16()?;
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            out.push(match self.u8()? {
                b'n' => None,
                b'u' => Some(None),
                b't' => {
                    let len = self.u32()? as usize;
                    Some(Some(String::from_utf8_lossy(self.take(len)?).into_owned()))
                }
                _ => return Err(bad()),
            });
        }
        Ok(out)
    }
}

/// One `pgoutput` message (protocol version 1) applied.
fn apply(copy: &mut Copy, schema: &str, name: &str, b: &[u8]) -> Result<()> {
    let mut m = Msg { b, at: 0 };
    match m.u8()? {
        // Begin, commit, origin, type, logical message: nothing to apply.
        b'B' | b'C' | b'O' | b'Y' | b'M' => Ok(()),
        b'R' => {
            let id = m.u32()?;
            let (ns, rel) = (m.string()?, m.string()?);
            if ns != schema || rel != name {
                return Ok(());
            }
            let _identity = m.u8()?;
            let n = m.u16()?;
            let mut layout = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let _flags = m.u8()?;
                let col = m.string()?;
                let _type = m.u32()?;
                let _mod = m.u32()?;
                layout.push(copy.columns.iter().position(|c| c.name == col));
            }
            copy.relation = Some(id);
            copy.layout = layout;
            Ok(())
        }
        b'I' => {
            if !ours(copy, m.u32()?) {
                return Ok(());
            }
            if m.u8()? != b'N' {
                return Err(bad());
            }
            let t = m.tuple()?;
            put(copy, &t, None)
        }
        b'U' => {
            if !ours(copy, m.u32()?) {
                return Ok(());
            }
            let mut old = None;
            let mut tag = m.u8()?;
            if tag == b'K' || tag == b'O' {
                old = Some(m.tuple()?);
                tag = m.u8()?;
            }
            if tag != b'N' {
                return Err(bad());
            }
            let t = m.tuple()?;
            put(copy, &t, old.as_deref())
        }
        b'D' => {
            if !ours(copy, m.u32()?) {
                return Ok(());
            }
            let tag = m.u8()?;
            if tag != b'K' && tag != b'O' {
                return Err(bad());
            }
            let t = m.tuple()?;
            let k = key_of(copy, &t)?;
            copy.rows.remove(&k);
            Ok(())
        }
        b'T' => {
            let n = m.u32()?;
            let _options = m.u8()?;
            for _ in 0..n {
                if copy.relation == Some(m.u32()?) {
                    copy.rows.clear();
                }
            }
            Ok(())
        }
        _ => Err(bad()),
    }
}

/// Whether a change is of the copy's table (its relation message seen).
fn ours(copy: &Copy, relation: u32) -> bool {
    copy.relation == Some(relation)
}

/// A tuple's key texts, by the copy's key columns (`55000` when a key
/// column is missing or unchanged-TOAST).
fn key_of(copy: &Copy, t: &[Option<Option<String>>]) -> Result<Vec<Option<String>>> {
    copy.key
        .iter()
        .map(|&k| {
            let at = copy
                .layout
                .iter()
                .position(|l| *l == Some(k))
                .ok_or_else(bad)?;
            match t.get(at) {
                Some(None) => Ok(None),
                Some(Some(Some(s))) => Ok(Some(s.clone())),
                _ => Err(bad()),
            }
        })
        .collect()
}

/// A row put (an insert, an update's new row — its old key `old`, when
/// the key changed), unchanged TOAST values taken from the row there.
fn put(
    copy: &mut Copy,
    t: &[Option<Option<String>>],
    old: Option<&[Option<Option<String>>]>,
) -> Result<()> {
    let key = key_of(copy, t)?;
    let before = match old {
        Some(o) => {
            let k = key_of(copy, o)?;
            copy.rows.remove(&k)
        }
        None => copy.rows.get(&key).cloned(),
    };
    let mut row = vec![Value::Null; copy.columns.len()];
    let mut set = vec![false; copy.columns.len()];
    for (v, l) in t.iter().zip(&copy.layout) {
        let Some(i) = *l else { continue };
        set[i] = true;
        row[i] = match v {
            None => Value::Null,
            Some(Some(s)) => crate::convert::text_to_value(s, copy.columns[i].ty)?,
            // Unchanged (TOAST): the row's value here.
            Some(None) => match &before {
                Some(b) => b[i].clone(),
                None => return Err(bad()),
            },
        };
    }
    if set.iter().any(|s| !s) {
        // A column the table has not (any more): read anew.
        return Err(bad());
    }
    copy.rows.insert(key, row);
    Ok(())
}

/// The copy's row count, when it was read.
pub(crate) fn rows_held(id: &str) -> Option<usize> {
    let c = copies()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()?;
    let g = c.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().map(|c| c.rows.len())
}
