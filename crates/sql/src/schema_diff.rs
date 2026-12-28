// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The change from one schema to another (PLAN.md §M14.16 M4): the
//! statements that make database `from`'s schema `to`'s — what `nucleus
//! migrate diff` writes as a migration's `up` (and, the other way, its
//! `down`).
//!
//! Both schemas are compared as [`definitions`](crate::definitions) —
//! each object's creating statement, keyed by its kind, name and table —
//! and, for a table both have, as the catalog's structure: an object only
//! `from` has is dropped, one only `to` has is created, one that changed
//! is dropped and created again, except what can change in place — a
//! table's columns (`ADD`, `DROP`, `ALTER COLUMN … TYPE`, defaults,
//! `NOT NULL`) and constraints, an enum's new labels (`ADD VALUE`), an
//! ordering's mapping, a table's settings (storage, expiry, subject, row
//! security).  Drops come first (in the reverse of the definitions'
//! order, so what depends on something goes before it), then the tables'
//! changes, then what is created (in the definitions' order).
//!
//! What a diff cannot see or must not do is a note beside the
//! statements, not a statement: a column or table that may have been
//! renamed (a diff sees a drop and an add — Alembic's autogenerate says
//! the same), a primary key or partitioning changed, a partition, memory
//! store or chunk table whose statement changed (dropping it would lose
//! its rows), a column order that `ADD COLUMN` cannot give.
//!
//! **The order statements run in**, so each finds what it needs and
//! nothing still needs what it drops: what depends on tables is dropped
//! (foreign keys too, even of a table dropped after, so tables that
//! reference each other drop in any order), then the tables' columns and
//! constraints that go, then the types and models nothing uses any more;
//! then schemas, models, types and sequences are made (a sequence changed is
//! altered in place, its value kept), tables, the tables' new columns and
//! changes (an identity column's by `ADD GENERATED`, `SET GENERATED`,
//! `SET` options, `DROP IDENTITY`), the sequences no default calls any
//! more dropped, and last what depends on them (indexes, foreign keys,
//! sequences' owners, comments, settings, policies), and the schemas that
//! go, empty by then.

use std::collections::{HashMap, HashSet};

use nucleus_kv::KvTxn;

use crate::catalog::{self, ConstraintKind, Table};
use crate::definitions::{self, Definition, column_sql, ident, literal};
use crate::error::Result;
use crate::ncatalog::type_text;
use crate::sequences::Sequence;

/// The statements from one schema to another, and what they leave to a
/// person.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// The statements, in the order they run.
    pub statements: Vec<String>,
    /// What the statements do not do, or may do wrongly: each a sentence.
    pub notes: Vec<String>,
}

impl Diff {
    /// No statement and no note: the schemas are the same.
    pub fn is_empty(&self) -> bool {
        self.statements.is_empty() && self.notes.is_empty()
    }

    /// As a script: the notes as `--` comments, then each statement and
    /// its `;`.
    pub fn script(&self) -> String {
        let mut s = String::new();
        for n in &self.notes {
            s.push_str(&format!("-- {n}\n"));
        }
        for st in &self.statements {
            s.push_str(st);
            s.push_str(";\n");
        }
        s
    }
}

/// The kinds columns and tables are made of.
const BASE: [&str; 10] = [
    "schema",
    "model",
    "type",
    "domain",
    "type comment",
    "domain comment",
    "ordering",
    "operator",
    "cast",
    "sequence",
];
/// The kinds that are tables.
const TABLES: [&str; 8] = [
    "table",
    "partition",
    "memory store",
    "chunk table",
    "collection",
    "stream",
    "changefeed",
    "queue",
];
/// The kinds that are routines.
const ROUTINES: [&str; 2] = ["function", "procedure"];
/// The kinds that say something of a routine.
const OF_ROUTINES: [&str; 2] = ["routine comment", "routine state"];
/// The kinds that set something on a table: changed, the new statement
/// is enough; gone, the setting goes back to its default.
const SETTINGS: [&str; 5] = ["storage", "expiry", "subject", "row security", "sync"];

