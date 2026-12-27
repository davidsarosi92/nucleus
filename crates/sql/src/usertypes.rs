// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The database's own types beside its enums (PLAN.md §M30 A6): domains
//! (`CREATE DOMAIN`), kept in its catalog under `00 2D <name>`.
//!
//! **A domain** is a type under a name with a default and conditions.  Its
//! values are its base type's: an expression of a domain has the base
//! type, and the domain is known where it matters — a column keeps its
//! name ([`crate::catalog::Column::domain`]), and what is written there or
//! cast to it is held to the conditions ([`Held`]) of the domain and of
//! those it is made over.  A table's writer binds them beside the table's
//! own `CHECK`s, so every way a row is written obeys them.

use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::binder::{Binder, Scope, ScopeCol};
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::expr::{Ctx, Expr};
use crate::ext::{ArgInfo, CallContext, FnRef, Registry, ScalarFunction, Signature, Volatility};
use crate::types::{DataType, Value};

/// Type definitions: `00 2D <engine name>`.
const PREFIX: &[u8] = &[0x00, 0x2D];
/// The version of a type's record.
const VERSION: u8 = 1;
/// The kinds of type a record may be.
const DOMAIN: u8 = 1;

/// A condition of a domain.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    /// Its name.
    pub name: String,
    /// The condition over `VALUE`, as written.
    pub text: String,
    /// Whether the values there before it are known to hold it (`false`:
    /// `NOT VALID`).
    pub validated: bool,
}

/// A domain.
#[derive(Clone, Debug, PartialEq)]
pub struct Domain {
    /// The base type, a built-in, registered or enum type.
    pub ty: DataType,
    /// The base type's modifiers, as a column's.
    pub max_len: Option<u32>,
    /// See [`crate::catalog::Column::numeric`].
    pub numeric: Option<(u32, u32)>,
    /// The domain it is made over, if one.
    pub over: Option<String>,
    /// `NOT NULL`.
    pub not_null: bool,
    /// `DEFAULT`, for a column that has none.
    pub default: Option<String>,
    /// Its own conditions.
    pub checks: Vec<Check>,
}

/// A type of the database's.
#[derive(Clone, Debug, PartialEq)]
pub struct UserType {
    /// The engine's name.
    pub name: String,
    /// Its owner.
    pub owner: String,
    /// `COMMENT ON`.
    pub comment: Option<String>,
    /// What it is.
    pub domain: Domain,
}

fn key(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes()].concat()
}

fn decode(name: &str, b: &[u8]) -> Result<UserType> {
    let mut r = Reader::new(b);
    let (version, kind) = (r.u8()?, r.u8()?);
    if version != VERSION || kind != DOMAIN {
        return Err(Error::internal(format!(
            "type \"{name}\" is of a newer version ({version}, {kind}) than this program reads"
        )));
    }
    let owner = r.str()?;
    let comment = r.opt_str()?;
    let ty = crate::catalog::read_type(&mut r)?;
    let max_len = match r.u32()? {
        0 => None,
        n => Some(n - 1),
    };
    let numeric = match (r.u32()?, r.u32()?) {
        (0, _) => None,
        (p, s) => Some((p - 1, s)),
    };
    let over = r.opt_str()?;
    let not_null = r.u8()? == 1;
    let default = r.opt_str()?;
    let checks = (0..r.u32()?)
        .map(|_| {
            Ok(Check {
                name: r.str()?,
                text: r.str()?,
                validated: r.u8()? == 1,
            })
        })
        .collect::<Result<_>>()?;
    Ok(UserType {
        name: name.to_string(),
        owner,
        comment,
        domain: Domain {
            ty,
            max_len,
            numeric,
            over,
            not_null,
            default,
            checks,
        },
    })
}

pub(crate) fn put(txn: &mut dyn KvTxn, t: &UserType) -> Result<()> {
    txn.sql_objects()?;
    let d = &t.domain;
    let mut w = Writer::default();
    w.u8(VERSION).u8(DOMAIN).str(&t.owner);
    w.opt_str(t.comment.as_deref());
    crate::catalog::write_type(&mut w, d.ty);
    let (p, s) = d.numeric.map_or((0, 0), |(p, s)| (p + 1, s));
    w.u32(d.max_len.map_or(0, |n| n + 1)).u32(p).u32(s);
    w.opt_str(d.over.as_deref()).u8(u8::from(d.not_null));
    w.opt_str(d.default.as_deref()).u32(d.checks.len() as u32);
    for c in &d.checks {
        w.str(&c.name).str(&c.text).u8(u8::from(c.validated));
    }
    txn.put(&key(&t.name), &w.0)?;
    Ok(())
}

