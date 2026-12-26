// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Table storage as a module (PLAN.md §M14.20 V6, principle 12): how a
//! table's rows are kept is one implementation of [`TableStorage`] among
//! those registered — `row` built in (a row's values encoded together
//! under its key, [`crate::large`]'s values out of line) and `column`
//! ([`crate::column_store`]) built in, others added by modules the same way ([`crate::ext::Registry::add_storage`]).  A table
//! names its storage (`CREATE TABLE … WITH (storage = name)`,
//! [`crate::catalog::Table::storage`]).
//!
//! The SQL layer reads and writes rows only through the trait: by *row
//! key* (the table's primary index prefix and the row's primary key, or
//! hidden row id), and by ranges of row keys — so primary key lookups,
//! scans, parallel splits and secondary indexes (which hold row keys)
//! work for every storage.  A storage keeps everything under the table's
//! data prefix ([`crate::catalog::Table::data_prefix`]), in the index ids
//! it names ([`TableStorage::index_ids`]): dropping or truncating a table
//! removes the prefix whatever its storage.

use std::collections::HashMap;
use std::ops::Bound;
use std::sync::{Arc, OnceLock, RwLock};

use nucleus_kv::KvTxn;

use crate::catalog::Table;
use crate::enums::Labels;
use crate::error::{Error, Result};
use crate::types::Row;
use crate::vector::Batch;

/// The built-in storage's name: rows encoded whole under their keys.
pub const ROW: &str = "row";

/// A range of a table's rows to read.
#[derive(Clone)]
pub struct Scan<'a> {
    /// The transaction.
    pub txn: &'a dyn KvTxn,
    /// The table.
    pub table: &'a Table,
    /// The first row key.
    pub start: Vec<u8>,
    /// The row key the range ends before (`None`: the table's end).
    pub end: Option<Vec<u8>>,
    /// The columns to decode (the others read as `NULL`; `None`: all).
    pub wanted: Option<&'a [bool]>,
    /// Reads checked at commit (foreign key checks).
    pub validated: bool,
    /// What the rows read must satisfy, as far as the plan knows (a
    /// storage may skip what these rule out; the rows are filtered above
    /// it anyway).
    pub bounds: Vec<ColumnBound>,
    /// The text columns a dictionary-encoded storage may give as codes in
    /// their dictionary ([`crate::vector::Vector::Dict`]: for a filter
    /// that tests the dictionary's entries); others always as text.
    pub dicts: Vec<usize>,
    /// The scan's fragment ([`crate::fragment`]): run where the rows are
    /// kept, if the store does (a cluster's ranges) — the rows are
    /// filtered above it anyway.
    pub fragment: Option<Vec<u8>>,
}

/// A range a column's values must lie in (`NULL` never does).
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnBound {
    /// The column.
    pub column: usize,
    /// The least value.
    pub lower: Bound<crate::types::Value>,
    /// The greatest.
    pub upper: Bound<crate::types::Value>,
}

/// Rows with their row keys, ascending.
pub type RowIter<'a> = Box<dyn Iterator<Item = Result<(Vec<u8>, Row)>> + 'a>;

/// A scan's rows a batch at a time (the vectorized executor's input).
pub trait BatchSource {
    /// The next batch of at most `max` rows, every position in play;
    /// `None` at the end.
    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>>;

    /// [`next_batch`](Self::next_batch), its rows tested first on the
    /// columns `first` alone: `test` gets the rows with only those
    /// decoded and gives the ones that go on, and the source may decode
    /// its columns for those only (PLAN.md §M14.33 R3, late
    /// materialization).  With the batch, how many rows were read, and
    /// whether the batch came so tested — it then holds the rows `test`
    /// kept, alone; if not (by default, or when `test` failed) the steps
    /// test its rows again (it may hold some that `test` kept, and the
    /// rest whole).
    fn next_batch_tested(
        &mut self,
        max: usize,
        first: &[bool],
        test: &mut dyn FnMut(&Batch) -> Result<crate::vector::Sel>,
    ) -> Result<Option<(Batch, usize, bool)>> {
        let _ = (first, test);
        Ok(self.next_batch(max)?.map(|b| {
            let n = b.len;
            (b, n, false)
        }))
    }
}

/// A new row as [`TableStorage::insert_batch`] takes it.
pub struct NewRow {
    /// Its row key.
    pub key: Vec<u8>,
    /// Its values.
    pub row: Row,
    /// Its [`TableStorage::encode_new`] form, if made beforehand.
    pub encoded: Option<Vec<u8>>,
}

