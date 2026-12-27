// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Triggers (PLAN.md §M30 A8 F3), as PostgreSQL's documentation describes
//! them: a function of PL/pgSQL run before, after or instead of what a
//! statement writes.
//!
//! **What is kept.**  A trigger is a record of its own by its table's (or
//! view's) name, as a policy is; one made or changed writes the table's
//! record too, so a writer that did not see it conflicts.  A partition has
//! its table's row triggers beside its own.
//!
//! **When they run.**  A statement that writes a table opens an
//! [`Operation`] on it, which runs the `BEFORE … STATEMENT` triggers.  A
//! `BEFORE … ROW` one runs as its row is about to be written: what it
//! returns is what is made whole, checked and stored ([`before_row`]).
//! What `AFTER` triggers wait for is kept in the statement's [`Queue`]
//! (its rows past `work_mem` in scratch space) and runs as the statement
//! ends ([`fire`]), the rows a foreign key's action wrote after the
//! statement's own.  A constraint trigger that is deferred waits on, for
//! the transaction's end ([`crate::deferred`]).
//!
//! What the server writes by itself (expiry, embeddings, a refresh) opens
//! no operation and runs no trigger.

pub mod events;
pub(crate) mod instead;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::catalog::{Column, Table};
use crate::composites::Attribute;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::expr::{Ctx, Expr};
use crate::ext::Registry;
use crate::routines::{Fields, Routine};
use crate::schemas::shown;
use crate::spill::{Stash, Stored};
use crate::types::{DataType, Row, Value};

/// Triggers: `00 30 <table> 00 <name>`.
const PREFIX: &[u8] = &[0x00, 0x30];
/// The version of a trigger's record.
const TRIGGER_VERSION: u8 = 1;

/// When a trigger runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// Before the row, or the statement.
    Before,
    /// After the statement.
    After,
    /// Instead of the write, of a view.
    Instead,
}

impl Timing {
    /// Its SQL words.
    pub fn word(self) -> &'static str {
        match self {
            Timing::Before => "BEFORE",
            Timing::After => "AFTER",
            Timing::Instead => "INSTEAD OF",
        }
    }
}

/// What a trigger runs for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `TRUNCATE`.
    Truncate,
}

/// The events, in the order PostgreSQL writes them.
pub const EVENTS: [Event; 4] = [Event::Insert, Event::Delete, Event::Update, Event::Truncate];

impl Event {
    /// Its bit in [`Trigger::events`].
    pub fn bit(self) -> u8 {
        match self {
            Event::Insert => 1,
            Event::Update => 2,
            Event::Delete => 4,
            Event::Truncate => 8,
        }
    }

    /// Its SQL word.
    pub fn word(self) -> &'static str {
        match self {
            Event::Insert => "INSERT",
            Event::Update => "UPDATE",
            Event::Delete => "DELETE",
            Event::Truncate => "TRUNCATE",
        }
    }
}

/// `CONSTRAINT`: whether, and since when, its check may wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Waits {
    /// `DEFERRABLE`.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`.
    pub deferred: bool,
}

/// A trigger.
#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    /// Its name, unique on its table.
    pub name: String,
    /// The table's, or view's, name.
    pub table: String,
    /// When it runs.
    pub timing: Timing,
    /// For what ([`Event::bit`]).
    pub events: u8,
    /// `UPDATE OF`: only where one of these columns is set.
    pub columns: Vec<String>,
    /// `FOR EACH ROW`.
    pub each_row: bool,
    /// `WHEN (…)`, over `old` and `new`.
    pub when: Option<String>,
    /// Its function: by name as it is made, then as
    /// [`Routine::object`] names it.
    pub function: String,
    /// `TG_ARGV`.
    pub args: Vec<String>,
    /// `REFERENCING OLD TABLE AS`.
    pub old_table: Option<String>,
    /// `REFERENCING NEW TABLE AS`.
    pub new_table: Option<String>,
    /// A constraint trigger.
    pub constraint: Option<Waits>,
    /// Whether it runs (`ALTER TABLE … DISABLE TRIGGER`).
    pub enabled: bool,
    /// `COMMENT ON TRIGGER`.
    pub comment: Option<String>,
}

fn prefix(table: &str) -> Vec<u8> {
    [PREFIX, table.as_bytes(), &[0]].concat()
}

fn key(table: &str, name: &str) -> Vec<u8> {
    [&prefix(table)[..], name.as_bytes()].concat()
}

impl Trigger {
    /// Whether it runs for `event`.
    pub fn runs_for(&self, event: Event) -> bool {
        self.events & event.bit() != 0
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(TRIGGER_VERSION).str(&self.name).str(&self.table);
        w.u8(match self.timing {
            Timing::Before => 0,
            Timing::After => 1,
            Timing::Instead => 2,
        });
        w.u8(self.events);
        let waits = self.constraint.unwrap_or_default();
        w.u8(u8::from(self.each_row)
            | u8::from(self.enabled) << 1
            | u8::from(self.constraint.is_some()) << 2
            | u8::from(waits.deferrable) << 3
            | u8::from(waits.deferred) << 4);
        w.opt_str(self.when.as_deref()).str(&self.function);
        for list in [&self.columns, &self.args] {
            w.u32(list.len() as u32);
            for s in list {
                w.str(s);
            }
        }
        w.opt_str(self.old_table.as_deref())
            .opt_str(self.new_table.as_deref())
            .opt_str(self.comment.as_deref());
        w.0
    }

    fn decode(b: &[u8]) -> Result<Trigger> {
        let mut r = Reader::new(b);
        let version = r.u8()?;
        if version != TRIGGER_VERSION {
            return Err(Error::internal(format!(
                "a trigger is of a newer version ({version}) than this program reads"
            )));
        }
        let (name, table) = (r.str()?, r.str()?);
        let timing = match r.u8()? {
            0 => Timing::Before,
            1 => Timing::After,
            _ => Timing::Instead,
        };
        let events = r.u8()?;
        let flags = r.u8()?;
        let (when, function) = (r.opt_str()?, r.str()?);
        let mut list = || (0..r.u32()?).map(|_| r.str()).collect::<Result<Vec<_>>>();
        let (columns, args) = (list()?, list()?);
        Ok(Trigger {
            name,
            table,
            timing,
            events,
            columns,
            each_row: flags & 1 != 0,
            when,
            function,
            args,
            old_table: r.opt_str()?,
            new_table: r.opt_str()?,
            constraint: (flags & 4 != 0).then_some(Waits {
                deferrable: flags & 8 != 0,
                deferred: flags & 16 != 0,
            }),
            enabled: flags & 2 != 0,
            comment: r.opt_str()?,
        })
    }

    /// The statement that makes it; `full`: with its schema always.
    pub fn definition(&self, txn: &dyn KvTxn, full: bool) -> Result<String> {
        use crate::definitions::{full_ident, ident, literal};
        let of = |name: &str| match full {
            true => full_ident(name),
            false => ident(name),
        };
        let mut s = format!(
            "CREATE {}TRIGGER {} {} ",
            if self.constraint.is_some() {
                "CONSTRAINT "
            } else {
                ""
            },
            ident(&self.name),
            self.timing.word()
        );
        let events: Vec<String> = EVENTS
            .iter()
            .filter(|e| self.runs_for(**e))
            .map(|e| match (e, self.columns.as_slice()) {
                (Event::Update, cols) if !cols.is_empty() => {
                    let cols: Vec<String> = cols.iter().map(|c| ident(c)).collect();
                    format!("UPDATE OF {}", cols.join(", "))
                }
                _ => e.word().to_string(),
            })
            .collect();
        s.push_str(&format!("{} ON {}", events.join(" OR "), of(&self.table)));
        if let Some(w) = self.constraint {
            s.push_str(match (w.deferrable, w.deferred) {
                (false, _) => " NOT DEFERRABLE INITIALLY IMMEDIATE",
                (true, false) => " DEFERRABLE INITIALLY IMMEDIATE",
                (true, true) => " DEFERRABLE INITIALLY DEFERRED",
            });
        }
        if self.old_table.is_some() || self.new_table.is_some() {
            s.push_str(" REFERENCING");
            for (word, name) in [("OLD", &self.old_table), ("NEW", &self.new_table)] {
                if let Some(n) = name {
                    s.push_str(&format!(" {word} TABLE AS {}", ident(n)));
                }
            }
        }
        s.push_str(match self.each_row {
            true => " FOR EACH ROW",
            false => " FOR EACH STATEMENT",
        });
        if let Some(w) = &self.when {
            s.push_str(&format!(" WHEN ({w})"));
        }
        let args: Vec<String> = self.args.iter().map(|a| literal(a)).collect();
        s.push_str(&format!(
            " EXECUTE FUNCTION {}({})",
            ident(&function_name(txn, &self.function)?),
            args.join(", ")
        ));
        Ok(s)
    }
}