/// The type called `name`, if the database has it (an enum is
/// [`crate::enums::get`]'s).
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<UserType>> {
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Type, name, || {
        txn.get(&key(name))?.map(|b| decode(name, &b)).transpose()
    })
}

/// Every one, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<UserType>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .into_iter()
        .map(|(k, v)| decode(&String::from_utf8_lossy(&k[PREFIX.len()..]), &v))
        .collect()
}

/// Whether the database has a type of its own called `name`, an enum
/// included.
pub fn is_type(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    Ok(get(txn, name)?.is_some()
        || crate::enums::get(txn, name)?.is_some()
        || crate::composites::get(txn, name)?.is_some())
}

/// A type's owner (`None`: no such type, or an enum made before roles).
pub fn owner(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    Ok(match get(txn, name)? {
        Some(t) => Some(t.owner),
        None => match crate::composites::get(txn, name)? {
            Some(t) => Some(t.owner.clone()),
            None => crate::enums::get(txn, name)?.and_then(|e| e.owner),
        },
    })
}

/// Types owned by `from` become `to`'s (a renamed role).
pub fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut t in all(&*txn)? {
        if t.owner == from {
            t.owner = to.to_string();
            put(txn, &t)?;
        }
    }
    for mut t in crate::composites::all(&*txn)? {
        if t.owner == from {
            t.owner = to.to_string();
            crate::composites::put(txn, &t)?;
        }
    }
    Ok(())
}

/// `42704`.
fn missing(name: &str) -> Error {
    Error::undefined_object(format!("type \"{name}\" does not exist"))
}

/// The domain called `name`, `42704` or (another type) `42809`.
fn existing(txn: &dyn KvTxn, name: &str) -> Result<UserType> {
    match get(txn, name)? {
        Some(t) => Ok(t),
        None if is_type(txn, name)? => Err(Error::wrong_object_type(format!(
            "\"{name}\" is not a domain"
        ))),
        None => Err(missing(name)),
    }
}

/// The domain `ty` names, if one.
pub fn named_domain(txn: &dyn KvTxn, ty: &crate::ast::SqlType) -> Result<Option<UserType>> {
    let crate::ast::SqlType::Named {
        schema,
        name,
        array,
    } = ty
    else {
        return Ok(None);
    };
    let schema = schema.as_deref().filter(|s| *s != crate::schemas::PUBLIC);
    let t = get(txn, &crate::schemas::with_schema(schema, name))?;
    if t.is_some() && *array {
        return Err(
            Error::feature(format!("arrays of domain {name} are not supported"))
                .with_hint("Use an array of its base type, with a CHECK on the column."),
        );
    }
    Ok(t)
}

/// A column's type written as a domain's name: the base type and its
/// modifiers in its place, and the domain.  `None`: another type.
pub fn settle(
    txn: &dyn KvTxn,
    ty: &mut crate::ast::SqlType,
    max_len: &mut Option<u32>,
    numeric: &mut Option<(u32, u32)>,
) -> Result<Option<String>> {
    let Some(t) = named_domain(txn, ty)? else {
        return Ok(None);
    };
    if max_len.is_some() {
        return Err(Error::syntax(format!(
            "type modifier is not allowed for type \"{}\"",
            t.name
        )));
    }
    *ty = crate::ast::SqlType::builtin(t.domain.ty);
    *max_len = t.domain.max_len;
    *numeric = t.domain.numeric;
    Ok(Some(t.name))
}

/// A domain and those it is made over, the lowest first.
pub fn chain(txn: &dyn KvTxn, name: &str) -> Result<Vec<UserType>> {
    let mut out = Vec::new();
    let mut next = Some(name.to_string());
    while let Some(n) = next {
        let t = get(txn, &n)?.ok_or_else(|| missing(&n))?;
        next = t.domain.over.clone();
        out.push(t);
    }
    out.reverse();
    Ok(out)
}

/// The default a domain gives a column that has none.
pub fn default_of(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    Ok(chain(txn, name)?
        .into_iter()
        .rev()
        .find_map(|t| t.domain.default))
}

// ------------------------------------------------------- what a value must hold

/// What a value of a domain must hold, bound.
pub struct Held {
    /// The domain.
    name: String,
    /// The domain of the chain that takes no `NULL`, if one.
    not_null: Option<String>,
    /// Each condition's domain, name and expression over the value.
    checks: Vec<(String, String, Expr)>,
}

impl Held {
    /// The conditions of domain `name` and of those beneath it.
    pub fn of(txn: &dyn KvTxn, reg: &Registry, name: &str) -> Result<Held> {
        let mut held = Held {
            name: name.to_string(),
            not_null: None,
            checks: Vec::new(),
        };
        for t in chain(txn, name)? {
            if t.domain.not_null {
                held.not_null.get_or_insert(t.name.clone());
            }
            for c in &t.domain.checks {
                let e = condition(txn, reg, t.domain.ty, &c.text)?;
                held.checks.push((t.name.clone(), c.name.clone(), e));
            }
        }
        Ok(held)
    }

