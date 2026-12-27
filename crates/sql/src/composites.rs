// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Composite types (PLAN.md §M30 A6): `CREATE TYPE address AS (street
//! text, zip varchar(10))`, a row's shape with a name.
//!
//! A type is the database's, in its catalog (`00 2E <name>`): its
//! attributes in order.  A value is a record ([`Value::Record`]), its
//! fields converted to the attributes' types as it is made ([`cast`]); it
//! does not carry their names, which are the catalog's.  So a renamed
//! attribute rewrites no row, and neither does an added one: a value stored
//! before is shorter, and [`crate::enums::Labels`] completes it with
//! `NULL`s as it is read.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use nucleus_kv::KvTxn;

use crate::catalog::Column;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::expr::Expr;
use crate::ext::{ArgInfo, CallContext, FnRef, ScalarFunction, Signature, Volatility};
use crate::types::{DataType, Value};

const PREFIX: &[u8] = &[0x00, 0x2E];
const VERSION: u8 = 1;

/// A composite type, by name: the same name in any database is the same
/// `CompositeRef`, its attributes that database's.
#[derive(Clone, Copy)]
pub struct CompositeRef(&'static Names);

struct Names {
    name: String,
    array: String,
}

fn interned(name: &str) -> (CompositeRef, &'static DataType) {
    type Known = HashMap<String, (CompositeRef, &'static DataType)>;
    static NAMES: OnceLock<Mutex<Known>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(Default::default)
        .lock()
        .expect("composite types' names");
    if let Some(n) = names.get(name) {
        return *n;
    }
    let c = CompositeRef(Box::leak(Box::new(Names {
        name: name.to_string(),
        array: format!("{name}[]"),
    })));
    let n = (c, &*Box::leak(Box::new(DataType::Composite(c))));
    names.insert(name.to_string(), n);
    n
}

impl CompositeRef {
    /// The one called `name` (interned).
    pub fn named(name: &str) -> CompositeRef {
        interned(name).0
    }

    /// Its name.
    pub fn name(self) -> &'static str {
        &self.0.name
    }

    /// Its array type's name (`address[]`).
    pub(crate) fn array_name(self) -> &'static str {
        &self.0.array
    }

    /// The type as an array type holds its element's.
    pub(crate) fn as_element(self) -> &'static DataType {
        interned(self.name()).1
    }
}

impl PartialEq for CompositeRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for CompositeRef {}

impl std::hash::Hash for CompositeRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

impl fmt::Debug for CompositeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// An attribute.
#[derive(Clone, Debug, PartialEq)]
pub struct Attribute {
    /// Its name.
    pub name: String,
    /// Its type.
    pub ty: DataType,
    /// `varchar(n)`, `char(n)`, `vector(n)`.
    pub max_len: Option<u32>,
    /// `numeric(p, s)`.
    pub numeric: Option<(u32, u32)>,
}

impl Attribute {
    /// Its type as SQL writes it.
    pub fn type_text(&self) -> String {
        crate::ncatalog::type_with(self.ty, self.max_len, self.numeric)
    }

    /// `v` as a value of it: converted, then made to fit its length or
    /// scale as a column's is.
    pub(crate) fn value(&self, txn: &dyn KvTxn, v: Value) -> Result<Value> {
        let v = crate::enums::cast(txn, v, self.ty)?;
        if self.max_len.is_none() && self.numeric.is_none() {
            return Ok(v);
        }
        crate::dml::fit_column(
            &Column::plain(&self.name, self.ty, self.max_len, self.numeric),
            v,
        )
    }
}

/// A composite type.
#[derive(Clone, Debug, PartialEq)]
pub struct Composite {
    /// The engine's name.
    pub name: String,
    /// Its owner.
    pub owner: String,
    /// `COMMENT ON TYPE`.
    pub comment: Option<String>,
    /// Its attributes, in order.
    pub attributes: Vec<Attribute>,
}

fn key(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes()].concat()
}