/// The name of the function kept as `object`.
pub fn function_name(txn: &dyn KvTxn, object: &str) -> Result<String> {
    Ok(match crate::routines::by_object(txn, object)? {
        Some(r) => r.name.clone(),
        None => crate::routines::shown_object(object).to_string(),
    })
}

/// The triggers of `table` itself, by name.
pub fn of(txn: &dyn KvTxn, table: &str) -> Result<Vec<Trigger>> {
    crate::catalog::scan_prefix(txn, &prefix(table))?
        .iter()
        .map(|(_, v)| Trigger::decode(v))
        .collect()
}

/// Every trigger, by table and name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Trigger>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .iter()
        .map(|(_, v)| Trigger::decode(v))
        .collect()
}

/// Trigger `name` of `table`.
pub fn get(txn: &dyn KvTxn, table: &str, name: &str) -> Result<Option<Trigger>> {
    txn.get(&key(table, name))?
        .map(|b| Trigger::decode(&b))
        .transpose()
}

/// Stores a trigger's record.
pub fn put(txn: &mut dyn KvTxn, t: &Trigger) -> Result<()> {
    txn.sql_objects()?;
    Ok(txn.put(&key(&t.table, &t.name), &t.encode())?)
}

/// Deletes one.
pub fn delete(txn: &mut dyn KvTxn, table: &str, name: &str) -> Result<()> {
    Ok(txn.delete(&key(table, name))?)
}

/// `table` was dropped.
pub fn forget(txn: &mut dyn KvTxn, table: &str) -> Result<()> {
    for t in of(&*txn, table)? {
        delete(txn, table, &t.name)?;
    }
    Ok(())
}

fn missing(table: &str, name: &str) -> Error {
    Error::undefined_object(format!(
        "trigger \"{name}\" for table \"{}\" does not exist",
        shown(table)
    ))
}

/// The table's (or view's) record written again: a transaction that wrote
/// its rows without seeing its triggers change does not commit.
fn touch(txn: &mut dyn KvTxn, table: &str) -> Result<()> {
    if let Some(t) = crate::catalog::get_table(&*txn, table)? {
        return crate::catalog::update_table(txn, &t);
    }
    if let Some(v) = crate::views::get(&*txn, table)? {
        return crate::views::put(txn, &v);
    }
    Ok(())
}

// --------------------------------------------------------------- statements

/// A statement about triggers.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER`.
    Create {
        /// The trigger, its function by name.
        trigger: Box<Trigger>,
        /// `OR REPLACE`.
        replace: bool,
    },
    /// `ALTER TRIGGER … ON … RENAME TO …`.
    Rename {
        /// The table.
        table: String,
        /// The trigger.
        name: String,
        /// Its name to be.
        to: String,
    },
    /// `DROP TRIGGER … ON …`.
    Drop {
        /// The table.
        table: String,
        /// The trigger.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `COMMENT ON TRIGGER … ON …`.
    Comment {
        /// The table.
        table: String,
        /// The trigger.
        name: String,
        /// The comment.
        text: Option<String>,
    },
    /// `ALTER TABLE … ENABLE | DISABLE TRIGGER …`.
    Switch {
        /// The table.
        table: String,
        /// Which.
        which: Which,
        /// `ENABLE`.
        on: bool,
    },
    /// `CREATE EVENT TRIGGER`.
    CreateEvent(events::EventTrigger),
    /// `ALTER EVENT TRIGGER`, `COMMENT ON EVENT TRIGGER`.
    AlterEvent(String, events::Change),
    /// `DROP EVENT TRIGGER`, `IF EXISTS`.
    DropEvent(String, bool),
}

impl Change {
    /// Its tag, and the same if event triggers run for it.
    pub fn tag(&self) -> (&'static str, Option<&'static str>) {
        let t = match self {
            Change::Create { .. } => "CREATE TRIGGER",
            Change::Rename { .. } => "ALTER TRIGGER",
            Change::Drop { .. } => "DROP TRIGGER",
            Change::Comment { .. } => "COMMENT",
            Change::Switch { .. } => "ALTER TABLE",
            Change::CreateEvent(_) => return ("CREATE EVENT TRIGGER", None),
            Change::AlterEvent(_, events::Change::Comment(_)) => return ("COMMENT", None),
            Change::AlterEvent(..) => return ("ALTER EVENT TRIGGER", None),
            Change::DropEvent(..) => return ("DROP EVENT TRIGGER", None),
        };
        (t, Some(t))
    }

    /// The table or view it is about.
    pub fn table(&self) -> Option<&str> {
        match self {
            Change::Create { trigger, .. } => Some(&trigger.table),
            Change::Rename { table, .. }
            | Change::Drop { table, .. }
            | Change::Comment { table, .. }
            | Change::Switch { table, .. } => Some(table),
            _ => None,
        }
    }

    /// Whether the role may: a trigger is made with `TRIGGER` on its
    /// table, all else is its owner's.
    pub(crate) fn authorize(&self, txn: &dyn KvTxn, c: &crate::privileges::Checker) -> Result<()> {
        use crate::privileges::{Kind, TRIGGER};
        let Some(t) = self.table() else {
            return Ok(());
        };
        if !exists(txn, t)? {
            return Ok(());
        }
        match self {
            Change::Create { .. } => c.require(txn, Kind::Table, t, TRIGGER, None),
            _ => c.require_owner(txn, Kind::Table, t),
        }
    }

    /// Does it.
    pub(crate) fn run(&self, txn: &mut dyn KvTxn, reg: &Registry) -> Result<()> {
        match self {
            Change::Create { trigger, replace } => create(txn, reg, trigger, *replace),
            Change::Rename { table, name, to } => rename(txn, table, name, to),
            Change::Drop {
                table,
                name,
                if_exists,
            } => drop(txn, table, name, *if_exists),
            Change::Comment { table, name, text } => comment(txn, table, name, text.as_deref()),
            Change::Switch { table, which, on } => switch(txn, table, which, *on),
            Change::CreateEvent(t) => events::create(txn, t),
            Change::AlterEvent(name, change) => events::alter(txn, name, change),
            Change::DropEvent(name, if_exists) => events::drop(txn, name, *if_exists),
        }
    }
}

/// What `ALTER TABLE … ENABLE | DISABLE TRIGGER` names.
#[derive(Clone, Debug, PartialEq)]
pub enum Which {
    /// One.
    Named(String),
    /// `ALL`, `USER`.
    All,
}

