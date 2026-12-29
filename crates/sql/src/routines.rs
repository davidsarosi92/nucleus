// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Stored functions and procedures (PLAN.md §M30 A8).
//!
//! **What is kept.**  A routine's record holds its body as written, its
//! arguments and result, and what it was declared to be.  Several may
//! share a name, told apart by the types of the arguments a call gives
//! ([`choose`], PostgreSQL's rule).
//!
//! **What it writes.**  A routine called while a statement reads cannot
//! write to the statement's transaction, which is lent to the read.  Its
//! writes are held over it ([`nucleus_kv::Over`]): it sees them, and so
//! does the next routine of the statement; the statement does not.  They
//! go to the transaction once the statement has read what it reads
//! ([`settle`]) — before its own writes, if it writes.  Each statement,
//! a routine's own too, has such a [`Level`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use nucleus_kv::{Changes, KvTxn, Over};

use crate::access::Reach;
use crate::ast::{SqlType, Statement};
use crate::catalog::{read_type, write_type};
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, CallContext, Registry, Returns, ScalarFunction, Signature, TableFunction,
    TableSignature, Volatility,
};
use crate::plpgsql::UnderWay;
use crate::privileges::{Checker, Kind};
use crate::schemas::shown;
use crate::session::{Collect, Output};
use crate::types::{DataType, Row, Value};

/// Routines: `00 2F <engine name> 00 <number>`, the number telling those
/// of one name apart.
const PREFIX: &[u8] = &[0x00, 0x2F];
/// The version of a routine's record.
const ROUTINE_VERSION: u8 = 1;
/// The setting that keeps a body from being looked at as its routine is
/// made (`off`): what it names may come later, as in a dump.
pub const CHECK_BODIES: &str = "check_function_bodies";

/// How deep routines may call one another, where the thread's stack has
/// room ([`room`]): past it 54001.
pub const MAX_DEPTH: usize = 1000;
/// The same where the system does not say how large the stack is.
const MAX_DEPTH_UNKNOWN: usize = 24;
/// The stack a level of a body's nesting may take: 4.4 KB as it is bound
/// ([`crate::parser::MAX_NESTING`]), 1 KB as it runs (measured).
const LEVEL: usize = 8 << 10;
/// What a call takes beside its body (40 KB measured), and what is left to
/// what runs in it.
const RESERVE: usize = 384 << 10;
/// Between a routine's name and its number, in [`Routine::object`].
const OBJECT: char = '\u{2}';
/// The most a statement's routines may write while it reads.
const MAX_HELD: usize = 1 << 30;

/// What a routine is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineKind {
    /// Called in an expression or in `FROM`.
    Function,
    /// Called by `CALL`.
    Procedure,
}

impl RoutineKind {
    /// Its SQL word.
    pub fn word(self) -> &'static str {
        match self {
            RoutineKind::Function => "function",
            RoutineKind::Procedure => "procedure",
        }
    }
}

/// How an argument is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// By the caller.
    In,
    /// By the routine: a column of its result.
    Out,
    /// Both.
    InOut,
    /// By the caller, the last ones as an array.
    Variadic,
    /// A column of `RETURNS TABLE`.
    Table,
}

impl Mode {
    /// Its SQL word.
    pub fn word(self) -> &'static str {
        match self {
            Mode::In => "in",
            Mode::Out => "out",
            Mode::InOut => "inout",
            Mode::Variadic => "variadic",
            Mode::Table => "table",
        }
    }

    /// Whether the caller gives it.
    pub fn given(self) -> bool {
        matches!(self, Mode::In | Mode::InOut | Mode::Variadic)
    }

    /// Whether the routine does.
    pub fn returned(self) -> bool {
        matches!(self, Mode::Out | Mode::InOut | Mode::Table)
    }
}

/// An argument.
#[derive(Clone, Debug, PartialEq)]
pub struct Argument {
    /// Its name, if it has one.
    pub name: Option<String>,
    /// How it is given.
    pub mode: Mode,
    /// Its type.
    pub ty: DataType,
    /// The domain it was declared of.
    pub domain: Option<String>,
    /// Its default, as written.
    pub default: Option<String>,
}

/// What calls a function that returns no value of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fires {
    /// A trigger of a table or a view.
    Trigger,
    /// One of the database's definitions.
    Event,
}

impl Fires {
    /// What it is declared to return.
    pub fn word(self) -> &'static str {
        match self {
            Fires::Trigger => "trigger",
            Fires::Event => "event_trigger",
        }
    }
}

/// A routine.
#[derive(Clone, Debug, PartialEq)]
pub struct Routine {
    /// The engine's name.
    pub name: String,
    /// Its number among those of the name.
    pub number: u32,
    /// What it is.
    pub kind: RoutineKind,
    /// Its arguments.
    pub args: Vec<Argument>,
    /// What it returns (`None`: nothing, `void`).
    pub returns: Option<DataType>,
    /// The domain that is.
    pub domain: Option<String>,
    /// The table whose rows it returns (`RETURNS SETOF t`).
    pub row_of: Option<String>,
    /// Whether it returns rows.
    pub set: bool,
    /// Whether its body is SQL itself, its names those of when it was made
    /// (`RETURN e`, `BEGIN ATOMIC … END`).
    pub atomic: bool,
    /// The language of its body.
    pub language: String,
    /// Its body, as written.
    pub body: String,
    /// How its result may vary.
    pub volatility: Volatility,
    /// A `NULL` argument gives `NULL` without a call.
    pub strict: bool,
    /// It runs as its owner.
    pub definer: bool,
    /// The furthest it may read (`REACH`).
    pub reach: Reach,
    /// Its owner.
    pub owner: String,
    /// Settings while it runs (`SET name = value`).
    pub settings: Vec<(String, String)>,
    /// Whether it may be called.
    pub enabled: bool,
    /// `RETURNS trigger`, `RETURNS event_trigger`: only a trigger calls
    /// it.
    pub fires: Option<Fires>,
    /// `COMMENT ON FUNCTION`.
    pub comment: Option<String>,
    /// Its [`Frame`], once made.
    pub(crate) frame: KeptFrame,
}

/// A routine's [`Frame`], kept with it: no part of what it is, and a copy,
/// whose arguments may be made others, makes its own.
#[derive(Default)]
pub(crate) struct KeptFrame(std::sync::OnceLock<Arc<Frame>>);

impl Clone for KeptFrame {
    fn clone(&self) -> KeptFrame {
        KeptFrame::default()
    }
}

impl PartialEq for KeptFrame {
    fn eq(&self, _: &KeptFrame) -> bool {
        true
    }
}

impl std::fmt::Debug for KeptFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("_")
    }
}

impl Routine {
    /// The arguments a caller gives.
    pub fn given(&self) -> impl Iterator<Item = &Argument> {
        self.args.iter().filter(|a| a.mode.given())
    }

    /// The arguments a call names: a `CALL` its `OUT` ones too, their
    /// values left unread (PostgreSQL's rule).
    pub fn called(&self) -> impl Iterator<Item = &Argument> {
        let all = self.kind == RoutineKind::Procedure;
        self.args.iter().filter(move |a| all || a.mode.given())
    }

    /// Whether a call of `n` arguments may be its.
    pub fn may_take(&self, n: usize) -> bool {
        let least = self
            .given()
            .filter(|a| a.default.is_none() && a.mode != Mode::Variadic)
            .count();
        let variadic = self.given().any(|a| a.mode == Mode::Variadic);
        n >= least && (variadic || n <= self.given().count())
    }

    /// The columns of its result, if arguments name them.
    pub fn columns(&self) -> Vec<&Argument> {
        self.args.iter().filter(|a| a.mode.returned()).collect()
    }

    /// `name(type, …)`, as messages and `EXPLAIN` show it.
    pub fn signature(&self) -> String {
        // (What a trigger tells its function is no argument.)
        let args = self.given().filter(|_| self.fires.is_none());
        signature(&self.name, args.map(|a| Some(a.ty)))
    }

    /// The name its privileges are kept by, and its owner looked up
    /// ([`by_object`]).
    pub fn object(&self) -> String {
        format!("{}{OBJECT}{}", self.name, self.number)
    }

    /// Whether another's arguments are given by the same types.
    fn as_given(&self, types: &[DataType]) -> bool {
        self.given().map(|a| a.ty).eq(types.iter().copied())
    }
}

/// `name(type, …)`.
pub fn signature(name: &str, types: impl Iterator<Item = Option<DataType>>) -> String {
    let types: Vec<String> = types
        .map(|t| t.map_or_else(|| "unknown".into(), |t| t.to_string()))
        .collect();
    format!("{}({})", crate::schemas::shown(name), types.join(", "))
}

fn name_prefix(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes(), &[0]].concat()
}

fn key(name: &str, number: u32) -> Vec<u8> {
    [&name_prefix(name)[..], &number.to_be_bytes()].concat()
}

fn encode(r: &Routine) -> Vec<u8> {
    let mut w = Writer::default();
    w.u8(ROUTINE_VERSION).str(&r.owner).str(&r.language);
    w.str(&r.body);
    w.u8(u8::from(r.kind == RoutineKind::Procedure)
        | u8::from(r.set) << 1
        | u8::from(r.strict) << 2
        | u8::from(r.definer) << 3
        | u8::from(r.enabled) << 4
        | u8::from(r.atomic) << 5
        | u8::from(r.fires == Some(Fires::Trigger)) << 6
        | u8::from(r.fires == Some(Fires::Event)) << 7);
    w.u8(match r.reach {
        Reach::Database => 0,
        Reach::Server => 1,
        Reach::Remote => 2,
    });
    w.u8(match r.volatility {
        Volatility::Immutable => 0,
        Volatility::Stable => 1,
        Volatility::Volatile => 2,
    });
    w.opt_str(r.comment.as_deref());
    w.u8(u8::from(r.returns.is_some()));
    if let Some(t) = r.returns {
        write_type(&mut w, t);
    }
    w.opt_str(r.domain.as_deref()).opt_str(r.row_of.as_deref());
    w.u32(r.args.len() as u32);
    for a in &r.args {
        w.opt_str(a.name.as_deref());
        w.u8(match a.mode {
            Mode::In => 0,
            Mode::Out => 1,
            Mode::InOut => 2,
            Mode::Variadic => 3,
            Mode::Table => 4,
        });
        write_type(&mut w, a.ty);
        w.opt_str(a.domain.as_deref());
        w.opt_str(a.default.as_deref());
    }
    w.u32(r.settings.len() as u32);
    for (name, value) in &r.settings {
        w.str(name).str(value);
    }
    w.0
}

