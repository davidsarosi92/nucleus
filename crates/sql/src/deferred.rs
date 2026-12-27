// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Deferrable constraints (PLAN.md §M30 A4): `DEFERRABLE`, `INITIALLY
//! DEFERRED`, `SET CONSTRAINTS` — foreign keys, and constraint triggers
//! ([`crate::triggers`]), whose events all wait, in their order.
//!
//! A deferred key's check waits for the transaction's end, or for `SET
//! CONSTRAINTS … IMMEDIATE`.  The lookup is still made with the
//! statement, as an immediate key's is ([`crate::fk`]): only a key found
//! *broken* — a row whose parent is not there, a parent gone whose rows
//! are — is kept here, once, and looked at again at the end.  A key found
//! whole needs no keeping: what breaks it later is a statement of its
//! own, which looks again.  So a load whose parents come first keeps
//! nothing, and one whose children come first keeps the distinct keys
//! still missing (at most [`MOST`] bytes of them).
//!
//! - **What a kept key asks** is the same from either side: does its
//!   parent exist, or does no row reference it?
//! - **Concurrency** is as an immediate key's: both lookups, the
//!   statement's and the end's, are validated reads, so a transaction
//!   that deletes a parent and one that inserts its child do not both
//!   commit (`40001`), whichever of them defers.  (The statement's alone
//!   would do: between it and the end only the transaction's own writes
//!   change what it sees.)
//! - **`NO ACTION` alone waits**: `RESTRICT` fails with the statement, and
//!   `CASCADE`, `SET NULL` and `SET DEFAULT` run with it (as
//!   PostgreSQL's).
//! - **Savepoints**: what was kept, settled or set since one is undone
//!   with it.
//! - The state is the session's transaction block's, lent to the thread
//!   while a statement runs; a statement outside a block has its own,
//!   checked as it ends.  Where none is lent (the server's own writes, a
//!   device's writes applied) every key is checked at once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::ast::{Statement, TableChange};
use crate::catalog::{self, ForeignKey, Table};
use crate::encoding::encode_key;
use crate::error::{Error, Result};
use crate::ext::Registry;
use crate::schemas;
use crate::types::{Row, Value};

/// The most bytes of broken keys a transaction keeps.
pub const MOST: usize = if cfg!(test) { 1 << 20 } else { 256 << 20 };

/// A kept key: its table's id, its foreign key's name, its values encoded.
type Key = (u32, String, Vec<u8>);

/// What is kept of it.
#[derive(Clone, Debug)]
struct Broken {
    /// Its place: the first broken is the one reported.
    seq: u64,
    /// The referencing table's name when it was kept.
    child: String,
    values: Vec<Value>,
    /// Broken by its parent's change, not by a row that references it.
    by_parent: bool,
}

impl Broken {
    fn size(&self, key: &Key) -> usize {
        // (The values twice, encoded and not, and the map's own.)
        2 * key.2.len() + 32 * self.values.len() + key.1.len() + self.child.len() + 160
    }
}

/// What `SET CONSTRAINTS` said.
#[derive(Clone, Debug, Default)]
struct Modes {
    all: Option<bool>,
    named: HashMap<(u32, String), bool>,
}

/// What a constraint trigger waits for.
#[derive(Clone, Debug)]
pub(crate) struct Waiting {
    /// The table (a partition: its table) and trigger, as
    /// [`Modes::named`] has them.
    pub(crate) constraint: (u32, String),
    /// The table written.
    pub(crate) table: String,
    pub(crate) event: crate::triggers::Event,
    pub(crate) old: Option<Row>,
    pub(crate) new: Option<Row>,
}

impl Waiting {
    fn size(&self) -> usize {
        let rows = [&self.old, &self.new].into_iter().flatten();
        let rows: usize = rows.map(|r| crate::spill::row_bytes(r)).sum();
        rows + self.table.len() + self.constraint.1.len() + 160
    }
}

/// What a rollback to a savepoint undoes.
#[derive(Debug)]
enum Undo {
    Kept(Key),
    Settled(Vec<(Key, Broken)>),
    Set(Modes),
    /// An event came to wait.
    Came,
    /// The one of this place ran.
    Ran(usize),
}

