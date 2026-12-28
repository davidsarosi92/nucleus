// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Writes: INSERT, UPDATE, DELETE — constraints and index maintenance.

use std::collections::HashSet;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::ast::{self, SelectItem};
use crate::binder::view_write::{Through, over_row, scope_of};
use crate::binder::{Binder, GivenCte, Scope, ScopeCol, conjunction, conjuncts};
use crate::catalog::{self, Table};
use crate::error::{Error, Result};
use crate::exec::{self, index_key, pk_suffix, row_key_of};
use crate::expr::{Ctx, Env, Expr};
use crate::ext::Registry;
use crate::index_method::{IndexMethod, RowRef};
use crate::optimizer::choose_access;
use crate::parser::parse_expr;
use crate::plan::{Access, Plan};
use crate::privileges::{DELETE, INSERT, Kind, UPDATE};
use crate::triggers::{self, Event, OnTable, Operation};
use crate::types::{DataType, Row, Value};

/// The scope of a table's own columns.
pub fn table_scope(table: &Table) -> Scope {
    table_scope_as(table, None)
}

/// The scope of a table's own columns, the table called `alias` if given
/// (`INSERT INTO t AS a`).
pub fn table_scope_as(table: &Table, alias: Option<&str>) -> Scope {
    let name = alias.unwrap_or(crate::schemas::plain(&table.name));
    Scope {
        cols: table
            .columns
            .iter()
            .map(|c| ScopeCol {
                table: Some(name.to_string()),
                name: c.name.clone(),
                ty: Some(c.ty),
                hidden: false,
                origin: Some((table.name.clone(), c.name.clone())),
                denied: None,
                not_null: !c.nullable,
            })
            .collect(),
        star: Vec::new(),
    }
}

/// An index's expression part (`CREATE INDEX … ((expr))`) bound over
/// `table`'s row: the expression and its type.  It must be immutable — no
/// subquery, parameter, outer reference, function that may vary, or
/// conversion that depends on the session (a time zone's) — and read a
/// column.
pub fn bind_index_expr(
    binder: &mut Binder,
    table: &Table,
    sql: &str,
) -> Result<(Expr, Option<DataType>)> {
    let parsed = parse_expr(sql)?;
    // A multi-valued part (PLAN.md §M15 D5): its array's elements.
    let (x, ty) = match crate::multikey::bind(binder, table, &parsed)? {
        Some((x, ty)) => (x, Some(ty)),
        None => binder.expr(&parsed, &table_scope(table))?,
    };
    if let Some(p) = immutability_problem(&x, table) {
        return Err(Error::invalid_object_definition(format!(
            "an index expression must be immutable; {sql} uses {p}"
        )));
    }
    if x.columns().is_empty() {
        return Err(Error::invalid_object_definition(format!(
            "an index expression must read a column; {sql} reads none"
        )));
    }
    Ok((x, ty))
}

/// A partial index's predicate (`CREATE INDEX … WHERE p`) bound over
/// `table`'s row: a condition, immutable as an index expression is.
pub fn bind_index_predicate(binder: &mut Binder, table: &Table, sql: &str) -> Result<Expr> {
    let x = binder.condition(&parse_expr(sql)?, &table_scope(table))?;
    if x.has_subquery() {
        return Err(Error::feature("cannot use subquery in index predicate"));
    }
    if let Some(p) = immutability_problem(&x, table) {
        return Err(Error::invalid_object_definition(format!(
            "an index predicate must be immutable; {sql} uses {p}"
        )));
    }
    Ok(x)
}

/// What keeps `x` (over a row of `table`) from being immutable — one value
/// for one row whoever computes it: a subquery, a parameter, an outer
/// reference, a function that may vary, or a conversion that depends on
/// the session (a time zone's).  `None`: nothing.
pub fn immutability_problem(x: &Expr, table: &Table) -> Option<String> {
    let mut problem = None;
    x.walk(&mut |e| match e {
        Expr::Subquery(_) | Expr::Param(_) | Expr::Outer { .. } => {
            problem = Some("a subquery, a parameter or an outer reference".to_string());
        }
        Expr::Call(f, _) if f.volatility() != crate::ext::Volatility::Immutable => {
            problem = Some(format!("{}(), which is not immutable", f.name()));
        }
        Expr::Cast(_, DataType::TimestampTz) => {
            problem = Some("a conversion to timestamptz, which depends on the time zone".into());
        }
        Expr::Cast(inner, _)
            if matches!(&**inner, Expr::Column(c) if table.columns[*c].ty == DataType::TimestampTz) =>
        {
            problem = Some("a conversion of a timestamptz, which depends on the time zone".into());
        }
        _ => {}
    });
    problem
}

/// How a table's index entries are made: per B-tree index, per column,
/// the column's value or (a column indexed in a taught ordering) its
/// mapping, bound once; an index of a registered method
/// ([`crate::index_method`]) keeps itself, told each change ([`keep`](Self::keep)).
pub struct IndexKeys {
    maps: Vec<Vec<Option<Expr>>>,
    /// Per index, a partial one's predicate.
    when: Vec<Option<Expr>>,
    /// Per index, the last column it reads: an index reading past a row's
    /// end has no entry for it (a shadow index, `crate::retype`, of a row
    /// without its hidden value).
    last: Vec<usize>,
    /// The B-tree indexes' positions.
    btrees: Vec<usize>,
    /// Per index, its multi-valued part's position (PLAN.md §M15 D5): an
    /// entry per value of it.
    multi: Vec<Option<usize>>,
    /// The other indexes' positions and methods.
    methods: Vec<(usize, Arc<dyn IndexMethod>)>,
}

impl IndexKeys {
    /// Binds the mappings of `table`'s indexes.
    pub fn new(txn: &dyn KvTxn, reg: &Registry, table: &Table) -> Result<Self> {
        let mut binder = Binder::new(txn, reg);
        let mut maps = Vec::with_capacity(table.indexes.len());
        let last = table
            .indexes
            .iter()
            .map(|ix| ix.columns.iter().copied().max().unwrap_or(0))
            .collect();
        let (mut btrees, mut methods) = (Vec::new(), Vec::new());
        for (i, ix) in table.indexes.iter().enumerate() {
            match crate::index_method::of(ix)? {
                Some(m) => methods.push((i, m)),
                None => btrees.push(i),
            }
            let mut per = Vec::with_capacity(ix.columns.len());
            for ((&c, o), e) in ix.columns.iter().zip(&ix.orderings).zip(&ix.exprs) {
                if let Some(e) = e {
                    per.push(Some(bind_index_expr(&mut binder, table, &e.sql)?.0));
                    continue;
                }
                per.push(match o {
                    None => None,
                    Some(name) => match binder.ordering(Some(table.columns[c].ty), name)? {
                        crate::binder::OrderingUse::Native => None,
                        crate::binder::OrderingUse::Mapped { mapping, .. } => {
                            Some(crate::binder::apply(&mapping, &Expr::Column(c)))
                        }
                    },
                });
            }
            maps.push(per);
        }
        let when = table
            .indexes
            .iter()
            .map(|ix| match &ix.predicate {
                None => Ok(None),
                Some(p) => bind_index_predicate(&mut binder, table, &p.sql).map(Some),
            })
            .collect::<Result<_>>()?;
        let multi = maps
            .iter()
            .map(|per| {
                per.iter()
                    .position(|m| m.as_ref().is_some_and(|m| crate::multikey::of(m).is_some()))
            })
            .collect();
        Ok(Self {
            maps,
            when,
            last,
            btrees,
            multi,
            methods,
        })
    }

    /// The B-tree indexes' positions in the table's list.
    pub fn btrees(&self) -> &[usize] {
        &self.btrees
    }

    /// Whether some index is a registered method's.
    pub fn has_methods(&self) -> bool {
        !self.methods.is_empty()
    }

    /// Tells every registered method's index of a change to a row: `old`
    /// as it was (`None`: inserted), `new` as it is (`None`: deleted).
    pub fn keep(
        &self,
        txn: &mut dyn KvTxn,
        t: &Table,
        old: Option<RowRef>,
        new: Option<RowRef>,
    ) -> Result<()> {
        for (i, m) in &self.methods {
            m.write(txn, t, *i, old, new)?;
        }
        Ok(())
    }

    /// Whether index `i` has a multi-valued part: entries per value.
    pub fn is_multi(&self, i: usize) -> bool {
        self.multi[i].is_some()
    }

    /// Every B-tree entry of `row` (primary key bytes `pk`): the index's
    /// position, the key and whether it takes part in uniqueness — one
    /// an index, or (a multi-valued one) one per distinct value.
    pub fn entries(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        row: &Row,
        pk: &[u8],
    ) -> Result<Vec<(usize, Vec<u8>, bool)>> {
        // Mappings are immutable: they need nothing of the session.
        static NONE: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
        let ctx = Ctx::new(txn, NONE.get_or_init(Registry::empty), &[]);
        let env = Env {
            row,
            outer: None,
            ctx: &ctx,
        };
        let mut out = Vec::with_capacity(self.btrees.len());
        for &i in self.btrees.iter().filter(|&&i| self.last[i] < row.len()) {
            for (k, unique) in self.entry_in(&env, t, row, pk, i)? {
                out.push((i, k, unique));
            }
        }
        Ok(out)
    }

    /// Index `i`'s entries of `row` alone ([`entries`](Self::entries)'
    /// of index `i`; one but a multi-valued index's): what an index build
    /// needs, not every index's.
    pub fn entry(
        &self,
        txn: &dyn KvTxn,
        t: &Table,
        row: &Row,
        pk: &[u8],
        i: usize,
    ) -> Result<Vec<(Vec<u8>, bool)>> {
        static NONE: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
        let ctx = Ctx::new(txn, NONE.get_or_init(Registry::empty), &[]);
        let env = Env {
            row,
            outer: None,
            ctx: &ctx,
        };
        self.entry_in(&env, t, row, pk, i)
    }

    fn entry_in(
        &self,
        env: &Env,
        t: &Table,
        row: &Row,
        pk: &[u8],
        i: usize,
    ) -> Result<Vec<(Vec<u8>, bool)>> {
        // A partial index: nothing of a row its predicate leaves out (whose
        // key expressions are not evaluated either).
        if let Some(p) = &self.when[i]
            && !p.holds(env)?
        {
            return Ok(Vec::new());
        }
        let maps = &self.maps[i];
        let mut vals = Vec::with_capacity(maps.len());
        let mut each = None;
        for (j, (&c, m)) in t.indexes[i].columns.iter().zip(maps).enumerate() {
            vals.push(match m {
                None => row[c].clone(),
                Some(e) if self.multi[i] == Some(j) => {
                    let (part, array) = crate::multikey::of(e).expect("a multi-valued part");
                    each = Some(part.values_marked(&array.eval(env)?)?);
                    Value::Null
                }
                Some(e) => e.eval(env)?,
            });
        }
        let (Some(j), Some(values)) = (self.multi[i], each) else {
            return Ok(vec![index_key(t, i, vals, pk)]);
        };
        // A value once, marked where any of its elements is regular
        // (gh #22).
        let mut keyed: Vec<((Vec<u8>, bool), bool)> = values
            .into_iter()
            .map(|(v, regular)| {
                let mut vals = vals.clone();
                vals[j] = v;
                (index_key(t, i, vals, pk), regular)
            })
            .collect();
        keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut out: Vec<(Vec<u8>, bool)> = Vec::with_capacity(keyed.len());
        let mut marked = Vec::with_capacity(keyed.len());
        for (k, regular) in keyed {
            if out.last() == Some(&k) {
                *marked.last_mut().expect("its mark") |= regular;
            } else {
                out.push(k);
                marked.push(regular);
            }
        }
        for ((k, unique), m) in out.iter_mut().zip(marked) {
            if m && !*unique {
                k.push(crate::multikey::MARK);
            }
        }
        Ok(out)
    }
}

/// Index entries gathered for a build (PLAN.md §M14.20 W2) — of a new
/// index, or of every index of a table whose rows are rewritten — then
/// written in key order: sorted in memory up to the statement's
/// `work_mem` (shared by the indexes built at once), past it as sorted
/// runs in scratch space merged.  In key order the writes are appends —
/// the write set keeps them as a sorted vector and its spills append to
/// the tree, which packs its leaves full (as PostgreSQL's `nbtsort` builds
/// a B-tree from a sorted run) —, and a unique index's duplicates are
/// neighbours, found without a look at the tree.
pub struct IndexBuild {
    indexes: Vec<usize>,
    sorters: Vec<EntrySorter>,
}

impl IndexBuild {
    /// A build of the indexes `indexes` (positions in the table's list).
    pub fn new(indexes: Vec<usize>) -> Self {
        let budget = crate::budget::work_mem() / indexes.len().max(1);
        let sorters = indexes.iter().map(|_| EntrySorter::new(budget)).collect();
        Self { indexes, sorters }
    }

    /// The entries of `row` (primary key bytes `pk`) in each index built.
    pub fn add(
        &mut self,
        keys: &IndexKeys,
        txn: &dyn KvTxn,
        t: &Table,
        row: &Row,
        pk: &[u8],
    ) -> Result<()> {
        for (s, &i) in self.sorters.iter_mut().zip(&self.indexes) {
            for (k, unique) in keys.entry(txn, t, row, pk, i)? {
                s.entries.push(&k, pk, unique);
            }
            s.spill_past_budget()?;
        }
        Ok(())
    }

    /// Entries of the `n`-th index built, made elsewhere (on a worker).
    fn extend(&mut self, n: usize, entries: Entries) -> Result<()> {
        self.sorters[n].entries.append(entries);
        self.sorters[n].spill_past_budget()
    }

    /// Writes every index's entries in key order; a unique index's
    /// duplicate is `duplicate(index name)`.
    pub fn write(
        self,
        txn: &mut dyn KvTxn,
        t: &Table,
        duplicate: &dyn Fn(&str) -> Error,
    ) -> Result<()> {
        for (mut s, i) in self.sorters.into_iter().zip(self.indexes) {
            let mut last_unique: Option<Vec<u8>> = None;
            let mut put = |k: &[u8], pk: &[u8], unique: bool| -> Result<()> {
                if unique {
                    if last_unique.as_deref() == Some(k) {
                        return Err(duplicate(&t.indexes[i].name));
                    }
                    let last = last_unique.get_or_insert_with(Vec::new);
                    last.clear();
                    last.extend_from_slice(k);
                }
                Ok(txn.put(k, pk)?)
            };
            if crate::budget::workers() < 2 || !s.many() {
                s.each(&mut put)?;
                continue;
            }
            // Many: the entries merged (or read in order) on a thread of
            // their own, handed over in blocks, while this one writes the
            // blocks before (issue #9: the merge and the writes were a
            // quarter and half of a large build, one after the other).
            s.prepare()?;
            let (tx, rx) = std::sync::mpsc::sync_channel::<EntryBlock>(2);
            std::thread::scope(|sc| -> Result<()> {
                let merger = sc.spawn(move || -> Result<()> {
                    let mut block = EntryBlock::default();
                    s.each(&mut |k, pk, unique| {
                        block.push(k, pk, unique);
                        if block.bytes.len() >= ENTRY_BLOCK_BYTES {
                            tx.send(std::mem::take(&mut block))
                                .map_err(|_| Error::internal("an index build's writer stopped"))?;
                        }
                        Ok(())
                    })?;
                    if !block.lens.is_empty() {
                        let _ = tx.send(block);
                    }
                    Ok(())
                });
                let mut written = Ok(());
                for block in &rx {
                    written = block.each(&mut put);
                    if written.is_err() {
                        break;
                    }
                }
                // A writer's error first: the merger, cut off, stops with
                // one of its own.
                drop(rx);
                let merged = merger
                    .join()
                    .unwrap_or(Err(Error::internal("an index build's merge panicked")));
                written.and(merged)
            })?;
        }
        Ok(())
    }
}

/// Entries a worker lays out as run records at once ([`EntrySorter::spill`]).
const SPILL_ROUND: usize = 1 << 15;

/// Entries an index build's merge hands its writer at once.
const ENTRY_BLOCK_BYTES: usize = 1 << 20;

/// Entries past which an index build in memory merges apart from its
/// writes.
const PIPELINE_ENTRIES: usize = 1 << 16;

/// Index entries in order, handed from a build's merge to its writer:
/// keys and primary keys side by side, each entry's lengths and flag.
#[derive(Default)]
struct EntryBlock {
    bytes: Vec<u8>,
    lens: Vec<(u32, u32, bool)>,
}

impl EntryBlock {
    fn push(&mut self, k: &[u8], pk: &[u8], unique: bool) {
        self.bytes.extend_from_slice(k);
        self.bytes.extend_from_slice(pk);
        self.lens.push((k.len() as u32, pk.len() as u32, unique));
    }

    fn each(&self, f: &mut dyn FnMut(&[u8], &[u8], bool) -> Result<()>) -> Result<()> {
        let mut at = 0;
        for &(k, pk, unique) in &self.lens {
            let (k, pk) = (k as usize, pk as usize);
            f(
                &self.bytes[at..at + k],
                &self.bytes[at + k..at + k + pk],
                unique,
            )?;
            at += k + pk;
        }
        Ok(())
    }
}

/// Index entries in one buffer — keys and primary keys side by side, no
/// allocation of their own — and, per entry, its place and its key's first
/// sixteen bytes past the index's prefix as a number: most comparisons of
/// a sort end there, without a look at the bytes (PostgreSQL's abbreviated
/// keys, the normalized key prefix of DuckDB's sort).  The entries are one
/// index's, so they share its prefix ([`SHARED`]), which orders nothing:
/// abbreviated from the key's start, every key had the same number, and
/// every comparison went on to the bytes (issue #9).  Sixteen bytes, not
/// eight: an integer's key is a tag and eight bytes whose first ones are
/// zeros, so eight held a small number's tag and zeros.
#[derive(Default)]
struct Entries {
    bytes: Vec<u8>,
    items: Vec<Item>,
}

/// An entry: 32 bytes (the uniqueness flag in the primary key's length).
#[derive(Clone, Copy)]
struct Item {
    /// The key's first sixteen bytes past [`SHARED`], big-endian, zeros
    /// past its end.
    prefix: u128,
    /// Where the key starts in the buffer, the primary key right after.
    at: usize,
    key: u32,
    /// The primary key's length, and [`UNIQUE`] for a unique entry.
    pk: u32,
}

const UNIQUE: u32 = 1 << 31;

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Item>() == 32);

impl Item {
    fn key_len(&self) -> usize {
        self.key as usize
    }

    fn pk_len(&self) -> usize {
        (self.pk & !UNIQUE) as usize
    }

    fn unique(&self) -> bool {
        self.pk & UNIQUE != 0
    }
}

