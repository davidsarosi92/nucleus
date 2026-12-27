// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Schemas (PLAN.md §M30 A3): `CREATE SCHEMA`, qualified names and the
//! `search_path`, as PostgreSQL's.
//!
//! **A name inside the engine is one string.**  A relation (a type, an
//! index, statistics) of schema `public` is its bare name, as every
//! database before schemas has it stored; one of another schema is
//! `schema`, [`SEPARATOR`], name.  The separator is a control character no
//! identifier may contain (the lexer refuses it), so the string takes
//! apart one way only, and a catalog key, a foreign key, an ACL or a memo
//! keyed by a name needs to know nothing of schemas.  This module alone
//! makes ([`qualified`]), splits ([`split`]) and shows ([`shown`]) it; an
//! error's text is cleaned where errors are made ([`for_people`]).
//!
//! **An unqualified name is resolved once**, before anything is planned
//! or stored: [`resolve`] finds the names in the statement's text
//! ([`crate::parser::mentions`]), looks each up along the path, and
//! writes the schema before it; the statement parsed from *that* text is
//! what runs.  So a stored text (a materialized view's query, a policy, a
//! default) is a slice of one whose names are all qualified, and no later
//! `search_path` changes what it means.  A bare name in what runs is
//! `public`'s.  With the usual path, and no schema named after the user,
//! nothing is looked up: the statement is as it was.

use std::ops::RangeInclusive;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, CallContext, Registry, Returns, ScalarFunction, Signature, Volatility,
};
use crate::privileges::{CREATE, Checker, Kind, USAGE};
use crate::types::{DataType, Value};

/// Between a schema and a name (U+001F, the unit separator).
pub const SEPARATOR: char = '\u{1F}';

/// The schema every database has.
pub const PUBLIC: &str = "public";

/// The setting that names the path.
pub const SEARCH_PATH: &str = "search_path";

/// The path of a session that set none.
pub const DEFAULT_PATH: &str = "\"$user\", public";

/// Not `0` where `nc_catalog` names schemas; no error where it does not (a
/// server from before 0.5.0): `owner` is then the outer query's, `''`.
pub const PROBE: &str = "SELECT (SELECT count(*) FROM nc_catalog.schemas WHERE owner IS DISTINCT FROM '') \
     FROM (SELECT '' AS owner) AS none";

/// Schema definitions: `00 2B <name>`.
const PREFIX: &[u8] = &[0x00, 0x2B];

const VERSION: u8 = 1;

// ---------------------------------------------------------------- names

/// `name` of `schema`, as the engine names it.
pub fn qualified(schema: &str, name: &str) -> String {
    if schema == PUBLIC {
        name.to_string()
    } else {
        format!("{schema}{SEPARATOR}{name}")
    }
}

/// [`qualified`] by a schema that may not be written.
pub fn with_schema(schema: Option<&str>, name: &str) -> String {
    schema.map_or_else(|| name.to_string(), |s| qualified(s, name))
}

/// The schema and the name of an engine's name.
pub fn split(name: &str) -> (&str, &str) {
    name.split_once(SEPARATOR).unwrap_or((PUBLIC, name))
}

/// The name without its schema.
pub fn plain(name: &str) -> &str {
    split(name).1
}

/// Whether a column of the table or alias `table`, of the relation
/// `origin` if it is one's, is what `t.column` or `schema.t.column` names:
/// `t` as the parser gives it, with the schema written (`public` too).
pub fn column_of(t: &str, table: Option<&str>, origin: Option<&str>) -> bool {
    // Where the item keeps its name as written, `schema.t` (a view's), as
    // much of its end as says it.
    if let Some(full) = table.filter(|q| q.contains(SEPARATOR)) {
        return full
            .strip_suffix(t)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with(SEPARATOR))
            // (`database.schema.t`, this database's: `schema.t`.)
            || t.strip_suffix(full)
                .and_then(|db| db.strip_suffix(SEPARATOR))
                .is_some_and(|db| crate::databases::current_name().is_ok_and(|n| n == db));
    }
    match t.split_once(SEPARATOR) {
        None => table == Some(t),
        // (An alias hides its table's name; a subquery's or a `WITH`
        // query's is in no schema.)
        Some((schema, name)) => {
            table == Some(name) && origin.is_some_and(|o| split(o) == (schema, name))
        }
    }
}

