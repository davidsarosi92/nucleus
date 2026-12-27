// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Foreign keys: checks and referential actions, run at the end of each
//! statement (so a statement may insert a parent after its child, or
//! delete both); a deferred key's checks at the end of the transaction
//! ([`crate::deferred`]).
//!
//! - **Child side**: a new or changed row whose key columns are all
//!   non-NULL (MATCH SIMPLE) must find its referenced row — by a point
//!   lookup on the referenced table's primary key or unique index.
//! - **Parent side**: when a referenced row is deleted, or its referenced
//!   columns change, the referencing rows are found (through an index on
//!   the foreign key columns when there is one) and the action runs: fail
//!   (`NO ACTION`, `RESTRICT`), delete or update them (`CASCADE`), or set
//!   their columns to NULL or their defaults.  Cascaded writes run the same
//!   checks, recursively.
//! - **Concurrency**: both lookups are *validated reads*
//!   ([`KvTxn::get_validated`], [`KvTxn::scan_validated`]): a commit fails
//!   (`40001`) if another transaction changed what they read since its
//!   snapshot.  So a child inserted while its parent is deleted cannot
//!   both commit, at any isolation level — without blocking other
//!   children of the same parent.
//! - **`NOT VALID`** (PLAN.md §M30 A4): the rows there when it is added are
//!   not checked; every write is.  `VALIDATE CONSTRAINT` ([`validate`])
//!   reads one snapshot, holding up no writer: what is written meanwhile
//!   obeys the key already.

use nucleus_kv::KvTxn;

use crate::ast::{BinaryOp, FkAction};
use crate::binder::conjunction;
use crate::catalog::{self, ForeignKey, Table};
use crate::dml::{self, Writer};
use crate::encoding::encode_key;
use crate::error::{Error, Result};
use crate::exec;
use crate::expr::{Ctx, Expr};
use crate::ext::Registry;
use crate::optimizer::choose_access;
use crate::triggers::{self, Event, Operation};
use crate::types::{Row, Value};

/// Where a foreign key finds its referenced row: the primary index or a
/// unique index, and the order of `ref_columns` in that key.
pub fn referenced_key(
    parent: &Table,
    ref_columns: &[usize],
) -> Option<(Option<usize>, Vec<usize>)> {
    let same_set = |cols: &[usize]| {
        cols.len() == ref_columns.len() && cols.iter().all(|c| ref_columns.contains(c))
    };
    let order = |cols: &[usize]| -> Vec<usize> {
        cols.iter()
            .map(|c| ref_columns.iter().position(|r| r == c).expect("same set"))
            .collect()
    };
    if !parent.primary_key.is_empty() && same_set(&parent.primary_key) {
        return Some((None, order(&parent.primary_key)));
    }
    parent
        .indexes
        .iter()
        .position(|i| i.unique && i.key_columns().is_some_and(same_set))
        .map(|i| (Some(i), order(&parent.indexes[i].columns)))
}

/// The values of `cols` in `row`, unless one is NULL (MATCH SIMPLE: such a
/// row references nothing).
fn key_values(row: &[Value], cols: &[usize]) -> Option<Vec<Value>> {
    let vals: Vec<Value> = cols.iter().map(|&c| row[c].clone()).collect();
    (!vals.iter().any(Value::is_null)).then_some(vals)
}

/// Whether `parent` has a row whose `fk.ref_columns` equal `vals` (a
/// validated read, if `validated`).
pub(crate) fn parent_exists(
    txn: &dyn KvTxn,
    parent: &Table,
    fk: &ForeignKey,
    vals: &[Value],
    validated: bool,
) -> Result<bool> {
    let (index, order) = referenced_key(parent, &fk.ref_columns).ok_or_else(|| {
        Error::internal(format!(
            "foreign key \"{}\" lost its referenced key",
            fk.name
        ))
    })?;
    let ordered: Vec<Value> = order.iter().map(|&j| vals[j].clone()).collect();
    match index {
        None => {
            let key = catalog::row_key(parent, &ordered);
            crate::storage::of(parent)?.exists(txn, parent, &key, validated)
        }
        Some(i) => {
            // A unique entry with no NULLs is keyed by its values alone.
            let mut k = parent.index_prefix(parent.indexes[i].id);
            k.extend_from_slice(&encode_key(&ordered));
            Ok(if validated {
                txn.get_validated(&k)?
            } else {
                txn.get(&k)?
            }
            .is_some())
        }
    }
}