    /// Whether every value of the base type is one.
    pub fn is_free(&self) -> bool {
        self.not_null.is_none() && self.checks.is_empty()
    }

    /// Its conditions' expressions.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.checks.iter().map(|(_, _, e)| e)
    }

    /// `23502` or `23514` unless `v` is a value of the domain.
    pub fn hold(&self, v: &Value, ctx: &Ctx) -> Result<()> {
        if v.is_null()
            && let Some(d) = &self.not_null
        {
            return Err(Error::not_null_violation(format!(
                "domain {} does not allow null values",
                crate::schemas::shown(d)
            ))
            .of_type(d, None));
        }
        let row = [v.clone()];
        for (domain, name, e) in &self.checks {
            if e.eval(&crate::exec::env(&row, ctx, None))?.truth()? == Some(false) {
                return Err(Error::check_violation(format!(
                    "value for domain {} violates check constraint \"{name}\"",
                    crate::schemas::shown(domain)
                ))
                .of_type(domain, Some(name)));
            }
        }
        Ok(())
    }
}

/// A domain's condition `text`, over `VALUE` of type `ty` (column 0).
pub(crate) fn condition(txn: &dyn KvTxn, reg: &Registry, ty: DataType, text: &str) -> Result<Expr> {
    let scope = Scope {
        cols: vec![ScopeCol {
            table: None,
            name: "value".into(),
            ty: Some(ty),
            hidden: false,
            origin: None,
            denied: None,
            not_null: false,
        }],
        star: Vec::new(),
    };
    let e = Binder::new(txn, reg).condition(&crate::parser::parse_expr(text)?, &scope)?;
    if e.has_subquery() {
        return Err(Error::feature("cannot use subquery in check constraint"));
    }
    Ok(e)
}

/// A cast to a domain: its base type's value, held to the conditions.
struct Cast(Held);

impl ScalarFunction for Cast {
    fn name(&self) -> &str {
        &self.0.name
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        1..=1
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        Err(Error::internal("a cast to a domain is bound by the binder"))
    }

    fn strict(&self) -> bool {
        false
    }

    /// As its conditions, but never folded into a plan: a plan is made
    /// without failing for a value no row gives it.
    fn volatility(&self) -> Volatility {
        let mut volatile = false;
        for e in self.0.exprs() {
            e.walk(&mut |x| {
                if let Expr::Call(f, _) = x {
                    volatile |= f.volatility() == Volatility::Volatile;
                }
            });
        }
        if volatile {
            Volatility::Volatile
        } else {
            Volatility::Stable
        }
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        self.0
            .hold(&args[0], &Ctx::new(cx.txn(), cx.registry(), &[]))?;
        Ok(args[0].clone())
    }
}

/// `e`, a value of the base type of domain `name`, as one of the domain.
pub fn cast_to(txn: &dyn KvTxn, reg: &Registry, name: &str, e: Expr) -> Result<Expr> {
    let held = Held::of(txn, reg, name)?;
    if held.is_free() {
        return Ok(e);
    }
    Ok(Expr::Call(FnRef::new(Arc::new(Cast(held))), vec![e]))
}

// ------------------------------------------------------------- statements

/// `CREATE DOMAIN`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateDomain {
    /// The engine's name.
    pub name: String,
    /// The type it is made over.
    pub ty: crate::ast::SqlType,
    /// Its modifiers.
    pub typmod: crate::ast::TypeMod,
    /// `DEFAULT`.
    pub default: Option<String>,
    /// `NOT NULL`.
    pub not_null: bool,
    /// `[CONSTRAINT name] CHECK (…)`, and whether the values there are
    /// known to hold it (`NOT VALID`, as a dump writes one that is not).
    pub checks: Vec<(Option<String>, String, bool)>,
}

/// What `ALTER DOMAIN` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum DomainChange {
    /// `SET DEFAULT e`, `DROP DEFAULT`.
    Default(Option<String>),
    /// `SET NOT NULL`, `DROP NOT NULL`.
    NotNull(bool),
    /// `ADD [CONSTRAINT name] CHECK (…) [NOT VALID]`.
    Add {
        /// Its name, if given.
        name: Option<String>,
        /// The condition.
        text: String,
        /// Whether the values there are to be checked.
        validate: bool,
    },
    /// `DROP CONSTRAINT [IF EXISTS] name [RESTRICT | CASCADE]`.
    Drop {
        /// The constraint.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `RENAME CONSTRAINT a TO b`.
    RenameConstraint {
        /// Its name.
        from: String,
        /// Its new name.
        to: String,
    },
    /// `VALIDATE CONSTRAINT name`.
    Validate(String),
    /// `RENAME TO name`, `SET SCHEMA s`: the engine's new name.
    Rename(String),
    /// `OWNER TO role`.
    Owner(String),
}