/// A transaction's deferred checks.
#[derive(Debug, Default)]
pub struct Deferred {
    broken: HashMap<Key, Broken>,
    seq: u64,
    bytes: usize,
    /// The events that wait, and whether each ran since.
    events: Vec<(Arc<Waiting>, bool)>,
    modes: Modes,
    /// What was done since the first savepoint, …
    log: Vec<Undo>,
    /// … and the log's length at each.
    marks: Vec<usize>,
}

thread_local! {
    static LENT: RefCell<Option<Deferred>> = const { RefCell::new(None) };
}

/// Lends `d` to the statements of this thread; what was lent before.
pub fn install(d: Deferred) -> Option<Deferred> {
    LENT.with(|l| l.borrow_mut().replace(d))
}

/// `f` of the running transaction's; `None` where none are lent.
pub fn current<R>(f: impl FnOnce(&mut Deferred) -> R) -> Option<R> {
    LENT.with(|l| l.borrow_mut().as_mut().map(f))
}

/// Takes back what [`install`] lent, giving `before` its place again.
pub fn uninstall(before: Option<Deferred>) -> Deferred {
    LENT.with(|l| std::mem::replace(&mut *l.borrow_mut(), before))
        .unwrap_or_default()
}

/// Runs `f`, a statement that is its own transaction, in `txn`: what it
/// deferred is checked as it ends.
pub fn alone<T>(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    f: impl FnOnce(&mut dyn KvTxn) -> Result<T>,
) -> Result<T> {
    let before = install(Deferred::default());
    let out = f(txn).and_then(|out| {
        if current(|d| d.events.is_empty()) == Some(false) {
            set(txn, reg, None, false)?;
        }
        Ok(out)
    });
    let own = uninstall(before);
    let out = out?;
    own.check(&*txn, reg)?;
    Ok(out)
}

/// What waits, done as the transaction ends: the triggers, and no more
/// deferred since, then the foreign keys' checks.
pub(crate) fn finish(txn: &mut dyn KvTxn, reg: &Registry) -> Result<()> {
    if current(|d| d.is_empty()) != Some(false) {
        return Ok(());
    }
    set(txn, reg, None, false)
}

impl Deferred {
    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.broken.is_empty() && !self.has_events()
    }

    /// Whether a trigger waits.
    pub(crate) fn has_events(&self) -> bool {
        self.events.iter().any(|(_, ran)| !ran)
    }

    /// How many savepoints there are.
    pub fn depth(&self) -> usize {
        self.marks.len()
    }

    /// A savepoint begins.
    pub fn savepoint(&mut self) {
        self.marks.push(self.log.len());
    }

    /// `ROLLBACK TO` savepoint `at` (which stays).
    pub fn rollback_to(&mut self, at: usize) {
        let Some(&mark) = self.marks.get(at) else {
            return;
        };
        while self.log.len() > mark {
            match self.log.pop().expect("longer than the mark") {
                Undo::Kept(k) => self.remove(&k),
                Undo::Settled(all) => {
                    for (k, b) in all {
                        self.bytes += b.size(&k);
                        self.broken.insert(k, b);
                    }
                }
                Undo::Set(modes) => self.modes = modes,
                Undo::Came => {
                    if let Some((w, _)) = self.events.pop() {
                        self.bytes -= w.size();
                    }
                }
                Undo::Ran(i) => {
                    if let Some(e) = self.events.get_mut(i) {
                        e.1 = false;
                    }
                }
            }
        }
        self.marks.truncate(at + 1);
    }

    /// `RELEASE` of savepoint `at` and those inside it.
    pub fn release(&mut self, at: usize) {
        self.marks.truncate(at);
        if self.marks.is_empty() {
            self.log.clear();
        }
    }

    /// Checks everything that waits (a commit).
    pub fn check(&self, txn: &dyn KvTxn, reg: &Registry) -> Result<()> {
        check(txn, reg, self.waiting(|_| true)).map(|_| ())
    }

    fn remove(&mut self, k: &Key) {
        if let Some(b) = self.broken.remove(k) {
            self.bytes -= b.size(k);
        }
    }

    fn note(&mut self, undo: Undo) {
        if !self.marks.is_empty() {
            self.log.push(undo);
        }
    }

    /// Whether `fk` of the table numbered `child` waits now.
    fn waits(&self, child: u32, fk: &ForeignKey) -> bool {
        fk.deferrable && self.waits_now(&(child, fk.name.clone()), fk.deferred)
    }

    /// The same of a deferrable constraint, `deferred` if nothing was said.
    fn waits_now(&self, constraint: &(u32, String), deferred: bool) -> bool {
        (self.modes.named.get(constraint).copied())
            .or(self.modes.all)
            .unwrap_or(deferred)
    }

    /// The next event of those `of` says, as it is taken to run.
    fn next_event(&mut self, of: impl Fn(&(u32, String)) -> bool) -> Option<Arc<Waiting>> {
        let i = (self.events.iter()).position(|(w, ran)| !ran && of(&w.constraint))?;
        self.events[i].1 = true;
        let w = self.events[i].0.clone();
        if !self.marks.is_empty() {
            self.log.push(Undo::Ran(i));
        } else if self.events.iter().all(|(_, ran)| *ran) {
            for (w, _) in std::mem::take(&mut self.events) {
                self.bytes -= w.size();
            }
        }
        Some(w)
    }

    /// What waits of the keys `of` says, the first broken first.
    fn waiting(&self, of: impl Fn(&Key) -> bool) -> Vec<(Key, Broken)> {
        let mut out: Vec<(Key, Broken)> = self
            .broken
            .iter()
            .filter(|(k, _)| of(k))
            .map(|(k, b)| (k.clone(), b.clone()))
            .collect();
        out.sort_unstable_by_key(|(_, b)| b.seq);
        out
    }

    fn settle(&mut self, whole: Vec<(Key, Broken)>) {
        for (k, _) in &whole {
            self.remove(k);
        }
        if !whole.is_empty() {
            self.note(Undo::Settled(whole));
        }
    }
}