/// `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER`.
pub fn create(txn: &mut dyn KvTxn, reg: &Registry, t: &Trigger, replace: bool) -> Result<()> {
    let mut t = t.clone();
    let wrong = |s: &str| Err(Error::invalid_object_definition(s));
    let is_wrong_kind = |what: &str, why: &str| {
        Err(
            Error::wrong_object_type(format!("\"{}\" is a {what}", shown(&t.table)))
                .with_detail(why),
        )
    };
    let columns: Vec<Column> = if let Some(table) = crate::catalog::get_table(&*txn, &t.table)? {
        if t.timing == Timing::Instead {
            return is_wrong_kind("table", "Tables cannot have INSTEAD OF triggers.");
        }
        let kept_by = match () {
            _ if table.materialized.is_some() => Some("a materialized view"),
            _ if table.chunks.is_some() => Some("a chunk table"),
            _ if crate::stream::is_stream(&table) => Some("a stream"),
            _ if crate::queue::is_queue(&table) => Some("a queue"),
            _ if table.memory.is_some() => Some("a memory store"),
            _ => None,
        };
        if let Some(k) = kept_by {
            return Err(Error::feature(format!(
                "a trigger on {k} (\"{}\")",
                shown(&t.table)
            )));
        }
        if t.old_table.is_some() || t.new_table.is_some() {
            if table.partition_by.is_some() && t.each_row {
                return is_wrong_kind(
                    "partitioned table",
                    "ROW triggers with transition tables are not supported on partitioned tables.",
                );
            }
            if table.partition_of.is_some() && t.each_row {
                return Err(Error::feature(
                    "ROW triggers with transition tables are not supported on partitions",
                ));
            }
        }
        table.columns
    } else if let Some(v) = crate::views::get(&*txn, &t.table)? {
        if t.timing != Timing::Instead && t.each_row {
            return is_wrong_kind(
                "view",
                "Views cannot have row-level BEFORE or AFTER triggers.",
            );
        }
        if t.runs_for(Event::Truncate) {
            return is_wrong_kind("view", "Views cannot have TRUNCATE triggers.");
        }
        if t.constraint.is_some() {
            return is_wrong_kind("view", "Views cannot have constraint triggers.");
        }
        if t.old_table.is_some() || t.new_table.is_some() {
            return is_wrong_kind("view", "Triggers on views cannot have transition tables.");
        }
        crate::catalog::plain_columns(&v.columns)
    } else if crate::foreign::table(&*txn, &t.table)?.is_some() {
        return Err(Error::feature("a trigger on a foreign table"));
    } else {
        return Err(Error::undefined_table(format!(
            "relation \"{}\" does not exist",
            shown(&t.table)
        )));
    };
    // What goes with what.
    let has = |e: Event| t.runs_for(e);
    if has(Event::Truncate) && t.each_row {
        return Err(Error::feature(
            "TRUNCATE FOR EACH ROW triggers are not supported",
        ));
    }
    if t.timing == Timing::Instead {
        if !t.each_row {
            return Err(Error::feature("INSTEAD OF triggers must be FOR EACH ROW"));
        }
        if t.when.is_some() {
            return Err(Error::feature(
                "INSTEAD OF triggers cannot have WHEN conditions",
            ));
        }
        if !t.columns.is_empty() {
            return Err(Error::feature(
                "INSTEAD OF triggers cannot have column lists",
            ));
        }
    }
    if t.old_table.is_some() || t.new_table.is_some() {
        if t.timing != Timing::After {
            return wrong("transition table name can only be specified for an AFTER trigger");
        }
        if has(Event::Truncate) {
            return wrong("TRUNCATE triggers with transition tables are not supported");
        }
        if t.events.count_ones() != 1 {
            return Err(Error::feature(
                "transition tables cannot be specified for triggers with more than one event",
            ));
        }
        if !t.columns.is_empty() {
            return Err(Error::feature(
                "transition tables cannot be specified for triggers with column lists",
            ));
        }
        if t.new_table.is_some() && has(Event::Delete) {
            return wrong("NEW TABLE can only be specified for an INSERT or UPDATE trigger");
        }
        if t.old_table.is_some() && has(Event::Insert) {
            return wrong("OLD TABLE can only be specified for a DELETE or UPDATE trigger");
        }
        if t.old_table == t.new_table {
            return wrong("OLD TABLE name and NEW TABLE name cannot be the same");
        }
    }
    for (i, c) in t.columns.iter().enumerate() {
        if !columns.iter().any(|x| x.name == *c) {
            return Err(Error::undefined_column(format!(
                "column \"{c}\" of relation \"{}\" does not exist",
                shown(&t.table)
            )));
        }
        if t.columns[..i].contains(c) {
            return Err(Error::duplicate_column(format!(
                "column \"{c}\" specified more than once"
            )));
        }
    }
    if let Some(w) = &t.when {
        when(&*txn, reg, &t, &columns, w)?;
    }
    // Its function: of no arguments, which returns `trigger`.
    let all = crate::routines::named(&*txn, &t.function)?;
    let Some(f) = all.iter().find(|r| r.given().next().is_none()) else {
        return Err(Error::undefined_function(format!(
            "function {}() does not exist",
            shown(&t.function)
        )));
    };
    if f.fires != Some(crate::routines::Fires::Trigger) {
        return Err(Error::invalid_object_definition(format!(
            "function {} must return type trigger",
            shown(&f.name)
        )));
    }
    crate::privileges::Checker::new().require(
        &*txn,
        crate::privileges::Kind::Function,
        &f.object(),
        crate::privileges::EXECUTE,
        None,
    )?;
    t.function = f.object();
    if let Some(old) = get(&*txn, &t.table, &t.name)? {
        if !replace {
            return Err(Error::duplicate_object(format!(
                "trigger \"{}\" for relation \"{}\" already exists",
                t.name,
                shown(&t.table)
            )));
        }
        if t.constraint.is_some() {
            return Err(Error::feature(
                "CREATE OR REPLACE CONSTRAINT TRIGGER is not supported",
            ));
        }
        if old.constraint.is_some() {
            return Err(Error::duplicate_object(format!(
                "trigger \"{}\" for relation \"{}\" is a constraint trigger",
                t.name,
                shown(&t.table)
            )));
        }
        t.enabled = old.enabled;
        t.comment = old.comment;
    }
    put(txn, &t)?;
    touch(txn, &t.table)
}

/// `DROP TRIGGER [IF EXISTS] name ON table`.
pub fn drop(txn: &mut dyn KvTxn, table: &str, name: &str, if_exists: bool) -> Result<()> {
    if !exists(&*txn, table)? {
        if if_exists {
            return Ok(());
        }
        return Err(Error::undefined_table(format!(
            "relation \"{}\" does not exist",
            shown(table)
        )));
    }
    if get(&*txn, table, name)?.is_none() {
        return match if_exists {
            true => Ok(()),
            false => Err(missing(table, name)),
        };
    }
    delete(txn, table, name)?;
    touch(txn, table)
}

fn exists(txn: &dyn KvTxn, table: &str) -> Result<bool> {
    Ok(
        crate::catalog::get_table(txn, table)?.is_some()
            || crate::views::get(txn, table)?.is_some(),
    )
}

/// `ALTER TRIGGER name ON table RENAME TO to`.
pub fn rename(txn: &mut dyn KvTxn, table: &str, name: &str, to: &str) -> Result<()> {
    let mut t = get(&*txn, table, name)?.ok_or_else(|| missing(table, name))?;
    if get(&*txn, table, to)?.is_some() {
        return Err(Error::duplicate_object(format!(
            "trigger \"{to}\" for relation \"{}\" already exists",
            shown(table)
        )));
    }
    delete(txn, table, name)?;
    t.name = to.to_string();
    put(txn, &t)?;
    touch(txn, table)
}

/// `COMMENT ON TRIGGER name ON table IS text`.
pub fn comment(txn: &mut dyn KvTxn, table: &str, name: &str, text: Option<&str>) -> Result<()> {
    let mut t = get(&*txn, table, name)?.ok_or_else(|| missing(table, name))?;
    t.comment = text.map(str::to_string);
    put(txn, &t)
}

/// `ALTER TABLE table ENABLE | DISABLE TRIGGER which`.
pub fn switch(txn: &mut dyn KvTxn, table: &str, which: &Which, on: bool) -> Result<()> {
    if let Which::Named(name) = which
        && get(&*txn, table, name)?.is_none()
    {
        return Err(missing(table, name));
    }
    for mut t in of(&*txn, table)? {
        if matches!(which, Which::Named(n) if *n != t.name) || t.enabled == on {
            continue;
        }
        t.enabled = on;
        put(txn, &t)?;
    }
    touch(txn, table)
}