/// `42710` if there is a type called `name`, a schema's place for it
/// asked too.
pub(crate) fn new_name(txn: &dyn KvTxn, reg: &Registry, name: &str) -> Result<()> {
    crate::schemas::holds_new(txn, name)?;
    if reg.type_named(name).is_some() || is_type(txn, name)? {
        return Err(Error::duplicate_object(format!(
            "type \"{}\" already exists",
            crate::schemas::shown(name)
        )));
    }
    Ok(())
}

/// A constraint's name: the one given, new (`42710`), or one made of the
/// domain's.
fn constraint_name(name: &str, checks: &[Check], given: Option<&String>) -> Result<String> {
    let taken = |n: &str| checks.iter().any(|c| c.name == n);
    if let Some(n) = given {
        if taken(n) {
            return Err(Error::duplicate_object(format!(
                "constraint \"{n}\" for domain \"{}\" already exists",
                crate::schemas::shown(name)
            )));
        }
        return Ok(n.clone());
    }
    let base = format!("{}_check", crate::schemas::plain(name));
    let mut n = base.clone();
    let mut i = 0;
    while taken(&n) {
        i += 1;
        n = format!("{base}{i}");
    }
    Ok(n)
}

/// `42804` unless a domain's default is a value of its base type.
fn check_default(txn: &dyn KvTxn, reg: &Registry, name: &str, d: &Domain) -> Result<()> {
    let Some(text) = &d.default else {
        return Ok(());
    };
    let (e, t) =
        Binder::new(txn, reg).expr(&crate::parser::parse_expr(text)?, &Scope::default())?;
    // (A literal is read as the type; another expression must be of one
    // that is assigned to it.)
    if let Expr::Literal(v) = &e {
        crate::enums::cast(txn, v.clone(), d.ty)?;
    } else if let Some(t) = t
        && t != d.ty
        && !(t.is_number() && d.ty.is_number())
        && !(t.is_text() && d.ty.is_text())
        && !(t.is_datetime() && d.ty.is_datetime())
    {
        return Err(Error::type_mismatch(format!(
            "column \"{}\" is of type {} but default expression is of type {t}",
            crate::schemas::shown(name),
            d.ty
        )));
    }
    Ok(())
}

/// `CREATE DOMAIN`.
pub fn create(txn: &mut dyn KvTxn, reg: &Registry, c: &CreateDomain) -> Result<()> {
    new_name(&*txn, reg, &c.name)?;
    let (mut ty, mut max_len, mut numeric) = (c.ty.clone(), c.typmod.max_len, c.typmod.numeric);
    let over = settle(&*txn, &mut ty, &mut max_len, &mut numeric)?;
    let ty = crate::binder::column_type_with(&*txn, reg, &ty, max_len)?;
    let mut domain = Domain {
        ty,
        max_len,
        numeric,
        over,
        not_null: c.not_null,
        default: c.default.clone(),
        checks: Vec::new(),
    };
    for (given, text, validated) in &c.checks {
        condition(&*txn, reg, ty, text)?;
        domain.checks.push(Check {
            name: constraint_name(&c.name, &domain.checks, given.as_ref())?,
            text: text.clone(),
            validated: *validated,
        });
    }
    check_default(&*txn, reg, &c.name, &domain)?;
    put(
        txn,
        &UserType {
            name: c.name.clone(),
            owner: crate::access::current().user.clone(),
            comment: None,
            domain,
        },
    )
}

/// The columns of domain `name`, or of one made over it: table, column and
/// the column's domain.
fn columns_of(txn: &dyn KvTxn, name: &str) -> Result<Vec<(crate::catalog::Table, usize)>> {
    let mut out = Vec::new();
    for t in crate::catalog::tables(txn)? {
        for (i, c) in t.columns.iter().enumerate() {
            if let Some(d) = &c.domain
                && chain(txn, d)?.iter().any(|x| x.name == name)
            {
                out.push((t.clone(), i));
            }
        }
    }
    Ok(out)
}

/// Checks the stored values of the columns of domain `name`.
fn check_stored(txn: &dyn KvTxn, reg: &Registry, name: &str) -> Result<()> {
    for (t, c) in columns_of(txn, name)? {
        check_column(txn, reg, &t, c)?;
    }
    Ok(())
}

