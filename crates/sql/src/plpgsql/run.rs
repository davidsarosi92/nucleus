// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PL/pgSQL run (PLAN.md §M30 A8 F4).
//!
//! **Its SQL is the engine's.**  Each piece is read once by the SQL parser,
//! a name that means a variable made a parameter ([`Variables`]), and runs
//! as any statement does; an expression that is one is bound once and
//! evaluated.  What was read is kept while the catalog holds, and while
//! the records it names have the fields they had ([`Piece::fits`]).
//!
//! **Errors taken back.**  A block with handlers runs after a savepoint,
//! of the transaction and of all a session keeps beside it ([`Point`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use nucleus_kv::KvTxn;

use super::compiled::{Code, Over};
use super::{
    Argument, Block, Body, Condition, Direction, Dynamic, Gives, Handler, Kind, Level, Of, Raise,
    Raised, Rows, Slot, Sql, Statement, Step, Target, Type, What, lookup,
};
use crate::ast;
use crate::composites::Attribute;
use crate::error::{Error, Result};
use crate::expr::{Ctx, Expr};
use crate::ext::{Registry, Volatility};
use crate::parser::{Place, Variables};
use crate::routines::{Fields, Frame, Routine, RoutineKind};
use crate::session::{OutColumn, Output, Sink};
use crate::spill::{Stash, Stored};
use crate::types::{DataType, Row, Value};

/// A routine's body, its variables' types looked up.
pub(crate) struct Program {
    body: Body,
    holds: Vec<Holds>,
    /// The variables whose type alone says what they may hold: no length,
    /// scale, domain or `NOT NULL`, nor a row.
    plain: Vec<bool>,
    /// What its pieces are kept by.
    key: String,
    /// The pieces its last run ended with, for the next to begin with: as
    /// good as the program, let go of with it at a change of the catalog.
    spare: std::sync::Mutex<Pieces>,
}

/// A run's pieces, by their numbers.
type Pieces = Vec<Option<Arc<Piece>>>;

/// What a variable holds.
#[derive(Clone)]
struct Holds {
    of: Attribute,
    domain: Option<String>,
    not_null: bool,
    /// The fields of a row, …
    row: Option<Fields>,
    /// … or a record, whose fields are those of what it was given.
    record: bool,
}

impl Holds {
    fn plain(name: &str, ty: DataType) -> Holds {
        Holds {
            of: Attribute {
                name: name.to_string(),
                ty,
                max_len: None,
                numeric: None,
            },
            domain: None,
            not_null: false,
            row: None,
            record: false,
        }
    }

    /// A value of `ty`, its fields known if it is a composite one's.
    fn of_type(txn: &dyn KvTxn, name: &str, ty: DataType) -> Result<Holds> {
        let mut h = Holds::plain(name, ty);
        h.row = fields_of(txn, ty)?;
        Ok(h)
    }

    fn row(name: &str, fields: Vec<Attribute>) -> Holds {
        let mut h = Holds::plain(name, DataType::Record);
        h.row = Some(Arc::new(fields));
        h
    }

    fn record(name: &str) -> Holds {
        let mut h = Holds::plain(name, DataType::Record);
        h.record = true;
        h
    }
}

/// The fields of a composite type's values.
fn fields_of(txn: &dyn KvTxn, ty: DataType) -> Result<Option<Fields>> {
    Ok(match ty {
        DataType::Composite(c) => Some(Arc::new(crate::composites::of(txn, c)?.attributes.clone())),
        _ => None,
    })
}

/// The fields a result's columns are.
fn of_columns(columns: &[OutColumn]) -> Fields {
    let one = |c: &OutColumn| Attribute {
        name: c.name.clone(),
        ty: c.ty,
        max_len: None,
        numeric: None,
    };
    Arc::new(columns.iter().map(one).collect())
}

/// What the end of a function without `RETURN` is; of a trigger's.
const ENDS: [&str; 2] = [
    "control reached end of function without RETURN",
    "control reached end of trigger procedure without RETURN",
];

/// How `r`'s `RETURN`s are.
fn gives(r: &Routine) -> Gives {
    if r.kind == RoutineKind::Procedure {
        Gives::Procedure
    } else if !r.columns().is_empty() {
        Gives::Arguments { set: r.set }
    } else if r.fires == Some(crate::routines::Fires::Event) || r.returns.is_none() {
        Gives::Nothing
    } else if r.set {
        Gives::Set
    } else {
        Gives::Value
    }
}

/// `text`, a statement, its names looked up by the path in force.
fn resolved(txn: &dyn KvTxn, reg: &Registry, text: &str) -> Result<Option<String>> {
    let who = crate::access::current();
    let given = who
        .settings
        .get(crate::schemas::SEARCH_PATH)
        .map(String::as_str);
    if !crate::schemas::matters(txn, given, &who.user)? {
        return Ok(None);
    }
    crate::schemas::resolve(txn, reg, text, &crate::schemas::current_path())
}

/// The program of `r`'s body.
pub(crate) fn program(txn: &dyn KvTxn, reg: &Registry, r: &Routine) -> Result<Arc<Program>> {
    let who = crate::access::current();
    let path = crate::schemas::current_path();
    let key = match r.name.is_empty() {
        // (A `DO` is run once; what it runs often is planned once.)
        true => {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut h = DefaultHasher::new();
            r.body.hash(&mut h);
            let key = format!("\u{3}\0{path}\0{}\0{:x}", who.user, h.finish());
            return made(txn, reg, r, key);
        }
        false => crate::routines::body_key("\u{3}", r, &path, &who.user),
    };
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Body, &key, || {
        made(txn, reg, r, key.clone())
    })
}

/// A program read of `r`, kept by `key`.
pub(crate) fn made(
    txn: &dyn KvTxn,
    reg: &Registry,
    r: &Routine,
    key: String,
) -> Result<Arc<Program>> {
    let names: Vec<Option<&str>> = r.args.iter().map(|a| a.name.as_deref()).collect();
    let text = match r.fires {
        Some(_) => super::arguments_from_one(&r.body)?,
        None => r.body.as_str().into(),
    };
    let body = super::parse(&text, crate::schemas::plain(&r.name), &names, gives(r))?;
    let mut holds: Vec<Holds> = Vec::with_capacity(body.variables.len());
    for (i, v) in body.variables.iter().enumerate() {
        let n = &v.name;
        let mut h = match &v.what {
            Kind::Argument(a) => {
                let a = &r.args[*a];
                if r.fires.is_some() && a.ty == DataType::Record {
                    holds.push(Holds::record(n));
                    continue;
                }
                let mut h = Holds::of_type(txn, n, a.ty)?;
                h.domain = a.domain.clone();
                h
            }
            Kind::Declared { ty, .. } | Kind::CursorArgument(ty) => {
                typed(txn, reg, &body, &holds, i, ty)
                    .map_err(|e| e.with_context(&format!("the declaration of \"{n}\"")))?
            }
            Kind::Counter => Holds::plain(n, DataType::Integer),
            Kind::Found => Holds::plain(n, DataType::Bool),
            Kind::Compared => Holds::record(n),
            Kind::Cursor { .. } | Kind::State | Kind::Message => Holds::plain(n, DataType::Text),
        };
        if let Kind::Declared { not_null, .. } = &v.what {
            h.not_null = *not_null;
        }
        holds.push(h);
    }
    let plain = |h: &Holds| {
        let rows = h.record || h.row.is_some();
        let fits = h.of.max_len.is_some() || h.of.numeric.is_some();
        !(rows || fits || h.not_null || h.domain.is_some())
    };
    Ok(Arc::new(Program {
        plain: holds.iter().map(plain).collect(),
        body,
        holds,
        key,
        spare: Default::default(),
    }))
}

/// What variable `at` of type `ty` holds, those before it being `before`.
fn typed(
    txn: &dyn KvTxn,
    reg: &Registry,
    body: &Body,
    before: &[Holds],
    at: usize,
    ty: &Type,
) -> Result<Holds> {
    let name = &body.variables[at].name;
    // A table's or view's columns, by its name as written.
    let relation =
        |names: &[String]| -> Result<(String, Option<Vec<(Attribute, Option<String>)>>)> {
            let quoted: Vec<String> = names.iter().map(|n| crate::definitions::ident(n)).collect();
            let text = format!("SELECT * FROM {}", quoted.join("."));
            let text = resolved(txn, reg, &text)?.unwrap_or(text);
            let ast::Statement::Query(q) = crate::parser::parse_one(&text)? else {
                return Err(Error::internal("a query"));
            };
            let ast::SetExpr::Select(s) = &q.body else {
                return Err(Error::internal("a query"));
            };
            let [ast::TableRef::Table { schema, name, .. }] = s.from.as_slice() else {
                return Err(Error::internal("a table"));
            };
            let full = crate::schemas::with_schema(schema.as_deref(), name);
            let columns = columns_of(txn, &full)?;
            Ok((full, columns))
        };
    let missing = |names: &[String]| {
        Error::undefined_table(format!("relation \"{}\" does not exist", names.join(".")))
    };
    match ty {
        Type::Record => Ok(Holds::record(name)),
        Type::RowOf(names) => {
            let (full, columns) = relation(names)?;
            if let Some(columns) = columns {
                return Ok(Holds::row(name, columns.into_iter().map(|c| c.0).collect()));
            }
            if crate::composites::get(txn, &full)?.is_some() {
                let c = crate::composites::CompositeRef::named(&full);
                return Holds::of_type(txn, name, DataType::Composite(c));
            }
            Err(missing(names))
        }
        Type::Of(names, array) => {
            let parts: Vec<&str> = names.iter().map(String::as_str).collect();
            let scope = body.variables[at].scope;
            // (Itself is not there yet.)
            let found = lookup(&body.scopes, scope, &parts).filter(|(s, _)| *s < at);
            let mut h = match found {
                Some((s, said)) if said == parts.len() => {
                    let mut h = before[s].clone();
                    h.not_null = false;
                    h
                }
                Some((s, said)) if said + 1 == parts.len() && before[s].row.is_some() => {
                    let fields = before[s].row.as_ref().expect("just looked");
                    let f = (fields.iter())
                        .find(|a| a.name == parts[said])
                        .ok_or_else(|| no_field(&before[s].of.name, parts[said]))?;
                    let mut h = Holds::of_type(txn, name, f.ty)?;
                    h.of = f.clone();
                    h
                }
                _ => {
                    let Some((column, table)) = names.split_last().filter(|(_, t)| !t.is_empty())
                    else {
                        return Err(Error::undefined_object(format!(
                            "variable \"{}\" does not exist",
                            names.join(".")
                        )));
                    };
                    let columns = relation(table)?.1.ok_or_else(|| missing(table))?;
                    let (a, domain) = columns
                        .into_iter()
                        .find(|(a, _)| a.name == *column)
                        .ok_or_else(|| {
                            Error::undefined_column(format!(
                                "column \"{column}\" of relation \"{}\" does not exist",
                                table.join(".")
                            ))
                        })?;
                    let mut h = Holds::of_type(txn, name, a.ty)?;
                    h.of = a;
                    h.domain = domain;
                    h
                }
            };
            h.of.name = name.clone();
            if *array {
                let ty =
                    h.of.ty
                        .array_of()
                        .ok_or_else(|| Error::feature("arrays of arrays are not supported"))?;
                h = Holds::plain(name, ty);
            }
            Ok(h)
        }
        Type::Sql(t) => {
            if t.text.eq_ignore_ascii_case("refcursor") {
                return Ok(Holds::plain(name, DataType::Text));
            }
            let text = format!("SELECT NULL::{}", t.text);
            let text = resolved(txn, reg, &text)?.unwrap_or(text);
            let ast::Statement::Query(q) = crate::parser::parse_one(&text)? else {
                return Err(Error::syntax(format!("\"{}\" is no type", t.text)));
            };
            let Some(ast::Expr::Cast { ty, typmod, .. }) = crate::routines::only_expression(&q)
            else {
                return Err(Error::syntax(format!("\"{}\" is no type", t.text)));
            };
            if let Some(full) = crate::routines::relation_of(txn, reg, ty)? {
                let columns = columns_of(txn, &full)?.unwrap_or_default();
                return Ok(Holds::row(name, columns.into_iter().map(|c| c.0).collect()));
            }
            let mut ty = ty.clone();
            let (mut max_len, mut numeric) = (typmod.max_len, typmod.numeric);
            let domain = crate::usertypes::settle(txn, &mut ty, &mut max_len, &mut numeric)?;
            let ty = crate::binder::column_type(txn, reg, &ty)?;
            let mut h = Holds::of_type(txn, name, ty)?;
            h.domain = domain;
            (h.of.max_len, h.of.numeric) = (max_len, numeric);
            Ok(h)
        }
    }
}