/// How a table's rows are stored.
pub trait TableStorage: Send + Sync {
    /// Its name, as `CREATE TABLE … WITH (storage = name)` gives it.
    fn name(&self) -> &str;

    /// The index ids under the table's data prefix it keeps `t`'s data in
    /// (the integrity check reports keys under others).
    fn index_ids(&self, t: &Table) -> Vec<u32>;

    /// Stores `row` under row key `key`: a new row, or (`old`) one replacing
    /// the row stored there.
    fn write(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        key: &[u8],
        row: &Row,
        old: Option<&Row>,
    ) -> Result<()>;

    /// Stores a new row under `key` unless one is there (`false`).  By
    /// default [`exists`](Self::exists), then [`write`](Self::write); a
    /// storage may tell both from one look.
    fn insert(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<bool> {
        if self.exists(&*txn, t, key, false)? {
            return Ok(false);
        }
        self.write(txn, t, key, row, None)?;
        Ok(true)
    }

    /// Stores new rows, handed over, in their order — each under its key
    /// unless a row is there: the batch stops at the first such row and
    /// gives its place (the rows before it stored).  `new_keys`: the keys
    /// are new (hidden row ids), so no row is there.  By default row by
    /// row, [`insert_encoded`](Self::insert_encoded) or
    /// [`insert`](Self::insert) ([`write`](Self::write) for new keys); a
    /// storage may store a batch at once.
    fn insert_batch(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        rows: Vec<NewRow>,
        new_keys: bool,
    ) -> Result<Option<usize>> {
        for (i, r) in rows.into_iter().enumerate() {
            let stored = match r.encoded {
                Some(e) => self.insert_encoded(txn, t, &r.key, &r.row, e)?,
                None if new_keys => {
                    self.write(txn, t, &r.key, &r.row, None)?;
                    true
                }
                None => self.insert(txn, t, &r.key, &r.row)?,
            };
            if !stored {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// A new row's stored form made without the transaction — on any
    /// thread, as a load's workers parse — if this storage has one (`None`:
    /// by default, and for a row it stores otherwise);
    /// [`insert_encoded`](Self::insert_encoded) stores it.
    fn encode_new(&self, t: &Table, row: &Row) -> Option<Vec<u8>> {
        let _ = (t, row);
        None
    }

    /// [`insert`](Self::insert) of a row given its
    /// [`encode_new`](Self::encode_new) form.
    fn insert_encoded(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        key: &[u8],
        row: &Row,
        encoded: Vec<u8>,
    ) -> Result<bool> {
        let _ = encoded;
        self.insert(txn, t, key, row)
    }

    /// Removes the row under `key`.
    fn remove(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8]) -> Result<()>;

    /// Removes the row under `key`, `row` being all of it as stored (so a
    /// storage need not read it again to know what else it keeps):
    /// [`remove`](Self::remove) by default.
    fn remove_row(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<()> {
        let _ = row;
        self.remove(txn, t, key)
    }

    /// Whether a row is stored under `key` (`validated`: the read is
    /// checked at commit).
    fn exists(&self, txn: &dyn KvTxn, t: &Table, key: &[u8], validated: bool) -> Result<bool>;

    /// Makes the row under `key`, one the transaction read, a premise of
    /// its commit: every key a change of the row writes ([`KvTxn::premise`];
    /// `false`: it changed after the snapshot).
    fn premise(&self, txn: &dyn KvTxn, t: &Table, key: &[u8]) -> Result<bool> {
        let _ = t;
        Ok(txn.premise(key)?)
    }

    /// The row under `key`, the columns `wanted` marks decoded (`labels`:
    /// the enums looked up so far, kept across a scan's lookups).
    fn get(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        key: &[u8],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
    ) -> Result<Option<Row>>;

    /// [`get`](Self::get) for each of `keys` (a few: [`nucleus_kv::GET_MANY`]
    /// at a time is worth it), their rows into `out` in their order.  By
    /// default a `get` each; a storage over the transaction's keys may
    /// fetch them together ([`KvTxn::get_many`]).
    fn get_many(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
        out: &mut Vec<Option<Row>>,
    ) -> Result<()> {
        out.clear();
        for k in keys {
            out.push(self.get(txn, t, k, wanted, labels)?);
        }
        Ok(())
    }

    /// The rows of each of `spans` (`[start, end)` of the primary index),
    /// the columns `wanted` marks decoded, into `out` in the spans' order —
    /// `false` where this storage does not read them so (the caller scans
    /// each): a storage over the transaction's keys may read them together
    /// ([`KvTxn::scan_many`], a cluster's ranges each asked once, §M22).
    /// By default `false`.
    fn scan_many(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        spans: &[(Vec<u8>, Vec<u8>)],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
        out: &mut Vec<Vec<Row>>,
    ) -> Result<bool> {
        let _ = (txn, t, spans, wanted, labels, out);
        Ok(false)
    }

    /// The rows under `keys` (sorted, each once), the columns `wanted`
    /// marks decoded, given to `f` in key order with their key's position
    /// — those there are: the rows an index found.  By default a lookup
    /// each; a storage may merge them with its scan
    /// ([`crate::exec::entries_at`], `density` the share of its entries
    /// wanted as last measured, kept across a statement's calls).
    fn rows_at(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        density: &mut Option<f64>,
        f: &mut dyn FnMut(usize, Row) -> Result<()>,
    ) -> Result<()> {
        let _ = density;
        let mut labels = Labels::default();
        for (i, k) in keys.iter().enumerate() {
            if let Some(row) = self.get(txn, t, k, wanted, &mut labels)? {
                f(i, row)?;
            }
        }
        Ok(())
    }

    /// The rows of a range, ascending by key.
    fn rows<'a>(&self, scan: Scan<'a>) -> Result<RowIter<'a>>;

    /// The rows of a range a batch at a time.  By default from
    /// [`rows`](Self::rows), a value per cell.
    fn batches<'a>(&self, scan: Scan<'a>) -> Result<Box<dyn BatchSource + 'a>> {
        Ok(Box::new(RowsAsBatches(self.rows(scan)?)))
    }

    /// Whether [`sample`](Self::sample) reads only its scan's range, so
    /// `ANALYZE` may sample a table's parts apart, on workers (by default
    /// not).
    fn samples_in_parts(&self) -> bool {
        false
    }

    /// The rows of a range offered to `sample` in key order (`ANALYZE`):
    /// by default every row read and offered; a storage may make only the
    /// rows the sample takes.
    fn sample(&self, scan: Scan<'_>, sample: &mut crate::stats::Sample) -> Result<()> {
        for r in self.rows(scan)? {
            let (_, row) = r?;
            sample.offer(|| Ok(row))?;
        }
        Ok(())
    }

    /// Up to `parts - 1` row keys inside `[start, end)` that cut it into
    /// parts of about equal size, ascending (parallel scans) — `fine`:
    /// parts as small as a few pages' rows, for a scan each of whose rows
    /// costs a lookup.  By default the KV's split points of the range.
    fn split_points(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
        fine: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let _ = t;
        Ok(if fine {
            txn.split_points_fine(start, end, parts)?
        } else {
            txn.split_points(start, end, parts)?
        })
    }

    /// Called after a statement wrote rows of `t` (a storage that keeps
    /// recent writes apart may merge them in).  By default nothing.
    fn after_writes(&self, txn: &mut dyn KvTxn, t: &Table) -> Result<()> {
        let _ = (txn, t);
        Ok(())
    }

    /// Called after a statement that wrote rows of `t` failed (its writes
    /// are rolled back with it).  By default nothing.
    fn after_failure(&self, t: &Table) {
        let _ = t;
    }

    /// Every row, checked as stored, problems noted in `problems`
    /// (`crate::check`).  By default, its rows.
    fn check(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        problems: &mut Vec<String>,
    ) -> Result<Vec<(Vec<u8>, Row)>> {
        let start = t.index_prefix(0);
        let end = nucleus_kv::prefix_end(&start);
        let mut out = Vec::new();
        let scan = Scan {
            txn,
            table: t,
            start,
            end,
            wanted: None,
            validated: false,
            bounds: Vec::new(),
            dicts: Vec::new(),
            fragment: None,
        };
        for r in self.rows(scan)? {
            match r {
                Ok(kr) => out.push(kr),
                Err(e) => problems.push(format!("{}: a row does not read: {e}", t.name)),
            }
        }
        Ok(out)
    }
}

/// Batches over a storage's rows.
struct RowsAsBatches<'a>(RowIter<'a>);