fn decode(name: &str, b: &[u8]) -> Result<Composite> {
    let mut r = Reader::new(b);
    let version = r.u8()?;
    if version != VERSION {
        return Err(Error::internal(format!(
            "type \"{name}\" is of a newer version ({version}) than this program reads"
        )));
    }
    let owner = r.str()?;
    let comment = r.opt_str()?;
    let attributes = (0..r.u32()?)
        .map(|_| {
            Ok(Attribute {
                name: r.str()?,
                ty: crate::catalog::read_type(&mut r)?,
                max_len: r.u32()?.checked_sub(1),
                numeric: {
                    let (p, s) = (r.u32()?, r.u32()?);
                    p.checked_sub(1).map(|p| (p, s))
                },
            })
        })
        .collect::<Result<_>>()?;
    Ok(Composite {
        name: name.to_string(),
        owner,
        comment,
        attributes,
    })
}

pub(crate) fn put(txn: &mut dyn KvTxn, t: &Composite) -> Result<()> {
    txn.sql_objects()?;
    let mut w = Writer::default();
    w.u8(VERSION).str(&t.owner);
    w.opt_str(t.comment.as_deref());
    w.u32(t.attributes.len() as u32);
    for a in &t.attributes {
        w.str(&a.name);
        crate::catalog::write_type(&mut w, a.ty);
        let (p, s) = a.numeric.map_or((0, 0), |(p, s)| (p + 1, s));
        w.u32(a.max_len.map_or(0, |n| n + 1)).u32(p).u32(s);
    }
    txn.put(&key(&t.name), &w.0)?;
    Ok(())
}

/// The composite type called `name`, if the database has it.
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<Arc<Composite>>> {
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Composite, name, || {
        Ok(txn
            .get(&key(name))?
            .map(|b| decode(name, &b))
            .transpose()?
            .map(Arc::new))
    })
}

/// Every one, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Composite>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .into_iter()
        .map(|(k, v)| decode(&String::from_utf8_lossy(&k[PREFIX.len()..]), &v))
        .collect()
}

/// The one `c` refers to, `42704` if it is not there.
pub fn of(txn: &dyn KvTxn, c: CompositeRef) -> Result<Arc<Composite>> {
    get(txn, c.name())?.ok_or_else(|| {
        Error::undefined_object(format!(
            "type \"{}\" does not exist",
            crate::schemas::shown(c.name())
        ))
    })
}

pub(crate) fn delete(txn: &mut dyn KvTxn, name: &str) -> Result<()> {
    txn.delete(&key(name))?;
    Ok(())
}

// ---------------------------------------------------------------- values

/// `v` as a value of `c`: a text's fields read, a record's converted each
/// to its attribute's type.
pub fn cast(txn: &dyn KvTxn, v: Value, c: CompositeRef) -> Result<Value> {
    let read = matches!(v, Value::Text(_));
    let fields: Vec<Value> = match v {
        Value::Null => return Ok(Value::Null),
        Value::Text(s) => parse(&s)?
            .into_iter()
            .map(|f| f.map_or(Value::Null, Value::Text))
            .collect(),
        Value::Char(s) => return cast(txn, Value::Text(s), c),
        Value::Record(f) => f.to_vec(),
        v => {
            return Err(Error::cannot_coerce(format!(
                "cannot cast type {} to {}",
                crate::types::type_name(&v),
                crate::schemas::shown(c.name())
            )));
        }
    };
    let t = of(txn, c)?;
    if fields.len() != t.attributes.len() && read {
        return Err(Error::invalid_text(format!(
            "malformed record literal: {} fields for type {}, which has {}",
            fields.len(),
            crate::schemas::shown(c.name()),
            t.attributes.len()
        )));
    }
    if fields.len() != t.attributes.len() {
        return Err(Error::cannot_coerce(format!(
            "cannot cast a record of {} fields to type {}, which has {}",
            fields.len(),
            crate::schemas::shown(c.name()),
            t.attributes.len()
        )));
    }
    let fields: Vec<Value> = fields
        .into_iter()
        .zip(&t.attributes)
        .map(|(v, a)| a.value(txn, v))
        .collect::<Result<_>>()?;
    Ok(Value::Record(fields.into()))
}

