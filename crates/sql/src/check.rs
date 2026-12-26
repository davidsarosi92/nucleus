// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A consistency check of the SQL layer's data (PLAN.md principle 5): the
//! catalog, the rows and the index entries agree.  The crash tests run it
//! after every recovery.
//!
//! Checked, for every table: each row decodes, sits under its primary key
//! and keeps `NOT NULL`; each secondary index holds exactly the entries its
//! rows imply, and a unique index no duplicates; each value stored out of
//! line has all its chunks, and no chunks are left without one; every
//! foreign key finds its referenced row; and no keys exist for a table or
//! index the catalog does not have.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use nucleus_kv::{KvTxn, prefix_end};

use crate::catalog::{self, Table};
use crate::encoding::{encode_key, out_of_line};
use crate::error::Result;
use crate::exec::{pk_suffix, row_key_of};
use crate::types::{Row, Value};

/// Every inconsistency found, described; empty when the data is consistent.
pub fn check(txn: &dyn KvTxn, reg: &crate::ext::Registry) -> Result<Vec<String>> {
    let tables = catalog::tables(txn)?;
    let mut problems = Vec::new();
    let mut rows_of: BTreeMap<&str, Vec<Row>> = BTreeMap::new();
    for t in &tables {
        rows_of.insert(&t.name, check_table(txn, reg, t, &mut problems)?);
    }
    for t in &tables {
        // (One not validated may be broken by the rows older than it.)
        for fk in t.foreign_keys.iter().filter(|f| f.validated) {
            let Some(parent) = rows_of.get(fk.table.as_str()) else {
                problems.push(format!(
                    "{}: foreign key {} references missing table {}",
                    t.name, fk.name, fk.table
                ));
                continue;
            };
            let keys: BTreeSet<Vec<u8>> = parent
                .iter()
                .map(|r| encode_key(&pick(r, &fk.ref_columns)))
                .collect();
            for row in &rows_of[t.name.as_str()] {
                let vals = pick(row, &fk.columns);
                if !vals.iter().any(Value::is_null) && !keys.contains(&encode_key(&vals)) {
                    problems.push(format!(
                        "{}: row {row:?} breaks foreign key {}",
                        t.name, fk.name
                    ));
                }
            }
        }
    }
    // Keys of tables and indexes the catalog does not know.
    let known: BTreeMap<u32, BTreeSet<u32>> = tables
        .iter()
        .map(|t| {
            let own = crate::storage::of(t).map(|s| s.index_ids(t));
            // A column's type being changed: its shadow indexes, and the
            // indexes whose entries are being removed (`crate::retype`).
            let converting = t.converting.iter().flat_map(|cv| {
                cv.shadows
                    .iter()
                    .map(|s| s.id)
                    .chain(cv.stale.iter().copied())
            });
            let ids = own
                .unwrap_or_else(|_| vec![0])
                .into_iter()
                .chain(t.index_ids())
                .chain(converting);
            (t.id, ids.collect())
        })
        .collect();
    // A table being moved to another engine, or a move cut short: its
    // keys' copy under the new id (PLAN.md §M14.28 L3b), stale after a
    // crash — the next move removes it.
    let mut copies = BTreeSet::new();
    for t in &tables {
        copies.extend(catalog::moving_to(txn, t.id)?);
    }
    let data = [0x01u8];
    let end = prefix_end(&data).expect("data prefix");
    let mut seen = BTreeSet::new();
    for e in txn.scan(Bound::Included(&data), Bound::Excluded(&end))? {
        let (k, _) = e?;
        let id = |at: usize| {
            k.get(at..at + 4)
                .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        };
        let (Some(table), Some(index)) = (id(1), id(5)) else {
            problems.push(format!("malformed data key {k:?}"));
            continue;
        };
        if !known.get(&table).is_some_and(|ix| ix.contains(&index))
            && !copies.contains(&table)
            && seen.insert((table, index))
        {
            problems.push(format!(
                "keys of table id {table} index id {index}, which the catalog does not have"
            ));
        }
    }
    Ok(problems)
}

