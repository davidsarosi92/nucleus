// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Materialized views, and the continuous ones a table's writes keep
//! current (PLAN.md §M17 TS5).
//!
//! A materialized view is a table holding its query's rows
//! ([`Table::materialized`]); `REFRESH MATERIALIZED VIEW` computes them
//! again.  A continuous one is a `time_bucket` aggregate of one table:
//! each write of that table (or of a partition of it) notes the buckets
//! it changed in the view's log ([`CHANGED_INDEX`]) — once a statement, an
//! append that conflicts with nothing — and a refresh computes those
//! buckets alone again, from the table.  A read of a real-time view (the
//! default) is the view's rows of the buckets not changed and the
//! changed buckets computed from the table: the answer the query gives.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ops::Bound as KeyBound;
use std::sync::{Arc, Mutex};

use nucleus_kv::KvTxn;

use crate::ast::{self, BinaryOp, Expr as AstExpr, SelectItem, SetExpr, TableRef};
use crate::catalog::{self, Continuous, Materialized, Table, Watched};
use crate::error::{Error, Result};
use crate::ext::Registry;
use crate::storage::{BatchSource, NewRow, RowIter, Scan, TableStorage};
use crate::types::{Row, Value};

/// A continuous view's log of the buckets changed since its last
/// refresh: entries under its table's prefix.
pub const CHANGED_INDEX: u32 = u32::MAX - 9;

/// The log's head (its last entry's number).
pub const CHANGED_HEAD: u32 = u32::MAX - 10;