impl Entries {
    fn push(&mut self, k: &[u8], pk: &[u8], unique: bool) {
        debug_assert!(self.items.first().is_none_or(|f| {
            let first = key_in(&self.bytes, f);
            first[..SHARED.min(first.len())] == k[..SHARED.min(k.len())]
        }));
        let rest = &k[SHARED.min(k.len())..];
        let mut prefix = [0u8; 16];
        let n = rest.len().min(16);
        prefix[..n].copy_from_slice(&rest[..n]);
        // Keys and primary keys are a few kilobytes at most (the store's
        // limit, checked when they are written): far below 2 GiB.
        let len = |n: usize| {
            u32::try_from(n)
                .ok()
                .filter(|&n| n < UNIQUE)
                .expect("an index key below 2 GiB")
        };
        self.items.push(Item {
            prefix: u128::from_be_bytes(prefix),
            at: self.bytes.len(),
            key: len(k.len()),
            pk: len(pk.len()) | if unique { UNIQUE } else { 0 },
        });
        self.bytes.extend_from_slice(k);
        self.bytes.extend_from_slice(pk);
    }

    fn append(&mut self, other: Entries) {
        if self.items.is_empty() {
            *self = other;
            return;
        }
        let shift = self.bytes.len();
        self.bytes.extend_from_slice(&other.bytes);
        self.items.extend(other.items.into_iter().map(|it| Item {
            at: it.at + shift,
            ..it
        }));
    }

    /// The memory held.
    fn size(&self) -> usize {
        self.bytes.len() + self.items.len() * std::mem::size_of::<Item>()
    }

    fn key(&self, it: &Item) -> &[u8] {
        key_in(&self.bytes, it)
    }

    fn pk(&self, it: &Item) -> &[u8] {
        let from = it.at + it.key_len();
        &self.bytes[from..from + it.pk_len()]
    }

    /// Sorts the entries by key, on the statement's threads: a sample
    /// sort — the entries dealt into as many buckets as threads by ranges
    /// of their abbreviated keys (the ranges' bounds picked from a sample),
    /// each bucket sorted on a thread of its own, the buckets in order one
    /// after another.  No merge after: it was a k-way merge of sorted parts
    /// on one thread, most of the sort's time (issue #9).  Equal
    /// abbreviations fall in one bucket; a bucket of most of the entries
    /// (few distinct ones) is sorted on one thread, as a part was.
    fn sort(&mut self) {
        self.sort_on(crate::budget::workers());
    }

    /// [`sort`](Self::sort) on `threads` threads.
    fn sort_on(&mut self, threads: usize) {
        let bytes = &self.bytes;
        let items = &mut self.items;
        let n = items.len();
        let parts = threads.min(n / SORT_CHUNK);
        if parts <= 1 {
            items.sort_unstable_by(|a, b| cmp_in(bytes, a, b));
            return;
        }
        // The buckets' bounds: of a sample spread over the entries.
        let step = (n / (parts * 64)).max(1);
        let mut sample: Vec<u128> = items.iter().step_by(step).map(|it| it.prefix).collect();
        sample.sort_unstable();
        let mut bounds: Vec<u128> = (1..parts)
            .map(|i| sample[i * sample.len() / parts])
            .collect();
        bounds.dedup();
        let buckets = bounds.len() + 1;
        let bucket = |p: u128| bounds.partition_point(|&b| b <= p);
        // Each chunk's entries dealt into buckets, on threads.
        let chunk = n.div_ceil(parts);
        let dealt: Vec<Vec<Vec<Item>>> = std::thread::scope(|sc| {
            let hands: Vec<_> = items
                .chunks(chunk)
                .map(|part| {
                    sc.spawn(move || {
                        let mut out: Vec<Vec<Item>> = (0..buckets).map(|_| Vec::new()).collect();
                        for it in part {
                            out[bucket(it.prefix)].push(*it);
                        }
                        out
                    })
                })
                .collect();
            hands
                .into_iter()
                .map(|h| h.join().expect("a sort thread"))
                .collect()
        });
        // Each bucket gathered into its place and sorted, on threads.
        std::thread::scope(|sc| {
            let mut rest: &mut [Item] = items;
            for b in 0..buckets {
                let len: usize = dealt.iter().map(|d| d[b].len()).sum();
                let (here, tail) = std::mem::take(&mut rest).split_at_mut(len);
                rest = tail;
                let dealt = &dealt;
                sc.spawn(move || {
                    let mut at = 0;
                    for d in dealt {
                        here[at..at + d[b].len()].copy_from_slice(&d[b]);
                        at += d[b].len();
                    }
                    here.sort_unstable_by(|a, b| cmp_in(bytes, a, b));
                });
            }
        });
    }
}

/// The bytes every key of one index's entries begins with: the index's
/// prefix ([`crate::catalog::INDEX_PREFIX_LEN`]).
const SHARED: usize = crate::catalog::INDEX_PREFIX_LEN;

fn key_in<'a>(bytes: &'a [u8], it: &Item) -> &'a [u8] {
    &bytes[it.at..it.at + it.key_len()]
}

/// Entries' order: by the keys' first bytes past the shared prefix as
/// numbers, the bytes past them only where those are equal.
fn cmp_in(bytes: &[u8], a: &Item, b: &Item) -> std::cmp::Ordering {
    a.prefix.cmp(&b.prefix).then_with(|| {
        let (a, b) = (key_in(bytes, a), key_in(bytes, b));
        a[SHARED.min(a.len())..].cmp(&b[SHARED.min(b.len())..])
    })
}

/// A k-way merge of `n` sorted sources: `live(i)` whether source `i` has
/// an entry, `less(i, j)` whether its entry comes before `j`'s, `take(i)`
/// consumes its entry (and moves to its next) — a binary heap of the
/// sources, the entries where they are.
fn merge(
    n: usize,
    mut live: impl FnMut(usize) -> bool,
    mut less: impl FnMut(usize, usize) -> bool,
    mut take: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    let mut heap: Vec<usize> = (0..n).filter(|&i| live(i)).collect();
    let sift = |heap: &mut Vec<usize>, less: &mut dyn FnMut(usize, usize) -> bool, mut i: usize| loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut m = i;
        if l < heap.len() && less(heap[l], heap[m]) {
            m = l;
        }
        if r < heap.len() && less(heap[r], heap[m]) {
            m = r;
        }
        if m == i {
            break;
        }
        heap.swap(i, m);
        i = m;
    };
    for i in (0..heap.len() / 2).rev() {
        sift(&mut heap, &mut less, i);
    }
    while let Some(&top) = heap.first() {
        take(top)?;
        if !live(top) {
            let last = heap.pop().expect("a source");
            if heap.is_empty() {
                break;
            }
            heap[0] = last;
        }
        sift(&mut heap, &mut less, 0);
    }
    Ok(())
}

/// Entries a sort thread takes at least (fewer are sorted on one).
const SORT_CHUNK: usize = 1 << 16;

/// One index's entries in key order (bytewise, as the tree orders them),
/// in bounded memory.
struct EntrySorter {
    budget: usize,
    entries: Entries,
    runs: Vec<Arc<crate::spill::Sealed>>,
    /// The entries in memory sorted already ([`prepare`](Self::prepare)).
    sorted: bool,
}

impl EntrySorter {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            entries: Entries::default(),
            runs: Vec::new(),
            sorted: false,
        }
    }

    /// What [`each`](Self::each) does before it hands out the first
    /// entry — the entries in memory sorted, or spilled as the last run —
    /// done here, on the statement's thread, whose workers the sort
    /// shares them out to.
    fn prepare(&mut self) -> Result<()> {
        if self.runs.is_empty() {
            if !self.sorted {
                self.entries.sort();
                self.sorted = true;
            }
        } else if !self.entries.items.is_empty() {
            self.spill()?;
        }
        Ok(())
    }

    /// Entries it holds, in memory or spilled (about).
    fn many(&self) -> bool {
        !self.runs.is_empty() || self.entries.items.len() >= PIPELINE_ENTRIES
    }

    fn spill_past_budget(&mut self) -> Result<()> {
        if self.entries.size() > self.budget {
            self.spill()?;
        }
        Ok(())
    }

    /// The entries, sorted, as a run in scratch space: records of key
    /// length, key, primary key and the uniqueness flag.
    fn spill(&mut self) -> Result<()> {
        let mut e = std::mem::take(&mut self.entries);
        e.sort();
        let mut run = crate::spill::Run::new()?;
        // The records laid out on the statement's workers, a run of
        // entries each, then written in order (issue #9: laid out on one
        // thread, between the scan's rounds, a quarter of a large build).
        let record = |out: &mut Vec<u8>, it: &Item| {
            let (k, pk) = (e.key(it), e.pk(it));
            out.extend_from_slice(&((4 + k.len() + pk.len() + 1) as u32).to_le_bytes());
            out.extend_from_slice(&it.key.to_le_bytes());
            out.extend_from_slice(k);
            out.extend_from_slice(pk);
            out.push(u8::from(it.unique()));
        };
        let lay = |items: &[Item]| {
            let mut out =
                Vec::with_capacity(items.iter().map(|it| 9 + it.key_len() + it.pk_len()).sum());
            for it in items {
                record(&mut out, it);
            }
            out
        };
        let workers = crate::budget::workers();
        if workers < 2 || e.items.len() < PIPELINE_ENTRIES {
            for it in &e.items {
                run.push_record(&[
                    &it.key.to_le_bytes(),
                    e.key(it),
                    e.pk(it),
                    &[u8::from(it.unique())],
                ])?;
            }
        } else {
            // A round at a time: a few MiB a worker laid out at once.
            for round in e.items.chunks(workers * SPILL_ROUND) {
                let laid: Vec<Option<Vec<u8>>> = std::thread::scope(|sc| {
                    let handles: Vec<_> = round
                        .chunks(SPILL_ROUND)
                        .map(|items| sc.spawn(move || lay(items)))
                        .collect();
                    handles.into_iter().map(|h| h.join().ok()).collect()
                });
                for (bytes, items) in laid.into_iter().zip(round.chunks(SPILL_ROUND)) {
                    let bytes = bytes
                        .ok_or_else(|| Error::internal("an index build's spill worker panicked"))?;
                    run.push_records(&bytes, items.len() as u64)?;
                }
            }
        }
        self.runs.push(run.seal()?);
        Ok(())
    }

    /// Calls `f(key, primary key, unique)` for every entry in key order
    /// (equal keys in no particular order: only a unique index has any, and
    /// they are an error).
    fn each(mut self, f: &mut dyn FnMut(&[u8], &[u8], bool) -> Result<()>) -> Result<()> {
        if self.runs.is_empty() {
            if !self.sorted {
                self.entries.sort();
            }
            let e = &self.entries;
            return e
                .items
                .iter()
                .try_for_each(|it| f(e.key(it), e.pk(it), it.unique()));
        }
        if !self.entries.items.is_empty() {
            self.spill()?;
        }
        // Each run's next record, copied (into a buffer of its own, reused)
        // out of the run's block.
        let mut runs: Vec<crate::spill::RunIter> =
            self.runs.iter().map(crate::spill::Sealed::iter).collect();
        let mut heads: Vec<Option<Vec<u8>>> = vec![None; runs.len()];
        let bad = || Error::internal("a malformed index entry in scratch space");
        let advance = |run: &mut crate::spill::RunIter, head: &mut Option<Vec<u8>>| -> Result<()> {
            match run.next_record()? {
                Some(rec) => {
                    let buf = head.get_or_insert_with(Vec::new);
                    buf.clear();
                    buf.extend_from_slice(rec);
                }
                None => *head = None,
            }
            Ok(())
        };
        let split = |rec: &[u8]| -> Result<(usize, usize)> {
            let n = u32::from_le_bytes(rec.get(..4).ok_or_else(bad)?.try_into().unwrap()) as usize;
            if rec.len() < 5 + n {
                return Err(bad());
            }
            Ok((4 + n, rec.len() - 1))
        };
        for (run, head) in runs.iter_mut().zip(&mut heads) {
            advance(run, head)?;
        }
        let heads = std::cell::RefCell::new(heads);
        merge(
            runs.len(),
            |i| heads.borrow()[i].is_some(),
            |a, b| {
                let h = heads.borrow();
                let key = |i: usize| {
                    let rec = h[i].as_deref().unwrap_or(&[]);
                    split(rec).map_or(&rec[..0], |(k, _)| &rec[4..k])
                };
                key(a) < key(b)
            },
            |i| {
                let mut h = heads.borrow_mut();
                let rec = h[i].as_deref().ok_or_else(bad)?;
                let (k, end) = split(rec)?;
                f(&rec[4..k], &rec[k..end], rec[end] != 0)?;
                advance(&mut runs[i], &mut h[i])
            },
        )
    }
}

/// What a table's writer binds of the table's definition, kept for the
/// session's next statements while the catalog holds
/// ([`crate::catalog_cache`]; PLAN.md §M14.15: bound per statement, the
/// `CHECK`s parsed and bound again cost a single-row `INSERT` 6 µs).
struct Bound {
    /// The definition bound (an entry serves this one only).
    table: Table,
    checks: Vec<(String, Expr)>,
    /// The columns of a domain, and what their values must hold.
    domains: Vec<(usize, crate::usertypes::Held)>,
    defaults: Vec<Option<Expr>>,
    /// The stored generated columns and their expressions, in order.
    generated: Vec<(usize, Expr)>,
    /// The embedding columns and the columns their texts are made of.
    embeddings: Vec<(usize, Vec<usize>)>,
    /// A collection's document column and the document as written, given
    /// an `_id` where it has none ([`crate::collection::FILL`]).
    fill: Option<(usize, Expr)>,
    keys: Arc<IndexKeys>,
}

impl Bound {
    /// Binds `table`'s `CHECK`, `DEFAULT` and generated expressions and
    /// its indexes' mappings (on `view`, a column's type being changed).
    fn new(txn: &dyn KvTxn, reg: &Registry, table: &Table, view: &Table) -> Result<Self> {
        let scope = table_scope(table);
        let mut binder = Binder::new(txn, reg);
        let mut checks = Vec::new();
        for (name, text) in &table.checks {
            checks.push((name.clone(), binder.condition(&parse_expr(text)?, &scope)?));
        }
        // A check being validated (`crate::validating`): obeyed already.
        for v in &table.validating {
            if let crate::catalog::Validating::Check { name, text } = v {
                checks.push((name.clone(), binder.condition(&parse_expr(text)?, &scope)?));
            }
        }
        let empty = Scope::default();
        let mut defaults = Vec::new();
        let mut domains = Vec::new();
        for (i, c) in table.columns.iter().enumerate() {
            if let Some(d) = &c.domain {
                let held = crate::usertypes::Held::of(txn, reg, d)?;
                if !held.is_free() {
                    domains.push((i, held));
                }
            }
            defaults.push(match &default_text(txn, c)? {
                None => None,
                Some(text) => Some(binder.expr(&parse_expr(text)?, &empty)?.0),
            });
        }
        let mut generated = Vec::new();
        let mut embeddings = Vec::new();
        for (c, col) in table.columns.iter().enumerate() {
            match &col.generated {
                Some(ast::Generated::Stored(text)) => {
                    generated.push((c, binder.expr(&parse_expr(text)?, &scope)?.0));
                }
                Some(ast::Generated::Embedding { source, .. }) => {
                    let e = binder.expr(&parse_expr(source)?, &scope)?.0;
                    let mut reads = e.columns();
                    reads.sort_unstable();
                    reads.dedup();
                    embeddings.push((c, reads));
                }
                None => {}
            }
        }
        let fill = match (table.collection, table.column(crate::collection::DOC)) {
            (true, Some(c)) => Some((
                c,
                binder
                    .expr(&parse_expr(crate::collection::FILL)?, &scope)?
                    .0,
            )),
            _ => None,
        };
        Ok(Self {
            table: table.clone(),
            checks,
            domains,
            defaults,
            generated,
            embeddings,
            fill,
            keys: Arc::new(IndexKeys::new(txn, reg, view)?),
        })
    }
}

/// What writes to one table need, bound once per statement (what does
/// not change while the catalog holds, once per session: [`Bound`]).
pub struct Writer {
    /// The table.
    pub table: Table,
    parts: Arc<Bound>,
    /// Its chunk tables, kept current with its texts (§M14.22 E7), and
    /// the registry their writes need.
    chunked: Vec<crate::chunk_tables::Chunked>,
    registry: Option<Box<Registry>>,
    /// Its index entries.
    pub keys: Arc<IndexKeys>,
    /// How its rows are stored.
    pub storage: std::sync::Arc<dyn crate::storage::TableStorage>,
    /// A partitioned table: how, and its partitions' writers (rows go to
    /// them).
    partitions: Option<(crate::partition::Spec, Vec<Writer>)>,
    /// A column's type being changed (`crate::retype`): what its writes
    /// keep beside their own.
    shadow: Option<crate::retype::Shadow>,
    /// Indexes being built online (`crate::online_index`): the table with
    /// them among its indexes, whose entries its writes keep.
    building: Option<Table>,
    /// The triggers of its rows ([`crate::triggers`]).
    pub(crate) triggers: Option<Arc<OnTable>>,
    /// A partition: the key a row must have — its partitioning, its bound,
    /// and (a default partition) its siblings' bounds.
    bound: Option<(
        crate::partition::Spec,
        crate::partition::PartBound,
        Vec<crate::partition::PartBound>,
    )>,
}

impl Writer {
    /// Binds the table's `CHECK` and `DEFAULT` expressions.
    pub fn new(txn: &dyn KvTxn, reg: &Registry, table: Table) -> Result<Self> {
        let shadow = crate::retype::Shadow::of(txn, reg, &table)?;
        let building =
            (shadow.is_none() && !table.building.is_empty()).then(|| table.with_building());
        let parts = match &shadow {
            // A column's type being changed: bound afresh (its view is
            // the conversion's state, not the definition's alone).
            Some(s) => Arc::new(Bound::new(txn, reg, &table, &s.view)?),
            None => crate::catalog_cache::memo_fitting(
                txn,
                crate::catalog_cache::Part::Writer,
                &table.name,
                |b: &Arc<Bound>| b.table == table,
                || Bound::new(txn, reg, &table, building.as_ref().unwrap_or(&table)).map(Arc::new),
            )?,
        };
        let keys = Arc::clone(&parts.keys);
        let storage = crate::matview::wrap(
            &table,
            crate::changefeed::wrap(&table, crate::storage::of(&table)?),
        );
        catalog::validate_table(txn, &table.name)?;
        let chunked = if table.referenced_by.is_empty() {
            Vec::new()
        } else {
            crate::chunk_tables::of(txn, reg, &table)?
        };
        let registry = (!chunked.is_empty()).then(|| Box::new(reg.clone()));
        let partitions = match &table.partition_by {
            None => None,
            Some(spec) => Some((
                spec.clone(),
                crate::partition::partitions(txn, &table)?
                    .into_iter()
                    .map(|p| Writer::new(txn, reg, p))
                    .collect::<Result<_>>()?,
            )),
        };
        let bound = match &table.partition_of {
            None => None,
            Some((parent, b)) => {
                let parent = catalog::table(txn, parent)?;
                let spec = parent
                    .partition_by
                    .clone()
                    .ok_or_else(|| Error::internal("a partition of a table not partitioned"))?;
                let others = crate::partition::partitions(txn, &parent)?
                    .into_iter()
                    .filter(|p| p.name != table.name)
                    .filter_map(|p| p.partition_of.map(|(_, b)| b))
                    .collect();
                Some((spec, b.clone(), others))
            }
        };
        Ok(Self {
            triggers: triggers::on(txn, reg, &table)?,
            table,
            parts,
            chunked,
            registry,
            keys,
            storage,
            partitions,
            shadow,
            building,
            bound,
        })
    }