/// `table` lost, or changed, a key rows of `child` reference by `fk`.
pub(crate) fn violation_parent(table: &str, child: &Table, fk: &ForeignKey) -> Error {
    Error::foreign_key_violation(format!(
        "update or delete on table \"{table}\" violates foreign key constraint \"{}\" on table \"{}\"",
        fk.name, child.name
    ))
    .of_constraint(&child.name, &fk.name)
}

pub(crate) fn violation_child(child: &Table, fk: &ForeignKey, vals: &[Value]) -> Error {
    let cols: Vec<&str> = fk
        .columns
        .iter()
        .map(|&c| child.columns[c].name.as_str())
        .collect();
    let vals: Vec<String> = vals.iter().map(Value::render).collect();
    Error::foreign_key_violation(format!(
        "insert or update on table \"{}\" violates foreign key constraint \"{}\": key ({})=({}) is not present in table \"{}\"",
        child.name,
        fk.name,
        cols.join(", "),
        vals.join(", "),
        fk.table
    ))
    .of_constraint(&child.name, &fk.name)
}

/// Child side: every row in `rows` (new or changed rows of `child`) must
/// find the rows its foreign keys reference.  `changed` restricts the check
/// to foreign keys whose columns differ from the old row.
pub fn check_children<'r>(
    txn: &dyn KvTxn,
    child: &Table,
    rows: impl Iterator<Item = (Option<&'r Row>, &'r Row)> + Clone,
) -> Result<()> {
    check_keys(txn, child, &child_keys(child, rows))
}

/// The keys `rows` (new or changed rows of `child`, as
/// [`check_children`] takes them) reference by each of `child`'s foreign
/// keys — each key once, in the order first seen (PLAN.md §M14.20 W3b: a
/// load's rows reference few parents many times), so they can be checked
/// after the rows are handed to storage ([`check_keys`]).  Keys are told
/// apart by their key encoding, which is what the parent's lookup reads.
pub fn child_keys<'r>(
    child: &Table,
    rows: impl Iterator<Item = (Option<&'r Row>, &'r Row)> + Clone,
) -> Vec<Vec<Vec<Value>>> {
    child
        .foreign_keys
        .iter()
        .map(|fk| {
            let mut seen: std::collections::HashSet<Vec<u8>, crate::fasthash::FastBuild> =
                Default::default();
            let mut out = Vec::new();
            for (old, new) in rows.clone() {
                let Some(vals) = key_values(new, &fk.columns) else {
                    continue;
                };
                if old.is_some_and(|o| fk.columns.iter().all(|&c| o[c] == new[c])) {
                    continue; // the key did not change
                }
                if seen.insert(encode_key(&vals)) {
                    out.push(vals);
                }
            }
            out
        })
        .collect()
}

/// Checks that the parents of `keys` ([`child_keys`]) exist; a deferred
/// key's missing ones wait.
pub fn check_keys(txn: &dyn KvTxn, child: &Table, keys: &[Vec<Vec<Value>>]) -> Result<()> {
    for (fk, keys) in child.foreign_keys.iter().zip(keys) {
        if keys.is_empty() {
            continue;
        }
        let parent = if fk.table == child.name {
            child.clone()
        } else {
            catalog::table(txn, &fk.table)?
        };
        for vals in keys {
            if !parent_exists(txn, &parent, fk, vals, true)?
                && !crate::deferred::keep(child, fk, vals, false)?
            {
                return Err(violation_child(child, fk, vals));
            }
        }
    }
    Ok(())
}

/// The rows of `child` whose `fk.columns` equal `vals` (a validated scan).
pub(crate) fn referencing_rows(
    txn: &dyn KvTxn,
    reg: &Registry,
    child: &Table,
    fk: &ForeignKey,
    vals: &[Value],
) -> Result<Vec<(Vec<u8>, Row)>> {
    let (access, filter) = referencing(child, fk, vals);
    let mut ctx = Ctx::new(txn, reg, &[]);
    ctx.validated = true;
    exec::matching_rows(child, &access, filter.as_ref(), &ctx)
}