/// The schema of an engine's name.
pub fn schema_of(name: &str) -> &str {
    split(name).0
}

/// `name` in the schema `beside` is in (an index beside its table).
pub fn beside(beside: &str, name: &str) -> String {
    if name.contains(SEPARATOR) {
        name.to_string()
    } else {
        qualified(schema_of(beside), name)
    }
}

/// The name for people: `orders`, `app.orders`.
pub fn shown(name: &str) -> String {
    match split(name) {
        (NOWHERE, plain) => plain.to_string(),
        _ => name.replace(SEPARATOR, "."),
    }
}

/// A text about to be shown (an error, a plan, a catalog's column): each
/// engine's name in it as [`shown`] — a constraint's without its schema,
/// as PostgreSQL names it.
pub fn for_people(text: String) -> String {
    if !text.contains(SEPARATOR) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find(SEPARATOR) {
        let before = &rest[..at];
        rest = &rest[at + SEPARATOR.len_utf8()..];
        match before.rfind("constraint \"") {
            Some(c) if !before[c + "constraint \"".len()..].contains('"') => {
                out.push_str(&before[..c + "constraint \"".len()]);
            }
            _ => match before.strip_suffix(NOWHERE) {
                Some(b) if !b.ends_with(|c: char| c.is_alphanumeric() || c == '_') => {
                    out.push_str(b);
                }
                _ => {
                    out.push_str(before);
                    out.push('.');
                }
            },
        }
    }
    out.push_str(rest);
    out
}

// -------------------------------------------------------------- records

/// A schema of the database's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// Its name.
    pub name: String,
    /// Its owner.
    pub owner: String,
}

fn key(name: &str) -> Vec<u8> {
    let mut k = PREFIX.to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

fn decode(name: &str, b: &[u8]) -> Result<Schema> {
    let mut r = Reader::new(b);
    if r.u8()? != VERSION {
        return Err(Error::internal("unknown schema record version"));
    }
    Ok(Schema {
        name: name.to_string(),
        owner: r.str()?,
    })
}

fn put(txn: &mut dyn KvTxn, s: &Schema) -> Result<()> {
    txn.sql_objects()?;
    let mut w = Writer::default();
    w.u8(VERSION).str(&s.owner);
    txn.put(&key(&s.name), &w.0)?;
    Ok(())
}

/// The made schema `name`, if there is one (`public` is none: it is
/// always there).
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<Schema>> {
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Schema, name, || {
        txn.get(&key(name))?.map(|b| decode(name, &b)).transpose()
    })
}

/// Every made schema, by name (not `public`).
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Schema>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .into_iter()
        .map(|(k, v)| decode(&String::from_utf8_lossy(&k[PREFIX.len()..]), &v))
        .collect()
}

/// Whether schema `name` is there to hold tables.
pub fn exists(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    Ok(name == PUBLIC || get(txn, name)?.is_some())
}

/// `3F000` for a schema that is not there.
pub fn missing(name: &str) -> Error {
    Error::invalid_schema(format!("schema \"{name}\" does not exist"))
}

/// The schema a new object `name` goes in must be there — and stay: its
/// record is a premise of the commit, so one dropped meanwhile leaves no
/// table without a schema.
pub fn holds_new(txn: &dyn KvTxn, name: &str) -> Result<()> {
    let schema = schema_of(name);
    if schema == PUBLIC {
        return Ok(());
    }
    if txn.get_validated(&key(schema))?.is_none() {
        return Err(missing(schema));
    }
    Ok(())
}