/// Relation `from` is called `to` now.
pub(crate) fn relation_renamed(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut t in of(&*txn, from)? {
        delete(txn, from, &t.name)?;
        t.table = to.to_string();
        put(txn, &t)?;
    }
    Ok(())
}

/// Column `from` of `table` is called `to` now.
pub(crate) fn column_renamed(txn: &mut dyn KvTxn, table: &str, from: &str, to: &str) -> Result<()> {
    for t in of(&*txn, table)? {
        let mut new = t.clone();
        for c in new.columns.iter_mut().filter(|c| *c == from) {
            *c = to.to_string();
        }
        if let Some(w) = &t.when {
            let w = crate::alter::rename_column_in(w, "old", from, to)?;
            new.when = Some(crate::alter::rename_column_in(&w, "new", from, to)?);
        }
        if new != t {
            put(txn, &new)?;
        }
    }
    Ok(())
}

/// The triggers of `table` that name its `column`.
pub(crate) fn naming(txn: &dyn KvTxn, table: &str, column: &str) -> Result<Vec<Trigger>> {
    let names = |t: &Trigger| {
        t.columns.iter().any(|c| c == column)
            || (t.when.as_ref()).is_some_and(|w| {
                ["old", "new"]
                    .iter()
                    .any(|r| crate::alter::names_column(w, r, column))
            })
    };
    Ok(of(txn, table)?.into_iter().filter(names).collect())
}