fn decode(k: &[u8], b: &[u8]) -> Result<Routine> {
    let damaged = || Error::internal("a routine's key");
    let rest = k.strip_prefix(PREFIX).ok_or_else(damaged)?;
    let (name, number) = rest.split_last_chunk::<4>().ok_or_else(damaged)?;
    let name = name.strip_suffix(&[0]).ok_or_else(damaged)?;
    let name = String::from_utf8(name.to_vec()).map_err(|_| damaged())?;
    let mut r = Reader::new(b);
    let version = r.u8()?;
    if version != ROUTINE_VERSION {
        return Err(Error::internal(format!(
            "routine \"{name}\" is of a newer version ({version}) than this program reads"
        )));
    }
    let owner = r.str()?;
    let language = r.str()?;
    let body = r.str()?;
    let flags = r.u8()?;
    let reach = match r.u8()? {
        0 => Reach::Database,
        1 => Reach::Server,
        _ => Reach::Remote,
    };
    let volatility = match r.u8()? {
        0 => Volatility::Immutable,
        1 => Volatility::Stable,
        _ => Volatility::Volatile,
    };
    let comment = r.opt_str()?;
    let returns = match r.u8()? {
        0 => None,
        _ => Some(read_type(&mut r)?),
    };
    let domain = r.opt_str()?;
    let row_of = r.opt_str()?;
    let args = (0..r.u32()?)
        .map(|_| {
            Ok(Argument {
                name: r.opt_str()?,
                mode: match r.u8()? {
                    0 => Mode::In,
                    1 => Mode::Out,
                    2 => Mode::InOut,
                    3 => Mode::Variadic,
                    _ => Mode::Table,
                },
                ty: read_type(&mut r)?,
                domain: r.opt_str()?,
                default: r.opt_str()?,
            })
        })
        .collect::<Result<_>>()?;
    let settings = (0..r.u32()?)
        .map(|_| Ok((r.str()?, r.str()?)))
        .collect::<Result<_>>()?;
    Ok(Routine {
        name,
        number: u32::from_be_bytes(*number),
        kind: match flags & 1 {
            0 => RoutineKind::Function,
            _ => RoutineKind::Procedure,
        },
        args,
        returns,
        domain,
        row_of,
        set: flags & 2 != 0,
        atomic: flags & 32 != 0,
        language,
        body,
        volatility,
        strict: flags & 4 != 0,
        definer: flags & 8 != 0,
        reach,
        enabled: flags & 16 != 0,
        fires: match flags & 192 {
            0 => None,
            64 => Some(Fires::Trigger),
            _ => Some(Fires::Event),
        },
        owner,
        settings,
        comment,
        frame: KeptFrame::default(),
    })
}

/// Writes a routine's record.
pub fn put(txn: &mut dyn KvTxn, r: &Routine) -> Result<()> {
    txn.sql_objects()?;
    txn.put(&key(&r.name, r.number), &encode(r))?;
    Ok(())
}

/// Removes it.
pub fn remove(txn: &mut dyn KvTxn, r: &Routine) -> Result<()> {
    txn.delete(&key(&r.name, r.number))?;
    Ok(())
}

/// The routines called `name`.
pub fn named(txn: &dyn KvTxn, name: &str) -> Result<Arc<Vec<Arc<Routine>>>> {
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Routines, name, || {
        let found = crate::catalog::scan_prefix(txn, &name_prefix(name))?
            .into_iter()
            .map(|(k, v)| decode(&k, &v).map(Arc::new))
            .collect::<Result<_>>()?;
        Ok(Arc::new(found))
    })
}

/// Every routine, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Routine>> {
    crate::catalog::scan_prefix(txn, PREFIX)?
        .into_iter()
        .map(|(k, v)| decode(&k, &v))
        .collect()
}

/// The one of `name` given arguments of `types`.
pub fn exactly(txn: &dyn KvTxn, name: &str, types: &[DataType]) -> Result<Option<Arc<Routine>>> {
    Ok(named(txn, name)?
        .iter()
        .find(|r| r.as_given(types))
        .cloned())
}

// ------------------------------------------------------------- statements

/// An argument as declared.
#[derive(Clone, Debug, PartialEq)]
pub struct NewArgument {
    /// Its name.
    pub name: Option<String>,
    /// How it is given.
    pub mode: Mode,
    /// Its type.
    pub ty: crate::ast::SqlType,
    /// The type's modifiers, which PostgreSQL reads and forgets.
    pub typmod: crate::ast::TypeMod,
    /// `DEFAULT e`, `= e`.
    pub default: Option<String>,
}

/// What a routine is declared to be.
#[derive(Clone, Debug, PartialEq)]
pub enum RoutineOption {
    /// `IMMUTABLE | STABLE | VOLATILE`.
    Volatility(Volatility),
    /// `STRICT`, `CALLED ON NULL INPUT`.
    Strict(bool),
    /// `SECURITY DEFINER | INVOKER`.
    Definer(bool),
    /// `REACH database | server | remote` (nucleus's own).
    Reach(Reach),
    /// `SET name = value` (`None`: `FROM CURRENT`).
    Set(String, Option<String>),
    /// `RESET name | ALL`.
    Reset(Option<String>),
    /// What only PostgreSQL's planner reads (`COST`, `ROWS`, `PARALLEL`,
    /// `LEAKPROOF`): taken, and nothing done by it.
    Planner,
}

/// `CREATE [OR REPLACE] FUNCTION | PROCEDURE`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateRoutine {
    /// What it is.
    pub kind: RoutineKind,
    /// `OR REPLACE`.
    pub replace: bool,
    /// The engine's name.
    pub name: String,
    /// Its arguments, `RETURNS TABLE`'s columns last.
    pub args: Vec<NewArgument>,
    /// `RETURNS [SETOF] type`.
    pub returns: Option<(crate::ast::SqlType, crate::ast::TypeMod)>,
    /// `SETOF`, `TABLE`.
    pub set: bool,
    /// `LANGUAGE`.
    pub language: Option<String>,
    /// Its body.
    pub body: Option<String>,
    /// `RETURN e`, `BEGIN ATOMIC … END`: a body of SQL itself.
    pub atomic: bool,
    /// The rest.
    pub options: Vec<RoutineOption>,
}

/// A routine as a statement names it.
#[derive(Clone, Debug, PartialEq)]
pub struct Naming {
    /// Which kind (`None`: `ROUTINE`, either).
    pub kind: Option<RoutineKind>,
    /// The engine's name.
    pub name: String,
    /// Its arguments, if said.
    pub args: Option<Vec<(Mode, crate::ast::SqlType)>>,
}

/// What `ALTER FUNCTION | PROCEDURE | ROUTINE` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum RoutineChange {
    /// `RENAME TO`, `SET SCHEMA`: the engine's new name.
    Rename(String),
    /// `OWNER TO`.
    Owner(String),
    /// `ENABLE | DISABLE`.
    Enabled(bool),
    /// What it is declared to be.
    Options(Vec<RoutineOption>),
}

// ------------------------------------------------------ which one is called

/// Where the numbers stand: each converts to those after it by itself.
fn rank(t: DataType) -> Option<u8> {
    Some(match t {
        DataType::SmallInt => 0,
        DataType::Integer => 1,
        DataType::BigInt => 2,
        DataType::Numeric => 3,
        DataType::Real => 4,
        DataType::Float => 5,
        _ => return None,
    })
}

/// Whether a value of `from` is taken for one of `to` without a cast.
fn converts(from: DataType, to: DataType) -> bool {
    if from == to || (from.is_text() && to.is_text()) {
        return true;
    }
    if let (Some(a), Some(b)) = (rank(from), rank(to)) {
        return a < b;
    }
    matches!(
        (from, to),
        (DataType::Date, DataType::Timestamp | DataType::TimestampTz)
            | (DataType::Timestamp, DataType::TimestampTz)
            | (DataType::Time, DataType::Interval)
    )
}

/// Whether PostgreSQL prefers it among the types of its kind.
fn preferred(t: DataType) -> bool {
    matches!(
        t,
        DataType::Text
            | DataType::Float
            | DataType::Bool
            | DataType::TimestampTz
            | DataType::Interval
    )
}

/// A call of a routine: which one, and how its arguments are given.
#[derive(Clone, Debug)]
pub struct Chosen {
    /// The routine.
    pub routine: Arc<Routine>,
    /// For each argument it is given, the call's argument there (`None`:
    /// its default); a variadic one's are those from it on.
    pub from: Vec<Option<usize>>,
    /// Whether the variadic argument's items are given one by one.
    pub spread: bool,
}

/// How `r` would take a call's arguments, `names` those given by name
/// (`None`: by place) and `array` whether the last is written `VARIADIC`.
fn fit(r: &Arc<Routine>, names: &[Option<String>], array: bool) -> Option<Chosen> {
    let given: Vec<&Argument> = r.called().collect();
    let variadic = given.last().is_some_and(|a| a.mode == Mode::Variadic);
    if array && !variadic {
        return None;
    }
    let spread = variadic && !array;
    let placed = names.iter().take_while(|n| n.is_none()).count();
    let mut from = vec![None; given.len()];
    for (i, slot) in from.iter_mut().enumerate().take(placed) {
        *slot = Some(i);
    }
    if placed > given.len() && !spread {
        return None;
    }
    for (i, n) in names.iter().enumerate().skip(placed) {
        let at = given.iter().position(|a| a.name == *n)?;
        if from[at].replace(i).is_some() || (spread && at + 1 == given.len()) {
            return None;
        }
    }
    let complete = given
        .iter()
        .zip(&from)
        .all(|(a, f)| f.is_some() || a.default.is_some());
    complete.then(|| Chosen {
        routine: r.clone(),
        from,
        spread,
    })
}