    /// What [`Writer::new`] asks of each transaction that writes: the
    /// definitions it was made of are still so at its commit.
    fn validated(&self, txn: &dyn KvTxn) -> Result<()> {
        catalog::validate_table(txn, &self.table.name)?;
        let parts = self.partitions.iter().flat_map(|(_, parts)| parts);
        parts.into_iter().try_for_each(|p| p.validated(txn))
    }

    /// The writers its rows go to: its partitions', or itself.
    pub(crate) fn parts(&self) -> &[Writer] {
        match &self.partitions {
            Some((_, parts)) => parts,
            None => std::slice::from_ref(self),
        }
    }

    /// Whether a trigger runs before a row's `event`: then the row is made
    /// whole ([`Finish`]) as it is written, not as it is read.
    pub(crate) fn before(&self, event: Event) -> bool {
        let one = |w: &Writer| w.triggers.as_ref().is_some_and(|t| t.before(event));
        self.parts().iter().any(one) && triggers::asked()
    }

    /// How many rows are written at once, those triggers run.
    pub(crate) fn together(&self) -> usize {
        let one = |w: &Writer| w.triggers.as_ref().map_or(CHUNK, |t| t.together());
        self.parts().iter().map(one).min().unwrap_or(CHUNK)
    }

    /// The table as its rows are written: during a column's type change
    /// (`crate::retype`), with the hidden value's column and the shadow
    /// indexes; while indexes are built online, with them.
    pub fn write_table(&self) -> &Table {
        match (&self.shadow, &self.building) {
            (Some(s), _) => &s.view,
            (None, Some(b)) => b,
            (None, None) => &self.table,
        }
    }

    /// A new or changed row made whole: a collection's document given an
    /// `_id` where it has none, its stored generated columns computed
    /// (from the row's other columns), then [`validate`](Self::validate)d.
    pub fn complete(&self, row: &mut Row, ctx: &Ctx) -> Result<()> {
        if let Some((c, e)) = &self.parts.fill {
            // Not an object: refused by its check, before its `_id` (none)
            // is missing.
            if !row[*c].is_null()
                && !matches!(
                    crate::json::form::root(crate::json::bytes(&row[*c])?)?,
                    crate::json::form::Node::Object(_)
                )
            {
                return Err(Error::check_violation(format!(
                    "new row for relation \"{}\" violates check constraint \"doc_object\"",
                    self.table.name
                )));
            }
            let v = e.eval(&Env {
                row,
                outer: None,
                ctx,
            })?;
            row[*c] = v;
        }
        for (c, e) in &self.parts.generated {
            let v = e.eval(&Env {
                row,
                outer: None,
                ctx,
            })?;
            row[*c] = assign(ctx.txn, v, &self.table, *c)?;
        }
        self.validate(row, ctx)?;
        if let Some(s) = &self.shadow {
            s.fill(row, ctx)?;
        }
        Ok(())
    }

    /// The default value of column `c`.
    pub fn default_of(&self, c: usize, ctx: &Ctx) -> Result<Value> {
        match &self.parts.defaults[c] {
            None => Ok(Value::Null),
            Some(e) => assign(
                ctx.txn,
                e.eval(&Env {
                    row: &[],
                    outer: None,
                    ctx,
                })?,
                &self.table,
                c,
            ),
        }
    }

    /// Checks column `c`'s default as DDL does: evaluated, unless it is
    /// volatile — bound only, as a `nextval` would spend a value.
    pub fn check_default(&self, c: usize, ctx: &Ctx) -> Result<()> {
        if self.volatile_default(c) {
            return Ok(());
        }
        self.default_of(c, ctx).map(|_| ())
    }

    /// Whether column `c`'s default calls a volatile function.
    pub fn volatile_default(&self, c: usize) -> bool {
        let mut volatile = false;
        if let Some(e) = &self.parts.defaults[c] {
            e.walk(&mut |x| {
                if let Expr::Call(f, _) = x
                    && f.volatility() == crate::ext::Volatility::Volatile
                {
                    volatile = true;
                }
            });
        }
        volatile
    }

    /// Checks NOT NULL, lengths and CHECK constraints of a full row.
    pub fn validate(&self, row: &Row, ctx: &Ctx) -> Result<()> {
        let t = &self.table;
        for (i, c) in t.columns.iter().enumerate() {
            if row[i].is_null() && (!c.nullable || t.primary_key.contains(&i)) {
                return Err(Error::not_null_violation(format!(
                    "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                    c.name, t.name
                ))
                .of_column(&t.name, &c.name));
            }
        }
        for (c, held) in &self.parts.domains {
            held.hold(&row[*c], ctx)?;
        }
        let env = Env {
            row,
            outer: None,
            ctx,
        };
        for (name, check) in &self.parts.checks {
            if check.eval(&env)?.truth()? == Some(false) {
                return Err(Error::check_violation(format!(
                    "new row for relation \"{}\" violates check constraint \"{name}\"",
                    t.name
                ))
                .of_constraint(&t.name, name));
            }
        }
        if !t.validating.is_empty() {
            crate::validating::obeyed(ctx.txn, t, row)?;
        }
        if let Some((spec, bound, others)) = &self.bound {
            let key: Vec<Value> = spec.columns.iter().map(|&c| row[c].clone()).collect();
            let fits = match bound {
                crate::partition::PartBound::Default => {
                    !others.iter().any(|b| crate::partition::contains(b, &key))
                }
                b => crate::partition::contains(b, &key),
            };
            if !fits {
                return Err(Error::check_violation(format!(
                    "new row for relation \"{}\" violates partition constraint",
                    t.name
                )));
            }
        }
        Ok(())
    }

    /// A new row's stored form made beforehand, on any thread (`None` for a
    /// partitioned table — its partitions may store rows differently — or a
    /// row its storage stores otherwise).
    pub fn encode_new(&self, row: &Row) -> Option<Vec<u8>> {
        if self.partitions.is_some() {
            return None;
        }
        self.storage.encode_new(&self.table, row)
    }

    /// The tables its rows are in: its partitions', or its own.
    pub fn targets(&self) -> Vec<&Table> {
        match &self.partitions {
            Some((_, parts)) => parts.iter().map(|w| &w.table).collect(),
            None => vec![&self.table],
        }
    }

    /// A partitioned table's partition (its writer) a row goes to.
    fn partition_of(&self, row: &Row) -> Result<Option<usize>> {
        let Some((spec, parts)) = &self.partitions else {
            return Ok(None);
        };
        let bounds = parts
            .iter()
            .map(|w| w.table.partition_of.as_ref().map(|(_, b)| b));
        let to = crate::partition::route(spec, bounds, row).map_err(|_| {
            Error::check_violation(format!(
                "no partition of relation \"{}\" found for row",
                self.table.name
            ))
        })?;
        Ok(Some(to))
    }
}

/// The columns `columns` names of `t` (all, without a list): an `INSERT`'s
/// or a `COPY`'s.
pub fn target_columns(t: &Table, columns: &Option<Vec<String>>) -> Result<Vec<usize>> {
    let Some(names) = columns else {
        // Generated columns are made, not given.
        return Ok((0..t.columns.len())
            .filter(|&c| t.columns[c].generated.is_none())
            .collect());
    };
    let mut seen = HashSet::new();
    names
        .iter()
        .map(|n| {
            let i = t.column(n).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{n}\" of relation \"{}\" does not exist",
                    t.name
                ))
            })?;
            if !seen.insert(i) {
                return Err(Error::duplicate_column(format!(
                    "column \"{n}\" specified more than once"
                )));
            }
            if t.columns[i].generated.is_some() {
                return Err(generated_given(t, i));
            }
            Ok(i)
        })
        .collect()
}

/// `428C9`: a value given for generated column `c` of `t`.
pub fn generated_given(t: &Table, c: usize) -> Error {
    let col = &t.columns[c];
    Error::generated_always(format!(
        "column \"{}\" of relation \"{}\" is a generated column: its value is made from {}, not given",
        col.name,
        t.name,
        col.generated.as_ref().map_or("", |g| g.expr())
    ))
}

/// Column `c`'s default as an expression: `NULL` without one (what a
/// `DEFAULT` in a `VALUES` row or an `UPDATE`'s `SET` stands for).
pub fn default_expr(txn: &dyn KvTxn, t: &Table, c: usize) -> Result<ast::Expr> {
    match default_text(txn, &t.columns[c])? {
        Some(text) => parse_expr(&text),
        None => Ok(ast::Expr::Literal(Value::Null)),
    }
}

/// A column's default as written: its own, else its domain's.
fn default_text(txn: &dyn KvTxn, c: &crate::catalog::Column) -> Result<Option<String>> {
    match (&c.default, &c.domain) {
        (None, Some(d)) if c.generated.is_none() => crate::usertypes::default_of(txn, d),
        (own, _) => Ok(own.clone()),
    }
}

fn always_identity(t: &Table, c: usize) -> bool {
    t.columns[c].identity.as_ref().is_some_and(|i| i.always)
}

/// What an `UPDATE`'s (or an upsert's) `SET c = e` assigns: `DEFAULT`, the
/// column's default; an `ALWAYS` identity column takes nothing else
/// (`428C9`).
pub fn assigned<'e>(
    txn: &dyn KvTxn,
    t: &Table,
    c: usize,
    e: &'e ast::Expr,
) -> Result<std::borrow::Cow<'e, ast::Expr>> {
    if matches!(e, ast::Expr::Default) {
        return Ok(std::borrow::Cow::Owned(default_expr(txn, t, c)?));
    }
    if always_identity(t, c) {
        let name = &t.columns[c].name;
        return Err(Error::generated_always(format!(
            "column \"{name}\" can only be updated to DEFAULT"
        ))
        .with_hint(format!(
            "Column \"{name}\" is an identity column defined as GENERATED ALWAYS."
        )));
    }
    Ok(std::borrow::Cow::Borrowed(e))
}

/// An `INSERT`'s source as it is run: each `DEFAULT` of a `VALUES` row
/// its column's default — and the identity columns' rules: a value given
/// for an `ALWAYS` one is `428C9` but with `OVERRIDING SYSTEM VALUE`;
/// with `OVERRIDING USER VALUE` the values given for identity columns
/// are not taken (the columns returned: they take their defaults).
pub fn insert_source<'q>(
    txn: &dyn KvTxn,
    t: &Table,
    targets: &[usize],
    overriding: Option<ast::Overriding>,
    source: &'q ast::Query,
) -> Result<(std::borrow::Cow<'q, ast::Query>, Vec<usize>)> {
    let plain = source.with.is_none()
        && source.order_by.is_empty()
        && source.limit.is_none()
        && source.offset.is_none();
    let rows = match &source.body {
        ast::SetExpr::Values(rows) if plain => Some(rows),
        _ => None,
    };
    let mut ignored = Vec::new();
    for (j, &c) in targets.iter().enumerate() {
        let Some(identity) = &t.columns[c].identity else {
            continue;
        };
        match overriding {
            Some(ast::Overriding::User) => ignored.push(c),
            Some(ast::Overriding::System) => {}
            None if !identity.always => {}
            None => {
                let given = match rows {
                    Some(rows) => rows
                        .iter()
                        .any(|r| r.get(j).is_some_and(|e| !matches!(e, ast::Expr::Default))),
                    None => true,
                };
                if given {
                    let name = &t.columns[c].name;
                    return Err(Error::generated_always(format!(
                        "cannot insert a non-DEFAULT value into column \"{name}\""
                    ))
                    .with_hint(format!(
                        "Column \"{name}\" is an identity column defined as GENERATED ALWAYS; use OVERRIDING SYSTEM VALUE to override."
                    )));
                }
            }
        }
    }
    let Some(rows) = rows else {
        return Ok((std::borrow::Cow::Borrowed(source), ignored));
    };
    if !rows
        .iter()
        .flatten()
        .any(|e| matches!(e, ast::Expr::Default))
    {
        return Ok((std::borrow::Cow::Borrowed(source), ignored));
    }
    let mut filled = Vec::with_capacity(rows.len());
    for r in rows {
        let mut row = Vec::with_capacity(r.len());
        for (j, e) in r.iter().enumerate() {
            row.push(match (e, targets.get(j)) {
                (ast::Expr::Default, Some(&c)) => default_expr(txn, t, c)?,
                _ => e.clone(),
            });
        }
        filled.push(row);
    }
    Ok((
        std::borrow::Cow::Owned(ast::Query {
            body: ast::SetExpr::Values(filled),
            ..source.clone()
        }),
        ignored,
    ))
}

/// New rows of a table from the values a statement gives for some of its
/// columns — `INSERT`'s source rows, `COPY`'s fields or typed rows (PLAN.md
/// §M14.20 W3: one builder, bound once per statement): each value assigned
/// to its column, the other columns' defaults, then the constraints of a
/// new row and the row-level security check.
pub struct RowBuilder {
    /// The table's writer.
    pub writer: Arc<Writer>,
    /// The columns given, in order.
    targets: Vec<usize>,
    /// The columns not given (their defaults taken).
    rest: Vec<usize>,
    /// The targets are every column, in order.
    in_order: bool,
    /// Targets whose values given are not taken: their defaults are
    /// (`OVERRIDING USER VALUE`).
    ignored: Vec<usize>,
    check: Option<Expr>,
    /// A trigger sees the row first: made whole and checked after it.
    bare: bool,
}

/// What a row whose triggers ran is still to pass: made whole, then held
/// to the policies and the view it is written through.
pub(crate) struct Finish<'a> {
    /// The policies' condition for new rows.
    pub(crate) check: &'a Option<Expr>,
    pub(crate) via: Option<&'a Through>,
    pub(crate) params: &'a [Value],
}

impl Finish<'_> {
    fn row(&self, txn: &dyn KvTxn, reg: &Registry, w: &Writer, mut row: Row) -> Result<Row> {
        let ctx = Ctx::new(txn, reg, self.params);
        w.complete(&mut row, &ctx)?;
        admit(self.check, &w.table, &row, &ctx)?;
        if let Some(v) = self.via {
            v.admit(&row, &ctx)?;
        }
        Ok(row)
    }

    /// A new row of `w` as its `BEFORE INSERT` triggers leave it (`None`:
    /// left out).
    pub(crate) fn inserted(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        w: &Writer,
        row: Row,
    ) -> Result<Option<Row>> {
        let to = w.partition_of(&row)?;
        let Some(on) = &w.parts()[to.unwrap_or(0)].triggers else {
            return self.row(&*txn, reg, w, row).map(Some);
        };
        let Some(row) = triggers::before_row(txn, reg, on, Event::Insert, None, Some(row))? else {
            return Ok(None);
        };
        let row = self.row(&*txn, reg, w, row)?;
        if to.is_some() && w.partition_of(&row)? != to {
            return Err(Error::feature(
                "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported",
            ));
        }
        Ok(Some(row))
    }

    /// The new row for `old`, one of the `ti`th of [`Writer::parts`], as its
    /// `BEFORE UPDATE` triggers leave it (`None`: `old` stays).
    pub(crate) fn updated(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        w: &Writer,
        ti: usize,
        old: &Row,
        new: Row,
    ) -> Result<Option<Row>> {
        let new = match &w.parts()[ti].triggers {
            Some(on) => triggers::before_row(txn, reg, on, Event::Update, Some(old), Some(new))?,
            None => Some(new),
        };
        new.map(|n| self.row(&*txn, reg, w, n)).transpose()
    }
}

/// Whether the `BEFORE DELETE` triggers `on` let `old` go.
pub(crate) fn may_delete(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    on: Option<&Arc<OnTable>>,
    old: &Row,
) -> Result<bool> {
    Ok(match on.filter(|on| on.before(Event::Delete)) {
        Some(on) => triggers::before_row(txn, reg, on, Event::Delete, Some(old), None)?.is_some(),
        None => true,
    })
}

impl RowBuilder {
    /// A builder of rows given `targets`' values, checked by `check` (the
    /// policies' condition for new rows).
    pub fn new(writer: impl Into<Arc<Writer>>, targets: Vec<usize>, check: Option<Expr>) -> Self {
        let writer = writer.into();
        let rest = (0..writer.table.columns.len())
            .filter(|c| !targets.contains(c))
            .collect();
        let in_order = targets.iter().copied().eq(0..writer.table.columns.len());
        let writer_before = writer.before(Event::Insert);
        Self {
            writer,
            targets,
            rest,
            in_order,
            ignored: Vec::new(),
            bare: writer_before,
            check,
        }
    }