/// What a schema holds: (kind, engine's name), tables first.
pub fn contents(txn: &dyn KvTxn, schema: &str) -> Result<Vec<(&'static str, String)>> {
    let mut out = Vec::new();
    let mut add = |kind, name: String| {
        if schema_of(&name) == schema {
            out.push((kind, name));
        }
    };
    for t in crate::catalog::tables(txn)? {
        let kind = if t.materialized.is_some() {
            "materialized view"
        } else {
            "table"
        };
        add(kind, t.name);
    }
    for t in crate::foreign::tables(txn)? {
        add("foreign table", t.name);
    }
    for v in crate::views::all(txn)? {
        add("view", v.name);
    }
    for g in crate::graphs::all(txn)? {
        add("property graph", g.name);
    }
    for s in crate::sequences::all(txn)? {
        add("sequence", s.name);
    }
    for e in crate::enums::all(txn)? {
        add("type", e.name);
    }
    for t in crate::usertypes::all(txn)? {
        add("type", t.name);
    }
    for t in crate::composites::all(txn)? {
        add("type", t.name);
    }
    for r in crate::routines::all(txn)? {
        add(r.kind.word(), r.name);
    }
    Ok(out)
}

/// A name no schema may take: nucleus's own, and what is attached or
/// registered under it.
fn reserved(txn: &dyn KvTxn, reg: &Registry, name: &str) -> Result<()> {
    if name.starts_with("pg_") {
        return Err(
            Error::reserved_name(format!("unacceptable schema name \"{name}\""))
                .with_hint("The prefix \"pg_\" is reserved for system schemas."),
        );
    }
    if name == PUBLIC || get(txn, name)?.is_some() {
        return Err(Error::duplicate_schema(format!(
            "schema \"{name}\" already exists"
        )));
    }
    if crate::foreign::RESERVED_SCHEMAS.contains(&name) || reg.schema(name).is_some() {
        return Err(Error::reserved_name(format!(
            "unacceptable schema name \"{name}\": it is a schema of nucleus's own"
        )));
    }
    if crate::foreign::attached(txn, name)?.is_some() {
        return Err(Error::duplicate_schema(format!(
            "schema \"{name}\" already exists: a server is attached under it"
        )));
    }
    if name.is_empty() || name.contains(SEPARATOR) {
        return Err(Error::invalid_name("a schema needs a name"));
    }
    Ok(())
}

/// The role `CURRENT_USER` is, as a statement read keeps it: whose it is
/// is known when it runs, not when it is read (a text may be kept through
/// a `SET ROLE`).
pub(crate) const SELF: &str = "\u{1}current_user";

/// The role `owner` names ([`SELF`]: the current one), which the current
/// role may give objects to: as an administrator, or a member of it.
pub(crate) fn may_be_owner(txn: &dyn KvTxn, owner: &str) -> Result<String> {
    let who = crate::access::current();
    if owner == SELF || who.user == owner {
        // (An unclaimed database's administrator is no role of it.)
        return Ok(who.user.clone());
    }
    if crate::roles::get(txn, owner)?.is_none() {
        return Err(Error::undefined_object(format!(
            "role \"{owner}\" does not exist"
        )));
    }
    if !who.superuser && !crate::roles::is_member(txn, &who.user, owner)? {
        return Err(Error::insufficient_privilege(format!(
            "must be able to SET ROLE \"{owner}\""
        )));
    }
    Ok(owner.to_string())
}

/// `CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION owner]`.
pub fn create(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    owner: Option<&str>,
    if_not_exists: bool,
) -> Result<()> {
    let own = crate::access::current();
    let name = if name == SELF { &own.user } else { name };
    if if_not_exists && exists(&*txn, name)? {
        return Ok(());
    }
    reserved(&*txn, reg, name)?;
    let owner = match owner {
        Some(o) => may_be_owner(&*txn, o)?,
        None => crate::access::current().user.clone(),
    };
    put(
        txn,
        &Schema {
            name: name.to_string(),
            owner,
        },
    )
}

fn existing(txn: &dyn KvTxn, name: &str, what: &str) -> Result<Schema> {
    if name == PUBLIC {
        return Err(Error::feature(format!(
            "schema public cannot be {what}: every database has it (REVOKE CREATE ON SCHEMA public closes it)"
        )));
    }
    get(txn, name)?.ok_or_else(|| missing(name))
}