/// A record's text, its fields: `(1,,"a ""b""")`; an empty one is `NULL`.
fn parse(s: &str) -> Result<Vec<Option<String>>> {
    let bad = || Error::invalid_text(format!("malformed record literal: \"{s}\""));
    let inner = s.trim().strip_prefix('(').ok_or_else(bad)?;
    let mut chars = inner.chars().peekable();
    let mut out = Vec::new();
    if chars.peek() == Some(&')') {
        chars.next();
        return if chars.next().is_none() {
            Ok(out)
        } else {
            Err(bad())
        };
    }
    loop {
        let (mut field, mut given, mut quoted) = (String::new(), false, false);
        let end = loop {
            let c = chars.next().ok_or_else(bad)?;
            match c {
                '\\' => {
                    field.push(chars.next().ok_or_else(bad)?);
                    given = true;
                }
                '"' if quoted && chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => {
                    quoted = !quoted;
                    given = true;
                }
                ',' | ')' if !quoted => break c,
                c => {
                    field.push(c);
                    given = true;
                }
            }
        };
        out.push(given.then_some(field));
        if end == ')' {
            return if chars.next().is_none() {
                Ok(out)
            } else {
                Err(bad())
            };
        }
    }
}

// ------------------------------------------------------------ expressions

/// The attribute `name` of a value of type `ty`: its place and itself.
pub fn attribute(
    txn: &dyn KvTxn,
    ty: Option<DataType>,
    name: &str,
) -> Result<(usize, usize, Attribute)> {
    let Some(DataType::Composite(c)) = ty else {
        return Err(Error::wrong_object_type(format!(
            "field \"{name}\" is asked of a value of type {}, which is not a composite type",
            ty.map_or("unknown".into(), crate::ncatalog::sql_name)
        )));
    };
    let t = of(txn, c)?;
    let i = t
        .attributes
        .iter()
        .position(|a| a.name == name)
        .ok_or_else(|| {
            Error::undefined_column(format!(
                "column \"{name}\" not found in data type {}",
                crate::schemas::shown(c.name())
            ))
        })?;
    Ok((i, t.attributes.len(), t.attributes[i].clone()))
}

/// `(e).f`, field `i`.
pub(crate) fn field(e: Expr, i: usize) -> Expr {
    Expr::Call(FnRef::new(Arc::new(Field(i))), vec![e])
}

/// `e` of `n` fields with field `i` become `v`.
pub(crate) fn with_field(e: Expr, i: usize, n: usize, v: Expr) -> Expr {
    Expr::Call(FnRef::new(Arc::new(WithField(i, n))), vec![e, v])
}

/// `e IS [NOT] NULL` of a composite value: every field is `NULL` (none is).
pub(crate) fn is_null(e: Expr, negated: bool) -> Expr {
    Expr::Call(FnRef::new(Arc::new(IsNull(negated))), vec![e])
}

/// The parts every function here has alike.
macro_rules! bound_by_the_binder {
    ($name:literal, $arity:literal) => {
        fn name(&self) -> &str {
            $name
        }

        fn arity(&self) -> std::ops::RangeInclusive<usize> {
            $arity..=$arity
        }

        fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
            Err(Error::internal("bound by the binder"))
        }

        fn strict(&self) -> bool {
            false
        }

        fn volatility(&self) -> Volatility {
            Volatility::Immutable
        }
    };
}

struct Field(usize);

impl ScalarFunction for Field {
    bound_by_the_binder!("field", 1);

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        Ok(match &args[0] {
            Value::Record(f) => f.get(self.0).cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        })
    }
}

struct WithField(usize, usize);

impl ScalarFunction for WithField {
    bound_by_the_binder!("with_field", 2);

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let mut fields = match &args[0] {
            Value::Record(f) => f.to_vec(),
            _ => Vec::new(),
        };
        fields.resize(self.1, Value::Null);
        fields[self.0] = args[1].clone();
        Ok(Value::Record(fields.into()))
    }
}

struct IsNull(bool);

impl ScalarFunction for IsNull {
    bound_by_the_binder!("record_is_null", 1);

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        Ok(Value::Bool(match &args[0] {
            Value::Record(f) => f.iter().all(|v| v.is_null() != self.0),
            v => v.is_null() != self.0,
        }))
    }
}

/// The names a value's JSON has: `None` for a type without a composite one.
enum Shape {
    Object(Vec<(String, Option<Shape>)>),
    Array(Box<Shape>),
}

fn shape(txn: &dyn KvTxn, ty: DataType) -> Result<Option<Shape>> {
    Ok(match ty {
        DataType::Array(e) => shape(txn, *e)?.map(|s| Shape::Array(Box::new(s))),
        DataType::Composite(c) => Some(Shape::Object(
            of(txn, c)?
                .attributes
                .iter()
                .map(|a| Ok((a.name.clone(), shape(txn, a.ty)?)))
                .collect::<Result<_>>()?,
        )),
        _ => None,
    })
}