    /// How its rows are finished, if triggers are to see them first.
    pub(crate) fn bare(&self) -> Option<Finish<'_>> {
        self.bare.then_some(Finish {
            check: &self.check,
            via: None,
            params: &[],
        })
    }

    /// The builder with the values given for `columns` not taken: their
    /// defaults are.
    pub fn ignoring(mut self, columns: Vec<usize>) -> Self {
        self.in_order &= columns.is_empty();
        self.ignored = columns;
        self
    }

    /// The columns given.
    pub fn targets(&self) -> &[usize] {
        &self.targets
    }

    /// Whether rows can be built on any thread, in any order: the
    /// defaults taken, the checks and the policy's condition neither
    /// volatile (`nextval`, `random()`) nor with subqueries.
    pub fn parallel_safe(&self) -> bool {
        let w = &self.writer;
        !self.bare
            && w.parts
                .defaults
                .iter()
                .flatten()
                .all(crate::vector::parallel_safe)
            && w.parts
                .generated
                .iter()
                .all(|(_, e)| crate::vector::parallel_safe(e))
            && w.parts
                .checks
                .iter()
                .all(|(_, e)| crate::vector::parallel_safe(e))
            && (w.parts.domains.iter()).all(|(_, d)| d.exprs().all(crate::vector::parallel_safe))
            && self.check.as_ref().is_none_or(crate::vector::parallel_safe)
    }

    /// The row of `vals`, the first targets' values (fewer: the rest take
    /// their defaults).
    pub fn build_values(&self, ctx: &Ctx, vals: Vec<Value>) -> Result<Row> {
        let t = &self.writer.table;
        let mut row = vec![Value::Null; t.columns.len()];
        let n = vals.len().min(self.targets.len());
        for (&c, v) in self.targets.iter().zip(vals) {
            row[c] = assign(ctx.txn, v, t, c)?;
        }
        self.finish(row, n, ctx)
    }

    /// The row of a `COPY` record's fields, one per target (counted by the
    /// caller), parsed straight into the columns' types.
    pub(crate) fn build_text(&self, ctx: &Ctx, rec: &crate::copy::Record) -> Result<Row> {
        let t = &self.writer.table;
        let field = |i: usize, c: usize| match rec.get(i) {
            Some(s) => assign_text(ctx.txn, s, t, c),
            None => Ok(Value::Null),
        };
        // Every column, in order (the common load): the row made as it is
        // parsed, without a row of NULLs first.
        if self.in_order {
            let row = (0..t.columns.len())
                .map(|c| field(c, c))
                .collect::<Result<Row>>()?;
            return self.finish(row, self.targets.len(), ctx);
        }
        let mut row = vec![Value::Null; t.columns.len()];
        for (i, &c) in self.targets.iter().enumerate() {
            row[c] = field(i, c)?;
        }
        self.finish(row, self.targets.len(), ctx)
    }

    /// Defaults for the columns not given (and the targets past the first
    /// `given`), then the checks.
    fn finish(&self, mut row: Row, given: usize, ctx: &Ctx) -> Result<Row> {
        for &c in self
            .rest
            .iter()
            .chain(&self.targets[given..])
            .chain(&self.ignored)
        {
            row[c] = self.writer.default_of(c, ctx)?;
        }
        if !self.bare {
            self.writer.complete(&mut row, ctx)?;
            admit(&self.check, &self.writer.table, &row, ctx)?;
        }
        Ok(row)
    }
}

/// The row-level security condition `command` must pass on existing
/// rows of `t` (`None`: none applies).
pub(crate) fn row_policy(
    binder: &Binder,
    t: &Table,
    command: crate::policies::Command,
) -> Result<Option<Expr>> {
    if binder.checker().is_none() {
        return Ok(None);
    }
    crate::policies::applied(binder.txn(), t, command)?
        .map(|a| binder.policy_condition(t, &a.using))
        .transpose()
}

/// The row-level security condition `command`'s new rows must pass.
pub(crate) fn new_row_check(
    binder: &Binder,
    t: &Table,
    command: crate::policies::Command,
) -> Result<Option<Expr>> {
    if binder.checker().is_none() {
        return Ok(None);
    }
    crate::policies::applied(binder.txn(), t, command)?
        .map(|a| binder.policy_condition(t, &a.check))
        .transpose()
}

/// `42501` unless `row` passes the policies' check.
pub(crate) fn admit(check: &Option<Expr>, t: &Table, row: &[Value], ctx: &Ctx) -> Result<()> {
    if let Some(c) = check
        && !c.holds(&exec::env(row, ctx, None))?
    {
        return Err(crate::policies::violated(&t.name));
    }
    Ok(())
}

/// The rows an `UPDATE` or `DELETE` touches: those the policy lets through
/// and, then — never on a hidden row — the statement's condition holds for.
/// Keyed ([`exec::keyed`]) and stashed: collected before anything is
/// written, in bounded memory.
fn secure_rows(
    t: &Table,
    access: &Access,
    policy: Option<&Expr>,
    pred: Option<&Expr>,
    ctx: &Ctx,
) -> Result<crate::spill::Stored> {
    let Some(policy) = policy else {
        return exec::matching_stash(t, access, pred, ctx);
    };
    let mut out = crate::spill::Stash::new();
    for r in exec::matching(t, access, Some(policy), ctx)? {
        let (k, row) = r?;
        if pred.map_or(Ok(true), |p| p.holds(&exec::env(&row, ctx, None)))? {
            out.push(exec::keyed(k, row))?;
        }
    }
    out.seal()
}

/// Rows a write applies at a time (their foreign keys checked together).
pub(crate) const CHUNK: usize = 4096;

/// Converts a value for storing in column `c` (assignment cast; an enum's
/// label read through `txn`'s catalog).
pub fn assign(txn: &dyn KvTxn, v: Value, table: &Table, c: usize) -> Result<Value> {
    assign_to(txn, v, &table.columns[c])
}

/// [`assign`] for column definition `col`.
pub fn assign_to(txn: &dyn KvTxn, v: Value, col: &crate::catalog::Column) -> Result<Value> {
    // Assignment casts: within numbers, within dates and timestamps, and
    // from or to text (text is parsed, as an untyped literal would be).
    // (A value's own type is approximate: an integer reads as `bigint`, an
    // array's as its first element's.)
    let from = v.data_type();
    fn assignable(f: DataType, to: DataType) -> bool {
        match (f.element(), to.element()) {
            (Some(fe), Some(te)) => assignable(fe, te),
            _ => {
                f == to
                    || (f == DataType::Record && matches!(to, DataType::Composite(_)))
                    || f == DataType::Text
                    || to == DataType::Text
                    || (f.is_number() && to.is_number())
                    || (f.is_datetime() && to.is_datetime())
            }
        }
    }
    let compatible = |f: DataType| assignable(f, col.ty);
    let v = match (&v, col.ty) {
        (Value::Null, _) => return Ok(v),
        _ if !from.is_some_and(compatible) => {
            return Err(Error::type_mismatch(format!(
                "column \"{}\" is of type {} but expression is of type {}",
                col.name,
                col.ty,
                crate::types::type_name(&v)
            )));
        }
        _ => crate::enums::cast(txn, v, col.ty)?,
    };
    fit_column(col, v)
}

/// [`assign`] of the text `s` (a load's field), parsed straight into
/// the column's type.
pub fn assign_text(txn: &dyn KvTxn, s: &str, table: &Table, c: usize) -> Result<Value> {
    let col = &table.columns[c];
    match col.ty {
        ty if ty.in_catalog() => assign(txn, Value::Text(s.to_owned()), table, c),
        ty => fit_column(col, Value::from_text(s, ty)?),
    }
}

/// A value of column `col`'s type made to fit it: its length, `char(n)`'s
/// padding, `numeric(p, s)`'s scale.
pub(crate) fn fit_column(col: &crate::catalog::Column, v: Value) -> Result<Value> {
    // A registered type's modifier (`vector(3)`).
    if let (DataType::Ext(t), Some(n)) = (col.ty, col.max_len)
        && !v.is_null()
    {
        return t.imp().fit(v, n);
    }
    // A string's bytes are at least its characters: most need no count.
    if let (Some(max), Value::Text(s)) = (col.max_len, &v)
        && s.len() > max as usize
        && s.chars().count() > max as usize
    {
        return Err(Error::string_too_long(format!(
            "value too long for type character varying({max})"
        )));
    }
    if let Value::Char(s) = v {
        return Ok(Value::Char(match col.max_len {
            Some(n) => crate::types::fit_char_owned(s, n)?,
            None => s,
        }));
    }
    if let (Some((p, s)), Value::Numeric(d)) = (col.numeric, &v) {
        return Ok(Value::Numeric(d.fit(p, s)?));
    }
    Ok(v)
}

fn duplicate(t: &Table, name: &str) -> Error {
    Error::unique_violation(format!(
        "duplicate key value violates unique constraint \"{name}\""
    ))
    .of_constraint(&t.name, name)
}

fn returning_as(
    binder: &mut Binder,
    items: &[SelectItem],
    table: &Table,
    alias: Option<&str>,
    via: Option<&Through>,
) -> Result<Option<(Vec<Expr>, Vec<(String, Option<DataType>)>)>> {
    if items.is_empty() {
        return Ok(None);
    }
    let scope = scope_of(via, table, alias);
    let mut exprs = Vec::new();
    let mut cols = Vec::new();
    for item in items {
        match item {
            SelectItem::Fields(e) => {
                for (x, name, ty) in binder.fields_of(e, |b, e| b.expr(e, &scope))? {
                    exprs.push(over_row(via, x)?);
                    cols.push((name, Some(ty)));
                }
            }
            SelectItem::QualifiedWildcard(t) if !scope.has_table(t) => {
                return Err(Error::undefined_table(format!(
                    "missing FROM-clause entry for table \"{t}\""
                )));
            }
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                if let Some(v) = via {
                    for (e, name, ty) in v.whole(binder)? {
                        exprs.push(e);
                        cols.push((name, Some(ty)));
                    }
                    continue;
                }
                for (i, c) in table.columns.iter().enumerate() {
                    binder.read_column(&scope.cols[i])?;
                    exprs.push(Expr::Column(i));
                    cols.push((c.name.clone(), Some(c.ty)));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (x, t) = binder.expr(expr, &scope)?;
                let name = alias
                    .clone()
                    .unwrap_or_else(|| crate::binder::default_name(expr));
                exprs.push(over_row(via, x)?);
                cols.push((name, t));
            }
        }
    }
    Ok(Some((exprs, cols)))
}

/// The result of a write: how many rows, and the `RETURNING` rows.
pub struct Written {
    /// Rows written.
    pub count: u64,
    /// `RETURNING` columns and rows, if asked.
    pub returning: Option<(Vec<(String, Option<DataType>)>, Vec<Row>)>,
}

pub(crate) fn project(exprs: &[Expr], row: &Row, ctx: &Ctx) -> Result<Row> {
    let env = Env {
        row,
        outer: None,
        ctx,
    };
    exprs.iter().map(|e| e.eval(&env)).collect()
}

/// `INSERT`.
#[allow(clippy::too_many_arguments)]
pub fn insert(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    alias: Option<&str>,
    columns: &Option<Vec<String>>,
    overriding: Option<ast::Overriding>,
    source: &ast::Query,
    on_conflict: Option<&ast::OnConflict>,
    returning_items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let via =
        Binder::new(&*txn, reg)
            .checked()
            .through_only(table, on_conflict.is_some(), "ON CONFLICT");
    let via = match via {
        Ok(None) => None,
        // (A view: its triggers may do it, whatever it is.)
        via => {
            if let Some(i) = triggers::instead::of(&*txn, reg, table, Event::Insert)? {
                if on_conflict.is_some() {
                    return Err(Error::feature("ON CONFLICT on a view"));
                }
                return i.insert(
                    txn,
                    reg,
                    alias,
                    columns,
                    source,
                    returning_items,
                    params,
                    given,
                );
            }
            via?
        }
    };
    let via = via.as_ref();
    let t = written_table(&*txn, table, via)?;
    let b = InsertBound::new(
        &*txn,
        reg,
        t,
        alias,
        columns,
        overriding,
        source,
        on_conflict,
        returning_items,
        given,
        via,
    )?;
    b.run(txn, reg, via, params)
}

/// An `INSERT` bound: what it does, but for its parameters.
struct InsertBound {
    writer: Arc<Writer>,
    targets: Vec<usize>,
    ignored: Vec<usize>,
    plan: Plan,
    ret: Returned,
    upsert: Option<Upsert>,
    check: Option<Expr>,
}

/// `RETURNING` bound: its expressions, and its columns.
type Returned = Option<(Vec<Expr>, Vec<(String, Option<DataType>)>)>;

impl InsertBound {
    #[allow(clippy::too_many_arguments)]
    fn new(
        txn: &dyn KvTxn,
        reg: &Registry,
        t: Table,
        alias: Option<&str>,
        columns: &Option<Vec<String>>,
        overriding: Option<ast::Overriding>,
        source: &ast::Query,
        on_conflict: Option<&ast::OnConflict>,
        returning_items: &[SelectItem],
        given: &[GivenCte],
        via: Option<&Through>,
    ) -> Result<Self> {
        crate::chunk_tables::refuse(&t, "insert into")?;
        crate::matview::refuse(&t, "insert into")?;
        let targets = if crate::stream::is_stream(&t) {
            // Without a column list, a stream's own columns (seq, time) are
            // left to the commit.
            let targets = match columns {
                None => (2..t.columns.len()).collect(),
                Some(_) => targets_through(&t, columns, via)?,
            };
            let targets = match (via, columns) {
                (Some(v), None) => v.targets(columns)?,
                _ => targets,
            };
            crate::stream::check_insert(
                &t,
                &targets,
                !returning_items.is_empty(),
                on_conflict.is_some(),
            )?;
            targets
        } else {
            targets_through(&t, columns, via)?
        };
        let (source, ignored) = insert_source(txn, &t, &targets, overriding, source)?;
        let source = &*source;
        let ro = txn;
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        // INSERT on each target column (or the table).
        if let Some(v) = via {
            for &col in &targets {
                v.require(&binder, INSERT, Some(col))?;
            }
            if targets.is_empty() {
                v.require(&binder, INSERT, None)?;
            }
        } else if let Some(c) = binder.checker() {
            for &col in &targets {
                c.require(ro, Kind::Table, &t.name, INSERT, Some(&t.columns[col].name))?;
            }
        }
        let types = targets.iter().map(|&c| t.columns[c].ty).collect();
        let bound = binder.insert_source(source, types)?;
        let plan = crate::optimizer::optimize(bound.plan, ro);
        let width = plan.width();
        // DEFAULT VALUES: zero columns.
        if width > targets.len() {
            return Err(Error::syntax(
                "INSERT has more expressions than target columns",
            ));
        }
        // Without a column list, missing trailing values take defaults.
        if columns.is_some() && width < targets.len() && width > 0 {
            return Err(Error::syntax(
                "INSERT has more target columns than expressions",
            ));
        }
        let ret = returning_as(&mut binder, returning_items, &t, alias, via)?;
        let upsert = on_conflict
            .map(|oc| Upsert::bind(&mut binder, &t, alias, oc))
            .transpose()?;
        let check = as_writer(via, || {
            new_row_check(&binder, &t, crate::policies::Command::Insert)
        })?;
        Ok(Self {
            writer: Arc::new(Writer::new(ro, reg, t)?),
            targets,
            ignored,
            plan,
            ret,
            upsert,
            check,
        })
    }

    fn run(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        via: Option<&Through>,
        params: &[Value],
    ) -> Result<Written> {
        let Self {
            plan,
            upsert,
            check,
            ..
        } = self;
        let ret = self.ret.clone();
        let (mut rows, writer, _op) = {
            let ro: &dyn KvTxn = &*txn;
            let t = &self.writer.table;
            let set = |u: &Upsert| Some(u.update.as_ref()?.0.iter().map(|s| s.0).collect());
            let op = match upsert.as_ref().and_then(set) {
                Some(set) => Operation::begin(ro, reg, t, &[Event::Insert, Event::Update], set)?,
                None => Operation::begin(ro, reg, t, &[Event::Insert], Vec::new())?,
            };
            let builder = RowBuilder::new(
                Arc::clone(&self.writer),
                self.targets.clone(),
                check.clone(),
            )
            .ignoring(self.ignored.clone());
            let ctx = Ctx::new(ro, reg, params);
            // Collected before anything is written (the source may read the
            // table), in bounded memory.
            let mut rows = crate::spill::Stash::new();
            for src in exec::build(plan, &ctx, None)? {
                let row = builder.build_values(&ctx, src?)?;
                if let Some(v) = via.filter(|_| !builder.bare) {
                    v.admit(&row, &ctx)?;
                }
                rows.push(row)?;
            }
            let rows = std::rc::Rc::new(rows.seal()?);
            (rows, builder.writer, op)
        };
        crate::routines::settle(txn)?;
        // A table partitioned EVERY a width: the partitions its rows need,
        // made first (§M17 TS4).
        let writer = if crate::partition::make_missing(
            txn,
            reg,
            &writer.table,
            rows.iter().map(|r| r.map(std::borrow::Cow::Owned)),
        )? {
            let t = catalog::table(&*txn, &writer.table.name)?;
            Arc::new(Writer::new(&*txn, reg, t)?)
        } else {
            writer
        };
        let fin = Finish { check, via, params };
        if let Some(up) = upsert {
            return up.run(txn, reg, &writer, &rows, ret, &fin);
        }
        let mut chunk = Vec::with_capacity(CHUNK);
        let mut count = rows.len() as u64;
        if writer.before(Event::Insert) {
            let together = writer.together();
            let mut out = crate::spill::Stash::new();
            count = 0;
            for r in rows.iter() {
                let Some(row) = fin.inserted(txn, reg, &writer, r?)? else {
                    continue;
                };
                if ret.is_some() {
                    out.push(row.clone())?;
                }
                count += 1;
                chunk.push(row);
                if chunk.len() >= together {
                    insert_rows(txn, &writer, std::mem::take(&mut chunk))?;
                }
            }
            rows = std::rc::Rc::new(out.seal()?);
        } else {
            for r in rows.iter() {
                chunk.push(r?);
                if chunk.len() == CHUNK {
                    insert_rows(txn, &writer, std::mem::take(&mut chunk))?;
                }
            }
        }
        insert_rows(txn, &writer, chunk)?;
        let returning = match ret {
            None => None,
            Some((exprs, cols)) => {
                let ctx = Ctx::new(&*txn, reg, params);
                Some((
                    cols,
                    rows.iter()
                        .map(|r| project(&exprs, &r?, &ctx))
                        .collect::<Result<_>>()?,
                ))
            }
        };
        Ok(Written { count, returning })
    }
}

/// Binds an `ON CONFLICT` for a statement's description (its parameters'
/// types, its errors), not run.
pub fn describe_upsert(
    binder: &mut Binder,
    t: &Table,
    alias: Option<&str>,
    oc: &ast::OnConflict,
) -> Result<()> {
    Upsert::bind(binder, t, alias, oc).map(|_| ())
}

/// A unique key an `ON CONFLICT` is about (an arbiter): the primary key,
/// or a unique B-tree index — by its name in the table, by its parts in a
/// partition (a partitioned table's index is a partition's of another
/// name, `name_partition`, with the same parts).
#[derive(Clone, Debug)]
enum Arbiter {
    Key,
    Index {
        name: String,
        columns: Vec<usize>,
        exprs: Vec<Option<String>>,
        /// A partial index's predicate.
        predicate: Option<String>,
    },
}

/// An arbiter where a row is written: the row key, or the index at this
/// position of the write table ([`Writer::write_table`]).
#[derive(Clone, Copy, Debug)]
enum ArbiterAt {
    Key,
    Index(usize),
}

/// `INSERT … ON CONFLICT` bound (PostgreSQL's upsert, PLAN.md §M15 D2).
struct Upsert {
    arbiters: Vec<Arbiter>,
    /// `DO UPDATE`: the columns set and their values, then the condition —
    /// over the row there followed by the proposed row (`excluded`).
    /// `None`: `DO NOTHING`.
    update: Option<(Vec<(usize, Expr)>, Option<Expr>)>,
    /// The row-level security condition the row there must pass to be
    /// updated (`42501` otherwise, as PostgreSQL), and the one the updated
    /// row must pass.
    using: Option<Expr>,
    check: Option<Expr>,
}