/// `ALTER SCHEMA name OWNER TO owner`.
pub fn set_owner(txn: &mut dyn KvTxn, name: &str, owner: &str) -> Result<()> {
    let mut s = existing(&*txn, name, "given to a role")?;
    let owner = may_be_owner(&*txn, owner)?;
    crate::privileges::new_owner(txn, Kind::Schema, name, &s.owner, &owner)?;
    s.owner = owner;
    put(txn, &s)
}

/// `DROP SCHEMA`: the record and its ACL, once nothing is in it (the
/// session has dropped its contents under `CASCADE`).
pub fn drop_record(txn: &mut dyn KvTxn, name: &str) -> Result<()> {
    txn.delete(&key(name))?;
    crate::privileges::forget(txn, Kind::Schema, name)?;
    crate::privileges::forget_schema_defaults(txn, name)
}

/// The schemas `DROP SCHEMA` names that are there; what is in them is
/// `2BP01` without `cascade`.
pub fn to_drop(
    txn: &dyn KvTxn,
    names: &[String],
    if_exists: bool,
    cascade: bool,
) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        if name != PUBLIC && if_exists && get(txn, name)?.is_none() {
            continue;
        }
        existing(txn, name, "dropped")?;
        let inside = contents(txn, name)?;
        if !cascade && let Some((kind, first)) = inside.first() {
            let more = match inside.len() {
                1 => String::new(),
                n => format!(" and {} more", n - 1),
            };
            return Err(Error::dependent_objects(format!(
                "cannot drop schema {name} because other objects depend on it: {kind} {}{more}",
                shown(first)
            ))
            .with_hint("Use DROP … CASCADE to drop the dependent objects too."));
        }
        if !out.contains(name) {
            out.push(name.clone());
        }
    }
    Ok(out)
}

/// `ALTER SCHEMA from RENAME TO to`: the record; the session has given
/// what is in it its new names.
pub fn rename_record(txn: &mut dyn KvTxn, reg: &Registry, from: &str, to: &str) -> Result<Schema> {
    let s = existing(&*txn, from, "renamed")?;
    reserved(&*txn, reg, to)?;
    let new = Schema {
        name: to.to_string(),
        owner: s.owner,
    };
    put(txn, &new)?;
    txn.delete(&key(from))?;
    crate::privileges::rename(txn, Kind::Schema, from, to)?;
    crate::privileges::rename_schema_defaults(txn, from, to)?;
    Ok(new)
}

/// The schemas `role` owns, for `DROP ROLE`.
pub fn owned_by(txn: &dyn KvTxn, role: &str) -> Result<Vec<String>> {
    Ok(all(txn)?
        .into_iter()
        .filter(|s| s.owner == role)
        .map(|s| s.name)
        .collect())
}

/// Schemas of `from` become `to`'s (a renamed role).
pub fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut s in all(&*txn)? {
        if s.owner == from {
            s.owner = to.to_string();
            put(txn, &s)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------- the path

/// The names of a `search_path` as written: `"$user", public, "App"`.
pub fn path_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    let mut chars = text.chars().peekable();
    let mut push = |cur: &mut String, any: &mut bool| {
        if *any {
            out.push(std::mem::take(cur));
        }
        cur.clear();
        *any = false;
    };
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cur.push('"');
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ',' if !quoted => push(&mut cur, &mut any),
            c if quoted => cur.push(c),
            c if c.is_whitespace() => {}
            c => {
                cur.extend(c.to_lowercase());
                any = true;
            }
        }
    }
    push(&mut cur, &mut any);
    out
}