struct Json(Shape);

impl ScalarFunction for Json {
    bound_by_the_binder!("record_to_json", 1);

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        fn named(s: Option<&Shape>, v: &Value) -> Result<Value> {
            Ok(match (s, v) {
                (Some(Shape::Array(e)), Value::Array(items)) => Value::Array(
                    items
                        .iter()
                        .map(|v| named(Some(e), v))
                        .collect::<Result<_>>()?,
                ),
                (Some(Shape::Object(names)), Value::Record(fields)) => {
                    let mut pairs = Vec::with_capacity(names.len());
                    for (i, (name, s)) in names.iter().enumerate() {
                        let v = fields.get(i).unwrap_or(&Value::Null);
                        pairs.push((name.clone(), named(s.as_ref(), v)?));
                    }
                    crate::json::funcs::object_of(&pairs)?
                }
                _ => v.clone(),
            })
        }
        named(Some(&self.0), &args[0])
    }
}

/// What a JSON function is given for `e`: a composite value as an object
/// of its attributes, any other as it is.
pub(crate) fn for_json(txn: &dyn KvTxn, e: Expr, ty: Option<DataType>) -> Result<Expr> {
    Ok(match ty.map(|t| shape(txn, t)).transpose()?.flatten() {
        Some(s) => Expr::Call(FnRef::new(Arc::new(Json(s))), vec![e]),
        None => e,
    })
}

/// [`for_json`] of a record with these fields: a variable of PL/pgSQL.
pub(crate) fn record_for_json(txn: &dyn KvTxn, e: Expr, fields: &[Attribute]) -> Result<Expr> {
    let names = fields
        .iter()
        .map(|a| Ok((a.name.clone(), shape(txn, a.ty)?)))
        .collect::<Result<_>>()?;
    let s = Shape::Object(names);
    Ok(Expr::Call(FnRef::new(Arc::new(Json(s))), vec![e]))
}

/// Whether function `name` writes its arguments as JSON.
pub(crate) fn writes_json(name: &str) -> bool {
    let name = name.replacen("jsonb", "json", 1);
    [
        "to_json",
        "row_to_json",
        "array_to_json",
        "json_build_object",
        "json_build_array",
        "json_agg",
        "json_object_agg",
    ]
    .contains(&name.as_str())
}

// ------------------------------------------------------------- statements

/// An attribute as a statement writes it.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAttribute {
    /// Its name.
    pub name: String,
    /// Its type.
    pub ty: crate::ast::SqlType,
    /// Its modifiers.
    pub typmod: crate::ast::TypeMod,
}

