// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Triggers of the database's definitions (`CREATE EVENT TRIGGER`, PLAN.md
//! §M30 A8 F3): a function run before and after a statement that makes,
//! changes or drops an object of the database.
//!
//! What the statement did is found by comparing the database's definitions
//! ([`crate::definitions`]) before and after it, read only where a trigger
//! asks: so what `CASCADE` took, and what one statement makes beside its
//! table, is told whatever way it went.
//!
//! None runs for what is the server's and not the database's (roles,
//! tokens, access rules, settings), nor for event triggers themselves: one
//! that always fails can still be dropped.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::ast::Statement;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::ext::Registry;
use crate::routines::{Fires, Routine};
use crate::session::Output;
use crate::types::{DataType, Row, Value};

/// Event triggers: `00 31 <name>`.
const PREFIX: &[u8] = &[0x00, 0x31];
/// The version of an event trigger's record.
const EVENT_TRIGGER_VERSION: u8 = 1;

/// The variables its function has.
pub(crate) const VARIABLES: [&str; 2] = ["tg_event", "tg_tag"];

/// When an event trigger runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    /// Before the statement.
    Start,
    /// After it.
    End,
    /// After it, if it dropped anything; before `End`'s.
    Drop,
}

impl On {
    /// Its name.
    pub fn word(self) -> &'static str {
        match self {
            On::Start => "ddl_command_start",
            On::End => "ddl_command_end",
            On::Drop => "sql_drop",
        }
    }

    /// The one named `name`.
    pub fn named(name: &str) -> Result<On> {
        if ["login", "table_rewrite"].contains(&name) {
            return Err(Error::feature(format!("event triggers ON {name}")));
        }
        [On::Start, On::End, On::Drop]
            .into_iter()
            .find(|o| o.word() == name)
            .ok_or_else(|| Error::syntax(format!("unrecognized event name \"{name}\"")))
    }
}

/// An event trigger.
#[derive(Clone, Debug, PartialEq)]
pub struct EventTrigger {
    /// Its name.
    pub name: String,
    /// When it runs.
    pub on: On,
    /// `WHEN TAG IN (…)`: for these statements only.
    pub tags: Vec<String>,
    /// Its function, by name as it is made, then as [`Routine::object`]
    /// names it.
    pub function: String,
    /// Who made it.
    pub owner: String,
    /// Whether it runs.
    pub enabled: bool,
    /// `COMMENT ON EVENT TRIGGER`.
    pub comment: Option<String>,
}

/// What `ALTER EVENT TRIGGER` does.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// `RENAME TO`.
    Rename(String),
    /// `OWNER TO`.
    Owner(String),
    /// `ENABLE`, `DISABLE`.
    Enabled(bool),
    /// `COMMENT ON EVENT TRIGGER`.
    Comment(Option<String>),
}

fn key(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes()].concat()
}

impl EventTrigger {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(EVENT_TRIGGER_VERSION).str(&self.name);
        w.u8(match self.on {
            On::Start => 0,
            On::End => 1,
            On::Drop => 2,
        });
        w.u32(self.tags.len() as u32);
        for t in &self.tags {
            w.str(t);
        }
        w.str(&self.function)
            .str(&self.owner)
            .u8(u8::from(self.enabled))
            .opt_str(self.comment.as_deref());
        w.0
    }

    fn decode(b: &[u8]) -> Result<EventTrigger> {
        let mut r = Reader::new(b);
        let version = r.u8()?;
        if version != EVENT_TRIGGER_VERSION {
            return Err(Error::internal(format!(
                "an event trigger is of a newer version ({version}) than this program reads"
            )));
        }
        Ok(EventTrigger {
            name: r.str()?,
            on: match r.u8()? {
                0 => On::Start,
                1 => On::End,
                _ => On::Drop,
            },
            tags: (0..r.u32()?).map(|_| r.str()).collect::<Result<_>>()?,
            function: r.str()?,
            owner: r.str()?,
            enabled: r.u8()? != 0,
            comment: r.opt_str()?,
        })
    }

    /// The statement that makes it.
    pub fn definition(&self, txn: &dyn KvTxn) -> Result<String> {
        use crate::definitions::{ident, literal};
        let mut s = format!(
            "CREATE EVENT TRIGGER {} ON {}",
            ident(&self.name),
            self.on.word()
        );
        if !self.tags.is_empty() {
            let tags: Vec<String> = self.tags.iter().map(|t| literal(t)).collect();
            s.push_str(&format!(" WHEN TAG IN ({})", tags.join(", ")));
        }
        s.push_str(&format!(
            " EXECUTE FUNCTION {}()",
            ident(&super::function_name(txn, &self.function)?)
        ));
        Ok(s)
    }

    fn runs(&self, on: On, tag: &str) -> bool {
        self.enabled
            && self.on == on
            && (self.tags.is_empty() || self.tags.iter().any(|t| t == tag))
    }
}