/// `23502` or `23514` if a value stored in column `c` of `t`, of a domain,
/// is not one of it.  (A partitioned table's rows are its partitions'.)
pub fn check_column(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &crate::catalog::Table,
    c: usize,
) -> Result<()> {
    let col = &t.columns[c];
    if let Some(d) = &col.domain
        && t.partition_by.is_none()
    {
        let held = Held::of(txn, reg, d)?;
        crate::dml::rows_are_premise(txn, t)?;
        let ctx = Ctx::new(txn, reg, &[]);
        for r in crate::exec::matching(t, &crate::plan::Access::Full, None, &ctx)? {
            let (_, row) = r?;
            held.hold(&row[c], &ctx).map_err(|e| {
                let what = if e.code == "23502" {
                    "null values"
                } else {
                    "values that violate the new constraint"
                };
                Error {
                    code: e.code,
                    message: format!(
                        "column \"{}\" of table \"{}\" contains {what}",
                        col.name,
                        crate::schemas::shown(&t.name)
                    ),
                    hint: None,
                    more: None,
                }
            })?;
        }
    }
    Ok(())
}

/// `ALTER DOMAIN name change`.
pub fn alter(txn: &mut dyn KvTxn, reg: &Registry, name: &str, change: &DomainChange) -> Result<()> {
    let mut t = existing(&*txn, name)?;
    let shown = crate::schemas::shown(name);
    let no_constraint = |n: &str| {
        Error::undefined_object(format!(
            "constraint \"{n}\" of domain \"{shown}\" does not exist"
        ))
    };
    let mut check = false;
    match change {
        DomainChange::Default(d) => {
            t.domain.default.clone_from(d);
            check_default(&*txn, reg, name, &t.domain)?;
        }
        DomainChange::NotNull(on) => {
            check = *on && !t.domain.not_null;
            t.domain.not_null = *on;
        }
        DomainChange::Add {
            name: given,
            text,
            validate,
        } => {
            condition(&*txn, reg, t.domain.ty, text)?;
            check = *validate;
            t.domain.checks.push(Check {
                name: constraint_name(name, &t.domain.checks, given.as_ref())?,
                text: text.clone(),
                validated: *validate,
            });
        }
        DomainChange::Drop { name: n, if_exists } => {
            let before = t.domain.checks.len();
            t.domain.checks.retain(|c| c.name != *n);
            if t.domain.checks.len() == before && !if_exists {
                return Err(no_constraint(n));
            }
        }
        DomainChange::RenameConstraint { from, to } => {
            let to = constraint_name(name, &t.domain.checks, Some(to))?;
            let c = (t.domain.checks.iter_mut())
                .find(|c| c.name == *from)
                .ok_or_else(|| no_constraint(from))?;
            c.name = to;
        }
        DomainChange::Validate(n) => {
            let c = (t.domain.checks.iter_mut())
                .find(|c| c.name == *n)
                .ok_or_else(|| no_constraint(n))?;
            check = !c.validated;
            c.validated = true;
        }
        DomainChange::Rename(to) => return rename(txn, reg, t, to),
        DomainChange::Owner(to) => {
            let to = &crate::schemas::may_be_owner(&*txn, to)?;
            let kind = crate::privileges::Kind::Type;
            crate::privileges::new_owner(txn, kind, name, &t.owner, to)?;
            t.owner.clone_from(to);
        }
    }
    put(txn, &t)?;
    if check {
        check_stored(&*txn, reg, name)?;
    }
    // What is written meanwhile under the old conditions meets this change
    // at the tables' records.
    for (t, _) in columns_of(&*txn, name)? {
        crate::catalog::update_table(txn, &t)?;
    }
    Ok(())
}

/// A type's new name: its record, its privileges, the columns and domains
/// that name it.
fn rename(txn: &mut dyn KvTxn, reg: &Registry, mut t: UserType, to: &str) -> Result<()> {
    new_name(&*txn, reg, to)?;
    if let Some(what) = writes(&*txn, &t.name)? {
        return Err(Error::dependent_objects(format!(
            "cannot rename type {} because {what} names it",
            crate::schemas::shown(&t.name)
        )));
    }
    let from = std::mem::replace(&mut t.name, to.to_string());
    txn.delete(&key(&from))?;
    put(txn, &t)?;
    crate::privileges::rename(txn, crate::privileges::Kind::Type, &from, to)?;
    for mut d in all(&*txn)? {
        if d.domain.over.as_deref() == Some(&from) {
            d.domain.over = Some(to.to_string());
            put(txn, &d)?;
        }
    }
    crate::routine_uses::type_renamed(txn, &from, to)?;
    for mut table in crate::catalog::tables(&*txn)? {
        let mut changed = false;
        for c in &mut table.columns {
            if c.domain.as_deref() == Some(&from) {
                c.domain = Some(to.to_string());
                changed = true;
            }
        }
        if changed {
            crate::catalog::update_table(txn, &table)?;
        }
    }
    Ok(())
}

