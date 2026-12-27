// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Views (`CREATE VIEW`, PLAN.md §M30 A9): a query under a name, expanded
//! where it is read and optimized with the query around it.
//!
//! **What is kept.**  The query's text as written, never changed; the
//! output columns, fixed when the view was made (`SELECT *` too); and the
//! relations the text names with every column each had then
//! ([`Base`]) — the name written and the name it has now.  A table or a
//! column renamed changes that map alone, so the text goes on meaning
//! what it meant; a column added later is hidden from it.
//!
//! **Whose rights.**  What lies beneath is read as the view's owner — its
//! privileges and its row-level security — and the reader needs `SELECT`
//! on the view; with `security_invoker`, beneath too the reader's count.
//! Functions are called with the reader's `EXECUTE`.  A view with
//! `security_barrier` lets no condition of the query around it run on a
//! row before the view's own have let the row through.
//!
//! **What depends on it.**  A relation or a column a view uses is not
//! dropped without `CASCADE`, nor its type changed.  Making a view reads
//! its relations' records as premises of the commit, and dropping one
//! reads the views' range so: of the two at once, one fails.

use std::ops::Bound;

use nucleus_kv::KvTxn;

use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::types::DataType;

/// View definitions: `00 2C <engine name>`.
const PREFIX: &[u8] = &[0x00, 0x2C];
/// The first key after them.
const END: &[u8] = &[0x00, 0x2D];
/// The version of a view's record.
const VIEW_VERSION: u8 = 1;
/// How high the queries of views that read one another may be together,
/// each counted with the frame it is read in: past it 54001.  It is
/// beside what the statement that reads the first may take, of a stack
/// that has room for both ([`crate::parser::MAX_NESTING`]).  Some 25
/// plain views.
pub const MAX_HEIGHT: usize = crate::parser::MAX_NESTING / 2;
/// How many times one statement may read a view, those its views read
/// counted: past it 54001 (views that each read another twice double at
/// every one).
pub const MAX_EXPANDED: usize = 4096;

/// `WITH … CHECK OPTION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// The view's own condition.
    Local,
    /// Those of the views beneath too.
    Cascaded,
}

/// A column of a relation a view reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseColumn {
    /// Its name in the view's text.
    pub written: String,
    /// Its name now.
    pub now: String,
    /// Whether the view reads it.
    pub used: bool,
}

/// A relation a view reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    /// The engine's name of it in the view's text.
    pub written: String,
    /// The engine's name it has now.
    pub now: String,
    /// The columns it had when the view was made, those since dropped
    /// left out.
    pub cols: Vec<BaseColumn>,
}

/// A view.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// The engine's name.
    pub name: String,
    /// Its columns.
    pub columns: Vec<(String, DataType)>,
    /// Its query, as written.
    pub query: String,
    /// Its owner.
    pub owner: String,
    /// `security_invoker`.
    pub invoker: bool,
    /// `security_barrier`.
    pub barrier: bool,
    /// `WITH CHECK OPTION`.
    pub check: Option<Check>,
    /// `COMMENT ON VIEW`.
    pub comment: Option<String>,
    /// What it reads.
    pub bases: Vec<Base>,
}

fn key(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes()].concat()
}

fn decode(name: &str, b: &[u8]) -> Result<View> {
    let mut r = Reader::new(b);
    let version = r.u8()?;
    if version != VIEW_VERSION {
        return Err(Error::internal(format!(
            "view \"{name}\" is of a newer version ({version}) than this program reads"
        )));
    }
    let owner = r.str()?;
    let query = r.str()?;
    let flags = r.u8()?;
    let check = match r.u8()? {
        0 => None,
        1 => Some(Check::Local),
        _ => Some(Check::Cascaded),
    };
    let comment = r.opt_str()?;
    let columns = (0..r.u32()?)
        .map(|_| Ok((r.str()?, crate::catalog::read_type(&mut r)?)))
        .collect::<Result<_>>()?;
    let mut bases = Vec::new();
    for _ in 0..r.u32()? {
        let written = r.str()?;
        let now = r.str()?;
        let cols = (0..r.u32()?)
            .map(|_| {
                Ok(BaseColumn {
                    written: r.str()?,
                    now: r.str()?,
                    used: r.u8()? == 1,
                })
            })
            .collect::<Result<_>>()?;
        bases.push(Base { written, now, cols });
    }
    Ok(View {
        name: name.to_string(),
        columns,
        query,
        owner,
        invoker: flags & 1 != 0,
        barrier: flags & 2 != 0,
        check,
        comment,
        bases,
    })
}