impl Chosen {
    /// The type argument `i` of the call is taken as.
    fn wants(&self, i: usize) -> Option<DataType> {
        let given: Vec<&Argument> = self.routine.called().collect();
        let last = given.len().checked_sub(1)?;
        if self.spread && self.from[last].is_some_and(|f| i >= f) {
            return given[last].ty.element();
        }
        let at = self.from.iter().position(|f| *f == Some(i))?;
        Some(given[at].ty)
    }

    /// The types the call's `n` arguments are taken as.
    pub fn types(&self, n: usize) -> Result<Vec<DataType>> {
        (0..n)
            .map(|i| {
                self.wants(i)
                    .ok_or_else(|| Error::internal("a routine's argument"))
            })
            .collect()
    }
}

/// Which of `routines` a call with arguments of `args` means: the one
/// whose types they are, else the one the fewest are converted for
/// (`42883`: none, `42725`: more than one).
pub fn choose(
    routines: &[Arc<Routine>],
    name: &str,
    args: &[ArgInfo],
    names: &[Option<String>],
    array: bool,
) -> Result<Chosen> {
    let shown = || {
        let types = args.iter().map(|a| a.ty.filter(|_| !a.text_literal));
        signature(name, types)
    };
    let known = |i: usize| args[i].ty.filter(|_| !args[i].text_literal);
    let takes = |c: &Chosen| {
        (0..args.len()).all(|i| {
            let Some(want) = c.wants(i) else { return false };
            known(i).is_none_or(|t| converts(t, want))
        })
    };
    let mut left: Vec<Chosen> = routines
        .iter()
        .filter_map(|r| fit(r, names, array))
        .filter(takes)
        .collect();
    // Of those left, the ones that do best by a measure.
    let best = |left: &mut Vec<Chosen>, of: &dyn Fn(&Chosen) -> usize| {
        if let Some(most) = left.iter().map(of).max() {
            left.retain(|c| of(c) == most);
        }
    };
    let count = |f: &dyn Fn(usize, DataType) -> bool, c: &Chosen| {
        (0..args.len())
            .filter(|&i| c.wants(i).is_some_and(|w| f(i, w)))
            .count()
    };
    best(&mut left, &|c| count(&|i, w| known(i) == Some(w), c));
    best(&mut left, &|c| {
        count(&|i, w| known(i) == Some(w) || preferred(w), c)
    });
    // An untyped literal is text where one takes it so.
    best(&mut left, &|c| {
        count(&|i, w| known(i).is_none() && w.is_text(), c)
    });
    // Items one by one, and defaults, only where nothing else does.
    best(&mut left, &|c| usize::from(!c.spread));
    best(&mut left, &|c| {
        c.from.iter().filter(|f| f.is_some()).count() + usize::MAX / 2 - c.from.len()
    });
    match left.len() {
        1 => Ok(left.remove(0)),
        0 => Err(
            Error::undefined_function(format!("function {} does not exist", shown())).with_hint(
                "No function matches the given name and argument types. You might need to add \
                 explicit type casts.",
            ),
        ),
        _ => Err(
            Error::ambiguous_function(format!("function {} is not unique", shown())).with_hint(
                "Could not choose a best candidate function. You might need to add explicit \
                 type casts.",
            ),
        ),
    }
}

/// The routine whose privileges are kept by `object`.
pub fn by_object(txn: &dyn KvTxn, object: &str) -> Result<Option<Arc<Routine>>> {
    let Some((name, number)) = object.split_once(OBJECT) else {
        return Ok(None);
    };
    Ok(named(txn, name)?
        .iter()
        .find(|r| r.number.to_string() == number)
        .cloned())
}

/// A routine's name out of [`Routine::object`], for a message.
pub fn shown_object(object: &str) -> &str {
    object.split(OBJECT).next().unwrap_or(object)
}

// --------------------------------------------------- made, changed, dropped

/// The type written `t`: itself, the domain it is, or the relation whose
/// rows it means.
fn type_of(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &SqlType,
    m: &crate::ast::TypeMod,
) -> Result<(DataType, Option<String>)> {
    let mut t = t.clone();
    let (mut len, mut numeric) = (m.max_len, m.numeric);
    // (A cursor of PL/pgSQL is known by its name.)
    if matches!(&t, SqlType::Named { schema: None, name, array: false } if name == "refcursor") {
        return Ok((DataType::Text, None));
    }
    let domain = crate::usertypes::settle(txn, &mut t, &mut len, &mut numeric)?;
    if let SqlType::Named { name, .. } = &t
        && [
            "anyelement",
            "anyarray",
            "anynonarray",
            "anycompatible",
            "trigger",
            "event_trigger",
        ]
        .contains(&name.as_str())
    {
        return Err(Error::feature(format!(
            "a routine of the pseudo-type {name}"
        )));
    }
    Ok((crate::binder::column_type(txn, reg, &t)?, domain))
}

/// The relation `t` names, if it is no type.
pub(crate) fn relation_of(txn: &dyn KvTxn, reg: &Registry, t: &SqlType) -> Result<Option<String>> {
    let SqlType::Named {
        schema,
        name,
        array: false,
    } = t
    else {
        return Ok(None);
    };
    let full = crate::schemas::with_schema(schema.as_deref(), name);
    let known = reg.type_named(name).is_some() || crate::usertypes::is_type(txn, &full)?;
    Ok((!known && columns_of(txn, &full)?.is_some()).then_some(full))
}

/// The columns of relation `name`.
fn columns_of(txn: &dyn KvTxn, name: &str) -> Result<Option<Vec<(String, DataType)>>> {
    if let Some(t) = crate::catalog::get_table(txn, name)? {
        return Ok(Some(
            t.columns.into_iter().map(|c| (c.name, c.ty)).collect(),
        ));
    }
    Ok(crate::views::get(txn, name)?.map(|v| v.columns))
}

fn names_record(t: &SqlType) -> bool {
    matches!(t, SqlType::Named { schema: None, name, array: false } if name == "record")
}

/// `trigger`, `event_trigger`.
fn fires(t: &SqlType) -> Option<Fires> {
    let SqlType::Named {
        schema: None,
        name,
        array: false,
    } = t
    else {
        return None;
    };
    [Fires::Trigger, Fires::Event]
        .into_iter()
        .find(|f| f.word() == name)
}

fn is_void(t: &SqlType) -> bool {
    matches!(t, SqlType::Named { name, array: false, .. } if name == "void")
}

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid_function_definition(message)
}

impl Routine {
    /// The columns of its rows, by the names a `FROM` gives them; the one
    /// of a routine that names none is called as it is.
    pub fn output(&self, txn: &dyn KvTxn) -> Result<Vec<(String, DataType)>> {
        if let Some(t) = &self.row_of {
            return columns_of(txn, t)?.ok_or_else(|| {
                Error::undefined_table(format!("relation \"{}\" does not exist", shown(t)))
            });
        }
        let named = self.columns();
        if !named.is_empty() {
            return Ok(named
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    let name = a.name.clone();
                    (name.unwrap_or_else(|| format!("column{}", i + 1)), a.ty)
                })
                .collect());
        }
        let own = crate::schemas::plain(&self.name).to_string();
        Ok(self.returns.map(|t| (own, t)).into_iter().collect())
    }

    /// How many columns a row it returns has ([`output`](Self::output)'s).
    pub(crate) fn width(&self, txn: &dyn KvTxn) -> Result<usize> {
        if self.row_of.is_some() {
            return Ok(self.output(txn)?.len());
        }
        Ok(
            match self.args.iter().filter(|a| a.mode.returned()).count() {
                0 => usize::from(self.returns.is_some()),
                n => n,
            },
        )
    }

    fn set_options(&mut self, options: &[RoutineOption]) -> Result<()> {
        for o in options {
            match o {
                RoutineOption::Volatility(v) => self.volatility = *v,
                RoutineOption::Strict(s) => self.strict = *s,
                RoutineOption::Definer(d) => self.definer = *d,
                RoutineOption::Reach(r) => self.reach = *r,
                RoutineOption::Planner => {}
                RoutineOption::Reset(None) => self.settings.clear(),
                RoutineOption::Reset(Some(n)) => self.settings.retain(|(k, _)| k != n),
                RoutineOption::Set(name, value) => {
                    let value = own_setting(name, value.as_deref(), "routine")?;
                    self.settings.retain(|(k, _)| k != name);
                    self.settings.push((name.clone(), value));
                }
            }
        }
        Ok(())
    }
}

/// The value of `SET name = value | FROM CURRENT` on a `what`.
pub(crate) fn own_setting(name: &str, value: Option<&str>, what: &str) -> Result<String> {
    if name != crate::schemas::SEARCH_PATH && !name.contains('.') {
        return Err(Error::feature(format!(
            "SET {name} on a {what}: search_path and settings of your own (app.name) are"
        )));
    }
    Ok(match value {
        Some(v) => v.to_string(),
        None if name == crate::schemas::SEARCH_PATH => crate::schemas::current_path(),
        None => (crate::access::current().settings.get(name).cloned()).unwrap_or_default(),
    })
}