/// Names as a `search_path` setting keeps and shows them.
pub fn path_text(names: &[String]) -> String {
    names
        .iter()
        .map(|n| crate::definitions::ident(n))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The schemas a path searches: those of its names that are there and
/// the current role may use, `$user` its own (as PostgreSQL's
/// `current_schemas(false)`).
pub fn effective(txn: &dyn KvTxn, path: &str) -> Result<Vec<String>> {
    let who = crate::access::current();
    let checker = Checker::new();
    let mut out: Vec<String> = Vec::new();
    for n in path_names(path) {
        let n = if n == "$user" { who.user.clone() } else { n };
        if !out.contains(&n)
            && exists(txn, &n)?
            && checker.has(txn, Kind::Schema, &n, USAGE, None)?
        {
            out.push(n);
        }
    }
    Ok(out)
}

/// The path of the session running now (its setting, else the default).
pub fn current_path() -> String {
    crate::access::current()
        .settings
        .get(SEARCH_PATH)
        .cloned()
        .unwrap_or_else(|| DEFAULT_PATH.into())
}

/// Whether a session with setting `path` may mean anything but `public`
/// by a bare name.
pub fn matters(txn: &dyn KvTxn, path: Option<&str>, user: &str) -> Result<bool> {
    Ok(match path {
        Some(PUBLIC) => false,
        Some(p) if p != DEFAULT_PATH => true,
        _ => get(txn, user)?.is_some(),
    })
}

/// What an unqualified name in a statement's text names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    /// A relation read, written or altered: a table, a sequence, …
    Relation,
    /// An object being made: it goes in the path's first schema.
    New,
    /// The table a foreign key names: maybe the one being made with it.
    Referenced,
    /// An index, or a primary key's.
    Index,
    /// Statistics.
    Statistics,
    /// A type.
    Type,
    /// A function or procedure called, altered or dropped.
    Routine,
    /// A string literal that names a sequence or another relation
    /// (`nextval('s')`).
    Text,
    /// A string literal that is a property graph's name, letter for
    /// letter ([`of_exact`]).
    Exact,
    /// Where an expression whose text names one begins (`nextval($1)`):
    /// looked up when it runs, by the path of the statement.
    Open,
    /// The same, where the text is the name as it is ([`of_exact`]).
    OpenExact,
    /// Where it ends.
    Close,
}

/// Where a statement's text names something without a schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mention {
    /// The name's place in the text, `[start, end)`.
    pub start: usize,
    /// See `start`.
    pub end: usize,
    /// What it names.
    pub names: Names,
}

/// The function an expression between [`Names::Open`] and
/// [`Names::Close`] is given to.
pub const IN_PATH: &str = "nc_name_in_path";

/// [`IN_PATH`] for [`Names::OpenExact`].
pub const EXACT_IN_PATH: &str = "nc_exact_name_in_path";

/// The functions whose first argument is a relation's name.
pub const NAMED_BY_TEXT: &[&str] = &["nextval", "currval", "setval", "pg_get_serial_sequence"];

/// Those whose first argument is one as it is ([`of_exact`]).
pub const NAMED_EXACTLY: &[&str] = &["stream_wait", "stream_position", "stream_start", "recall"];

/// Where a name that is nowhere on the path is looked for: a schema no one
/// can make.  An error shows the name without it, as it was written.
const NOWHERE: &str = "pg_temp";