thread_local! {
    /// A refresh is writing a view's rows (other writes are refused).
    static REFRESHING: Cell<bool> = const { Cell::new(false) };
    /// A real-time view, or a table of the past, was bound (since
    /// [`binding`] began).
    static READ_REALTIME: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` (a statement's binding); whether it bound a real-time view —
/// whose plan holds the buckets changed as it was bound, so is not kept
/// for another run.
pub(crate) fn binding<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let before = READ_REALTIME.with(|r| r.replace(false));
    let out = f();
    let read = READ_REALTIME.with(|r| r.replace(before));
    (out, read)
}

/// Notes that the plan being bound holds what was read as it was bound: it
/// is this run's alone ([`binding`]).
pub(crate) fn not_kept() {
    READ_REALTIME.with(|r| r.set(true));
}

/// Refuses writes to a materialized view but a refresh's.
pub(crate) fn refuse(t: &Table, what: &str) -> Result<()> {
    if t.materialized.is_some() && !REFRESHING.with(Cell::get) {
        return Err(Error::wrong_object_type(format!(
            "cannot {what} materialized view \"{}\"",
            t.name
        ))
        .with_hint("its rows are its query's: REFRESH MATERIALIZED VIEW"));
    }
    Ok(())
}

/// Whether `t` is a materialized view's rows, which nobody else writes.
pub(crate) fn is_view(t: &Table) -> bool {
    t.materialized.is_some()
}

/// Runs `f` as a refresh: writes to views allowed.
fn refreshing<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            REFRESHING.with(|r| r.set(self.0));
        }
    }
    let _reset = Reset(REFRESHING.with(|r| r.replace(true)));
    f()
}

/// The stored query of a view.
fn query_of(m: &Materialized) -> Result<ast::Query> {
    match crate::parser::parse(&m.query)?.pop() {
        Some(ast::Statement::Query(q)) => Ok(q),
        _ => Err(Error::internal("a materialized view's query not a query")),
    }
}

fn not_a_view(name: &str) -> Error {
    Error::wrong_object_type(format!("\"{name}\" is not a materialized view"))
}

// ------------------------------------------------------------- creating

/// What a continuous view's query is made of: its table, the bucket's
/// select item, and how a row's bucket is found.
struct Shape {
    source: Table,
    bucket: usize,
    time: usize,
    width: Value,
    third: Option<Value>,
}

fn continuous_form(why: &str) -> Error {
    Error::feature(format!(
        "a continuous materialized view is SELECT time_bucket(width, column) …, aggregates FROM one table GROUP BY the bucket …: {why}"
    ))
}

/// The shape of a continuous view's query, or why it has none.
fn shape(txn: &dyn KvTxn, reg: &Registry, q: &ast::Query) -> Result<Shape> {
    if q.with.is_some()
        || !q.order_by.is_empty()
        || q.limit.is_some()
        || q.offset.is_some()
        || !q.locking.is_empty()
    {
        return Err(continuous_form("no WITH, ORDER BY, LIMIT or OFFSET"));
    }
    let SetExpr::Select(s) = &q.body else {
        return Err(continuous_form("one SELECT"));
    };
    if s.distinct || !s.distinct_on.is_empty() || s.grouping_sets.is_some() || !s.windows.is_empty()
    {
        return Err(continuous_form("no DISTINCT, grouping sets or windows"));
    }
    let [
        TableRef::Table {
            schema,
            name,
            alias,
            columns,
            sample: None,
            as_of: None,
        },
    ] = s.from.as_slice()
    else {
        return Err(continuous_form("one table in FROM"));
    };
    if !columns.is_empty() {
        return Err(continuous_form("the table's columns not renamed"));
    }
    let name = &crate::schemas::with_schema(schema.as_deref(), name);
    let source = catalog::table(txn, name)?;
    if source.materialized.is_some()
        || source.partition_of.is_some()
        || crate::stream::is_stream(&source)
        || source.chunks.is_some()
    {
        return Err(continuous_form(&format!(
            "\"{name}\" is not a table or a partitioned table"
        )));
    }
    // The bucket: a select item time_bucket(…) the GROUP BY has.
    let mut found = None;
    for (i, item) in s.items.iter().enumerate() {
        let SelectItem::Expr { expr, alias: a } = item else {
            continue;
        };
        let AstExpr::Function { name: f, args, .. } = expr else {
            continue;
        };
        if !f.eq_ignore_ascii_case("time_bucket") {
            continue;
        }
        let grouped = s.group_by.iter().any(|g| {
            g == expr
                || matches!(g, AstExpr::Literal(Value::Int(n)) if *n == i as i64 + 1)
                || matches!((g, a), (AstExpr::Column { table: None, name }, Some(a)) if name == a)
        });
        if grouped {
            found = Some((i, args.clone(), expr.clone()));
            break;
        }
    }
    let Some((bucket, args, call)) = found else {
        return Err(continuous_form(
            "no time_bucket(…) in the select list and GROUP BY",
        ));
    };
    if !(2..=3).contains(&args.len()) {
        return Err(continuous_form(
            "time_bucket of a width, a column and maybe an origin or offset",
        ));
    }
    // Bound in the table's scope: the width and the third argument
    // constants, converted as the query converts them.
    let qual = alias
        .clone()
        .unwrap_or_else(|| crate::schemas::plain(name).to_string());
    let scope = crate::binder::Scope {
        cols: source
            .columns
            .iter()
            .map(|c| crate::binder::ScopeCol {
                table: Some(qual.clone()),
                name: c.name.clone(),
                ty: Some(c.ty),
                hidden: false,
                origin: None,
                denied: None,
                not_null: !c.nullable,
            })
            .collect(),
        star: Vec::new(),
    };
    let (bound, _) = crate::binder::Binder::new(txn, reg).expr(&call, &scope)?;
    let crate::expr::Expr::Call(_, bargs) = &bound else {
        return Err(continuous_form("time_bucket(…) as written"));
    };
    let crate::expr::Expr::Column(time) = bargs[1] else {
        return Err(continuous_form(
            "time_bucket of a column of the table, as it is",
        ));
    };
    let ctx = crate::expr::Ctx::new(txn, reg, &[]);
    let env = crate::exec::env(&[], &ctx, None);
    let constant = |e: &crate::expr::Expr| {
        if !e.columns().is_empty() || e.has_subquery() {
            return Err(continuous_form("the bucket's width and origin constants"));
        }
        e.eval(&env)
    };
    let width = constant(&bargs[0])?;
    let third = bargs.get(2).map(constant).transpose()?;
    Ok(Shape {
        source,
        bucket,
        time,
        width,
        third,
    })
}

/// `CREATE MATERIALIZED VIEW name [(columns)] [WITH (continuous,
/// realtime = false, storage = …)] AS query [WITH [NO] DATA]`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    columns: &[String],
    query: &ast::Query,
    text: &str,
    options: &[(String, String)],
    if_not_exists: bool,
    with_data: bool,
) -> Result<()> {
    if catalog::get_table(&*txn, name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::duplicate_table(format!(
            "relation \"{name}\" already exists"
        )));
    }
    let flag = |v: &str| match v {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(Error::invalid_parameter(format!("not a boolean: {v}"))),
    };
    let (mut continuous, mut realtime) = (false, true);
    let mut rest = Vec::new();
    for (k, v) in options {
        match k.as_str() {
            "continuous" | "timescaledb.continuous" => continuous = flag(v)?,
            "realtime" => realtime = flag(v)?,
            "materialized_only" | "timescaledb.materialized_only" => realtime = !flag(v)?,
            _ => rest.push((k.clone(), v.clone())),
        }
    }
    let opts = crate::session::TableOptions::defaults()?.with(&rest)?;
    let specs = crate::session::query_columns(&*txn, reg, query, columns)?;
    let shape = if continuous {
        if !with_data {
            return Err(Error::feature(
                "a continuous materialized view WITH NO DATA: its buckets would be missing",
            ));
        }
        let shape = shape(&*txn, reg, query)?;
        // Its table's writes note their buckets: the table's owner's.
        crate::privileges::Checker::new().require_owner(
            &*txn,
            crate::privileges::Kind::Table,
            &shape.source.name,
        )?;
        Some(shape)
    } else {
        if !realtime {
            return Err(Error::invalid_parameter(
                "realtime is a continuous materialized view's",
            ));
        }
        None
    };
    crate::session::create_table(txn, reg, name, &specs, &[], &opts, None)?;
    let owner = crate::access::current().user.clone();
    crate::privileges::on_create_table(txn, name, &owner)?;
    let mut t = catalog::table(&*txn, name)?;
    t.materialized = Some(Materialized {
        query: text.to_string(),
        continuous: shape.as_ref().map(|s| Continuous {
            source: s.source.name.clone(),
            bucket: s.bucket,
            realtime,
        }),
    });
    catalog::update_table(txn, &t)?;
    if let Some(s) = &shape {
        let watched = Watched {
            view: t.id,
            time: s.time,
            width: s.width.clone(),
            third: s.third.clone(),
        };
        let mut tables = vec![s.source.clone()];
        if s.source.partition_by.is_some() {
            tables.extend(crate::partition::partitions(&*txn, &s.source)?);
        }
        for mut w in tables {
            w.aggregates.push(watched.clone());
            catalog::update_table(txn, &w)?;
        }
    }
    if with_data {
        fill(txn, reg, &t, None)?;
    }
    Ok(())
}

/// Writes the view's rows: all of them, or those of the `changed`
/// buckets.
fn fill(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    view: &Table,
    changed: Option<&Changed>,
) -> Result<u64> {
    let m = view
        .materialized
        .as_ref()
        .ok_or_else(|| not_a_view(&view.name))?;
    let source = match (changed, &m.continuous) {
        (Some(ch), Some(c)) => recompute(&*txn, view, m, c, ch)?,
        _ => query_of(m)?,
    };
    refreshing(|| {
        Ok(crate::dml::insert(
            txn,
            reg,
            &view.name,
            None,
            &None,
            None,
            &source,
            None,
            &[],
            &[],
            &[],
        )?
        .count)
    })
}

// ------------------------------------------------------- changed buckets

/// The buckets a continuous view's log holds.
#[derive(Default)]
pub(crate) struct Changed {
    /// The buckets (not NULL), by their encoded key.
    values: BTreeMap<Vec<u8>, Value>,
    /// The NULL bucket (rows without a time).
    null: bool,
    /// The log's entries read.
    keys: Vec<Vec<u8>>,
}

impl Changed {
    fn is_empty(&self) -> bool {
        self.values.is_empty() && !self.null
    }
}

fn changed(txn: &dyn KvTxn, view: &Table) -> Result<Changed> {
    let p = catalog::index_prefix_of(view.id, CHANGED_INDEX);
    let end = nucleus_kv::prefix_end(&p).expect("an index prefix");
    let mut out = Changed::default();
    for e in txn.scan(KeyBound::Included(&p), KeyBound::Excluded(&end))? {
        let (k, v) = e?;
        let (mut vals, _) = crate::encoding::decode_key(&v, 1)?;
        let b = vals.pop().unwrap_or(Value::Null);
        if b.is_null() {
            out.null = true;
        } else {
            out.values.insert(v.to_vec(), b);
        }
        out.keys.push(k.to_vec());
    }
    Ok(out)
}

fn column(name: &str) -> AstExpr {
    AstExpr::Column {
        table: None,
        name: name.to_string(),
    }
}

fn binary(op: BinaryOp, left: AstExpr, right: AstExpr) -> AstExpr {
    AstExpr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn in_list(b: &str, ch: &Changed, negated: bool) -> AstExpr {
    AstExpr::InList {
        expr: Box::new(column(b)),
        list: ch.values.values().cloned().map(AstExpr::Literal).collect(),
        negated,
    }
}

fn is_null(b: &str, negated: bool) -> AstExpr {
    AstExpr::IsNull {
        expr: Box::new(column(b)),
        negated,
    }
}

/// Bucket column `b` is one of the changed buckets.
fn chosen(b: &str, ch: &Changed) -> AstExpr {
    match (ch.values.is_empty(), ch.null) {
        (false, false) => in_list(b, ch, false),
        (true, _) => is_null(b, false),
        (false, true) => binary(BinaryOp::Or, in_list(b, ch, false), is_null(b, false)),
    }
}

/// Bucket column `b` is none of the changed buckets.
fn unchanged(b: &str, ch: &Changed) -> AstExpr {
    match (ch.values.is_empty(), ch.null) {
        (false, false) => binary(BinaryOp::Or, is_null(b, false), in_list(b, ch, true)),
        (true, _) => is_null(b, true),
        (false, true) => binary(BinaryOp::And, is_null(b, true), in_list(b, ch, true)),
    }
}

fn select_star(from: TableRef, filter: AstExpr) -> SetExpr {
    SetExpr::Select(Box::new(ast::Select {
        distinct: false,
        distinct_on: Vec::new(),
        items: vec![SelectItem::Wildcard],
        from: vec![from],
        filter: Some(filter),
        group_by: Vec::new(),
        grouping_sets: None,
        having: None,
        windows: Vec::new(),
    }))
}

fn query(body: SetExpr) -> ast::Query {
    ast::Query {
        with: None,
        body,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        locking: Vec::new(),
    }
}

/// The view's query for the changed buckets alone: its rows whose bucket
/// is one of them, the table read from the first of them on (a bucket
/// starts at or before its rows' time) — a range its partitions and
/// indexes narrow.
fn recompute(
    txn: &dyn KvTxn,
    view: &Table,
    m: &Materialized,
    c: &Continuous,
    ch: &Changed,
) -> Result<ast::Query> {
    let mut q = query_of(m)?;
    if !ch.null
        && let Some(first) = ch.values.values().min_by(|a, b| a.sort_cmp(b))
        && let SetExpr::Select(s) = &mut q.body
    {
        let source = catalog::table(txn, &c.source)?;
        let time = source
            .aggregates
            .iter()
            .find(|w| w.view == view.id)
            .map(|w| source.columns[w.time].name.clone());
        if let Some(time) = time {
            let from = binary(
                BinaryOp::GtEq,
                column(&time),
                AstExpr::Literal(first.clone()),
            );
            s.filter = Some(match s.filter.take() {
                Some(w) => binary(BinaryOp::And, w, from),
                None => from,
            });
        }
    }
    let names: Vec<String> = view.columns.iter().map(|c| c.name.clone()).collect();
    let b = &names[c.bucket];
    Ok(query(select_star(
        TableRef::Subquery {
            query: Box::new(q),
            alias: "nc_changed".into(),
            columns: names.clone(),
        },
        chosen(b, ch),
    )))
}

/// A read of a real-time continuous view: its rows of the buckets not
/// changed since its refresh, and the changed ones computed from its
/// table (`None`: none changed, or not such a view).
pub(crate) fn realtime(txn: &dyn KvTxn, view: &Table) -> Result<Option<ast::Query>> {
    let Some(m) = &view.materialized else {
        return Ok(None);
    };
    let Some(c) = m.continuous.as_ref().filter(|c| c.realtime) else {
        return Ok(None);
    };
    // Its rows depend on the log as read now: a plan not to keep.
    not_kept();
    let ch = changed(txn, view)?;
    if ch.is_empty() {
        return Ok(None);
    }
    let b = &view.columns[c.bucket].name;
    let kept = select_star(
        TableRef::Table {
            schema: None,
            name: view.name.clone(),
            alias: None,
            columns: Vec::new(),
            sample: None,
            as_of: None,
        },
        unchanged(b, &ch),
    );
    let fresh = recompute(txn, view, m, c, &ch)?.body;
    Ok(Some(query(SetExpr::SetOp {
        op: ast::SetOp::Union,
        left: Box::new(kept),
        right: Box::new(fresh),
        all: true,
    })))
}

// ------------------------------------------------------------ refreshing

/// `REFRESH MATERIALIZED VIEW name`: a view's rows computed again — a
/// continuous view's changed buckets alone, with the rights of its owner,
/// whoever asks (as PostgreSQL).  The rows refreshed.
pub(crate) fn refresh(txn: &mut dyn KvTxn, reg: &Registry, name: &str) -> Result<u64> {
    let view = catalog::table(&*txn, name)?;
    let now = crate::access::current();
    let who = match &view.owner {
        Some(o) => Arc::new(now.lent(&*txn, o)?),
        None => now,
    };
    crate::access::with_who(&who, || refresh_rows(txn, reg, name, view))
}

fn refresh_rows(txn: &mut dyn KvTxn, reg: &Registry, name: &str, view: Table) -> Result<u64> {
    let Some(m) = &view.materialized else {
        return Err(not_a_view(name));
    };
    match &m.continuous {
        None => {
            refreshing(|| {
                crate::dml::delete(txn, reg, name, None, &[], None, &[], &[], &[])?;
                Ok(())
            })?;
            fill(txn, reg, &view, None)
        }
        Some(c) => {
            let ch = changed(&*txn, &view)?;
            if ch.is_empty() {
                return Ok(0);
            }
            let b = view.columns[c.bucket].name.clone();
            refreshing(|| {
                crate::dml::delete(
                    txn,
                    reg,
                    name,
                    None,
                    &[],
                    Some(&chosen(&b, &ch)),
                    &[],
                    &[],
                    &[],
                )?;
                Ok(())
            })?;
            let n = fill(txn, reg, &view, Some(&ch))?;
            for k in &ch.keys {
                txn.delete(k)?;
            }
            Ok(n)
        }
    }
}

/// Refreshes every continuous view with changed buckets, each in its own
/// transaction, as the server's maintenance does (and the view's owner
/// would): the views refreshed.
pub fn refresh_all(kv: &Arc<dyn nucleus_kv::Kv>, reg: &Registry) -> Result<u64> {
    let names: Vec<String> = {
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        let mut names = Vec::new();
        for t in catalog::tables(&*txn)? {
            if t.materialized
                .as_ref()
                .is_some_and(|m| m.continuous.is_some())
                && !changed(&*txn, &t)?.is_empty()
            {
                names.push(t.name);
            }
        }
        names
    };
    let mut done = 0;
    // One view's error does not keep the others.
    let mut failed = None;
    for name in names {
        let mut txn = kv.begin(nucleus_kv::TxnOptions::default())?;
        match refresh(txn.as_mut(), reg, &name) {
            Ok(_) => {
                txn.commit()?;
                done += 1;
            }
            // Dropped meanwhile, or a write in its way: the next round.
            Err(e) if matches!(e.code, "42P01" | "42809" | "40001") => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    failed.map_or(Ok(done), Err)
}

// -------------------------------------------------------------- dropping

/// Before table `t` is dropped (`dropped`: all the statement drops): a
/// view leaves its table's lists; a table's views go first with CASCADE,
/// else it is refused.  The views to drop first.
pub(crate) fn on_drop(
    txn: &mut dyn KvTxn,
    t: &Table,
    dropped: &[String],
    cascade: bool,
) -> Result<Vec<String>> {
    if let Some(c) = t.materialized.as_ref().and_then(|m| m.continuous.as_ref())
        && let Some(source) = catalog::get_table(&*txn, &c.source)?
    {
        let mut tables = vec![source.clone()];
        if source.partition_by.is_some() {
            tables.extend(crate::partition::partitions(&*txn, &source)?);
        }
        for mut w in tables {
            w.aggregates.retain(|a| a.view != t.id);
            catalog::update_table(txn, &w)?;
        }
    }
    if t.partition_of.is_some() {
        return Ok(Vec::new());
    }
    let mut first = Vec::new();
    for a in &t.aggregates {
        let Some(view) = crate::changefeed::table_by_id(&*txn, a.view)? else {
            continue;
        };
        if dropped.contains(&view.name) || first.contains(&view.name) {
            continue;
        }
        if !cascade {
            return Err(Error::dependent_objects(format!(
                "cannot drop table {} because other objects depend on it: materialized view {}",
                t.name, view.name
            ))
            .with_hint("DROP MATERIALIZED VIEW first, or DROP TABLE … CASCADE"));
        }
        first.push(view.name);
    }
    Ok(first)
}

/// `DROP MATERIALIZED VIEW`'s names checked: views (those there).
pub(crate) fn views_to_drop(
    txn: &dyn KvTxn,
    names: &[String],
    if_exists: bool,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for name in names {
        match catalog::get_table(txn, name)? {
            None if if_exists => {}
            None => {
                return Err(Error::undefined_table(format!(
                    "materialized view \"{name}\" does not exist"
                )));
            }
            Some(t) if t.materialized.is_none() => return Err(not_a_view(name)),
            Some(_) => out.push(name.clone()),
        }
    }
    Ok(out)
}

// --------------------------------------------------------------- writing

/// `storage` of table `t` — wrapped, where continuous views aggregate
/// `t`, so that its writes note the buckets they change.
pub(crate) fn wrap(t: &Table, storage: Arc<dyn TableStorage>) -> Arc<dyn TableStorage> {
    if t.aggregates.is_empty() {
        return storage;
    }
    Arc::new(Watching {
        inner: storage,
        noted: Mutex::new(HashSet::new()),
    })
}

/// A table's storage that notes the buckets its writes change.
struct Watching {
    inner: Arc<dyn TableStorage>,
    /// The buckets noted by this writer (a statement's): each once.
    noted: Mutex<HashSet<(u32, Vec<u8>)>>,
}

/// An entry's number and time are not kept.
fn keep(_: &mut [u8], _: u64, _: u64) {}

impl Watching {
    fn note(&self, txn: &mut dyn KvTxn, t: &Table, row: &[Value]) -> Result<()> {
        for w in &t.aggregates {
            let Some(at) = row.get(w.time) else {
                continue;
            };
            let b = if at.is_null() {
                Value::Null
            } else {
                let mut args = vec![w.width.clone(), at.clone()];
                args.extend(w.third.clone());
                crate::timeseries::bucket_of(crate::timeseries::Bucket::TimeBucket, &args)?
            };
            let key = crate::encoding::encode_key(&[b]);
            let new = self
                .noted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((w.view, key.clone()));
            if new {
                txn.append(
                    &catalog::index_prefix_of(w.view, CHANGED_HEAD),
                    &catalog::index_prefix_of(w.view, CHANGED_INDEX),
                    &key,
                    keep,
                )?;
            }
        }
        Ok(())
    }
}

impl TableStorage for Watching {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn index_ids(&self, t: &Table) -> Vec<u32> {
        self.inner.index_ids(t)
    }

    fn write(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        key: &[u8],
        row: &Row,
        old: Option<&Row>,
    ) -> Result<()> {
        self.inner.write(txn, t, key, row, old)?;
        self.note(txn, t, row)?;
        if let Some(old) = old {
            self.note(txn, t, old)?;
        }
        Ok(())
    }

    fn insert(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<bool> {
        let stored = self.inner.insert(txn, t, key, row)?;
        if stored {
            self.note(txn, t, row)?;
        }
        Ok(stored)
    }

    fn insert_batch(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        rows: Vec<NewRow>,
        new_keys: bool,
    ) -> Result<Option<usize>> {
        let kept: Vec<Row> = rows.iter().map(|r| r.row.clone()).collect();
        let stopped = self.inner.insert_batch(txn, t, rows, new_keys)?;
        for r in &kept[..stopped.unwrap_or(kept.len())] {
            self.note(txn, t, r)?;
        }
        Ok(stopped)
    }

    fn encode_new(&self, t: &Table, row: &Row) -> Option<Vec<u8>> {
        self.inner.encode_new(t, row)
    }

    fn insert_encoded(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        key: &[u8],
        row: &Row,
        encoded: Vec<u8>,
    ) -> Result<bool> {
        let stored = self.inner.insert_encoded(txn, t, key, row, encoded)?;
        if stored {
            self.note(txn, t, row)?;
        }
        Ok(stored)
    }

    fn remove(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8]) -> Result<()> {
        let mut labels = crate::enums::Labels::default();
        let old = self.inner.get(&*txn, t, key, None, &mut labels)?;
        self.inner.remove(txn, t, key)?;
        if let Some(old) = old {
            self.note(txn, t, &old)?;
        }
        Ok(())
    }

    fn remove_row(&self, txn: &mut dyn KvTxn, t: &Table, key: &[u8], row: &Row) -> Result<()> {
        self.inner.remove_row(txn, t, key, row)?;
        self.note(txn, t, row)
    }

    fn exists(&self, txn: &dyn KvTxn, t: &Table, key: &[u8], validated: bool) -> Result<bool> {
        self.inner.exists(txn, t, key, validated)
    }

    fn premise(&self, txn: &dyn KvTxn, t: &Table, key: &[u8]) -> Result<bool> {
        self.inner.premise(txn, t, key)
    }

    fn get(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        key: &[u8],
        wanted: Option<&[bool]>,
        labels: &mut crate::enums::Labels,
    ) -> Result<Option<Row>> {
        self.inner.get(txn, t, key, wanted, labels)
    }

    fn get_many(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        labels: &mut crate::enums::Labels,
        out: &mut Vec<Option<Row>>,
    ) -> Result<()> {
        self.inner.get_many(txn, t, keys, wanted, labels, out)
    }

    fn rows_at(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        keys: &[Vec<u8>],
        wanted: Option<&[bool]>,
        density: &mut Option<f64>,
        f: &mut dyn FnMut(usize, Row) -> Result<()>,
    ) -> Result<()> {
        self.inner.rows_at(txn, t, keys, wanted, density, f)
    }

    fn rows<'a>(&self, scan: Scan<'a>) -> Result<RowIter<'a>> {
        self.inner.rows(scan)
    }

    fn batches<'a>(&self, scan: Scan<'a>) -> Result<Box<dyn BatchSource + 'a>> {
        self.inner.batches(scan)
    }

    fn samples_in_parts(&self) -> bool {
        self.inner.samples_in_parts()
    }

    fn sample(&self, scan: Scan<'_>, sample: &mut crate::stats::Sample) -> Result<()> {
        self.inner.sample(scan, sample)
    }

    fn split_points(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
        fine: bool,
    ) -> Result<Vec<Vec<u8>>> {
        self.inner.split_points(txn, t, start, end, parts, fine)
    }

    fn after_writes(&self, txn: &mut dyn KvTxn, t: &Table) -> Result<()> {
        self.inner.after_writes(txn, t)
    }

    fn after_failure(&self, t: &Table) {
        self.inner.after_failure(t)
    }

    fn check(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        problems: &mut Vec<String>,
    ) -> Result<Vec<(Vec<u8>, Row)>> {
        self.inner.check(txn, t, problems)
    }
}