/// `CREATE [OR REPLACE] FUNCTION | PROCEDURE`.
pub fn create(txn: &mut dyn KvTxn, reg: &Registry, c: &CreateRoutine) -> Result<()> {
    crate::schemas::holds_new(&*txn, &c.name)?;
    let mut args: Vec<Argument> = Vec::new();
    for a in &c.args {
        let (ty, domain) = type_of(&*txn, reg, &a.ty, &a.typmod)?;
        if let Some(n) = &a.name
            && args
                .iter()
                .any(|b| b.name.as_ref() == Some(n) && b.mode.given() == a.mode.given())
        {
            return Err(invalid(format!(
                "parameter name \"{n}\" used more than once"
            )));
        }
        if a.mode == Mode::Variadic && ty.element().is_none() {
            return Err(invalid("VARIADIC parameter must be an array"));
        }
        if a.mode.given() && args.iter().any(|b| b.mode == Mode::Variadic) {
            return Err(invalid(
                "VARIADIC parameter must be the last input parameter",
            ));
        }
        if !a.mode.given() && a.default.is_some() {
            return Err(invalid("only input parameters can have default values"));
        }
        if c.kind == RoutineKind::Procedure && a.mode == Mode::Out {
            let before = |f: &dyn Fn(&Argument) -> bool| args.iter().any(f);
            if before(&|b| b.mode == Mode::Variadic) {
                return Err(invalid("VARIADIC parameter must be the last parameter"));
            }
            if before(&|b| b.default.is_some()) {
                return Err(invalid(
                    "procedure OUT parameters cannot appear after one with a default value",
                ));
            }
        }
        if a.mode.given()
            && a.mode != Mode::Variadic
            && a.default.is_none()
            && args.iter().any(|b| b.default.is_some())
        {
            return Err(invalid(
                "input parameters after one with a default value must also have defaults",
            ));
        }
        args.push(Argument {
            name: a.name.clone(),
            mode: a.mode,
            ty,
            domain,
            default: a.default.clone(),
        });
    }
    let out: Vec<DataType> = args
        .iter()
        .filter(|a| a.mode.returned())
        .map(|a| a.ty)
        .collect();
    // What several columns make, or the one there is.
    let made = match out.as_slice() {
        [] => None,
        [one] => Some(*one),
        _ => Some(DataType::Record),
    };
    let (mut returns, mut domain, mut row_of) = (made, None, None);
    let fires = c.returns.as_ref().and_then(|(t, _)| fires(t));
    if let Some(f) = fires {
        if c.kind == RoutineKind::Function && !args.is_empty() {
            return Err(invalid(match f {
                Fires::Trigger => "trigger functions cannot have declared arguments",
                Fires::Event => "event trigger functions cannot have declared arguments",
            })
            .with_hint(
                "The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV instead.",
            ));
        }
        if c.language.as_deref() != Some(PLPGSQL) {
            return Err(invalid(format!(
                "SQL functions cannot return type {}",
                f.word()
            )));
        }
        if c.set {
            return Err(invalid(format!(
                "PL/pgSQL functions cannot return type SETOF {}",
                f.word()
            )));
        }
        returns = (f == Fires::Trigger).then_some(DataType::Record);
    } else if let Some((t, m)) = &c.returns {
        if is_void(t) {
            if made.is_some() {
                return Err(invalid(format!(
                    "function result type must be {} because of OUT parameters",
                    made.map_or("record", DataType::name)
                )));
            }
        } else if made.is_some() && names_record(t) {
            if made != Some(DataType::Record) {
                return Err(invalid(format!(
                    "function result type must be {} because of OUT parameters",
                    made.map_or("record", DataType::name)
                )));
            }
        } else if let Some(r) = relation_of(&*txn, reg, t)? {
            (returns, row_of) = (Some(DataType::Record), Some(r));
        } else {
            if names_record(t) {
                return Err(
                    Error::feature("a function returning record without OUT parameters")
                        .with_hint("Name its columns: RETURNS TABLE (name type, …)."),
                );
            }
            let (ty, d) = type_of(&*txn, reg, t, m)?;
            if made.is_some_and(|m| m != ty) {
                return Err(invalid(format!(
                    "function result type must be {} because of OUT parameters",
                    made.map_or("record", DataType::name)
                )));
            }
            (returns, domain) = (Some(ty), d);
        }
        if row_of.is_some() && made.is_some() {
            return Err(invalid(
                "a function of a table's rows has no OUT parameters",
            ));
        }
    } else if made.is_none() && c.kind == RoutineKind::Function {
        return Err(invalid("function result type must be specified"));
    }
    let language = match (&c.language, c.atomic) {
        (Some(l), _) => l.clone(),
        (None, true) => "sql".into(),
        (None, false) => return Err(invalid("no language specified")),
    };
    known_language(&language)?;
    let Some(body) = c.body.clone() else {
        return Err(invalid("no function body specified"));
    };
    let mut r = Routine {
        name: c.name.clone(),
        number: 0,
        kind: c.kind,
        args,
        returns,
        domain,
        row_of,
        set: c.set,
        atomic: c.atomic,
        language,
        body,
        volatility: Volatility::Volatile,
        strict: false,
        definer: false,
        reach: Reach::default(),
        owner: crate::access::current().user.clone(),
        settings: Vec::new(),
        enabled: true,
        fires,
        comment: None,
        frame: KeptFrame::default(),
    };
    r.set_options(&c.options)?;
    let types: Vec<DataType> = r.given().map(|a| a.ty).collect();
    let there = named(&*txn, &r.name)?;
    if let Some(old) = there.iter().find(|o| o.as_given(&types)) {
        replaces(&*txn, old, &r, c.replace)?;
        // (Its entries are what the old one gave.)
        if old.definition() != r.definition() {
            let users = crate::routine_uses::users(txn, reg, old)?;
            let index =
                |u: &&crate::routine_uses::User| matches!(u, crate::routine_uses::User::Index(_));
            if let Some(u) = users.iter().find(index) {
                return Err(Error::dependent_objects(format!(
                    "cannot replace {} {} because {} is made with it",
                    r.kind.word(),
                    r.signature(),
                    u.shown()
                ))
                .with_hint("Drop the index, replace it, and make the index again."));
            }
        }
        r.number = old.number;
        r.owner = old.owner.clone();
        r.comment = old.comment.clone();
        r.enabled = old.enabled;
    } else {
        // (A set and a value of one name are told apart by how many
        // arguments a call gives.)
        if let Some(o) = there
            .iter()
            .find(|o| o.set != r.set && o.given().count() == types.len())
        {
            return Err(Error::feature(format!(
                "{} beside {}, one of which returns a set",
                r.signature(),
                o.signature()
            )));
        }
        r.number = there.iter().map(|o| o.number + 1).max().unwrap_or(0);
    }
    if r.atomic {
        let body = r.body.trim_end().trim_end_matches(';');
        r.body = crate::routine_uses::qualified(&*txn, reg, body)?;
    }
    check_defaults(&*txn, reg, &r)?;
    if exactly(&*txn, &r.name, &types)?.is_none() {
        crate::privileges::on_create_routine(txn, &r)?;
    }
    put(txn, &r)?;
    // Bound as it will be, itself there to be called.
    let check = crate::expr::setting(CHECK_BODIES);
    if check.is_some_and(|v| ["off", "false", "no", "0"].contains(&v.as_str())) {
        return Ok(());
    }
    validate(txn, reg, &r)
}

/// The languages a routine's body may be in.
pub const LANGUAGES: [&str; 2] = ["sql", PLPGSQL];
const PLPGSQL: &str = "plpgsql";

fn known_language(l: &str) -> Result<()> {
    match LANGUAGES.contains(&l) {
        true => Ok(()),
        false => Err(
            Error::undefined_object(format!("language \"{l}\" does not exist"))
                .with_hint("Use LANGUAGE sql or LANGUAGE plpgsql."),
        ),
    }
}

/// `DO [LANGUAGE language] body`.
pub fn run_block(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    language: &str,
    body: &str,
) -> Result<Output> {
    known_language(language)?;
    if language != PLPGSQL {
        return Err(Error::feature(format!(
            "language \"{language}\" does not support inline code execution"
        )));
    }
    let r = Routine {
        name: String::new(),
        number: 0,
        kind: RoutineKind::Function,
        args: Vec::new(),
        returns: None,
        domain: None,
        row_of: None,
        set: false,
        atomic: false,
        language: language.into(),
        body: body.into(),
        volatility: Volatility::Volatile,
        strict: false,
        definer: false,
        reach: Reach::default(),
        owner: crate::access::current().user.clone(),
        settings: Vec::new(),
        enabled: true,
        fires: None,
        comment: None,
        frame: KeptFrame::default(),
    };
    run(txn, reg, &r, &[])?;
    Ok(Output::Command("DO".into()))
}

/// Whether `new` may stand in place of `old`.
fn replaces(txn: &dyn KvTxn, old: &Routine, new: &Routine, replace: bool) -> Result<()> {
    if replace {
        require_owner(txn, old)?;
        return replaceable(old, new);
    }
    Err(Error::duplicate_function(format!(
        "function {} already exists with same argument types",
        crate::schemas::shown(&new.name)
    )))
}

/// Whether `new` is one `CREATE OR REPLACE` takes in place of `old`.
pub(crate) fn replaceable(old: &Routine, new: &Routine) -> Result<()> {
    if old.kind != new.kind {
        return Err(
            Error::wrong_object_type("cannot change routine kind").with_hint(format!(
                "\"{}\" is a {}.",
                shown(&old.name),
                old.kind.word()
            )),
        );
    }
    let drop_first = || {
        format!(
            "Use DROP {} {} first.",
            old.kind.word().to_uppercase(),
            old.signature()
        )
    };
    let columns = |r: &Routine| -> Vec<(Option<String>, DataType)> {
        r.columns().iter().map(|a| (a.name.clone(), a.ty)).collect()
    };
    if (old.returns, &old.domain, &old.row_of, old.set, old.fires)
        != (new.returns, &new.domain, &new.row_of, new.set, new.fires)
        || columns(old) != columns(new)
    {
        return Err(
            invalid("cannot change return type of existing function").with_hint(drop_first())
        );
    }
    for (a, b) in old.given().zip(new.given()) {
        if a.name.is_some() && a.name != b.name {
            return Err(invalid(format!(
                "cannot change name of input parameter \"{}\"",
                a.name.as_deref().unwrap_or_default()
            ))
            .with_hint(drop_first()));
        }
        if a.default.is_some() && b.default.is_none() {
            return Err(
                invalid("cannot remove parameter defaults from existing function")
                    .with_hint(drop_first()),
            );
        }
    }
    Ok(())
}

/// Each default is a value of its argument's type, and reads no column.
fn check_defaults(txn: &dyn KvTxn, reg: &Registry, r: &Routine) -> Result<()> {
    for a in r.given() {
        let Some(text) = &a.default else { continue };
        let e = crate::parser::parse_expr(text)?;
        let (x, t) = crate::binder::Binder::new(txn, reg).expr(&e, &Default::default())?;
        if let crate::expr::Expr::Literal(v) = x {
            crate::enums::cast(txn, v, a.ty)?;
        } else if let Some(t) = t
            && !assignable(t, a.ty)
        {
            return Err(Error::type_mismatch(format!(
                "argument of DEFAULT must be type {}, not type {t}",
                a.ty
            )));
        }
    }
    Ok(())
}