/// Every event trigger, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Arc<Vec<EventTrigger>>> {
    let part = crate::catalog_cache::Part::EventTriggers;
    crate::catalog_cache::memo(txn, part, "", || {
        let found = crate::catalog::scan_prefix(txn, PREFIX)?;
        let read: Result<Vec<_>> = (found.iter())
            .map(|(_, v)| EventTrigger::decode(v))
            .collect();
        Ok(Arc::new(read?))
    })
}

fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<EventTrigger>> {
    txn.get(&key(name))?
        .map(|b| EventTrigger::decode(&b))
        .transpose()
}

pub(crate) fn put(txn: &mut dyn KvTxn, t: &EventTrigger) -> Result<()> {
    txn.sql_objects()?;
    Ok(txn.put(&key(&t.name), &t.encode())?)
}

fn missing(name: &str) -> Error {
    Error::undefined_object(format!("event trigger \"{name}\" does not exist"))
}

fn exists(name: &str) -> Error {
    Error::duplicate_object(format!("event trigger \"{name}\" already exists"))
}

/// `CREATE EVENT TRIGGER`: an administrator's.
pub fn create(txn: &mut dyn KvTxn, t: &EventTrigger) -> Result<()> {
    if !crate::access::current().superuser {
        return Err(Error::insufficient_privilege(format!(
            "permission denied to create event trigger \"{}\"",
            t.name
        ))
        .with_hint("Must be superuser to create an event trigger."));
    }
    if get(&*txn, &t.name)?.is_some() {
        return Err(exists(&t.name));
    }
    for tag in &t.tags {
        let known = TAGS.contains(&tag.as_str());
        if !known && tag.split(' ').any(|w| ["ROLE", "DATABASE"].contains(&w)) {
            return Err(Error::feature(format!(
                "event triggers are not supported for {tag}"
            )));
        }
        if !known {
            return Err(Error::syntax(format!(
                "filter value \"{tag}\" not recognized for filter variable \"tag\""
            )));
        }
    }
    let all = crate::routines::named(&*txn, &t.function)?;
    let Some(f) = all.iter().find(|r| r.given().next().is_none()) else {
        return Err(Error::undefined_function(format!(
            "function {}() does not exist",
            crate::schemas::shown(&t.function)
        )));
    };
    if f.fires != Some(Fires::Event) {
        return Err(Error::invalid_object_definition(format!(
            "function {} must return type event_trigger",
            crate::schemas::shown(&f.name)
        )));
    }
    let mut t = t.clone();
    t.function = f.object();
    t.owner = crate::access::current().user.clone();
    put(txn, &t)
}

fn owned(txn: &dyn KvTxn, name: &str) -> Result<EventTrigger> {
    let t = get(txn, name)?.ok_or_else(|| missing(name))?;
    let who = crate::access::current();
    if !who.superuser && who.user != t.owner {
        return Err(Error::insufficient_privilege(format!(
            "must be owner of event trigger {name}"
        )));
    }
    Ok(t)
}