/// Writes a view's record.
pub fn put(txn: &mut dyn KvTxn, v: &View) -> Result<()> {
    txn.sql_objects()?;
    let mut w = Writer::default();
    w.u8(VIEW_VERSION).str(&v.owner).str(&v.query);
    w.u8(u8::from(v.invoker) | u8::from(v.barrier) << 1);
    w.u8(match v.check {
        None => 0,
        Some(Check::Local) => 1,
        Some(Check::Cascaded) => 2,
    });
    w.opt_str(v.comment.as_deref());
    w.u32(v.columns.len() as u32);
    for (name, ty) in &v.columns {
        w.str(name);
        crate::catalog::write_type(&mut w, *ty);
    }
    w.u32(v.bases.len() as u32);
    for b in &v.bases {
        w.str(&b.written).str(&b.now).u32(b.cols.len() as u32);
        for c in &b.cols {
            w.str(&c.written).str(&c.now).u8(u8::from(c.used));
        }
    }
    txn.put(&key(&v.name), &w.0)?;
    Ok(())
}

/// The view `name`, if there is one.
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<View>> {
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::View, name, || {
        txn.get(&key(name))?.map(|b| decode(name, &b)).transpose()
    })
}

/// The view `name`, or `42P01` (`42809` for another relation).
pub fn existing(txn: &dyn KvTxn, name: &str) -> Result<View> {
    if let Some(v) = get(txn, name)? {
        return Ok(v);
    }
    let e = if crate::schemas::is_relation(txn, name)? {
        Error::wrong_object_type(format!("\"{name}\" is not a view"))
    } else {
        Error::undefined_table(format!("view \"{name}\" does not exist"))
    };
    Err(e)
}

/// Every view, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<View>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .into_iter()
        .map(|(k, v)| decode(&String::from_utf8_lossy(&k[PREFIX.len()..]), &v))
        .collect()
}

/// Every view, as a premise of the commit: one made meanwhile fails it.
fn all_validated(txn: &dyn KvTxn) -> Result<Vec<View>> {
    txn.scan_validated(Bound::Included(PREFIX), Bound::Excluded(END))?
        .map(|r| {
            let (k, v) = r?;
            decode(&String::from_utf8_lossy(&k[PREFIX.len()..]), &v)
        })
        .collect()
}

/// `42P17`: a view that would read itself.
fn recursion(name: &str) -> Error {
    Error::invalid_object_definition(format!(
        "infinite recursion detected in rules for relation \"{name}\""
    ))
}

/// Whether what `bases` name reads `name`, through views.
fn reads(txn: &dyn KvTxn, bases: &[Base], name: &str) -> Result<bool> {
    let mut seen = std::collections::BTreeSet::new();
    let mut ahead: Vec<String> = bases.iter().map(|b| b.now.clone()).collect();
    while let Some(n) = ahead.pop() {
        if n == name {
            return Ok(true);
        }
        if seen.insert(n.clone())
            && let Some(v) = get(txn, &n)?
        {
            ahead.extend(v.bases.into_iter().map(|b| b.now));
        }
    }
    Ok(false)
}

/// Sets the options `given` of `v`.
pub fn set_options(v: &mut View, given: &[(String, String)]) -> Result<()> {
    let flag = |name: &str, text: &str| match text.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => Err(Error::invalid_parameter(format!(
            "invalid value for boolean option \"{name}\": {text}"
        ))),
    };
    for (name, value) in given {
        match name.as_str() {
            "security_invoker" => v.invoker = flag(name, value)?,
            "security_barrier" => v.barrier = flag(name, value)?,
            "check_option" => {
                v.check = Some(match value.to_ascii_lowercase().as_str() {
                    "local" => Check::Local,
                    "cascaded" => Check::Cascaded,
                    _ => {
                        return Err(Error::invalid_parameter(format!(
                            "invalid value for enum option \"check_option\": {value}"
                        ))
                        .with_hint("Valid values are \"local\" and \"cascaded\"."));
                    }
                });
            }
            _ => {
                return Err(
                    Error::invalid_parameter(format!("unrecognized parameter \"{name}\""))
                        .with_hint(
                            "A view's are security_invoker, security_barrier and check_option.",
                        ),
                );
            }
        }
    }
    Ok(())
}