/// Whether a value of `from` is stored as one of `to` without a cast.
pub(crate) fn assignable(from: DataType, to: DataType) -> bool {
    converts(from, to)
        || (from.is_number() && to.is_number())
        || (from.is_datetime() && to.is_datetime())
        || to.is_text()
        || (from == DataType::Record && matches!(to, DataType::Composite(_)))
}

/// The routine `n` names (`42883`, `42725`, `42809`).
pub fn existing(txn: &dyn KvTxn, reg: &Registry, n: &Naming) -> Result<Arc<Routine>> {
    let word = n.kind.map_or("routine", RoutineKind::word);
    let all = named(txn, &n.name)?;
    let kind = |r: &&Arc<Routine>| n.kind.is_none_or(|k| k == r.kind);
    let Some(args) = &n.args else {
        let mut of_kind = all.iter().filter(kind);
        return match (of_kind.next(), of_kind.next()) {
            (Some(r), None) => Ok(r.clone()),
            (Some(_), Some(_)) => Err(Error::ambiguous_function(format!(
                "{word} name \"{}\" is not unique",
                shown(&n.name)
            ))
            .with_hint(format!(
                "Specify the argument list to select the {word} unambiguously."
            ))),
            (None, _) => Err(Error::undefined_function(format!(
                "could not find a {word} named \"{}\"",
                shown(&n.name)
            ))),
        };
    };
    let types: Vec<DataType> = args
        .iter()
        .filter(|(m, _)| m.given())
        .map(|(_, t)| Ok(type_of(txn, reg, t, &Default::default())?.0))
        .collect::<Result<_>>()?;
    let sig = signature(&n.name, types.iter().map(|t| Some(*t)));
    match all.iter().find(|r| r.as_given(&types)) {
        Some(r) if kind(&r) => Ok(r.clone()),
        Some(_) => Err(Error::wrong_object_type(format!("{sig} is not a {word}"))),
        None => Err(Error::undefined_function(format!(
            "{word} {sig} does not exist"
        ))),
    }
}

/// What a `GRANT` names, each stored routine as its object.
pub fn granted(
    txn: &dyn KvTxn,
    reg: &Registry,
    target: &crate::privileges::Target,
) -> Result<crate::privileges::Target> {
    let mut target = target.clone();
    let named: Vec<Naming> = std::mem::take(&mut target.routines);
    for n in named {
        if reg.has_function(&n.name) {
            target.objects.push(n.name);
        } else {
            target.objects.push(existing(txn, reg, &n)?.object());
        }
    }
    if let (Kind::Function, Some(s)) = (target.kind, &target.all_in_schema) {
        if !crate::schemas::exists(txn, s)? {
            return Err(crate::schemas::missing(s));
        }
        let of = all(txn)?;
        let there = of
            .iter()
            .filter(|r| crate::schemas::schema_of(&r.name) == s);
        target.objects = there.map(Routine::object).collect();
        target.all_in_schema = None;
    }
    Ok(target)
}

fn require_owner(txn: &dyn KvTxn, r: &Routine) -> Result<()> {
    if Checker::new().owns(txn, Kind::Function, &r.object())? {
        return Ok(());
    }
    Err(Error::insufficient_privilege(format!(
        "must be owner of {} {}",
        r.kind.word(),
        shown(&r.name)
    )))
}

/// `ALTER FUNCTION | PROCEDURE | ROUTINE`.
pub fn alter(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    n: &Naming,
    change: &RoutineChange,
) -> Result<RoutineKind> {
    let mut r = Routine::clone(&*existing(&*txn, reg, n)?);
    require_owner(&*txn, &r)?;
    let kind = r.kind;
    match change {
        RoutineChange::Rename(to) => {
            if *to == r.name {
                return Ok(kind);
            }
            crate::schemas::require_create(&Checker::new(), &*txn, to)?;
            crate::schemas::holds_new(&*txn, to)?;
            let types: Vec<DataType> = r.given().map(|a| a.ty).collect();
            if exactly(&*txn, to, &types)?.is_some() {
                return Err(Error::duplicate_function(format!(
                    "function {} already exists in schema \"{}\"",
                    signature(crate::schemas::plain(to), types.into_iter().map(Some)),
                    crate::schemas::schema_of(to)
                )));
            }
            rename(txn, reg, &r.object(), to)?;
            return Ok(kind);
        }
        RoutineChange::Owner(to) => {
            let to = &crate::schemas::may_be_owner(&*txn, to)?;
            crate::privileges::new_owner(txn, Kind::Function, &r.object(), &r.owner, to)?;
            r.owner = to.clone();
        }
        RoutineChange::Enabled(on) => r.enabled = *on,
        RoutineChange::Options(o) => r.set_options(o)?,
    }
    put(txn, &r)?;
    Ok(kind)
}

/// The routine kept as `object` is called `to` now, and what calls it
/// follows.
pub(crate) fn rename(txn: &mut dyn KvTxn, reg: &Registry, object: &str, to: &str) -> Result<()> {
    let there = |txn: &dyn KvTxn| {
        by_object(txn, object)?.ok_or_else(|| Error::internal("a routine renamed is gone"))
    };
    let r = there(&*txn)?;
    crate::routine_uses::rename(txn, reg, &r, to)?;
    // (Its own body may call it.)
    let mut r = Routine::clone(&*there(&*txn)?);
    remove(txn, &r)?;
    r.name = to.to_string();
    let numbers = named(&*txn, to)?.iter().map(|o| o.number + 1).max();
    r.number = numbers.unwrap_or(0);
    crate::privileges::rename(txn, Kind::Function, object, &r.object())?;
    crate::triggers::function_renamed(txn, object, &r.object())?;
    crate::triggers::events::function_renamed(txn, object, &r.object())?;
    put(txn, &r)
}

/// The routine a `DROP` names, the role's to drop (`None`: it is not
/// there, and `if_exists`).
pub fn to_drop(
    txn: &dyn KvTxn,
    reg: &Registry,
    n: &Naming,
    if_exists: bool,
) -> Result<Option<Arc<Routine>>> {
    let r = match existing(txn, reg, n) {
        Err(e) if if_exists && ["42883", "42704", "3F000"].contains(&e.code) => return Ok(None),
        r => r?,
    };
    require_owner(txn, &r)?;
    Ok(Some(r))
}

/// Drops `r`, once nothing calls it.
pub fn drop(txn: &mut dyn KvTxn, r: &Routine) -> Result<()> {
    crate::privileges::forget(txn, Kind::Function, &r.object())?;
    remove(txn, r)
}

/// `COMMENT ON FUNCTION | PROCEDURE | ROUTINE`.
pub fn comment(txn: &mut dyn KvTxn, reg: &Registry, n: &Naming, text: Option<&str>) -> Result<()> {
    let mut r = Routine::clone(&*existing(&*txn, reg, n)?);
    require_owner(&*txn, &r)?;
    r.comment = text.map(str::to_string);
    put(txn, &r)
}

// ---------------------------------------------------------------- it runs

/// What a routine's body may name: its arguments.
pub struct Frame {
    /// Its name, before an argument's (`f.x`).
    name: String,
    args: Vec<(Option<String>, Option<DataType>)>,
    /// The fields of the arguments that are records whose fields are known.
    fields: Vec<Option<Fields>>,
}

/// The fields of a record or row variable of PL/pgSQL.
pub(crate) type Fields = Arc<Vec<crate::composites::Attribute>>;

/// The fields of `x`, of type `t`, where it is a record variable of the
/// routine whose body is bound, or a call of one that returns a row.
pub(crate) fn record_fields(
    txn: &dyn KvTxn,
    x: &crate::expr::Expr,
    t: Option<DataType>,
) -> Option<Fields> {
    use crate::expr::Expr;
    match x {
        _ if t != Some(DataType::Record) => None,
        Expr::Param(i) => frame()?.fields.get(*i)?.clone(),
        Expr::Call(f, _) => {
            if let Some(fields) = f.fields() {
                return Some(fields);
            }
            let one = |(name, ty)| crate::composites::Attribute {
                name,
                ty,
                max_len: None,
                numeric: None,
            };
            let columns = f.routine()?.output(txn).ok()?;
            Some(Arc::new(columns.into_iter().map(one).collect()))
        }
        _ => None,
    }
}

thread_local! {
    /// The routines whose bodies are being bound as [`expression`]s.
    static UNFOLDING: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static FRAME: RefCell<Option<Arc<Frame>>> = const { RefCell::new(None) };
}

impl Frame {
    fn of(r: &Routine) -> Arc<Frame> {
        Arc::new(Frame {
            name: crate::schemas::plain(&r.name).to_string(),
            args: r.given().map(|a| (a.name.clone(), Some(a.ty))).collect(),
            fields: Vec::new(),
        })
    }

    /// Of a statement of PL/pgSQL, whose names are parameters already:
    /// their types, and the fields of the records.
    pub(crate) fn of_values(values: Vec<(Option<DataType>, Option<Fields>)>) -> Arc<Frame> {
        let (args, fields) = values.into_iter().map(|(t, f)| ((None, t), f)).unzip();
        Arc::new(Frame {
            name: String::new(),
            args,
            fields,
        })
    }

    /// The routine's name, without its schema.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Runs `f` as the body of the routine it is of.
    pub(crate) fn enter<T>(self: &Arc<Self>, f: impl FnOnce() -> T) -> T {
        struct Back(Option<Arc<Frame>>);
        impl Drop for Back {
            fn drop(&mut self) {
                FRAME.with(|x| *x.borrow_mut() = self.0.take());
            }
        }
        let _back = Back(FRAME.with(|x| x.replace(Some(self.clone()))));
        f()
    }

    /// The types of `$1`, `$2`, … in the body.
    pub fn types(&self) -> Vec<Option<DataType>> {
        self.args.iter().map(|(_, t)| *t).collect()
    }

    /// Which argument `name` (`table.name`) is.
    pub fn argument(&self, table: Option<&str>, name: &str) -> Option<(usize, DataType)> {
        if table.is_some_and(|t| t != self.name) {
            return None;
        }
        let i = self
            .args
            .iter()
            .position(|(n, _)| n.as_deref() == Some(name))?;
        Some((i, self.args[i].1?))
    }
}