/// `ALTER EVENT TRIGGER`, `COMMENT ON EVENT TRIGGER`.
pub fn alter(txn: &mut dyn KvTxn, name: &str, change: &Change) -> Result<()> {
    let mut t = owned(&*txn, name)?;
    match change {
        Change::Rename(to) => {
            if get(&*txn, to)?.is_some() {
                return Err(exists(to));
            }
            txn.delete(&key(name))?;
            t.name = to.clone();
        }
        Change::Owner(to) => {
            let r = crate::roles::get(&*txn, to)?
                .ok_or_else(|| Error::undefined_object(format!("role \"{to}\" does not exist")))?;
            if !r.superuser {
                return Err(Error::insufficient_privilege(format!(
                    "permission denied to change owner of event trigger \"{name}\""
                ))
                .with_hint("The owner of an event trigger must be a superuser."));
            }
            t.owner = to.clone();
        }
        Change::Enabled(on) => t.enabled = *on,
        Change::Comment(c) => t.comment = c.clone(),
    }
    put(txn, &t)
}

/// `DROP EVENT TRIGGER`.
pub fn drop(txn: &mut dyn KvTxn, name: &str, if_exists: bool) -> Result<()> {
    if if_exists && get(&*txn, name)?.is_none() {
        return Ok(());
    }
    owned(&*txn, name)?;
    Ok(txn.delete(&key(name))?)
}

/// The function kept as `from` is kept as `to` now.
pub(crate) fn function_renamed(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for t in all(&*txn)?.iter().filter(|t| t.function == from) {
        let mut t = t.clone();
        t.function = to.to_string();
        put(txn, &t)?;
    }
    Ok(())
}