fn pick(row: &Row, columns: &[usize]) -> Vec<Value> {
    columns.iter().map(|&c| row[c].clone()).collect()
}

/// Checks one table's rows and indexes; returns its rows.
fn check_table(
    txn: &dyn KvTxn,
    reg: &crate::ext::Registry,
    t: &Table,
    problems: &mut Vec<String>,
) -> Result<Vec<Row>> {
    // A column's type being changed (`crate::retype`): before the cutover
    // the shadow indexes hold the entries of the rows' hidden values.
    let shadow = crate::retype::Shadow::of(txn, reg, t)?;
    // Indexes being built online (`crate::online_index`): their entries
    // so far must be their rows', some rows may have none yet.
    let building = (shadow.is_none() && !t.building.is_empty()).then(|| t.with_building());
    let built = t.indexes.len();
    let table = t;
    let t = match (&shadow, &building) {
        (Some(s), _) => &s.view,
        (None, Some(b)) => b,
        (None, None) => t,
    };
    let keys = crate::dml::IndexKeys::new(txn, reg, t)?;
    let mut rows = Vec::new();
    // Rows by primary key bytes, for the registered methods' indexes.
    let mut keyed = Vec::new();
    let mut expected: Vec<BTreeMap<Vec<u8>, Vec<u8>>> = vec![BTreeMap::new(); t.indexes.len()];
    let mut duplicated = std::collections::BTreeSet::new();
    // A sealed table's rows read (one whose key is destroyed does not:
    // its index entries are not extra).
    let sealed = table.storage == crate::sealed::SEALED;
    let mut read_pks = std::collections::HashSet::new();
    for (key, mut row) in crate::storage::of(table)?.check(txn, table, problems)? {
        if sealed {
            read_pks.insert(pk_suffix(t, &key).to_vec());
        }
        if shadow.is_some()
            && let Some(v) = crate::retype::stored_hidden(txn, table, &key)?
        {
            row.push(v);
        }
        if !t.primary_key.is_empty() && row_key_of(t, &row, None) != key {
            problems.push(format!(
                "{}: row {row:?} is not under its primary key",
                t.name
            ));
        }
        for (c, col) in t.columns.iter().enumerate() {
            if !col.nullable && row[c].is_null() {
                problems.push(format!("{}: row {row:?} has NULL in {}", t.name, col.name));
            }
        }
        let pk = pk_suffix(t, &key);
        if keys.has_methods() {
            keyed.push((pk.to_vec(), row.clone()));
        }
        for (i, k, _) in keys.entries(txn, t, &row, pk)? {
            match expected[i].insert(k.clone(), pk.to_vec()) {
                // A unique index being built may meet a duplicate (its
                // build fails): either row's entry may be there.
                Some(other) if building.is_some() && i >= built => {
                    duplicated.insert((k, other));
                }
                Some(_) => {
                    problems.push(format!(
                        "{}: row {row:?} duplicates another in unique index {}",
                        t.name, t.indexes[i].name
                    ));
                }
                None => {}
            }
        }
        row.truncate(table.columns.len());
        rows.push(row);
    }
    for (i, ix) in t.indexes.iter().enumerate() {
        if let Some(m) = crate::index_method::of(ix)? {
            m.check(txn, t, i, &keyed, problems)?;
        }
    }
    for &i in keys.btrees() {
        let want = &expected[i];
        let mut got: BTreeMap<Vec<u8>, Vec<u8>> = scan(txn, &t.index_prefix(t.indexes[i].id))?
            .into_iter()
            .collect();
        if sealed {
            let base = t.index_prefix(0);
            let mut unreadable = Vec::new();
            for (k, pk) in &got {
                if !read_pks.contains(pk) {
                    let mut row_key = base.clone();
                    row_key.extend_from_slice(pk);
                    if txn.get(&row_key)?.is_some() {
                        unreadable.push(k.clone());
                    }
                }
            }
            for k in unreadable {
                got.remove(&k);
            }
        }
        let partial = building.is_some() && i >= built;
        if partial {
            let extra = got.keys().filter(|k| !want.contains_key(*k)).count();
            let wrong = got
                .iter()
                .filter(|(k, v)| {
                    want.get(*k).is_some_and(|w| w != *v)
                        && !duplicated.contains(&((*k).clone(), (*v).clone()))
                })
                .count();
            if extra + wrong > 0 {
                problems.push(format!(
                    "{}: index {} being built has {extra} extra and {wrong} wrong entries",
                    t.name, t.indexes[i].name
                ));
            }
            continue;
        }
        if &got != want {
            let missing = want.keys().filter(|k| !got.contains_key(*k)).count();
            let extra = got.keys().filter(|k| !want.contains_key(*k)).count();
            let wrong = want
                .iter()
                .filter(|(k, v)| got.get(*k).is_some_and(|g| g != *v))
                .count();
            problems.push(format!(
                "{}: index {} has {missing} missing, {extra} extra and {wrong} wrong entries",
                t.name, t.indexes[i].name
            ));
        }
    }
    Ok(rows)
}