/// The schema of `path` that has relation `name`.
fn relation_in<'a>(txn: &dyn KvTxn, path: &'a [String], name: &str) -> Result<Option<&'a str>> {
    for s in path {
        if is_relation(txn, &qualified(s, name))? {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

/// Whether a relation has the engine's name `name`.
pub fn is_relation(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    Ok(crate::catalog::get_table(txn, name)?.is_some()
        || crate::sequences::get(txn, name)?.is_some()
        || crate::foreign::table(txn, name)?.is_some()
        || crate::graphs::get(txn, name)?.is_some()
        || crate::views::get(txn, name)?.is_some())
}

/// `sql`, a statement's text, with every name it writes without a schema
/// qualified by `path` — `None` when it names nothing so.
pub fn resolve(txn: &dyn KvTxn, reg: &Registry, sql: &str, path: &str) -> Result<Option<String>> {
    let mentions = crate::parser::mentions(sql)?;
    if mentions.is_empty() {
        return Ok(None);
    }
    let schemas = effective(txn, path)?;
    let mut made: Option<String> = None;
    let mut out = String::with_capacity(sql.len() + 16 * mentions.len());
    let mut at = 0;
    for m in &mentions {
        let written = &sql[m.start..m.end];
        let found = |found: Option<&str>| {
            format!(
                "{}.{written}",
                crate::definitions::ident(found.unwrap_or(NOWHERE))
            )
        };
        let name = || crate::parser::identifier(written);
        let text = match m.names {
            Names::New => {
                let Some(first) = schemas.first() else {
                    return Err(Error::invalid_schema(
                        "no schema has been selected to create in",
                    ));
                };
                made = Some(name()?);
                found(Some(first))
            }
            // (`CREATE TABLE t (… REFERENCES t …)`: the new one, which is
            // the first on the path by then.)
            Names::Referenced if made.is_some() && made == Some(name()?) => {
                found(schemas.first().map(String::as_str))
            }
            // (A trigger's transition table: its function's alone.)
            Names::Relation if crate::triggers::transition(&name()?).is_some() => {
                written.to_string()
            }
            Names::Relation | Names::Referenced => {
                let name = name()?;
                match relation_in(txn, &schemas, &name)? {
                    None if reg.view(None, &name).is_some() => {
                        // A searched catalog's view: a table of `public`
                        // the path leaves out does not hide it.
                        match reg.view(None, &name) {
                            Some(v) => {
                                format!("{}.{written}", crate::definitions::ident(v.schema()))
                            }
                            None => written.to_string(),
                        }
                    }
                    s => found(s),
                }
            }
            Names::Index | Names::Statistics => {
                let name = name()?;
                let mut s = None;
                for schema in &schemas {
                    let q = qualified(schema, &name);
                    let there = if m.names == Names::Index {
                        crate::catalog::find_index(txn, &q)?.is_some()
                            || crate::catalog::find_building(txn, &q)?.is_some()
                            || crate::catalog::find_key(txn, &q)?.is_some()
                    } else {
                        crate::catalog::find_statistic(txn, &q)?.is_some()
                    };
                    if there {
                        s = Some(schema.as_str());
                        break;
                    }
                }
                found(s)
            }
            Names::Type => {
                let name = name()?;
                if reg.type_named(&name).is_some() {
                    written.to_string()
                } else {
                    let mut s = None;
                    for schema in &schemas {
                        if crate::usertypes::is_type(txn, &qualified(schema, &name))? {
                            s = Some(schema.as_str());
                            break;
                        }
                    }
                    match s {
                        // (Not the database's: a function's, a table's
                        // rows, or no type at all.)
                        None if !crate::usertypes::is_type(txn, &name)? => {
                            match relation_in(txn, &schemas, &name)? {
                                Some(s) => found(Some(s)),
                                None => written.to_string(),
                            }
                        }
                        s => found(s),
                    }
                }
            }
            // (A built-in function's name is its own, whatever the path.)
            Names::Routine => {
                // (`left(…)`: a word of the grammar elsewhere.)
                let name = name().unwrap_or_else(|_| written.to_ascii_lowercase());
                let mut s = None;
                if !reg.has_function(&name) {
                    for schema in &schemas {
                        if !crate::routines::named(txn, &qualified(schema, &name))?.is_empty() {
                            s = Some(schema.as_str());
                            break;
                        }
                    }
                }
                match s {
                    // (Neither the database's nor built in: maybe a
                    // relation's rows, a type's words.)
                    None if crate::routines::named(txn, &name)?.is_empty() => written.to_string(),
                    s => found(s),
                }
            }
            Names::Text => {
                let lit = crate::parser::string_value(written)?;
                match in_path(txn, &schemas, &lit)? {
                    Some(q) => crate::definitions::literal(&q),
                    None => written.to_string(),
                }
            }
            Names::Exact => {
                let lit = crate::parser::string_value(written)?;
                match exact_in_path(txn, &schemas, &lit)? {
                    Some(q) => crate::definitions::literal(&q),
                    None => written.to_string(),
                }
            }
            Names::OpenExact => format!("{EXACT_IN_PATH}("),
            Names::Open => format!("{IN_PATH}("),
            Names::Close => format!(", {})", crate::definitions::literal(&path_text(&schemas))),
        };
        out.push_str(&sql[at..m.start]);
        out.push_str(&text);
        at = m.end;
    }
    out.push_str(&sql[at..]);
    Ok(Some(out))
}

/// A relation's name given as text (`s`, `"S"`), qualified by the schemas
/// searched; `None` for one that has its schema, or is no name.
fn in_path(txn: &dyn KvTxn, schemas: &[String], text: &str) -> Result<Option<String>> {
    if text.contains(SEPARATOR) {
        return Ok(None);
    }
    let Ok((None, name)) = parts_of(text) else {
        return Ok(None);
    };
    let s = relation_in(txn, schemas, &name)?.unwrap_or(NOWHERE);
    Ok(Some(format!(
        "{}.{}",
        crate::definitions::ident(s),
        crate::definitions::ident(&name)
    )))
}

/// [`in_path`] of a text that is a name as it is.
fn exact_in_path(txn: &dyn KvTxn, schemas: &[String], text: &str) -> Result<Option<String>> {
    if text.contains(['.', '"', SEPARATOR]) {
        return Ok(None);
    }
    let s = relation_in(txn, schemas, text)?.unwrap_or(NOWHERE);
    Ok(Some(format!(
        "{}.{}",
        crate::definitions::ident(s),
        crate::definitions::ident(text)
    )))
}

/// `current_schema()`, `current_schemas(implicit)` and [`IN_PATH`].
#[derive(Clone, Copy)]
enum PathFn {
    Current,
    All,
    NameIn,
    ExactIn,
}

/// Registers the functions of the path.
pub fn register(r: &mut Registry) -> Result<()> {
    for (f, name) in [
        (PathFn::Current, "current_schema"),
        (PathFn::All, "current_schemas"),
        (PathFn::NameIn, IN_PATH),
        (PathFn::ExactIn, EXACT_IN_PATH),
    ] {
        r.add_function(&[name], Arc::new(f))?;
    }
    Ok(())
}

impl ScalarFunction for PathFn {
    fn name(&self) -> &str {
        match self {
            PathFn::Current => "current_schema",
            PathFn::All => "current_schemas",
            PathFn::NameIn => IN_PATH,
            PathFn::ExactIn => EXACT_IN_PATH,
        }
    }

    fn arity(&self) -> RangeInclusive<usize> {
        match self {
            PathFn::Current => 0..=0,
            PathFn::All => 1..=1,
            PathFn::NameIn | PathFn::ExactIn => 2..=2,
        }
    }

    fn resolve(&self, _args: &[ArgInfo]) -> Result<Signature> {
        let (args, returns) = match self {
            PathFn::Current => (vec![], DataType::Text),
            PathFn::All => (
                vec![Arg::Untyped(DataType::Bool)],
                DataType::Array(&DataType::Text),
            ),
            PathFn::NameIn | PathFn::ExactIn => (
                vec![Arg::Untyped(DataType::Text), Arg::Untyped(DataType::Text)],
                DataType::Text,
            ),
        };
        Ok(Signature::new(args, Returns::Type(Some(returns))))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Stable
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        Ok(match self {
            PathFn::Current => effective(cx.txn(), &current_path())?
                .into_iter()
                .next()
                .map_or(Value::Null, Value::Text),
            PathFn::All => {
                let Value::Bool(implicit) = args[0] else {
                    return Ok(Value::Null);
                };
                // (Searched first though no path names it: PostgreSQL's.)
                let before = implicit.then(|| "pg_catalog".to_string());
                let path = effective(cx.txn(), &current_path())?;
                Value::Array(before.into_iter().chain(path).map(Value::Text).collect())
            }
            PathFn::NameIn | PathFn::ExactIn => match (&args[0], &args[1]) {
                (Value::Text(name), Value::Text(path)) => {
                    let path = path_names(path);
                    let found = match self {
                        PathFn::NameIn => in_path(cx.txn(), &path, name)?,
                        _ => exact_in_path(cx.txn(), &path, name)?,
                    };
                    Value::Text(found.unwrap_or_else(|| name.clone()))
                }
                _ => Value::Null,
            },
        })
    }
}

/// The schema (if written) and the name a `regclass`-like text gives:
/// `s`, `"S"`, `app.s`.
pub fn parts_of(text: &str) -> Result<(Option<String>, String)> {
    let t = text.trim();
    let mut parts = Vec::new();
    let mut chars = t.chars().peekable();
    let mut cur = String::new();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cur.push('"');
            }
            '"' => quoted = !quoted,
            '.' if !quoted => parts.push(std::mem::take(&mut cur)),
            c if quoted => cur.push(c),
            c => cur.push(c.to_ascii_lowercase()),
        }
    }
    parts.push(cur);
    if parts.len() > 2 {
        return Err(Error::invalid_name(format!(
            "improper relation name (too many dotted names): {t}"
        )));
    }
    let name = parts.pop().unwrap_or_default();
    let schema = parts.pop();
    if name.is_empty() || schema.as_deref() == Some("") {
        return Err(Error::invalid_name(format!("invalid name syntax: \"{t}\"")));
    }
    Ok((schema, name))
}