/// The columns of a table or a view, each with its domain.
fn columns_of(txn: &dyn KvTxn, name: &str) -> Result<Option<Vec<(Attribute, Option<String>)>>> {
    if let Some(t) = crate::catalog::get_table(txn, name)? {
        let one = |c: crate::catalog::Column| {
            let a = Attribute {
                name: c.name,
                ty: c.ty,
                max_len: c.max_len,
                numeric: c.numeric,
            };
            (a, c.domain)
        };
        return Ok(Some(t.columns.into_iter().map(one).collect()));
    }
    let of_view = |(name, ty)| {
        let a = Attribute {
            name,
            ty,
            max_len: None,
            numeric: None,
        };
        (a, None)
    };
    Ok(crate::views::get(txn, name)?.map(|v| v.columns.into_iter().map(of_view).collect()))
}

fn no_field(record: &str, field: &str) -> Error {
    Error::undefined_column(format!("record \"{record}\" has no field \"{field}\""))
}

fn not_assigned(record: &str) -> Error {
    Error::prerequisite(format!("record \"{record}\" is not assigned yet"))
        .with_detail("The tuple structure of a not-yet-assigned record is indeterminate.")
}

/// Reads `r`'s body as it is made: its variables' types are there, its SQL
/// is SQL, and it writes no other system.  (What its statements name may
/// come later, as in PostgreSQL.)
pub(crate) fn check(txn: &dyn KvTxn, reg: &Registry, r: &Routine) -> Result<()> {
    let p = made(txn, reg, r, String::new())?;
    let run = Run::new(reg, r, p.clone());
    for s in &p.body.pieces {
        if s.of == Of::Type {
            continue;
        }
        let stmt = run.read(txn, s).map(|(stmt, ..)| stmt);
        let stmt = match stmt {
            Ok(s) => s,
            // (Names are looked up as it runs.)
            Err(e) if e.code != "42601" && e.code != "0A000" => continue,
            Err(e) => return Err(e.with_context(&format!("line {} of the body", s.line))),
        };
        run.frame_of(&[])
            .enter(|| crate::foreign_write::refused(txn, &stmt))?;
    }
    Ok(())
}

/// A piece of SQL read.
struct Piece {
    stmt: ast::Statement,
    height: usize,
    /// Its parameters.
    used: Vec<Used>,
    /// The records it names, and the fields they had.
    seen: Vec<(Slot, Option<Fields>)>,
    frame: Arc<Frame>,
    key: Option<String>,
    /// It bound, if it is one expression.
    expr: Option<(Expr, Option<DataType>)>,
    /// That calls a routine that may write.
    writes: bool,
    /// That reads its parameters alone: it calls nothing that may read or
    /// write, so it needs no statement of its own around it.
    alone: bool,
    /// It compiled, where it could be.
    code: Option<Code>,
    /// Where a `CALL` puts what each of the procedure's `OUT` arguments is.
    outs: Vec<Option<Slot>>,
}

/// Whether `x` reads its parameters alone ([`Piece::alone`]).
fn by_itself(x: &Expr) -> bool {
    let mut alone = !x.has_subquery();
    x.walk(&mut |x| {
        if let Expr::Call(f, _) = x {
            alone &= f.volatility() == Volatility::Immutable && f.routine().is_none();
        }
    });
    alone
}

/// Whether `v` is a value of `ty` as it is, of the types most variables are.
#[inline]
fn is_of(v: &Value, ty: DataType) -> bool {
    match (v, ty) {
        (Value::Int(n), DataType::Integer) => i32::try_from(*n).is_ok(),
        (Value::Int(_), DataType::BigInt)
        | (Value::Bool(_), DataType::Bool)
        | (Value::Float(_), DataType::Float)
        | (Value::Numeric(_), DataType::Numeric)
        | (Value::Text(_), DataType::Text) => true,
        _ => false,
    }
}

/// A variable a piece reads, or a field of one.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Used {
    pub(super) slot: Slot,
    pub(super) field: Option<usize>,
    pub(super) ty: DataType,
}

impl Piece {
    /// Whether the records are still what it was read for.
    fn fits(&self, fields: &[Option<Fields>]) -> bool {
        self.seen
            .iter()
            .all(|(slot, was)| match (was, &fields[*slot]) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                (None, None) => true,
                _ => false,
            })
    }
}

/// The variables as a piece names them.
struct Reader<'a> {
    program: &'a Program,
    fields: &'a [Option<Fields>],
    scope: usize,
    used: Vec<Used>,
    seen: Vec<(Slot, Option<Fields>)>,
}

impl Reader<'_> {
    fn place(&mut self, slot: Slot, field: Option<usize>, ty: DataType) -> usize {
        let u = Used { slot, field, ty };
        if let Some(i) = self.used.iter().position(|x| *x == u) {
            return i;
        }
        self.used.push(u);
        self.used.len() - 1
    }

    /// The fields of the record or row `slot`; noted.
    fn of(&mut self, slot: Slot) -> Option<Fields> {
        let f = self.fields[slot].clone();
        if self.program.holds[slot].record && !self.seen.iter().any(|(s, _)| *s == slot) {
            self.seen.push((slot, f.clone()));
        }
        f
    }

    fn found(&self, names: &[&str]) -> Option<(Slot, usize)> {
        lookup(&self.program.body.scopes, self.scope, names)
    }
}

impl Variables for Reader<'_> {
    fn meant(&mut self, names: &[&str]) -> Option<Place> {
        let (slot, said) = self.found(names)?;
        let h = &self.program.holds[slot];
        match names[said..] {
            [] => {
                self.of(slot);
                Some(Ok(self.place(slot, None, h.of.ty)))
            }
            [field] if h.record || h.row.is_some() => {
                let Some(fields) = self.of(slot) else {
                    return Some(Err(Box::new(not_assigned(&h.of.name))));
                };
                Some(match fields.iter().position(|a| a.name == field) {
                    Some(i) => Ok(self.place(slot, Some(i), fields[i].ty)),
                    None => Err(Box::new(no_field(&h.of.name, field))),
                })
            }
            _ => None,
        }
    }

    fn argument(&mut self, n: usize) -> Result<usize> {
        let of = |v: &super::Variable| matches!(v.what, Kind::Argument(_));
        let slot = n.wrapping_sub(1);
        if !self.program.body.variables.get(slot).is_some_and(of) {
            return Err(Error::undefined_parameter(format!(
                "there is no parameter ${n}"
            )));
        }
        Ok(self.place(slot, None, self.program.holds[slot].of.ty))
    }

    fn fields(&mut self, name: &str) -> Option<Result<Vec<(String, usize)>>> {
        let (slot, _) = self.found(&[name])?;
        let h = &self.program.holds[slot];
        if !h.record && h.row.is_none() {
            return None;
        }
        let Some(fields) = self.of(slot) else {
            return Some(Err(not_assigned(&h.of.name)));
        };
        let one = |(i, a): (usize, &Attribute)| (a.name.clone(), self.place(slot, Some(i), a.ty));
        Some(Ok(fields.iter().enumerate().map(one).collect()))
    }

    fn conflict(&self) -> super::Conflict {
        self.program.body.conflict
    }
}

/// How a statement ends.
enum Flow {
    Next,
    /// `EXIT`, `CONTINUE` (`again`) of the loop or block of the label, or
    /// of the innermost loop.
    Leave {
        again: bool,
        label: Option<String>,
    },
    Return,
}

/// What a loop does after its body.
enum After {
    Again,
    Done,
    Out(Flow),
}

fn after(f: Flow, own: &Option<String>) -> After {
    match f {
        Flow::Next => After::Again,
        Flow::Leave { again, label } if label.is_none() || label == *own => match again {
            true => After::Again,
            false => After::Done,
        },
        f => After::Out(f),
    }
}

/// A value, its type if known, and its fields' names if it is a record.
struct Given {
    value: Value,
    ty: Option<DataType>,
    fields: Option<Fields>,
}

/// A result kept to be read.
struct Kept {
    fields: Fields,
    rows: Stored,
}

/// A sink that keeps rows, on disk past the statement's memory.
#[derive(Default)]
struct Keep {
    columns: Option<Vec<OutColumn>>,
    rows: Stash,
}