/// Whether there is one ([`referencing_rows`]).
pub(crate) fn is_referenced(
    txn: &dyn KvTxn,
    reg: &Registry,
    child: &Table,
    fk: &ForeignKey,
    vals: &[Value],
) -> Result<bool> {
    let (access, filter) = referencing(child, fk, vals);
    let mut ctx = Ctx::new(txn, reg, &[]);
    ctx.validated = true;
    let mut rows = exec::matching(child, &access, filter.as_ref(), &ctx)?;
    Ok(rows.next().transpose()?.is_some())
}

/// How the rows referencing `vals` are found, and told.
fn referencing(
    child: &Table,
    fk: &ForeignKey,
    vals: &[Value],
) -> (crate::plan::Access, Option<Expr>) {
    let preds: Vec<Expr> = fk
        .columns
        .iter()
        .zip(vals)
        .map(|(&c, v)| {
            Expr::Binary(
                BinaryOp::Eq,
                Box::new(Expr::Column(c)),
                Box::new(Expr::Literal(v.clone())),
            )
        })
        .collect();
    let access = choose_access(child, &preds, None);
    (access, conjunction(preds))
}

/// Parent side: rows of `parent` were deleted (`new` is `None`) or changed;
/// runs the referential actions of every foreign key referencing it.
pub fn parent_changed(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    parent: &Table,
    changes: &[(Row, Option<Row>)],
) -> Result<()> {
    for (child_name, fk_name) in &parent.referenced_by {
        let child = catalog::table(&*txn, child_name)?;
        let Some(fk) = child
            .foreign_keys
            .iter()
            .find(|f| &f.name == fk_name)
            .cloned()
        else {
            continue;
        };
        for (old, new) in changes {
            let Some(vals) = key_values(old, &fk.ref_columns) else {
                continue;
            };
            if let Some(new) = new
                && fk.ref_columns.iter().all(|&c| old[c] == new[c])
            {
                continue; // the referenced key did not change
            }
            // Another row may hold the key now (an UPDATE that swapped keys).
            let parent_now = catalog::table(&*txn, &parent.name)?;
            if parent_exists(&*txn, &parent_now, &fk, &vals, true)? {
                continue;
            }
            // The child's current definition (an earlier action may have
            // been on the same table).
            let child = catalog::table(&*txn, child_name)?;
            let rows = referencing_rows(&*txn, reg, &child, &fk, &vals)?;
            let action = if new.is_some() {
                fk.on_update
            } else {
                fk.on_delete
            };
            // (An action on no row is a statement, for its triggers.)
            let acts = !matches!(action, FkAction::NoAction | FkAction::Restrict);
            if rows.is_empty() && !(acts && triggers::armed(&*txn, reg, &child)?.is_some()) {
                continue;
            }
            match action {
                // (`RESTRICT` never waits.)
                FkAction::NoAction if crate::deferred::keep(&child, &fk, &vals, true)? => {}
                FkAction::NoAction | FkAction::Restrict => {
                    return Err(violation_parent(&parent.name, &child, &fk));
                }
                FkAction::Cascade if new.is_none() => {
                    let _op = Operation::cascade(txn, reg, &child, Event::Delete, Vec::new())?;
                    let on = triggers::armed(&*txn, reg, &child)?;
                    let mut gone = Vec::with_capacity(rows.len());
                    for (key, old) in rows {
                        if dml::may_delete(txn, reg, on.as_ref(), &old)? {
                            gone.push((key, old));
                        }
                    }
                    dml::delete_rows(txn, reg, &child, &gone)?;
                }
                _ => {
                    let set = fk.columns.clone();
                    let _op = Operation::cascade(txn, reg, &child, Event::Update, set)?;
                    let w = Writer::new(&*txn, reg, child.clone())?;
                    let mut changes = Vec::with_capacity(rows.len());
                    {
                        let ctx = Ctx::new(&*txn, reg, &[]);
                        for (key, old_child) in rows {
                            let mut row = old_child.clone();
                            for (j, &c) in fk.columns.iter().enumerate() {
                                row[c] = match action {
                                    FkAction::Cascade => dml::assign(
                                        ctx.txn,
                                        new.as_ref().expect("an update")[fk.ref_columns[j]].clone(),
                                        &child,
                                        c,
                                    )?,
                                    FkAction::SetNull => Value::Null,
                                    _ => w.default_of(c, &ctx)?,
                                };
                            }
                            changes.push((key, old_child, row));
                        }
                    }
                    let fin = dml::Finish {
                        check: &None,
                        via: None,
                        params: &[],
                    };
                    let mut whole = Vec::with_capacity(changes.len());
                    for (key, old, row) in changes {
                        if let Some(row) = fin.updated(txn, reg, &w, 0, &old, row)? {
                            whole.push((key, old, row));
                        }
                    }
                    let changes = whole;
                    dml::update_rows(txn, reg, &w, &changes)?;
                    if action == FkAction::SetDefault {
                        // The defaults must reference rows too (even when
                        // they equal the old values, whose row just went).
                        check_children(&*txn, &child, changes.iter().map(|(_, _, n)| (None, n)))?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Checks that every existing row of `child` satisfies `fk` (for
/// `ALTER TABLE … ADD FOREIGN KEY`).
pub fn validate_existing(
    txn: &dyn KvTxn,
    reg: &Registry,
    child: &Table,
    fk: &ForeignKey,
) -> Result<()> {
    holds(txn, reg, child, fk, true)
}

/// How many keys found a check remembers (a bound on its memory).
const KEYS_SEEN: usize = 1 << 16;

/// [`validate_existing`]; the parents' reads validated only if
/// `validated` (a key its writers obey already needs none).
fn holds(
    txn: &dyn KvTxn,
    reg: &Registry,
    child: &Table,
    fk: &ForeignKey,
    validated: bool,
) -> Result<()> {
    let parent = if fk.table == child.name {
        child.clone()
    } else {
        catalog::table(txn, &fk.table)?
    };
    let ctx = Ctx::new(txn, reg, &[]);
    let mut seen: std::collections::HashSet<Vec<u8>, crate::fasthash::FastBuild> =
        Default::default();
    for r in exec::matching(child, &crate::plan::Access::Full, None, &ctx)? {
        let (_, row) = r?;
        let Some(vals) = key_values(&row, &fk.columns) else {
            continue;
        };
        let key = encode_key(&vals);
        if seen.contains(&key) {
            continue;
        }
        if !parent_exists(txn, &parent, fk, &vals, validated)? {
            return Err(violation_child(child, fk, &vals));
        }
        if seen.len() < KEYS_SEEN {
            seen.insert(key);
        }
    }
    Ok(())
}

/// Checks that every row of `t` holds its constraint `name` (`VALIDATE
/// CONSTRAINT`), as `txn` reads them: `false` when it is known already.
fn check_rows(txn: &dyn KvTxn, reg: &Registry, t: &Table, name: &str) -> Result<bool> {
    if let Some(fk) = t.foreign_keys.iter().find(|f| f.name == name) {
        if fk.validated {
            return Ok(false);
        }
        holds(txn, reg, t, fk, false)?;
        return Ok(true);
    }
    if let Some((_, text)) = t.checks.iter().find(|c| c.0 == name) {
        if !t.unchecked.iter().any(|n| n == name) {
            return Ok(false);
        }
        check_holds(txn, reg, t, name, text)?;
        return Ok(true);
    }
    if catalog::constraints(std::slice::from_ref(t))
        .iter()
        .any(|c| c.name == name)
    {
        return Err(Error::wrong_object_type(format!(
            "cannot validate constraint \"{name}\" of relation \"{}\": it is not a foreign key or a check",
            t.name
        )));
    }
    Err(no_constraint(&t.name, name))
}

pub(crate) fn no_constraint(table: &str, name: &str) -> Error {
    Error::undefined_object(format!(
        "constraint \"{name}\" of relation \"{table}\" does not exist"
    ))
}

/// Checks that every row of `t` passes check `name`, `text`.
pub(crate) fn check_holds(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &Table,
    name: &str,
    text: &str,
) -> Result<()> {
    let check = crate::binder::Binder::new(txn, reg)
        .condition(&crate::parser::parse_expr(text)?, &dml::table_scope(t))?;
    let ctx = Ctx::new(txn, reg, &[]);
    for r in exec::matching(t, &crate::plan::Access::Full, None, &ctx)? {
        let (_, row) = r?;
        let env = crate::expr::Env {
            row: &row,
            outer: None,
            ctx: &ctx,
        };
        if check.eval(&env)?.truth()? == Some(false) {
            return Err(Error::check_violation(format!(
                "check constraint \"{name}\" of relation \"{}\" is violated by some row",
                t.name
            )));
        }
    }
    Ok(())
}

/// Constraint `name` of `t` recorded as held by every row.
fn mark_validated(txn: &mut dyn KvTxn, mut t: Table, name: &str) -> Result<()> {
    for fk in t.foreign_keys.iter_mut().filter(|f| f.name == name) {
        fk.validated = true;
    }
    t.unchecked.retain(|n| n != name);
    catalog::update_table(txn, &t)
}

/// `ALTER TABLE table VALIDATE CONSTRAINT name`, in a transaction block.
pub(crate) fn validate(txn: &mut dyn KvTxn, reg: &Registry, table: &str, name: &str) -> Result<()> {
    let t = catalog::table(&*txn, table)?;
    if check_rows(&*txn, reg, &t, name)? {
        mark_validated(txn, t, name)?;
    }
    Ok(())
}

/// The same on its own: the rows of one snapshot checked, no writer held
/// up (each obeys the constraint already, so what is written after the
/// snapshot holds it), then recorded in a short transaction.  `between`
/// runs between the two.
pub fn validate_alone(
    kv: &std::sync::Arc<dyn nucleus_kv::Kv>,
    reg: &Registry,
    table: &str,
    name: &str,
    between: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let same = |t: &Table| {
        catalog::constraints(std::slice::from_ref(t))
            .into_iter()
            .find(|c| c.name == name)
            .map(|c| c.definition)
            .or_else(|| {
                // (A key to another table: that one is not in the slice.)
                t.foreign_keys
                    .iter()
                    .find(|f| f.name == name)
                    .map(|f| format!("{f:?}"))
            })
    };
    let read = {
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        let t = catalog::table(&*txn, table)?;
        if !check_rows(&*txn, reg, &t, name)? {
            return Ok(());
        }
        t
    };
    between()?;
    crate::convert::attempt(kv, |txn| {
        let t = catalog::table(&*txn, table)?;
        if t.id != read.id || same(&t) != same(&read) {
            return Err(Error::object_in_use(format!(
                "constraint \"{name}\" of relation \"{table}\" changed while its rows were checked"
            )));
        }
        mark_validated(txn, t, name)
    })
}

/// `ALTER TABLE table ALTER CONSTRAINT name …`: when its check runs.
pub(crate) fn alter_timing(
    txn: &mut dyn KvTxn,
    table: &str,
    name: &str,
    timing: Option<(bool, bool)>,
) -> Result<()> {
    let mut t = catalog::table(&*txn, table)?;
    let Some(fk) = t.foreign_keys.iter_mut().find(|f| f.name == name) else {
        return Err(
            if catalog::constraints(std::slice::from_ref(&t))
                .iter()
                .any(|c| c.name == name)
            {
                Error::wrong_object_type(format!(
                    "constraint \"{name}\" of relation \"{table}\" is not a foreign key constraint"
                ))
            } else {
                no_constraint(table, name)
            },
        );
    };
    let Some((deferrable, deferred)) = timing else {
        return Ok(());
    };
    (fk.deferrable, fk.deferred) = (deferrable, deferred);
    catalog::update_table(txn, &t)
}

/// The names constraints of `t` already use.
fn taken(t: &Table) -> Vec<String> {
    t.foreign_keys
        .iter()
        .map(|f| f.name.clone())
        .chain(t.checks.iter().map(|(n, _)| n.clone()))
        .chain(t.indexes.iter().map(|i| i.name.clone()))
        .collect()
}

/// A foreign key of `child` (its columns final) from a definition;
/// `child` may reference itself.
pub fn build(
    txn: &dyn KvTxn,
    child: &Table,
    name: Option<&str>,
    columns: &[String],
    r: &crate::ast::References,
) -> Result<ForeignKey> {
    let cols = columns
        .iter()
        .map(|c| {
            child.column(c).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{c}\" referenced in foreign key constraint does not exist"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let parent = if r.table == child.name {
        child.clone()
    } else {
        catalog::table(txn, &r.table)?
    };
    if parent.partition_by.is_some() {
        return Err(Error::feature(format!(
            "a foreign key referencing a partitioned table (\"{}\") is not supported yet; reference its partitions",
            parent.name
        )));
    }
    let ref_cols = if r.columns.is_empty() {
        if parent.primary_key.is_empty() {
            return Err(Error::invalid_foreign_key(format!(
                "there is no primary key for referenced table \"{}\"",
                parent.name
            )));
        }
        parent.primary_key.clone()
    } else {
        r.columns
            .iter()
            .map(|c| {
                parent.column(c).ok_or_else(|| {
                    Error::undefined_column(format!(
                        "column \"{c}\" referenced in foreign key constraint does not exist"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?
    };
    if cols.len() != ref_cols.len() {
        return Err(Error::invalid_foreign_key(
            "number of referencing and referenced columns for foreign key disagree",
        ));
    }
    if referenced_key(&parent, &ref_cols).is_none() {
        return Err(Error::invalid_foreign_key(format!(
            "there is no unique constraint matching given keys for referenced table \"{}\"",
            parent.name
        )));
    }
    let name = match name {
        Some(n) => {
            if taken(child).iter().any(|t| t == n) {
                return Err(Error::duplicate_object(format!(
                    "constraint \"{n}\" for relation \"{}\" already exists",
                    child.name
                )));
            }
            n.to_string()
        }
        None => {
            let base = format!(
                "{}_{}_fkey",
                crate::schemas::plain(&child.name),
                columns.join("_")
            );
            let used = taken(child);
            let mut n = base.clone();
            let mut i = 1;
            while used.contains(&n) {
                n = format!("{base}{i}");
                i += 1;
            }
            n
        }
    };
    for (&c, &p) in cols.iter().zip(&ref_cols) {
        let (ct, pt) = (child.columns[c].ty, parent.columns[p].ty);
        // Integers of any width have the same key encoding (a cascaded
        // value is range-checked as it is written).
        if ct != pt && !(ct.is_integer() && pt.is_integer()) {
            return Err(Error::type_mismatch(format!(
                "foreign key constraint \"{name}\" cannot be implemented: key columns \"{}\" and \"{}\" are of incompatible types: {ct} and {pt}",
                child.columns[c].name, parent.columns[p].name
            )));
        }
    }
    Ok(ForeignKey {
        name,
        columns: cols,
        table: parent.name.clone(),
        ref_columns: ref_cols,
        on_delete: r.on_delete,
        on_update: r.on_update,
        validated: true,
        deferrable: r.deferrable,
        deferred: r.deferred,
    })
}

/// Adds `fk` to `child` and records it on the referenced table (stored
/// here unless it is `child` itself; the caller stores `child`).
pub fn attach(txn: &mut dyn KvTxn, child: &mut Table, fk: ForeignKey) -> Result<()> {
    let by = (child.name.clone(), fk.name.clone());
    if fk.table == child.name {
        child.referenced_by.push(by);
    } else {
        let mut parent = catalog::table(&*txn, &fk.table)?;
        parent.referenced_by.push(by);
        catalog::update_table(txn, &parent)?;
    }
    child.foreign_keys.push(fk);
    Ok(())
}

/// Removes foreign key `i` from `child` and from its referenced table's
/// record (the caller stores `child`).
pub fn detach(txn: &mut dyn KvTxn, child: &mut Table, i: usize) -> Result<()> {
    let fk = child.foreign_keys.remove(i);
    let by = (child.name.clone(), fk.name.clone());
    if fk.table == child.name {
        child.referenced_by.retain(|b| *b != by);
    } else if let Some(mut parent) = catalog::get_table(&*txn, &fk.table)? {
        parent.referenced_by.retain(|b| *b != by);
        catalog::update_table(txn, &parent)?;
    }
    Ok(())
}

/// The foreign keys (of other tables, or of `t` itself) that need unique
/// index `i` of `t` to find their rows.
pub fn index_users(txn: &dyn KvTxn, t: &Table, i: usize) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (child_name, fk_name) in &t.referenced_by {
        let child = if child_name == &t.name {
            t.clone()
        } else {
            catalog::table(txn, child_name)?
        };
        if let Some(fk) = child.foreign_keys.iter().find(|f| &f.name == fk_name)
            && referenced_key(t, &fk.ref_columns).is_some_and(|(ix, _)| ix == Some(i))
        {
            out.push((child_name.clone(), fk_name.clone()));
        }
    }
    Ok(out)
}