/// A key of `fk` (a foreign key of `child`) found broken: kept for later
/// if the key is deferred now (`true`), else the caller's error.
pub(crate) fn keep(
    child: &Table,
    fk: &ForeignKey,
    values: &[Value],
    by_parent: bool,
) -> Result<bool> {
    if !fk.deferrable {
        return Ok(false);
    }
    LENT.with(|l| {
        let mut l = l.borrow_mut();
        let Some(d) = l.as_mut().filter(|d| d.waits(child.id, fk)) else {
            return Ok(false);
        };
        let key = (child.id, fk.name.clone(), encode_key(values));
        if d.broken.contains_key(&key) {
            return Ok(true);
        }
        let b = Broken {
            seq: d.seq,
            child: child.name.clone(),
            values: values.to_vec(),
            by_parent,
        };
        d.seq += 1;
        d.bytes += b.size(&key);
        d.broken.insert(key.clone(), b);
        d.note(Undo::Kept(key));
        if d.bytes > MOST {
            return Err(too_many());
        }
        Ok(true)
    })
}

/// An event of a constraint trigger, `deferred` unless `SET CONSTRAINTS`
/// said another: kept for later (`true`), or its trigger runs now.
pub(crate) fn keep_event(deferred: bool, w: impl FnOnce() -> Waiting) -> Result<bool> {
    LENT.with(|l| {
        let mut l = l.borrow_mut();
        let Some(d) = l.as_mut() else {
            return Ok(false);
        };
        let w = w();
        if !d.waits_now(&w.constraint, deferred) {
            return Ok(false);
        }
        d.bytes += w.size();
        d.events.push((Arc::new(w), false));
        d.note(Undo::Came);
        match d.bytes > MOST {
            true => Err(too_many()),
            false => Ok(true),
        }
    })
}

fn too_many() -> Error {
    Error::program_limit(format!(
        "the transaction's deferred constraints hold more than {} MB of what they wait for",
        MOST >> 20
    ))
    .with_hint("write the referenced rows first, or commit in parts")
}

/// Looks at `waiting` again: the first still broken is the error, else
/// all of it is whole.
fn check(
    txn: &dyn KvTxn,
    reg: &Registry,
    waiting: Vec<(Key, Broken)>,
) -> Result<Vec<(Key, Broken)>> {
    // The definitions as they are now, read once a key.
    let mut read: HashMap<(u32, String), Option<(Table, ForeignKey, Table)>> = HashMap::new();
    for ((id, name, _), b) in &waiting {
        crate::budget::check_cancelled()?;
        let of = (*id, name.clone());
        if !read.contains_key(&of) {
            let found = definition(txn, *id, name, &b.child)?;
            read.insert(of.clone(), found);
        }
        // Its table or itself dropped since: nothing to hold.
        let Some((child, fk, parent)) = &read[&of] else {
            continue;
        };
        if crate::fk::parent_exists(txn, parent, fk, &b.values, true)?
            || !crate::fk::is_referenced(txn, reg, child, fk, &b.values)?
        {
            continue;
        }
        return Err(if b.by_parent {
            crate::fk::violation_parent(&fk.table, child, fk)
        } else {
            crate::fk::violation_child(child, fk, &b.values)
        });
    }
    Ok(waiting)
}