/// What `ALTER TYPE` changes of a composite type.
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeChange {
    /// `ADD ATTRIBUTE name type`.
    Add(NewAttribute),
    /// `DROP ATTRIBUTE [IF EXISTS] name`.
    Drop {
        /// The attribute.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER ATTRIBUTE name [SET DATA] TYPE type`.
    Type(NewAttribute),
    /// `RENAME ATTRIBUTE a TO b`.
    Rename {
        /// Its name.
        from: String,
        /// Its new name.
        to: String,
    },
}

fn made(txn: &dyn KvTxn, reg: &crate::ext::Registry, a: &NewAttribute) -> Result<Attribute> {
    let ty = crate::binder::column_type_with(txn, reg, &a.ty, a.typmod.max_len)?;
    if ty == DataType::Record || ty.element() == Some(DataType::Record) {
        return Err(Error::invalid_table_definition(format!(
            "column \"{}\" has pseudo-type record",
            a.name
        )));
    }
    Ok(Attribute {
        name: a.name.clone(),
        ty,
        max_len: a.typmod.max_len,
        numeric: a.typmod.numeric,
    })
}

fn twice(name: &str) -> Error {
    Error::duplicate_column(format!("column \"{name}\" specified more than once"))
}

/// `CREATE TYPE name AS (attributes)`.
pub fn create(
    txn: &mut dyn KvTxn,
    reg: &crate::ext::Registry,
    name: &str,
    attributes: &[NewAttribute],
) -> Result<()> {
    crate::usertypes::new_name(&*txn, reg, name)?;
    let mut list: Vec<Attribute> = Vec::with_capacity(attributes.len());
    for a in attributes {
        if list.iter().any(|x| x.name == a.name) {
            return Err(twice(&a.name));
        }
        list.push(made(&*txn, reg, a)?);
    }
    put(
        txn,
        &Composite {
            name: name.to_string(),
            owner: crate::access::current().user.clone(),
            comment: None,
            attributes: list,
        },
    )
}

/// Whether a value of type `ty` holds one of the type `name`.
pub(crate) fn holds(txn: &dyn KvTxn, ty: DataType, name: &str) -> Result<bool> {
    let DataType::Composite(c) = ty.element().unwrap_or(ty) else {
        return Ok(false);
    };
    if c.name() == name {
        return Ok(true);
    }
    for a in &of(txn, c)?.attributes {
        if holds(txn, a.ty, name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The first column (`table.column`) whose values hold ones of type
/// `name`, of those `which` takes.
fn stored_in(
    txn: &dyn KvTxn,
    name: &str,
    which: impl Fn(&crate::catalog::Table, usize) -> bool,
) -> Result<Option<String>> {
    for t in crate::catalog::tables(txn)? {
        for (i, c) in t.columns.iter().enumerate() {
            if which(&t, i) && holds(txn, c.ty, name)? {
                return Ok(Some(format!(
                    "{}.{}",
                    crate::schemas::shown(&t.name),
                    c.name
                )));
            }
        }
    }
    Ok(None)
}

/// `ALTER TYPE name …` of a composite type.  An added attribute is `NULL`
/// in the values there; one taken away, or of another type, would leave
/// them wrong, so no column may have the type.
pub fn alter(
    txn: &mut dyn KvTxn,
    reg: &crate::ext::Registry,
    name: &str,
    change: &AttributeChange,
) -> Result<()> {
    let mut t = Composite::clone(&*get(&*txn, name)?.ok_or_else(|| {
        Error::wrong_object_type(format!(
            "\"{}\" is not a composite type",
            crate::schemas::shown(name)
        ))
    })?);
    let place = |t: &Composite, n: &str| t.attributes.iter().position(|a| a.name == n);
    let missing = |n: &str| {
        Error::undefined_column(format!(
            "column \"{n}\" of relation \"{}\" does not exist",
            crate::schemas::shown(name)
        ))
    };
    let exists = |n: &str| {
        Error::duplicate_column(format!(
            "column \"{n}\" of relation \"{}\" already exists",
            crate::schemas::shown(name)
        ))
    };
    let used = |column: Option<String>| match column {
        Some(c) => Err(Error::feature(format!(
            "cannot alter type \"{}\" because column \"{c}\" uses it",
            crate::schemas::shown(name)
        ))),
        None => Ok(()),
    };
    // An expression kept names a field as it is written.
    let asked = |n: &str| match crate::usertypes::kept_text(&*txn, None, |s| {
        crate::alter::names_field(s, n)
    })? {
        Some(what) => Err(Error::dependent_objects(format!(
            "cannot change attribute \"{n}\" of type {} because {what} names a field called so",
            crate::schemas::shown(name)
        ))),
        None => Ok(()),
    };
    match change {
        AttributeChange::Add(a) => {
            if place(&t, &a.name).is_some() {
                return Err(exists(&a.name));
            }
            let a = made(&*txn, reg, a)?;
            if holds(&*txn, a.ty, name)? {
                return Err(Error::invalid_table_definition(format!(
                    "composite type {} cannot be made a member of itself",
                    crate::schemas::shown(name)
                )));
            }
            // An index has the values as they were, shorter.
            used(stored_in(&*txn, name, |t, c| {
                t.primary_key.contains(&c)
                    || t.indexes.iter().any(|ix| {
                        ix.columns.contains(&c) || !ix.exprs.is_empty() || ix.predicate.is_some()
                    })
            })?)?;
            t.attributes.push(a);
        }
        AttributeChange::Drop { name: a, if_exists } => {
            let Some(i) = place(&t, a) else {
                return if *if_exists { Ok(()) } else { Err(missing(a)) };
            };
            used(stored_in(&*txn, name, |_, _| true)?)?;
            asked(a)?;
            t.attributes.remove(i);
        }
        AttributeChange::Type(a) => {
            let i = place(&t, &a.name).ok_or_else(|| missing(&a.name))?;
            let a = made(&*txn, reg, a)?;
            if holds(&*txn, a.ty, name)? {
                return Err(Error::invalid_table_definition(format!(
                    "composite type {} cannot be made a member of itself",
                    crate::schemas::shown(name)
                )));
            }
            used(stored_in(&*txn, name, |_, _| true)?)?;
            asked(&a.name)?;
            t.attributes[i] = a;
        }
        AttributeChange::Rename { from, to } => {
            let i = place(&t, from).ok_or_else(|| missing(from))?;
            if place(&t, to).is_some() {
                return Err(exists(to));
            }
            asked(from)?;
            t.attributes[i].name.clone_from(to);
        }
    }
    put(txn, &t)
}

/// Every one, each after those its attributes are of.
pub fn in_order(txn: &dyn KvTxn) -> Result<Vec<Composite>> {
    let mut rest = all(txn)?;
    let mut out: Vec<Composite> = Vec::with_capacity(rest.len());
    while !rest.is_empty() {
        let (ready, later): (Vec<_>, Vec<_>) = rest.into_iter().partition(|t| {
            t.attributes
                .iter()
                .all(|a| match a.ty.element().unwrap_or(a.ty) {
                    DataType::Composite(c) => out.iter().any(|x| x.name == c.name()),
                    _ => true,
                })
        });
        if ready.is_empty() {
            return Err(Error::internal("types made of one another"));
        }
        out.extend(ready);
        rest = later;
    }
    Ok(out)
}

/// The statements that make `a` what `b` is, or `None`: attributes would
/// have to change places.
pub fn changes(a: &Composite, b: &Composite) -> Option<Vec<String>> {
    use crate::definitions::ident;
    let find = |t: &Composite, n: &str| t.attributes.iter().position(|x| x.name == n);
    let kept: Vec<&Attribute> = (a.attributes.iter())
        .filter(|x| find(b, &x.name).is_some())
        .collect();
    let same_places = (b.attributes.iter().take(kept.len()))
        .map(|x| &x.name)
        .eq(kept.iter().map(|x| &x.name));
    if !same_places {
        return None;
    }
    let mut out = Vec::new();
    for x in &a.attributes {
        match find(b, &x.name).map(|i| &b.attributes[i]) {
            None => out.push(format!("DROP ATTRIBUTE {}", ident(&x.name))),
            Some(y) if y == x => {}
            Some(y) => out.push(format!(
                "ALTER ATTRIBUTE {} TYPE {}",
                ident(&x.name),
                y.type_text()
            )),
        }
    }
    for y in &b.attributes[kept.len()..] {
        out.push(format!(
            "ADD ATTRIBUTE {} {}",
            ident(&y.name),
            y.type_text()
        ));
    }
    Some(
        out.into_iter()
            .map(|c| format!("ALTER TYPE {} {c}", ident(&a.name)))
            .collect(),
    )
}

/// The statement that makes it, without its `;`.
pub fn definition(t: &Composite) -> String {
    use crate::definitions::ident;
    let attributes: Vec<String> = t
        .attributes
        .iter()
        .map(|a| format!("{} {}", ident(&a.name), a.type_text()))
        .collect();
    format!(
        "CREATE TYPE {} AS ({})",
        ident(&t.name),
        attributes.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn a_records_text() {
        let of = |s: &str| {
            parse(s).ok().map(|f| {
                f.into_iter()
                    .map(|x| x.unwrap_or("~".into()))
                    .collect::<Vec<_>>()
                    .join("|")
            })
        };
        assert_eq!(of("()"), Some(String::new()));
        assert_eq!(of("(1,x)").as_deref(), Some("1|x"));
        assert_eq!(of(" (1,, a ) ").as_deref(), Some("1|~| a "));
        assert_eq!(of("(,)").as_deref(), Some("~|~"));
        assert_eq!(
            of(r#"("a,b","x""y","z\"w",\)c,"")"#).as_deref(),
            Some(r#"a,b|x"y|z"w|)c|"#)
        );
        for s in ["", "1,2", "(1,2", "(1,2))", "(\"a)", "(a\\", "(1) x"] {
            assert_eq!(of(s), None, "{s}");
        }
    }
}