/// The entries under `prefix`.
fn scan(txn: &dyn KvTxn, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = prefix_end(prefix).expect("table prefix");
    txn.scan(Bound::Included(prefix), Bound::Excluded(&end))?
        .map(|e| e.map_err(Into::into))
        .collect()
}

/// The row storage's part ([`crate::storage::RowStorage`]): each row
/// decodes, and each value stored out of line has all its chunks, no
/// chunks left without one.  The rows, with their keys.
pub(crate) fn row_storage(
    txn: &dyn KvTxn,
    t: &Table,
    problems: &mut Vec<String>,
) -> Result<Vec<(Vec<u8>, Row)>> {
    rows_at(txn, t, 0, problems)
}

/// [`row_storage`] for rows in its format under index `index` (a column
/// table's delta store, §M14.20).
pub(crate) fn rows_at(
    txn: &dyn KvTxn,
    t: &Table,
    index: u32,
    problems: &mut Vec<String>,
) -> Result<Vec<(Vec<u8>, Row)>> {
    let mut rows = Vec::new();
    // Values stored out of line: the chunks' common prefix, and length.
    let large = t.index_prefix(crate::large::LARGE_INDEX);
    let mut out_of_line_values: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    for (key, value) in scan(txn, &t.index_prefix(index))? {
        if let Ok(refs) = out_of_line(&value) {
            for (c, len) in refs {
                let mut p = large.clone();
                p.extend_from_slice(pk_suffix(t, &key));
                p.extend_from_slice(&(c as u16).to_be_bytes());
                out_of_line_values.insert(p, u64::from(len));
            }
        }
        match crate::large::read_row(txn, t, &key, &value) {
            Ok(row) => rows.push((key, row)),
            Err(e) => problems.push(format!(
                "{}: row under {key:?} does not decode: {e}",
                t.name
            )),
        }
    }
    let mut chunks: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    for (k, v) in scan(txn, &large)? {
        let Some(owner) = k.get(..k.len().saturating_sub(4)) else {
            continue;
        };
        *chunks.entry(owner.to_vec()).or_default() += v.len() as u64;
    }
    if chunks != out_of_line_values {
        let orphans = chunks
            .keys()
            .filter(|k| !out_of_line_values.contains_key(*k))
            .count();
        let short = out_of_line_values
            .iter()
            .filter(|(k, len)| chunks.get(*k) != Some(*len))
            .count();
        problems.push(format!(
            "{}: {short} values stored out of line lack chunks, {orphans} have no row",
            t.name
        ));
    }
    Ok(rows)
}