/// `COMMENT ON DOMAIN | TYPE name IS …`.
pub fn comment(txn: &mut dyn KvTxn, name: &str, text: Option<&str>) -> Result<()> {
    if let Some(t) = crate::composites::get(&*txn, name)? {
        let mut t = crate::composites::Composite::clone(&t);
        t.comment = text.map(str::to_string);
        return crate::composites::put(txn, &t);
    }
    let mut t = existing(&*txn, name)?;
    t.comment = text.map(str::to_string);
    put(txn, &t)
}

/// Whether `ty` is type `name` of the database's, or an array of it.
pub(crate) fn is_of(ty: DataType, name: &str) -> bool {
    match ty.element().unwrap_or(ty) {
        DataType::Enum(e) => e.name() == name,
        DataType::Composite(c) => c.name() == name,
        _ => false,
    }
}

/// `ty` with type `from` (an enum or a composite one) called `to`.
pub(crate) fn called(ty: DataType, from: &str, to: &str) -> DataType {
    match ty {
        DataType::Array(e) if is_of(*e, from) => called(*e, from, to)
            .array_of()
            .expect("an element's type has an array"),
        DataType::Enum(e) if e.name() == from => DataType::Enum(crate::enums::EnumRef::named(to)),
        DataType::Composite(c) if c.name() == from => {
            DataType::Composite(crate::composites::CompositeRef::named(to))
        }
        ty => ty,
    }
}

/// `ALTER TYPE from RENAME TO to`, `SET SCHEMA`, of an enum or a composite
/// type: its record, its privileges, and every column, view, domain and
/// composite type of it.
pub fn rename_type(txn: &mut dyn KvTxn, reg: &Registry, from: &str, to: &str) -> Result<()> {
    let composite = crate::composites::get(&*txn, from)?;
    let label = crate::enums::get(&*txn, from)?;
    if composite.is_none() && label.is_none() {
        return Err(if is_type(&*txn, from)? {
            Error::wrong_object_type(format!("\"{}\" is a domain", crate::schemas::shown(from)))
                .with_hint("Use ALTER DOMAIN.")
        } else {
            missing(from)
        });
    }
    new_name(&*txn, reg, to)?;
    let kept = match writes(&*txn, from)? {
        Some(what) => Some(what),
        None => foreign(&*txn, from)?,
    };
    if let Some(what) = kept {
        return Err(Error::dependent_objects(format!(
            "cannot rename type {} because {what} names it",
            crate::schemas::shown(from)
        )));
    }
    if let Some(t) = composite {
        let mut t = crate::composites::Composite::clone(&t);
        crate::composites::delete(txn, from)?;
        t.name = to.to_string();
        crate::composites::put(txn, &t)?;
    }
    if let Some(mut e) = label {
        crate::enums::delete(txn, from)?;
        e.name = to.to_string();
        crate::enums::put(txn, &e)?;
    }
    crate::privileges::rename(txn, crate::privileges::Kind::Type, from, to)?;
    crate::routine_uses::type_renamed(txn, from, to)?;
    for mut t in crate::composites::all(&*txn)? {
        if t.attributes.iter().any(|a| is_of(a.ty, from)) {
            for a in &mut t.attributes {
                a.ty = called(a.ty, from, to);
            }
            crate::composites::put(txn, &t)?;
        }
    }
    for mut d in all(&*txn)? {
        if is_of(d.domain.ty, from) {
            d.domain.ty = called(d.domain.ty, from, to);
            put(txn, &d)?;
        }
    }
    for mut v in crate::views::all(&*txn)? {
        if v.columns.iter().any(|(_, ty)| is_of(*ty, from)) {
            for (_, ty) in &mut v.columns {
                *ty = called(*ty, from, to);
            }
            crate::views::put(txn, &v)?;
        }
    }
    for mut t in crate::catalog::tables(&*txn)? {
        let exprs =
            |ix: &crate::catalog::Index| (ix.exprs.iter().flatten()).any(|e| is_of(e.ty, from));
        if !t.columns.iter().any(|c| is_of(c.ty, from)) && !t.indexes.iter().any(exprs) {
            continue;
        }
        if t.converting.is_some() || !t.validating.is_empty() {
            return Err(Error::object_in_use(format!(
                "a column of table {} is changing its type",
                crate::schemas::shown(&t.name)
            )));
        }
        for c in &mut t.columns {
            c.ty = called(c.ty, from, to);
        }
        for e in t
            .indexes
            .iter_mut()
            .flat_map(|ix| ix.exprs.iter_mut().flatten())
        {
            e.ty = called(e.ty, from, to);
        }
        crate::catalog::update_table(txn, &t)?;
    }
    Ok(())
}