/// A new view's columns in place of an old one's: those stay, in their
/// order, others may follow (`42P16`).
pub fn replaces(old: &[(String, DataType)], new: &[(String, DataType)]) -> Result<()> {
    if new.len() < old.len() {
        return Err(Error::invalid_table_definition(
            "cannot drop columns from view",
        ));
    }
    for ((a, t), (b, u)) in old.iter().zip(new) {
        if a != b {
            return Err(Error::invalid_table_definition(format!(
                "cannot change name of view column \"{a}\" to \"{b}\""
            ))
            .with_hint(
                "Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead.",
            ));
        }
        if t != u {
            return Err(Error::invalid_table_definition(format!(
                "cannot change data type of view column \"{a}\" from {} to {}",
                t.name(),
                u.name()
            )));
        }
    }
    Ok(())
}

/// Keeps a view just bound: its relations' records are premises of the
/// commit, so none is dropped or changed meanwhile unseen.
pub fn keep(txn: &mut dyn KvTxn, v: &View) -> Result<()> {
    if reads(&*txn, &v.bases, &v.name)? {
        return Err(recursion(&v.name));
    }
    for b in &v.bases {
        let there = txn
            .get_validated(&crate::catalog::table_key(&b.now))?
            .is_some()
            || txn.get_validated(&key(&b.now))?.is_some()
            || crate::foreign::table(&*txn, &b.now)?.is_some();
        if !there {
            return Err(Error::undefined_table(format!(
                "relation \"{}\" does not exist",
                b.now
            )));
        }
    }
    put(txn, v)
}

/// Drops a view's record and its privileges.
pub fn forget(txn: &mut dyn KvTxn, name: &str) -> Result<()> {
    txn.delete(&key(name))?;
    crate::triggers::forget(txn, name)?;
    crate::privileges::forget(txn, crate::privileges::Kind::Table, name)
}

/// The views that read `relation` — with `column`, that column of it.
pub fn dependents(txn: &dyn KvTxn, relation: &str, column: Option<&str>) -> Result<Vec<View>> {
    Ok(all_validated(txn)?
        .into_iter()
        .filter(|v| {
            v.bases.iter().any(|b| {
                b.now == relation
                    && column.is_none_or(|c| b.cols.iter().any(|x| x.used && x.now == c))
            })
        })
        .collect())
}

/// Relation `from` is `to` now: the views that read it follow.
pub fn relation_renamed(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut v in all_validated(&*txn)? {
        let mut changed = false;
        for b in v.bases.iter_mut().filter(|b| b.now == from) {
            b.now = to.to_string();
            changed = true;
        }
        if changed {
            put(txn, &v)?;
        }
    }
    Ok(())
}

/// Column `from` of `relation` is `to` now, or gone (`None`: one no view
/// uses).
pub fn column_renamed(
    txn: &mut dyn KvTxn,
    relation: &str,
    from: &str,
    to: Option<&str>,
) -> Result<()> {
    for mut v in all_validated(&*txn)? {
        let mut changed = false;
        for b in v.bases.iter_mut().filter(|b| b.now == relation) {
            for c in b.cols.iter_mut().filter(|c| c.now == from) {
                changed = true;
                if let Some(to) = to {
                    c.now = to.to_string();
                }
            }
            if to.is_none() {
                b.cols.retain(|c| c.now != from);
            }
        }
        if changed {
            put(txn, &v)?;
        }
    }
    Ok(())
}

/// Renames a view: its record, its privileges, the views that read it.
pub fn rename(txn: &mut dyn KvTxn, mut v: View, to: &str) -> Result<()> {
    let from = std::mem::replace(&mut v.name, to.to_string());
    txn.delete(&key(&from))?;
    put(txn, &v)?;
    crate::triggers::relation_renamed(txn, &from, to)?;
    crate::privileges::rename(txn, crate::privileges::Kind::Table, &from, to)?;
    relation_renamed(txn, &from, to)
}

/// Views owned by `from` become `to`'s (a renamed role).
pub fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut v in all(&*txn)? {
        if v.owner == from {
            v.owner = to.to_string();
            put(txn, &v)?;
        }
    }
    Ok(())
}