impl Sink for Keep {
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.columns = Some(columns.to_vec());
        Ok(())
    }

    fn row(&mut self, row: Row) -> Result<std::ops::ControlFlow<()>> {
        self.rows.push(row)?;
        Ok(std::ops::ControlFlow::Continue(()))
    }
}

/// An open cursor.
struct Cursor {
    fields: Fields,
    rows: Rc<Stored>,
    /// Where it is: before the first row at 0, on the nth at n, after the
    /// last past them.
    at: usize,
    /// The rows after that.
    next: Option<Box<dyn Iterator<Item = Result<Row>>>>,
    scroll: Option<bool>,
}

impl Cursor {
    /// Goes to `to`: the row there, if one is.
    fn go(&mut self, to: i128) -> Result<Option<Row>> {
        let n = self.rows.len();
        let to = to.clamp(0, n as i128 + 1) as usize;
        if self.scroll == Some(false) && to < self.at {
            return Err(Error::prerequisite("cursor can only scan forward")
                .with_hint("Declare it with SCROLL option to enable backward scan."));
        }
        if to == 0 || to > n {
            (self.at, self.next) = (to, None);
            return Ok(None);
        }
        // (Backwards: read again from the first.)
        let (mut from, mut rows) = match self.next.take() {
            Some(rows) if to > self.at => (self.at, rows),
            _ => (0, self.rows.iter()),
        };
        let row = loop {
            let row = rows
                .next()
                .ok_or_else(|| Error::internal("a cursor's row"))??;
            from += 1;
            if from == to {
                break row;
            }
        };
        (self.at, self.next) = (to, Some(rows));
        Ok(Some(row))
    }
}

/// The cursors open, by name, and how many routines run: a cursor lives as
/// long as the outermost.
#[derive(Default)]
struct Cursors {
    open: HashMap<String, Cursor>,
    running: usize,
    named: u64,
}

thread_local! {
    static CURSORS: RefCell<Cursors> = RefCell::new(Cursors::default());
}

/// A routine runs: till this is dropped.
struct Running;

impl Running {
    fn new() -> Running {
        CURSORS.with(|c| c.borrow_mut().running += 1);
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        CURSORS.with(|c| {
            let mut c = c.borrow_mut();
            c.running -= 1;
            if c.running == 0 {
                c.open.clear();
            }
        });
    }
}

/// A savepoint of the transaction and of what the session keeps of it.
struct Point {
    foreign: Option<usize>,
    deferred: Option<usize>,
    claims: Option<usize>,
    locks: Option<usize>,
    sends: Option<usize>,
}

impl Point {
    fn set(txn: &mut dyn KvTxn) -> Result<Point> {
        txn.savepoint()?;
        let foreign = crate::foreign::current(|h| {
            let at = h.depth();
            h.savepoint().map(|()| at)
        });
        Ok(Point {
            foreign: foreign.transpose()?,
            deferred: crate::deferred::current(|d| {
                d.savepoint();
                d.depth() - 1
            }),
            claims: crate::claims::current(|c| {
                c.savepoint();
                c.depth() - 1
            }),
            locks: crate::advisory::current(|l| {
                l.savepoint();
                l.depth() - 1
            }),
            sends: crate::notify::current(|n| {
                n.savepoint();
                n.depth() - 1
            }),
        })
    }

    /// Everything since taken back.
    fn back(&self, txn: &mut dyn KvTxn) -> Result<()> {
        txn.rollback_to_savepoint()?;
        if let Some(at) = self.foreign {
            crate::foreign::current(|h| h.rollback_to(at)).transpose()?;
        }
        if let Some(at) = self.deferred {
            crate::deferred::current(|d| d.rollback_to(at));
        }
        if let Some(at) = self.claims {
            crate::claims::current(|c| c.rollback_to(at));
        }
        if let Some(at) = self.locks {
            crate::advisory::current(|l| l.rollback_to(at));
        }
        if let Some(at) = self.sends {
            crate::notify::current(|n| n.rollback_to(at));
        }
        // (What the catalog's cache read since may be gone.)
        crate::catalog_cache::changed();
        self.release(txn)
    }

    /// It is gone, what was done since stays.
    fn release(&self, txn: &mut dyn KvTxn) -> Result<()> {
        txn.release_savepoint();
        if let Some(at) = self.foreign {
            crate::foreign::current(|h| h.release(at)).transpose()?;
        }
        if let Some(at) = self.deferred {
            crate::deferred::current(|d| d.release(at));
        }
        if let Some(at) = self.claims {
            crate::claims::current(|c| c.release(at));
        }
        if let Some(at) = self.locks {
            crate::advisory::current(|l| l.release(at));
        }
        if let Some(at) = self.sends {
            crate::notify::current(|n| n.release(at));
        }
        Ok(())
    }
}

/// Whether `c` is what `code` is.
fn is(c: &Condition, code: &str) -> bool {
    // (`22000` is any of its class.)
    let of =
        |state: &str| state == code || (state.ends_with("000") && state.get(..2) == code.get(..2));
    match c {
        Condition::Others => !matches!(code, "57014" | "P0004"),
        Condition::State(s) => of(s),
        Condition::Named(n) => crate::conditions::named(n).any(of),
    }
}

/// A run of a routine's body.
struct Run<'r> {
    reg: &'r Registry,
    routine: &'r Routine,
    program: Arc<Program>,
    values: Vec<Value>,
    /// The fields each record or row has now.
    fields: Vec<Option<Fields>>,
    pieces: Pieces,
    /// Whether they may be given back to the program: read of the catalog
    /// it was read of.
    lent: bool,
    /// The room an expression's parameters are given in, kept.
    given: Vec<Value>,
    /// [`crate::catalog_cache::epoch`] as `pieces` were read.
    epoch: u64,
    domains: HashMap<Slot, Arc<crate::usertypes::Held>>,
    found: Slot,
    rows: Vec<Row>,
    /// How many columns a row returned has.
    width: usize,
    /// `ROW_COUNT`.
    count: u64,
    /// The errors being handled, the innermost last.
    handled: Vec<Error>,
    /// The error on its way says where it came about.
    placed: bool,
}

/// Runs `r`, its arguments' values `args`: the rows it returns, their
/// values as they are.
pub(crate) fn run(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    r: &Routine,
    args: &[Value],
) -> Result<Vec<Row>> {
    let program = program(&*txn, reg, r)?;
    let mut run = Run::new(reg, r, program);
    let mut args = args.iter();
    for (i, a) in r.args.iter().enumerate() {
        if a.mode.given()
            && let Some(v) = args.next()
        {
            run.values[i] = v.clone();
        }
    }
    let _running = Running::new();
    run.all(txn)
}

/// Runs `r`, a trigger's function ([`crate::routines::told`]), for `of`: what
/// it returns.
pub(crate) fn fired(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    r: &Routine,
    of: &str,
    records: Vec<(Option<Row>, Fields)>,
    rest: Vec<Value>,
) -> Result<Option<Value>> {
    // (Its pieces are read for the fields of the table's rows.)
    let (path, who) = (crate::schemas::current_path(), crate::access::current());
    let key = crate::routines::body_key("\u{3}", r, &path, &who.user) + "\0" + of;
    let part = crate::catalog_cache::Part::Body;
    let program =
        crate::catalog_cache::memo(&*txn, part, &key, || made(&*txn, reg, r, key.clone()))?;
    let mut run = Run::new(reg, r, program);
    let mut slot = 0;
    for (row, fields) in records {
        if let Some(row) = row {
            run.values[slot] = Value::Record(row.into());
        }
        run.fields[slot] = Some(fields);
        slot += 1;
    }
    for v in rest {
        run.values[slot] = v;
        slot += 1;
    }
    let _running = Running::new();
    let rows = run.all(txn)?;
    Ok(rows.into_iter().next().and_then(|mut r| r.pop()))
}