/// Any type of the database's called `from` renamed `to`.
pub fn rename_any(txn: &mut dyn KvTxn, reg: &Registry, from: &str, to: &str) -> Result<()> {
    match get(&*txn, from)? {
        Some(t) => rename(txn, reg, t, to),
        None => rename_type(txn, reg, from, to),
    }
}

/// `ALTER TYPE name OWNER TO role`, of an enum or a composite type.
pub fn set_owner(txn: &mut dyn KvTxn, name: &str, to: &str) -> Result<()> {
    let to = &crate::schemas::may_be_owner(&*txn, to)?;
    let from = owner(&*txn, name)?;
    if let Some(from) = &from {
        crate::privileges::new_owner(txn, crate::privileges::Kind::Type, name, from, to)?;
    }
    if let Some(mut t) = get(&*txn, name)? {
        t.owner = to.to_string();
        return put(txn, &t);
    }
    if let Some(t) = crate::composites::get(&*txn, name)? {
        let mut t = crate::composites::Composite::clone(&t);
        t.owner = to.to_string();
        return crate::composites::put(txn, &t);
    }
    let mut e = crate::enums::get(&*txn, name)?.ok_or_else(|| missing(name))?;
    e.owner = Some(to.to_string());
    crate::enums::put(txn, &e)
}

/// The foreign table that has a column of type `name`.
fn foreign(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    Ok(crate::foreign::tables(txn)?
        .into_iter()
        .find(|t| t.columns.iter().any(|c| is_of(c.ty, name)))
        .map(|t| format!("foreign table {}", crate::schemas::shown(&t.name))))
}

/// The columns of type `name` (tables' and their columns' names).
pub fn columns_using(txn: &dyn KvTxn, name: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for t in crate::catalog::tables(txn)? {
        for c in &t.columns {
            if c.domain.as_deref() == Some(name) || (c.domain.is_none() && is_of(c.ty, name)) {
                out.push((t.name.clone(), c.name.clone()));
            }
        }
    }
    Ok(out)
}

/// The domains made over type `name`.
pub fn types_using(txn: &dyn KvTxn, name: &str) -> Result<Vec<String>> {
    Ok(all(txn)?
        .into_iter()
        .filter(|d| match &d.domain.over {
            Some(o) => o == name,
            None => is_of(d.domain.ty, name),
        })
        .map(|d| d.name)
        .collect())
}

/// What has type `name`, for `2BP01`.
fn dependent(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    use crate::schemas::shown;
    if let Some((t, c)) = columns_using(txn, name)?.first() {
        return Ok(Some(format!("column {}.{c}", shown(t))));
    }
    if let Some(t) = types_using(txn, name)?.first() {
        return Ok(Some(format!("type {}", shown(t))));
    }
    for t in crate::composites::all(txn)? {
        if let Some(a) = t.attributes.iter().find(|a| is_of(a.ty, name)) {
            return Ok(Some(format!("column {}.{}", shown(&t.name), a.name)));
        }
    }
    if let Some(t) = foreign(txn, name)? {
        return Ok(Some(t));
    }
    if let Some(r) = crate::routine_uses::of_type(txn, name)?.first() {
        return Ok(Some(format!("{} {}", r.kind.word(), r.signature())));
    }
    writes(txn, name)
}

/// What names type `name` in an expression it keeps.
fn writes(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    kept_text(txn, Some(name), |s| crate::alter::names_type(s, name))
}

/// The expression kept whose text `has` finds: a table's (a default, a
/// check, a generated column, an index), a domain's (but `except`), a
/// policy's.
pub(crate) fn kept_text(
    txn: &dyn KvTxn,
    except: Option<&str>,
    has: impl Fn(&str) -> bool,
) -> Result<Option<String>> {
    use crate::schemas::shown;
    for t in crate::catalog::tables(txn)? {
        if crate::alter::texts(&t).iter().any(|s| has(s)) {
            return Ok(Some(format!("an expression of table {}", shown(&t.name))));
        }
    }
    for d in all(txn)? {
        let checks = d.domain.checks.iter().map(|c| &c.text);
        if except != Some(&d.name) && (checks.chain(&d.domain.default)).any(|s| has(s)) {
            return Ok(Some(format!("an expression of domain {}", shown(&d.name))));
        }
    }
    for p in crate::policies::all(txn)? {
        if (p.using.iter().chain(&p.check)).any(|s| has(s)) {
            return Ok(Some(format!(
                "policy {} of table {}",
                p.name,
                shown(&p.table)
            )));
        }
    }
    for g in crate::triggers::all(txn)? {
        if g.when.as_deref().is_some_and(&has) {
            let table = shown(&g.table);
            return Ok(Some(format!("trigger {} of table {table}", g.name)));
        }
    }
    for r in crate::routines::all(txn)? {
        let body = r.atomic.then_some(&r.body);
        let mut texts = r.args.iter().filter_map(|a| a.default.as_ref()).chain(body);
        if texts.any(|s| has(s)) {
            return Ok(Some(format!("{} {}", r.kind.word(), r.signature())));
        }
    }
    Ok(None)
}