/// The view's query for people and for a dump: as written while nothing
/// it reads was renamed or widened, else with each relation that was in
/// its new form, called by the name the rest of the text knows it by.
pub fn definition(txn: &dyn KvTxn, v: &View) -> Result<String> {
    use crate::definitions::ident;
    use crate::schemas::plain;
    let mut forms = std::collections::BTreeMap::new();
    for b in &v.bases {
        let now = columns_now(txn, &b.now)?;
        let renamed = b.cols.iter().any(|c| c.written != c.now);
        // A `*` of the text must go on meaning the columns it meant.
        let widened = now.len() != b.cols.len();
        if renamed || widened {
            let cols: Vec<String> = b
                .cols
                .iter()
                .map(|c| {
                    if c.written == c.now {
                        ident(&c.now)
                    } else {
                        format!("{} AS {}", ident(&c.now), ident(&c.written))
                    }
                })
                .collect();
            let form = format!("(SELECT {} FROM {})", cols.join(", "), ident(&b.now));
            forms.insert(b.written.clone(), (form, true));
        } else if b.written != b.now {
            let same = plain(&b.written) == plain(&b.now);
            forms.insert(b.written.clone(), (ident(&b.now), !same));
        }
    }
    if forms.is_empty() {
        return Ok(v.query.clone());
    }
    let (read, qualified) = crate::parser::relations_read(&v.query)?;
    // `schema.table.` before a column: by the table's name now, where it
    // stands without an alias.
    let told = !qualified.is_empty();
    // (Where it begins and ends, the relation, and in `FROM` whether an
    // alias follows.)
    let mut spans: Vec<(usize, usize, String, Option<bool>)> = (qualified.into_iter())
        .map(|q| (q.schema.start, q.end, q.name, None))
        .collect();
    spans.extend((read.into_iter()).map(|r| (r.start, r.end, r.name, Some(r.aliased))));
    spans.sort_by_key(|s| s.0);
    let mut out = String::with_capacity(v.query.len());
    let mut at = 0;
    for (start, end, name, aliased) in spans {
        let Some((form, alias)) = forms.get(&name) else {
            continue;
        };
        // (A form in parentheses goes by an alias, any other by its name.)
        let nested = form.starts_with('(');
        out.push_str(&v.query[at..start]);
        match aliased {
            None if nested => out.push_str(&ident(plain(&name))),
            _ => out.push_str(form),
        }
        if *alias && aliased == Some(false) && (nested || !told) {
            out.push_str(" AS ");
            out.push_str(&ident(plain(&name)));
        }
        at = end;
    }
    out.push_str(&v.query[at..]);
    Ok(short(&out)?.unwrap_or(out))
}

/// A view's query with its `schema.table.column`s as `table.column`, if it
/// has any and that says the same: if each such name is one table's
/// everywhere in the query, no other table's, alias's, `WITH` query's or
/// column's — an inner `FROM`'s would take it over without a word.
fn short(text: &str) -> Result<Option<String>> {
    use crate::lexer::Token;
    use crate::schemas::plain;
    let (read, qualified) = crate::parser::relations_read(text)?;
    if qualified.is_empty() {
        return Ok(None);
    }
    let tokens = crate::lexer::tokenize_spans(text)?;
    let is = |i: usize, op: &str| matches!(tokens.get(i), Some((Token::Op(o), _)) if *o == op);
    for (i, (token, at)) in tokens.iter().enumerate() {
        let (Token::Word(name) | Token::Quoted(name)) = token else {
            continue;
        };
        let Some(of) = qualified.iter().find(|q| plain(&q.name) == name) else {
            continue;
        };
        // A table's own name, or what stands before a column.
        let known = match read.iter().find(|r| r.end == at.end) {
            Some(r) => r.name == of.name,
            None => match qualified.iter().find(|q| q.end == at.end) {
                Some(q) => q.name == of.name,
                None => is(i + 1, ".") && !(i > 0 && is(i - 1, ".")),
            },
        };
        if !known {
            return Ok(None);
        }
    }
    let mut out = text.to_string();
    for q in qualified.into_iter().rev() {
        out.replace_range(q.schema, "");
    }
    Ok(Some(out))
}