/// Event triggers of `from` become `to`'s (a renamed role).
pub(crate) fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for t in all(&*txn)?.iter().filter(|t| t.owner == from) {
        let mut t = t.clone();
        t.owner = to.to_string();
        put(txn, &t)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ it runs

/// The tags event triggers run for.
pub const TAGS: [&str; 75] = [
    "ALTER COLLECTION",
    "ALTER DEFAULT PRIVILEGES",
    "ALTER DOMAIN",
    "ALTER FUNCTION",
    "ALTER INDEX",
    "ALTER POLICY",
    "ALTER PROCEDURE",
    "ALTER QUEUE",
    "ALTER ROUTINE",
    "ALTER SCHEDULE",
    "ALTER SCHEMA",
    "ALTER SEQUENCE",
    "ALTER SERVER",
    "ALTER STREAM",
    "ALTER TABLE",
    "ALTER TRIGGER",
    "ALTER TYPE",
    "ALTER USER MAPPING",
    "ALTER VIEW",
    "ANALYZE",
    "ATTACH",
    "COMMENT",
    "CREATE CHANGEFEED",
    "CREATE COLLECTION",
    "CREATE DOMAIN",
    "CREATE FOREIGN TABLE",
    "CREATE FUNCTION",
    "CREATE INDEX",
    "CREATE MATERIALIZED VIEW",
    "CREATE MEMORY STORE",
    "CREATE MODEL",
    "CREATE POLICY",
    "CREATE PROCEDURE",
    "CREATE PROPERTY GRAPH",
    "CREATE QUEUE",
    "CREATE SCHEDULE",
    "CREATE SCHEMA",
    "CREATE SEQUENCE",
    "CREATE SERVER",
    "CREATE STATISTICS",
    "CREATE STREAM",
    "CREATE TABLE",
    "CREATE TABLE AS",
    "CREATE TRIGGER",
    "CREATE TYPE",
    "CREATE USER MAPPING",
    "CREATE VIEW",
    "DETACH",
    "DROP CHANGEFEED",
    "DROP COLLECTION",
    "DROP DOMAIN",
    "DROP FOREIGN TABLE",
    "DROP FUNCTION",
    "DROP INDEX",
    "DROP MATERIALIZED VIEW",
    "DROP MODEL",
    "DROP POLICY",
    "DROP PROCEDURE",
    "DROP PROPERTY GRAPH",
    "DROP QUEUE",
    "DROP ROUTINE",
    "DROP SCHEDULE",
    "DROP SCHEMA",
    "DROP SEQUENCE",
    "DROP SERVER",
    "DROP STATISTICS",
    "DROP STREAM",
    "DROP TABLE",
    "DROP TRIGGER",
    "DROP TYPE",
    "DROP USER MAPPING",
    "DROP VIEW",
    "GRANT",
    "IMPORT FOREIGN SCHEMA",
    "REVOKE",
];

/// The tag of a statement event triggers run for.
fn tag(s: &Statement) -> Option<&'static str> {
    use crate::routines::RoutineKind;
    use Statement as S;
    let routine = |kind: Option<RoutineKind>, [f, p, r]: [&'static str; 3]| match kind {
        Some(RoutineKind::Function) => f,
        Some(RoutineKind::Procedure) => p,
        None => r,
    };
    Some(match s {
        S::CreateTable { .. } | S::CreatePartition { .. } => "CREATE TABLE",
        S::CreateTableAs { .. } => "CREATE TABLE AS",
        S::CreateChunkTable { .. } => "CREATE TABLE",
        S::DropTable { .. } => "DROP TABLE",
        S::CreateIndex { .. } => "CREATE INDEX",
        S::RenameIndex { .. } => "ALTER INDEX",
        S::DropIndex { .. } => "DROP INDEX",
        S::AttachPartition { .. }
        | S::DetachPartition { .. }
        | S::SetExpiry { .. }
        | S::SetRetention { .. }
        | S::SetSubject { .. }
        | S::SetStoragePolicy { .. }
        | S::SetTableOptions { .. }
        | S::SetStorage { .. }
        | S::SetColumnModel { .. }
        | S::AlterTable { .. }
        | S::AlterColumnType { .. }
        | S::SetRowSecurity { .. }
        | S::AddColumn { .. }
        | S::AddConstraint { .. }
        | S::DropConstraint { .. } => "ALTER TABLE",
        S::CreateMemoryStore { .. } => "CREATE MEMORY STORE",
        S::CreateCollection { .. } => "CREATE COLLECTION",
        S::AlterCollection { .. } => "ALTER COLLECTION",
        S::DropCollection { .. } => "DROP COLLECTION",
        S::CreateStream { .. } => "CREATE STREAM",
        S::AlterStream { .. } => "ALTER STREAM",
        S::DropStream { .. } => "DROP STREAM",
        S::CreateChangefeed { .. } => "CREATE CHANGEFEED",
        S::DropChangefeed { .. } => "DROP CHANGEFEED",
        S::CreateQueue { .. } => "CREATE QUEUE",
        S::AlterQueue { .. } => "ALTER QUEUE",
        S::DropQueue { .. } => "DROP QUEUE",
        S::CreateMaterializedView { .. } => "CREATE MATERIALIZED VIEW",
        S::DropMaterializedView { .. } => "DROP MATERIALIZED VIEW",
        S::CreateView(_) => "CREATE VIEW",
        S::AlterView { .. } => "ALTER VIEW",
        S::DropView { .. } => "DROP VIEW",
        S::Comment { .. }
        | S::CommentView { .. }
        | S::CommentRoutine { .. }
        | S::CommentType { .. } => "COMMENT",
        S::CreateModel { .. } => "CREATE MODEL",
        S::DropModel { .. } => "DROP MODEL",
        S::CreateServer { .. } => "CREATE SERVER",
        S::AlterServer { .. } => "ALTER SERVER",
        S::DropServer { .. } => "DROP SERVER",
        S::CreateUserMapping { .. } => "CREATE USER MAPPING",
        S::AlterUserMapping { .. } => "ALTER USER MAPPING",
        S::DropUserMapping { .. } => "DROP USER MAPPING",
        S::CreateForeignTable { .. } => "CREATE FOREIGN TABLE",
        S::DropForeignTable { .. } => "DROP FOREIGN TABLE",
        S::ImportForeignSchema { .. } => "IMPORT FOREIGN SCHEMA",
        S::Attach { .. } => "ATTACH",
        S::Detach { .. } => "DETACH",
        S::CreateSchema { .. } => "CREATE SCHEMA",
        S::DropSchema { .. } => "DROP SCHEMA",
        S::RenameSchema { .. } | S::SchemaOwner { .. } => "ALTER SCHEMA",
        S::CreateSequence { .. } => "CREATE SEQUENCE",
        S::AlterSequence { .. } => "ALTER SEQUENCE",
        S::DropSequence { .. } => "DROP SEQUENCE",
        S::Grant { revoke, .. } => match revoke {
            false => "GRANT",
            true => "REVOKE",
        },
        S::AlterDefaultPrivileges { .. } => "ALTER DEFAULT PRIVILEGES",
        S::CreatePolicy(_) => "CREATE POLICY",
        S::DropPolicy { .. } => "DROP POLICY",
        S::CreateEnum { .. } | S::CreateComposite { .. } => "CREATE TYPE",
        S::CreateDomain(_) => "CREATE DOMAIN",
        S::AlterDomain { .. } => "ALTER DOMAIN",
        S::AlterType { .. } => "ALTER TYPE",
        S::DropType { domain: true, .. } => "DROP DOMAIN",
        S::DropType { .. } => "DROP TYPE",
        S::CreateRoutine(c) => routine(Some(c.kind), ["CREATE FUNCTION", "CREATE PROCEDURE", ""]),
        S::AlterRoutine { routine: r, .. } => routine(
            r.kind,
            ["ALTER FUNCTION", "ALTER PROCEDURE", "ALTER ROUTINE"],
        ),
        S::DropRoutine { routines, .. } => {
            let kind = routines.first().and_then(|r| r.kind);
            routine(kind, ["DROP FUNCTION", "DROP PROCEDURE", "DROP ROUTINE"])
        }
        S::CreateStatistics { .. } => "CREATE STATISTICS",
        S::DropStatistics { .. } => "DROP STATISTICS",
        S::CreatePropertyGraph(_) => "CREATE PROPERTY GRAPH",
        S::DropPropertyGraph { .. } => "DROP PROPERTY GRAPH",
        S::Trigger(t) => return t.tag().1,
        S::Schedule(c) if matches!(**c, crate::schedules::Change::Run(_)) => return None,
        S::Schedule(c) => c.tag(),
        _ => return None,
    })
}

