// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What calls a stored routine, and what a routine is made of (PLAN.md
//! §M30 A8): the views, defaults, checks, generated columns, indexes,
//! policies, domains and other routines whose text calls it — found by
//! binding each text that names it, so of several of one name the one
//! meant is found — and the relations and types a routine names.
//!
//! A body given as a string is looked up as it runs, and holds nothing
//! (as in PostgreSQL); one of SQL itself (`RETURN e`, `BEGIN ATOMIC`)
//! does.  Its text is kept with every name qualified.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::ast::Generated;
use crate::binder::Binder;
use crate::catalog::Table;
use crate::definitions::ident;
use crate::error::{Error, Result};
use crate::ext::Registry;
use crate::lexer::{Token, tokenize_spans};
use crate::parser::{parse_expr, parse_one};
use crate::routines::{self, Routine, RoutineKind};
use crate::schemas::{self, shown};
use crate::types::DataType;

thread_local! {
    /// The routines called by what is bound now, while someone asks.
    static CALLED: RefCell<Option<BTreeSet<String>>> = const { RefCell::new(None) };
}

/// A call of `r` was bound.
pub(crate) fn note(r: &Routine) {
    CALLED.with(|c| {
        if let Some(c) = &mut *c.borrow_mut() {
            c.insert(r.object());
        }
    });
}