/// The columns relation `name` has now.
pub fn columns_now(txn: &dyn KvTxn, name: &str) -> Result<Vec<String>> {
    if let Some(t) = crate::catalog::get_table(txn, name)? {
        return Ok(t.columns.into_iter().map(|c| c.name).collect());
    }
    if let Some(v) = get(txn, name)? {
        return Ok(v.columns.into_iter().map(|(n, _)| n).collect());
    }
    Ok(crate::foreign::table(txn, name)?
        .map(|t| t.columns.into_iter().map(|c| c.name).collect())
        .unwrap_or_default())
}

/// Whom `v` reads what lies beneath it as: its owner — with the session's
/// settings, which row-level security reads — or, `security_invoker`, the
/// one who reads (`None`).
pub fn reader(txn: &dyn KvTxn, v: &View) -> Result<Option<std::sync::Arc<crate::access::Who>>> {
    if v.invoker {
        return Ok(None);
    }
    let now = crate::access::current();
    let superuser = v.owner == crate::access::SYSTEM_USER
        || crate::roles::get(txn, &v.owner)?.is_some_and(|r| r.superuser);
    Ok(Some(std::sync::Arc::new(crate::access::Who {
        session_user: v.owner.clone(),
        user: v.owner.clone(),
        superuser,
        settings: now.settings.clone(),
        claims: now.claims.clone(),
        context: now.context.clone(),
        reach: now.reach,
        ..crate::access::Who::system()
    })))
}

/// `CREATE [OR REPLACE] VIEW`.
pub fn create(
    txn: &mut dyn KvTxn,
    reg: &crate::ext::Registry,
    v: &crate::ast::CreateView,
) -> Result<()> {
    let taken = || Error::duplicate_table(format!("relation \"{}\" already exists", v.name));
    let old = get(&*txn, &v.name)?;
    if old.is_some() && !v.or_replace {
        return Err(taken());
    }
    if old.is_none() && crate::schemas::is_relation(&*txn, &v.name)? {
        return Err(if v.or_replace {
            Error::wrong_object_type(format!("\"{}\" is not a view", v.name))
        } else {
            taken()
        });
    }
    crate::schemas::holds_new(&*txn, &v.name)?;
    if !v.query.locking.is_empty() {
        return Err(Error::feature("a locking clause in a view's query")
            .with_hint("SELECT … FROM the view … FOR UPDATE holds what it reads."));
    }
    let bind = |txn: &dyn KvTxn, q: &crate::ast::Query| {
        crate::binder::Binder::new(txn, reg).checked().view_made(q)
    };
    let (mut bound, mut bases) = bind(&*txn, &v.query)?;
    // `schema.table.column` would name the schema of today: `table.column`
    // says the same by the name `FROM` gives it, where that is one table's.
    let text = match short(&v.text)? {
        None => v.text.clone(),
        Some(text) => {
            let crate::ast::Statement::Query(q) = crate::parser::parse_one(&text)? else {
                return Err(Error::internal("a view's query"));
            };
            (bound, bases) = bind(&*txn, &q)?;
            text
        }
    };
    let mut columns: Vec<(String, DataType)> = Vec::new();
    for c in bound.scope.cols.into_iter().filter(|c| !c.hidden) {
        let name = v.columns.get(columns.len()).cloned().unwrap_or(c.name);
        if c.ty == Some(DataType::Record) {
            return Err(Error::invalid_table_definition(format!(
                "column \"{name}\" has pseudo-type record"
            )));
        }
        if columns.iter().any(|(n, _)| *n == name) {
            return Err(Error::duplicate_column(format!(
                "column \"{name}\" specified more than once"
            )));
        }
        columns.push((name, c.ty.unwrap_or(DataType::Text)));
    }
    if v.columns.len() > columns.len() {
        return Err(Error::syntax(
            "CREATE VIEW specifies more column names than columns",
        ));
    }
    let new = old.is_none();
    let mut view = View {
        name: v.name.clone(),
        columns,
        query: text,
        owner: crate::access::current().user.clone(),
        invoker: false,
        barrier: false,
        check: None,
        comment: None,
        bases,
    };
    if let Some(old) = old {
        replaces(&old.columns, &view.columns)?;
        view.owner = old.owner;
        view.comment = old.comment;
    }
    set_options(&mut view, &v.options)?;
    view.check = v.check.or(view.check);
    keep(txn, &view)?;
    checkable(&*txn, reg, &view)?;
    if new {
        crate::privileges::on_create_table(txn, &view.name, &view.owner)?;
    }
    Ok(())
}