/// An object of the database.
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    /// What it is, as PostgreSQL calls it (`table`, `table column`, …).
    pub kind: &'static str,
    /// The schema it is in, if it is in one.
    pub schema: Option<String>,
    /// Its name.
    pub name: Option<String>,
    /// The whole of it: `s.t`, `f(integer)`, `p on s.t`.
    pub identity: String,
    /// The statement named it, rather than something it hangs on.
    pub original: bool,
}

/// What the statement an event trigger runs after did.
#[derive(Clone, Debug, Default)]
pub struct Did {
    /// The tag.
    pub tag: &'static str,
    /// What it made or changed.
    pub commands: Vec<Object>,
    /// What it dropped.
    pub dropped: Vec<Object>,
}

thread_local! {
    /// A statement of definitions runs: those it runs itself are its own.
    static WITHIN: Cell<bool> = const { Cell::new(false) };
    /// What the running function may ask.
    static DID: RefCell<Option<(On, Rc<Did>)>> = const { RefCell::new(None) };
}

struct Within(bool);

impl Within {
    fn set(on: bool) -> Within {
        Within(WITHIN.with(|w| w.replace(on)))
    }
}

impl Drop for Within {
    fn drop(&mut self) {
        WITHIN.with(|w| w.set(self.0));
    }
}

/// What an event trigger's function asks: `function` is how it was asked,
/// which runs `on` alone.
pub fn did(on: On, function: &str) -> Result<Rc<Did>> {
    DID.with(|d| match &*d.borrow() {
        Some((now, d)) if *now == on => Ok(d.clone()),
        _ => Err(Error::with_state(
            "39P03",
            format!(
                "{function}() can only be called in {} {} event trigger function",
                if on == On::Drop { "a" } else { "an" },
                match on {
                    On::Drop => "sql_drop",
                    _ => "event trigger ddl_command_end",
                }
            ),
        )),
    })
}