/// The routine whose body is being bound, if one is.
pub fn frame() -> Option<Arc<Frame>> {
    FRAME.with(|f| f.borrow().clone())
}

/// `54001` unless the stack has room for a body `height` high.
pub(crate) fn room(height: usize) -> Result<()> {
    let depth = LEVELS.with(|l| l.borrow().len());
    let fits = match nucleus_platform::stack::left() {
        Some(left) => depth <= MAX_DEPTH && left >= RESERVE + height * LEVEL,
        None => {
            // (Bodies as high as a statement may be, a few; low ones, more.)
            depth <= MAX_DEPTH_UNKNOWN && depth * height <= crate::parser::MAX_NESTING
        }
    };
    if fits {
        return Ok(());
    }
    Err(Error::statement_too_complex(
        "stack depth limit exceeded: routines call one another too deeply",
    ))
}

/// A body read: its statements, and the key their plans are kept by.
struct Body {
    statements: Vec<Statement>,
    /// How high they are ([`crate::parser::parse_body`]).
    height: usize,
    key: String,
}

/// What a body of `r` read under `path` by `user` is kept by.  (Made at
/// each call: put together, not formatted.)
pub(crate) fn body_key(of: &str, r: &Routine, path: &str, user: &str) -> String {
    let mut key = String::with_capacity(r.name.len() + path.len() + user.len() + 16);
    key.push_str(of);
    key.push_str(&r.name);
    key.push(OBJECT);
    push_number(&mut key, r.number as usize);
    for part in [path, user] {
        key.push('\0');
        key.push_str(part);
    }
    key
}

/// The key of the `n`th piece of the body kept by `key`.
pub(crate) fn numbered(key: &str, n: usize) -> String {
    let mut out = String::with_capacity(key.len() + 32);
    out.push_str(key);
    out.push('\0');
    push_number(&mut out, n);
    out
}

fn push_number(to: &mut String, n: usize) {
    if n >= 10 {
        push_number(to, n / 10);
    }
    to.push(char::from(b'0' + (n % 10) as u8));
}

/// The body of `r`, its names looked up by the path in force.
fn body(txn: &dyn KvTxn, reg: &Registry, r: &Routine) -> Result<Arc<Body>> {
    let who = crate::access::current();
    let path = crate::schemas::current_path();
    let key = body_key("\u{2}", r, &path, &who.user);
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Body, &key, || {
        let given = who
            .settings
            .get(crate::schemas::SEARCH_PATH)
            .map(String::as_str);
        let named = if !r.atomic && crate::schemas::matters(txn, given, &who.user)? {
            crate::schemas::resolve(txn, reg, &r.body, &path)?
        } else {
            None
        };
        let (statements, height) = crate::parser::parse_body(named.as_deref().unwrap_or(&r.body))?;
        for s in &statements {
            allowed(r, s)?;
        }
        Ok(Arc::new(Body {
            statements,
            height,
            key: key.clone(),
        }))
    })
}

/// The expression `q` is, if it is `SELECT expression` and no more.
pub(crate) fn only_expression(q: &crate::ast::Query) -> Option<&crate::ast::Expr> {
    use crate::ast::{SelectItem, SetExpr};
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    let [SelectItem::Expr { expr, .. }] = s.items.as_slice() else {
        return None;
    };
    let plain = q.with.is_none()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.locking.is_empty()
        && !s.distinct
        && s.distinct_on.is_empty()
        && s.from.is_empty()
        && s.filter.is_none()
        && s.group_by.is_empty()
        && s.grouping_sets.is_none()
        && s.having.is_none()
        && s.windows.is_empty();
    plain.then_some(expr)
}

/// The body of `r` as an expression over its arguments (`$1`, …) and its
/// type, if it is one `SELECT` of one that reads nothing; with `checked`,
/// what it calls the caller may call.
pub(crate) fn expression(
    txn: &dyn KvTxn,
    reg: &Registry,
    r: &Routine,
    checked: bool,
) -> Option<(crate::expr::Expr, DataType)> {
    if r.language == PLPGSQL {
        return None;
    }
    let b = body(txn, reg, r).ok()?;
    let [Statement::Query(q)] = b.statements.as_slice() else {
        return None;
    };
    let expr = only_expression(q)?;
    if b.height > 100 {
        return None;
    }
    // One that calls itself, through others too, is a call.
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            UNFOLDING.with(|u| u.borrow_mut().pop());
        }
    }
    let object = r.object();
    if UNFOLDING.with(|u| u.borrow().contains(&object) || u.borrow().len() >= 16) {
        return None;
    }
    UNFOLDING.with(|u| u.borrow_mut().push(object));
    let _back = Back;
    // (What it calls is not called by whoever calls it.)
    crate::routine_uses::unnoted(|| {
        Frame::of(r).enter(|| {
            let binder = crate::binder::Binder::new(txn, reg);
            let mut binder = if checked { binder.checked() } else { binder };
            let (x, t) = binder.expr(expr, &Default::default()).ok()?;
            Some((x, t?))
        })
    })
}

/// `0A000` for a statement no body of SQL has.
pub(crate) fn allowed(r: &Routine, s: &Statement) -> Result<()> {
    if crate::session::of_a_session(s) {
        return Err(Error::feature(format!(
            "a statement about the session or its transaction in a {} of {}",
            r.kind.word(),
            if r.language == PLPGSQL {
                "PL/pgSQL"
            } else {
                "SQL"
            }
        )));
    }
    Ok(())
}

/// Binds the body of `r` as a call would, and holds its last statement to
/// what the routine returns.
fn validate(txn: &mut dyn KvTxn, reg: &Registry, r: &Routine) -> Result<()> {
    let want = r.output(&*txn)?;
    if r.language == PLPGSQL {
        let run = r.fires.map(|_| told(r));
        let r = run.as_ref().unwrap_or(r);
        return as_routine(&*txn, r, || crate::plpgsql::check(&*txn, reg, r));
    }
    as_routine(&*txn, r, || {
        let b = body(&*txn, reg, r)?;
        let mut last = None;
        for s in &b.statements {
            last = crate::session::columns_checked(&*txn, reg, s)?;
        }
        if want.is_empty() {
            return Ok(());
        }
        let mismatch = |why: &str| {
            invalid(format!(
                "return type mismatch in function declared to return {}",
                r.returns.map_or("void", DataType::name)
            ))
            .with_hint(why)
        };
        let Some(got) = last else {
            return Err(mismatch(
                "Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.",
            ));
        };
        if got.len() != want.len() {
            return Err(mismatch(&format!(
                "Final statement must return exactly {} column{}.",
                want.len(),
                if want.len() == 1 { "" } else { "s" }
            )));
        }
        for (i, (g, (_, w))) in got.iter().zip(&want).enumerate() {
            if !assignable(g.ty, *w) {
                return Err(mismatch(&format!(
                    "Final statement returns {} instead of {w} at column {}.",
                    g.ty,
                    i + 1
                )));
            }
        }
        Ok(())
    })
}

/// Binds the body of `r`: what it names is there.
pub(crate) fn bind_body(txn: &dyn KvTxn, reg: &Registry, r: &Routine) -> Result<()> {
    // (What PL/pgSQL names is looked up as it runs.)
    if r.language == PLPGSQL {
        return Ok(());
    }
    // (Read anew: `r` may not be stored so.)
    let statements = crate::parser::parse_body(&r.body)?.0;
    Frame::of(r).enter(|| {
        for s in &statements {
            crate::session::columns_checked(txn, reg, s)?;
        }
        Ok(())
    })
}

/// Runs `f` as whom `r` runs, with its settings and its arguments' names.
fn as_routine<T>(txn: &dyn KvTxn, r: &Routine, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let who = whom(txn, r)?;
    crate::access::with_who(&who, || Frame::of(r).enter(f))
}

/// Whom `r` runs as, with its settings.
fn whom(txn: &dyn KvTxn, r: &Routine) -> Result<Arc<crate::access::Who>> {
    let now = crate::access::current();
    let limit = crate::dbsettings::get(txn, crate::dbsettings::ROUTINE_REACH)?;
    let reach = (now.reach)
        .min(r.reach)
        .min(Reach::named(&limit).unwrap_or(Reach::Database));
    if !r.definer && r.settings.is_empty() && reach == now.reach {
        return Ok(now);
    }
    let mut who = match r.definer {
        true => now.lent(txn, &r.owner)?,
        false => crate::access::Who::clone(&now),
    };
    who.reach = reach;
    who.settings.extend(r.settings.iter().cloned());
    Ok(Arc::new(who))
}

/// Runs the body of `r` on `txn`: the rows it returns.
pub fn run(txn: &mut dyn KvTxn, reg: &Registry, r: &Routine, args: &[Value]) -> Result<Vec<Row>> {
    crate::budget::check_cancelled()?;
    // (Of one value, most: its type alone, no names put together.)
    let single = r.row_of.is_none() && !r.args.iter().any(|a| a.mode.returned());
    let want: Vec<DataType> = match (single, r.returns) {
        (true, ty) => ty.into_iter().collect(),
        _ => r.output(&*txn)?.into_iter().map(|(_, ty)| ty).collect(),
    };
    let who = whom(&*txn, r)?;
    let frame = r.frame.0.get_or_init(|| Frame::of(r));
    let mut rows = crate::access::with_who(&who, || {
        crate::triggers::hidden(|| {
            frame.enter(|| {
                if r.language == PLPGSQL {
                    room(0)?;
                    // (Under a function the transaction does not end.)
                    if r.kind == RoutineKind::Procedure || r.name.is_empty() {
                        return crate::plpgsql::run(txn, reg, r, args);
                    }
                    return crate::renewal::forbidden(|| crate::plpgsql::run(txn, reg, r, args));
                }
                let b = body(&*txn, reg, r)?;
                room(b.height)?;
                crate::renewal::forbidden(|| {
                    let mut rows = Vec::new();
                    let _called = UnderWay::sql(frame);
                    for (i, s) in b.statements.iter().enumerate() {
                        crate::plpgsql::statement(i + 1);
                        if r.volatility != Volatility::Volatile && !crate::session::read_only(s) {
                            return Err(Error::feature(format!(
                                "a statement that writes in a non-volatile function ({})",
                                r.signature()
                            ))
                            .with_hint("Declare it VOLATILE."));
                        }
                        let mut sink = Collect::default();
                        let key = numbered(&b.key, i);
                        let out = crate::catalog_cache::with_text(s, Some(&key), || {
                            crate::session::execute(txn, reg, s, args, &mut sink)
                        })
                        .map_err(|e| {
                            e.with_context(&crate::plpgsql::sql_line(frame.name(), i + 1))
                        })?;
                        rows = match out {
                            Output::Rows { rows, .. } => rows,
                            Output::Command(_) => sink.rows,
                        };
                    }
                    Ok::<_, Error>(rows)
                })
            })
        })
    })?;
    if want.is_empty() {
        rows.clear();
        return Ok(rows);
    }
    if !r.set {
        rows.truncate(1);
    }
    for row in &mut rows {
        if row.len() != want.len() {
            return Err(invalid(format!(
                "return type mismatch in function {}",
                r.signature()
            )));
        }
        for (v, ty) in row.iter_mut().zip(&want) {
            if !v.is_null() {
                *v = crate::enums::cast(&*txn, std::mem::replace(v, Value::Null), *ty)?;
            }
        }
    }
    Ok(rows)
}