impl<'r> Run<'r> {
    fn new(reg: &'r Registry, routine: &'r Routine, program: Arc<Program>) -> Run<'r> {
        let n = program.holds.len();
        let mut values = vec![Value::Null; n];
        let found = program
            .body
            .variables
            .iter()
            .position(|v| v.what == Kind::Found)
            .unwrap_or(0);
        values[found] = Value::Bool(false);
        // (Empty where a run of it is under way, or none ended.)
        let mut pieces = match crate::triggers::has_transitions() {
            true => Vec::new(),
            false => std::mem::take(&mut *program.spare.lock().unwrap_or_else(|e| e.into_inner())),
        };
        pieces.resize(program.body.pieces.len(), None);
        Run {
            reg,
            routine,
            values,
            fields: program.holds.iter().map(|h| h.row.clone()).collect(),
            pieces,
            lent: !crate::triggers::has_transitions(),
            given: Vec::new(),
            epoch: crate::catalog_cache::epoch(),
            domains: HashMap::new(),
            found,
            rows: Vec::new(),
            width: 0,
            count: 0,
            handled: Vec::new(),
            placed: false,
            program,
        }
    }

    fn all(&mut self, txn: &mut dyn KvTxn) -> Result<Vec<Row>> {
        let program = self.program.clone();
        let gives = gives(self.routine);
        self.width = self.routine.width(&*txn)?;
        let flow = self.block(txn, &program.body.block).map_err(|e| {
            self.place(
                e,
                program.body.block.body.first().map_or(1, |s| s.line),
                "statement block",
            )
        })?;
        match (gives, flow) {
            (Gives::Value, Flow::Return)
            | (Gives::Set | Gives::Arguments { set: true } | Gives::Nothing, _) => {}
            (Gives::Value, _) => {
                return Err(Error::with_state(
                    "2F005",
                    ENDS[usize::from(self.routine.fires.is_some())],
                )
                .with_context(&format!("PL/pgSQL function {}", self.name())));
            }
            (Gives::Arguments { set: false } | Gives::Procedure, _) => {
                let row = self.returned_arguments();
                if !row.is_empty() {
                    self.rows.push(row);
                }
            }
        }
        if self.lent && self.epoch == crate::catalog_cache::epoch() {
            let pieces = std::mem::take(&mut self.pieces);
            *program.spare.lock().unwrap_or_else(|e| e.into_inner()) = pieces;
        }
        Ok(std::mem::take(&mut self.rows))
    }

    /// What its `OUT` arguments are.
    fn returned_arguments(&self) -> Row {
        let all = self.routine.args.iter().zip(&self.values);
        all.filter(|(a, _)| a.mode.returned())
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn name(&self) -> String {
        match self.routine.name.is_empty() {
            true => "inline_code_block".into(),
            false => self.routine.signature().replace(", ", ","),
        }
    }

    /// `e` with where it came about, once.
    fn place(&mut self, e: Error, line: usize, what: &str) -> Error {
        if std::mem::replace(&mut self.placed, true) {
            return e;
        }
        let name = self.name();
        e.with_context(&format!("PL/pgSQL function {name} line {line} at {what}"))
    }

    // ------------------------------------------------------------ its SQL

    fn frame_of(&self, used: &[Used]) -> Arc<Frame> {
        Frame::of_values(
            used.iter()
                .map(|u| {
                    let whole = u.field.is_none() && u.ty == DataType::Record;
                    (Some(u.ty), self.fields[u.slot].clone().filter(|_| whole))
                })
                .collect(),
        )
    }

    /// `s` read: its statement, height, parameters, and the records seen.
    #[allow(clippy::type_complexity)]
    fn read(
        &self,
        txn: &dyn KvTxn,
        s: &Sql,
    ) -> Result<(
        ast::Statement,
        usize,
        Vec<Used>,
        Vec<(Slot, Option<Fields>)>,
    )> {
        let text = s.statement();
        let named = resolved(txn, self.reg, &text)?;
        let mut r = Reader {
            program: &self.program,
            fields: &self.fields,
            scope: s.scope,
            used: Vec::new(),
            seen: Vec::new(),
        };
        let (stmt, height) =
            crate::parser::parse_with_variables(named.as_deref().unwrap_or(&text), &mut r)?;
        crate::routines::allowed(self.routine, &stmt)?;
        Ok((stmt, height, r.used, r.seen))
    }

    fn piece(&mut self, txn: &dyn KvTxn, s: &Sql) -> Result<Arc<Piece>> {
        let epoch = crate::catalog_cache::epoch();
        if self.epoch != epoch {
            self.epoch = epoch;
            self.lent = false;
            self.pieces.iter_mut().for_each(|p| *p = None);
        }
        if let Some(p) = &self.pieces[s.id]
            && p.fits(&self.fields)
        {
            return Ok(p.clone());
        }
        let key = crate::routines::numbered(&self.program.key, s.id);
        let key = match crate::triggers::has_transitions() {
            true => key + "\0\u{1}",
            false => key,
        };
        let p = if self.routine.name.is_empty() {
            self.piece_of(txn, s, key)?
        } else {
            crate::catalog_cache::memo_fitting(
                txn,
                crate::catalog_cache::Part::Piece,
                &key,
                |p: &Arc<Piece>| p.fits(&self.fields),
                || self.piece_of(txn, s, key.clone()),
            )?
        };
        self.pieces[s.id] = Some(p.clone());
        Ok(p)
    }

    fn piece_of(&self, txn: &dyn KvTxn, s: &Sql, mut key: String) -> Result<Arc<Piece>> {
        let (stmt, height, used, seen) = self.read(txn, s)?;
        crate::routines::room(height)?;
        let frame = self.frame_of(&used);
        // (A plan is of its parameters' types: a record's field may be of
        // another the next time.)
        for u in &used {
            key.push_str(&format!("\0{:?}", u.ty));
        }
        let mut writes = false;
        let mut expr = None;
        if s.of == Of::Expression
            && let ast::Statement::Query(q) = &stmt
            && let Some(e) = crate::routines::only_expression(q)
        {
            // (One that is none — a set, an aggregate — runs as a query,
            // which says so where it cannot be.)
            let bound;
            (bound, writes) = frame.enter(|| {
                crate::routines::binding(|| {
                    crate::binder::Binder::new(txn, self.reg)
                        .checked()
                        .expr(e, &Default::default())
                })
            });
            let kept =
                |(x, _): &(Expr, _)| !crate::triggers::has_transitions() || !x.has_subquery();
            expr = bound.ok().filter(kept);
        }
        let alone = expr.as_ref().is_some_and(|(x, _)| by_itself(x));
        let code = expr.as_ref().filter(|_| alone && !writes);
        let code = code.and_then(|(x, _)| Code::of(x, &used));
        let mut outs = Vec::new();
        if let ast::Statement::Call { name, args } = &stmt {
            outs = frame.enter(|| self.outs(txn, name, args, &used))?;
        }
        Ok(Arc::new(Piece {
            stmt,
            height,
            used,
            seen,
            frame,
            key: Some(key),
            expr,
            writes,
            alone,
            code,
            outs,
        }))
    }

    /// The variables a `CALL`'s `OUT` arguments are given to.
    fn outs(
        &self,
        txn: &dyn KvTxn,
        name: &str,
        args: &[ast::Expr],
        used: &[Used],
    ) -> Result<Vec<Option<Slot>>> {
        let (r, _) = crate::binder::Binder::new(txn, self.reg).procedure(name, args)?;
        let mut outs = Vec::new();
        for (i, a) in r.called().enumerate() {
            if !a.mode.returned() {
                continue;
            }
            let given = args
                .iter()
                .enumerate()
                .find(|(j, x)| match x.as_argument() {
                    (Some(n), ..) => a.name.as_deref() == Some(n),
                    (None, ..) => *j == i,
                });
            let slot = match given.map(|(_, x)| x.as_argument().2) {
                None => None,
                Some(ast::Expr::Variable { place: Ok(p), .. }) if used[*p].field.is_none() => {
                    Some(used[*p].slot)
                }
                Some(ast::Expr::Param(p)) if used[p - 1].field.is_none() => Some(used[p - 1].slot),
                Some(_) => {
                    return Err(Error::syntax(format!(
                        "procedure parameter \"{}\" is an output parameter but corresponding \
                         argument is not writable",
                        a.name.as_deref().unwrap_or_default()
                    )));
                }
            };
            outs.push(slot);
        }
        Ok(outs)
    }

    fn param(&self, u: &Used) -> Value {
        match (&self.values[u.slot], u.field) {
            (v, None) => v.clone(),
            (Value::Record(f), Some(i)) => f.get(i).cloned().unwrap_or(Value::Null),
            (_, Some(_)) => Value::Null,
        }
    }

    fn params(&self, used: &[Used]) -> Vec<Value> {
        used.iter().map(|u| self.param(u)).collect()
    }

    /// The value of an expression.
    fn eval(&mut self, txn: &mut dyn KvTxn, s: &Sql) -> Result<Given> {
        if let Some((value, ty)) = self.compiled(&*txn, s, Code::value) {
            return Ok(Given {
                value,
                ty,
                fields: None,
            });
        }
        let r = self.eval_plain(txn, s);
        r.map_err(|e| match self.placed {
            true => e,
            false => e.with_context(&format!("PL/pgSQL expression \"{}\"", s.text)),
        })
    }

    /// What `f` says of the compiled expression `s`, with its type; `None`:
    /// it is to be evaluated as it was bound ([`eval_plain`](Self::eval_plain)).
    #[inline]
    fn compiled<T>(
        &self,
        txn: &dyn KvTxn,
        s: &Sql,
        f: impl FnOnce(&Code, &Over) -> Option<T>,
    ) -> Option<(T, Option<DataType>)> {
        /// How high an expression may be that asks for no room of its own:
        /// far within what its routine left ([`crate::routines::room`]).
        const LOW: usize = 16;
        let p = self.pieces[s.id].as_deref()?;
        let code = p.code.as_ref()?;
        if self.epoch != crate::catalog_cache::epoch() || !p.fits(&self.fields) {
            return None;
        }
        if !(code.light && p.height <= LOW) {
            crate::routines::room(p.height).ok()?;
        }
        let at = Over {
            txn,
            reg: self.reg,
            values: &self.values,
        };
        Some((f(code, &at)?, p.expr.as_ref()?.1))
    }

    fn eval_plain(&mut self, txn: &mut dyn KvTxn, s: &Sql) -> Result<Given> {
        let p = self.piece(&*txn, s)?;
        let Some((x, ty)) = &p.expr else {
            return self.eval_query(txn, &p);
        };
        if p.writes {
            crate::routines::may_write()?;
        }
        // (A variable alone, a constant: as they are.)
        let value = match x {
            Expr::Literal(v) => v.clone(),
            Expr::Param(i) => self.param(&p.used[*i]),
            x => {
                crate::routines::room(p.height)?;
                let mut params = std::mem::take(&mut self.given);
                params.extend(p.used.iter().map(|u| self.param(u)));
                let reg = self.reg;
                let value = |txn: &mut dyn KvTxn| {
                    let ctx = Ctx::new(&*txn, reg, &params);
                    x.eval(&crate::exec::env(&Vec::new(), &ctx, None))
                };
                let value = match p.alone {
                    true => value(txn),
                    false => crate::routines::statement(txn, reg, value),
                };
                params.clear();
                self.given = params;
                value?
            }
        };
        let fields = match (x, ty) {
            (Expr::Param(i), Some(DataType::Record)) if p.used[*i].field.is_none() => {
                self.fields[p.used[*i].slot].clone()
            }
            _ => None,
        };
        Ok(Given {
            value,
            ty: *ty,
            fields,
        })
    }

    /// An expression that is a query's (`x := a FROM t WHERE …`).
    fn eval_query(&mut self, txn: &mut dyn KvTxn, p: &Piece) -> Result<Given> {
        let kept = self.query_of(txn, p)?;
        if kept.fields.len() != 1 {
            return Err(Error::syntax(format!(
                "query returned {} columns",
                kept.fields.len()
            )));
        }
        if kept.rows.len() > 1 {
            return Err(Error::cardinality("query returned more than one row"));
        }
        let ty = kept.fields[0].ty;
        let row = kept.rows.into_iter().next().transpose()?;
        Ok(Given {
            value: row.map_or(Value::Null, |mut r| r.swap_remove(0)),
            ty: Some(ty),
            fields: None,
        })
    }

    /// `s` as a truth: `NULL` is none.
    fn truth(&mut self, txn: &mut dyn KvTxn, s: &Sql) -> Result<bool> {
        if let Some((holds, _)) = self.compiled(&*txn, s, Code::holds) {
            return Ok(holds);
        }
        let g = self.eval(txn, s)?;
        match g.value {
            Value::Bool(b) => Ok(b),
            Value::Null => Ok(false),
            v => Ok(v.cast(DataType::Bool)? == Value::Bool(true)),
        }
    }

    /// `s` as an integer (`None`: `NULL`).
    fn integer(&mut self, txn: &mut dyn KvTxn, s: &Sql) -> Result<Option<i64>> {
        match self.eval(txn, s)?.value.cast(DataType::Integer)? {
            Value::Int(n) => Ok(Some(n)),
            _ => Ok(None),
        }
    }

    /// `s` as a text, as a message shows it.
    fn shown(&mut self, txn: &mut dyn KvTxn, s: &Sql) -> Result<Option<String>> {
        Ok(match self.eval(txn, s)?.value {
            Value::Null => None,
            Value::Text(s) => Some(s),
            v => Some(v.render()),
        })
    }

    /// Runs a piece that is a statement: what it gave, and its rows.
    fn execute(
        &mut self,
        txn: &mut dyn KvTxn,
        p: &Piece,
        params: &[Value],
        sink: &mut Keep,
    ) -> Result<Output> {
        if self.routine.volatility != Volatility::Volatile && !crate::session::read_only(&p.stmt) {
            return Err(Error::feature(format!(
                "a statement that writes in a non-volatile function ({})",
                self.name()
            ))
            .with_hint("Declare it VOLATILE."));
        }
        crate::routines::room(p.height)?;
        p.frame.enter(|| {
            crate::catalog_cache::with_text(&p.stmt, p.key.as_deref(), || {
                crate::session::execute(txn, self.reg, &p.stmt, params, sink)
            })
        })
    }

    /// The rows of a piece; `42601` if it has none to give.
    fn query_of(&mut self, txn: &mut dyn KvTxn, p: &Piece) -> Result<Kept> {
        let params = self.params(&p.used);
        self.query_with(txn, p, &params)
    }

    fn query_with(&mut self, txn: &mut dyn KvTxn, p: &Piece, params: &[Value]) -> Result<Kept> {
        let mut sink = Keep::default();
        let out = self.execute(txn, p, params, &mut sink)?;
        kept(out, sink)?.ok_or_else(|| Error::syntax("the statement returns no rows"))
    }

    /// Reads `d`'s text and runs it: each statement, the last one's result.
    fn dynamic(&mut self, txn: &mut dyn KvTxn, d: &Dynamic) -> Result<(Output, Keep)> {
        let Some(text) = self.shown(txn, &d.text)? else {
            return Err(Error::null_value(
                "query string argument of EXECUTE is null",
            ));
        };
        let (mut params, mut types) = (Vec::new(), Vec::new());
        for u in &d.using {
            let g = self.eval(txn, u)?;
            types.push((g.ty, g.fields));
            params.push(g.value);
        }
        let frame = Frame::of_values(types);
        let r = self.dynamic_text(txn, &text, &frame, &params);
        r.map_err(|e| match self.placed {
            true => e,
            false => e.with_context(&format!("SQL statement \"{text}\"")),
        })
    }

    fn dynamic_text(
        &mut self,
        txn: &mut dyn KvTxn,
        text: &str,
        frame: &Arc<Frame>,
        params: &[Value],
    ) -> Result<(Output, Keep)> {
        let named = resolved(&*txn, self.reg, text)?;
        let (statements, height) = crate::parser::parse_body(named.as_deref().unwrap_or(text))?;
        let mut last = None;
        for stmt in statements {
            use crate::ast::Statement as S;
            if matches!(
                stmt,
                S::Begin(_)
                    | S::Commit
                    | S::Rollback
                    | S::Savepoint(_)
                    | S::RollbackTo(_)
                    | S::Release(_)
            ) {
                return Err(Error::feature(
                    "EXECUTE of transaction commands is not implemented",
                ));
            }
            crate::routines::allowed(self.routine, &stmt)?;
            let p = Piece {
                stmt,
                height,
                used: Vec::new(),
                seen: Vec::new(),
                frame: frame.clone(),
                key: None,
                expr: None,
                writes: false,
                alone: false,
                code: None,
                outs: Vec::new(),
            };
            let mut sink = Keep::default();
            let out = self.execute(txn, &p, params, &mut sink)?;
            last = Some((out, sink));
        }
        Ok(last.unwrap_or_else(|| (Output::Command(String::new()), Keep::default())))
    }

    /// The rows a loop, a cursor or `RETURN QUERY` reads.
    fn rows_of(&mut self, txn: &mut dyn KvTxn, r: &Rows) -> Result<Kept> {
        match r {
            Rows::Query(s) => {
                let p = self.piece(&*txn, s)?;
                self.query_of(txn, &p).map_err(|e| self.in_statement(e, s))
            }
            Rows::Dynamic(d) => {
                let (out, sink) = self.dynamic(txn, d)?;
                kept(out, sink)?.ok_or_else(|| Error::syntax("the statement returns no rows"))
            }
            Rows::Cursor(..) => Err(Error::internal("a cursor's rows")),
        }
    }

    fn in_statement(&self, e: Error, s: &Sql) -> Error {
        match self.placed {
            true => e,
            false => e.with_context(&format!("SQL statement \"{}\"", s.text.trim_end())),
        }
    }

    // ------------------------------------------------------- its variables

    /// Gives variable `slot` the value `g`.
    fn put(&mut self, txn: &dyn KvTxn, slot: Slot, g: Given) -> Result<()> {
        // (Of the variable's own type already.)
        if self.program.plain[slot] && is_of(&g.value, self.program.holds[slot].of.ty) {
            self.values[slot] = g.value;
            return Ok(());
        }
        let program = self.program.clone();
        let h = &program.holds[slot];
        if h.record {
            let (value, fields) = match g.value {
                Value::Null => (Value::Null, None),
                Value::Record(f) => {
                    let fields = match (g.fields, g.ty) {
                        (Some(f), _) => f,
                        (None, Some(ty @ DataType::Composite(_))) => {
                            fields_of(txn, ty)?.expect("a composite type")
                        }
                        _ => Arc::new(unnamed(&f)),
                    };
                    (Value::Record(f), Some(fields))
                }
                _ => {
                    return Err(Error::type_mismatch(
                        "cannot assign non-composite value to a record variable",
                    ));
                }
            };
            self.values[slot] = value;
            self.set_fields(slot, fields);
            return Ok(());
        }
        let value = match &h.row {
            Some(row) => as_row(txn, row, h.of.ty, g.value)?,
            None => h.of.value(txn, g.value)?,
        };
        self.keep(txn, slot, h, value)
    }

    /// `value`, of `slot`'s type, if it may be there.
    fn keep(&mut self, txn: &dyn KvTxn, slot: Slot, h: &Holds, value: Value) -> Result<()> {
        if h.not_null && value.is_null() {
            return Err(Error::null_value(format!(
                "null value cannot be assigned to variable \"{}\" declared NOT NULL",
                h.of.name
            )));
        }
        if let Some(d) = &h.domain {
            let held = match self.domains.get(&slot) {
                Some(h) => h.clone(),
                None => {
                    let held = Arc::new(crate::usertypes::Held::of(txn, self.reg, d)?);
                    self.domains.insert(slot, held.clone());
                    held
                }
            };
            held.hold(&value, &Ctx::new(txn, self.reg, &[]))?;
        }
        self.values[slot] = value;
        Ok(())
    }

    fn set_fields(&mut self, slot: Slot, fields: Option<Fields>) {
        let same = match (&self.fields[slot], &fields) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.fields[slot] = fields;
        }
    }

    /// `t := g`.
    fn assign(&mut self, txn: &mut dyn KvTxn, t: &Target, g: Given) -> Result<()> {
        if t.path.is_empty() {
            return self.put(&*txn, t.slot, g);
        }
        // Its subscripts first.
        let mut path = Vec::with_capacity(t.path.len());
        for s in &t.path {
            path.push(match s {
                Step::Field(f) => At::Field(f),
                Step::Element(i) => At::Element(self.integer(txn, i)?),
            });
        }
        let program = self.program.clone();
        let h = &program.holds[t.slot];
        let fields = self.fields[t.slot].clone();
        if h.record && fields.is_none() {
            return Err(not_assigned(&h.of.name));
        }
        let now = std::mem::replace(&mut self.values[t.slot], Value::Null);
        let old = now.clone();
        let changed = change(&*txn, &h.of, fields, now, &path, g.value)
            .and_then(|v| self.keep(&*txn, t.slot, h, v));
        if changed.is_err() {
            self.values[t.slot] = old;
        }
        changed
    }

    /// A row to `targets`; `None`: there was none, each is `NULL`.
    fn give(
        &mut self,
        txn: &mut dyn KvTxn,
        targets: &[Target],
        row: Option<Row>,
        fields: &Fields,
    ) -> Result<()> {
        if let [t] = targets
            && t.path.is_empty()
        {
            let program = self.program.clone();
            let h = &program.holds[t.slot];
            if h.record {
                let row = row.unwrap_or_else(|| vec![Value::Null; fields.len()]);
                self.values[t.slot] = Value::Record(row.into());
                self.set_fields(t.slot, Some(fields.clone()));
                return Ok(());
            }
            if let Some(own) = &h.row {
                let value = match row {
                    None => Value::Null,
                    Some(mut row) => {
                        row.resize(own.len(), Value::Null);
                        as_row(&*txn, own, h.of.ty, Value::Record(row.into()))?
                    }
                };
                return self.keep(&*txn, t.slot, h, value);
            }
        }
        let mut values = row.unwrap_or_default().into_iter();
        for (i, t) in targets.iter().enumerate() {
            let g = Given {
                value: values.next().unwrap_or(Value::Null),
                ty: fields.get(i).map(|f| f.ty),
                fields: None,
            };
            self.assign(txn, t, g)?;
        }
        Ok(())
    }

    fn set_found(&mut self, found: bool) {
        self.values[self.found] = Value::Bool(found);
    }

    // ------------------------------------------------------ its statements

    fn block(&mut self, txn: &mut dyn KvTxn, b: &Block) -> Result<Flow> {
        crate::routines::room(0)?;
        for d in &b.declarations {
            self.declare(txn, d.slot, d.default.as_ref())
                .map_err(|e| self.place(e, d.line, "statement block, as its variables are made"))?;
        }
        let flow = match &b.handlers {
            None => self.statements(txn, &b.body)?,
            Some(handlers) => self.guarded(txn, &b.body, handlers)?,
        };
        Ok(match flow {
            Flow::Leave {
                again: false,
                label: Some(l),
            } if b.label.as_ref() == Some(&l) => Flow::Next,
            f => f,
        })
    }

    fn declare(&mut self, txn: &mut dyn KvTxn, slot: Slot, default: Option<&Sql>) -> Result<()> {
        let g = match default {
            Some(x) => self.eval(txn, x)?,
            None => Given {
                value: Value::Null,
                ty: None,
                fields: None,
            },
        };
        self.put(&*txn, slot, g)
    }

    /// A block's body, an error of which `handlers` may handle.
    fn guarded(
        &mut self,
        txn: &mut dyn KvTxn,
        body: &[Statement],
        handlers: &[Handler],
    ) -> Result<Flow> {
        let point = Point::set(txn)?;
        let open: Vec<String> = CURSORS.with(|c| c.borrow().open.keys().cloned().collect());
        let e = match crate::renewal::forbidden(|| self.statements(txn, body)) {
            Ok(f) => {
                point.release(txn)?;
                return Ok(f);
            }
            Err(e) => e,
        };
        point.back(txn)?;
        // (Cursors opened since are the savepoint's.)
        CURSORS.with(|c| c.borrow_mut().open.retain(|n, _| open.contains(n)));
        // A server stopping, and a query to run again so that it may
        // write, are nobody's to handle.
        if e.code == "57P01" || crate::routines::wants_to_write(&e) {
            return Err(e);
        }
        let handler = handlers
            .iter()
            .find(|h| h.conditions.iter().any(|c| is(c, e.code)));
        let Some(h) = handler else {
            return Err(e);
        };
        // (Its time is up, or it is cancelled: no more of it runs.)
        if e.code == "57014" {
            crate::budget::check_now()?;
        }
        self.placed = false;
        self.values[h.state] = Value::Text(e.code.into());
        self.values[h.message] = Value::Text(e.message.clone());
        self.handled.push(e);
        let out = self.statements(txn, &h.body);
        self.handled.pop();
        out
    }

    fn statements(&mut self, txn: &mut dyn KvTxn, all: &[Statement]) -> Result<Flow> {
        for s in all {
            crate::budget::step()?;
            match self.statement(txn, s) {
                Ok(Flow::Next) => {}
                Ok(f) => return Ok(f),
                Err(e) => return Err(self.place(e, s.line, kind_of(&s.what))),
            }
        }
        Ok(Flow::Next)
    }

    fn statement(&mut self, txn: &mut dyn KvTxn, s: &Statement) -> Result<Flow> {
        match &s.what {
            What::Null => {}
            What::Block(b) => return self.block(txn, b),
            What::Assign(t, x) => {
                let g = self.eval(txn, x)?;
                self.assign(txn, t, g)?;
            }
            What::If(branches, otherwise) => {
                for (c, body) in branches {
                    if self.truth(txn, c)? {
                        return self.statements(txn, body);
                    }
                }
                return self.statements(txn, otherwise);
            }
            What::Case {
                of,
                whens,
                otherwise,
            } => {
                if let Some((slot, x)) = of {
                    let g = self.eval(txn, x)?;
                    self.compared(*slot, g);
                }
                for (c, body) in whens {
                    if self.truth(txn, c)? {
                        return self.statements(txn, body);
                    }
                }
                let Some(body) = otherwise else {
                    return Err(Error::with_state("20000", "case not found")
                        .with_hint("CASE statement is missing ELSE part."));
                };
                return self.statements(txn, body);
            }
            What::Loop {
                label,
                condition,
                body,
            } => loop {
                if let Some(c) = condition
                    && !self.truth(txn, c)?
                {
                    break;
                }
                crate::budget::step()?;
                match after(self.statements(txn, body)?, label) {
                    After::Again => {}
                    After::Done => break,
                    After::Out(f) => return Ok(f),
                }
            },
            What::Range {
                label,
                slot,
                reverse,
                from,
                to,
                by,
                body,
            } => {
                let bound = |n: Option<i64>, which: &str| {
                    n.ok_or_else(|| {
                        Error::null_value(format!("{which} of FOR loop cannot be null"))
                    })
                };
                let from = bound(self.integer(txn, from)?, "lower bound")?;
                let to = bound(self.integer(txn, to)?, "upper bound")?;
                let by = match by {
                    Some(b) => bound(self.integer(txn, b)?, "BY value")?,
                    None => 1,
                };
                if by <= 0 {
                    return Err(Error::invalid_parameter(
                        "BY value of FOR loop must be greater than zero",
                    ));
                }
                let (mut i, mut found) = (from, false);
                let out = loop {
                    if (*reverse && i < to) || (!*reverse && i > to) {
                        break Flow::Next;
                    }
                    found = true;
                    self.values[*slot] = Value::Int(i);
                    crate::budget::step()?;
                    match after(self.statements(txn, body)?, label) {
                        After::Again => {}
                        After::Done => break Flow::Next,
                        After::Out(f) => break f,
                    }
                    i = if *reverse { i - by } else { i + by };
                    // (Past what an integer is, it is past the bound.)
                    if i32::try_from(i).is_err() {
                        break Flow::Next;
                    }
                };
                self.set_found(found);
                return Ok(out);
            }
            What::ForRows {
                label,
                targets,
                rows,
                body,
            } => return self.for_rows(txn, label, targets, rows, body),
            What::ForEach {
                label,
                targets,
                slice,
                array,
                body,
            } => {
                let g = self.eval(txn, array)?;
                let items = match g.value {
                    Value::Array(items) => items,
                    Value::Null => {
                        return Err(Error::null_value("FOREACH expression must not be null"));
                    }
                    _ => {
                        return Err(Error::type_mismatch(format!(
                            "FOREACH expression must yield an array, not type {}",
                            g.ty.map_or("text", DataType::name)
                        )));
                    }
                };
                let item = |value, ty| Given {
                    value,
                    ty,
                    fields: None,
                };
                let element = g.ty.and_then(DataType::element);
                let all: Vec<Given> = match slice {
                    0 => items.into_iter().map(|v| item(v, element)).collect(),
                    1 if items.is_empty() => Vec::new(),
                    1 => vec![item(Value::Array(items), g.ty)],
                    n => {
                        return Err(Error::array_subscript(format!(
                            "slice dimension ({n}) is out of the valid range 0..1"
                        )));
                    }
                };
                let mut found = false;
                let mut out = Flow::Next;
                for g in all {
                    found = true;
                    match targets.as_slice() {
                        [t] => self.assign(txn, t, g)?,
                        _ => {
                            return Err(Error::type_mismatch(
                                "FOREACH loop variable must be one variable",
                            ));
                        }
                    }
                    crate::budget::step()?;
                    match after(self.statements(txn, body)?, label) {
                        After::Again => {}
                        After::Done => break,
                        After::Out(f) => {
                            out = f;
                            break;
                        }
                    }
                }
                self.set_found(found);
                return Ok(out);
            }
            What::Leave {
                again,
                label,
                condition,
            } => {
                let leaves = match condition {
                    Some(c) => self.truth(txn, c)?,
                    None => true,
                };
                if leaves {
                    return Ok(Flow::Leave {
                        again: *again,
                        label: label.clone(),
                    });
                }
            }
            What::Return(x) => {
                if let Some(x) = x {
                    let g = self.eval(txn, x)?;
                    let row = self.result(g)?;
                    self.rows.push(row);
                }
                return Ok(Flow::Return);
            }
            What::ReturnNext(x) => {
                let row = match x {
                    Some(x) => {
                        let g = self.eval(txn, x)?;
                        self.result(g)?
                    }
                    None => self.returned_arguments(),
                };
                self.rows.push(row);
            }
            What::ReturnQuery(r) => {
                let kept = self.rows_of(txn, r)?;
                self.count = kept.rows.len() as u64;
                self.set_found(self.count > 0);
                let want = self.routine.output(&*txn)?;
                let wrong = |why: String| {
                    Error::type_mismatch("structure of query does not match function result type")
                        .with_detail(why)
                };
                if want.len() != kept.fields.len() {
                    return Err(wrong(format!(
                        "Number of returned columns ({}) does not match expected column count ({}).",
                        kept.fields.len(),
                        want.len()
                    )));
                }
                for (i, (f, (_, ty))) in kept.fields.iter().zip(&want).enumerate() {
                    if !crate::routines::assignable(f.ty, *ty) {
                        return Err(wrong(format!(
                            "Returned type {} does not match expected type {ty} in column {}.",
                            f.ty,
                            i + 1
                        )));
                    }
                }
                for row in kept.rows {
                    self.rows.push(row?);
                }
            }
            What::Raise(r) => self.raise(txn, r)?,
            What::Assert(c, message) => {
                if !self.truth(txn, c)? {
                    let said = match message {
                        Some(m) => self.shown(txn, m)?,
                        None => None,
                    };
                    return Err(Error::with_state(
                        "P0004",
                        said.unwrap_or_else(|| "assertion failed".into()),
                    ));
                }
            }
            What::Execute(d, into) => {
                let (out, sink) = self.dynamic(txn, d)?;
                self.count = count_of(&out, &sink);
                if let Some(into) = into {
                    let Some(kept) = kept(out, sink)? else {
                        return Err(Error::syntax(
                            "INTO used with a command that cannot return data",
                        ));
                    };
                    self.into(txn, into, kept, false)?;
                }
            }
            What::Perform(s) => {
                let p = self.piece(&*txn, s)?;
                let kept = self
                    .query_of(txn, &p)
                    .map_err(|e| self.in_statement(e, s))?;
                self.count = kept.rows.len() as u64;
                self.set_found(self.count > 0);
            }
            What::Sql(s, into) => {
                self.sql(txn, s, into.as_ref()).map_err(|e| match e.code {
                    // (Said of the PL/pgSQL, not of the SQL.)
                    "P0002" | "P0003" => e,
                    _ => self.in_statement(e, s),
                })?;
            }
            What::Open {
                cursor,
                scroll,
                rows,
                args,
            } => {
                self.open(txn, *cursor, *scroll, rows.as_ref(), args)?;
            }
            What::Fetch {
                cursor,
                direction,
                into,
            } => self.fetch(txn, *cursor, direction, into.as_deref())?,
            What::Close(c) => {
                let name = self.cursor_name(*c)?;
                if CURSORS
                    .with(|c| c.borrow_mut().open.remove(&name))
                    .is_none()
                {
                    return Err(no_cursor(&name));
                }
            }
            What::Diagnostics { stacked, items } => {
                self.diagnostics(txn, *stacked, items, s.line)?;
            }
            // (`AND CHAIN` says no more: the next begins as this did.)
            What::End { commit, .. } => crate::renewal::end(txn, self.reg, *commit)?,
        }
        Ok(Flow::Next)
    }

    /// The row a returned value is.
    fn result(&self, g: Given) -> Result<Row> {
        if self.routine.row_of.is_none() {
            return Ok(vec![g.value]);
        }
        match g.value {
            Value::Record(f) => Ok(f.to_vec()),
            Value::Null => Ok(vec![Value::Null; self.width]),
            _ => Err(Error::type_mismatch(
                "cannot return non-composite value from function returning composite type",
            )),
        }
    }

    /// What a `CASE` compares.
    fn compared(&mut self, slot: Slot, g: Given) {
        let field = Attribute {
            name: "v".into(),
            ty: g.ty.unwrap_or(DataType::Text),
            max_len: None,
            numeric: None,
        };
        self.values[slot] = Value::Record([g.value].into());
        self.set_fields(slot, Some(Arc::new(vec![field])));
    }

    /// Any other statement, and where its row goes.
    fn sql(&mut self, txn: &mut dyn KvTxn, s: &Sql, into: Option<&super::Into>) -> Result<()> {
        let p = self.piece(&*txn, s)?;
        let params = self.params(&p.used);
        let mut sink = Keep::default();
        let out = self.execute(txn, &p, &params, &mut sink)?;
        self.count = count_of(&out, &sink);
        // (Every statement of data says whether it found any.)
        if is_data(&p.stmt) {
            self.set_found(self.count > 0);
        }
        if let ast::Statement::Call { .. } = &p.stmt {
            if let Some(kept) = kept(out, sink)?
                && let Some(row) = kept.rows.into_iter().next().transpose()?
            {
                for ((slot, value), f) in p.outs.iter().zip(row).zip(kept.fields.iter()) {
                    let Some(slot) = slot else { continue };
                    let g = Given {
                        value,
                        ty: Some(f.ty),
                        fields: None,
                    };
                    self.put(&*txn, *slot, g)?;
                }
            }
            return Ok(());
        }
        let writes = !crate::session::read_only(&p.stmt);
        match (into, kept(out, sink)?) {
            (None, None) => Ok(()),
            (Some(into), Some(kept)) => self.into(txn, into, kept, writes),
            (None, Some(_)) => Err(Error::syntax("query has no destination for result data")
                .with_hint("If you want to discard the results of a SELECT, use PERFORM instead.")),
            (Some(_), None) => Err(Error::syntax(
                "INTO used with a command that cannot return data",
            )),
        }
    }

    /// The row of `kept` to `into`; of a statement that `writes`, one at
    /// most.
    fn into(
        &mut self,
        txn: &mut dyn KvTxn,
        into: &super::Into,
        kept: Kept,
        writes: bool,
    ) -> Result<()> {
        let n = kept.rows.len();
        if into.strict && n == 0 {
            return Err(Error::with_state("P0002", "query returned no rows"));
        }
        if n > 1 && (into.strict || writes) {
            return Err(
                Error::with_state("P0003", "query returned more than one row")
                    .with_hint("Make sure the query returns a single row, or use LIMIT 1."),
            );
        }
        // (The first is all it reads.)
        self.count = self.count.min(1);
        let row = kept.rows.into_iter().next().transpose()?;
        self.give(txn, &into.targets, row, &kept.fields)
    }

    fn for_rows(
        &mut self,
        txn: &mut dyn KvTxn,
        label: &Option<String>,
        targets: &[Target],
        rows: &Rows,
        body: &[Statement],
    ) -> Result<Flow> {
        let mut opened = None;
        let (fields, rows): (_, Box<dyn Iterator<Item = Result<Row>>>) = match rows {
            Rows::Cursor(c, args) => {
                let name = self.open(txn, *c, None, None, args)?;
                let (fields, rows) = CURSORS.with(|c| {
                    let c = c.borrow();
                    let c = &c.open[&name];
                    (c.fields.clone(), c.rows.iter())
                });
                opened = Some((*c, name));
                (fields, rows)
            }
            r => {
                let kept = self.rows_of(txn, r)?;
                (kept.fields, kept.rows.into_iter())
            }
        };
        let mut found = false;
        let mut out = Flow::Next;
        for row in rows {
            found = true;
            self.give(txn, targets, Some(row?), &fields)?;
            crate::budget::step()?;
            match after(self.statements(txn, body)?, label) {
                After::Again => {}
                After::Done => break,
                After::Out(f) => {
                    out = f;
                    break;
                }
            }
        }
        if !found {
            self.give(txn, targets, None, &fields)?;
        }
        if let Some((slot, name)) = opened {
            CURSORS.with(|c| c.borrow_mut().open.remove(&name));
            self.values[slot] = Value::Null;
        }
        self.set_found(found);
        Ok(out)
    }

    fn cursor_name(&self, slot: Slot) -> Result<String> {
        match &self.values[slot] {
            Value::Text(n) => Ok(n.clone()),
            Value::Null => Err(Error::null_value(format!(
                "cursor variable \"{}\" is null",
                self.program.holds[slot].of.name
            ))),
            _ => Err(Error::type_mismatch(format!(
                "variable \"{}\" must be of type cursor or refcursor",
                self.program.holds[slot].of.name
            ))),
        }
    }

    /// Opens the cursor `slot`: its name.
    fn open(
        &mut self,
        txn: &mut dyn KvTxn,
        slot: Slot,
        scroll: Option<bool>,
        rows: Option<&Rows>,
        args: &[Argument],
    ) -> Result<String> {
        let program = self.program.clone();
        let own = &program.holds[slot].of.name;
        let name = match &self.values[slot] {
            Value::Text(n) => n.clone(),
            Value::Null => CURSORS.with(|c| {
                let mut c = c.borrow_mut();
                c.named += 1;
                format!("<unnamed portal {}>", c.named)
            }),
            _ => self.cursor_name(slot)?,
        };
        if CURSORS.with(|c| c.borrow().open.contains_key(&name)) {
            return Err(Error::with_state(
                "42P03",
                format!("cursor \"{name}\" already in use"),
            ));
        }
        let (kept, scroll) = match (rows, &program.body.variables[slot].what) {
            (Some(r), Kind::Cursor { .. }) => {
                let _ = r;
                return Err(Error::syntax(format!(
                    "cursor \"{own}\" is declared for a query: OPEN it without another"
                )));
            }
            (Some(r), _) => (self.rows_of(txn, r)?, scroll),
            (
                None,
                Kind::Cursor {
                    scroll,
                    args: takes,
                    query,
                },
            ) => {
                self.cursor_arguments(txn, own, takes, args)?;
                (self.rows_of(txn, &Rows::Query(query.clone()))?, *scroll)
            }
            (None, _) => {
                return Err(Error::syntax(format!(
                    "expected \"FOR\": the cursor \"{own}\" is declared for no query"
                )));
            }
        };
        let cursor = Cursor {
            fields: kept.fields,
            rows: Rc::new(kept.rows),
            at: 0,
            next: None,
            scroll,
        };
        CURSORS.with(|c| c.borrow_mut().open.insert(name.clone(), cursor));
        self.values[slot] = Value::Text(name.clone());
        Ok(name)
    }

    fn cursor_arguments(
        &mut self,
        txn: &mut dyn KvTxn,
        cursor: &str,
        takes: &[(String, Slot)],
        given: &[Argument],
    ) -> Result<()> {
        let mut had = vec![false; takes.len()];
        for (i, a) in given.iter().enumerate() {
            let at = match &a.name {
                Some(n) => takes.iter().position(|(m, _)| m == n).ok_or_else(|| {
                    Error::syntax(format!("cursor \"{cursor}\" has no argument named \"{n}\""))
                })?,
                None => i,
            };
            let Some((n, slot)) = takes.get(at) else {
                return Err(Error::syntax(format!(
                    "too many arguments for cursor \"{cursor}\""
                )));
            };
            if std::mem::replace(&mut had[at], true) {
                return Err(Error::syntax(format!(
                    "value for parameter \"{n}\" of cursor \"{cursor}\" specified more than once"
                )));
            }
            let g = self.eval(txn, &a.value)?;
            self.put(&*txn, *slot, g)?;
        }
        if had.contains(&false) {
            return Err(Error::syntax(format!(
                "not enough arguments for cursor \"{cursor}\""
            )));
        }
        Ok(())
    }

    fn fetch(
        &mut self,
        txn: &mut dyn KvTxn,
        slot: Slot,
        d: &Direction,
        into: Option<&[Target]>,
    ) -> Result<()> {
        let name = self.cursor_name(slot)?;
        let mut count = |me: &mut Self, n: &Sql| -> Result<i128> {
            me.integer(txn, n)?
                .map(i128::from)
                .ok_or_else(|| Error::null_value("relative or absolute cursor position is null"))
        };
        // From where it is, or from the start or the end.
        enum To {
            By(i128),
            At(i128),
            Last,
            End,
        }
        let to = match d {
            Direction::Next => To::By(1),
            Direction::Prior => To::By(-1),
            Direction::First => To::At(1),
            Direction::Last => To::Last,
            Direction::Absolute(n) => To::At(count(self, n)?),
            Direction::Relative(n) | Direction::Forward(Some(n)) => To::By(count(self, n)?),
            Direction::Backward(Some(n)) => To::By(-count(self, n)?),
            Direction::Forward(None) => To::End,
            Direction::Backward(None) => To::At(0),
        };
        let (row, fields, moved) = CURSORS.with(|c| {
            let mut c = c.borrow_mut();
            let c = c.open.get_mut(&name).ok_or_else(|| no_cursor(&name))?;
            let (from, n) = (c.at, c.rows.len());
            let to = match to {
                To::By(k) => from as i128 + k,
                To::At(k) if k < 0 => n as i128 + 1 + k,
                To::At(k) => k,
                To::Last => n as i128,
                To::End => n as i128 + 1,
            };
            let row = c.go(to)?;
            // (The rows passed, for a `MOVE` over several.)
            let moved = match d {
                Direction::Forward(_) => c.at.min(n) - from.min(n),
                Direction::Backward(_) => from.min(n + 1) - c.at.max(1).min(from),
                _ => usize::from(row.is_some()),
            };
            Ok::<_, Error>((row, c.fields.clone(), moved))
        })?;
        self.count = moved as u64;
        self.set_found(match into {
            Some(_) => row.is_some(),
            None => moved > 0,
        });
        match into {
            Some(targets) => self.give(txn, targets, row, &fields),
            None => Ok(()),
        }
    }

    fn diagnostics(
        &mut self,
        txn: &mut dyn KvTxn,
        stacked: bool,
        items: &[(Target, String)],
        line: usize,
    ) -> Result<()> {
        let e = self.handled.last().cloned();
        if stacked && e.is_none() {
            return Err(Error::with_state(
                "0Z002",
                "GET STACKED DIAGNOSTICS cannot be used outside an exception handler",
            ));
        }
        for (t, item) in items {
            let text = |s: Option<&str>| Value::Text(s.unwrap_or_default().to_string());
            let more = e.as_ref().and_then(|e| e.more.as_deref());
            let value = match (item.as_str(), &e) {
                ("row_count", _) => Value::Int(self.count as i64),
                ("pg_context", _) => Value::Text(format!(
                    "PL/pgSQL function {} line {line} at GET DIAGNOSTICS",
                    self.name()
                )),
                ("returned_sqlstate", Some(e)) => text(Some(e.code)),
                ("message_text", Some(e)) => text(Some(&e.message)),
                ("pg_exception_hint", Some(e)) => text(e.hint.as_deref()),
                ("pg_exception_detail", _) => text(more.and_then(|m| m.detail.as_deref())),
                ("pg_exception_context", _) => text(more.and_then(|m| m.context.as_deref())),
                ("column_name", _) => text(more.and_then(|m| m.column.as_deref())),
                ("constraint_name", _) => text(more.and_then(|m| m.constraint.as_deref())),
                ("pg_datatype_name", _) => text(more.and_then(|m| m.datatype.as_deref())),
                ("table_name", _) => text(more.and_then(|m| m.table.as_deref())),
                ("schema_name", _) => text(more.and_then(|m| m.schema.as_deref())),
                _ => Value::Null,
            };
            let ty = value.data_type();
            let g = Given {
                value,
                ty,
                fields: None,
            };
            self.assign(txn, t, g)?;
        }
        Ok(())
    }

    fn raise(&mut self, txn: &mut dyn KvTxn, r: &Raise) -> Result<()> {
        let (mut code, mut message) = (None, None);
        match &r.what {
            Raised::Again => {
                let Some(e) = self.handled.last() else {
                    return Err(Error::with_state(
                        "0Z002",
                        "RAISE without parameters cannot be used outside an exception handler",
                    ));
                };
                // (As it was, where it was.)
                self.placed = true;
                return Err(e.clone());
            }
            Raised::Format(f, args) => {
                let mut said = String::with_capacity(f.len());
                let mut args = args.iter();
                let mut rest = f.as_str();
                while let Some(i) = rest.find('%') {
                    said.push_str(&rest[..i]);
                    rest = &rest[i + 1..];
                    if let Some(r) = rest.strip_prefix('%') {
                        said.push('%');
                        rest = r;
                    } else if let Some(a) = args.next() {
                        said.push_str(self.shown(txn, a)?.as_deref().unwrap_or("<NULL>"));
                    }
                }
                said.push_str(rest);
                message = Some(said);
            }
            Raised::Condition(Condition::State(s)) => code = Some(s.clone()),
            Raised::Condition(Condition::Named(n)) => {
                code = crate::conditions::named(n).next().map(str::to_string);
                message = Some(n.clone());
            }
            Raised::Condition(Condition::Others) | Raised::Options => {}
        }
        let mut e = Error::with_state("P0001", "");
        let mut named = None;
        for (option, x) in &r.options {
            let Some(v) = self.shown(txn, x)? else {
                return Err(Error::null_value("RAISE statement option cannot be null"));
            };
            match option.as_str() {
                "message" => message = Some(v),
                "hint" => e.hint = Some(v),
                "errcode" => {
                    let of_name = crate::conditions::named(&v).next();
                    let state = crate::error::state(&v).or(of_name).ok_or_else(|| {
                        Error::undefined_object(format!("unrecognized exception condition \"{v}\""))
                    })?;
                    code = Some(state.to_string());
                    named = Some(v);
                }
                "detail" => e.more_mut().detail = Some(v),
                "column" => e.more_mut().column = Some(v),
                "constraint" => e.more_mut().constraint = Some(v),
                "datatype" => e.more_mut().datatype = Some(v),
                "table" => e.more_mut().table = Some(v),
                _ => e.more_mut().schema = Some(v),
            }
        }
        let kept = |c: &str| {
            crate::error::state(c).ok_or_else(|| {
                Error::program_limit("too many SQLSTATEs of its users' own since the server began")
            })
        };
        if let Some(c) = &code {
            e.code = kept(c)?;
        }
        e.message = message.or(named).or(code).unwrap_or_else(|| "P0001".into());
        if r.level == Level::Exception {
            return Err(e);
        }
        if r.level != Level::Warning && r.level != Level::Notice || e.code == "P0001" {
            e.code = if r.level == Level::Warning {
                "01000"
            } else {
                "00000"
            };
        }
        crate::notices::send(
            match r.level {
                Level::Debug => crate::notices::Level::Debug,
                Level::Log => crate::notices::Level::Log,
                Level::Info => crate::notices::Level::Info,
                Level::Notice => crate::notices::Level::Notice,
                Level::Warning | Level::Exception => crate::notices::Level::Warning,
            },
            e,
        );
        Ok(())
    }
}