type Objects = BTreeMap<(usize, String), (Object, String)>;

/// What the database has: each object with all its definition says.
fn objects(txn: &dyn KvTxn) -> Result<Objects> {
    use crate::definitions::ident;
    // (In the order they are told.)
    const KINDS: [(&str, &str); 24] = [
        ("schema", "schema"),
        ("type", "type"),
        ("domain", "type"),
        ("model", "model"),
        ("sequence", "sequence"),
        ("table", "table"),
        ("partition", "table"),
        ("memory store", "memory store"),
        ("chunk table", "table"),
        ("collection", "collection"),
        ("stream", "stream"),
        ("queue", "queue"),
        ("changefeed", "changefeed"),
        ("view", "view"),
        ("materialized view", "materialized view"),
        ("property graph", "property graph"),
        ("constraint", "table constraint"),
        ("foreign key", "table constraint"),
        ("index", "index"),
        ("function", "function"),
        ("procedure", "procedure"),
        ("policy", "policy"),
        ("trigger", "trigger"),
        ("schedule", "schedule"),
    ];
    let mut out = Objects::new();
    let mut rest = Vec::new();
    for d in crate::definitions::all(txn)? {
        let Some(at) = KINDS.iter().position(|(k, _)| *k == d.kind) else {
            rest.push(d);
            continue;
        };
        let kind = KINDS[at].1;
        let plain = crate::schemas::plain(&d.name).to_string();
        let whole = |n: &str| crate::definitions::full_ident(n);
        let of = d
            .table
            .as_deref()
            .filter(|_| ["table constraint", "policy", "trigger", "changefeed"].contains(&kind));
        let (schema, name, identity) = match (kind, of) {
            ("schema" | "model" | "schedule", _) => (None, Some(plain), ident(&d.name)),
            (_, Some(t)) => (
                Some(crate::schemas::schema_of(t).to_string()),
                None,
                format!("{} on {}", ident(&d.name), whole(t)),
            ),
            // (By its arguments: `s.f(integer)`.)
            ("function" | "procedure", _) => (None, None, d.name.clone()),
            _ => (
                Some(crate::schemas::schema_of(&d.name).to_string()),
                Some(plain),
                whole(&d.name),
            ),
        };
        let o = Object {
            kind,
            schema,
            name,
            identity: identity.clone(),
            original: false,
        };
        out.insert((at, identity), (o, d.sql));
    }
    for r in crate::routines::all(txn)? {
        let identity = r.identity();
        for at in [19, 20] {
            if let Some((o, _)) = out.get_mut(&(at, identity.clone())) {
                let schema = crate::schemas::schema_of(&r.name);
                if schema == crate::schemas::PUBLIC {
                    o.identity = format!("{schema}.{identity}");
                }
                o.schema = Some(schema.to_string());
            }
        }
    }
    let tables = crate::catalog::tables(txn)?;
    for t in &tables {
        let identity = crate::definitions::full_ident(&t.name);
        for c in &t.columns {
            let o = Object {
                kind: "table column",
                schema: Some(crate::schemas::schema_of(&t.name).to_string()),
                name: None,
                identity: format!("{identity}.{}", ident(&c.name)),
                original: false,
            };
            out.insert((KINDS.len(), o.identity.clone()), (o, String::new()));
        }
    }
    // What is said of a table apart from it is its own.
    for d in rest {
        let of = d.table.as_deref().unwrap_or(&d.name);
        let of = crate::definitions::full_ident(of);
        let there = out
            .iter_mut()
            .find(|((at, identity), _)| *at < 16 && *identity == of);
        if let Some((_, (_, sql))) = there {
            sql.push(';');
            sql.push_str(&d.sql);
        }
    }
    Ok(out)
}