/// Foreign key `name` of the table numbered `id` (`child` when last seen),
/// with both its tables.
fn definition(
    txn: &dyn KvTxn,
    id: u32,
    name: &str,
    child: &str,
) -> Result<Option<(Table, ForeignKey, Table)>> {
    let child = match catalog::get_table(txn, child)? {
        Some(t) if t.id == id => Some(t),
        // (Renamed, or its schema was.)
        _ => catalog::tables(txn)?.into_iter().find(|t| t.id == id),
    };
    let Some(child) = child else {
        return Ok(None);
    };
    let Some(fk) = child.foreign_keys.iter().find(|f| f.name == name).cloned() else {
        return Ok(None);
    };
    let parent = if fk.table == child.name {
        child.clone()
    } else {
        catalog::table(txn, &fk.table)?
    };
    Ok(Some((child, fk, parent)))
}

/// `SET CONSTRAINTS { ALL | names } { DEFERRED | IMMEDIATE }`: until the
/// transaction ends.  `IMMEDIATE` checks what waited of them first.
pub(crate) fn set(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    names: Option<&[(Option<String>, String)]>,
    deferred: bool,
) -> Result<()> {
    let keys = match names {
        None => None,
        Some(names) => Some(find(&*txn, names, deferred)?),
    };
    let meant = |c: &(u32, String)| keys.as_ref().is_none_or(|ks| ks.contains(c));
    if !deferred {
        let waiting = LENT.with(|l| {
            l.borrow().as_ref().map(|d| {
                d.waiting(|(id, name, _)| {
                    keys.as_ref()
                        .is_none_or(|ks| ks.iter().any(|(i, n)| i == id && n == name))
                })
            })
        });
        let whole = check(&*txn, reg, waiting.unwrap_or_default())?;
        LENT.with(|l| {
            if let Some(d) = l.borrow_mut().as_mut() {
                d.settle(whole);
            }
        });
    }
    LENT.with(|l| {
        if let Some(d) = l.borrow_mut().as_mut() {
            d.note(Undo::Set(d.modes.clone()));
            match keys.clone() {
                None => {
                    d.modes = Modes {
                        all: Some(deferred),
                        named: HashMap::new(),
                    }
                }
                Some(keys) => d
                    .modes
                    .named
                    .extend(keys.into_iter().map(|k| (k, deferred))),
            }
        }
    });
    // (What a trigger does is no longer deferred: each may add to those
    // that wait of others.)
    while !deferred && let Some(Some(w)) = current(|d| d.next_event(meant)) {
        crate::triggers::run_waiting(txn, reg, &w)?;
    }
    // (What they wrote may have broken a key.)
    if !deferred && keys.is_none() {
        let left = current(|d| d.waiting(|_| true)).unwrap_or_default();
        check(&*txn, reg, left)?;
    }
    Ok(())
}

/// The deferrable foreign keys `names` name: each every constraint of the
/// name in the first schema of the path that has one (in the schema given
/// with it).
fn find(
    txn: &dyn KvTxn,
    names: &[(Option<String>, String)],
    deferred: bool,
) -> Result<Vec<(u32, String)>> {
    let tables = catalog::tables(txn)?;
    let all = catalog::constraints(&tables);
    let triggers = crate::triggers::all(txn)?;
    let path = schemas::effective(txn, &schemas::current_path())?;
    let mut out = Vec::new();
    for (schema, name) in names {
        let within = match schema {
            Some(s) if !schemas::exists(txn, s)? => return Err(schemas::missing(s)),
            Some(s) => std::slice::from_ref(s),
            None => &path[..],
        };
        let found = within.iter().find_map(|s| {
            let mut of: Vec<(u32, bool)> = all
                .iter()
                .filter(|c| c.name == *name && schemas::schema_of(&c.table.name) == s)
                .map(|c| (c.table.id, c.deferrable))
                .collect();
            for t in triggers.iter().filter(|t| t.name == *name) {
                if let Some(w) = t.constraint
                    && schemas::schema_of(&t.table) == s
                    && let Some(table) = tables.iter().find(|x| x.name == t.table)
                {
                    of.push((table.id, w.deferrable));
                }
            }
            (!of.is_empty()).then_some(of)
        });
        for (table, deferrable) in found.ok_or_else(|| {
            Error::undefined_object(format!("constraint \"{name}\" does not exist"))
        })? {
            if deferrable {
                out.push((table, name.clone()));
            } else if deferred {
                return Err(Error::wrong_object_type(format!(
                    "constraint \"{name}\" is not deferrable"
                )));
            }
        }
    }
    Ok(out)
}