/// How a statement is called where it failed, as PostgreSQL calls it.
fn kind_of(w: &What) -> &'static str {
    match w {
        What::Block(_) => "statement block",
        What::Assign(..) => "assignment",
        What::If(..) => "IF",
        What::Case { .. } => "CASE",
        What::Loop {
            condition: None, ..
        } => "LOOP",
        What::Loop { .. } => "WHILE",
        What::Range { .. } => "FOR with integer loop variable",
        What::ForRows { rows, .. } => match rows {
            Rows::Query(_) => "FOR over SELECT rows",
            Rows::Dynamic(_) => "FOR over EXECUTE statement",
            Rows::Cursor(..) => "FOR over cursor",
        },
        What::ForEach { .. } => "FOREACH over array",
        What::Leave { again: false, .. } => "EXIT",
        What::Leave { .. } => "CONTINUE",
        What::Return(_) => "RETURN",
        What::ReturnNext(_) => "RETURN NEXT",
        What::ReturnQuery(_) => "RETURN QUERY",
        What::Raise(_) => "RAISE",
        What::Assert(..) => "ASSERT",
        What::Execute(..) => "EXECUTE",
        What::Perform(_) => "PERFORM",
        What::Sql(s, _)
            if s.text
                .get(..4)
                .is_some_and(|w| w.eq_ignore_ascii_case("call")) =>
        {
            "CALL"
        }
        What::Sql(..) => "SQL statement",
        What::Open { .. } => "OPEN",
        What::Fetch { into: None, .. } => "MOVE",
        What::Fetch { .. } => "FETCH",
        What::Close(_) => "CLOSE",
        What::Diagnostics { .. } => "GET DIAGNOSTICS",
        What::End { commit: true, .. } => "COMMIT",
        What::End { .. } => "ROLLBACK",
        What::Null => "NULL",
    }
}