/// What came of `before`.
fn compare(tag: &'static str, before: &Objects, after: &Objects) -> Did {
    const PARTS: [&str; 2] = ["table constraint", "table column"];
    let mut did = Did {
        tag,
        ..Did::default()
    };
    let mut gone: Vec<Object> = (before.iter())
        .filter(|(k, _)| !after.contains_key(*k))
        .map(|(_, (o, _))| o.clone())
        .collect();
    for (k, (o, sql)) in after {
        let new = match before.get(k) {
            Some((_, was)) if was == sql => continue,
            Some(_) => false,
            None => true,
        };
        // (Renamed: neither is new.)
        if new
            && !tag.starts_with("CREATE")
            && !tag.starts_with("DROP")
            && let Some(i) = gone.iter().position(|g| g.kind == o.kind)
        {
            gone.remove(i);
        }
        if !PARTS.contains(&o.kind) {
            did.commands.push(o.clone());
        }
    }
    // A table's parts are told of only where the table stays.
    let of = |o: &Object| match o.kind {
        "table column" => o.identity.rsplit_once('.').map(|x| x.0.to_string()),
        "table constraint" => o.identity.split_once(" on ").map(|x| x.1.to_string()),
        _ => None,
    };
    let tables: Vec<String> = (gone.iter())
        .filter(|o| !PARTS.contains(&o.kind))
        .map(|o| o.identity.clone())
        .collect();
    gone.retain(|o| of(o).is_none_or(|t| !tables.contains(&t)));
    for o in &mut gone {
        let word = tag.strip_prefix("DROP ").map(str::to_lowercase);
        o.original = match word.as_deref() {
            Some("domain") => o.kind == "type",
            Some("routine") => ["function", "procedure"].contains(&o.kind),
            Some(w) => o.kind == w,
            None => PARTS.contains(&o.kind),
        };
    }
    gone.sort_by_key(|o| !o.original);
    did.dropped = gone;
    did
}

/// One side of a statement that runs in transactions of its own, whose
/// event triggers run in others.
#[derive(Clone)]
pub(crate) enum Part {
    /// Before it.
    Before,
    /// After it: the database's objects as they were.
    After(Rc<Objects>),
    /// Nothing runs after it.
    Done,
}

thread_local! {
    /// What [`around`] is to run alone, without its statement.
    static PART: RefCell<Option<Part>> = const { RefCell::new(None) };
}

/// Whether an event trigger runs for `stmt`.
pub(crate) fn watched(txn: &dyn KvTxn, stmt: &Statement) -> Result<bool> {
    let Some(tag) = tag(stmt) else {
        return Ok(false);
    };
    let runs = |t: &EventTrigger| {
        [On::Start, On::End, On::Drop]
            .iter()
            .any(|o| t.runs(*o, tag))
    };
    Ok(all(txn)?.iter().any(runs))
}

/// Runs `f`, which runs a statement: of that, its event triggers of `part`
/// alone.  The part that is left.
pub(crate) fn alone<T>(part: Part, f: impl FnOnce() -> T) -> (T, Part) {
    PART.with(|p| *p.borrow_mut() = Some(part));
    let out = f();
    let left = PART.with(|p| p.borrow_mut().take());
    (out, left.unwrap_or(Part::Done))
}