/// `DROP DOMAIN | TYPE [IF EXISTS] name`: refused while something has the
/// type.
pub fn drop(txn: &mut dyn KvTxn, name: &str, if_exists: bool, domain: bool) -> Result<()> {
    if !is_type(&*txn, name)? {
        return if if_exists {
            Ok(())
        } else {
            Err(missing(name))
        };
    }
    if domain {
        existing(&*txn, name)?;
    }
    if let Some(what) = dependent(&*txn, name)? {
        return Err(Error::dependent_objects(format!(
            "cannot drop type {} because {what} uses it",
            crate::schemas::shown(name)
        )));
    }
    if get(&*txn, name)?.is_some() {
        txn.delete(&key(name))?;
    } else if crate::composites::get(&*txn, name)?.is_some() {
        crate::composites::delete(txn, name)?;
    } else {
        crate::enums::delete(txn, name)?;
    }
    crate::privileges::forget(txn, crate::privileges::Kind::Type, name)
}

/// The statement that makes it, without its `;`.
pub fn definition(t: &UserType) -> String {
    use crate::definitions::ident;
    let d = &t.domain;
    let base = match &d.over {
        Some(o) => ident(o),
        None => crate::ncatalog::type_with(d.ty, d.max_len, d.numeric),
    };
    let mut s = format!("CREATE DOMAIN {} AS {base}", ident(&t.name));
    if let Some(e) = &d.default {
        s.push_str(&format!(" DEFAULT {e}"));
    }
    if d.not_null {
        s.push_str(" NOT NULL");
    }
    for c in &d.checks {
        s.push(' ');
        s.push_str(&check_sql(c));
    }
    s
}

/// A domain's condition as SQL.
pub fn check_sql(c: &Check) -> String {
    format!(
        "CONSTRAINT {} CHECK ({}){}",
        crate::definitions::ident(&c.name),
        c.text,
        if c.validated { "" } else { " NOT VALID" }
    )
}

/// The database's own types, each after those it is made over.
pub fn in_order(txn: &dyn KvTxn) -> Result<Vec<UserType>> {
    let mut rest = all(txn)?;
    let mut out: Vec<UserType> = Vec::with_capacity(rest.len());
    while !rest.is_empty() {
        let (ready, later): (Vec<_>, Vec<_>) = rest.into_iter().partition(|t| {
            (t.domain.over.as_ref()).is_none_or(|o| out.iter().any(|x| x.name == *o))
        });
        if ready.is_empty() {
            return Err(Error::internal("types made over one another"));
        }
        out.extend(ready);
        rest = later;
    }
    Ok(out)
}

/// The statements that make domain `a` what `b` is, or `None`: its base
/// type is another.
pub fn changes(a: &UserType, b: &UserType) -> Option<Vec<String>> {
    let (x, y) = (&a.domain, &b.domain);
    if (x.ty, x.max_len, x.numeric, &x.over) != (y.ty, y.max_len, y.numeric, &y.over) {
        return None;
    }
    let mut out = Vec::new();
    let mut alter = |what: String| {
        out.push(format!(
            "ALTER DOMAIN {} {what}",
            crate::definitions::ident(&a.name)
        ));
    };
    if x.default != y.default {
        alter(match &y.default {
            Some(e) => format!("SET DEFAULT {e}"),
            None => "DROP DEFAULT".into(),
        });
    }
    if x.not_null != y.not_null {
        alter(if y.not_null { "SET" } else { "DROP" }.to_string() + " NOT NULL");
    }
    let name = |c: &Check| crate::definitions::ident(&c.name);
    let there = |of: &[Check], c: &Check| {
        (of.iter().find(|o| o.name == c.name && o.text == c.text)).map(|o| o.validated)
    };
    for c in &x.checks {
        match there(&y.checks, c) {
            Some(valid) if valid == c.validated => {}
            Some(true) => alter(format!("VALIDATE CONSTRAINT {}", name(c))),
            _ => alter(format!("DROP CONSTRAINT {}", name(c))),
        }
    }
    for c in &y.checks {
        match there(&x.checks, c) {
            Some(valid) if valid == c.validated || c.validated => {}
            _ => alter(format!("ADD {}", check_sql(c))),
        }
    }
    Some(out)
}