/// `r`, a trigger's function, as it is run: what the trigger tells it are
/// arguments, the records first.
pub(crate) fn told(r: &Routine) -> Routine {
    let mut out = r.clone();
    let one = |name: &str, ty| Argument {
        name: Some(name.to_string()),
        mode: Mode::In,
        ty,
        domain: None,
        default: None,
    };
    out.args = match r.fires {
        Some(Fires::Trigger) => [("new", DataType::Record), ("old", DataType::Record)]
            .iter()
            .chain(&crate::triggers::VARIABLES)
            .map(|(n, t)| one(n, *t))
            .collect(),
        Some(Fires::Event) => crate::triggers::events::VARIABLES
            .iter()
            .map(|n| one(n, DataType::Text))
            .collect(),
        None => Vec::new(),
    };
    out
}

/// Runs `r` ([`told`]) for a trigger of `of`: `records` are the rows it
/// has, `NEW` and `OLD`, with their fields, `rest` the other variables.
pub(crate) fn fired(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    r: &Routine,
    of: &str,
    records: Vec<(Option<Row>, Fields)>,
    rest: Vec<Value>,
) -> Result<Value> {
    crate::budget::check_cancelled()?;
    switched_on(r)?;
    let who = whom(&*txn, r)?;
    let frame = r.frame.0.get_or_init(|| Frame::of(r));
    let row = crate::access::with_who(&who, || {
        frame.enter(|| {
            room(0)?;
            crate::renewal::forbidden(|| crate::plpgsql::fired(txn, reg, r, of, records, rest))
        })
    })?;
    Ok(row.unwrap_or(Value::Null))
}

/// `CALL procedure(arguments)`: a row of what its `OUT` arguments are, if
/// it has any.
pub fn call(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    args: &[crate::ast::Expr],
    params: &[Value],
) -> Result<Output> {
    let (r, values) = {
        let ro: &dyn KvTxn = &*txn;
        let (r, bound) = crate::binder::Binder::new(ro, reg)
            .checked()
            .procedure(name, args)?;
        let ctx = crate::expr::Ctx::new(ro, reg, params);
        let values = bound
            .iter()
            .map(|x| x.eval(&crate::exec::env(&Vec::new(), &ctx, None)))
            .collect::<Result<Vec<_>>>()?;
        (r, values)
    };
    // What functions of the arguments wrote is there before it.
    settle(txn)?;
    let rows = run(txn, reg, &r, &values)?;
    let columns = r.output(&*txn)?;
    if columns.is_empty() {
        return Ok(Output::Command("CALL".into()));
    }
    Ok(Output::Rows {
        columns: crate::session::columns_of(columns.into_iter().map(|(n, t)| (n, Some(t)))),
        rows,
    })
}

/// `55000` for one switched off.
pub fn callable(r: &Routine) -> Result<()> {
    if r.fires.is_some() {
        return Err(Error::feature(
            "trigger functions can only be called as triggers",
        ));
    }
    switched_on(r)
}

fn switched_on(r: &Routine) -> Result<()> {
    if r.enabled {
        return Ok(());
    }
    Err(
        Error::prerequisite(format!("{} {} is disabled", r.kind.word(), r.signature())).with_hint(
            format!(
                "ALTER {} {} ENABLE switches it on.",
                r.kind.word().to_uppercase(),
                r.signature()
            ),
        ),
    )
}

/// A stored function as an expression, or `FROM`, calls it.
pub struct Called {
    routine: Arc<Routine>,
    /// [`Routine::signature`].
    shown: String,
    columns: Vec<(String, DataType)>,
    /// The fields of its one value, of a composite type: `FROM`'s columns.
    fields: Option<Vec<(String, DataType)>>,
    /// Several columns are given as one value.
    whole: bool,
}

impl Called {
    /// A call of `r`, its rows one value each if `whole`.
    pub fn new(txn: &dyn KvTxn, r: Arc<Routine>, whole: bool) -> Result<Called> {
        callable(&r)?;
        let columns = r.output(txn)?;
        let fields = match columns.as_slice() {
            [(_, DataType::Composite(c))] if !whole => {
                let c = crate::composites::of(txn, *c)?;
                Some(
                    c.attributes
                        .iter()
                        .map(|a| (a.name.clone(), a.ty))
                        .collect(),
                )
            }
            _ => None,
        };
        Ok(Called {
            shown: shown(&r.name),
            columns,
            fields,
            routine: r,
            whole,
        })
    }

    /// Whether a row is a value of several fields.
    fn is_row(&self) -> bool {
        self.columns.len() > 1 || self.routine.row_of.is_some()
    }

    fn value(&self, mut row: Row) -> Value {
        match self.is_row() {
            false => row.swap_remove(0),
            true => Value::Record(row.into()),
        }
    }

    fn arguments(&self) -> Vec<Arg> {
        self.routine.given().map(|a| Arg::Convert(a.ty)).collect()
    }

    fn rows_of(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Vec<Row>> {
        let r = &*self.routine;
        if r.strict && args.iter().any(Value::is_null) {
            return Ok(Vec::new());
        }
        over(cx.txn(), |txn| run(txn, cx.registry(), r, args))
    }
}

impl ScalarFunction for Called {
    fn name(&self) -> &str {
        &self.shown
    }

    fn same(&self, other: &dyn ScalarFunction) -> bool {
        other
            .routine()
            .is_some_and(|r| r.name == self.routine.name && r.number == self.routine.number)
    }

    fn routine(&self) -> Option<&Routine> {
        Some(&self.routine)
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        let n = self.routine.given().count();
        n..=n
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        // (`void`: NULL, as PostgreSQL gives it.)
        let ty = self.routine.returns.unwrap_or(DataType::Text);
        Ok(Signature::new(self.arguments(), Returns::Type(Some(ty))))
    }

    fn strict(&self) -> bool {
        self.routine.strict
    }

    fn volatility(&self) -> Volatility {
        self.routine.volatility
    }

    fn parallel_safe(&self) -> bool {
        false
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let row = self.rows_of(cx, args)?.into_iter().next();
        if self.routine.returns.is_none() {
            return Ok(Value::Null);
        }
        Ok(row.map_or(Value::Null, |r| self.value(r)))
    }
}

impl TableFunction for Called {
    fn name(&self) -> &str {
        &self.shown
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        ScalarFunction::arity(self)
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<TableSignature> {
        let mut columns: Vec<_> = self
            .fields
            .as_ref()
            .unwrap_or(&self.columns)
            .iter()
            .map(|(n, t)| (n.clone(), Some(*t)))
            .collect();
        if self.whole && self.is_row() {
            columns = vec![(self.shown.clone(), Some(DataType::Record))];
        }
        // (`void`: one text of nothing.)
        if columns.is_empty() {
            columns.push((self.shown.clone(), Some(DataType::Text)));
        }
        Ok(TableSignature {
            args: self.arguments(),
            columns,
        })
    }

    fn rows(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Vec<Row>> {
        let mut rows = self.rows_of(cx, args)?;
        // A function of one value is one row, of nothing too.
        if !self.routine.set && rows.is_empty() {
            rows.push(match self.columns.len() {
                0 => vec![Value::Null],
                n => vec![Value::Null; n],
            });
        }
        if let Some(fields) = &self.fields {
            for row in &mut rows {
                *row = match row.pop() {
                    Some(Value::Record(f)) => f.to_vec(),
                    _ => vec![Value::Null; fields.len()],
                };
            }
        }
        if self.whole && self.is_row() {
            rows = rows.into_iter().map(|r| vec![self.value(r)]).collect();
        }
        Ok(rows)
    }
}

// ------------------------------------------------- what a statement holds

/// What the routines a running statement calls wrote, till it has read
/// what it reads.
#[derive(Default)]
struct Level {
    /// Their writes (`None`: with a routine that runs).
    held: Option<Changes>,
    /// The keys they wrote that have gone to the transaction.
    settled: HashSet<Vec<u8>>,
    /// What its triggers wait for.
    queue: crate::triggers::Queue,
}

/// `f` of what the triggers of the running statement wait for (`None`: no
/// statement runs).
pub(crate) fn queue<T>(f: impl FnOnce(&mut crate::triggers::Queue) -> T) -> Option<T> {
    LEVELS.with(|l| l.borrow_mut().last_mut().map(|l| f(&mut l.queue)))
}

thread_local! {
    /// The running statements', the innermost last.
    static LEVELS: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// The statement runs in a transaction that may not write only for
    /// what it looks like: a query.
    static READING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A volatile routine's call was bound ([`binding`]).
    static BOUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The code of [`may_write`]'s error, which no client sees.
const WRITES: &str = "WRITE";

/// Runs `f`, a query in a transaction begun to read (`reading`), or not.
pub(crate) fn reading<T>(reading: bool, f: impl FnOnce() -> T) -> T {
    let before = READING.with(|r| r.replace(reading));
    let out = f();
    READING.with(|r| r.set(before));
    out
}

/// Whether `e` says that the query is to run again, in a transaction that
/// may write.
pub(crate) fn wants_to_write(e: &Error) -> bool {
    e.code == WRITES
}

/// Runs `f`, which binds a query: whether that calls a routine that may
/// write.
pub(crate) fn binding<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let before = BOUND.with(|b| b.replace(false));
    let out = f();
    let bound = BOUND.with(|b| b.replace(before));
    BOUND.with(|b| b.set(before || bound));
    (out, bound)
}

/// Before a query's first row: it calls a routine that may write.
pub fn may_write() -> Result<()> {
    BOUND.with(|b| b.set(true));
    if READING.with(std::cell::Cell::get) {
        return Err(Error {
            code: WRITES,
            message: "the query calls a volatile function".into(),
            hint: None,
            more: None,
        });
    }
    Ok(())
}

/// Takes the level away however the statement ends.
struct Leave(usize);

impl Drop for Leave {
    fn drop(&mut self) {
        LEVELS.with(|l| l.borrow_mut().truncate(self.0));
    }
}

/// Runs a statement, `f`, with a level of its own; what its routines
/// wrote and still hold goes to `txn` when it went through, then its
/// `AFTER` triggers run.
pub fn statement<T>(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    f: impl FnOnce(&mut dyn KvTxn) -> Result<T>,
) -> Result<T> {
    let depth = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        l.push(Level::default());
        l.len() - 1
    });
    let _leave = Leave(depth);
    let out = f(txn)?;
    settle(txn)?;
    crate::triggers::fire(txn, reg)?;
    Ok(out)
}

/// What the running statement's routines hold goes to `txn`: once it has
/// read what it reads, before it writes.
pub fn settle(txn: &mut dyn KvTxn) -> Result<()> {
    let held = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        let level = l.last_mut()?;
        let held = level.held.take().filter(|c| !c.is_empty())?;
        level.settled.extend(held.keys().map(<[u8]>::to_vec));
        Some(held)
    });
    match held {
        Some(c) => Ok(c.apply(txn)?),
        None => Ok(()),
    }
}