/// Runs `f`, which does `stmt`, the event triggers around it.
pub(crate) fn around(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    f: impl FnOnce(&mut dyn KvTxn) -> Result<Output>,
) -> Result<Output> {
    let part = PART.with(|p| p.borrow_mut().take());
    let none = || Ok(Output::Command(String::new()));
    let Some(tag) = tag(stmt).filter(|_| !WITHIN.with(Cell::get)) else {
        return if part.is_some() { none() } else { f(txn) };
    };
    let all = all(&*txn)?;
    let told = |on: On| all.iter().filter(move |t| t.runs(on, tag));
    if ![On::Start, On::End, On::Drop]
        .map(|o| told(o).next().is_some())
        .contains(&true)
    {
        if part.is_some() {
            return none();
        }
        let _within = Within::set(true);
        return f(txn);
    }
    let run = |txn: &mut dyn KvTxn, on: On, did: Rc<Did>| -> Result<()> {
        for t in told(on) {
            // (As it is by now: the statement may have dropped it.)
            let now = get(&*txn, &t.name)?;
            let Some(t) = now.filter(|t| t.runs(on, tag)) else {
                continue;
            };
            let r: Arc<Routine> = crate::routines::by_object(&*txn, &t.function)?
                .ok_or_else(|| Error::internal("an event trigger's function is gone"))?;
            let given = [on.word(), tag].map(|s| Value::Text(s.into())).to_vec();
            struct Back(Option<(On, Rc<Did>)>);
            impl Drop for Back {
                fn drop(&mut self) {
                    DID.with(|d| *d.borrow_mut() = self.0.take());
                }
            }
            let _back = Back(DID.with(|d| d.replace(Some((on, did.clone())))));
            let _within = Within::set(false);
            let r = crate::routines::told(&r);
            crate::routines::fired(txn, reg, &r, "", Vec::new(), given)?;
        }
        Ok(())
    };
    let after = |txn: &mut dyn KvTxn, before: &Objects| -> Result<()> {
        crate::routines::settle(txn)?;
        crate::catalog_cache::changed();
        let did = Rc::new(compare(tag, before, &objects(&*txn)?));
        if !did.dropped.is_empty() {
            run(txn, On::Drop, did.clone())?;
        }
        run(txn, On::End, did)
    };
    if let Some(Part::After(before)) = &part {
        after(txn, before)?;
        return none();
    }
    run(txn, On::Start, Rc::default())?;
    let asks = [On::End, On::Drop]
        .iter()
        .any(|o| told(*o).next().is_some());
    let before = match asks {
        true => objects(&*txn)?,
        false => Objects::new(),
    };
    if part.is_some() {
        if asks {
            PART.with(|p| *p.borrow_mut() = Some(Part::After(Rc::new(before))));
        }
        return none();
    }
    let out = {
        let _within = Within::set(true);
        f(txn)?
    };
    if asks {
        after(txn, &before)?;
    }
    Ok(out)
}

// --------------------------------------------------------------- asked of

fn text(s: Option<&String>) -> Value {
    s.map_or(Value::Null, |s| Value::Text(s.clone()))
}

/// `nc_ddl_commands()`, `nc_dropped_objects()`.
pub(crate) struct Asked(pub(crate) On);

impl crate::ext::TableFunction for Asked {
    fn name(&self) -> &str {
        match self.0 {
            On::Drop => "nc_dropped_objects",
            _ => "nc_ddl_commands",
        }
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        0..=0
    }

    fn resolve(&self, _: &[crate::ext::ArgInfo]) -> Result<crate::ext::TableSignature> {
        let t = |n: &str| (n.to_string(), Some(DataType::Text));
        let columns = match self.0 {
            On::Drop => vec![
                t("object_type"),
                t("schema_name"),
                t("object_name"),
                t("object_identity"),
                ("original".into(), Some(DataType::Bool)),
            ],
            _ => vec![
                t("command_tag"),
                t("object_type"),
                t("schema_name"),
                t("object_name"),
                t("object_identity"),
            ],
        };
        Ok(crate::ext::TableSignature {
            args: Vec::new(),
            columns,
        })
    }

    fn rows(&self, _: &crate::ext::CallContext<'_>, _: &[Value]) -> Result<Vec<Row>> {
        let d = did(self.0, self.name())?;
        let of = |o: &Object| {
            [
                Value::Text(o.kind.into()),
                text(o.schema.as_ref()),
                text(o.name.as_ref()),
                Value::Text(o.identity.clone()),
            ]
        };
        Ok(match self.0 {
            On::Drop => (d.dropped.iter())
                .map(|o| of(o).into_iter().chain([Value::Bool(o.original)]).collect())
                .collect(),
            _ => (d.commands.iter())
                .map(|o| {
                    let tag = Value::Text(d.tag.into());
                    [tag].into_iter().chain(of(o)).collect()
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_read_back() {
        let t = EventTrigger {
            name: "e".into(),
            on: On::Drop,
            tags: vec!["DROP TABLE".into()],
            function: "f\u{2}0".into(),
            owner: "o".into(),
            enabled: false,
            comment: None,
        };
        assert_eq!(EventTrigger::decode(&t.encode()).unwrap(), t);
    }
}