/// Runs `f`, its calls noted by no one.
pub(crate) fn unnoted<T>(f: impl FnOnce() -> T) -> T {
    struct Back(Option<BTreeSet<String>>);
    impl Drop for Back {
        fn drop(&mut self) {
            CALLED.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _back = Back(CALLED.with(|c| c.replace(None)));
    f()
}

/// The routines `f` binds calls of (their objects), if it binds.
fn called(f: impl FnOnce() -> Result<()>) -> Option<BTreeSet<String>> {
    let outer = CALLED.with(|c| c.replace(Some(BTreeSet::new())));
    // (Whoever asks: what is kept was checked as it was made.)
    let who = Arc::new(crate::access::Who::system());
    let r = crate::access::with_who(&who, f);
    let got = CALLED.with(|c| c.replace(outer)).unwrap_or_default();
    r.ok().map(|()| got)
}

/// Something that keeps an expression or a query.
#[derive(Clone, Debug)]
pub enum User {
    /// A view.
    View(String),
    /// A materialized view.
    Materialized(String),
    /// The default of a table's column.
    Default(String, String),
    /// A table's check.
    Check(String, String),
    /// A table's generated column.
    Generated(String, String),
    /// An index.
    Index(String),
    /// A policy of a table.
    Policy(String, String),
    /// A trigger of a table or a view.
    Trigger(String, String),
    /// An event trigger.
    EventTrigger(String),
    /// A domain's default.
    DomainDefault(String),
    /// A domain's check.
    DomainCheck(String, String),
    /// A type's ordering.
    Ordering(String, String),
    /// What a table does with a device's write that conflicts
    /// ([`crate::sync`]).
    SyncRule(String),
    /// A routine: its body, or an argument's default.
    Routine(Arc<Routine>),
}

impl User {
    /// What it is, for `2BP01`.
    pub fn shown(&self) -> String {
        match self {
            User::View(v) => format!("view {}", shown(v)),
            User::Materialized(v) => format!("materialized view {}", shown(v)),
            User::Default(t, c) => format!("default value of column {c} of table {}", shown(t)),
            User::Check(t, c) => format!("constraint {c} on table {}", shown(t)),
            User::Generated(t, c) => format!("column {c} of table {}", shown(t)),
            User::Index(i) => format!("index {}", shown(i)),
            User::Policy(t, p) => format!("policy {p} on table {}", shown(t)),
            User::Trigger(t, g) => format!("trigger {g} on {}", shown(t)),
            User::EventTrigger(g) => format!("event trigger {g}"),
            User::DomainDefault(d) => format!("default value of domain {}", shown(d)),
            User::DomainCheck(d, c) => format!("constraint {c} of domain {}", shown(d)),
            User::Ordering(t, o) => format!("ordering {o} of type {}", shown(t)),
            User::SyncRule(t) => format!("sync_conflict of table {}", shown(t)),
            User::Routine(r) => format!("{} {}", r.kind.word(), r.signature()),
        }
    }

    /// The statement that takes the use away (`CASCADE`).
    pub fn dropped(&self) -> String {
        match self {
            User::View(v) => format!("DROP VIEW IF EXISTS {} CASCADE", ident(v)),
            User::Materialized(v) => {
                format!("DROP MATERIALIZED VIEW IF EXISTS {} CASCADE", ident(v))
            }
            User::Default(t, c) => {
                format!(
                    "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT",
                    ident(t),
                    ident(c)
                )
            }
            User::Check(t, c) => {
                format!("ALTER TABLE {} DROP CONSTRAINT {}", ident(t), ident(c))
            }
            User::Generated(t, c) => {
                format!("ALTER TABLE {} DROP COLUMN {} CASCADE", ident(t), ident(c))
            }
            User::Index(i) => format!("DROP INDEX IF EXISTS {}", ident(i)),
            User::Policy(t, p) => format!("DROP POLICY IF EXISTS {} ON {}", ident(p), ident(t)),
            User::Trigger(t, g) => {
                format!("DROP TRIGGER IF EXISTS {} ON {}", ident(g), ident(t))
            }
            User::EventTrigger(g) => format!("DROP EVENT TRIGGER IF EXISTS {}", ident(g)),
            User::DomainDefault(d) => format!("ALTER DOMAIN {} DROP DEFAULT", ident(d)),
            User::DomainCheck(d, c) => {
                format!("ALTER DOMAIN {} DROP CONSTRAINT {}", ident(d), ident(c))
            }
            User::Ordering(t, o) => format!("ALTER TYPE {} DROP ORDERING {}", ident(t), ident(o)),
            User::SyncRule(t) => {
                format!(
                    "ALTER TABLE {} SET (sync_conflict = 'server_wins')",
                    ident(t)
                )
            }
            User::Routine(r) => format!("DROP ROUTINE IF EXISTS {} CASCADE", r.identity()),
        }
    }
}

fn name_of(t: &Token) -> Option<&str> {
    match t {
        Token::Word(w) | Token::Quoted(w) => Some(w),
        _ => None,
    }
}

/// Where `sql` calls something of the engine's name `name`: `f(`, with its
/// schema or, of `public`, without.
fn calls_at(sql: &str, name: &str) -> Vec<Range<usize>> {
    let Ok(toks) = tokenize_spans(sql) else {
        return Vec::new();
    };
    let (schema, plain) = schemas::split(name);
    let mut out = Vec::new();
    for i in 0..toks.len() {
        if name_of(&toks[i].0) != Some(plain)
            || !matches!(toks.get(i + 1).map(|t| &t.0), Some(Token::Op("(")))
        {
            continue;
        }
        let dotted = i >= 2 && matches!(toks[i - 1].0, Token::Op("."));
        if dotted && name_of(&toks[i - 2].0) == Some(schema) {
            out.push(toks[i - 2].1.start..toks[i].1.end);
        } else if !dotted && schema == schemas::PUBLIC {
            out.push(toks[i].1.clone());
        }
    }
    out
}

/// Whether `sql` calls something of the engine's name `name`.
pub fn calls(sql: &str, name: &str) -> bool {
    !calls_at(sql, name).is_empty()
}

fn renamed(sql: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for r in calls_at(sql, from) {
        out.push_str(&sql[at..r.start]);
        out.push_str(&ident(to));
        at = r.end;
    }
    out.push_str(&sql[at..]);
    out
}

/// What `sql` binds as.
#[derive(Clone, Copy)]
enum Over<'a> {
    Query,
    Nothing,
    Row(&'a Table),
    Value(DataType),
    When(&'a crate::triggers::Trigger),
    Body(&'a Routine),
}

/// Every text the catalog keeps, with what keeps it, through `f`: one
/// that gives another text changes it.
fn each(
    txn: &mut dyn KvTxn,
    f: &mut dyn FnMut(&dyn KvTxn, User, &str, Over<'_>) -> Result<Option<String>>,
) -> Result<()> {
    for mut v in crate::views::all(&*txn)? {
        if let Some(new) = f(&*txn, User::View(v.name.clone()), &v.query, Over::Query)? {
            v.query = new;
            crate::views::put(txn, &v)?;
        }
    }
    for t in crate::catalog::tables(&*txn)? {
        let mut new = t.clone();
        let name = || t.name.clone();
        if let (Some(m), Some(n)) = (&t.materialized, &mut new.materialized)
            && let Some(q) = f(&*txn, User::Materialized(name()), &m.query, Over::Query)?
        {
            n.query = q;
        }
        for (c, n) in t.columns.iter().zip(&mut new.columns) {
            if let Some(d) = &c.default {
                let user = User::Default(name(), c.name.clone());
                if let Some(d) = f(&*txn, user, d, Over::Nothing)? {
                    n.default = Some(d);
                }
            }
            if let (Some(g), Some(n)) = (&c.generated, &mut n.generated) {
                let user = User::Generated(name(), c.name.clone());
                if let Some(e) = f(&*txn, user, g.expr(), Over::Row(&t))? {
                    match n {
                        Generated::Stored(s) => *s = e,
                        Generated::Embedding { source, .. } => *source = e,
                    }
                }
            }
        }
        for ((c, text), (_, n)) in t.checks.iter().zip(&mut new.checks) {
            let user = User::Check(name(), c.clone());
            if let Some(e) = f(&*txn, user, text, Over::Row(&t))? {
                *n = e;
            }
        }
        for (ix, n) in t.indexes.iter().zip(&mut new.indexes) {
            let user = || User::Index(ix.name.clone());
            for (e, n) in ix.exprs.iter().zip(&mut n.exprs) {
                if let (Some(e), Some(n)) = (e, n)
                    && let Some(s) = f(&*txn, user(), &e.sql, Over::Row(&t))?
                {
                    n.sql = s;
                }
            }
            if let (Some(p), Some(n)) = (&ix.predicate, &mut n.predicate)
                && let Some(s) = f(&*txn, user(), &p.sql, Over::Row(&t))?
            {
                n.sql = s;
            }
        }
        if new != t {
            crate::catalog::update_table(txn, &new)?;
        }
    }
    for p in crate::policies::all(&*txn)? {
        let Some(t) = crate::catalog::get_table(&*txn, &p.table)? else {
            continue;
        };
        let mut new = p.clone();
        let user = || User::Policy(p.table.clone(), p.name.clone());
        for (e, n) in [(&p.using, &mut new.using), (&p.check, &mut new.check)] {
            if let Some(e) = e
                && let Some(s) = f(&*txn, user(), e, Over::Row(&t))?
            {
                *n = Some(s);
            }
        }
        if new != p {
            crate::policies::put(txn, &new)?;
        }
    }
    for g in crate::triggers::all(&*txn)? {
        let user = User::Trigger(g.table.clone(), g.name.clone());
        if let Some(w) = &g.when
            && let Some(s) = f(&*txn, user, w, Over::When(&g))?
        {
            let when = Some(s);
            crate::triggers::put(txn, &crate::triggers::Trigger { when, ..g.clone() })?;
        }
    }
    for d in crate::usertypes::all(&*txn)? {
        let mut new = d.clone();
        if let Some(e) = &d.domain.default
            && let Some(s) = f(&*txn, User::DomainDefault(d.name.clone()), e, Over::Nothing)?
        {
            new.domain.default = Some(s);
        }
        for (c, n) in d.domain.checks.iter().zip(&mut new.domain.checks) {
            let user = User::DomainCheck(d.name.clone(), c.name.clone());
            if let Some(s) = f(&*txn, user, &c.text, Over::Value(d.domain.ty))? {
                n.text = s;
            }
        }
        if new.domain != d.domain {
            crate::usertypes::put(txn, &new)?;
        }
    }
    for r in routines::all(&*txn)? {
        let mut new = r.clone();
        let user = User::Routine(Arc::new(r.clone()));
        if r.atomic
            && let Some(s) = f(&*txn, user.clone(), &r.body, Over::Body(&r))?
        {
            new.body = s;
        }
        for (a, n) in r.args.iter().zip(&mut new.args) {
            if let Some(d) = &a.default
                && let Some(s) = f(&*txn, user.clone(), d, Over::Nothing)?
            {
                n.default = Some(s);
            }
        }
        if new != r {
            routines::put(txn, &new)?;
        }
    }
    Ok(())
}

/// The routines a kept text calls (`None`: it does not bind).
fn bound(txn: &dyn KvTxn, reg: &Registry, text: &str, over: Over<'_>) -> Option<BTreeSet<String>> {
    called(|| {
        let mut b = Binder::new(txn, reg);
        match over {
            Over::Query => {
                b.query(&crate::parser::parse_view(text)?.0)?;
            }
            Over::Nothing => {
                b.expr(&parse_expr(text)?, &Default::default())?;
            }
            Over::Row(t) => {
                b.expr(&parse_expr(text)?, &crate::dml::table_scope(t))?;
            }
            Over::Value(ty) => {
                crate::usertypes::condition(txn, reg, ty, text)?;
            }
            Over::When(g) => {
                let columns = crate::triggers::columns_of(txn, &g.table)?;
                crate::triggers::when(txn, reg, g, &columns, text)?;
            }
            Over::Body(r) => routines::bind_body(txn, reg, r)?,
        }
        Ok(())
    })
}

/// What calls routine `r`, itself left out.
pub fn users(txn: &mut dyn KvTxn, reg: &Registry, r: &Routine) -> Result<Vec<User>> {
    let object = r.object();
    let mut out: Vec<User> = Vec::new();
    each(txn, &mut |txn, user, text, over| {
        if matches!(&user, User::Routine(o) if o.object() == object) || !calls(text, &r.name) {
            return Ok(None);
        }
        // (One that no longer binds may mean it.)
        if bound(txn, reg, text, over).is_none_or(|c| c.contains(&object)) {
            out.push(user);
        }
        Ok(None)
    })?;
    for o in crate::catalog::orderings(&*txn)? {
        if calls(&o.mapping, &r.name) {
            out.push(User::Ordering(o.type_name, o.name));
        }
    }
    for t in crate::catalog::tables(&*txn)? {
        if crate::sync::calls(&t, r) {
            out.push(User::SyncRule(t.name));
        }
    }
    for g in crate::triggers::all(&*txn)? {
        if g.function == object {
            out.push(User::Trigger(g.table, g.name));
        }
    }
    for g in crate::triggers::events::all(&*txn)?.iter() {
        if g.function == object {
            out.push(User::EventTrigger(g.name.clone()));
        }
    }
    // (An index of two expressions, a policy of both kinds, is one.)
    out.dedup_by_key(|u| u.dropped());
    Ok(out)
}

/// Routine `r` is called `to` now, or will be: the texts that call it
/// follow.  One that calls another of its name too is `2BP01`.
pub fn rename(txn: &mut dyn KvTxn, reg: &Registry, r: &Routine, to: &str) -> Result<()> {
    let object = r.object();
    let refuse = |what: String| {
        Error::dependent_objects(format!(
            "cannot rename {} {} because {what} calls it",
            r.kind.word(),
            r.signature()
        ))
    };
    for o in crate::catalog::orderings(&*txn)? {
        if calls(&o.mapping, &r.name) {
            return Err(refuse(User::Ordering(o.type_name, o.name).shown()));
        }
    }
    each(txn, &mut |txn, user, text, over| {
        if !calls(text, &r.name) {
            return Ok(None);
        }
        let Some(called) = bound(txn, reg, text, over) else {
            return Err(refuse(user.shown()));
        };
        if !called.contains(&object) {
            return Ok(None);
        }
        let of_name = format!("{}\u{2}", r.name);
        if called.iter().filter(|o| o.starts_with(&of_name)).count() > 1 {
            return Err(refuse(format!(
                "{} (which calls another of the name)",
                user.shown()
            )));
        }
        Ok(Some(renamed(text, &r.name, to)))
    })?;
    for mut t in crate::catalog::tables(&*txn)? {
        if crate::sync::calls(&t, r) {
            t.sync_conflict = Some(crate::sync::rule_calling(to));
            crate::catalog::update_table(txn, &t)?;
        }
    }
    Ok(())
}

/// The text of a body of SQL itself with every name in it qualified, so
/// that what it names is found by its text alone.
pub fn qualified(txn: &dyn KvTxn, reg: &Registry, body: &str) -> Result<String> {
    Ok(schemas::resolve(txn, reg, body, schemas::PUBLIC)?.unwrap_or_else(|| body.to_string()))
}

/// Whether the text of a body names relation `name`, with its schema.
fn names(sql: &str, name: &str) -> bool {
    let (schema, plain) = schemas::split(name);
    let Ok(toks) = tokenize_spans(sql) else {
        return true;
    };
    (2..toks.len()).any(|i| {
        name_of(&toks[i].0) == Some(plain)
            && matches!(toks[i - 1].0, Token::Op("."))
            && name_of(&toks[i - 2].0) == Some(schema)
            && !(i >= 3 && matches!(toks[i - 3].0, Token::Op(".")))
    })
}

/// The routines that hold relation `name` (with `column`, that column of
/// it): that return its rows, or whose body of SQL reads or writes it.
pub fn of_relation(txn: &dyn KvTxn, name: &str, column: Option<&str>) -> Result<Vec<Arc<Routine>>> {
    Ok(routines::all(txn)?
        .into_iter()
        .filter(|r| {
            let body = r.atomic && names(&r.body, name);
            match column {
                None => body || r.row_of.as_deref() == Some(name),
                Some(c) => body && crate::alter::names_column(&r.body, name, c),
            }
        })
        .map(Arc::new)
        .collect())
}

/// Relation `from` is `to` now.
pub fn relation_renamed(txn: &mut dyn KvTxn, reg: &Registry, from: &str, to: &str) -> Result<()> {
    for r in of_relation(&*txn, from, None)? {
        let mut new = Routine::clone(&r);
        if r.atomic {
            let text = crate::alter::rename_table_in(&r.body, from, to)?;
            new.body = qualified(&*txn, reg, &text)?;
        }
        if new.row_of.as_deref() == Some(from) {
            new.row_of = Some(to.to_string());
        }
        routines::put(txn, &new)?;
    }
    Ok(())
}

/// Column `from` of `relation` is `to` now: a body that cannot follow is
/// `2BP01`.
pub fn column_renamed(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    relation: &str,
    from: &str,
    to: &str,
) -> Result<()> {
    for r in of_relation(&*txn, relation, Some(from))? {
        let mut new = Routine::clone(&r);
        new.body = crate::alter::rename_column_in(&r.body, relation, from, to)?;
        routines::put(txn, &new)?;
        if called(|| routines::bind_body(&*txn, reg, &new)).is_none() {
            return Err(Error::dependent_objects(format!(
                "cannot rename column {from} of table {} because {} {} names it",
                shown(relation),
                r.kind.word(),
                r.signature()
            )));
        }
    }
    Ok(())
}

/// Whether `ty` (`domain`, if it is of one) is type `name`.
fn is_type(ty: DataType, domain: Option<&String>, name: &str) -> bool {
    match domain {
        Some(d) => d == name,
        None => crate::usertypes::is_of(ty, name),
    }
}

/// The routines that take, return or name type `name`.
pub fn of_type(txn: &dyn KvTxn, name: &str) -> Result<Vec<Arc<Routine>>> {
    Ok(routines::all(txn)?
        .into_iter()
        .filter(|r| {
            r.args
                .iter()
                .any(|a| is_type(a.ty, a.domain.as_ref(), name))
                || r.returns
                    .is_some_and(|t| is_type(t, r.domain.as_ref(), name))
                || (r.atomic && crate::alter::names_type(&r.body, name))
        })
        .map(Arc::new)
        .collect())
}

/// Type `from` is `to` now (no text names it: those are refused).
pub fn type_renamed(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut r in routines::all(&*txn)? {
        let old = r.clone();
        let follow = |ty: &mut DataType, domain: &mut Option<String>| {
            if domain.as_deref() == Some(from) {
                *domain = Some(to.to_string());
            }
            *ty = crate::usertypes::called(*ty, from, to);
        };
        for a in &mut r.args {
            follow(&mut a.ty, &mut a.domain);
        }
        if let Some(t) = &mut r.returns {
            follow(t, &mut r.domain);
        }
        if r != old {
            routines::put(txn, &r)?;
        }
    }
    Ok(())
}

/// The routines owned by `role`, for `DROP ROLE`.
pub fn owned_by(txn: &dyn KvTxn, role: &str) -> Result<Vec<String>> {
    let events = crate::triggers::events::all(txn)?;
    Ok(routines::all(txn)?
        .into_iter()
        .filter(|r| r.owner == role)
        .map(|r| format!("{} {}", r.kind.word(), r.signature()))
        .chain(
            (events.iter())
                .filter(|g| g.owner == role)
                .map(|g| format!("event trigger {}", g.name)),
        )
        .collect())
}

/// Routines of `from` become `to`'s (a renamed role).
pub fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut r in routines::all(&*txn)? {
        if r.owner == from {
            r.owner = to.to_string();
            routines::put(txn, &r)?;
        }
    }
    crate::triggers::events::rename_owner(txn, from, to)
}

// ------------------------------------------------------------------ as SQL

/// ` SET name = value`, as a routine's and a schedule's definition has it.
pub(crate) fn setting_sql(k: &str, v: &str) -> String {
    let name: Vec<String> = k.split('.').map(ident).collect();
    let value = match k == schemas::SEARCH_PATH {
        true => schemas::path_text(&schemas::path_names(v)),
        false => crate::definitions::literal(v),
    };
    format!(" SET {} = {value}", name.join("."))
}

/// `s` between dollar signs, their tag one it has not.
fn dollars(s: &str) -> String {
    let mut tag = String::new();
    let mut n = 0;
    while s.contains(&format!("${tag}$")) || s.ends_with('$') && tag.is_empty() {
        n += 1;
        tag = format!("body{n}");
    }
    format!("${tag}${s}${tag}$")
}

/// A type as a statement writes it.
pub fn type_sql(ty: DataType, domain: Option<&String>) -> String {
    match domain {
        Some(d) => ident(d),
        None => crate::ncatalog::type_with(ty, None, None),
    }
}

impl Routine {
    /// `name(type, …)`, as a statement names it.
    pub fn identity(&self) -> String {
        let types: Vec<String> = self
            .given()
            .map(|a| type_sql(a.ty, a.domain.as_ref()))
            .collect();
        format!("{}({})", ident(&self.name), types.join(", "))
    }

    /// Its arguments, as `CREATE` has them.
    pub fn arguments(&self, defaults: bool) -> String {
        use crate::routines::Mode;
        let args = self.args.iter().filter(|a| a.mode != Mode::Table);
        args.map(|a| {
            let mut s = match a.mode {
                Mode::Out => "OUT ",
                Mode::InOut => "INOUT ",
                Mode::Variadic => "VARIADIC ",
                Mode::In | Mode::Table => "",
            }
            .to_string();
            if let Some(n) = &a.name {
                s.push_str(&ident(n));
                s.push(' ');
            }
            s.push_str(&type_sql(a.ty, a.domain.as_ref()));
            if let Some(d) = a.default.as_ref().filter(|_| defaults) {
                s.push_str(" DEFAULT ");
                s.push_str(d);
            }
            s
        })
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// What it returns, as `CREATE` has it (a procedure: nothing).
    pub fn result(&self) -> Option<String> {
        use crate::routines::Mode;
        if self.kind == RoutineKind::Procedure {
            return None;
        }
        if let Some(f) = self.fires {
            return Some(f.word().to_string());
        }
        let table: Vec<String> = self
            .args
            .iter()
            .filter(|a| a.mode == Mode::Table)
            .map(|a| {
                format!(
                    "{} {}",
                    ident(a.name.as_deref().unwrap_or_default()),
                    type_sql(a.ty, a.domain.as_ref())
                )
            })
            .collect();
        if !table.is_empty() {
            return Some(format!("TABLE({})", table.join(", ")));
        }
        let one = match (&self.row_of, self.returns) {
            (Some(t), _) => ident(t),
            (None, None) => "void".to_string(),
            (None, Some(DataType::Record)) => "record".to_string(),
            (None, Some(t)) => type_sql(t, self.domain.as_ref()),
        };
        Some(if self.set {
            format!("SETOF {one}")
        } else {
            one
        })
    }

    /// The statement that makes it.
    pub fn definition(&self) -> String {
        use crate::ext::Volatility;
        let mut s = format!(
            "CREATE {} {}({})",
            self.kind.word().to_uppercase(),
            ident(&self.name),
            self.arguments(true)
        );
        if let Some(r) = self.result() {
            s.push_str(" RETURNS ");
            s.push_str(&r);
        }
        s.push_str(" LANGUAGE ");
        s.push_str(&ident(&self.language));
        match self.volatility {
            Volatility::Volatile => {}
            Volatility::Stable => s.push_str(" STABLE"),
            Volatility::Immutable => s.push_str(" IMMUTABLE"),
        }
        if self.strict {
            s.push_str(" STRICT");
        }
        if self.definer {
            s.push_str(" SECURITY DEFINER");
        }
        if self.reach != Default::default() {
            s.push_str(" REACH ");
            s.push_str(self.reach.word());
        }
        for (k, v) in &self.settings {
            s.push_str(&setting_sql(k, v));
        }
        if self.atomic {
            s.push_str(&format!(" BEGIN ATOMIC {}; END", self.body));
        } else {
            s.push_str(" AS ");
            s.push_str(&dollars(&self.body));
        }
        s
    }
}

/// Runs the statement that takes `user`'s use away.
pub fn statement(user: &User) -> Result<crate::ast::Statement> {
    parse_one(&user.dropped())
}