/// One proposed row's fate.
enum Fate {
    Insert,
    Skip,
    Update {
        ti: usize,
        key: Vec<u8>,
        old: Row,
        new: Row,
    },
}

impl Upsert {
    /// Binds `oc` for `t` (called `alias` if given).
    fn bind(
        binder: &mut Binder,
        t: &Table,
        alias: Option<&str>,
        oc: &ast::OnConflict,
    ) -> Result<Self> {
        let arbiters = arbiters(binder, t, &oc.target)?;
        let ast::ConflictAction::Update {
            assignments,
            filter,
        } = &oc.action
        else {
            return Ok(Self {
                arbiters,
                update: None,
                using: None,
                check: None,
            });
        };
        if matches!(oc.target, ast::ConflictTarget::Any) {
            return Err(Error::syntax(
                "ON CONFLICT DO UPDATE requires inference specification or constraint name",
            ));
        }
        // The row there, then the proposed one as `excluded` (a column's
        // name alone is either's: ambiguous, `42702`, as PostgreSQL).
        let mut scope = table_scope_as(t, alias);
        scope.cols.extend(t.columns.iter().map(|c| ScopeCol {
            table: Some("excluded".into()),
            name: c.name.clone(),
            ty: Some(c.ty),
            hidden: false,
            origin: None,
            denied: None,
            not_null: !c.nullable,
        }));
        let mut sets: Vec<(usize, Expr)> = Vec::new();
        for (col, e) in assignments {
            let c = t.column(col).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{col}\" of relation \"{}\" does not exist",
                    t.name
                ))
            })?;
            if sets.iter().any(|(x, _)| *x == c) {
                return Err(Error::syntax(format!(
                    "multiple assignments to same column \"{col}\""
                )));
            }
            if t.columns[c].generated.is_some() {
                return Err(generated_given(t, c));
            }
            if let Some(ch) = binder.checker() {
                ch.require(binder.txn(), Kind::Table, &t.name, UPDATE, Some(col))?;
            }
            let e = assigned(binder.txn(), t, c, e)?;
            // A parameter assigned to a column takes its type.
            if let ast::Expr::Param(n) = &*e {
                binder.note_param(n - 1, Some(t.columns[c].ty));
            }
            sets.push((c, binder.expr(&e, &scope)?.0));
        }
        let filter = filter
            .as_ref()
            .map(|f| binder.condition(f, &scope))
            .transpose()?;
        Ok(Self {
            arbiters,
            update: Some((sets, filter)),
            using: row_policy(binder, t, crate::policies::Command::Update)?,
            check: new_row_check(binder, t, crate::policies::Command::Update)?,
        })
    }

    /// The arbiters where `w` writes its rows.
    fn at(&self, w: &Writer) -> Result<Vec<ArbiterAt>> {
        let wt = w.write_table();
        let mut out = Vec::with_capacity(self.arbiters.len());
        for a in &self.arbiters {
            match a {
                Arbiter::Key => out.push(ArbiterAt::Key),
                Arbiter::Index {
                    name,
                    columns,
                    exprs,
                    predicate,
                } => {
                    let shaped = |ix: &crate::catalog::Index| {
                        ix.unique
                            && ix.method.is_none()
                            && &ix.columns == columns
                            && ix
                                .exprs
                                .iter()
                                .map(|e| e.as_ref().map(|e| &e.sql))
                                .eq(exprs.iter().map(Option::as_ref))
                            && ix.predicate.as_ref().map(|p| &p.sql) == predicate.as_ref()
                    };
                    let i = wt
                        .indexes
                        .iter()
                        .position(|ix| {
                            ix.name == crate::schemas::beside(&wt.name, name) && shaped(ix)
                        })
                        .or_else(|| wt.indexes.iter().position(shaped))
                        .ok_or_else(|| {
                            Error::internal(format!(
                                "the index \"{name}\" of \"{}\" not found",
                                wt.name
                            ))
                        })?;
                    out.push(ArbiterAt::Index(i));
                }
            }
        }
        Ok(out)
    }

    /// Writes `rows` (built and checked) to `w` in order: each inserted
    /// unless an arbiter's key of it is taken — then left out, or the row
    /// there updated.  A row this statement inserted or updated is not
    /// updated again (`21000`, as PostgreSQL: the outcome would depend on
    /// the rows' order).  The rows inserted wait in a batch; one that
    /// conflicts with them is told by their keys, kept here (`touched`).
    fn run(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        w: &Writer,
        rows: &std::rc::Rc<crate::spill::Stored>,
        ret: Option<(Vec<Expr>, Vec<(String, Option<DataType>)>)>,
        insert: &Finish,
    ) -> Result<Written> {
        let params = insert.params;
        // (What an update is held to is its own.)
        let update = Finish {
            check: &self.check,
            via: None,
            params,
        };
        let inserting = w.before(Event::Insert);
        let together = w.together();
        let t = &w.table;
        let width = t.columns.len();
        let targets: Vec<&Writer> = match &w.partitions {
            Some((_, parts)) => parts.iter().collect(),
            None => vec![w],
        };
        let at = targets
            .iter()
            .map(|pw| self.at(pw))
            .collect::<Result<Vec<_>>>()?;
        let mut touched: HashSet<Vec<u8>> = HashSet::new();
        let mut chunk: Vec<Row> = Vec::new();
        let mut out = crate::spill::Stash::new();
        let mut count = 0u64;
        let mut labels = crate::enums::Labels::default();
        for r in rows.iter() {
            let mut row = r?;
            if inserting {
                match insert.inserted(txn, reg, w, row)? {
                    Some(r) => row = r,
                    None => continue,
                }
            }
            let ti = w.partition_of(&row)?.unwrap_or(0);
            let pw = targets[ti];
            let fate = {
                let ro: &dyn KvTxn = &*txn;
                let keys = arbiter_keys(ro, pw, &at[ti], &row)?;
                if keys.iter().any(|(k, _)| touched.contains(k)) {
                    if self.update.is_some() {
                        return Err(Error::cardinality(
                            "ON CONFLICT DO UPDATE command cannot affect row a second time",
                        ));
                    }
                    Fate::Skip
                } else if self.update.is_none() {
                    // `DO NOTHING`: whether a key is taken, not the row.
                    if taken(ro, pw, &keys)? {
                        Fate::Skip
                    } else {
                        touched.extend(keys.into_iter().map(|(k, _)| k));
                        Fate::Insert
                    }
                } else {
                    match there(ro, pw, &keys, &mut labels)? {
                        None => {
                            touched.extend(keys.into_iter().map(|(k, _)| k));
                            Fate::Insert
                        }
                        Some((key, old)) => {
                            let ctx = Ctx::new(ro, reg, params);
                            match self.updated(w, &old, &row[..width], &ctx)? {
                                None => Fate::Skip,
                                Some(new) => Fate::Update { ti, key, old, new },
                            }
                        }
                    }
                }
            };
            match fate {
                Fate::Skip => continue,
                Fate::Insert => {
                    if ret.is_some() {
                        out.push(row.clone())?;
                    }
                    chunk.push(row);
                    count += 1;
                    if chunk.len() >= together {
                        insert_rows(txn, w, std::mem::take(&mut chunk))?;
                    }
                }
                Fate::Update { ti, key, old, new } => {
                    // The rows inserted before it first: the update's
                    // checks (a foreign key to one of them) see them.
                    insert_rows(txn, w, std::mem::take(&mut chunk))?;
                    let Some(new) = update.updated(txn, reg, w, ti, &old, new)? else {
                        continue;
                    };
                    let to = w.partition_of(&new)?.unwrap_or(0);
                    let keys = arbiter_keys(&*txn, targets[to], &at[to], &new)?;
                    touched.extend(keys.into_iter().map(|(k, _)| k));
                    if ret.is_some() {
                        out.push(new.clone())?;
                    }
                    apply_updates(txn, reg, w, vec![(ti, key, old, new)], &update)?;
                    count += 1;
                }
            }
        }
        insert_rows(txn, w, chunk)?;
        let returning = match ret {
            None => None,
            Some((exprs, cols)) => {
                let ctx = Ctx::new(&*txn, reg, params);
                let out = std::rc::Rc::new(out.seal()?);
                Some((
                    cols,
                    out.iter()
                        .map(|r| project(&exprs, &r?, &ctx))
                        .collect::<Result<_>>()?,
                ))
            }
        };
        Ok(Written { count, returning })
    }

    /// `DO UPDATE`'s new row for `old`, the row there, given the proposed
    /// row `excluded`, not yet whole — `None` where its condition does not
    /// hold.
    fn updated(&self, w: &Writer, old: &Row, excluded: &[Value], ctx: &Ctx) -> Result<Option<Row>> {
        let t = &w.table;
        let (sets, filter) = self.update.as_ref().expect("DO UPDATE");
        if let Some(u) = &self.using
            && !u.holds(&exec::env(old, ctx, None))?
        {
            return Err(crate::policies::violated(&t.name));
        }
        let mut both = old[..t.columns.len()].to_vec();
        both.extend_from_slice(excluded);
        let env = exec::env(&both, ctx, None);
        if let Some(f) = filter
            && !f.holds(&env)?
        {
            return Ok(None);
        }
        let mut new = old.clone();
        for (c, e) in sets {
            new[*c] = assign(ctx.txn, e.eval(&env)?, t, *c)?;
        }
        Ok(Some(new))
    }
}

/// The keys `row` takes in arbiters `at` of `w`'s write table — the row
/// key, or a unique index's entry (none where a part is `NULL`: such a
/// row conflicts with none) — and which is the row key.
fn arbiter_keys(
    txn: &dyn KvTxn,
    w: &Writer,
    at: &[ArbiterAt],
    row: &Row,
) -> Result<Vec<(Vec<u8>, bool)>> {
    let wt = w.write_table();
    let mut keys = Vec::with_capacity(at.len());
    for a in at {
        match *a {
            ArbiterAt::Key => keys.push((row_key_of(&w.table, row, None), true)),
            ArbiterAt::Index(i) => {
                for (k, unique) in w.keys.entry(txn, wt, row, &[], i)? {
                    if unique {
                        keys.push((k, false));
                    }
                }
            }
        }
    }
    Ok(keys)
}

/// Whether one of `keys` is taken: a row stored under the row key, an
/// entry under a unique index's (whose row is there).
fn taken(txn: &dyn KvTxn, w: &Writer, keys: &[(Vec<u8>, bool)]) -> Result<bool> {
    for (k, is_row) in keys {
        let found = if *is_row {
            w.storage.exists(txn, &w.table, k, false)?
        } else {
            txn.get(k)?.is_some()
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The row whose key one of `keys` is (the first found, in the arbiters'
/// order): its row key and the row as stored.
fn there(
    txn: &dyn KvTxn,
    w: &Writer,
    keys: &[(Vec<u8>, bool)],
    labels: &mut crate::enums::Labels,
) -> Result<Option<(Vec<u8>, Row)>> {
    let t = &w.table;
    for (k, is_row) in keys {
        let key = if *is_row {
            k.clone()
        } else {
            match txn.get(k)? {
                None => continue,
                Some(pk) => {
                    let mut key = Vec::with_capacity(crate::catalog::INDEX_PREFIX_LEN + pk.len());
                    t.push_index_prefix(&mut key, 0);
                    key.extend_from_slice(&pk);
                    key
                }
            }
        };
        if let Some(row) = w.storage.get(txn, t, &key, None, labels)? {
            return Ok(Some((key, row)));
        }
        if !*is_row {
            return Err(Error::internal(format!(
                "an entry of a unique index of \"{}\" without its row",
                t.name
            )));
        }
    }
    Ok(None)
}

/// The arbiters `target` names in `t`: `42P10` where no unique key has
/// those parts, `42704` where no such constraint is.
fn arbiters(binder: &mut Binder, t: &Table, target: &ast::ConflictTarget) -> Result<Vec<Arbiter>> {
    let unique_btree = |i: usize| -> Result<bool> {
        Ok(t.indexes[i].unique && crate::index_method::of(&t.indexes[i])?.is_none())
    };
    let index = |i: usize| {
        let ix = &t.indexes[i];
        Arbiter::Index {
            name: ix.name.clone(),
            columns: ix.columns.clone(),
            exprs: ix
                .exprs
                .iter()
                .map(|e| e.as_ref().map(|e| e.sql.clone()))
                .collect(),
            predicate: ix.predicate.as_ref().map(|p| p.sql.clone()),
        }
    };
    let has_key = !t.primary_key.is_empty();
    match target {
        ast::ConflictTarget::Any => {
            let mut out = Vec::new();
            if has_key {
                out.push(Arbiter::Key);
            }
            for i in 0..t.indexes.len() {
                if unique_btree(i)? {
                    out.push(index(i));
                }
            }
            Ok(out)
        }
        ast::ConflictTarget::Constraint(name) => {
            let own = &crate::schemas::beside(&t.name, name);
            if has_key && t.is_key_constraint(own) {
                return Ok(vec![Arbiter::Key]);
            }
            for i in 0..t.indexes.len() {
                if t.indexes[i].name == *own && unique_btree(i)? {
                    return Ok(vec![index(i)]);
                }
            }
            Err(Error::undefined_object(format!(
                "constraint \"{name}\" for table \"{}\" does not exist",
                t.name
            )))
        }
        ast::ConflictTarget::Parts { parts, filter } => {
            // Each part a column (`None`: by its expression), bound.
            let scope = table_scope(t);
            let mut want: Vec<(Option<usize>, Option<Expr>)> = Vec::new();
            for p in parts {
                // On a collection a name that is no column is a path in
                // its documents, as an index's part (§M15 D4): `u`, `a.b`.
                if t.collection
                    && let ast::Expr::Column { table, name } = p
                    && (table.is_some() || t.column(name).is_none())
                {
                    let path = match table {
                        Some(q) => format!("{q}.{name}").replace(crate::schemas::SEPARATOR, "."),
                        None => name.clone(),
                    };
                    let sql = crate::collection::path_sql(&path)?;
                    want.push((None, Some(bind_index_expr(binder, t, &sql)?.0)));
                    continue;
                }
                if let ast::Expr::Column { name, .. } = p {
                    let c = t.column(name).ok_or_else(|| {
                        Error::undefined_column(format!("column \"{name}\" does not exist"))
                    })?;
                    want.push((Some(c), None));
                } else {
                    want.push((None, Some(binder.expr(p, &scope)?.0)));
                }
            }
            // The target's own predicate: a partial index serves where it
            // implies the index's.
            let mut given = Vec::new();
            if let Some(f) = filter {
                conjuncts(binder.condition(f, &scope)?, &mut given);
            }
            let stats = crate::stats::Stats::new(binder.txn());
            let given: Vec<Expr> = given
                .into_iter()
                .map(|p| crate::optimizer::folded(p, &stats))
                .collect();
            // The same parts as a key's, in any order.
            let same = |have: &[(Option<usize>, Option<Expr>)]| {
                have.len() == want.len()
                    && have.iter().all(|h| want.contains(h))
                    && want.iter().all(|w| have.contains(w))
            };
            let mut out = Vec::new();
            if has_key {
                let have: Vec<_> = t.primary_key.iter().map(|&c| (Some(c), None)).collect();
                if same(&have) {
                    out.push(Arbiter::Key);
                }
            }
            for i in 0..t.indexes.len() {
                if !unique_btree(i)? {
                    continue;
                }
                let ix = &t.indexes[i];
                if ix.predicate.is_some()
                    && !stats
                        .predicate(t, i)
                        .is_some_and(|p| crate::implied::all(&p, &given))
                {
                    continue;
                }
                let mut have = Vec::with_capacity(ix.columns.len());
                for (&c, e) in ix.columns.iter().zip(&ix.exprs) {
                    have.push(match e {
                        None => (Some(c), None),
                        Some(e) => (None, Some(bind_index_expr(binder, t, &e.sql)?.0)),
                    });
                }
                if same(&have) {
                    out.push(index(i));
                }
            }
            if out.is_empty() {
                return Err(Error::invalid_column_reference(
                    "there is no unique or exclusion constraint matching the ON CONFLICT specification",
                ));
            }
            Ok(out)
        }
    }
}

/// The access path and filter for `WHERE filter` on `table`.
pub(crate) fn bind_filter(
    binder: &mut Binder,
    table: &Table,
    alias: Option<&str>,
    filter: Option<&ast::Expr>,
    via: Option<&Through>,
) -> Result<(Access, Option<Expr>)> {
    let mut parts = Vec::new();
    if let Some(f) = filter {
        let pred = binder.condition(f, &scope_of(via, table, alias))?;
        conjuncts(over_row(via, pred)?, &mut parts);
    }
    // (The view's conditions may choose the path; they are held to the
    // rows before the statement's own: Through::shown.)
    let mut by = parts.clone();
    for e in via.iter().flat_map(|v| v.shows()) {
        conjuncts(e.clone(), &mut by);
    }
    if by.is_empty() {
        return Ok((Access::Full, None));
    }
    let stats = crate::stats::Stats::new(binder.txn());
    Ok((choose_access(table, &by, Some(&stats)), conjunction(parts)))
}

/// The table a statement that names `table` writes.
fn written_table(txn: &dyn KvTxn, table: &str, via: Option<&Through>) -> Result<Table> {
    match via {
        Some(v) => Ok(v.table.clone()),
        None => catalog::table(txn, table),
    }
}

/// [`target_columns`], a view's when written through one.
pub(crate) fn targets_through(
    t: &Table,
    columns: &Option<Vec<String>>,
    via: Option<&Through>,
) -> Result<Vec<usize>> {
    match via {
        Some(v) => v.targets(columns),
        None => target_columns(t, columns),
    }
}

/// `f` as the one the table is written as.
fn as_writer<T>(via: Option<&Through>, f: impl FnOnce() -> T) -> T {
    match via {
        Some(v) => v.as_writer(f),
        None => f(),
    }
}

/// `policy` and, through a view, what the view shows.
fn shown(via: Option<&Through>, policy: Option<Expr>) -> Option<Expr> {
    match via {
        Some(v) => v.shown(policy),
        None => policy,
    }
}

/// The columns an `UPDATE`'s `SET` changes and their new values, over
/// `scope` (the table's columns first): `UPDATE` on each is required, a
/// parameter takes its column's type.
pub(crate) fn bind_sets(
    binder: &mut Binder,
    t: &Table,
    assignments: &[(String, ast::Expr)],
    scope: &Scope,
    via: Option<&Through>,
) -> Result<Vec<(usize, Expr)>> {
    let mut sets: Vec<(usize, Expr)> = Vec::with_capacity(assignments.len());
    for (col, e) in assignments {
        let c = match via {
            Some(v) => v.column(col, "update")?,
            None => t.column(col).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{col}\" of relation \"{}\" does not exist",
                    t.name
                ))
            })?,
        };
        if sets.iter().any(|(x, _)| *x == c) {
            return Err(Error::syntax(format!(
                "multiple assignments to same column \"{col}\""
            )));
        }
        if t.columns[c].generated.is_some() {
            return Err(generated_given(t, c));
        }
        if crate::chunk_tables::derives(t, c) {
            crate::chunk_tables::refuse(t, &format!("update column \"{col}\" of"))?;
        }
        // UPDATE on each column set (or the table).
        if let Some(v) = via {
            v.require(binder, UPDATE, Some(c))?;
        } else if let Some(ch) = binder.checker() {
            ch.require(binder.txn(), Kind::Table, &t.name, UPDATE, Some(col))?;
        }
        let e = assigned(binder.txn(), t, c, e)?;
        if let ast::Expr::Param(n) = &*e {
            binder.note_param(n - 1, Some(t.columns[c].ty));
        }
        let e = binder.expr(&e, scope)?.0;
        sets.push((c, over_row(via, e)?));
    }
    Ok(sets)
}