/// Whether a routine of the running statement wrote anything.
pub fn touched_any() -> bool {
    LEVELS.with(|l| l.borrow().last().is_some_and(|l| !l.settled.is_empty()))
}

/// `27000` if a routine of the running statement wrote a row of `t` it is
/// about to write, whose old values it read before (`keys`: the rows').
/// (A table not stored by rows: any row of it.)
pub fn untouched<'k>(
    t: &crate::catalog::Table,
    mut keys: impl Iterator<Item = &'k [u8]>,
) -> Result<()> {
    if !touched_any() {
        return Ok(());
    }
    let by_key = t.storage == crate::storage::ROW;
    let touched = LEVELS.with(|l| {
        let l = l.borrow();
        let Some(level) = l.last() else { return false };
        keys.any(|k| match by_key {
            true => level.settled.contains(k),
            false => {
                // (A tag, then the table's id.)
                let table = |k: &'_ [u8]| k.get(1..5).map(<[u8]>::to_vec);
                let id = table(k);
                let mut wrote = level.settled.iter().filter(|s| s.first() != Some(&0));
                wrote.any(|s| table(s) == id)
            }
        })
    });
    if touched {
        return Err(Error::triggered_data_change(
            "tuple to be updated or deleted was already modified by an operation triggered by \
             the current command",
        )
        .with_hint(
            "Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes \
             to other rows.",
        ));
    }
    Ok(())
}

/// Runs `f`, which reads another catalog than the statement's — another
/// database's, or the past's: what the statement's routines wrote and hold
/// is not seen there, nor does what one writes there join it.
pub(crate) fn apart<T>(f: impl FnOnce() -> T) -> T {
    struct Back(Vec<Level>, Vec<String>, Option<Arc<Frame>>);
    impl Drop for Back {
        fn drop(&mut self) {
            LEVELS.with(|l| *l.borrow_mut() = std::mem::take(&mut self.0));
            UNFOLDING.with(|u| *u.borrow_mut() = std::mem::take(&mut self.1));
            FRAME.with(|x| *x.borrow_mut() = self.2.take());
        }
    }
    let _back = Back(
        LEVELS.with(std::cell::RefCell::take),
        UNFOLDING.with(std::cell::RefCell::take),
        FRAME.with(std::cell::RefCell::take),
    );
    let _writes = crate::storage::apart();
    f()
}

/// Runs `f`, a routine's body, on `base` with what the statement's
/// routines wrote before it; what it writes joins that.
pub fn over<T>(base: &dyn KvTxn, f: impl FnOnce(&mut dyn KvTxn) -> Result<T>) -> Result<T> {
    let Some(shared) = base.sync() else {
        return Err(Error::feature("a routine called here"));
    };
    let held = LEVELS.with(|l| l.borrow_mut().last_mut().map(|l| l.held.take()));
    let outside = held.is_none();
    let changes = held
        .flatten()
        .unwrap_or_else(|| Changes::new(MAX_HELD, &crate::catalog_cache::WATCHED));
    let mut txn = Over::new(shared, changes);
    let out = f(&mut txn)?;
    let changes = txn.into_changes();
    if !changes.is_empty() && (crate::beside::inside() || crate::time_travel::in_the_past()) {
        return Err(Error::read_only(
            "a routine that writes, called in another database or at a past time: \
             there a statement only reads",
        ));
    }
    if outside && !changes.is_empty() {
        return Err(Error::feature("a routine that writes, called here"));
    }
    LEVELS.with(|l| {
        if let Some(l) = l.borrow_mut().last_mut() {
            l.held = Some(changes);
        }
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine(number: u32, args: &[(Mode, DataType, bool)]) -> Arc<Routine> {
        Arc::new(Routine {
            name: "f".into(),
            number,
            kind: RoutineKind::Function,
            args: (args.iter().enumerate())
                .map(|(i, (mode, ty, default))| Argument {
                    name: Some(format!("a{i}")),
                    mode: *mode,
                    ty: *ty,
                    domain: None,
                    default: default.then(|| "1".into()),
                })
                .collect(),
            returns: Some(DataType::Integer),
            domain: Some("d".into()),
            row_of: Some("t".into()),
            set: false,
            atomic: true,
            language: "sql".into(),
            body: "SELECT 1".into(),
            volatility: Volatility::Stable,
            strict: true,
            definer: true,
            reach: Reach::default(),
            owner: "o".into(),
            settings: vec![("search_path".into(), "s".into())],
            enabled: true,
            fires: None,
            comment: Some("c".into()),
            frame: KeptFrame::default(),
        })
    }

    #[test]
    fn a_record_read_back() {
        let ints = DataType::Integer.array_of().unwrap();
        let r = routine(
            7,
            &[
                (Mode::In, DataType::Text, false),
                (Mode::Out, DataType::Numeric, false),
                (Mode::InOut, DataType::Date, true),
                (Mode::Variadic, ints, false),
                (Mode::Table, DataType::Bool, false),
            ],
        );
        assert_eq!(decode(&key("f", 7), &encode(&r)).unwrap(), *r);
    }

    /// Which of the overloads a call means, as PostgreSQL 18 chose it.
    #[test]
    fn the_one_called() {
        use DataType::{BigInt, Date, Float, Integer, Numeric, SmallInt, Text, Timestamp};
        let one = |n, t| routine(n, &[(Mode::In, t, false)]);
        let pick = |of: &[Arc<Routine>], args: &[Option<DataType>]| {
            let args: Vec<ArgInfo> = (args.iter())
                .map(|t| ArgInfo {
                    ty: t.or(Some(Text)),
                    text_literal: t.is_none(),
                })
                .collect();
            match choose(of, "f", &args, &vec![None; args.len()], false) {
                Ok(c) => c.routine.number.to_string(),
                Err(e) => e.code.to_string(),
            }
        };
        let numbers = [one(0, Integer), one(1, Numeric), one(2, Float)];
        assert_eq!(pick(&numbers, &[Some(Integer)]), "0");
        assert_eq!(pick(&numbers, &[Some(SmallInt)]), "2");
        assert_eq!(pick(&numbers, &[Some(BigInt)]), "2");
        assert_eq!(pick(&numbers, &[Some(Numeric)]), "1");
        assert_eq!(pick(&numbers, &[Some(Date)]), "42883");
        assert_eq!(pick(&[one(0, Integer), one(1, Text)], &[None]), "1");
        assert_eq!(pick(&[one(0, Integer), one(1, Date)], &[None]), "42725");
        assert_eq!(pick(&[one(0, Timestamp)], &[Some(Date)]), "0");
        assert_eq!(pick(&[one(0, Integer)], &[Some(BigInt)]), "42883");
        let ints = Integer.array_of().unwrap();
        let many = [
            one(0, Integer),
            routine(1, &[(Mode::Variadic, ints, false)]),
        ];
        assert_eq!(pick(&many, &[Some(Integer)]), "0");
        assert_eq!(pick(&many, &[Some(Integer); 3]), "1");
        let more = [routine(
            0,
            &[(Mode::In, Integer, false), (Mode::In, Integer, true)],
        )];
        assert_eq!(pick(&more, &[Some(Integer)]), "0");
        assert_eq!(pick(&more, &[]), "42883");
    }

    #[test]
    fn arguments_by_name() {
        let int = DataType::Integer;
        let r = [routine(
            0,
            &[
                (Mode::In, int, false),
                (Mode::In, int, true),
                (Mode::In, int, true),
            ],
        )];
        let arg = ArgInfo {
            ty: Some(int),
            text_literal: false,
        };
        let from = |names: &[Option<&str>]| {
            let names: Vec<_> = names.iter().map(|n| n.map(str::to_string)).collect();
            choose(&r, "f", &vec![arg; names.len()], &names, false)
                .map(|c| c.from)
                .map_err(|e| e.code)
        };
        assert_eq!(from(&[None, Some("a2")]), Ok(vec![Some(0), None, Some(1)]));
        assert_eq!(
            from(&[Some("a1"), Some("a0")]),
            Ok(vec![Some(1), Some(0), None])
        );
        assert_eq!(from(&[None, Some("a0")]), Err("42883"));
        assert_eq!(from(&[Some("a1")]), Err("42883"));
        assert_eq!(from(&[None, Some("b")]), Err("42883"));
    }
}