/// `0A000` if `v` has a `CHECK OPTION` and no write can go through it.
fn checkable(txn: &dyn KvTxn, reg: &crate::ext::Registry, v: &View) -> Result<()> {
    if v.check.is_none() || crate::binder::view_write::updatable(txn, reg, v)? {
        return Ok(());
    }
    Err(
        Error::feature("WITH CHECK OPTION is supported only on automatically updatable views")
            .with_hint("One table, or one such view, in FROM, plain columns and WHERE."),
    )
}

/// `ALTER VIEW [IF EXISTS] name change`.
pub fn alter(
    txn: &mut dyn KvTxn,
    reg: &crate::ext::Registry,
    name: &str,
    if_exists: bool,
    change: &crate::ast::ViewChange,
) -> Result<()> {
    use crate::ast::ViewChange;
    if if_exists && !crate::schemas::is_relation(&*txn, name)? {
        return Ok(());
    }
    let mut v = existing(&*txn, name)?;
    let moved = |txn: &mut dyn KvTxn, v: View, to: &str| {
        if crate::schemas::is_relation(&*txn, to)? {
            return Err(Error::duplicate_table(format!(
                "relation \"{to}\" already exists"
            )));
        }
        crate::schemas::holds_new(&*txn, to)?;
        texts_follow(txn, |q| crate::alter::rename_table_in(q, name, to))?;
        rename(txn, v, to)?;
        crate::routine_uses::relation_renamed(txn, reg, name, to)
    };
    match change {
        ViewChange::Rename(to) => moved(txn, v, to),
        ViewChange::SetSchema(s) => {
            let to = crate::schemas::qualified(s, crate::schemas::plain(name));
            if to == name {
                return Ok(());
            }
            moved(txn, v, &to)
        }
        ViewChange::Owner(to) => {
            let to = to.as_deref().unwrap_or(crate::schemas::SELF);
            let to = crate::schemas::may_be_owner(&*txn, to)?;
            crate::privileges::new_owner(txn, crate::privileges::Kind::Table, name, &v.owner, &to)?;
            v.owner = to;
            put(txn, &v)
        }
        ViewChange::RenameColumn { from, to } => {
            if v.columns.iter().any(|(n, _)| n == to) {
                return Err(Error::duplicate_column(format!(
                    "column \"{to}\" of relation \"{name}\" already exists"
                )));
            }
            let Some(c) = v.columns.iter_mut().find(|(n, _)| n == from) else {
                return Err(Error::undefined_column(format!(
                    "column \"{from}\" does not exist"
                )));
            };
            c.0 = to.clone();
            put(txn, &v)?;
            texts_follow(txn, |q| crate::alter::rename_column_in(q, name, from, to))?;
            column_renamed(txn, name, from, Some(to))?;
            crate::routine_uses::column_renamed(txn, reg, name, from, to)?;
            crate::privileges::rename_column(txn, name, from, Some(to))
        }
        ViewChange::Set(options) => {
            set_options(&mut v, options)?;
            put(txn, &v)?;
            checkable(&*txn, reg, &v)
        }
        ViewChange::Reset(options) => {
            for o in options {
                match o.as_str() {
                    "security_invoker" => v.invoker = false,
                    "security_barrier" => v.barrier = false,
                    "check_option" => v.check = None,
                    _ => set_options(&mut v, &[(o.clone(), String::new())])?,
                }
            }
            put(txn, &v)
        }
    }
}

/// The materialized views' queries, which keep names as written, through
/// `f`.
fn texts_follow(txn: &mut dyn KvTxn, f: impl Fn(&str) -> Result<String>) -> Result<()> {
    for mut t in crate::catalog::tables(&*txn)? {
        let Some(m) = &mut t.materialized else {
            continue;
        };
        let new = f(&m.query)?;
        if new != m.query {
            m.query = new;
            crate::catalog::update_table(txn, &t)?;
        }
    }
    Ok(())
}

/// The views that cannot be read: what a text of theirs names is gone.
pub fn broken(txn: &dyn KvTxn, reg: &crate::ext::Registry) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for v in all_validated(txn)? {
        let read = format!("SELECT * FROM {}", crate::definitions::ident(&v.name));
        let bound = match crate::parser::parse_one(&read)? {
            crate::ast::Statement::Query(q) => crate::binder::Binder::new(txn, reg).query(&q),
            _ => continue,
        };
        if bound.is_err() {
            out.push(v.name);
        }
    }
    Ok(out)
}