/// `UPDATE`.
#[allow(clippy::too_many_arguments)]
pub fn update(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    alias: Option<&str>,
    assignments: &[(String, ast::Expr)],
    from: &[ast::TableRef],
    filter: Option<&ast::Expr>,
    returning_items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let via =
        Binder::new(&*txn, reg)
            .checked()
            .through_only(table, !from.is_empty(), "UPDATE … FROM");
    let via = match via {
        Ok(None) => None,
        // (A view: its triggers may do it, whatever it is.)
        via => {
            if let Some(i) = triggers::instead::of(&*txn, reg, table, Event::Update)? {
                return i.change(
                    txn,
                    reg,
                    alias,
                    assignments,
                    from,
                    filter,
                    returning_items,
                    params,
                    given,
                );
            }
            via?
        }
    };
    let via = via.as_ref();
    let t = written_table(&*txn, table, via)?;
    crate::matview::refuse(&t, "update")?;
    if !from.is_empty() {
        return crate::joined::update(
            txn,
            reg,
            &t,
            alias,
            assignments,
            from,
            filter,
            returning_items,
            params,
            given,
        );
    }
    for (name, _) in assignments {
        if let Some(c) = t.column(name)
            && crate::chunk_tables::derives(&t, c)
        {
            crate::chunk_tables::refuse(&t, &format!("update column \"{name}\" of"))?;
        }
    }
    let b = UpdateBound::new(
        &*txn,
        reg,
        t,
        alias,
        assignments,
        filter,
        returning_items,
        given,
        via,
    )?;
    b.run(txn, reg, via, params)
}

/// An `UPDATE` of one table bound: what it does, but for its parameters.
struct UpdateBound {
    writer: Arc<Writer>,
    sets: Vec<(usize, Expr)>,
    access: Access,
    pred: Option<Expr>,
    /// What a row must pass to be updated, and once it is.
    using: Option<Expr>,
    check: Option<Expr>,
    ret: Returned,
}

impl UpdateBound {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ro: &dyn KvTxn,
        reg: &Registry,
        t: Table,
        alias: Option<&str>,
        assignments: &[(String, ast::Expr)],
        filter: Option<&ast::Expr>,
        returning_items: &[SelectItem],
        given: &[GivenCte],
        via: Option<&Through>,
    ) -> Result<Self> {
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        let scope = scope_of(via, &t, alias);
        let sets = bind_sets(&mut binder, &t, assignments, &scope, via)?;
        let (access, pred) = bind_filter(&mut binder, &t, alias, filter, via)?;
        let ret = returning_as(&mut binder, returning_items, &t, alias, via)?;
        let (using, check) = as_writer(via, || -> Result<_> {
            Ok((
                row_policy(&binder, &t, crate::policies::Command::Update)?,
                new_row_check(&binder, &t, crate::policies::Command::Update)?,
            ))
        })?;
        Ok(Self {
            using: shown(via, using),
            writer: Arc::new(Writer::new(ro, reg, t)?),
            sets,
            access,
            pred,
            check,
            ret,
        })
    }

    fn run(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        via: Option<&Through>,
        params: &[Value],
    ) -> Result<Written> {
        let Self {
            writer,
            sets,
            access,
            pred,
            using,
            check,
            ..
        } = self;
        let ret = self.ret.clone();
        let t = &writer.table;
        let (changes, _op) = {
            let ro: &dyn KvTxn = &*txn;
            let set = sets.iter().map(|s| s.0).collect();
            let op = Operation::begin(ro, reg, t, &[Event::Update], set)?;
            let before = writer.before(Event::Update);
            let ctx = Ctx::new(ro, reg, params);
            // Each change kept as key, old row, new row — stashed, so every
            // row is chosen before any is written, in bounded memory.
            let mut changes = crate::spill::Stash::new();
            // Each change is the table's (a partition's, by number).
            for (ti, target) in writer.targets().iter().enumerate() {
                for r in
                    secure_rows(target, access, using.as_ref(), pred.as_ref(), &ctx)?.into_iter()
                {
                    let (key, old) = exec::unkeyed(r?)?;
                    let env = Env {
                        row: &old,
                        outer: None,
                        ctx: &ctx,
                    };
                    let mut new = old.clone();
                    for (c, e) in sets {
                        new[*c] = assign(ctx.txn, e.eval(&env)?, t, *c)?;
                    }
                    if !before {
                        writer.complete(&mut new, &ctx)?;
                        admit(check, t, &new, &ctx)?;
                        if let Some(v) = via {
                            v.admit(&new, &ctx)?;
                        }
                    }
                    let mut change = vec![Value::Int(ti as i64)];
                    change.extend(exec::keyed(key, old));
                    change.extend(new);
                    changes.push(change)?;
                }
            }
            (changes.seal()?, op)
        };
        crate::routines::settle(txn)?;
        let fin = Finish { check, via, params };
        let before = writer.before(Event::Update);
        let width = t.columns.len();
        let mut count = changes.len() as u64;
        let split = |mut r: Row| -> Result<(usize, Vec<u8>, Row, Row)> {
            let ti = table_number(&r)?;
            let key = take_key(&mut r, 1)?;
            r.drain(..2);
            let new = r.split_off(width);
            Ok((ti, key, r, new))
        };
        let (each, mut kept) = consume_or_keep(changes, ret.is_some() && !before);
        let mut chunk = Vec::with_capacity(CHUNK);
        let together = if before { writer.together() } else { CHUNK };
        let mut out = crate::spill::Stash::new();
        for r in each {
            let mut r = r?;
            if before {
                let (ti, key, old, new) = split(r)?;
                let Some(new) = fin.updated(txn, reg, writer, ti, &old, new)? else {
                    count -= 1;
                    continue;
                };
                r = vec![Value::Int(ti as i64)];
                r.extend(exec::keyed(key, old));
                r.extend(new);
                if ret.is_some() {
                    out.push(r.clone())?;
                }
            }
            chunk.push(split(r)?);
            if chunk.len() >= together {
                apply_updates(txn, reg, writer, std::mem::take(&mut chunk), &fin)?;
            }
        }
        apply_updates(txn, reg, writer, chunk, &fin)?;
        if before {
            kept = Some(std::rc::Rc::new(out.seal()?));
        }
        let returning = match ret {
            None => None,
            Some((exprs, cols)) => {
                let ctx = Ctx::new(&*txn, reg, params);
                let changes = kept.ok_or_else(|| Error::internal("the rows RETURNING reads"))?;
                Some((
                    cols,
                    changes
                        .iter()
                        .map(|r| project(&exprs, &split(r?)?.3, &ctx))
                        .collect::<Result<_>>()?,
                ))
            }
        };
        Ok(Written { count, returning })
    }
}

/// Applies changes `(table number, key, old, new)` of [`Writer::targets`]:
/// in place, or — a partitioned table's row whose new key is another
/// partition's — moved there (deleted, then inserted).
pub(crate) fn apply_updates(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    w: &Writer,
    changes: Vec<(usize, Vec<u8>, Row, Row)>,
    fin: &Finish,
) -> Result<()> {
    if crate::routines::touched_any() {
        for (i, target) in w.targets().iter().enumerate() {
            let keys = changes.iter().filter(|c| c.0 == i).map(|c| &c.1[..]);
            crate::routines::untouched(target, keys)?;
        }
    }
    let Some((_, parts)) = &w.partitions else {
        let chunk: Vec<(Vec<u8>, Row, Row)> =
            changes.into_iter().map(|(_, k, o, n)| (k, o, n)).collect();
        return update_rows(txn, reg, w, &chunk);
    };
    let mut stay: Vec<Vec<(Vec<u8>, Row, Row)>> = vec![Vec::new(); parts.len()];
    let mut leave: Vec<Vec<(Vec<u8>, Row)>> = vec![Vec::new(); parts.len()];
    let mut arrive: Vec<Vec<Row>> = vec![Vec::new(); parts.len()];
    for (ti, key, old, new) in changes {
        let to = w.partition_of(&new)?.expect("partitioned");
        if to == ti {
            stay[ti].push((key, old, new));
        } else {
            // (It goes and comes: as a delete's row, and an insert's.)
            if !may_delete(txn, reg, parts[ti].triggers.as_ref(), &old)? {
                continue;
            }
            let new = match &parts[to].triggers {
                Some(on) if on.before(Event::Insert) => fin.inserted(txn, reg, w, new)?,
                _ => Some(new),
            };
            leave[ti].push((key, old));
            arrive[to].extend(new);
        }
    }
    for (pw, rows) in parts.iter().zip(&leave) {
        if !rows.is_empty() {
            triggers::moving(|| delete_rows(txn, reg, &pw.table, rows))?;
        }
    }
    for (pw, rows) in parts.iter().zip(&stay) {
        if !rows.is_empty() {
            update_rows(txn, reg, pw, rows)?;
        }
    }
    for (pw, rows) in parts.iter().zip(arrive) {
        triggers::moving(|| insert_rows(txn, pw, rows))?;
    }
    Ok(())
}

/// A new row for [`insert_batch`]: built and checked already, its
/// storage's [`encode_new`](crate::storage::TableStorage::encode_new) form
/// if made beforehand, and its place (what an error at it names).
pub(crate) struct Built {
    pub row: Row,
    pub encoded: Option<Vec<u8>>,
    pub place: usize,
}

/// An error, and the place of the row it is at (`None`: at no one row).
type Failed = (Option<usize>, Error);

/// Stores new rows — built and checked already, handed over — and their
/// index entries, then checks their foreign keys: one path for `INSERT`,
/// `COPY` and rows an `UPDATE` moves between partitions (PLAN.md §M14.20
/// W3b).  A partitioned table's rows go to their partitions, routed by the
/// bounds; hidden row ids are taken for the batch at once; the rows go to
/// the storage at once ([`crate::storage::TableStorage::insert_batch`]);
/// each referenced key is checked once.  An error at a row goes through
/// `at` with the row's place — the first row's in their order, as a row
/// at a time would fail.  `fks`: whether to check the foreign keys (not
/// when the statement fails after these rows anyway: its own error is the
/// one, as the checks come at a statement's end).
pub(crate) fn insert_batch(
    txn: &mut dyn KvTxn,
    w: &Writer,
    rows: Vec<Built>,
    fks: bool,
    at: &dyn Fn(usize, Error) -> Error,
) -> Result<()> {
    store_batch(txn, w, rows, fks).map_err(|(place, e)| match place {
        Some(p) => at(p, e),
        None => e,
    })
}

/// The first of two errors, by the place of their rows (one at no row, a
/// foreign key's or the store's, is a later one).
fn first_failure(a: Option<Failed>, b: Failed) -> Failed {
    match a {
        Some(a) if a.0.is_some_and(|p| b.0.is_none_or(|q| p < q)) => a,
        _ => b,
    }
}

fn store_batch(
    txn: &mut dyn KvTxn,
    w: &Writer,
    rows: Vec<Built>,
    fks: bool,
) -> std::result::Result<(), Failed> {
    if rows.is_empty() {
        return Ok(());
    }
    if let Some((_, parts)) = &w.partitions {
        // Each row to its partition, in order — up to a row that fits none,
        // which fails after the rows before it.
        let mut by: Vec<Vec<Built>> = (0..parts.len()).map(|_| Vec::new()).collect();
        let mut fail = None;
        for b in rows {
            match w.partition_of(&b.row) {
                Ok(i) => by[i.expect("partitioned")].push(b),
                Err(e) => {
                    fail = Some((Some(b.place), e));
                    break;
                }
            }
        }
        // Of the partitions' errors, the first row's.
        let mut first: Option<Failed> = None;
        for (pw, rows) in parts.iter().zip(by) {
            if let Err(f) = store_batch(txn, pw, rows, fks) {
                first = Some(first_failure(first, f));
            }
        }
        return match (first, fail) {
            (Some(f), _) | (None, Some(f)) => Err(f),
            (None, None) => Ok(()),
        };
    }
    let t = w.write_table();
    let at_row = |place: usize| move |e: Error| (Some(place), e);
    let none = |e: Error| (None, e);
    let first_id = if t.primary_key.is_empty() {
        Some(catalog::next_rowids(txn, t, rows.len() as u64).map_err(none)?)
    } else {
        None
    };
    // The keys rows reference, and each row's key and index entries, made
    // before the rows are handed over — up to a row whose entries fail,
    // which fails after the rows before it.
    let fk_keys = (fks && !t.foreign_keys.is_empty())
        .then(|| crate::fk::child_keys(t, rows.iter().map(|b| (None, &b.row))));
    let indexed = !w.keys.btrees().is_empty();
    let kept = w.keys.has_methods();
    let mut embedded: Vec<Vec<u8>> = Vec::new();
    // The rows whose texts the chunk tables chunk.
    let mut chunked: Vec<Row> = Vec::new();
    let mut places = Vec::with_capacity(rows.len());
    let mut entries: Vec<(Vec<u8>, Vec<(usize, Vec<u8>, bool)>)> = Vec::new();
    let mut batch = Vec::with_capacity(rows.len());
    let mut fail = None;
    let told: Vec<Row> = match triggers::wants(w.triggers.as_ref(), &w.table, Event::Insert) {
        true => rows.iter().map(|b| b.row.clone()).collect(),
        false => Vec::new(),
    };
    for (i, b) in rows.into_iter().enumerate() {
        let key = row_key_of(t, &b.row, first_id.map(|f| f + i as i64));
        if indexed {
            let pk = pk_suffix(t, &key);
            match w.keys.entries(&*txn, t, &b.row, pk) {
                Ok(es) => entries.push((pk.to_vec(), es)),
                Err(e) => {
                    fail = Some((Some(b.place), e));
                    break;
                }
            }
        }
        if !w.parts.embeddings.is_empty() {
            embedded.push(pk_suffix(t, &key).to_vec());
        }
        if !w.chunked.is_empty() {
            chunked.push(b.row.clone());
        }
        places.push(b.place);
        batch.push(crate::storage::NewRow {
            key,
            row: b.row,
            encoded: b.encoded,
        });
    }
    // The rows, for the registered methods' indexes (handed over below).
    let news: Vec<(Vec<u8>, Row)> = if kept {
        batch
            .iter()
            .map(|r| (pk_suffix(t, &r.key).to_vec(), r.row.clone()))
            .collect()
    } else {
        Vec::new()
    };
    let stored = batch.len();
    let dup = w
        .storage
        .insert_batch(txn, t, batch, first_id.is_some())
        .map_err(none)?;
    // The unique entries' keys looked at together (a cluster reads them
    // in one round, not one a row); one held already, or put by a row
    // before, is a duplicate.
    let entries: Vec<_> = entries.into_iter().take(dup.unwrap_or(stored)).collect();
    let unique_keys: Vec<&[u8]> = entries
        .iter()
        .flat_map(|(_, es)| es.iter().filter(|e| e.2).map(|e| e.1.as_slice()))
        .collect();
    let mut held = Vec::new();
    if !unique_keys.is_empty() {
        txn.get_many(&unique_keys, &mut held)
            .map_err(|e| none(e.into()))?;
    }
    let mut held = held.into_iter();
    let mut put: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    for (i, (pk, es)) in entries.into_iter().enumerate() {
        for (j, k, unique) in es {
            if unique {
                let there = held.next().flatten().is_some();
                if there || !put.insert(k.clone()) {
                    return Err((Some(places[i]), duplicate(t, &t.indexes[j].name)));
                }
            }
            txn.put(&k, &pk).map_err(|e| none(e.into()))?;
        }
    }
    for (pk, row) in news.iter().take(dup.unwrap_or(stored)) {
        w.keys.keep(txn, t, None, Some((pk, row))).map_err(none)?;
    }
    // A job for each new row's vectors (its text made by the workers).
    for pk in embedded.iter().take(dup.unwrap_or(stored)) {
        for &(c, _) in &w.parts.embeddings {
            crate::embedding::enqueue_row(txn, t, c, pk).map_err(none)?;
        }
    }
    if let Some(i) = dup {
        return Err(at_row(places[i])(duplicate(t, &t.key_constraint())));
    }
    if let Some(f) = fail {
        return Err(f);
    }
    crate::storage::written(t);
    let on = w.triggers.as_ref();
    let news = told.iter().map(|r| (None, Some(r)));
    triggers::after(&*txn, on, &w.table, Event::Insert, news).map_err(none)?;
    if let Some(reg) = &w.registry {
        crate::chunk_tables::written(txn, reg, &w.chunked, chunked.iter().map(|r| (None, r)))
            .map_err(none)?;
    }
    if let Some(keys) = fk_keys {
        crate::fk::check_keys(&*txn, t, &keys).map_err(none)?;
    }
    Ok(())
}

/// Stores new rows (validated already), then checks their foreign keys
/// ([`insert_batch`]).
pub fn insert_rows(txn: &mut dyn KvTxn, w: &Writer, rows: Vec<Row>) -> Result<()> {
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(place, row)| Built {
            row,
            encoded: None,
            place,
        })
        .collect();
    insert_batch(txn, w, rows, true, &|_, e| e)
}