fn no_cursor(name: &str) -> Error {
    Error::with_state("34000", format!("cursor \"{name}\" does not exist"))
}

/// Whether a statement reads or writes rows: `FOUND` says whether it did.
fn is_data(s: &ast::Statement) -> bool {
    use ast::Statement as S;
    matches!(
        s,
        S::Query(_)
            | S::Locking(_)
            | S::WithStatement { .. }
            | S::Insert { .. }
            | S::Update { .. }
            | S::Delete { .. }
            | S::Merge { .. }
    )
}

/// The rows a statement gave, if it is one that gives any.
fn kept(out: Output, sink: Keep) -> Result<Option<Kept>> {
    if let Output::Rows { columns, rows } = out {
        return Ok(Some(Kept {
            fields: of_columns(&columns),
            rows: Stored::Memory(rows),
        }));
    }
    let Some(columns) = sink.columns else {
        return Ok(None);
    };
    Ok(Some(Kept {
        fields: of_columns(&columns),
        rows: sink.rows.seal()?,
    }))
}

fn count_of(out: &Output, _: &Keep) -> u64 {
    crate::statements::rows_of(out)
}

/// The fields of a row that names none: `f1`, `f2`, ….
fn unnamed(row: &[Value]) -> Vec<Attribute> {
    let one = |(i, v): (usize, &Value)| Attribute {
        name: format!("f{}", i + 1),
        ty: v.data_type().unwrap_or(DataType::Text),
        max_len: None,
        numeric: None,
    };
    row.iter().enumerate().map(one).collect()
}