/// The function kept as `from` is kept as `to` now.
pub(crate) fn function_renamed(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut t in all(&*txn)? {
        if t.function == from {
            t.function = to.to_string();
            put(txn, &t)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- bound

/// The columns of relation `name`: a table's or a view's.
pub(crate) fn columns_of(txn: &dyn KvTxn, name: &str) -> Result<Vec<Column>> {
    if let Some(t) = crate::catalog::get_table(txn, name)? {
        return Ok(t.columns);
    }
    let v = crate::views::get(txn, name)?;
    Ok(v.map_or_else(Vec::new, |v| crate::catalog::plain_columns(&v.columns)))
}

/// `WHEN`'s condition over the old row, then the new.
pub(crate) fn when(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &Trigger,
    columns: &[Column],
    text: &str,
) -> Result<Expr> {
    use crate::lexer::{Token, tokenize_spans};
    let toks = tokenize_spans(text)?;
    let not_there = |which: &str, why: &str| {
        Err(Error::invalid_object_definition(format!(
            "{why} trigger's WHEN condition cannot reference {which} values"
        )))
    };
    // `old` alone, or `old.*`, is a row of its fields.
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (i, (k, span)) in toks.iter().enumerate() {
        let Token::Word(w) = k else { continue };
        let after_dot = i > 0 && toks[i - 1].0 == Token::Op(".");
        if after_dot || !["old", "new"].contains(&w.as_str()) {
            continue;
        }
        match w.as_str() {
            _ if !t.each_row => {
                return Err(Error::invalid_object_definition(
                    "statement trigger's WHEN condition cannot reference column values",
                ));
            }
            "old" if t.runs_for(Event::Insert) => return not_there("OLD", "INSERT"),
            "new" if t.runs_for(Event::Delete) => return not_there("NEW", "DELETE"),
            _ => {}
        }
        let next = |n: usize| toks.get(i + n).map(|(t, _)| t);
        let end = match (next(1), next(2)) {
            (Some(Token::Op(".")), Some(Token::Op("*"))) => toks[i + 2].1.end,
            (Some(Token::Op(".")), _) => continue,
            _ => span.end,
        };
        out.push_str(&text[at..span.start]);
        let fields: Vec<String> = columns
            .iter()
            .map(|c| format!("{w}.{}", crate::definitions::ident(&c.name)))
            .collect();
        out.push_str(&format!("ROW({})", fields.join(", ")));
        at = end;
    }
    out.push_str(&text[at..]);
    let mut scope = crate::binder::Scope::default();
    for side in ["old", "new"] {
        scope
            .cols
            .extend(columns.iter().map(|c| crate::binder::ScopeCol {
                table: Some(side.into()),
                name: c.name.clone(),
                ty: Some(c.ty),
                hidden: false,
                origin: None,
                denied: None,
                not_null: false,
            }));
    }
    let e = crate::binder::Binder::new(txn, reg)
        .condition_of("WHEN", &crate::parser::parse_expr(&out)?, &scope)
        .map_err(|e| match e.code {
            "42601" => crate::parser::parse_expr(text).err().unwrap_or(e),
            _ => e,
        })?;
    if e.has_subquery() {
        return Err(Error::feature(
            "cannot use subquery in trigger WHEN condition",
        ));
    }
    if t.timing == Timing::Before {
        let n = columns.len();
        let read = e.columns();
        if let Some(c) = read
            .iter()
            .filter_map(|&c| c.checked_sub(n))
            .find(|&c| columns[c].generated.is_some())
        {
            return Err(Error::invalid_object_definition(
                "BEFORE trigger's WHEN condition cannot reference NEW generated columns",
            )
            .with_detail(format!(
                "Column \"{}\" is a generated column.",
                columns[c].name
            )));
        }
    }
    Ok(e)
}

/// What its triggers know of a table or a view.
pub(crate) struct Relation {
    name: String,
    id: i64,
    /// The row's fields as PL/pgSQL has them.
    fields: Fields,
    columns: Vec<Column>,
    /// The stored generated columns: not made yet in a `BEFORE` trigger.
    generated: Vec<usize>,
}

/// The number a table is told by (`TG_RELID`), as [`crate::ext`]'s
/// front ends give it.
pub fn table_oid(id: u32) -> i64 {
    16_384 + 1000 * i64::from(id)
}

impl Relation {
    fn new(name: &str, id: i64, columns: &[Column]) -> Relation {
        let field = |c: &Column| Attribute {
            name: c.name.clone(),
            ty: c.ty,
            max_len: c.max_len,
            numeric: c.numeric,
        };
        let generated = |c: &Column| matches!(c.generated, Some(crate::ast::Generated::Stored(_)));
        Relation {
            name: name.to_string(),
            id,
            fields: Arc::new(columns.iter().map(field).collect()),
            generated: (0..columns.len())
                .filter(|&i| generated(&columns[i]))
                .collect(),
            columns: columns.to_vec(),
        }
    }
}

/// A trigger ready to run.
struct Armed {
    t: Trigger,
    /// The number of the table it is of (a partition's: of its table).
    table: u32,
    when: Option<Expr>,
    /// `UPDATE OF`'s columns.
    columns: Vec<usize>,
    routine: Arc<Routine>,
    /// Its function reads and writes no table: rows need not be written
    /// one by one for it.
    quiet: bool,
}

impl Armed {
    fn runs(&self, timing: Timing, each_row: bool, event: Event, set: &[usize]) -> bool {
        self.t.timing == timing
            && self.t.each_row == each_row
            && self.t.runs_for(event)
            && (event != Event::Update
                || self.columns.is_empty()
                || self.columns.iter().any(|c| set.contains(c)))
    }
}

/// The triggers of a table that are switched on, by name.
pub(crate) struct OnTable {
    relation: Relation,
    all: Vec<Armed>,
    reg: Registry,
}

/// The triggers of `t` that are switched on, a partition's table's row
/// triggers among them (`None`: none).
pub(crate) fn on(txn: &dyn KvTxn, reg: &Registry, t: &Table) -> Result<Option<Arc<OnTable>>> {
    let part = crate::catalog_cache::Part::Triggers;
    crate::catalog_cache::memo(txn, part, &t.name, || {
        let mut own = of(txn, &t.name)?;
        if let Some((parent, _)) = &t.partition_of {
            own.extend(of(txn, parent)?.into_iter().filter(|p| p.each_row));
        }
        arm(txn, reg, &t.name, table_oid(t.id), &t.columns, own)
    })
}

/// The same of view `v`.
fn on_view(
    txn: &dyn KvTxn,
    reg: &Registry,
    v: &crate::views::View,
) -> Result<Option<Arc<OnTable>>> {
    let part = crate::catalog_cache::Part::Triggers;
    crate::catalog_cache::memo(txn, part, &v.name, || {
        let columns = crate::catalog::plain_columns(&v.columns);
        arm(txn, reg, &v.name, 0, &columns, of(txn, &v.name)?)
    })
}

fn arm(
    txn: &dyn KvTxn,
    reg: &Registry,
    name: &str,
    id: i64,
    columns: &[Column],
    mut own: Vec<Trigger>,
) -> Result<Option<Arc<OnTable>>> {
    own.retain(|t| t.enabled);
    if own.is_empty() {
        return Ok(None);
    }
    own.sort_by(|a, b| a.name.cmp(&b.name));
    let mut all = Vec::with_capacity(own.len());
    for t in own {
        let routine = crate::routines::by_object(txn, &t.function)?
            .ok_or_else(|| Error::internal("a trigger's function is gone"))?;
        all.push(Armed {
            when: match &t.when {
                Some(w) => Some(when(txn, reg, &t, columns, w)?),
                None => None,
            },
            columns: t
                .columns
                .iter()
                .filter_map(|n| columns.iter().position(|c| c.name == *n))
                .collect(),
            quiet: quiet(reg, &routine.body),
            table: crate::catalog::get_table(txn, &t.table)?.map_or(0, |t| t.id),
            routine: Arc::new(crate::routines::told(&routine)),
            t,
        });
    }
    Ok(Some(Arc::new(OnTable {
        relation: Relation::new(name, id, columns),
        all,
        reg: reg.clone(),
    })))
}

/// Whether a body of PL/pgSQL is sure to read and write no table: it has
/// no word of a statement of SQL, and calls the engine's functions alone.
fn quiet(reg: &Registry, body: &str) -> bool {
    use crate::lexer::{Token, tokenize_spans};
    const STATEMENTS: [&str; 16] = [
        "select", "insert", "update", "delete", "merge", "truncate", "with", "values", "table",
        "from", "perform", "execute", "call", "open", "fetch", "do",
    ];
    // (Words before a parenthesis that call nothing.)
    const WORDS: [&str; 24] = [
        "if", "elsif", "elseif", "and", "or", "not", "in", "case", "when", "then", "else",
        "return", "coalesce", "nullif", "greatest", "least", "while", "row", "array", "any", "all",
        "cast", "varchar", "numeric",
    ];
    let Ok(toks) = tokenize_spans(body) else {
        return false;
    };
    toks.iter().enumerate().all(|(i, (t, _))| {
        let Token::Word(w) = t else {
            return !matches!(t, Token::Quoted(_))
                || toks.get(i + 1).is_none_or(|n| n.0 != Token::Op("("));
        };
        // (`INSERT` as a word of `TG_OP = 'INSERT'` is a string.)
        if STATEMENTS.contains(&w.as_str()) {
            return false;
        }
        let called = toks.get(i + 1).is_some_and(|n| n.0 == Token::Op("("));
        let qualified = i > 0 && toks[i - 1].0 == Token::Op(".");
        !called || (!qualified && (WORDS.contains(&w.as_str()) || reg.has_function(w)))
    })
}

// ------------------------------------------------------------------ it runs

/// Rows a trigger's function reads by a name (`REFERENCING … TABLE AS`).
#[derive(Clone)]
struct Transition {
    name: String,
    columns: Fields,
    rows: Arc<Stored>,
}

thread_local! {
    /// What the running trigger's function reads.
    static TABLES: RefCell<Vec<Transition>> = const { RefCell::new(Vec::new()) };
    /// How many triggers' functions run in one another.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// How many triggers' functions run in one another now.
pub fn depth() -> usize {
    DEPTH.with(Cell::get)
}

/// The rows the running trigger's function calls `name`: their columns, and
/// what reads them.
pub(crate) fn transition(name: &str) -> Option<(Fields, crate::ext::TableFnRef)> {
    TABLES.with(|t| {
        let t = t.borrow();
        let one = t.iter().find(|t| t.name == name)?;
        let f = crate::ext::TableFnRef::new(Arc::new(one.clone()));
        Some((one.columns.clone(), f))
    })
}

/// Runs `f`, which knows no such rows: another database's views.
pub(crate) fn without_transitions<T>(f: impl FnOnce() -> T) -> T {
    struct Back(Vec<Transition>);
    impl Drop for Back {
        fn drop(&mut self) {
            TABLES.with(|t| *t.borrow_mut() = std::mem::take(&mut self.0));
        }
    }
    let _back = Back(TABLES.with(RefCell::take));
    f()
}

/// Whether the running function has such rows: what is bound may read
/// them, and is not to be kept.
pub(crate) fn has_transitions() -> bool {
    TABLES.with(|t| !t.borrow().is_empty())
}

impl crate::ext::TableFunction for Transition {
    fn name(&self) -> &str {
        &self.name
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        0..=0
    }

    fn resolve(&self, _: &[crate::ext::ArgInfo]) -> Result<crate::ext::TableSignature> {
        let one = |a: &Attribute| (a.name.clone(), Some(a.ty));
        Ok(crate::ext::TableSignature {
            args: Vec::new(),
            columns: self.columns.iter().map(one).collect(),
        })
    }

    fn rows(&self, cx: &crate::ext::CallContext<'_>, args: &[Value]) -> Result<Vec<Row>> {
        self.stream(cx, args)?.collect()
    }

    fn stream(
        &self,
        _: &crate::ext::CallContext<'_>,
        _: &[Value],
    ) -> Result<Box<dyn Iterator<Item = Result<Row>>>> {
        Ok(match &*self.rows {
            Stored::Run(run) => Box::new(run.iter()),
            Stored::Memory(_) => {
                let rows = self.rows.clone();
                Box::new((0..rows.len()).map(move |i| match &*rows {
                    Stored::Memory(r) => Ok(r[i].clone()),
                    Stored::Run(_) => unreachable!("rows in memory"),
                }))
            }
        })
    }
}

/// Runs `f`, the body of a routine: a trigger's own rows are its own.
pub(crate) fn hidden<T>(f: impl FnOnce() -> T) -> T {
    if TABLES.with(|t| t.borrow().is_empty()) {
        return f();
    }
    given(Vec::new(), f)
}

fn given<T>(tables: Vec<Transition>, f: impl FnOnce() -> T) -> T {
    struct Back(Vec<Transition>);
    impl Drop for Back {
        fn drop(&mut self) {
            TABLES.with(|t| *t.borrow_mut() = std::mem::take(&mut self.0));
        }
    }
    let _back = Back(TABLES.with(|t| t.replace(tables)));
    f()
}

/// Why a trigger runs.
#[derive(Clone, Copy)]
struct Why {
    timing: Timing,
    event: Event,
}

/// Calls trigger `a` of `r`: what its function returns, a row or `NULL`.
#[allow(clippy::too_many_arguments)]
fn call(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    r: &Relation,
    a: &Armed,
    why: Why,
    old: Option<Row>,
    new: Option<Row>,
    tables: Vec<Transition>,
) -> Result<Option<Row>> {
    struct Up;
    impl Drop for Up {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get() - 1));
        }
    }
    DEPTH.with(|d| d.set(d.get() + 1));
    let _up = Up;
    let text = |s: &str| Value::Text(s.into());
    let plain = crate::schemas::plain(&r.name);
    let rest = vec![
        text(&a.t.name),
        text(why.timing.word()),
        text(if a.t.each_row { "ROW" } else { "STATEMENT" }),
        text(why.event.word()),
        Value::Int(r.id),
        text(plain),
        text(plain),
        text(crate::schemas::schema_of(&r.name)),
        Value::Int(a.t.args.len() as i64),
        Value::Array(a.t.args.iter().map(|s| text(s)).collect()),
    ];
    let records = [(new, r.fields.clone()), (old, r.fields.clone())];
    let out = given(tables, || {
        crate::routines::fired(txn, reg, &a.routine, &r.name, records.into(), rest)
    })?;
    match out {
        Value::Null => Ok(None),
        Value::Record(f) => Ok(Some(f.to_vec())),
        _ => Err(Error::type_mismatch(
            "cannot return non-composite value from function returning composite type",
        )),
    }
}

/// Whether `a`'s `WHEN` holds.
fn holds(
    txn: &dyn KvTxn,
    reg: &Registry,
    r: &Relation,
    a: &Armed,
    old: Option<&Row>,
    new: Option<&Row>,
) -> Result<bool> {
    let Some(w) = &a.when else { return Ok(true) };
    let n = r.columns.len();
    let mut both = Vec::with_capacity(2 * n);
    for side in [old, new] {
        match side {
            Some(row) => both.extend_from_slice(&row[..n]),
            None => both.resize(both.len() + n, Value::Null),
        }
    }
    let ctx = Ctx::new(txn, reg, &[]);
    w.holds(&crate::exec::env(&both, &ctx, None))
}

/// The row a trigger returned in place of `given`, its values the
/// columns'.
fn returned(txn: &dyn KvTxn, r: &Relation, given: &Row, row: Row) -> Result<Row> {
    if row.len() != r.columns.len() {
        return Err(Error::type_mismatch(
            "returned row structure does not match the structure of the triggering table",
        )
        .with_detail(format!(
            "Number of returned columns ({}) does not match expected column count ({}).",
            row.len(),
            r.columns.len()
        )));
    }
    row.into_iter()
        .zip(given)
        .zip(&r.columns)
        .map(|((v, was), c)| match v == *was {
            true => Ok(v),
            false => crate::dml::assign_to(txn, v, c),
        })
        .collect()
}

impl OnTable {
    /// Whether a row trigger runs before `event`.
    pub(crate) fn before(&self, event: Event) -> bool {
        self.any(Timing::Before, true, event)
    }

    fn any(&self, timing: Timing, each_row: bool, event: Event) -> bool {
        let of =
            |a: &Armed| a.t.timing == timing && a.t.each_row == each_row && a.t.runs_for(event);
        self.all.iter().any(of)
    }

    /// How many rows may be written together, their `BEFORE` triggers run
    /// first: one, if a function may look at the rows before.
    pub(crate) fn together(&self) -> usize {
        let one = |a: &Armed| a.t.timing == Timing::Before && a.t.each_row && !a.quiet;
        match self.all.iter().any(one) {
            true => 1,
            false => crate::dml::CHUNK,
        }
    }
}

/// Runs the `BEFORE … ROW` triggers of a row about to be written: the row
/// to write (of a `DELETE`, the old one), `None` if one says not to.
pub(crate) fn before_row(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    on: &OnTable,
    event: Event,
    old: Option<&Row>,
    new: Option<Row>,
) -> Result<Option<Row>> {
    row_by_row(txn, reg, on, Timing::Before, event, old, new)
}

fn row_by_row(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    on: &OnTable,
    timing: Timing,
    event: Event,
    old: Option<&Row>,
    mut new: Option<Row>,
) -> Result<Option<Row>> {
    let r = &on.relation;
    let width = r.columns.len();
    let set = crate::routines::queue(|q| q.set()).unwrap_or_default();
    // (Hidden values past the columns are kept beside.)
    let mut hidden = Vec::new();
    if let Some(n) = &mut new {
        hidden = n.split_off(width);
    }
    let old = old.map(|o| o[..width].to_vec());
    for a in on.all.iter().filter(|a| a.runs(timing, true, event, &set)) {
        if let Some(n) = &mut new
            && timing == Timing::Before
        {
            for &g in &r.generated {
                n[g] = Value::Null;
            }
        }
        if !holds(&*txn, reg, r, a, old.as_ref(), new.as_ref())? {
            continue;
        }
        let why = Why { timing, event };
        let out = if a.quiet || timing == Timing::Instead {
            call(txn, reg, r, a, why, old.clone(), new.clone(), Vec::new())?
        } else {
            // What it writes is told apart: a row it changed is not
            // changed again ([`crate::routines::untouched`]).
            let out = crate::routines::over(&*txn, |txn| {
                call(txn, reg, r, a, why, old.clone(), new.clone(), Vec::new())
            })?;
            crate::routines::settle(txn)?;
            out
        };
        let Some(row) = out else { return Ok(None) };
        if let Some(n) = &mut new {
            *n = returned(&*txn, r, n, row)?;
        }
    }
    Ok(match new {
        Some(mut n) => {
            n.append(&mut hidden);
            Some(n)
        }
        None => Some(old.unwrap_or_default()),
    })
}

// ------------------------------------------------- what a statement waits for

/// What the `AFTER` triggers of a running statement wait for.
#[derive(Default)]
pub(crate) struct Queue {
    /// The writes under way, the innermost last.
    open: Vec<Open>,
    groups: Vec<Group>,
    /// The tables whose statement triggers ran before a foreign key's
    /// action, once a statement.
    begun: Vec<(String, Event)>,
}

/// A write under way.
struct Open {
    /// The table the statement names.
    table: String,
    events: Vec<Event>,
    /// The columns its `UPDATE` sets.
    set: Rc<[usize]>,
    /// How many foreign keys' actions led to it.
    depth: usize,
    /// Its place in [`Queue::groups`], once it has one.
    group: Option<usize>,
    /// It runs no trigger of a row (`TRUNCATE`).
    silent: bool,
    /// A row goes from a partition to another: `UPDATE` as the statement
    /// sees it.
    moving: bool,
    /// The table's own triggers.
    on: Option<Arc<OnTable>>,
}

/// What waits of one write.
struct Group {
    table: String,
    depth: usize,
    events: Vec<Event>,
    /// `[table of `tables`, event, old there, new there, triggers, old…,
    /// new…]`, in order.
    rows: Stash,
    tables: Vec<Arc<OnTable>>,
    set: Rc<[usize]>,
    /// The statement's triggers, …
    statement: Option<Arc<OnTable>>,
    /// … and the rows its functions may read, old and new.
    seen: Vec<(Event, Stash, Stash)>,
}

impl Queue {
    fn set(&self) -> Rc<[usize]> {
        self.open
            .last()
            .map_or_else(|| Rc::from([]), |o| o.set.clone())
    }

    fn group(&mut self) -> Option<&mut Group> {
        let o = self.open.last_mut()?;
        let at = match o.group {
            Some(i) => i,
            None => {
                self.groups.push(Group {
                    table: o.table.clone(),
                    depth: o.depth,
                    events: o.events.clone(),
                    rows: Stash::new(),
                    tables: Vec::new(),
                    set: o.set.clone(),
                    statement: None,
                    seen: Vec::new(),
                });
                o.group = Some(self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        Some(&mut self.groups[at])
    }
}

/// A statement's write of a table, while it lasts.
pub(crate) struct Operation(bool);

impl Drop for Operation {
    fn drop(&mut self) {
        if self.0 {
            crate::routines::queue(|q| q.open.pop());
        }
    }
}

impl Operation {
    /// A statement begins to write `t` by `events`, `set` the columns its
    /// `UPDATE` sets: the `BEFORE … STATEMENT` triggers run, over what the
    /// statement reads.  (Part of one under way: nothing.)
    pub(crate) fn begin(
        txn: &dyn KvTxn,
        reg: &Registry,
        t: &Table,
        events: &[Event],
        set: Vec<usize>,
    ) -> Result<Operation> {
        let within = crate::routines::queue(|q| {
            q.open.last().is_some_and(|o| {
                o.silent || (o.table == t.name && events.iter().all(|e| o.events.contains(e)))
            })
        });
        match within {
            Some(false) => Self::start(txn, reg, on(txn, reg, t)?, &t.name, events, set, 0),
            _ => Ok(Operation(false)),
        }
    }

    /// The same, of a foreign key's action.
    pub(crate) fn cascade(
        txn: &mut dyn KvTxn,
        reg: &Registry,
        t: &Table,
        event: Event,
        set: Vec<usize>,
    ) -> Result<Operation> {
        let depth =
            crate::routines::queue(|q| q.open.last().filter(|o| !o.silent).map(|o| o.depth + 1));
        let Some(depth) = depth.flatten() else {
            return Ok(Operation(false));
        };
        let on = on(&*txn, reg, t)?;
        let op = Self::start(&*txn, reg, on, &t.name, &[event], set, depth)?;
        crate::routines::settle(txn)?;
        Ok(op)
    }

    /// `TRUNCATE` of `t`.
    pub(crate) fn truncate(txn: &dyn KvTxn, reg: &Registry, t: &Table) -> Result<Operation> {
        let on = on(txn, reg, t)?;
        let op = Self::start(txn, reg, on, &t.name, &[Event::Truncate], Vec::new(), 0)?;
        crate::routines::queue(|q| {
            if let Some(o) = q.open.last_mut().filter(|_| op.0) {
                o.silent = true;
            }
        });
        Ok(op)
    }

    fn start(
        txn: &dyn KvTxn,
        reg: &Registry,
        on: Option<Arc<OnTable>>,
        table: &str,
        events: &[Event],
        set: Vec<usize>,
        depth: usize,
    ) -> Result<Operation> {
        let set: Rc<[usize]> = set.into();
        let open = Open {
            table: table.to_string(),
            events: events.to_vec(),
            set: set.clone(),
            depth,
            group: None,
            silent: false,
            moving: false,
            on: on.clone(),
        };
        let pushed = crate::routines::queue(|q| {
            let mut open = open;
            // (A foreign key's actions on one table are one write.)
            if depth > 0 {
                open.group = q.groups.iter().position(|g| {
                    g.depth == depth && g.table == open.table && g.events == open.events
                });
            }
            q.open.push(open);
        });
        if pushed.is_none() {
            return Ok(Operation(false));
        }
        let op = Operation(true);
        let Some(on) = on else { return Ok(op) };
        for &event in events {
            if depth > 0 {
                let again = crate::routines::queue(|q| {
                    let one = (table.to_string(), event);
                    let there = q.begun.contains(&one);
                    if !there {
                        q.begun.push(one);
                    }
                    there
                });
                if again == Some(true) {
                    continue;
                }
            }
            for a in &on.all {
                if !a.runs(Timing::Before, false, event, &set)
                    || !holds(txn, reg, &on.relation, a, None, None)?
                {
                    continue;
                }
                let why = Why {
                    timing: Timing::Before,
                    event,
                };
                crate::routines::over(txn, |txn| {
                    call(txn, reg, &on.relation, a, why, None, None, Vec::new())
                })?;
            }
        }
        let after = |a: &Armed| {
            let runs = |e: &Event| a.runs(Timing::After, false, *e, &set);
            events.iter().any(runs)
        };
        if on.all.iter().any(after) {
            crate::routines::queue(|q| {
                if let Some(g) = q.group() {
                    g.statement = Some(on.clone());
                }
            });
        }
        Ok(op)
    }
}

/// Runs `f`, which takes rows from a partition to another.
pub(crate) fn moving<T>(f: impl FnOnce() -> T) -> T {
    let set = |to: bool| {
        crate::routines::queue(|q| {
            if let Some(o) = q.open.last_mut() {
                o.moving = to;
            }
        });
    };
    set(true);
    let out = f();
    set(false);
    out
}

/// Whether a statement writes now that runs row triggers.
pub(crate) fn asked() -> bool {
    crate::routines::queue(|q| q.open.last().is_some_and(|o| !o.silent)) == Some(true)
}

/// The triggers of `t`, if a statement writes it now that runs them.
pub(crate) fn armed(txn: &dyn KvTxn, reg: &Registry, t: &Table) -> Result<Option<Arc<OnTable>>> {
    match asked() {
        true => on(txn, reg, t),
        false => Ok(None),
    }
}

/// What a write of `t`'s rows is to be told of ([`after`]): whether its
/// old and new rows are to be kept for it.
pub(crate) fn wants(on: Option<&Arc<OnTable>>, t: &Table, event: Event) -> bool {
    let row = on.is_some_and(|on| on.any(Timing::After, true, event));
    crate::routines::queue(|q| {
        let Some(o) = q.open.last().filter(|o| !o.silent) else {
            return false;
        };
        row || o.captures(t, event).is_some()
    })
    .unwrap_or(false)
}

impl Open {
    /// The event for which rows of `t` written by `event` are kept to be
    /// read by a trigger of the statement's table.
    fn captures(&self, t: &Table, event: Event) -> Option<Event> {
        let on = self.on.as_ref()?;
        let whole = t.name == self.table
            || (t.partition_of.as_ref()).is_some_and(|(p, _)| *p == self.table);
        let event = if self.moving { Event::Update } else { event };
        let reads =
            |a: &Armed| a.t.runs_for(event) && (a.t.old_table.is_some() || a.t.new_table.is_some());
        (whole && on.all.iter().any(reads)).then_some(event)
    }
}

/// Rows of `t` written, each as it was and as it is: what `AFTER` triggers
/// wait for.
pub(crate) fn after<'r>(
    txn: &dyn KvTxn,
    on: Option<&Arc<OnTable>>,
    t: &Table,
    event: Event,
    rows: impl Iterator<Item = (Option<&'r Row>, Option<&'r Row>)>,
) -> Result<()> {
    if !wants(on, t, event) {
        return Ok(());
    }
    let width = t.columns.len();
    let set = crate::routines::queue(|q| q.set()).unwrap_or_default();
    let mut waiting: Vec<Row> = Vec::new();
    let mut captured: Vec<(Option<Row>, Option<Row>)> = Vec::new();
    let capture = crate::routines::queue(|q| q.open.last()?.captures(t, event)).flatten();
    for (old, new) in rows {
        if capture.is_some() {
            let cut = |r: &Row| r[..width].to_vec();
            captured.push((old.map(cut), new.map(cut)));
        }
        let Some(on) = on else { continue };
        let mut which = Vec::new();
        for (i, a) in on.all.iter().enumerate() {
            if a.runs(Timing::After, true, event, &set)
                && holds(txn, &on.reg, &on.relation, a, old, new)?
            {
                which.extend_from_slice(&(i as u32).to_le_bytes());
            }
        }
        if which.is_empty() {
            continue;
        }
        let mut row = Vec::with_capacity(5 + 2 * width);
        row.push(Value::Int(0));
        row.push(Value::Int(i64::from(event.bit())));
        row.push(Value::Bool(old.is_some()));
        row.push(Value::Bool(new.is_some()));
        row.push(Value::Bytea(which.into()));
        for side in [old, new].into_iter().flatten() {
            row.extend_from_slice(&side[..width]);
        }
        waiting.push(row);
    }
    crate::routines::queue(|q| -> Result<()> {
        if waiting.is_empty() && captured.is_empty() {
            return Ok(());
        }
        let Some(g) = q.group() else { return Ok(()) };
        if let Some(on) = on.filter(|_| !waiting.is_empty()) {
            let at = match g.tables.iter().position(|x| Arc::ptr_eq(x, on)) {
                Some(i) => i,
                None => {
                    g.tables.push(on.clone());
                    g.tables.len() - 1
                }
            };
            for mut row in waiting {
                row[0] = Value::Int(at as i64);
                g.rows.push(row)?;
            }
        }
        if let Some(event) = capture {
            let at = match g.seen.iter().position(|s| s.0 == event) {
                Some(i) => i,
                None => {
                    g.seen.push((event, Stash::new(), Stash::new()));
                    g.seen.len() - 1
                }
            };
            for (old, new) in captured {
                if let Some(o) = old {
                    g.seen[at].1.push(o)?;
                }
                if let Some(n) = new {
                    g.seen[at].2.push(n)?;
                }
            }
        }
        Ok(())
    })
    .unwrap_or(Ok(()))
}

/// As a statement ends: what its `AFTER` triggers waited for.
pub(crate) fn fire(txn: &mut dyn KvTxn, reg: &Registry) -> Result<()> {
    let groups = crate::routines::queue(|q| std::mem::take(&mut q.groups)).unwrap_or_default();
    if groups.is_empty() {
        return Ok(());
    }
    let mut groups = groups;
    groups.sort_by_key(|g| g.depth);
    for g in groups {
        g.fire(txn, reg)?;
    }
    Ok(())
}

impl Group {
    fn fire(self, txn: &mut dyn KvTxn, reg: &Registry) -> Result<()> {
        let fields = |on: &Arc<OnTable>| on.relation.fields.clone();
        let of = self.statement.as_ref().or(self.tables.first());
        let columns = of.map(fields);
        let mut seen: Vec<(Event, Arc<Stored>, Arc<Stored>)> = Vec::new();
        for (event, old, new) in self.seen {
            seen.push((event, Arc::new(old.seal()?), Arc::new(new.seal()?)));
        }
        let tables = |a: &Armed, event: Event| -> Vec<Transition> {
            let mut out = Vec::new();
            let there = seen.iter().find(|s| s.0 == event);
            for (name, new) in [(&a.t.old_table, false), (&a.t.new_table, true)] {
                if let (Some(name), Some(columns)) = (name, &columns) {
                    let rows = there.map(|s| if new { s.2.clone() } else { s.1.clone() });
                    out.push(Transition {
                        name: name.clone(),
                        columns: columns.clone(),
                        rows: rows.unwrap_or_else(|| Arc::new(Stored::Memory(Vec::new()))),
                    });
                }
            }
            out
        };
        let bad = || Error::internal("a waiting trigger's row");
        for row in self.rows.seal()? {
            crate::budget::check_cancelled()?;
            let mut row = row?;
            let mut rest = row.split_off(5);
            let [
                Value::Int(at),
                Value::Int(bit),
                Value::Bool(has_old),
                Value::Bool(has_new),
                Value::Bytea(which),
            ] = &row[..]
            else {
                return Err(bad());
            };
            let on = self.tables.get(*at as usize).ok_or_else(bad)?;
            let event = *(EVENTS.iter())
                .find(|e| i64::from(e.bit()) == *bit)
                .ok_or_else(bad)?;
            let width = on.relation.columns.len();
            let new = has_new.then(|| rest.split_off(if *has_old { width } else { 0 }));
            let old = has_old.then_some(rest);
            for i in which.as_chunks::<4>().0 {
                let i = u32::from_le_bytes(*i) as usize;
                let a = on.all.get(i).ok_or_else(bad)?;
                if let Some(w) = a.t.constraint.filter(|w| w.deferrable)
                    && crate::deferred::keep_event(w.deferred, || crate::deferred::Waiting {
                        constraint: (a.table, a.t.name.clone()),
                        table: on.relation.name.clone(),
                        event,
                        old: old.clone(),
                        new: new.clone(),
                    })?
                {
                    continue;
                }
                let why = Why {
                    timing: Timing::After,
                    event,
                };
                let (old, new) = (old.clone(), new.clone());
                call(txn, reg, &on.relation, a, why, old, new, tables(a, event))?;
            }
        }
        let Some(on) = &self.statement else {
            return Ok(());
        };
        // (As PostgreSQL: the last kind first.)
        for &event in self.events.iter().rev() {
            for a in &on.all {
                if !a.runs(Timing::After, false, event, &self.set)
                    || !holds(&*txn, reg, &on.relation, a, None, None)?
                {
                    continue;
                }
                let why = Why {
                    timing: Timing::After,
                    event,
                };
                call(txn, reg, &on.relation, a, why, None, None, tables(a, event))?;
            }
        }
        Ok(())
    }
}

/// Runs the constraint trigger that waited for `w`
/// (dropped or switched off since: nothing).
pub(crate) fn run_waiting(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    w: &crate::deferred::Waiting,
) -> Result<()> {
    let (table, name) = (w.table.as_str(), w.constraint.1.as_str());
    let (old, new) = (w.old.clone(), w.new.clone());
    let Some(t) = crate::catalog::get_table(&*txn, table)? else {
        return Ok(());
    };
    let Some(on) = on(&*txn, reg, &t)? else {
        return Ok(());
    };
    let Some(a) = on.all.iter().find(|a| a.t.name == name) else {
        return Ok(());
    };
    // (The table's columns may have changed since: as they are now.)
    let width = on.relation.columns.len();
    let fits = |r: &Option<Row>| r.as_ref().is_none_or(|r| r.len() == width);
    if !fits(&old) || !fits(&new) {
        return Err(Error::object_in_use(format!(
            "trigger \"{name}\" waits for rows of \"{}\" as it was",
            shown(table)
        )));
    }
    let why = Why {
        timing: Timing::After,
        event: w.event,
    };
    call(txn, reg, &on.relation, a, why, old, new, Vec::new()).map(|_| ())
}

/// The type of what `name` (`tg_op`, …) is in a trigger's function, in the
/// order its values are given after the two records.
pub(crate) const VARIABLES: [(&str, DataType); 10] = [
    ("tg_name", DataType::Text),
    ("tg_when", DataType::Text),
    ("tg_level", DataType::Text),
    ("tg_op", DataType::Text),
    ("tg_relid", DataType::BigInt),
    ("tg_relname", DataType::Text),
    ("tg_table_name", DataType::Text),
    ("tg_table_schema", DataType::Text),
    ("tg_nargs", DataType::Integer),
    ("tg_argv", DataType::Array(&DataType::Text)),
];

/// `nc_trigger_depth()`.
struct Depth;

impl crate::ext::ScalarFunction for Depth {
    fn name(&self) -> &str {
        "nc_trigger_depth"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        0..=0
    }

    fn resolve(&self, _: &[crate::ext::ArgInfo]) -> Result<crate::ext::Signature> {
        let returns = crate::ext::Returns::Type(Some(DataType::BigInt));
        Ok(crate::ext::Signature::new(Vec::new(), returns))
    }

    fn volatility(&self) -> crate::ext::Volatility {
        crate::ext::Volatility::Stable
    }

    fn call(&self, _: &crate::ext::CallContext<'_>, _: &[Value]) -> Result<Value> {
        Ok(Value::Int(depth() as i64))
    }
}

/// Registers what triggers' functions ask with.
pub fn register(r: &mut Registry) -> Result<()> {
    r.add_function(&["nc_trigger_depth"], Arc::new(Depth))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_read_back() {
        let t = Trigger {
            name: "t".into(),
            table: "s\u{1}x".into(),
            timing: Timing::After,
            events: Event::Insert.bit() | Event::Update.bit(),
            columns: vec!["a".into(), "b".into()],
            each_row: true,
            when: Some("new.a > 1".into()),
            function: "f\u{2}0".into(),
            args: vec!["1".into()],
            old_table: Some("o".into()),
            new_table: None,
            constraint: Some(Waits {
                deferrable: true,
                deferred: false,
            }),
            enabled: true,
            comment: Some("c".into()),
        };
        assert_eq!(Trigger::decode(&t.encode()).unwrap(), t);
    }

    #[test]
    fn what_is_quiet() {
        let reg = Registry::builtin();
        let q = |b: &str| quiet(&reg, b);
        assert!(q(
            "begin new.a := upper(new.b); if (new.a = 'x') then return null; end if; return new; end"
        ));
        assert!(q(
            "begin if tg_op = 'INSERT' then new.at := now(); end if; return new; end"
        ));
        assert!(!q("begin new.a := f_of_mine(new.b); return new; end"));
        assert!(!q("begin insert into log values (1); return new; end"));
        assert!(!q("begin new.a := (select 1); return new; end"));
        assert!(!q("begin new.a := app.upper(new.b); return new; end"));
    }
}