/// Replaces rows `(key, old, new)` (validated already) and their index
/// entries, then runs the foreign key checks and actions.
pub fn update_rows(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    w: &Writer,
    changes: &[(Vec<u8>, Row, Row)],
) -> Result<()> {
    let t = w.write_table();
    // A column's type being changed: the old rows with their hidden
    // values, whose shadow entries go.
    let extended: Vec<Row> = match &w.shadow {
        None => Vec::new(),
        Some(s) => changes
            .iter()
            .map(|(key, old, _)| {
                let mut o = old.clone();
                s.extend(&*txn, key, &mut o)?;
                Ok(o)
            })
            .collect::<Result<_>>()?,
    };
    for (n, (key, old, new)) in changes.iter().enumerate() {
        let old = extended.get(n).unwrap_or(old);
        let new_key = if t.primary_key.is_empty() {
            key.clone()
        } else {
            row_key_of(t, new, None)
        };
        if new_key != *key {
            if w.storage.exists(&*txn, t, &new_key, false)? {
                return Err(duplicate(t, &t.key_constraint()));
            }
            w.storage.remove(txn, t, key)?;
            w.storage.write(txn, t, &new_key, new, None)?;
        } else {
            w.storage.write(txn, t, key, new, Some(old))?;
        }
        let (old_pk, new_pk) = (pk_suffix(t, key), pk_suffix(t, &new_key));
        let mut olds = w.keys.entries(&*txn, t, old, old_pk)?;
        let news = w.keys.entries(&*txn, t, new, new_pk)?;
        for (i, nk, unique) in news {
            // The same entry there before: kept, or (the row moved)
            // pointed at the new key.  Matched by key, not by index — a
            // multi-valued index has several (PLAN.md §M15 D5); the old
            // entries left are dropped below (a row without its hidden
            // value has no shadow entry).
            if let Some(at) = olds.iter().position(|(j, k, _)| *j == i && *k == nk) {
                let (_, ok, old_unique) = olds.swap_remove(at);
                if old_pk == new_pk {
                    continue;
                }
                drop_entry(txn, &w.table, i, &ok, old_unique, old_pk)?;
            }
            if unique && txn.get(&nk)?.is_some() {
                return Err(duplicate(t, &t.indexes[i].name));
            }
            txn.put(&nk, new_pk)?;
        }
        for (i, ok, unique) in olds {
            drop_entry(txn, &w.table, i, &ok, unique, old_pk)?;
        }
        w.keys
            .keep(txn, t, Some((old_pk, old)), Some((new_pk, new)))?;
        // A changed text is a job; a moved row takes its job along.
        for (c, reads) in &w.parts.embeddings {
            if old_pk != new_pk {
                crate::embedding::moved(txn, t, *c, old_pk, new_pk)?;
            }
            if reads.iter().any(|&r| old[r] != new[r]) {
                crate::embedding::enqueue_row(txn, t, *c, new_pk)?;
            }
        }
    }
    crate::storage::written(t);
    let rows = changes.iter().map(|(_, o, n)| (Some(o), Some(n)));
    triggers::after(&*txn, w.triggers.as_ref(), &w.table, Event::Update, rows)?;
    crate::fk::check_children(&*txn, t, changes.iter().map(|(_, o, n)| (Some(o), n)))?;
    if !t.referenced_by.is_empty() {
        let changed: Vec<(Row, Option<Row>)> = changes
            .iter()
            .map(|(_, o, n)| (o.clone(), Some(n.clone())))
            .collect();
        crate::fk::parent_changed(txn, reg, t, &changed)?;
    }
    // Changed texts chunked again (a changed key moved the chunks above).
    if !w.chunked.is_empty() {
        crate::chunk_tables::written(
            txn,
            reg,
            &w.chunked,
            changes.iter().map(|(_, o, n)| (Some(o), n)),
        )?;
    }
    Ok(())
}

/// Deletes rows and their index entries, then runs the foreign key
/// actions of the tables referencing them.
pub fn delete_rows(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    t: &Table,
    rows: &[(Vec<u8>, Row)],
) -> Result<()> {
    let shadow = crate::retype::Shadow::of(&*txn, reg, t)?;
    // Indexes being built online: their entries too.
    let building = (shadow.is_none() && !t.building.is_empty()).then(|| t.with_building());
    let keys = match (&shadow, &building) {
        (Some(s), _) => IndexKeys::new(&*txn, reg, &s.view)?,
        (None, Some(b)) => IndexKeys::new(&*txn, reg, b)?,
        (None, None) => IndexKeys::new(&*txn, reg, t)?,
    };
    let storage = crate::matview::wrap(t, crate::changefeed::wrap(t, crate::storage::of(t)?));
    catalog::validate_table(&*txn, &t.name)?;
    let embedded: Vec<usize> = crate::embedding::columns_of(t).collect();
    // A column's type being changed: the rows with their hidden values,
    // whose shadow entries go.
    let extended: Vec<(Vec<u8>, Row)>;
    let rows = match &shadow {
        None => rows,
        Some(s) => {
            extended = rows
                .iter()
                .map(|(k, r)| {
                    let mut r = r.clone();
                    s.extend(&*txn, k, &mut r)?;
                    Ok((k.clone(), r))
                })
                .collect::<Result<_>>()?;
            &extended
        }
    };
    let defined = t;
    let t = match (&shadow, &building) {
        (Some(s), _) => &s.view,
        (None, Some(b)) => b,
        (None, None) => t,
    };
    for (key, row) in rows {
        storage.remove_row(txn, t, key, row)?;
        for &c in &embedded {
            crate::embedding::dequeue(txn, t, c, pk_suffix(t, key))?;
        }
        if t.indexes.is_empty() {
            continue;
        }
        let pk = pk_suffix(t, key);
        for (i, k, unique) in keys.entries(&*txn, t, row, pk)? {
            drop_entry(txn, defined, i, &k, unique, pk)?;
        }
        keys.keep(txn, t, Some((pk, row)), None)?;
    }
    crate::storage::written(t);
    let on = triggers::armed(&*txn, reg, defined)?;
    let olds = rows.iter().map(|(_, r)| (Some(r), None));
    triggers::after(&*txn, on.as_ref(), defined, Event::Delete, olds)?;
    if !t.referenced_by.is_empty() {
        let removed: Vec<(Row, Option<Row>)> =
            rows.iter().map(|(_, r)| (r.clone(), None)).collect();
        crate::fk::parent_changed(txn, reg, t, &removed)?;
    }
    Ok(())
}

/// `DELETE`.
#[allow(clippy::too_many_arguments)]
pub fn delete(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    alias: Option<&str>,
    using: &[ast::TableRef],
    filter: Option<&ast::Expr>,
    returning_items: &[SelectItem],
    params: &[Value],
    given: &[GivenCte],
) -> Result<Written> {
    let via =
        Binder::new(&*txn, reg)
            .checked()
            .through_only(table, !using.is_empty(), "DELETE … USING");
    let via = match via {
        Ok(None) => None,
        // (A view: its triggers may do it, whatever it is.)
        via => {
            if let Some(i) = triggers::instead::of(&*txn, reg, table, Event::Delete)? {
                return i.change(
                    txn,
                    reg,
                    alias,
                    &[],
                    using,
                    filter,
                    returning_items,
                    params,
                    given,
                );
            }
            via?
        }
    };
    let via = via.as_ref();
    let t = written_table(&*txn, table, via)?;
    crate::chunk_tables::refuse(&t, "delete from")?;
    crate::matview::refuse(&t, "delete from")?;
    if !using.is_empty() {
        return crate::joined::delete(
            txn,
            reg,
            &t,
            alias,
            using,
            filter,
            returning_items,
            params,
            given,
        );
    }
    let b = DeleteBound::new(&*txn, reg, t, alias, filter, returning_items, given, via)?;
    b.run(txn, reg, params)
}

/// A `DELETE` from one table bound: what it does, but for its parameters.
struct DeleteBound {
    table: Table,
    /// The tables its rows are in: a partitioned one's partitions.
    targets: Vec<Table>,
    access: Access,
    pred: Option<Expr>,
    using: Option<Expr>,
    ret: Returned,
}

impl DeleteBound {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ro: &dyn KvTxn,
        reg: &Registry,
        t: Table,
        alias: Option<&str>,
        filter: Option<&ast::Expr>,
        returning_items: &[SelectItem],
        given: &[GivenCte],
        via: Option<&Through>,
    ) -> Result<Self> {
        let mut binder = Binder::new(ro, reg).checked();
        binder.give_ctes(given)?;
        if let Some(v) = via {
            v.require(&binder, DELETE, None)?;
        } else if let Some(c) = binder.checker() {
            c.require(ro, Kind::Table, &t.name, DELETE, None)?;
        }
        let (access, pred) = bind_filter(&mut binder, &t, alias, filter, via)?;
        let ret = returning_as(&mut binder, returning_items, &t, alias, via)?;
        let using = as_writer(via, || {
            row_policy(&binder, &t, crate::policies::Command::Delete)
        })?;
        Ok(Self {
            using: shown(via, using),
            // A partitioned table's rows are its partitions'.
            targets: match &t.partition_by {
                None => vec![t.clone()],
                Some(_) => crate::partition::partitions(ro, &t)?,
            },
            table: t,
            access,
            pred,
            ret,
        })
    }

    fn run(&self, txn: &mut dyn KvTxn, reg: &Registry, params: &[Value]) -> Result<Written> {
        let Self {
            table: t,
            targets,
            access,
            pred,
            using,
            ..
        } = self;
        let ret = self.ret.clone();
        let (rows, _op) = {
            let ro: &dyn KvTxn = &*txn;
            let op = Operation::begin(ro, reg, t, &[Event::Delete], Vec::new())?;
            let mut ctx = Ctx::new(ro, reg, params);
            // Only the rows' keys wanted: found so.
            if ret.is_none()
                && using.is_none()
                && triggers::armed(ro, reg, t)?.is_none()
                && deletes_by_key(ro, t)?
                && let Some(keys) = matching_keys(t, access, pred.as_ref(), &mut ctx)?
            {
                let count = keys.len() as u64;
                crate::routines::settle(txn)?;
                let mut chunk = Vec::with_capacity(CHUNK);
                for r in keys {
                    chunk.push(take_key(&mut r?, 0)?);
                    if chunk.len() == CHUNK {
                        delete_keys(txn, t, &mut chunk)?;
                    }
                }
                delete_keys(txn, t, &mut chunk)?;
                return Ok(Written {
                    count,
                    returning: None,
                });
            }
            let ctx = ctx;
            // One table: its rows as found (each its key, then its values);
            // partitions': each also with its partition's number first.
            let rows = if let [target] = &targets[..] {
                secure_rows(target, access, using.as_ref(), pred.as_ref(), &ctx)?
            } else {
                let mut rows = crate::spill::Stash::new();
                for (ti, target) in targets.iter().enumerate() {
                    for r in secure_rows(target, access, using.as_ref(), pred.as_ref(), &ctx)?
                        .into_iter()
                    {
                        let mut row = vec![Value::Int(ti as i64)];
                        row.extend(r?);
                        rows.push(row)?;
                    }
                }
                rows.seal()?
            };
            (rows, op)
        };
        crate::routines::settle(txn)?;
        let on: Vec<Option<Arc<OnTable>>> = targets
            .iter()
            .map(|t| triggers::armed(&*txn, reg, t))
            .collect::<Result<_>>()?;
        let armed = || on.iter().flatten().filter(|on| on.before(Event::Delete));
        let before = armed().next().is_some();
        let together = armed().map(|on| on.together()).min().unwrap_or(CHUNK);
        let mut count = rows.len() as u64;
        let one = targets.len() == 1;
        let split = |mut r: Row| -> Result<(usize, Vec<u8>, Row)> {
            let (ti, at) = if one { (0, 0) } else { (table_number(&r)?, 1) };
            let key = take_key(&mut r, at)?;
            r.drain(..=at);
            Ok((ti, key, r))
        };
        let mut by: Vec<Vec<(Vec<u8>, Row)>> = vec![Vec::new(); targets.len()];
        let flush = |txn: &mut dyn KvTxn, by: &mut Vec<Vec<(Vec<u8>, Row)>>| -> Result<()> {
            for (target, chunk) in targets.iter().zip(by.iter_mut()) {
                if !chunk.is_empty() {
                    crate::routines::untouched(target, chunk.iter().map(|(k, _)| &k[..]))?;
                    delete_rows(txn, reg, target, chunk)?;
                    chunk.clear();
                }
            }
            Ok(())
        };
        let (each, mut kept) = consume_or_keep(rows, ret.is_some() && !before);
        let mut out = crate::spill::Stash::new();
        let mut n = 0;
        for r in each {
            let r = r?;
            let again = (before && ret.is_some()).then(|| r.clone());
            let (ti, key, row) = split(r)?;
            if before && !may_delete(txn, reg, on[ti].as_ref(), &row)? {
                count -= 1;
                continue;
            }
            if let Some(r) = again {
                out.push(r)?;
            }
            by[ti].push((key, row));
            n += 1;
            if n % together == 0 {
                flush(txn, &mut by)?;
            }
        }
        flush(txn, &mut by)?;
        if before {
            kept = Some(std::rc::Rc::new(out.seal()?));
        }
        let returning = match ret {
            None => None,
            Some((exprs, cols)) => {
                let ctx = Ctx::new(&*txn, reg, params);
                let rows = kept.ok_or_else(|| Error::internal("the rows RETURNING reads"))?;
                Some((
                    cols,
                    rows.iter()
                        .map(|r| project(&exprs, &split(r?)?.2, &ctx))
                        .collect::<Result<_>>()?,
                ))
            }
        };
        Ok(Written { count, returning })
    }
}

/// A write bound, checked and planned: what a session keeps of it by its
/// text while the catalog holds ([`crate::catalog_cache`]), as it keeps a
/// query's plan (gh #74: a routine's `INSERT` spent four fifths of its
/// time binding the same again).
pub(crate) struct KeptWrite {
    /// The statement (an entry is used for the same one only).
    stmt: ast::Statement,
    /// `None`: it is bound each time (through a view, by other tables'
    /// rows, a table whose definition is being changed, …).
    bound: Option<OneTable>,
    /// The tables its privilege checks looked at.
    touched: Vec<String>,
}

enum OneTable {
    Insert(Box<InsertBound>),
    Update(Box<UpdateBound>),
    Delete(Box<DeleteBound>),
}

impl KeptWrite {
    /// `stmt`, kept by `text`.
    pub(crate) fn of(
        txn: &dyn KvTxn,
        reg: &Registry,
        stmt: &ast::Statement,
        text: &str,
    ) -> Result<Arc<Self>> {
        crate::catalog_cache::memo_fitting(
            txn,
            crate::catalog_cache::Part::Write,
            text,
            |k: &Arc<Self>| k.stmt == *stmt,
            || {
                let before = crate::audit::noted();
                let (bound, once) = crate::matview::binding(|| OneTable::bind(txn, reg, stmt));
                let mut touched = crate::audit::noted();
                touched.retain(|t| !before.contains(t));
                Ok(Arc::new(Self {
                    stmt: stmt.clone(),
                    bound: bound?.filter(|_| !once),
                    touched: touched.into_iter().collect(),
                }))
            },
        )
    }

    /// Runs it (`None`: it is to be bound).
    pub(crate) fn run(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        params: &[Value],
    ) -> Result<Option<Written>> {
        let Some(bound) = &self.bound else {
            return Ok(None);
        };
        // What its checks looked at (for the audit log).
        for t in &self.touched {
            crate::audit::touched(t);
        }
        match bound {
            OneTable::Insert(b) => {
                b.writer.validated(&*txn)?;
                b.run(txn, reg, None, params)
            }
            OneTable::Update(b) => {
                b.writer.validated(&*txn)?;
                b.run(txn, reg, None, params)
            }
            OneTable::Delete(b) => b.run(txn, reg, params),
        }
        .map(Some)
    }
}

impl OneTable {
    fn bind(txn: &dyn KvTxn, reg: &Registry, stmt: &ast::Statement) -> Result<Option<Self>> {
        use ast::Statement::{Delete, Insert, Update};
        let table = match stmt {
            Insert { table, .. } => table,
            Update { table, from, .. } if from.is_empty() => table,
            Delete { table, using, .. } if using.is_empty() => table,
            _ => return Ok(None),
        };
        // (No table: a view, a foreign table, or an error to be said.)
        let Some(t) = catalog::get_table(txn, table)? else {
            return Ok(None);
        };
        if t.converting.is_some()
            || !t.building.is_empty()
            || !t.validating.is_empty()
            || t.collection
            || t.materialized.is_some()
            // (Its writer notes each bucket it changes once: a statement's.)
            || !t.aggregates.is_empty()
            || crate::stream::is_stream(&t)
            || crate::embedding::columns_of(&t).next().is_some()
        {
            return Ok(None);
        }
        Ok(Some(match stmt {
            Insert {
                alias,
                columns,
                overriding,
                source,
                on_conflict,
                returning,
                ..
            } => Self::Insert(Box::new(InsertBound::new(
                txn,
                reg,
                t,
                alias.as_deref(),
                columns,
                *overriding,
                source,
                on_conflict.as_deref(),
                returning,
                &[],
                None,
            )?)),
            Update {
                alias,
                assignments,
                filter,
                returning,
                ..
            } => {
                for (name, _) in assignments {
                    if let Some(c) = t.column(name)
                        && crate::chunk_tables::derives(&t, c)
                    {
                        return Ok(None);
                    }
                }
                Self::Update(Box::new(UpdateBound::new(
                    txn,
                    reg,
                    t,
                    alias.as_deref(),
                    assignments,
                    filter.as_ref(),
                    returning,
                    &[],
                    None,
                )?))
            }
            Delete {
                alias,
                filter,
                returning,
                ..
            } => {
                crate::chunk_tables::refuse(&t, "delete from")?;
                Self::Delete(Box::new(DeleteBound::new(
                    txn,
                    reg,
                    t,
                    alias.as_deref(),
                    filter.as_ref(),
                    returning,
                    &[],
                    None,
                )?))
            }
            _ => return Ok(None),
        }))
    }
}

/// Whether a `DELETE` from `t` needs no more of a row than its key: a
/// table stored in rows (no column copy, no column's type being changed,
/// not partitioned), with a primary key, nothing derived from its rows —
/// no secondary index, no referencing foreign key, no embedding column —
/// and no value stored out of line that this transaction sees (a row it
/// deletes that another made long since conflicts with that write).
///
/// Issue #7: a tenth of a million-row table deleted spent ~40 ms on its
/// rows — built on the scan's workers, stashed, read back, each value
/// encoded again to see whether it was stored out of line — where only
/// their keys were deleted.
fn deletes_by_key(txn: &dyn KvTxn, t: &Table) -> Result<bool> {
    if t.storage != "row"
        || !t.columnar.is_empty()
        || t.converting.is_some()
        || t.partition_by.is_some()
        || t.primary_key.is_empty()
        || !t.indexes.is_empty()
        || !t.building.is_empty()
        || !t.referenced_by.is_empty()
        || !t.changefeeds.is_empty()
        || !t.aggregates.is_empty()
        || crate::sync::follows_writes(t)
        || crate::embedding::columns_of(t).next().is_some()
    {
        return Ok(false);
    }
    let p = t.index_prefix(crate::large::LARGE_INDEX);
    let end = nucleus_kv::prefix_end(&p).expect("an index prefix");
    Ok(txn
        .first(
            std::ops::Bound::Included(&p),
            std::ops::Bound::Excluded(&end),
        )?
        .is_none())
}