/// The engine's name of a `regclass`-like text (`public`'s when it names
/// no schema).
pub fn of_text(text: &str) -> Result<String> {
    if text.contains(SEPARATOR) {
        // (The engine's own, handed on.)
        return Ok(text.to_string());
    }
    let (schema, name) = parts_of(text)?;
    Ok(with_schema(schema.as_deref(), &name))
}

/// The engine's name of a text that is one as it is (`'My graph'`), or,
/// with a dot or a quote in it, a [`regclass`-like](of_text) one.
pub fn of_exact(text: &str) -> Result<String> {
    if text.contains(['.', '"']) && !text.contains(SEPARATOR) {
        of_text(text)
    } else {
        Ok(text.to_string())
    }
}

/// What a statement that makes `name` needs: `CREATE` on its schema.
pub fn require_create(c: &Checker, txn: &dyn KvTxn, name: &str) -> Result<()> {
    let schema = schema_of(name);
    if !exists(txn, schema)? {
        return Err(missing(schema));
    }
    c.require(txn, Kind::Schema, schema, CREATE, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_take_apart_as_they_were_made() {
        assert_eq!(qualified(PUBLIC, "orders"), "orders");
        let q = qualified("app", "orders");
        assert_eq!(split(&q), ("app", "orders"));
        assert_eq!(split("orders"), (PUBLIC, "orders"));
        assert_eq!(shown(&q), "app.orders");
        assert_eq!(beside(&q, "ix"), qualified("app", "ix"));
        assert_eq!(beside("orders", "ix"), "ix");
    }

    #[test]
    fn people_see_no_separator() {
        let q = qualified("app", "orders");
        assert_eq!(
            for_people(format!("relation \"{q}\" does not exist")),
            "relation \"app.orders\" does not exist"
        );
        assert_eq!(
            for_people(format!(
                "insert on table \"{q}\" violates unique constraint \"{}\"",
                qualified("app", "orders_pkey")
            )),
            "insert on table \"app.orders\" violates unique constraint \"orders_pkey\""
        );
    }

    #[test]
    fn a_path_reads_back_as_written() {
        for (text, names) in [
            ("\"$user\", public", vec!["$user", "public"]),
            ("App, \"App\"", vec!["app", "App"]),
            ("\"a, b\",c", vec!["a, b", "c"]),
            ("", vec![]),
            ("\"\"", vec![""]),
        ] {
            assert_eq!(path_names(text), names, "{text}");
            assert_eq!(path_names(&path_text(&path_names(text))), names, "{text}");
        }
    }

    #[test]
    fn a_text_names_a_relation() {
        assert_eq!(of_text("s").unwrap(), "s");
        assert_eq!(of_text("public.S").unwrap(), "s");
        assert_eq!(of_text("app.\"S.x\"").unwrap(), qualified("app", "S.x"));
        for bad in ["", "a.b.c", ".x", "app."] {
            assert!(of_text(bad).is_err(), "{bad}");
        }
    }
}