impl BatchSource for RowsAsBatches<'_> {
    fn next_batch(&mut self, max: usize) -> Result<Option<Batch>> {
        let mut rows = Vec::new();
        while rows.len() < max {
            match self.0.next() {
                Some(r) => rows.push(r?.1),
                None => break,
            }
        }
        Ok(crate::vector::batch_of_rows(rows))
    }
}

// ------------------------------------------------------------- statements

/// What the current statement wrote to one table, kept for its end — one
/// context for a statement's writes (PLAN.md §M14.20 W3; they were three
/// thread-locals): a storage's gathered rows and counts live in it and die
/// with the statement, whether it goes through or fails.
#[derive(Default)]
pub struct TableWrites {
    /// Rows written (for a storage that counts them).
    pub rows: usize,
    /// Rows inserted, not yet stored (a `column` table gathers them).
    pub gathered: std::collections::BTreeMap<Vec<u8>, Row>,
}

thread_local! {
    /// The tables the current statement wrote rows of, and what it wrote.
    static STATEMENT: std::cell::RefCell<HashMap<u32, (Table, TableWrites)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// While it is there, a statement within another (a routine's) has writes
/// of its own; then the other's are back.
pub(crate) struct Apart(HashMap<u32, (Table, TableWrites)>);

/// See [`Apart`].
pub(crate) fn apart() -> Apart {
    Apart(STATEMENT.with(|s| std::mem::take(&mut *s.borrow_mut())))
}

impl Drop for Apart {
    fn drop(&mut self) {
        STATEMENT.with(|s| *s.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// Notes that the current statement wrote rows of `t`.
pub fn written(t: &Table) {
    with_writes(t, |_| ());
}

/// `f` on the current statement's writes to `t` (noting `t` among its
/// tables).
pub fn with_writes<T>(t: &Table, f: impl FnOnce(&mut TableWrites) -> T) -> T {
    STATEMENT.with(|s| {
        let mut s = s.borrow_mut();
        f(&mut s
            .entry(t.id)
            .or_insert_with(|| (t.clone(), TableWrites::default()))
            .1)
    })
}

/// `f` on the current statement's writes to `t`, if it wrote any — for a
/// read, which notes nothing.
pub fn peek_writes<T>(t: &Table, f: impl FnOnce(Option<&TableWrites>) -> T) -> T {
    STATEMENT.with(|s| f(s.borrow().get(&t.id).map(|(_, w)| w)))
}

/// The current statement's writes to `t`, taken.
pub fn take_writes(t: &Table) -> TableWrites {
    with_writes(t, std::mem::take)
}

/// Whether the current statement gathered rows of some table that are
/// not yet stored (only this thread's reads see them).
pub fn gathered_any() -> bool {
    STATEMENT.with(|s| s.borrow().values().any(|(_, w)| !w.gathered.is_empty()))
}

/// After a statement: each table it wrote, its storage's
/// [`TableStorage::after_writes`] when it went through (`ok`), else
/// [`TableStorage::after_failure`]; then what it wrote is dropped.
pub fn statement_done(txn: &mut dyn KvTxn, ok: bool) -> Result<()> {
    let tables: Vec<Table> =
        STATEMENT.with(|s| s.borrow().values().map(|(t, _)| t.clone()).collect());
    let done = if ok {
        tables.iter().try_for_each(|t| of(t)?.after_writes(txn, t))
    } else {
        for t in &tables {
            if let Ok(s) = of(t) {
                s.after_failure(t);
            }
        }
        Ok(())
    };
    STATEMENT.with(|s| s.borrow_mut().clear());
    done
}

// ---------------------------------------------------------------- registry

fn registry() -> &'static RwLock<HashMap<String, Arc<dyn TableStorage>>> {
    static STORAGES: OnceLock<RwLock<HashMap<String, Arc<dyn TableStorage>>>> = OnceLock::new();
    STORAGES.get_or_init(|| {
        let row: Arc<dyn TableStorage> = row_storage();
        let column: Arc<dyn TableStorage> = Arc::new(crate::column_store::ColumnStorage);
        let both: Arc<dyn TableStorage> = Arc::new(crate::column_store::HtapStorage);
        let sealed: Arc<dyn TableStorage> = Arc::new(crate::sealed::SealedStorage);
        let stream: Arc<dyn TableStorage> = Arc::new(crate::stream::StreamStorage);
        RwLock::new(HashMap::from([
            (ROW.to_string(), row),
            (crate::stream::STREAM.to_string(), stream),
            (crate::sealed::SEALED.to_string(), sealed),
            (crate::column_store::COLUMN.to_string(), column),
            (crate::column_store::ROW_COLUMN.to_string(), both),
        ]))
    })
}

fn row_storage() -> Arc<dyn TableStorage> {
    static ROW_STORAGE: OnceLock<Arc<dyn TableStorage>> = OnceLock::new();
    ROW_STORAGE.get_or_init(|| Arc::new(RowStorage)).clone()
}

/// Makes `s` available to tables by its name (a module's, replacing one
/// of the name registered before — the same module in another registry).
pub fn register(s: Arc<dyn TableStorage>) -> Result<()> {
    if [
        ROW,
        crate::column_store::COLUMN,
        crate::column_store::ROW_COLUMN,
        crate::sealed::SEALED,
    ]
    .contains(&s.name())
    {
        return Err(Error::invalid_parameter(format!(
            "the {} storage is built in",
            s.name()
        )));
    }
    registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(s.name().to_string(), s);
    Ok(())
}

/// The storage called `name`.
pub fn named(name: &str) -> Result<Arc<dyn TableStorage>> {
    if name == ROW {
        return Ok(row_storage());
    }
    registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .cloned()
        .ok_or_else(|| Error::undefined_object(format!("there is no table storage \"{name}\"")))
}

/// The storage of `t`.
pub fn of(t: &Table) -> Result<Arc<dyn TableStorage>> {
    named(&t.storage)
}

/// The registered storages' names, sorted.
pub fn names() -> Vec<String> {
    let mut out: Vec<String> = registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    out.sort();
    out
}

// --------------------------------------------------------------------- row

/// The built-in storage: each row's values encoded together under its key
/// ([`crate::encoding`]), a long value in chunks under the table's
/// [`crate::large::LARGE_INDEX`].
pub struct RowStorage;

impl TableStorage for RowStorage {
    fn name(&self) -> &str {
        ROW
    }

    fn index_ids(&self, t: &Table) -> Vec<u32> {
        let mut ids = vec![0, crate::large::LARGE_INDEX];
        if t.copy == crate::column_store::CopyState::DroppingColumns {
            ids.extend(crate::column_store::COPY_INDEXES); // being removed
        }
        ids
    }

    fn write(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        key: &[u8],
        row: &Row,
        old: Option<&Row>,
    ) -> Result<()> {
        crate::large::write(txn, t, key, row, old)
    }

    fn insert(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<bool> {
        crate::large::insert(txn, t, key, row)
    }

    // The rows whose values all fit inline handed over together (a
    // cluster looks at their keys in one read: [`KvTxn::put_new_many`]);
    // a row with a value out of line on its own, in its place.
    fn insert_batch(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        rows: Vec<NewRow>,
        new_keys: bool,
    ) -> Result<Option<usize>> {
        enum New {
            Inline(Vec<u8>, Vec<u8>),
            Large(Vec<u8>, Row),
        }
        let news: Vec<New> = rows
            .into_iter()
            // (A column being retyped: each row through `insert`, which
            // stores the converted value — `crate::retype`.)
            .map(|r| {
                match r.encoded.or_else(|| {
                    t.converting
                        .is_none()
                        .then(|| self.encode_new(t, &r.row))
                        .flatten()
                }) {
                    Some(e) => New::Inline(r.key, e),
                    None => New::Large(r.key, r.row),
                }
            })
            .collect();
        let mut i = 0;
        while i < news.len() {
            match &news[i] {
                New::Large(key, row) => {
                    let stored = if new_keys {
                        self.write(txn, t, key, row, None)?;
                        true
                    } else {
                        self.insert(txn, t, key, row)?
                    };
                    if !stored {
                        return Ok(Some(i));
                    }
                    i += 1;
                }
                New::Inline(..) => {
                    let run: Vec<(&[u8], &[u8])> = news[i..]
                        .iter()
                        .map_while(|n| match n {
                            New::Inline(k, v) => Some((k.as_slice(), v.as_slice())),
                            New::Large(..) => None,
                        })
                        .collect();
                    if new_keys {
                        for (k, v) in &run {
                            txn.put(k, v)?;
                        }
                    } else if let Some(at) = txn.put_new_many(&run)? {
                        return Ok(Some(i + at));
                    }
                    i += run.len();
                }
            }
        }
        Ok(None)
    }

    fn encode_new(&self, t: &Table, row: &Row) -> Option<Vec<u8>> {
        crate::large::encode_inline(&t.to_stored(row))
    }

    fn insert_encoded(
        &self,
        txn: &mut dyn KvTxn,
        _: &Table,
        key: &[u8],
        _: &Row,
        encoded: Vec<u8>,
    ) -> Result<bool> {
        Ok(txn.put_new(key, &encoded)?)
    }

    fn remove(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8]) -> Result<()> {
        crate::large::remove(txn, t, key)
    }

    fn remove_row(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<()> {
        crate::large::remove_row(txn, t, key, row)
    }

    fn exists(&self, txn: &dyn KvTxn, _: &Table, key: &[u8], validated: bool) -> Result<bool> {
        Ok(if validated {
            txn.get_validated(key)?
        } else {
            txn.get(key)?
        }
        .is_some())
    }

    fn get(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        key: &[u8],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
    ) -> Result<Option<Row>> {
        match txn.get(key)? {
            None => Ok(None),
            Some(v) => Ok(Some(crate::large::read_some(
                txn, t, key, &v, labels, wanted,
            )?)),
        }
    }

    fn get_many(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
        out: &mut Vec<Option<Row>>,
    ) -> Result<()> {
        let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let mut values = Vec::with_capacity(keys.len());
        txn.get_many(&refs, &mut values)?;
        out.clear();
        for (k, v) in keys.iter().zip(values) {
            out.push(match v {
                None => None,
                Some(v) => Some(crate::large::read_some(txn, t, k, &v, labels, wanted)?),
            });
        }
        Ok(())
    }

    fn scan_many(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        spans: &[(Vec<u8>, Vec<u8>)],
        wanted: Option<&[bool]>,
        labels: &mut Labels,
        out: &mut Vec<Vec<Row>>,
    ) -> Result<bool> {
        let refs: Vec<(&[u8], &[u8])> = spans
            .iter()
            .map(|(a, b)| (a.as_slice(), b.as_slice()))
            .collect();
        let mut got = Vec::with_capacity(spans.len());
        txn.scan_many(&refs, &mut got)?;
        out.clear();
        for entries in got {
            out.push(
                entries
                    .iter()
                    .map(|(k, v)| crate::large::read_some(txn, t, k, v, labels, wanted))
                    .collect::<Result<_>>()?,
            );
        }
        Ok(true)
    }

    /// By a merge with the table's scan: seeks where the keys lie far
    /// apart, reading on where they lie close.
    fn rows_at(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        density: &mut Option<f64>,
        f: &mut dyn FnMut(usize, Row) -> Result<()>,
    ) -> Result<()> {
        let end = nucleus_kv::prefix_end(&t.index_prefix(0));
        let end = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut labels = Labels::default();
        crate::exec::entries_at(txn, false, keys, end, density, &mut |i, k, v| {
            f(
                i,
                crate::large::read_some(txn, t, k, v, &mut labels, wanted)?,
            )
        })
    }

    fn rows<'a>(&self, scan: Scan<'a>) -> Result<RowIter<'a>> {
        let end = scan
            .end
            .as_deref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let mut entries = crate::exec::Entries::over_where(
            scan.txn,
            scan.validated,
            Bound::Included(&scan.start),
            end,
            scan.fragment.as_deref(),
        )?;
        let mut labels = Labels::default();
        let (txn, t, wanted) = (scan.txn, scan.table, scan.wanted);
        Ok(Box::new(std::iter::from_fn(move || {
            let row = (|| {
                let Some((k, v)) = entries.next()? else {
                    return Ok(None);
                };
                let row = crate::large::read_some(txn, t, k, v, &mut labels, wanted)?;
                Ok(Some((k.to_vec(), row)))
            })();
            row.transpose()
        })))
    }

    fn batches<'a>(&self, scan: Scan<'a>) -> Result<Box<dyn BatchSource + 'a>> {
        Ok(Box::new(crate::vector::RowBatches::new(scan)?))
    }

    fn samples_in_parts(&self) -> bool {
        true
    }

    fn sample(&self, scan: Scan<'_>, sample: &mut crate::stats::Sample) -> Result<()> {
        // Each entry offered as stored, decoded only when taken.
        let end = scan
            .end
            .as_deref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let mut entries = crate::exec::Entries::over(
            scan.txn,
            scan.validated,
            Bound::Included(&scan.start),
            end,
        )?;
        let mut labels = Labels::default();
        while let Some((k, v)) = entries.next()? {
            sample.offer(|| {
                crate::large::read_some(scan.txn, scan.table, k, v, &mut labels, scan.wanted)
            })?;
        }
        Ok(())
    }

    fn check(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        problems: &mut Vec<String>,
    ) -> Result<Vec<(Vec<u8>, Row)>> {
        crate::check::row_storage(txn, t, problems)
    }
}