/// Refuses to alter a table one of whose foreign keys, or one to which,
/// is still broken (`55006`, as PostgreSQL's pending trigger events): the
/// kept key names the definition as it was.
pub(crate) fn refuse_change(txn: &dyn KvTxn, reg: &Registry, stmt: &Statement) -> Result<()> {
    if LENT.with(|l| l.borrow().as_ref().is_none_or(Deferred::is_empty)) {
        return Ok(());
    }
    let (Statement::AlterTable { table, .. }
    | Statement::AlterColumnType { table, .. }
    | Statement::AddColumn { table, .. }
    | Statement::AddConstraint { table, .. }
    | Statement::DropConstraint { table, .. }) = stmt
    else {
        return Ok(());
    };
    // (Its rows' places, not its definition.)
    if let Statement::AlterTable {
        change: TableChange::SplitAt { .. },
        ..
    } = stmt
    {
        return Ok(());
    }
    let Some(t) = catalog::get_table(txn, table)? else {
        return Ok(());
    };
    if LENT.with(|l| {
        (l.borrow().as_ref())
            .is_some_and(|d| d.events.iter().any(|(w, ran)| !ran && w.table == *table))
    }) {
        return Err(Error::object_in_use(format!(
            "cannot ALTER TABLE \"{table}\" because it has pending trigger events"
        ))
        .with_hint("SET CONSTRAINTS ALL IMMEDIATE runs them."));
    }
    // Its own keys, and those to it.
    let mut ids: Vec<(u32, String)> = t
        .foreign_keys
        .iter()
        .map(|f| (t.id, f.name.clone()))
        .collect();
    for (child, name) in &t.referenced_by {
        if let Some(c) = catalog::get_table(txn, child)? {
            ids.push((c.id, name.clone()));
        }
    }
    let waiting = LENT.with(|l| {
        l.borrow()
            .as_ref()
            .map(|d| d.waiting(|(id, name, _)| ids.iter().any(|(i, n)| i == id && n == name)))
    });
    match check(txn, reg, waiting.unwrap_or_default()) {
        // Whole by now: settled, whatever the change makes of their names.
        Ok(whole) => {
            LENT.with(|l| {
                if let Some(d) = l.borrow_mut().as_mut() {
                    d.settle(whole);
                }
            });
            Ok(())
        }
        Err(e) if e.code == "23503" => Err(Error::object_in_use(format!(
            "cannot ALTER TABLE \"{table}\" because it has pending foreign key checks"
        ))
        .with_hint(e.message.clone())),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use nucleus_kv::{Database, Options};
    use nucleus_platform::sim::SimPlatform;

    use crate::Session;

    /// Past [`super::MOST`] a transaction is refused, not the server's
    /// memory filled; parents first, as many rows keep nothing.
    #[test]
    fn a_bound_on_what_waits() {
        let platform = Arc::new(SimPlatform::new(1));
        let db = Database::open_on(platform, Path::new("/db"), Options::default()).unwrap();
        let mut s = Session::new(Arc::new(db));
        let mut run = |sql: &str| s.execute(sql).map(|_| ()).map_err(|e| e.code.to_string());
        run("CREATE TABLE p (id INT PRIMARY KEY); \
             CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p INITIALLY DEFERRED)")
        .unwrap();
        run("BEGIN").unwrap();
        let children = "INSERT INTO c SELECT i, i FROM generate_series(1, 9000) i";
        assert_eq!(run(children), Err("54000".into()));
        run("ROLLBACK").unwrap();
        run("BEGIN; INSERT INTO p SELECT i FROM generate_series(1, 9000) i").unwrap();
        run(children).unwrap();
        run("COMMIT").unwrap();
    }
}