type Key = (&'static str, String, Option<String>, String);

/// A definition's identity: kind, name, table — and, where a table has
/// several of a kind (its storage and storage policy, row security
/// enabled and forced), the statement's verb.
fn key(d: &Definition) -> Key {
    let which = match d.kind {
        "storage" if d.sql.contains("STORAGE POLICY") => "policy",
        "row security" if d.sql.ends_with("FORCE ROW LEVEL SECURITY") => "force",
        _ => "",
    };
    (d.kind, d.name.clone(), d.table.clone(), which.to_string())
}

/// The statements that make `from`'s schema `to`'s.
pub fn diff(from: &dyn KvTxn, to: &dyn KvTxn) -> Result<Diff> {
    changes(from, to, definitions::all(from)?, definitions::all(to)?)
}

/// The statements that make the schema of definitions `a` that of `b`.
fn changes(
    from: &dyn KvTxn,
    to: &dyn KvTxn,
    a: Vec<Definition>,
    b: Vec<Definition>,
) -> Result<Diff> {
    let in_a: HashMap<Key, &Definition> = a.iter().map(|d| (key(d), d)).collect();
    let in_b: HashMap<Key, &Definition> = b.iter().map(|d| (key(d), d)).collect();
    let ta: HashMap<String, Table> = catalog::tables(from)?
        .into_iter()
        .map(|t| (t.name.clone(), t))
        .collect();
    let tb: HashMap<String, Table> = catalog::tables(to)?
        .into_iter()
        .map(|t| (t.name.clone(), t))
        .collect();
    let seqs = |txn: &dyn KvTxn| -> Result<HashMap<String, Sequence>> {
        Ok(crate::sequences::all(txn)?
            .into_iter()
            .map(|s| (s.name.clone(), s))
            .collect())
    };
    let (sa, sb) = (seqs(from)?, seqs(to)?);
    let mut out = Diff::default();
    let (mut drops, mut base_drops, mut seq_drops) = (Vec::new(), Vec::new(), Vec::new());
    let mut schema_drops = Vec::new();
    let mut makes_routines = false;
    let (mut removals, mut additions) = (Vec::new(), Vec::new());
    let (mut base, mut tables, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    // Views over what changes: dropped first and made again.
    let remade = remade_views(from, &a, &in_b)?;
    // Triggers made again: their state and comment too.
    let made_again: HashSet<(Option<&String>, &str)> = a
        .iter()
        .filter(|d| matches!(d.kind, "trigger" | "event trigger" | "schedule"))
        .filter(|d| in_b.get(&key(d)).is_some_and(|e| e.sql != d.sql))
        .map(|d| (d.table.as_ref(), d.name.as_str()))
        .collect();
    let again = |d: &Definition| {
        let of_trigger = ["trigger ", "event trigger ", "schedule "]
            .iter()
            .any(|k| d.kind.starts_with(k));
        d.table.as_ref().is_some_and(|t| remade.contains(t))
            || of_trigger && made_again.contains(&(d.table.as_ref(), d.name.as_str()))
    };
    // Definitions that changed and were dealt with in place.
    let mut in_place: HashSet<Key> = HashSet::new();

    let gone: HashSet<&str> = a
        .iter()
        .filter(|d| TABLES.contains(&d.kind) && !in_b.contains_key(&key(d)))
        .map(|d| d.name.as_str())
        .collect();
    // What goes with a table dropped: its own definitions but foreign
    // keys, its partitions.
    let goes_with_table = |d: &Definition| {
        let table = d.table.as_deref().unwrap_or("");
        if TABLES.contains(&d.kind) {
            ta.get(&d.name)
                .and_then(|t| t.partition_of.as_ref())
                .is_some_and(|(p, _)| gone.contains(p.as_str()))
        } else {
            d.kind != "foreign key" && gone.contains(table)
        }
    };

    for d in a.iter().rev() {
        if d.kind == "setting" {
            continue;
        }
        let k = key(d);
        let again = again(d);
        match in_b.get(&k) {
            Some(_) if again => {}
            Some(e) if e.sql == d.sql => continue,
            Some(e) => {
                let done = match d.kind {
                    "table" => {
                        table_changes(
                            &ta[&d.name],
                            &tb[&d.name],
                            (&sa, &sb),
                            (&mut removals, &mut additions),
                            &mut out.notes,
                        );
                        true
                    }
                    // Its options as they are to be (its value kept).
                    "sequence" => {
                        let s = &sb[&d.name];
                        base.push(format!(
                            "ALTER SEQUENCE {} AS {} {}",
                            ident(&d.name),
                            crate::sequences::type_word(s.ty),
                            sequence_options(s)
                        ));
                        true
                    }
                    "ordering" => {
                        base.push(e.sql.replacen(" ADD ORDERING ", " ALTER ORDERING ", 1));
                        true
                    }
                    "type" => {
                        let of = |txn| crate::composites::get(txn, &d.name);
                        match (of(from)?, of(to)?) {
                            (Some(a), Some(b)) => match crate::composites::changes(&a, &b) {
                                Some(steps) => {
                                    base.extend(steps);
                                    true
                                }
                                None => false,
                            },
                            (None, None) => enum_additions(from, to, &d.name, &mut base)?,
                            _ => false,
                        }
                    }
                    "domain" => {
                        let of = |txn: &dyn KvTxn| {
                            Ok::<_, crate::error::Error>(
                                crate::usertypes::get(txn, &d.name)?.expect("it is defined"),
                            )
                        };
                        match crate::usertypes::changes(&of(from)?, &of(to)?) {
                            Some(steps) => {
                                base.extend(steps);
                                true
                            }
                            None => false,
                        }
                    }
                    "domain comment" | "type comment" => {
                        base.push(e.sql.clone());
                        true
                    }
                    // Only its schema changed: set or reset.
                    "collection"
                        if ta[&d.name].engine == tb[&d.name].engine
                            && ta[&d.name].storage == tb[&d.name].storage =>
                    {
                        let name = ident(&d.name);
                        additions.push(match crate::collection::schema(&tb[&d.name]) {
                            Some(schema) => format!(
                                "ALTER COLLECTION {name} SET (schema = {})",
                                literal(&schema)
                            ),
                            None => format!("ALTER COLLECTION {name} RESET (schema)"),
                        });
                        true
                    }
                    "partition" | "memory store" | "chunk table" | "collection" | "stream"
                    | "changefeed" | "queue" => {
                        out.notes.push(format!(
                            "{} {} changed (from: {}; to: {}): dropping it would lose its rows, so the diff leaves it",
                            d.kind, d.name, d.sql, e.sql
                        ));
                        true
                    }
                    // Only its rows are to be known to hold it.
                    "constraint" | "foreign key"
                        if d.sql.strip_suffix(catalog::NOT_VALID) == Some(&e.sql) =>
                    {
                        additions.push(validate_sql(d));
                        true
                    }
                    // One that may stand in its place does (below).
                    k if ROUTINES.contains(&k) && replaces(from, to, d)? => continue,
                    "routine comment" | "routine state" => continue,
                    // (The function it called may go: first it calls none.)
                    "sync" if d.sql.contains(crate::sync::MERGE) => false,
                    // Its new statement (below) is enough.
                    k if SETTINGS.contains(&k) => continue,
                    _ => false,
                };
                if done {
                    in_place.insert(k);
                    continue;
                }
            }
            // (In the table's own statement now.)
            None if d.kind == "constraint"
                && d.table.as_deref().is_some_and(|t| {
                    (ta.get(t).zip(tb.get(t)))
                        .is_some_and(|(a, b)| becomes_validated(a, b, &d.name))
                }) =>
            {
                additions.push(validate_sql(d));
                continue;
            }
            None => {}
        }
        // What is said of a routine goes with it.
        if OF_ROUTINES.contains(&d.kind) && !replaces(from, to, d)? {
            continue;
        }
        // (A `serial` column's sequence too: the table owns it.)
        let owned_by_gone = d.kind == "sequence"
            && sa
                .get(&d.name)
                .and_then(|s| s.owned_by.as_ref())
                .is_some_and(|(t, _)| gone.contains(t.as_str()));
        if goes_with_table(d) || owned_by_gone {
            continue;
        }
        if let Some(s) = drop_sql(d) {
            // A sequence once no default calls it: after the tables'
            // changes; a type once no column is of it.
            if d.kind == "sequence"
                || (matches!(d.kind, "type" | "domain") && !in_b.contains_key(&k))
                || (ROUTINES.contains(&d.kind) && caller(d, &a).is_some())
            {
                seq_drops.push(s);
            } else if d.kind == "schema" {
                // Once nothing is in it.
                schema_drops.push(s);
            } else if BASE.contains(&d.kind) {
                base_drops.push(s);
            } else {
                drops.push(s);
            }
        }
    }
    for d in &b {
        if d.kind == "setting" {
            continue;
        }
        let k = key(d);
        let again = again(d);
        match in_a.get(&k) {
            Some(e)
                if e.sql == d.sql
                    && !again
                    && (!OF_ROUTINES.contains(&d.kind) || replaces(from, to, d)?) => {}
            Some(_) if in_place.contains(&k) => {}
            // Before what calls it.
            old if ROUTINES.contains(&d.kind) => {
                let sql = match old {
                    Some(_) if replaces(from, to, d)? => {
                        d.sql.replacen("CREATE ", "CREATE OR REPLACE ", 1)
                    }
                    _ => d.sql.clone(),
                };
                makes_routines = true;
                match caller(d, &b) {
                    Some(k) if BASE.contains(&k) => base.push(sql),
                    Some(k) if TABLES.contains(&k) => tables.push(sql),
                    _ => rest.push(sql),
                }
            }
            _ if BASE.contains(&d.kind) => base.push(d.sql.clone()),
            _ if TABLES.contains(&d.kind) => tables.push(d.sql.clone()),
            _ => rest.push(d.sql.clone()),
        }
    }
    rename_hints(&a, &b, &in_a, &in_b, &mut out.notes);
    out.statements = [
        drops,
        removals,
        base_drops,
        base,
        tables,
        additions,
        seq_drops,
        rest,
        schema_drops,
    ]
    .concat();
    if makes_routines {
        // (As in the definitions; and as it was after.)
        out.statements.insert(0, definitions::BODIES_UNSEEN.into());
        out.statements.push("RESET check_function_bodies".into());
    }
    // (A name in a note is one to read.)
    for n in &mut out.notes {
        *n = crate::schemas::for_people(std::mem::take(n));
    }
    Ok(out)
}

/// The routine `d` defines in `txn`.
fn routine(txn: &dyn KvTxn, d: &Definition) -> Result<Option<crate::routines::Routine>> {
    let mut all = crate::routines::all(txn)?.into_iter();
    Ok(all.find(|r| r.identity() == d.name))
}

/// Whether the routine `d` names, or says something of, is in `to` one that may stand in place of
/// that in `from`.
fn replaces(from: &dyn KvTxn, to: &dyn KvTxn, d: &Definition) -> Result<bool> {
    Ok(match (routine(from, d)?, routine(to, d)?) {
        (Some(a), Some(b)) => crate::routines::replaceable(&a, &b).is_ok(),
        _ => false,
    })
}

/// The kind of the first of `defs` but routines that calls routine `d`.
fn caller(d: &Definition, defs: &[Definition]) -> Option<&'static str> {
    let name = d.name.split('(').next().unwrap_or(&d.name);
    let name = crate::schemas::of_text(name).unwrap_or_else(|_| name.to_string());
    defs.iter()
        .filter(|o| !ROUTINES.contains(&o.kind))
        .find(|o| crate::routine_uses::calls(&o.sql, &name))
        .map(|o| o.kind)
}

/// The views (materialized ones too) of `from` that read, through one
/// another, a relation whose definition is another in the new schema, or
/// are other ones there themselves.
fn remade_views(
    from: &dyn KvTxn,
    a: &[Definition],
    in_b: &HashMap<Key, &Definition>,
) -> Result<HashSet<String>> {
    let changed = |d: &Definition| in_b.get(&key(d)).is_none_or(|e| e.sql != d.sql);
    let is_view = |d: &Definition| matches!(d.kind, "view" | "materialized view");
    let mut moved: HashSet<String> = a
        .iter()
        .filter(|d| (TABLES.contains(&d.kind) || is_view(d)) && changed(d))
        .map(|d| d.name.clone())
        .collect();
    let views = crate::views::all(from)?;
    let mut out: HashSet<String> = HashSet::new();
    // (The definitions come each after what it reads.)
    for d in a.iter().filter(|d| is_view(d)) {
        let reads = match views.iter().find(|v| v.name == d.name) {
            Some(v) => v.bases.iter().any(|b| moved.contains(&b.now)),
            // A materialized one keeps its rows while tables change: it
            // is a query of its own.
            None => out.iter().any(|v| crate::alter::names_table(&d.sql, v)),
        };
        if reads || moved.contains(&d.name) {
            moved.insert(d.name.clone());
            out.insert(d.name.clone());
        }
    }
    Ok(out)
}

/// [`diff`] of two databases' current schemas.
pub fn between(from: &dyn nucleus_kv::Kv, to: &dyn nucleus_kv::Kv) -> Result<Diff> {
    let a = from.begin(nucleus_kv::TxnOptions::read_only())?;
    let b = to.begin(nucleus_kv::TxnOptions::read_only())?;
    let (mut x, mut y) = (definitions::all(&*a)?, definitions::all(&*b)?);
    // Schedules are the main branch's: those a branch began with are no
    // difference of it.
    if [from, to]
        .iter()
        .any(|kv| kv.branch_name() != nucleus_kv::MAIN_BRANCH)
    {
        for d in [&mut x, &mut y] {
            d.retain(|d| !d.kind.starts_with("schedule"));
        }
    }
    changes(&*a, &*b, x, y)
}

/// The statement that validates constraint `d`.
fn validate_sql(d: &Definition) -> String {
    format!(
        "ALTER TABLE {} VALIDATE CONSTRAINT {}",
        ident(d.table.as_deref().unwrap_or_default()),
        ident(&d.name)
    )
}

/// The statement that undoes definition `d`.
fn drop_sql(d: &Definition) -> Option<String> {
    let table = d.table.as_deref().map(ident).unwrap_or_default();
    let alter = |what: &str| Some(format!("ALTER TABLE {table} {what}"));
    let name = ident(&d.name);
    match d.kind {
        "schema" => Some(format!("DROP SCHEMA {name}")),
        "model" => Some(format!("DROP MODEL {name}")),
        "type" => Some(format!("DROP TYPE {name}")),
        "domain" => Some(format!("DROP DOMAIN {name}")),
        "domain comment" => Some(format!("COMMENT ON DOMAIN {name} IS NULL")),
        "type comment" => Some(format!("COMMENT ON TYPE {name} IS NULL")),
        "ordering" => d
            .sql
            .split_once(" ADD ORDERING ")
            .map(|(head, _)| format!("{head} DROP ORDERING {name}")),
        "operator" | "cast" => d
            .sql
            .rsplit_once(" AS ")
            .map(|(head, _)| head.replacen(" ADD ", " DROP ", 1)),
        "table" | "partition" | "memory store" | "chunk table" => {
            Some(format!("DROP TABLE {name}"))
        }
        "collection" => Some(format!("DROP COLLECTION {name}")),
        "stream" => Some(format!("DROP STREAM {name}")),
        "changefeed" => Some(format!("DROP CHANGEFEED {name}")),
        "queue" => Some(format!("DROP QUEUE {name}")),
        "view" => Some(format!("DROP VIEW {name}")),
        "materialized view" => Some(format!("DROP MATERIALIZED VIEW {name}")),
        "column" => alter(&format!("DROP COLUMN {name}")),
        "constraint" | "foreign key" => alter(&format!("DROP CONSTRAINT {name}")),
        "index" => Some(format!("DROP INDEX {name}")),
        "statistics" => Some(format!("DROP STATISTICS {name}")),
        "comment" => d
            .sql
            .find(" IS ")
            .map(|i| format!("{} IS NULL", &d.sql[..i])),
        "storage" if d.sql.contains("STORAGE POLICY") => alter("SET STORAGE POLICY NONE"),
        "storage" => alter("SET STORAGE row"),
        "expiry" if d.sql.ends_with("DROP EXPIRY") => alter("SET EXPIRY (expires_at)"),
        "expiry" => alter("DROP EXPIRY"),
        "subject" if d.sql.ends_with("DROP SUBJECT") => alter("SET SUBJECT (subject)"),
        "subject" => alter("DROP SUBJECT"),
        "row security" if d.sql.ends_with("FORCE ROW LEVEL SECURITY") => {
            alter("NO FORCE ROW LEVEL SECURITY")
        }
        "row security" => alter("DISABLE ROW LEVEL SECURITY"),
        "sync" => alter("SET (sync_conflict = 'server_wins')"),
        "policy" => Some(format!("DROP POLICY {name} ON {table}")),
        "trigger" => Some(format!("DROP TRIGGER {name} ON {table}")),
        "event trigger" => Some(format!("DROP EVENT TRIGGER {name}")),
        "trigger state" => alter(&format!("ENABLE TRIGGER {name}")),
        "schedule" => Some(format!("DROP SCHEDULE {name}")),
        "schedule owner" => Some(format!("ALTER SCHEDULE {name} OWNER TO current_user")),
        "schedule state" => Some(format!("ALTER SCHEDULE {name} ENABLE")),
        "schedule comment" => Some(format!("COMMENT ON SCHEDULE {name} IS NULL")),
        "event trigger state" => Some(format!("ALTER EVENT TRIGGER {name} ENABLE")),
        "trigger comment" => Some(format!("COMMENT ON TRIGGER {name} ON {table} IS NULL")),
        "event trigger comment" => Some(format!("COMMENT ON EVENT TRIGGER {name} IS NULL")),
        "property graph" => Some(format!("DROP PROPERTY GRAPH {name}")),
        "sequence" => Some(format!("DROP SEQUENCE {name}")),
        // (Named as a statement names it, with its arguments' types.)
        "function" | "procedure" => Some(format!("DROP {} {}", d.kind.to_uppercase(), d.name)),
        "routine comment" => (d.sql.find(" IS ")).map(|i| format!("{} IS NULL", &d.sql[..i])),
        "routine state" => Some(d.sql.replace(" DISABLE", " ENABLE")),
        "owned by" => Some(format!("ALTER SEQUENCE {name} OWNED BY NONE")),
        _ => None,
    }
}

/// Whether check `name`, not validated in `a`, is the same validated in
/// `b`.
fn becomes_validated(a: &Table, b: &Table, name: &str) -> bool {
    let check = |t: &Table| t.checks.iter().find(|c| c.0 == name).cloned();
    a.unchecked.iter().any(|n| n == name)
        && !b.unchecked.iter().any(|n| n == name)
        && check(a) == check(b)
}

/// The changes to a table both schemas have: its constraints and
/// columns — what goes (`removals`), what comes and changes.
fn table_changes(
    a: &Table,
    b: &Table,
    (sa, sb): (&HashMap<String, Sequence>, &HashMap<String, Sequence>),
    (removals, out): (&mut Vec<String>, &mut Vec<String>),
    notes: &mut Vec<String>,
) {
    let t = ident(&b.name);
    let names = |t: &Table, cols: &[usize]| -> Vec<String> {
        cols.iter().map(|&c| t.columns[c].name.clone()).collect()
    };
    if names(a, &a.primary_key) != names(b, &b.primary_key) {
        notes.push(format!(
            "the primary key of {} changes ({:?} to {:?}): make a new table and copy the rows",
            b.name,
            names(a, &a.primary_key),
            names(b, &b.primary_key)
        ));
    } else if a.key_constraint() != b.key_constraint() && !a.primary_key.is_empty() {
        out.push(format!(
            "ALTER TABLE {t} RENAME CONSTRAINT {} TO {}",
            ident(&a.key_constraint()),
            ident(&b.key_constraint())
        ));
    }
    let partitioning = |t: &Table| {
        t.partition_by
            .as_ref()
            .map(|s| (format!("{:?}", s.kind), names(t, &s.columns)))
    };
    if partitioning(a) != partitioning(b) {
        notes.push(format!(
            "the partitioning of {} changes: make a new table and copy the rows",
            b.name
        ));
    }
    let plain = |s: &str| s != crate::column_store::ROW_COLUMN;
    if a.storage != b.storage && plain(&b.storage) {
        out.push(format!("ALTER TABLE {t} SET STORAGE {}", ident(&b.storage)));
    }
    // Constraints but the primary key and foreign keys, and the checks not
    // validated (their own kinds) — but for one `b` has validated.
    let constraints = |t: &Table| -> Vec<(String, String)> {
        let mut t = t.clone();
        t.unchecked.retain(|n| !becomes_validated(a, b, n));
        catalog::constraints(std::slice::from_ref(&t))
            .into_iter()
            .filter(|c| matches!(c.kind, ConstraintKind::Unique(_) | ConstraintKind::Check(_)))
            .filter(|c| c.validated)
            .map(|c| (c.name, c.definition))
            .collect()
    };
    let (ca, cb) = (constraints(a), constraints(b));
    for c in ca.iter().filter(|c| !cb.contains(c)) {
        removals.push(format!("ALTER TABLE {t} DROP CONSTRAINT {}", ident(&c.0)));
    }
    let added: Vec<_> = b
        .columns
        .iter()
        .filter(|c| a.column(&c.name).is_none())
        .collect();
    let dropped: Vec<_> = a
        .columns
        .iter()
        .filter(|c| b.column(&c.name).is_none())
        .collect();
    for c in &dropped {
        removals.push(format!("ALTER TABLE {t} DROP COLUMN {}", ident(&c.name)));
    }
    for c in &added {
        out.push(format!("ALTER TABLE {t} ADD COLUMN {}", column_sql(c)));
    }
    for cb in &b.columns {
        let Some(ca) = a.column(&cb.name).map(|i| &a.columns[i]) else {
            continue;
        };
        let col = ident(&cb.name);
        let alter = |what: String| format!("ALTER TABLE {t} ALTER COLUMN {col} {what}");
        if ca.generated != cb.generated {
            out.push(format!("ALTER TABLE {t} DROP COLUMN {col}"));
            out.push(format!("ALTER TABLE {t} ADD COLUMN {}", column_sql(cb)));
            continue;
        }
        if type_text(ca) != type_text(cb) {
            out.push(alter(format!("TYPE {}", type_text(cb))));
        }
        // An identity column: its default its sequence's.
        let mut ca_default = &ca.default;
        match (&ca.identity, &cb.identity) {
            (None, None) => {}
            (Some(_), None) => {
                out.push(alter("DROP IDENTITY".into()));
                ca_default = &None;
            }
            (None, Some(i)) => {
                if ca.default.is_some() {
                    out.push(alter("DROP DEFAULT".into()));
                }
                if ca.nullable {
                    out.push(alter("SET NOT NULL".into()));
                }
                out.push(alter(format!(
                    "ADD GENERATED {} AS IDENTITY (SEQUENCE NAME {}{})",
                    if i.always { "ALWAYS" } else { "BY DEFAULT" },
                    ident(&i.sequence),
                    sb.get(&i.sequence)
                        .map(crate::sequences::options_sql)
                        .unwrap_or_default()
                )));
                continue;
            }
            (Some(x), Some(y)) => {
                if x.sequence != y.sequence {
                    out.push(format!(
                        "ALTER SEQUENCE {} RENAME TO {}",
                        ident(&x.sequence),
                        ident(&y.sequence)
                    ));
                }
                if x.always != y.always {
                    out.push(alter(format!(
                        "SET GENERATED {}",
                        if y.always { "ALWAYS" } else { "BY DEFAULT" }
                    )));
                }
                if let (Some(p), Some(q)) = (sa.get(&x.sequence), sb.get(&y.sequence))
                    && sequence_options(p) != sequence_options(q)
                {
                    let set: Vec<String> = sequence_option_list(q)
                        .into_iter()
                        .map(|o| format!("SET {o}"))
                        .collect();
                    out.push(alter(set.join(" ")));
                }
                if ca.nullable != cb.nullable {
                    out.push(alter(
                        if cb.nullable {
                            "DROP NOT NULL"
                        } else {
                            "SET NOT NULL"
                        }
                        .into(),
                    ));
                }
                continue;
            }
        }
        if *ca_default != cb.default {
            out.push(alter(match &cb.default {
                Some(d) => format!("SET DEFAULT {d}"),
                None => "DROP DEFAULT".into(),
            }));
        }
        if ca.nullable != cb.nullable {
            out.push(alter(
                if cb.nullable {
                    "DROP NOT NULL"
                } else {
                    "SET NOT NULL"
                }
                .into(),
            ));
        }
    }
    // The order the columns end in: those both have in `a`'s order, the
    // added ones after.
    let kept: Vec<&str> = a
        .columns
        .iter()
        .filter(|c| b.column(&c.name).is_some())
        .map(|c| c.name.as_str())
        .chain(added.iter().map(|c| c.name.as_str()))
        .collect();
    let wanted: Vec<&str> = b.columns.iter().map(|c| c.name.as_str()).collect();
    if kept != wanted {
        notes.push(format!(
            "the columns of {} end in the order {}, not {}: ADD COLUMN adds at the end",
            b.name,
            kept.join(", "),
            wanted.join(", ")
        ));
    }
    for (da, db) in dropped.iter().zip(&added) {
        if dropped.len() == 1 && added.len() == 1 && type_text(da) == type_text(db) {
            notes.push(format!(
                "{}.{} dropped and {}.{} added: if it is a rename, ALTER TABLE {t} RENAME COLUMN {} TO {} keeps its values",
                b.name,
                da.name,
                b.name,
                db.name,
                ident(&da.name),
                ident(&db.name)
            ));
        }
    }
    for c in cb.iter().filter(|c| !ca.contains(c)) {
        out.push(format!(
            "ALTER TABLE {t} ADD CONSTRAINT {} {}",
            ident(&c.0),
            c.1
        ));
    }
}

/// Every option of sequence `s` but its type, as `ALTER SEQUENCE` takes
/// them (so whatever they were, they are these after).
pub(crate) fn sequence_options(s: &Sequence) -> String {
    sequence_option_list(s).join(" ")
}

fn sequence_option_list(s: &Sequence) -> Vec<String> {
    vec![
        format!("INCREMENT BY {}", s.increment),
        format!("MINVALUE {}", s.min),
        format!("MAXVALUE {}", s.max),
        format!("START WITH {}", s.start),
        format!("CACHE {}", s.cache),
        if s.cycle { "CYCLE" } else { "NO CYCLE" }.to_string(),
    ]
}

/// An enum whose labels `to` extends in order: `ADD VALUE` for each new
/// one (from the last, so each has its place's neighbour).  `false`: not
/// so (a label gone or moved) — dropped and made again.
fn enum_additions(
    from: &dyn KvTxn,
    to: &dyn KvTxn,
    name: &str,
    out: &mut Vec<String>,
) -> Result<bool> {
    let labels = |txn: &dyn KvTxn| -> Result<Vec<String>> {
        Ok(crate::enums::get(txn, name)?
            .map(|e| e.labels.into_iter().map(|(_, l)| l).collect())
            .unwrap_or_default())
    };
    let (la, lb) = (labels(from)?, labels(to)?);
    let kept: Vec<&String> = lb.iter().filter(|l| la.contains(l)).collect();
    if kept.len() != la.len() || kept.iter().zip(&la).any(|(k, l)| *k != l) {
        return Ok(false);
    }
    for (i, l) in lb.iter().enumerate().rev() {
        if la.contains(l) {
            continue;
        }
        let place = match lb.get(i + 1) {
            Some(next) => format!(" BEFORE {}", literal(next)),
            None => String::new(),
        };
        out.push(format!(
            "ALTER TYPE {} ADD VALUE {}{place}",
            ident(name),
            literal(l)
        ));
    }
    Ok(true)
}

/// A table dropped and one created with the same columns: maybe a
/// rename.
fn rename_hints(
    a: &[Definition],
    b: &[Definition],
    in_a: &HashMap<Key, &Definition>,
    in_b: &HashMap<Key, &Definition>,
    notes: &mut Vec<String>,
) {
    // Its columns and constraints, the names it gives them (`t_pkey`)
    // without its own.
    let body = |d: &Definition| {
        d.sql
            .split_once(" (")
            .map(|(_, rest)| rest.replace(&format!("{}_", d.name), "_"))
            .unwrap_or_default()
    };
    let gone: Vec<_> = a
        .iter()
        .filter(|d| d.kind == "table" && !in_b.contains_key(&key(d)))
        .collect();
    let new: Vec<_> = b
        .iter()
        .filter(|d| d.kind == "table" && !in_a.contains_key(&key(d)))
        .collect();
    for g in &gone {
        for n in new.iter().filter(|n| body(n) == body(g)) {
            notes.push(format!(
                "table {} dropped and {} created with its columns: if it is a rename, ALTER TABLE {} RENAME TO {} keeps its rows",
                g.name,
                n.name,
                ident(&g.name),
                ident(&n.name)
            ));
        }
    }
}