/// `v` as a row of `fields`, which a composite type `ty`'s are too.
fn as_row(txn: &dyn KvTxn, fields: &[Attribute], ty: DataType, v: Value) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        v if ty != DataType::Record => crate::enums::cast(txn, v, ty),
        Value::Record(f) => {
            let mut row = Vec::with_capacity(fields.len());
            let mut given = f.iter().cloned();
            for a in fields {
                row.push(a.value(txn, given.next().unwrap_or(Value::Null))?);
            }
            Ok(Value::Record(row.into()))
        }
        _ => Err(Error::type_mismatch(
            "cannot assign non-composite value to a row variable",
        )),
    }
}

/// A step into a value.
enum At<'a> {
    Field(&'a str),
    Element(Option<i64>),
}

/// `now`, a value of `of` (with these `fields`, if it has any), what is at
/// `path` in it become `v`.
fn change(
    txn: &dyn KvTxn,
    of: &Attribute,
    fields: Option<Fields>,
    now: Value,
    path: &[At],
    v: Value,
) -> Result<Value> {
    let Some((first, rest)) = path.split_first() else {
        return of.value(txn, v);
    };
    match first {
        At::Field(f) => {
            let fields = match fields {
                Some(f) => f,
                None => fields_of(txn, of.ty)?.ok_or_else(|| {
                    Error::type_mismatch(format!(
                        "cannot assign to field \"{f}\" of \"{}\" because its type {} is not a \
                         composite type",
                        of.name,
                        of.ty.name()
                    ))
                })?,
            };
            let i = fields
                .iter()
                .position(|a| a.name == *f)
                .ok_or_else(|| no_field(&of.name, f))?;
            let mut row = match now {
                Value::Record(r) => r.to_vec(),
                _ => Vec::new(),
            };
            row.resize(fields.len(), Value::Null);
            let inner = std::mem::replace(&mut row[i], Value::Null);
            row[i] = change(txn, &fields[i], None, inner, rest, v)?;
            Ok(Value::Record(row.into()))
        }
        At::Element(i) => {
            let Some(ty) = of.ty.element() else {
                return Err(Error::type_mismatch(format!(
                    "cannot subscript type {} because it does not support subscripting",
                    of.ty.name()
                )));
            };
            let element = Attribute { ty, ..of.clone() };
            let inner = match (&now, i) {
                (Value::Array(items), Some(i)) if !rest.is_empty() => usize::try_from(i - 1)
                    .ok()
                    .and_then(|i| items.get(i))
                    .cloned()
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let v = change(txn, &element, None, inner, rest, v)?;
            crate::expr::with_element(now, i.map_or(Value::Null, Value::Int), v)
        }
    }
}