/// The keys of `t`'s rows matching `filter`, each a row of one value
/// (as [`exec::keyed`] makes it): the scan reads only the primary key's
/// and the filter's columns, in parallel where it can.  `None` where the
/// vectorized executor cannot run the scan.
fn matching_keys(
    t: &Table,
    access: &Access,
    filter: Option<&Expr>,
    ctx: &mut Ctx,
) -> Result<Option<crate::spill::Stored>> {
    let plan = Plan::Project {
        input: Box::new(Plan::Scan {
            table: t.clone(),
            access: access.clone(),
            filter: filter.cloned(),
            estimate: None,
        }),
        exprs: t.primary_key.iter().map(|&c| Expr::Column(c)).collect(),
    };
    ctx.needed = crate::prune::needed(&plan);
    let Some(rows) = crate::vector::rows(&plan, ctx, None)? else {
        return Ok(None);
    };
    let mut s = crate::spill::Stash::new();
    for r in rows {
        s.push(vec![Value::Bytea(catalog::row_key(t, &r?).into())])?;
    }
    Ok(Some(s.seal()?))
}

/// Deletes the rows under `keys` (as [`deletes_by_key`] allows), and
/// empties it.
fn delete_keys(txn: &mut dyn KvTxn, t: &Table, keys: &mut Vec<Vec<u8>>) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    crate::routines::untouched(t, keys.iter().map(|k| &k[..]))?;
    catalog::validate_table(&*txn, &t.name)?;
    for k in keys.drain(..) {
        txn.delete(&k)?;
    }
    crate::storage::written(t);
    Ok(())
}

/// A stash's rows to apply — consumed, or, when `keep` (`RETURNING` reads
/// them again), read from the stash kept.
#[allow(clippy::type_complexity)]
fn consume_or_keep(
    rows: crate::spill::Stored,
    keep: bool,
) -> (
    Box<dyn Iterator<Item = Result<Row>>>,
    Option<std::rc::Rc<crate::spill::Stored>>,
) {
    if keep {
        let rows = std::rc::Rc::new(rows);
        (rows.iter(), Some(rows))
    } else {
        (rows.into_iter(), None)
    }
}

/// The table number a stashed write's row starts with.
pub(crate) fn table_number(r: &Row) -> Result<usize> {
    match r.first() {
        Some(Value::Int(ti)) => Ok(*ti as usize),
        _ => Err(Error::internal("a stashed write without its table")),
    }
}

/// The key a stashed write's row holds at `at` (as [`exec::keyed`] puts
/// it), taken out.
pub(crate) fn take_key(r: &mut Row, at: usize) -> Result<Vec<u8>> {
    match r.get_mut(at).map(|v| std::mem::replace(v, Value::Null)) {
        Some(Value::Bytea(k)) => Ok(k.to_vec()),
        _ => Err(Error::internal("a stashed write without its key")),
    }
}

/// Removes index entry `k` of the row with primary key bytes `pk` from the
/// `i`-th index of `t`'s writers (its indexes, then those being built
/// online).  A unique entry of an index being built is removed only when
/// it is the row's: it may be another row's of the same value, which the
/// build has yet to find a duplicate (`crate::online_index`).  That look
/// is validated: an entry the build writes after this transaction's
/// snapshot — the row's, which this one would then leave — fails its
/// commit, where a removal would have met the build's write.
pub(crate) fn drop_entry(
    txn: &mut dyn KvTxn,
    t: &Table,
    i: usize,
    k: &[u8],
    unique: bool,
    pk: &[u8],
) -> Result<()> {
    if unique && i >= t.indexes.len() && txn.get_validated(k)?.as_deref() != Some(pk) {
        return Ok(());
    }
    Ok(txn.delete(k)?)
}

/// Makes table `t`'s rows, as this transaction's snapshot has them, a
/// premise of its commit: the commit fails (`40001`; an autocommit
/// statement is run again) if another wrote to the table after the
/// snapshot — at any isolation level.  For DDL that depends on the rows or
/// changes their layout (an index built, a check or `NOT NULL` checked,
/// rows rewritten for a column added, dropped or retyped): a write
/// committed meanwhile was made under the old definition, which the
/// table's validated definition did not stop (the new one commits with the
/// DDL), and would keep no index entries, break the constraint, or hold a
/// row of the old layout.
pub fn rows_are_premise(txn: &dyn KvTxn, t: &Table) -> Result<()> {
    let mut start = t.index_prefix(0);
    start.truncate(start.len() - 4); // every key of the table's
    if let Some(end) = nucleus_kv::prefix_end(&start) {
        txn.validate_range(&start, &end)?;
    }
    Ok(())
}

/// Writes the entries of a new index for every existing row: the rows
/// read with only the index's columns decoded — in parts of the table on
/// the statement's workers, a round of parts at a time (so memory stays
/// within a round's entries and the sort's `work_mem`) — and its entries
/// sorted and written in key order ([`IndexBuild`]).
pub fn backfill_index(txn: &mut dyn KvTxn, reg: &Registry, table: &Table, i: usize) -> Result<()> {
    rows_are_premise(&*txn, table)?;
    // The new index's keys: none yet, and no other transaction sees the
    // index before this one commits.
    let prefix = table.index_prefix(table.indexes[i].id);
    if let Some(end) = nucleus_kv::prefix_end(&prefix) {
        txn.fresh(&prefix, &end);
    }
    if let Some(m) = crate::index_method::of(&table.indexes[i])? {
        return m.build(txn, reg, table, i);
    }
    let keys = IndexKeys::new(&*txn, reg, table)?;
    let storage = crate::storage::of(table)?;
    let mut wanted = vec![false; table.columns.len()];
    for c in table.indexes[i].reads() {
        wanted[c] = true;
    }
    let rows_prefix = table.index_prefix(0);
    let rows_end = nucleus_kv::prefix_end(&rows_prefix);
    // The entries of the rows in `[start, end)`, each given to `to`.
    let part = |ro: &dyn KvTxn,
                start: Vec<u8>,
                end: Option<Vec<u8>>,
                to: &mut dyn FnMut(&[u8], &[u8], bool) -> Result<()>|
     -> Result<()> {
        // Each row read charges the statement's budget, 64 at a time: a
        // build stops at its `statement_timeout` (on the workers too) as a
        // scan does.
        let mut uncharged = 0;
        for r in storage.rows(crate::storage::Scan {
            txn: ro,
            table,
            start,
            end,
            wanted: Some(&wanted),
            validated: false,
            bounds: Vec::new(),
            dicts: Vec::new(),
            fragment: None,
        })? {
            let (key, row) = r?;
            uncharged += 1;
            if uncharged == 64 {
                crate::budget::charge_scans(64)?;
                uncharged = 0;
            }
            let pk = pk_suffix(table, &key);
            for (k, unique) in keys.entry(ro, table, &row, pk, i)? {
                to(&k, pk, unique)?;
            }
        }
        crate::budget::charge_scans(uncharged)
    };
    let mut build = IndexBuild::new(vec![i]);
    {
        let ro: &dyn KvTxn = &*txn;
        let workers = crate::budget::workers();
        let shared = ro.shared().filter(|_| workers > 1);
        let cuts = match shared {
            Some(_) => storage.split_points(
                ro,
                table,
                &rows_prefix,
                rows_end.as_deref(),
                BUILD_PARTS,
                false,
            )?,
            None => Vec::new(),
        };
        if let (Some(shared), false) = (shared, cuts.is_empty()) {
            let mut bounds = Vec::with_capacity(cuts.len() + 1);
            let mut from = rows_prefix.clone();
            for c in cuts {
                bounds.push((from, Some(c.clone())));
                from = c;
            }
            bounds.push((from, rows_end.clone()));
            let ctx = Ctx::new(ro, reg, &[]);
            for round in bounds.chunks(workers) {
                let got =
                    crate::vector::on_workers(&ctx, shared, workers, round.len(), true, &|w, m| {
                        let (start, end) = round[m].clone();
                        let mut out = Entries::default();
                        part(w.txn, start, end, &mut |k, pk, u| {
                            out.push(k, pk, u);
                            Ok(())
                        })?;
                        Ok(out)
                    });
                for entries in got {
                    let entries = entries
                        .ok_or_else(|| Error::internal("a part of an index build did not run"))??;
                    build.extend(0, entries)?;
                }
            }
        } else {
            let s = &mut build.sorters[0];
            part(
                ro,
                rows_prefix.clone(),
                rows_end.clone(),
                &mut |k, pk, u| {
                    s.entries.push(k, pk, u);
                    s.spill_past_budget()
                },
            )?;
        }
    }
    build.write(txn, table, &|name| {
        Error::unique_violation(format!(
            "could not create unique index \"{name}\": key is duplicated"
        ))
    })
}

/// Parts of a table an index build reads at most (each a worker's turn):
/// many, so a round of them is a small share of a large table.
const BUILD_PARTS: usize = 1024;

/// Every key of a table — its rows' and its indexes' — written again in
/// the current key encoding (an upgrade from an older one; the decoder
/// reads both).
pub fn rewrite_keys(txn: &mut dyn KvTxn, reg: &Registry, table: &Table) -> Result<()> {
    let keys = IndexKeys::new(&*txn, reg, table)?;
    let storage = crate::storage::of(table)?;
    let prefix = table.data_prefix();
    let end = nucleus_kv::prefix_end(&prefix).expect("table prefix");
    let primary = table.index_prefix(0);
    let primary_end = nucleus_kv::prefix_end(&primary);
    let mut rows = crate::spill::Stash::new();
    for r in storage.rows(crate::storage::Scan {
        txn: &*txn,
        table,
        start: primary,
        end: primary_end,
        wanted: None,
        validated: false,
        bounds: Vec::new(),
        dicts: Vec::new(),
        fragment: None,
    })? {
        let (k, row) = r?;
        rows.push(exec::keyed(k, row))?;
    }
    let rows = rows.seal()?;
    catalog::delete_range(txn, &prefix, Some(&end))?;
    let mut build = IndexBuild::new(keys.btrees().to_vec());
    for r in rows.into_iter() {
        let (old_key, row) = exec::unkeyed(r?)?;
        let key = if table.primary_key.is_empty() {
            old_key // a hidden row id: an integer, encoded as before
        } else {
            row_key_of(table, &row, None)
        };
        storage.write(txn, table, &key, &row, None)?;
        build.add(&keys, &*txn, table, &row, pk_suffix(table, &key))?;
    }
    build.write(txn, table, &|name| duplicate(table, name))?;
    crate::storage::written(table);
    build_methods(txn, reg, table, &keys)
}

/// Builds every registered method's index of `table` again, over its rows
/// as now written (their prefixes emptied with the table's).
fn build_methods(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &Table,
    keys: &IndexKeys,
) -> Result<()> {
    for (i, m) in &keys.methods {
        m.build(txn, reg, table, *i)?;
    }
    Ok(())
}

/// Replaces every row of `table` (as now defined) with `rows` — each with
/// the key it had, which a table with a primary key computes afresh —
/// and writes their index entries; duplicates of a key or a unique index
/// are refused.
pub fn replace_rows(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &Table,
    rows: crate::spill::Stored,
) -> Result<()> {
    let prefix = table.data_prefix();
    let end = nucleus_kv::prefix_end(&prefix).expect("table prefix");
    catalog::delete_range(txn, &prefix, Some(&end))?;
    let keys = IndexKeys::new(&*txn, reg, table)?;
    let storage = crate::storage::of(table)?;
    let mut build = IndexBuild::new(keys.btrees().to_vec());
    for r in rows {
        let (old_key, row) = exec::unkeyed(r?)?;
        let key = if table.primary_key.is_empty() {
            old_key
        } else {
            row_key_of(table, &row, None)
        };
        if storage.exists(&*txn, table, &key, false)? {
            return Err(duplicate(table, &table.key_constraint()));
        }
        storage.write(txn, table, &key, &row, None)?;
        build.add(&keys, &*txn, table, &row, pk_suffix(table, &key))?;
    }
    build.write(txn, table, &|name| duplicate(table, name))?;
    crate::storage::written(table);
    build_methods(txn, reg, table, &keys)
}

/// Every row of a table rewritten with its last column — just added —
/// given its default, made for each row (a volatile one's values differ),
/// and the row checked (the column's `CHECK`, `NOT NULL`).
pub fn rewrite_rows(txn: &mut dyn KvTxn, reg: &Registry, table: &Table) -> Result<()> {
    let w = Writer::new(&*txn, reg, table.clone())?;
    let last = table.columns.len() - 1;
    let rows = {
        let ctx = Ctx::new(&*txn, reg, &[]);
        let mut rows = crate::spill::Stash::new();
        for r in exec::matching(table, &Access::Full, None, &ctx)? {
            let (key, mut row) = r?;
            row[last] = w.default_of(last, &ctx)?;
            w.validate(&row, &ctx)?;
            rows.push(exec::keyed(key, row))?;
        }
        rows.seal()?
    };
    let storage = crate::storage::of(table)?;
    for r in rows.into_iter() {
        let (key, filled) = exec::unkeyed(r?)?;
        let mut row = filled.clone();
        row[last] = Value::Null;
        storage.write(txn, table, &key, &filled, Some(&row))?;
    }
    crate::storage::written(table);
    Ok(())
}

/// Every row of a table rewritten with its last column — a stored
/// generated column, just added — computed (and the row checked).
pub fn generate_rows(txn: &mut dyn KvTxn, reg: &Registry, table: &Table) -> Result<()> {
    let w = Writer::new(&*txn, reg, table.clone())?;
    let last = table.columns.len() - 1;
    let rows = {
        let ctx = Ctx::new(&*txn, reg, &[]);
        let mut rows = crate::spill::Stash::new();
        for r in exec::matching(table, &Access::Full, None, &ctx)? {
            let (key, mut row) = r?;
            w.complete(&mut row, &ctx)?;
            rows.push(exec::keyed(key, row))?;
        }
        rows.seal()?
    };
    for r in rows.into_iter() {
        let (key, row) = exec::unkeyed(r?)?;
        let mut old = row.clone();
        old[last] = Value::Null;
        w.storage.write(txn, table, &key, &row, Some(&old))?;
    }
    crate::storage::written(table);
    Ok(())
}

/// Refuses what a table's generated columns may not be: an expression
/// reading a generated column, calling a volatile function or holding a
/// subquery; a generated column in the partitioning.
pub fn check_generated(txn: &dyn KvTxn, reg: &Registry, t: &Table) -> Result<()> {
    let scope = table_scope(t);
    for (c, col) in t.columns.iter().enumerate() {
        let Some(g) = &col.generated else {
            continue;
        };
        let e = Binder::new(txn, reg)
            .expr(&parse_expr(g.expr())?, &scope)?
            .0;
        if e.has_subquery() {
            return Err(Error::feature(format!(
                "column \"{}\": a generation expression cannot use a subquery",
                col.name
            )));
        }
        let mut volatile = false;
        let mut models = false;
        e.walk(&mut |x| {
            if let Expr::Call(f, _) = x {
                volatile |= f.volatility() == crate::ext::Volatility::Volatile;
                models |= f.name() == "embed";
            }
        });
        // An embedding column's text is computed by the database's
        // worker, not as the role that wrote the row: a model called in it
        // would be called without that role's USAGE (§M14.22).  The
        // column's model is its USING.
        if models && matches!(g, crate::ast::Generated::Embedding { .. }) {
            return Err(Error::feature(format!(
                "column \"{}\": an embedding column's text cannot call a model (its model is USING)",
                col.name
            )));
        }
        if volatile {
            return Err(Error::invalid_object_definition(format!(
                "column \"{}\": a generation expression cannot call a volatile function: its value would not follow from the row",
                col.name
            )));
        }
        if let Some(r) = e
            .columns()
            .into_iter()
            .find(|&r| t.columns[r].generated.is_some())
        {
            return Err(Error::invalid_object_definition(format!(
                "column \"{}\": a generation expression cannot read generated column \"{}\"",
                col.name, t.columns[r].name
            )));
        }
        if t.partition_by
            .as_ref()
            .is_some_and(|p| p.columns.contains(&c))
        {
            return Err(Error::feature(format!(
                "generated column \"{}\" cannot be in the partitioning",
                col.name
            )));
        }
    }
    Ok(())
}

/// For `EXPLAIN` of a write: the scan it would do.
pub fn explain_scan(
    txn: &dyn KvTxn,
    reg: &Registry,
    table: &str,
    filter: Option<&ast::Expr>,
) -> Result<Plan> {
    let mut binder = Binder::new(txn, reg).checked();
    let via = binder.through(table)?;
    let via = via.as_ref();
    let t = written_table(txn, table, via)?;
    let (access, filter) = bind_filter(&mut binder, &t, None, filter, via)?;
    let filter = conjunction(shown(via, None).into_iter().chain(filter).collect());
    Ok(Plan::Scan {
        table: t,
        access,
        filter,
        estimate: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One index's entries: its prefix, then values like an integer's key
    /// (a tag, eight bytes with leading zeros) — many equal in their first
    /// sixteen bytes past it, so the bytes past those decide — and a
    /// primary key.
    fn entries(n: u64, distinct: u64) -> Entries {
        let mut e = Entries::default();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut k = vec![1, 0, 0, 0, 7, 0, 0, 0, 3];
            k.push(0x02);
            k.extend_from_slice(&(x % distinct).to_be_bytes());
            k.push(0x02);
            k.extend_from_slice(&(x >> 40).to_be_bytes());
            let pk = i.to_be_bytes();
            e.push(&k, &pk, i % 3 == 0);
        }
        e
    }

    fn sorted(e: &Entries) -> Vec<(Vec<u8>, Vec<u8>, bool)> {
        e.items
            .iter()
            .map(|it| (e.key(it).to_vec(), e.pk(it).to_vec(), it.unique()))
            .collect()
    }

    #[test]
    fn entries_sorted_on_threads_are_in_key_order() {
        for (n, distinct) in [(10, 5), (300_000, 1 << 40), (300_000, 300), (300_000, 1)] {
            let mut want = sorted(&entries(n, distinct));
            want.sort();
            // WASI has no threads (the browser edition).
            let threads: &[usize] = if cfg!(target_os = "wasi") {
                &[1]
            } else {
                &[1, 3, 8]
            };
            for &threads in threads {
                let mut e = entries(n, distinct);
                e.sort_on(threads);
                let got = sorted(&e);
                // Equal keys in no particular order: compared as sets of
                // their entries, the keys in order.
                assert!(
                    got.windows(2).all(|w| w[0].0 <= w[1].0),
                    "{n} {distinct} {threads}"
                );
                let mut got = got;
                got.sort();
                assert_eq!(got, want, "{n} {distinct} {threads}");
            }
        }
    }
}
