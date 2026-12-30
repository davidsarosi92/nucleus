// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Bound expressions — names resolved to positions — and their evaluation.

use std::cell::RefCell;
use std::collections::HashMap;

use nucleus_kv::KvTxn;

use crate::ast::{BinaryOp, UnaryOp};
use crate::datetime as dt;
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::ext::{CallContext, FnRef, Registry};
use crate::plan::Plan;
use crate::types::{DataType, Row, Value, type_name};

/// A bound expression.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// A constant.
    Literal(Value),
    /// A column of the input row.
    Column(usize),
    /// A column of an enclosing query's row: `depth` 1 is the immediate
    /// enclosing query.
    Outer {
        /// How many queries up.
        depth: usize,
        /// The column there.
        index: usize,
    },
    /// Parameter `$n` (0-based here).
    Param(usize),
    /// `-x`, `+x`, `NOT x`.
    Unary(UnaryOp, Box<Expr>),
    /// `x op y`.
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    /// `x IS [NOT] NULL`.
    IsNull(Box<Expr>, bool),
    /// `x [NOT] IN (list)`.
    InList(Box<Expr>, List<Vec<Expr>>, bool),
    /// `x [NOT] [I]LIKE pattern`.
    Like {
        /// The operand.
        expr: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// `NOT`.
        negated: bool,
        /// `ILIKE`.
        case_insensitive: bool,
    },
    /// `CASE`.
    Case {
        /// The operand of a simple `CASE`.
        operand: Option<Box<Expr>>,
        /// `WHEN` / `THEN`.
        whens: Vec<(Expr, Expr)>,
        /// `ELSE`.
        otherwise: Option<Box<Expr>>,
    },
    /// `CAST`.
    Cast(Box<Expr>, DataType),
    /// A call of a registered scalar function.
    Call(FnRef, Vec<Expr>),
    /// A subquery.
    Subquery(Box<SubPlan>),
    /// `ARRAY[…]`.
    Array(Vec<Expr>),
    /// `array[index]`.
    Subscript(Box<Expr>, Box<Expr>),
    /// `a[lo:hi]`, a bound left out the first or the last.
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>),
    /// `a` with element `i` replaced by `v` (`UPDATE … SET a[i] = v`).
    WithElement(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `left op ANY|ALL (array)`.
    AnyAll {
        /// The left operand.
        left: Box<Expr>,
        /// The comparison.
        op: BinaryOp,
        /// The array.
        right: List<Box<Expr>>,
        /// `ALL`.
        all: bool,
    },
}

/// What `IN`, `ANY` and `ALL` compare with — a list's items, or an array —
/// and which it is, kept by its copies: what an execution keeps its values
/// by ([`crate::members`]), as a subquery's rows by [`SubPlan::id`].
/// Changed in place, it is another.
#[derive(Clone)]
pub struct List<T> {
    of: T,
    id: u64,
}

fn new_list() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl<T> List<T> {
    /// Which it is.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

impl<T> From<T> for List<T> {
    fn from(of: T) -> List<T> {
        List { of, id: new_list() }
    }
}

// Equal and shown alike whatever its id.
impl<T: PartialEq> PartialEq for List<T> {
    fn eq(&self, other: &List<T>) -> bool {
        self.of == other.of
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for List<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.of.fmt(f)
    }
}

impl FromIterator<Expr> for List<Vec<Expr>> {
    fn from_iter<I: IntoIterator<Item = Expr>>(items: I) -> Self {
        Vec::from_iter(items).into()
    }
}

impl std::ops::Deref for List<Vec<Expr>> {
    type Target = Vec<Expr>;
    fn deref(&self) -> &Vec<Expr> {
        &self.of
    }
}

impl std::ops::DerefMut for List<Vec<Expr>> {
    fn deref_mut(&mut self) -> &mut Vec<Expr> {
        self.id = new_list();
        &mut self.of
    }
}

impl std::ops::Deref for List<Box<Expr>> {
    type Target = Expr;
    fn deref(&self) -> &Expr {
        &self.of
    }
}

impl std::ops::DerefMut for List<Box<Expr>> {
    fn deref_mut(&mut self) -> &mut Expr {
        self.id = new_list();
        &mut self.of
    }
}

/// A subquery inside an expression.
#[derive(Clone)]
pub struct SubPlan {
    /// What the subquery computes.
    pub kind: SubKind,
    /// The query.
    pub plan: Plan,
    /// Whether it refers to enclosing rows (else it runs once per statement).
    pub correlated: bool,
    /// Which subquery it is, kept by its copies: what an execution keeps
    /// its rows by ([`Ctx::cache`], [`Ctx::memo`]).  Not its address —
    /// an expression is copied while it runs (a scan's filter, once per
    /// partition), and a copy dropped leaves its address to the next,
    /// which may hold another subquery: keyed so, `x NOT IN (SELECT …)`
    /// once found another subquery's rows.
    pub id: u64,
}

impl SubPlan {
    /// A subquery of its own [`id`](Self::id).
    pub fn new(kind: SubKind, plan: Plan, correlated: bool) -> SubPlan {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        SubPlan {
            kind,
            plan,
            correlated,
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
}

// What it computes: equal and shown alike whatever its id.
impl PartialEq for SubPlan {
    fn eq(&self, other: &SubPlan) -> bool {
        self.kind == other.kind && self.plan == other.plan && self.correlated == other.correlated
    }
}

impl std::fmt::Debug for SubPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubPlan")
            .field("kind", &self.kind)
            .field("plan", &self.plan)
            .field("correlated", &self.correlated)
            .finish()
    }
}

/// The kinds of subquery.
#[derive(Clone, Debug, PartialEq)]
pub enum SubKind {
    /// `(SELECT x …)`: one value (NULL if no row; error if several).
    Scalar,
    /// `EXISTS (…)`.
    Exists,
    /// `x [NOT] IN (SELECT …)`.
    In(Box<Expr>, bool),
    /// `ARRAY(SELECT …)`: the single column as an array.
    Array,
}

/// The built-in scalar functions ([`crate::builtin`] registers them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Func {
    /// `lower(text)`.
    Lower,
    /// `upper(text)`.
    Upper,
    /// `length(text)` (characters).
    Length,
    /// `abs(x)`.
    Abs,
    /// `coalesce(a, b, …)`.
    Coalesce,
    /// `nullif(a, b)`.
    Nullif,
    /// `substr(text, from [, count])` (1-based).
    Substr,
    /// `round(x [, digits])`.
    Round,
    /// `floor(x)`.
    Floor,
    /// `ceil(x)`.
    Ceil,
    /// `trim(text)`.
    Trim,
    /// `concat(…)` (NULLs as empty).
    Concat,
    /// `greatest(…)`.
    Greatest,
    /// `least(…)`.
    Least,
    /// `a IS DISTINCT FROM b`.
    IsDistinctFrom,
    /// `replace(text, from, to)`.
    Replace,
    /// `repeat(text, n)`.
    Repeat,
    /// `left(text, n)`: the first `n` characters (all but the last `-n`).
    Left,
    /// `right(text, n)`: the last `n` characters (all but the first `-n`).
    Right,
    /// `position(sub in text)` / `strpos(text, sub)`.
    Strpos,
    /// `sqrt(x)`.
    Sqrt,
    /// `power(x, y)`.
    Power,
    /// `version()`.
    Version,
    /// `trunc(x [, digits])`.
    Trunc,
    /// `sign(x)`.
    Sign,
    /// `mod(a, b)`.
    Mod,
    /// `now()`, `current_timestamp`: the transaction's start.
    Now,
    /// `statement_timestamp()`: the statement's start.
    StatementTimestamp,
    /// `clock_timestamp()`: the clock.
    ClockTimestamp,
    /// `exp(x)`.
    Exp,
    /// `ln(x)`.
    Ln,
    /// `log(x)` (base 10), `log(b, x)`.
    Log,
    /// `log10(x)`.
    Log10,
    /// `sin(x)`, of radians.
    Sin,
    /// `cos(x)`.
    Cos,
    /// `tan(x)`.
    Tan,
    /// `cot(x)`.
    Cot,
    /// `asin(x)`, in radians.
    Asin,
    /// `acos(x)`.
    Acos,
    /// `atan(x)`.
    Atan,
    /// `atan2(y, x)`.
    Atan2,
    /// `pi()`.
    Pi,
    /// `degrees(radians)`.
    Degrees,
    /// `radians(degrees)`.
    Radians,
    /// `timezone(zone, x)`, `x AT TIME ZONE zone`.
    Timezone,
    /// `chr(code)`: the character of a code point.
    Chr,
    /// `ascii(text)`: its first character's code point.
    Ascii,
    /// `like_escape(pattern, escape)`, `LIKE … ESCAPE`: the pattern with
    /// `\` its escape.
    LikeEscape,
    /// `current_date`.
    CurrentDate,
    /// `localtimestamp`.
    LocalTimestamp,
    /// `localtime`: the transaction's start, its time of day.
    LocalTime,
    /// `make_time(hour, min, sec)`.
    MakeTime,
    /// `extract(field FROM x)` (numeric).
    Extract,
    /// `date_part('field', x)` (double precision).
    DatePart,
    /// `date_trunc('field', x)`.
    DateTrunc,
    /// `make_date(y, m, d)`.
    MakeDate,
    /// `age(a [, b])`: years, months and days between.
    Age,
    /// `justify_days(interval)`.
    JustifyDays,
    /// `justify_hours(interval)`.
    JustifyHours,
    /// `justify_interval(interval)`.
    JustifyInterval,
    /// `to_timestamp(epoch seconds)`.
    ToTimestamp,
    /// A cast to `numeric(p, s)`: rounds, checks the precision.
    NumericFit,
    /// A cast to `char(n)`: truncates or pads to `n`.
    CharFit,
    /// `current_user`: the role a statement runs as.
    CurrentUser,
    /// `session_user`: the role the session logged in as.
    SessionUser,
    /// `current_setting(name [, missing_ok])`: a session setting.
    CurrentSetting,
    /// `current_database()`, `current_catalog`.
    CurrentDatabase,
    /// `array_to_string(array, separator [, null text])`.
    ArrayToString,
    /// `array_upper(array, dimension)`.
    ArrayUpper,
    /// `array_lower(array, dimension)`.
    ArrayLower,
    /// `array_length(array, dimension)`.
    ArrayLength,
    /// `cardinality(array)`.
    Cardinality,
    /// `array_append(array, element)`.
    ArrayAppend,
    /// `arraycontains(a, b)`: `a @> b`.
    ArrayContains,
    /// `arraycontained(a, b)`: `a <@ b`.
    ArrayContained,
    /// `arrayoverlap(a, b)`: `a && b`.
    ArrayOverlap,
    /// `regexp_replace(text, pattern, replacement [, flags])`.
    RegexpReplace,
}

impl Func {
    /// The SQL name, for `EXPLAIN`.
    pub fn name(self) -> &'static str {
        match self {
            Func::Lower => "lower",
            Func::Upper => "upper",
            Func::Length => "length",
            Func::Abs => "abs",
            Func::Coalesce => "coalesce",
            Func::Nullif => "nullif",
            Func::Substr => "substr",
            Func::Round => "round",
            Func::Floor => "floor",
            Func::Ceil => "ceil",
            Func::Trim => "trim",
            Func::Concat => "concat",
            Func::Greatest => "greatest",
            Func::Least => "least",
            Func::IsDistinctFrom => "is_distinct_from",
            Func::Replace => "replace",
            Func::Repeat => "repeat",
            Func::Left => "left",
            Func::Right => "right",
            Func::Strpos => "strpos",
            Func::Sqrt => "sqrt",
            Func::Power => "power",
            Func::Version => "version",
            Func::Trunc => "trunc",
            Func::Sign => "sign",
            Func::Mod => "mod",
            Func::Now => "now",
            Func::ClockTimestamp => "clock_timestamp",
            Func::StatementTimestamp => "statement_timestamp",
            Func::Exp => "exp",
            Func::Ln => "ln",
            Func::Log => "log",
            Func::Log10 => "log10",
            Func::Sin => "sin",
            Func::Cos => "cos",
            Func::Tan => "tan",
            Func::Cot => "cot",
            Func::Asin => "asin",
            Func::Acos => "acos",
            Func::Atan => "atan",
            Func::Atan2 => "atan2",
            Func::Pi => "pi",
            Func::Degrees => "degrees",
            Func::Radians => "radians",
            Func::Chr => "chr",
            Func::Timezone => "timezone",
            Func::Ascii => "ascii",
            Func::LikeEscape => "like_escape",
            Func::CurrentDate => "current_date",
            Func::LocalTimestamp => "localtimestamp",
            Func::LocalTime => "localtime",
            Func::MakeTime => "make_time",
            Func::Extract => "extract",
            Func::DatePart => "date_part",
            Func::DateTrunc => "date_trunc",
            Func::MakeDate => "make_date",
            Func::Age => "age",
            Func::JustifyDays => "justify_days",
            Func::JustifyHours => "justify_hours",
            Func::JustifyInterval => "justify_interval",
            Func::ToTimestamp => "to_timestamp",
            Func::NumericFit => "numeric",
            Func::CharFit => "bpchar",
            Func::CurrentUser => "current_user",
            Func::SessionUser => "session_user",
            Func::CurrentSetting => "current_setting",
            Func::CurrentDatabase => "current_database",
            Func::ArrayToString => "array_to_string",
            Func::ArrayUpper => "array_upper",
            Func::ArrayLower => "array_lower",
            Func::ArrayLength => "array_length",
            Func::Cardinality => "cardinality",
            Func::ArrayAppend => "array_append",
            Func::ArrayContains => "arraycontains",
            Func::ArrayContained => "arraycontained",
            Func::ArrayOverlap => "arrayoverlap",
            Func::RegexpReplace => "regexp_replace",
        }
    }
}

/// A table of [`Ctx`]'s, most of which stay empty: made for each expression
/// a routine evaluates, so by a hash that takes no random state of its own.
pub type Kept<K, V> = HashMap<K, V, crate::fasthash::FastBuild>;

/// What an execution shares: the transaction, the registry, the
/// parameters, and cached results of uncorrelated subqueries.
pub struct Ctx<'a> {
    /// The transaction.
    pub txn: &'a dyn KvTxn,
    /// The session's functions and views.
    pub registry: &'a Registry,
    /// Parameter values.
    pub params: &'a [Value],
    /// Uncorrelated subquery results, by [`SubPlan::id`].
    pub cache: RefCell<Kept<u64, std::sync::Arc<Vec<Row>>>>,
    /// CTE results, by CTE id.
    pub ctes: RefCell<Kept<usize, std::rc::Rc<crate::spill::Stored>>>,
    /// The current round's rows of each recursive CTE being computed.
    pub work: RefCell<Kept<usize, std::rc::Rc<crate::spill::Stored>>>,
    /// The columns each scan of the statement's plan needs, by the scan's
    /// address ([`crate::prune`]); a scan not in it decodes every column.
    pub needed: Kept<usize, Vec<bool>>,
    /// Table scans are validated reads (foreign key checks).
    pub validated: bool,
    /// Every node measured (`EXPLAIN ANALYZE`).
    pub profile: Option<&'a crate::profile::Profile>,
    /// Correlated subqueries' results are kept by the outer values they
    /// read (a query's: nothing it runs writes).
    pub memoize: bool,
    /// Those results, by [`SubPlan::id`] and outer values.
    pub memo: RefCell<Kept<(u64, Vec<Value>), std::rc::Rc<Vec<Row>>>>,
    /// The hash joins' key filters on the scans below them
    /// ([`crate::keyfilter`]), by the scan's address.
    pub(crate) key_filters: RefCell<crate::keyfilter::Registry>,
    /// A join's keys for the foreign scans below its other side (PLAN.md
    /// §M24 X8), by the scan's node: conjuncts added to what is sent.
    pub(crate) foreign_keys: RefCell<Kept<usize, Vec<crate::foreign::Conjunct>>>,
    /// The outer values each correlated subquery reads (`None`: it is not
    /// kept — a volatile function, a table function), by [`SubPlan::id`].
    pub memo_reads: RefCell<Kept<u64, Option<Vec<(usize, usize)>>>>,
    /// The rows a `LIMIT` takes of the sort right below it (with those it
    /// skips), by the sort's address: the sort keeps only those.
    pub(crate) bounds: RefCell<Kept<usize, usize>>,
    /// The rows a `LIMIT` takes instead of its own count (`None`: every
    /// one), none skipped, by
    /// its address: a `SKIP LOCKED` above it asks for more
    /// ([`crate::locking`]).
    pub(crate) takes: RefCell<Kept<usize, Option<usize>>>,
    /// The hash joins' tables a pipeline probes, made before it runs
    /// ([`crate::vector::prepare`]), by the join's address.
    pub(crate) join_tables: RefCell<crate::vector::Tables>,
    /// What a `DISTINCT` or a sort under a `LIMIT` keeps of its input's
    /// rows, by the input's address: a store narrowing a scan's rows may
    /// pass over others (§M22 Q2).
    pub(crate) keeps: RefCell<Kept<usize, crate::fragment::Keep>>,
    /// The per-row costs measured in a kept plan's runs (gh #31).
    pub(crate) row_costs: Option<&'a crate::exec::RowCosts>,
    /// The lists its `ANY`, `ALL` and `IN` look values up in (gh #88).
    pub(crate) members: crate::members::Cache,
}

impl<'a> Ctx<'a> {
    /// A context.
    pub fn new(txn: &'a dyn KvTxn, registry: &'a Registry, params: &'a [Value]) -> Self {
        // (The seed asked for once, not by each.)
        let seed = crate::fasthash::FastBuild::default();
        Self {
            txn,
            registry,
            params,
            cache: RefCell::new(Kept::with_hasher(seed)),
            ctes: RefCell::new(Kept::with_hasher(seed)),
            work: RefCell::new(Kept::with_hasher(seed)),
            needed: Kept::with_hasher(seed),
            validated: false,
            profile: None,
            memoize: false,
            memo: RefCell::new(Kept::with_hasher(seed)),
            key_filters: RefCell::new(Kept::with_hasher(seed)),
            foreign_keys: RefCell::new(Kept::with_hasher(seed)),
            memo_reads: RefCell::new(Kept::with_hasher(seed)),
            bounds: RefCell::new(Kept::with_hasher(seed)),
            takes: RefCell::new(Kept::with_hasher(seed)),
            join_tables: RefCell::new(Kept::with_hasher(seed)),
            keeps: RefCell::new(Kept::with_hasher(seed)),
            row_costs: None,
            members: Default::default(),
        }
    }
}

/// The rows an expression is evaluated against: its own, and those of the
/// enclosing queries.
#[derive(Clone, Copy)]
pub struct Env<'a> {
    /// The current row.
    pub row: &'a [Value],
    /// The enclosing query's environment.
    pub outer: Option<&'a Env<'a>>,
    /// The execution.
    pub ctx: &'a Ctx<'a>,
}

/// (Out of [`Expr::eval`]'s frame.)
#[cold]
#[inline(never)]
fn no_parameter(i: usize) -> Error {
    Error::invalid_parameter(format!("there is no parameter ${}", i + 1))
}

impl Expr {
    /// The expression's value for `env`'s rows.  Its common nodes here,
    /// the others in [`Expr::eval_other`]: the frame of a function with
    /// one `match` is sized by its largest arm, and every node of a row's
    /// expression takes one (PLAN.md §M14.20 W6: 1.7 kB a node, an
    /// `#1 > 300` three of them, when all the arms were here).
    pub fn eval(&self, env: &Env) -> Result<Value> {
        Ok(match self {
            Expr::Literal(v) => v.clone(),
            Expr::Column(i) => env
                .row
                .get(*i)
                .cloned()
                .ok_or_else(|| Error::internal("column out of range"))?,
            Expr::Outer { depth, index } => {
                let mut e = env;
                for _ in 0..*depth {
                    e = e
                        .outer
                        .ok_or_else(|| Error::internal("outer reference without an outer row"))?;
                }
                e.row
                    .get(*index)
                    .cloned()
                    .ok_or_else(|| Error::internal("outer column out of range"))?
            }
            Expr::Param(i) => env
                .ctx
                .params
                .get(*i)
                .cloned()
                .ok_or_else(|| no_parameter(*i))?,
            Expr::Unary(op, e) => unary(*op, e.eval(env)?)?,
            Expr::Binary(BinaryOp::And, l, r) => {
                let a = l.eval(env)?.truth()?;
                if a == Some(false) {
                    return Ok(Value::Bool(false));
                }
                match (a, r.eval(env)?.truth()?) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            Expr::Binary(BinaryOp::Or, l, r) => {
                let a = l.eval(env)?.truth()?;
                if a == Some(true) {
                    return Ok(Value::Bool(true));
                }
                match (a, r.eval(env)?.truth()?) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            Expr::Binary(op, l, r) => binary(*op, l.eval(env)?, r.eval(env)?)?,
            Expr::IsNull(e, negated) => Value::Bool(e.eval(env)?.is_null() != *negated),
            _ => return self.eval_other(env),
        })
    }

    /// [`Expr::eval`]'s other nodes.
    #[inline(never)]
    fn eval_other(&self, env: &Env) -> Result<Value> {
        Ok(match self {
            Expr::InList(e, list, negated) => {
                let v = e.eval(env)?;
                // (The same for every row: evaluated once, looked up.)
                if list.len() > crate::members::SCAN && crate::members::all_given(list) {
                    let items = || Ok(Some(eval_all(list, env)?));
                    let test = |m: &crate::members::Members| m.test(&v, *negated);
                    return env.ctx.members.list(list.id(), items, test)?;
                }
                let mut items = Vec::with_capacity(list.len());
                for item in list.iter() {
                    items.push(item.eval(env)?);
                }
                in_values(&v, items.iter(), *negated)?
            }
            Expr::Like {
                expr,
                pattern,
                negated,
                case_insensitive,
            } => match (expr.eval(env)?, pattern.eval(env)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                // A char(n) matches as stored, blanks included (as
                // PostgreSQL's bpchar LIKE).
                (Value::Text(s) | Value::Char(s), Value::Text(p) | Value::Char(p)) => {
                    let m = if *case_insensitive {
                        like(&s.to_lowercase(), &p.to_lowercase())
                    } else {
                        like(&s, &p)
                    };
                    Value::Bool(m != *negated)
                }
                (a, _) => {
                    return Err(Error::type_mismatch(format!(
                        "LIKE needs text, not {}",
                        type_name(&a)
                    )));
                }
            },
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => {
                let op = operand.as_ref().map(|o| o.eval(env)).transpose()?;
                for (when, then) in whens {
                    let w = when.eval(env)?;
                    let hit = match &op {
                        Some(o) => o.sql_eq(&w)? == Some(true),
                        None => w.truth()? == Some(true),
                    };
                    if hit {
                        return then.eval(env);
                    }
                }
                match otherwise {
                    Some(e) => e.eval(env)?,
                    None => Value::Null,
                }
            }
            Expr::Cast(e, ty) => crate::enums::cast(env.ctx.txn, e.eval(env)?, *ty)?,
            Expr::Call(f, args) => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(a.eval(env)?);
                }
                if f.strict() && vals.iter().any(Value::is_null) {
                    Value::Null
                } else {
                    f.call(&CallContext::new(env.ctx.txn, env.ctx.registry), &vals)?
                }
            }
            Expr::Subquery(sub) => subquery(sub, env)?,
            Expr::Array(items) => {
                Value::Array(items.iter().map(|x| x.eval(env)).collect::<Result<_>>()?)
            }
            Expr::Subscript(a, i) => match (a.eval(env)?, i.eval(env)?) {
                (Value::Array(items), Value::Int(n)) if n >= 1 => items
                    .into_iter()
                    .nth((n - 1) as usize)
                    .unwrap_or(Value::Null),
                (v @ Value::Ext(t, _), Value::Int(n)) if n >= 1 => match t.imp().elements() {
                    Some(e) if (n as usize) <= e.count(&v)? => e.get(&v, n as usize - 1)?,
                    _ => Value::Null,
                },
                _ => Value::Null, // out of range, NULL, or not an array
            },
            Expr::Slice(a, lo, hi) => {
                let a = a.eval(env)?;
                let bound = |x: &Option<Box<Expr>>| x.as_ref().map(|x| x.eval(env)).transpose();
                let (lo, hi) = (bound(lo)?, bound(hi)?);
                slice(a, lo, hi)?
            }
            Expr::WithElement(a, i, v) => with_element(a.eval(env)?, i.eval(env)?, v.eval(env)?)?,
            Expr::AnyAll {
                left,
                op,
                right,
                all,
            } => {
                let l = left.eval(env)?;
                if let Some(negated) = membership(*op, *all)
                    && crate::members::same_for_all(right)
                {
                    let items = || crate::members::items_of(right.eval(env)?);
                    let test = |m: &crate::members::Members| m.test(&l, negated);
                    return env.ctx.members.list(right.id(), items, test)?;
                }
                let Some(items) = crate::members::items_of(right.eval(env)?)? else {
                    return Ok(Value::Null);
                };
                // Three-valued: ANY is true on a match, ALL false on a miss;
                // a NULL comparison leaves it unknown.
                let mut unknown = false;
                for item in items {
                    match binary(*op, l.clone(), item)?.truth()? {
                        Some(b) if b != *all => return Ok(Value::Bool(b)),
                        None => unknown = true,
                        _ => {}
                    }
                }
                if unknown {
                    Value::Null
                } else {
                    Value::Bool(*all)
                }
            }
            Expr::Literal(_)
            | Expr::Column(_)
            | Expr::Outer { .. }
            | Expr::Param(_)
            | Expr::Unary(..)
            | Expr::Binary(..)
            | Expr::IsNull(..) => unreachable!("evaluated by Expr::eval"),
        })
    }

    /// Evaluates a condition: only `TRUE` passes (`NULL` does not).
    pub fn holds(&self, env: &Env) -> Result<bool> {
        Ok(self.eval(env)?.truth()? == Some(true))
    }

    /// Calls `f` on this expression and every expression inside it
    /// (subquery plans not included).
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        f(self);
        match self {
            Expr::Unary(_, e) | Expr::IsNull(e, _) | Expr::Cast(e, _) => e.walk(f),
            Expr::Binary(_, l, r) => {
                l.walk(f);
                r.walk(f);
            }
            Expr::InList(e, list, _) => {
                e.walk(f);
                list.iter().for_each(|x| x.walk(f));
            }
            Expr::Like { expr, pattern, .. } => {
                expr.walk(f);
                pattern.walk(f);
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => {
                if let Some(o) = operand {
                    o.walk(f);
                }
                for (w, t) in whens {
                    w.walk(f);
                    t.walk(f);
                }
                if let Some(o) = otherwise {
                    o.walk(f);
                }
            }
            Expr::Call(_, args) | Expr::Array(args) => args.iter().for_each(|x| x.walk(f)),
            Expr::Subscript(a, b) => {
                a.walk(f);
                b.walk(f);
            }
            Expr::AnyAll { left, right, .. } => {
                left.walk(f);
                right.walk(f);
            }
            Expr::Slice(a, lo, hi) => {
                a.walk(f);
                lo.iter().chain(hi).for_each(|x| x.walk(f));
            }
            Expr::WithElement(a, i, v) => {
                a.walk(f);
                i.walk(f);
                v.walk(f);
            }
            Expr::Subquery(s) => {
                if let SubKind::In(e, _) = &s.kind {
                    e.walk(f);
                }
            }
            Expr::Literal(_) | Expr::Column(_) | Expr::Outer { .. } | Expr::Param(_) => {}
        }
    }

    /// Calls `f` on every expression inside this one, then on it (bottom
    /// up; subquery plans not entered, an `IN` subquery's operand is).
    pub fn walk_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            Expr::Unary(_, e) | Expr::IsNull(e, _) | Expr::Cast(e, _) => e.walk_mut(f),
            Expr::Binary(_, l, r) => {
                l.walk_mut(f);
                r.walk_mut(f);
            }
            Expr::InList(e, list, _) => {
                e.walk_mut(f);
                list.iter_mut().for_each(|x| x.walk_mut(f));
            }
            Expr::Like { expr, pattern, .. } => {
                expr.walk_mut(f);
                pattern.walk_mut(f);
            }
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => {
                if let Some(o) = operand {
                    o.walk_mut(f);
                }
                for (w, t) in whens {
                    w.walk_mut(f);
                    t.walk_mut(f);
                }
                if let Some(o) = otherwise {
                    o.walk_mut(f);
                }
            }
            Expr::Call(_, args) | Expr::Array(args) => args.iter_mut().for_each(|x| x.walk_mut(f)),
            Expr::Subscript(a, b) => {
                a.walk_mut(f);
                b.walk_mut(f);
            }
            Expr::AnyAll { left, right, .. } => {
                left.walk_mut(f);
                right.walk_mut(f);
            }
            Expr::Slice(a, lo, hi) => {
                a.walk_mut(f);
                lo.iter_mut().chain(hi).for_each(|x| x.walk_mut(f));
            }
            Expr::WithElement(a, i, v) => {
                a.walk_mut(f);
                i.walk_mut(f);
                v.walk_mut(f);
            }
            Expr::Subquery(s) => {
                if let SubKind::In(e, _) = &mut s.kind {
                    e.walk_mut(f);
                }
            }
            Expr::Literal(_) | Expr::Column(_) | Expr::Outer { .. } | Expr::Param(_) => {}
        }
        f(self);
    }

    /// This expression of a row, moved `by` subqueries down: its columns
    /// become references to the row, its references deeper.
    pub fn lifted(&self, by: usize) -> Expr {
        let mut e = self.clone();
        e.walk_mut(&mut |x| match x {
            Expr::Column(i) => {
                *x = Expr::Outer {
                    depth: by,
                    index: *i,
                }
            }
            Expr::Outer { depth, .. } => *depth += by,
            Expr::Subquery(s) => s.plan.deepen(1, by),
            _ => {}
        });
        e
    }

    /// The columns of this row the expression reads, those its correlated
    /// subqueries read too.
    pub fn reads(&self) -> Vec<usize> {
        let mut out = self.columns();
        self.walk(&mut |e| {
            if let Expr::Subquery(s) = e
                && s.correlated
            {
                level_refs(&s.plan, 1, &mut out);
            }
        });
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Rewrites column references (and nested expressions) bottom-up —
    /// correlated subqueries' references to this row too.
    pub fn map_columns(&self, f: &dyn Fn(usize) -> Expr) -> Expr {
        let m = |e: &Expr| Box::new(e.map_columns(f));
        match self {
            Expr::Column(i) => f(*i),
            Expr::Unary(op, e) => Expr::Unary(*op, m(e)),
            Expr::Binary(op, l, r) => Expr::Binary(*op, m(l), m(r)),
            Expr::IsNull(e, n) => Expr::IsNull(m(e), *n),
            Expr::Cast(e, t) => Expr::Cast(m(e), *t),
            Expr::InList(e, list, n) => {
                Expr::InList(m(e), list.iter().map(|x| x.map_columns(f)).collect(), *n)
            }
            Expr::Like {
                expr,
                pattern,
                negated,
                case_insensitive,
            } => Expr::Like {
                expr: m(expr),
                pattern: m(pattern),
                negated: *negated,
                case_insensitive: *case_insensitive,
            },
            Expr::Case {
                operand,
                whens,
                otherwise,
            } => Expr::Case {
                operand: operand.as_ref().map(|o| m(o)),
                whens: whens
                    .iter()
                    .map(|(w, t)| (w.map_columns(f), t.map_columns(f)))
                    .collect(),
                otherwise: otherwise.as_ref().map(|o| m(o)),
            },
            Expr::Call(func, args) => Expr::Call(
                func.clone(),
                args.iter().map(|x| x.map_columns(f)).collect(),
            ),
            Expr::Array(items) => Expr::Array(items.iter().map(|x| x.map_columns(f)).collect()),
            Expr::Subscript(a, i) => Expr::Subscript(m(a), m(i)),
            Expr::Slice(a, lo, hi) => Expr::Slice(m(a), lo.as_deref().map(m), hi.as_deref().map(m)),
            Expr::WithElement(a, i, v) => Expr::WithElement(m(a), m(i), m(v)),
            Expr::AnyAll {
                left,
                op,
                right,
                all,
            } => Expr::AnyAll {
                left: m(left),
                op: *op,
                right: m(right).into(),
                all: *all,
            },
            Expr::Subquery(s) => {
                // Columns inside the subquery are its own; the IN operand
                // belongs to this level, and so do its references here.
                let mut s = s.clone();
                if let SubKind::In(e, n) = &s.kind {
                    s.kind = SubKind::In(Box::new(e.map_columns(f)), *n);
                }
                if s.correlated {
                    s.plan.remap_level(1, f);
                }
                Expr::Subquery(s)
            }
            e => e.clone(),
        }
    }

    /// The columns this expression reads.
    pub fn columns(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.walk(&mut |e| {
            if let Expr::Column(i) = e {
                out.push(*i);
            }
        });
        out
    }

    /// Whether the expression contains a subquery.
    pub fn has_subquery(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::Subquery(_)));
        found
    }
}

/// The columns of the row `nesting` subqueries above `plan` that it reads.
fn level_refs(plan: &Plan, nesting: usize, out: &mut Vec<usize>) {
    plan.for_each_expr(&mut |e| {
        e.walk(&mut |x| match x {
            Expr::Outer { depth, index } if *depth == nesting => out.push(*index),
            Expr::Subquery(s) => level_refs(&s.plan, nesting + 1, out),
            _ => {}
        })
    });
    for (c, below) in plan.child_levels() {
        level_refs(c, nesting + below, out);
    }
}

/// Correlated results kept per subquery at most, and rows per result.
const MEMO_ENTRIES: usize = 65_536;
const MEMO_ROWS: usize = 1024;

/// The values (level above `plan`, column) a subquery's plan reads of the
/// rows around it — 1 the row it runs for — or `None` if its result may
/// differ for the same ones.
pub(crate) fn outer_reads(plan: &Plan) -> Option<Vec<(usize, usize)>> {
    fn walk(plan: &Plan, nesting: usize, out: &mut Vec<(usize, usize)>, ok: &mut bool) {
        if matches!(plan, Plan::Function { .. }) {
            *ok = false;
        }
        plan.for_each_expr(&mut |e| {
            e.walk(&mut |x| match x {
                Expr::Outer { depth, index } if *depth >= nesting => {
                    out.push((depth - nesting + 1, *index));
                }
                Expr::Subquery(s) => walk(&s.plan, nesting + 1, out, ok),
                Expr::Call(f, _) if f.volatility() == crate::ext::Volatility::Volatile => {
                    *ok = false;
                }
                _ => {}
            })
        });
        for (c, below) in plan.child_levels() {
            walk(c, nesting + below, out, ok);
        }
    }
    let (mut out, mut ok) = (Vec::new(), true);
    walk(plan, 1, &mut out, &mut ok);
    out.sort_unstable();
    out.dedup();
    ok.then_some(out)
}

/// Whether a subquery gives the same rows for every row it runs for: it
/// reads none of that row (only rows further out, or none) and nothing
/// that changes from one run to the next.
pub(crate) fn row_free(sub: &SubPlan) -> bool {
    outer_reads(&sub.plan).is_some_and(|r| r.iter().all(|&(level, _)| level >= 2))
}

/// A correlated subquery's rows for `env`: kept by the outer values it
/// reads where the execution allows ([`Ctx::memoize`]).
fn correlated_rows(sub: &SubPlan, env: &Env) -> Result<std::rc::Rc<Vec<Row>>> {
    let run = || crate::exec::collect(&sub.plan, env.ctx, Some(env)).map(std::rc::Rc::new);
    if !env.ctx.memoize {
        return run();
    }
    let at = sub.id;
    let reads = env
        .ctx
        .memo_reads
        .borrow_mut()
        .entry(at)
        .or_insert_with(|| outer_reads(&sub.plan))
        .clone();
    let Some(reads) = reads else { return run() };
    let mut key = Vec::with_capacity(reads.len());
    for (level, index) in reads {
        let mut e = Some(env);
        for _ in 1..level {
            e = e.and_then(|x| x.outer);
        }
        match e.and_then(|x| x.row.get(index)) {
            Some(v) => key.push(v.clone()),
            None => return run(),
        }
    }
    let key = (at, key);
    if let Some(rows) = env.ctx.memo.borrow().get(&key) {
        return Ok(rows.clone());
    }
    let rows = run()?;
    let mut memo = env.ctx.memo.borrow_mut();
    if rows.len() <= MEMO_ROWS && memo.len() < MEMO_ENTRIES {
        memo.insert(key, rows.clone());
    }
    Ok(rows)
}

fn subquery(sub: &SubPlan, env: &Env) -> Result<Value> {
    let (correlated, shared);
    let rows: &[Row] = if sub.correlated {
        correlated = correlated_rows(sub, env)?;
        &correlated
    } else {
        shared = uncorrelated_rows(sub, env)?;
        &shared
    };
    Ok(match &sub.kind {
        SubKind::Exists => Value::Bool(!rows.is_empty()),
        SubKind::Scalar => match rows.len() {
            0 => Value::Null,
            1 => rows[0].first().cloned().unwrap_or(Value::Null),
            _ => {
                return Err(Error::cardinality(
                    "more than one row returned by a subquery used as an expression",
                ));
            }
        },
        SubKind::In(e, negated) => {
            let v = e.eval(env)?;
            if sub.correlated {
                in_values(&v, rows.iter().map(|r| &r[0]), *negated)?
            } else {
                let test = |m: &crate::members::Members| m.test(&v, *negated);
                env.ctx.members.rows(sub.id, rows, test)??
            }
        }
        SubKind::Array => Value::Array(rows.iter().map(|r| r[0].clone()).collect()),
    })
}

/// An uncorrelated subquery's rows: run once a statement, then cached.
pub(crate) fn uncorrelated_rows(sub: &SubPlan, env: &Env) -> Result<std::sync::Arc<Vec<Row>>> {
    let key = sub.id;
    let cached = env.ctx.cache.borrow().get(&key).cloned();
    Ok(match cached {
        Some(rows) => rows,
        None => {
            // It reads no enclosing row: run as a statement of its own
            // would, without one — on workers too, where its plan can
            // (a row around it keeps a plan serial: PLAN.md §M14.33 R4).
            let rows = std::sync::Arc::new(crate::exec::collect(&sub.plan, env.ctx, None)?);
            env.ctx.cache.borrow_mut().insert(key, rows.clone());
            rows
        }
    })
}

/// Whether `plan` (its subqueries' too) reads a CTE, a recursive CTE's work
/// table or a catalog view, or holds the rows it reads: what is kept in
/// the context of the thread that runs the statement, or made from the
/// session's.
fn reads_context(plan: &Plan) -> bool {
    let mut found = matches!(
        plan,
        Plan::Cte { .. }
            | Plan::WorkTable { .. }
            | Plan::View { .. }
            | Plan::Past { .. }
            | Plan::Beside { .. }
            | Plan::Foreign { .. }
            | Plan::Lock { .. }
    );
    plan.for_each_expr(&mut |e| {
        e.walk(&mut |x| {
            if let Expr::Subquery(s) = x {
                found |= reads_context(&s.plan);
            }
        })
    });
    found || plan.children().into_iter().any(reads_context)
}

/// Readies the subqueries of `e` to run where worker threads evaluate it
/// (PLAN.md §M14.20 W6); `false` when one cannot:
///
/// - an uncorrelated one runs here first, its rows cached — so the workers,
///   given the cache, need not run it; not when it reads a volatile
///   function, or fails (a run in order then meets it where it would; a
///   subquery that cannot fail and reads nothing that changes gives the
///   same rows whenever it runs);
/// - a correlated one runs on the workers for each row, as it would here
///   — when the statement writes nothing (a query: [`Ctx::memoize`]), no
///   rows it wrote are seen by this thread alone
///   ([`crate::storage::gathered_any`]), and the subquery reads only the
///   row it runs for and nothing that differs by thread or run: no
///   volatile function, no table function ([`outer_reads`]), no CTE, work
///   table or catalog view ([`reads_context`]).
pub(crate) fn ready_subqueries(e: &Expr, ctx: &Ctx) -> bool {
    let mut subs = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Subquery(s) = x {
            subs.push(&**s);
        }
    });
    subs.into_iter().all(|s| {
        let key = s.id;
        if ctx.cache.borrow().contains_key(&key) {
            return true;
        }
        if s.correlated {
            return ctx.memoize
                && !crate::storage::gathered_any()
                && !reads_context(&s.plan)
                && outer_reads(&s.plan).is_some_and(|r| r.iter().all(|&(level, _)| level == 1));
        }
        if outer_reads(&s.plan).is_none_or(|r| !r.is_empty()) {
            return false;
        }
        match crate::exec::collect(&s.plan, ctx, None) {
            Ok(rows) => {
                ctx.cache
                    .borrow_mut()
                    .insert(key, std::sync::Arc::new(rows));
                true
            }
            Err(_) => false,
        }
    })
}

/// A setting's value: the session's (`SET`), or a built-in parameter's.
pub fn setting(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    // The login's claims, which no SET can change.
    if let Some(claim) = lower.strip_prefix(crate::access::CLAIMS) {
        return crate::access::current().claims.get(claim).cloned();
    }
    if crate::access::CONTEXT_SETTINGS.contains(&lower.as_str()) {
        return crate::access::current().context_setting(&lower);
    }
    if let Some(v) = crate::access::current().settings.get(&lower) {
        return Some(v.clone());
    }
    Some(
        match lower.as_str() {
            "server_version" => "16.0 (nucleus)",
            "server_version_num" => "160000",
            "server_encoding" | "client_encoding" => "UTF8",
            "timezone" => "UTC",
            "datestyle" => "ISO, MDY",
            "search_path" => crate::schemas::DEFAULT_PATH,
            "standard_conforming_strings" | "integer_datetimes" => "on",
            "max_identifier_length" => "63",
            "transaction_isolation" | "default_transaction_isolation" => "repeatable read",
            "transaction_read_only" | "default_transaction_read_only" => "off",
            "default_table_engine" => "btree",
            crate::routines::CHECK_BODIES => "on",
            crate::notices::CLIENT_MIN_MESSAGES => "notice",
            _ => return None,
        }
        .to_string(),
    )
}

/// `v IN (items)` with SQL's NULL rules.
/// The values of `list`.
pub(crate) fn eval_all(list: &[Expr], env: &Env) -> Result<Vec<Value>> {
    list.iter().map(|x| x.eval(env)).collect()
}

/// `x op ANY|ALL (array)` that asks whether `x` is one of the array's:
/// `= ANY` is `IN`, `<> ALL` is `NOT IN` (`true`).
pub(crate) fn membership(op: BinaryOp, all: bool) -> Option<bool> {
    match (op, all) {
        (BinaryOp::Eq, false) => Some(false),
        (BinaryOp::NotEq, true) => Some(true),
        _ => None,
    }
}

pub(crate) fn in_values<'v>(
    v: &Value,
    items: impl Iterator<Item = &'v Value>,
    negated: bool,
) -> Result<Value> {
    let mut items = items.peekable();
    // Of no items — an empty subquery's — `x IN` is false and `x NOT IN`
    // true, whatever `x` is: a NULL `x` too (no comparison is unknown).
    if items.peek().is_none() {
        return Ok(Value::Bool(negated));
    }
    if v.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    for item in items {
        match v.sql_eq(item)? {
            Some(true) => return Ok(Value::Bool(!negated)),
            None => saw_null = true,
            Some(false) => {}
        }
    }
    Ok(if saw_null {
        Value::Null
    } else {
        Value::Bool(negated)
    })
}

pub(crate) fn unary(op: UnaryOp, v: Value) -> Result<Value> {
    Ok(match (op, v) {
        (_, Value::Null) => Value::Null,
        (UnaryOp::Not, v) => Value::Bool(!v.truth()?.expect("not null")),
        (UnaryOp::Neg, Value::Int(i)) => Value::Int(
            i.checked_neg()
                .ok_or_else(|| Error::out_of_range("bigint out of range"))?,
        ),
        (UnaryOp::BitNot, Value::Int(i)) => Value::Int(!i),
        (UnaryOp::Neg, Value::Float(f)) => Value::Float(-f),
        (UnaryOp::Neg, Value::Real(f)) => Value::Real(-f),
        (UnaryOp::Neg, Value::Numeric(d)) => Value::Numeric(d.negate()),
        (UnaryOp::Neg, Value::Interval(i)) => Value::Interval(i.checked_neg()?),
        (
            UnaryOp::Plus,
            v @ (Value::Int(_)
            | Value::Real(_)
            | Value::Float(_)
            | Value::Numeric(_)
            | Value::Interval(_)),
        ) => v,
        (op, v) => {
            return Err(Error::undefined_function(format!(
                "operator does not exist: {}{}",
                match op {
                    UnaryOp::Neg => "-",
                    UnaryOp::BitNot => "~",
                    _ => "+",
                },
                type_name(&v)
            )));
        }
    })
}

/// A binary operator on two values (not `AND`/`OR`).
pub fn binary(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    use BinaryOp::*;
    use std::cmp::Ordering::*;
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    let overflow = || Error::out_of_range("bigint out of range");
    Ok(match op {
        Eq | NotEq => {
            let eq = a.sql_eq(&b)?.expect("not null");
            Value::Bool(eq == (op == Eq))
        }
        Lt | LtEq | Gt | GtEq => {
            let o = a.sql_cmp(&b)?.expect("not null");
            Value::Bool(match op {
                Lt => o == Less,
                LtEq => o != Greater,
                Gt => o == Greater,
                _ => o != Less,
            })
        }
        Concat => match (a, b) {
            (Value::Bytea(x), Value::Bytea(y)) => Value::Bytea([&x[..], &y[..]].concat().into()),
            (Value::Array(mut x), Value::Array(y)) => {
                x.extend(y);
                Value::Array(x)
            }
            (Value::Array(mut x), e) => {
                x.push(e);
                Value::Array(x)
            }
            (e, Value::Array(mut y)) => {
                y.insert(0, e);
                Value::Array(y)
            }
            // A char(n) joins as text: without its trailing blanks.
            (a, b) => {
                // Onto the left text itself, when it is one.  (A boolean
                // is `true` here, its cast's text, as PostgreSQL has it.)
                let mut out = match a {
                    Value::Text(s) => s,
                    Value::Bool(b) => b.to_string(),
                    Value::Char(s) => crate::types::unpadded(&s).to_string(),
                    v => v.render(),
                };
                match &b {
                    Value::Text(s) => out.push_str(s),
                    Value::Char(s) => out.push_str(crate::types::unpadded(s)),
                    Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                    v => out.push_str(&v.render()),
                }
                Value::Text(out)
            }
        },
        Match | NotMatch | IMatch | NotIMatch => {
            let (Value::Text(s), Value::Text(p)) = (&a, &b) else {
                return Err(Error::undefined_function(format!(
                    "operator does not exist: {} {} {}",
                    type_name(&a),
                    op.symbol(),
                    type_name(&b)
                )));
            };
            let hit = regex_matches(p, matches!(op, IMatch | NotIMatch), s)?;
            Value::Bool(hit != matches!(op, NotMatch | NotIMatch))
        }
        Add | Sub | Mul | Div | Mod => match (a, b) {
            (Value::Int(x), Value::Int(y)) => Value::Int(match op {
                Add => x.checked_add(y).ok_or_else(overflow)?,
                Sub => x.checked_sub(y).ok_or_else(overflow)?,
                Mul => x.checked_mul(y).ok_or_else(overflow)?,
                Div if y == 0 => return Err(Error::division_by_zero("division by zero")),
                Div => x.checked_div(y).ok_or_else(overflow)?,
                _ if y == 0 => return Err(Error::division_by_zero("division by zero")),
                _ => x.checked_rem(y).unwrap_or(0),
            }),
            (x @ (Value::Int(_) | Value::Numeric(_)), y @ (Value::Int(_) | Value::Numeric(_))) => {
                let (x, y) = (as_decimal(&x), as_decimal(&y));
                Value::Numeric(match op {
                    Add => x.checked_add(y)?,
                    Sub => x.checked_sub(y)?,
                    Mul => x.checked_mul(y)?,
                    Div => x.checked_div(y)?,
                    _ => x.checked_rem(y)?,
                })
            }
            (Value::Real(x), Value::Real(y)) => {
                // real op real is computed in 32 bits, as PostgreSQL's.
                if matches!(op, Div | Mod) && y == 0.0 {
                    return Err(Error::division_by_zero("division by zero"));
                }
                let r = match op {
                    Add => x + y,
                    Sub => x - y,
                    Mul => x * y,
                    Div => x / y,
                    _ => x % y,
                };
                check_float(
                    op,
                    r.is_infinite(),
                    r == 0.0,
                    [x.is_infinite(), y.is_infinite()],
                    [x == 0.0, y == 0.0],
                )?;
                Value::Real(r)
            }
            (x, y)
                if x.data_type().is_some_and(|t| t.is_number())
                    && y.data_type().is_some_and(|t| t.is_number()) =>
            {
                let (x, y) = (as_f64(&x), as_f64(&y));
                if matches!(op, Div | Mod) && y == 0.0 {
                    return Err(Error::division_by_zero("division by zero"));
                }
                let r = match op {
                    Add => x + y,
                    Sub => x - y,
                    Mul => x * y,
                    Div => x / y,
                    _ => x % y,
                };
                check_float(
                    op,
                    r.is_infinite(),
                    r == 0.0,
                    [x.is_infinite(), y.is_infinite()],
                    [x == 0.0, y == 0.0],
                )?;
                Value::Float(r)
            }
            (x, y) => datetime_arith(op, x, y)?,
        },
        And | Or => unreachable!("handled with three-valued logic"),
    })
}

/// Arithmetic on dates, timestamps and intervals.
fn datetime_arith(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    use crate::datetime as dt;
    use BinaryOp::*;
    let num = |v: &Value| v.data_type().is_some_and(|t| t.is_number());
    Ok(match (op, a, b) {
        (Add, Value::Date(d), Value::Int(n)) | (Add, Value::Int(n), Value::Date(d)) => {
            Value::Date(dt::date_add_days(d, n)?)
        }
        (Sub, Value::Date(d), Value::Int(n)) => Value::Date(dt::date_add_days(
            d,
            n.checked_neg()
                .ok_or_else(|| Error::datetime_overflow("date out of range"))?,
        )?),
        (Sub, Value::Date(x), Value::Date(y)) => Value::Int(i64::from(x) - i64::from(y)),
        (Add, Value::Date(d), Value::Time(t)) | (Add, Value::Time(t), Value::Date(d)) => {
            Value::Timestamp(dt::date_to_ts(d) + t)
        }
        (Add, Value::Time(t), Value::Interval(i)) | (Add, Value::Interval(i), Value::Time(t)) => {
            Value::Time(dt::time_add(t, i))
        }
        (Sub, Value::Time(t), Value::Interval(i)) => Value::Time(dt::time_add(t, i.checked_neg()?)),
        (Sub, Value::Time(a), Value::Time(b)) => Value::Interval(dt::Interval {
            months: 0,
            days: 0,
            micros: a - b,
        }),
        (Add, Value::Interval(i), Value::Interval(j)) => Value::Interval(i.checked_add(j)?),
        (Sub, Value::Interval(i), Value::Interval(j)) => Value::Interval(i.checked_sub(j)?),
        (Add | Sub, t, Value::Interval(i)) | (Add, Value::Interval(i), t)
            if t.as_timestamp().is_some() =>
        {
            let i = if op == Sub { i.checked_neg()? } else { i };
            let at = t.as_timestamp().expect("checked");
            match t {
                Value::TimestampTz(_) => Value::TimestampTz(dt::tstz_add(at, i)?),
                _ => Value::Timestamp(dt::ts_add(at, i)?),
            }
        }
        (Sub, x, y) if x.as_timestamp().is_some() && y.as_timestamp().is_some() => {
            Value::Interval(dt::ts_diff(
                x.as_timestamp().expect("checked"),
                y.as_timestamp().expect("checked"),
            )?)
        }
        (Mul, Value::Interval(i), n) | (Mul, n, Value::Interval(i)) if num(&n) => {
            Value::Interval(i.checked_mul(as_f64(&n))?)
        }
        (Div, Value::Interval(i), n) if num(&n) => Value::Interval(i.checked_div(as_f64(&n))?),
        (op, x, y) => {
            return Err(Error::undefined_function(format!(
                "operator does not exist: {} {} {}",
                type_name(&x),
                op.symbol(),
                type_name(&y)
            )));
        }
    })
}

fn as_decimal(v: &Value) -> Decimal {
    match v {
        Value::Int(i) => Decimal::from_i64(*i),
        Value::Numeric(d) => *d,
        _ => Decimal::ZERO,
    }
}

/// PostgreSQL's float result checks: an infinite result from finite
/// operands overflows; a zero product or quotient from nonzero operands
/// underflows (`22003`).
pub(crate) fn check_float(
    op: BinaryOp,
    inf: bool,
    zero: bool,
    inf_in: [bool; 2],
    zero_in: [bool; 2],
) -> Result<()> {
    use BinaryOp::*;
    let inf_ok = match op {
        Div => inf_in[0],
        _ => inf_in[0] || inf_in[1],
    };
    if inf && !inf_ok {
        return Err(crate::types::float_overflow());
    }
    let zero_ok = match op {
        Mul => zero_in[0] || zero_in[1],
        Div => zero_in[0] || inf_in[1],
        _ => true,
    };
    if zero && !zero_ok {
        return Err(crate::types::float_underflow());
    }
    Ok(())
}

/// A zone argument (`AT TIME ZONE`'s, `date_trunc`'s third): a zone's
/// name, an abbreviation or a POSIX string; or an interval (east).
fn zone_arg(v: &Value) -> Result<crate::tz::Tz> {
    match v {
        Value::Text(s) => crate::tz::named(s)
            .ok_or_else(|| Error::invalid_parameter(format!("time zone \"{s}\" not recognized"))),
        Value::Interval(i) => {
            if i.months != 0 || i.days != 0 {
                return Err(Error::invalid_parameter(format!(
                    "interval time zone \"{}\" must not include months or days",
                    i
                )));
            }
            Ok(crate::tz::Tz::Fixed((i.micros / 1_000_000) as i32))
        }
        v => Err(Error::undefined_function(format!(
            "function timezone({}, …) does not exist",
            type_name(v)
        ))),
    }
}

/// The natural logarithm (or base 10's) of `x`, PostgreSQL's errors for
/// zero and negatives.
fn log_of(x: f64, ten: bool) -> Result<f64> {
    if x == 0.0 {
        return Err(Error::invalid_argument_for_log(
            "cannot take logarithm of zero",
        ));
    }
    if x < 0.0 {
        return Err(Error::invalid_argument_for_log(
            "cannot take logarithm of a negative number",
        ));
    }
    Ok(if ten { x.log10() } else { x.ln() })
}

fn as_f64(v: &Value) -> f64 {
    match v {
        Value::Int(i) => *i as f64,
        Value::Real(f) => f64::from(*f),
        Value::Float(f) => *f,
        Value::Numeric(d) => d.to_f64(),
        _ => f64::NAN,
    }
}

thread_local! {
    /// Compiled patterns, by (pattern, case-insensitive); bounded.
    static REGEXES: RefCell<HashMap<(String, bool), regex::Regex>> = RefCell::new(HashMap::new());
}

/// Whether `s` contains a match of the POSIX-style regular expression `p`
/// (as PostgreSQL's `~`; `regex` crate syntax, which covers the common
/// part of PostgreSQL's: no back-references or look-around).
pub fn regex_matches(p: &str, case_insensitive: bool, s: &str) -> Result<bool> {
    with_regex(p, case_insensitive, |re| re.is_match(s))
}

/// Runs `f` with the compiled pattern.
pub fn with_regex<T>(
    p: &str,
    case_insensitive: bool,
    f: impl FnOnce(&regex::Regex) -> T,
) -> Result<T> {
    REGEXES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let key = (p.to_string(), case_insensitive);
        if !cache.contains_key(&key) {
            let re = regex::RegexBuilder::new(p)
                .case_insensitive(case_insensitive)
                .size_limit(1 << 20)
                .build()
                .map_err(|e| Error::invalid_regex(format!("invalid regular expression: {e}")))?;
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(key.clone(), re);
        }
        Ok(f(&cache[&key]))
    })
}

/// A `LIKE` pattern whose escape is `escape` (one character, or none: the
/// empty string) as one whose escape is `\\`, as PostgreSQL's
/// `like_escape`.
pub fn like_escape(pattern: &str, escape: &str) -> Result<String> {
    let mut e = escape.chars();
    let esc = match (e.next(), e.next()) {
        (None, _) => None,
        (Some(c), None) => Some(c),
        _ => {
            return Err(Error::invalid_escape(
                "invalid escape string: it must be empty or one character",
            ));
        }
    };
    if esc == Some('\\') {
        return Ok(pattern.to_string());
    }
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == esc {
            out.push('\\');
            match chars.next() {
                Some(n) => out.push(n),
                None => {
                    return Err(Error::invalid_escape(
                        "LIKE pattern must not end with escape character",
                    ));
                }
            }
        } else if c == '\\' {
            // A backslash of the pattern's own is a character.
            out.push_str("\\\\");
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// SQL `LIKE`: `%` any run, `_` any one character, `\` escapes.
pub fn like(s: &str, p: &str) -> bool {
    // ASCII as bytes (no copy); otherwise as characters, `_` one of them.
    if s.is_ascii() && p.is_ascii() {
        return like_units(s.as_bytes(), p.as_bytes(), *b"%_\\");
    }
    let s: Vec<char> = s.chars().collect();
    let p: Vec<char> = p.chars().collect();
    like_units(&s, &p, ['%', '_', '\\'])
}

/// [`like`] over code units (bytes or characters), `special` the units of
/// `%`, `_` and the escape.
fn like_units<T: Copy + Eq>(s: &[T], p: &[T], special: [T; 3]) -> bool {
    let [pct, one, esc] = special;
    // Iterative matching with backtracking to the last `%`.
    let (mut i, mut j) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while i < s.len() {
        if j < p.len() && p[j] == esc && j + 1 < p.len() && p[j + 1] == s[i] {
            i += 1;
            j += 2;
        } else if j < p.len() && (p[j] == one || (p[j] == s[i] && p[j] != pct && p[j] != esc)) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == pct {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(st) = star {
            j = st + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == pct {
        j += 1;
    }
    j == p.len()
}

/// Evaluates built-in `f` (what [`crate::builtin`]'s functions call).
pub(crate) fn func(f: Func, mut args: Vec<Value>) -> Result<Value> {
    let text = |v: &Value| -> Result<String> {
        match v {
            Value::Text(s) => Ok(s.clone()),
            // A char(n) argument is text without its trailing blanks.
            Value::Char(s) => Ok(crate::types::unpadded(s).to_string()),
            v => Err(Error::undefined_function(format!(
                "function {}({}) does not exist",
                f.name(),
                type_name(v)
            ))),
        }
    };
    let int = |v: &Value| -> Result<i64> {
        match v {
            Value::Int(i) => Ok(*i),
            Value::Float(x) => Ok(x.round_ties_even() as i64),
            Value::Numeric(d) => d.to_i64(),
            v => Err(Error::undefined_function(format!(
                "function {}({}) does not exist",
                f.name(),
                type_name(v)
            ))),
        }
    };
    match f {
        Func::Coalesce => {
            return Ok(args
                .into_iter()
                .find(|v| !v.is_null())
                .unwrap_or(Value::Null));
        }
        Func::Concat => {
            return Ok(Value::Text(
                args.iter()
                    .filter(|v| !v.is_null())
                    .map(Value::render)
                    .collect(),
            ));
        }
        Func::IsDistinctFrom => {
            let (a, b) = (&args[0], &args[1]);
            return Ok(Value::Bool(match (a.is_null(), b.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                _ => a.sql_eq(b)? != Some(true),
            }));
        }
        Func::Nullif => {
            let eq = args[0].sql_eq(&args[1])? == Some(true);
            return Ok(if eq { Value::Null } else { args.swap_remove(0) });
        }
        Func::Greatest | Func::Least => {
            let mut best: Option<Value> = None;
            for v in args.into_iter().filter(|v| !v.is_null()) {
                let better = match &best {
                    None => true,
                    Some(b) => {
                        let o = v.sql_cmp(b)?.expect("not null");
                        if f == Func::Greatest {
                            o.is_gt()
                        } else {
                            o.is_lt()
                        }
                    }
                };
                if better {
                    best = Some(v);
                }
            }
            return Ok(best.unwrap_or(Value::Null));
        }
        Func::Version => {
            return Ok(Value::Text(format!(
                "nucleus {}",
                env!("CARGO_PKG_VERSION")
            )));
        }
        Func::Now => return Ok(Value::TimestampTz(dt::now()?)),
        Func::ClockTimestamp => return Ok(Value::TimestampTz(dt::clock()?)),
        Func::StatementTimestamp => return Ok(Value::TimestampTz(dt::statement()?)),
        Func::Pi => return Ok(Value::Float(std::f64::consts::PI)),
        // The session's local date and time.
        Func::CurrentDate => return Ok(Value::Date(dt::ts_to_date(dt::local(dt::now()?)))),
        Func::LocalTimestamp => return Ok(Value::Timestamp(dt::local(dt::now()?))),
        Func::LocalTime => return Ok(Value::Time(dt::time_of_ts(dt::local(dt::now()?)))),
        Func::CurrentUser => return Ok(Value::Text(crate::access::current().user.clone())),
        Func::SessionUser => {
            return Ok(Value::Text(crate::access::current().session_user.clone()));
        }
        Func::CurrentSetting => {
            let Value::Text(name) = &args[0] else {
                return Ok(Value::Null);
            };
            let missing_ok = matches!(args.get(1), Some(Value::Bool(true)));
            return Ok(match setting(name) {
                Some(v) => Value::Text(v),
                None if missing_ok => Value::Null,
                None => {
                    return Err(Error::undefined_object(format!(
                        "unrecognized configuration parameter \"{name}\""
                    )));
                }
            });
        }
        Func::CurrentDatabase => return Ok(Value::Text(crate::databases::current_name()?)),
        _ => {}
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    Ok(match f {
        Func::Lower => Value::Text(text(&args[0])?.to_lowercase()),
        Func::Upper => Value::Text(text(&args[0])?.to_uppercase()),
        Func::Length => match &args[0] {
            Value::Bytea(b) => Value::Int(b.len() as i64),
            v => Value::Int(text(v)?.chars().count() as i64),
        },
        Func::Trim => Value::Text(text(&args[0])?.trim_matches(' ').to_string()),
        Func::Abs => match &args[0] {
            Value::Int(i) => Value::Int(
                i.checked_abs()
                    .ok_or_else(|| Error::out_of_range("bigint out of range"))?,
            ),
            Value::Float(x) => Value::Float(x.abs()),
            Value::Real(x) => Value::Real(x.abs()),
            Value::Numeric(d) => Value::Numeric(d.abs()),
            v => {
                return Err(Error::undefined_function(format!(
                    "function abs({}) does not exist",
                    type_name(v)
                )));
            }
        },
        Func::Substr => {
            let from = int(&args[1])?;
            let count = args.get(2).map(int).transpose()?;
            // SQL semantics: positions before 1 count against `count`.
            let start = from.max(1);
            let end = match count {
                Some(c) if c < 0 => {
                    return Err(Error::substring("negative substring length not allowed"));
                }
                Some(c) => from.saturating_add(c).max(start),
                None => i64::MAX,
            };
            let range = |len: usize| {
                let (a, b) = (
                    (start - 1) as usize,
                    (end - 1).min(len as i64).max(0) as usize,
                );
                if a >= len || a >= b { 0..0 } else { a..b }
            };
            // Of a bytea, bytes; of text, characters.
            if let Value::Bytea(b) = &args[0] {
                return Ok(Value::Bytea(b[range(b.len())].into()));
            }
            let s: Vec<char> = text(&args[0])?.chars().collect();
            Value::Text(s[range(s.len())].iter().collect())
        }
        Func::Round => {
            let digits = args.get(1).map(int).transpose()?.unwrap_or(0);
            match &args[0] {
                Value::Int(i) if digits >= 0 => Value::Int(*i),
                Value::Numeric(d) => Value::Numeric(d.round(digits.clamp(-100, 100) as i32)?),
                v => {
                    let x = as_f64(v);
                    let m = 10f64.powi(digits as i32);
                    // Half to even, as PostgreSQL's `rint`.
                    let r = (x * m).round_ties_even() / m;
                    if matches!(v, Value::Int(_)) {
                        Value::Int(r as i64)
                    } else {
                        Value::Float(r)
                    }
                }
            }
        }
        Func::Floor | Func::Ceil => match &args[0] {
            Value::Int(i) => Value::Int(*i),
            Value::Numeric(d) => Value::Numeric(if f == Func::Floor {
                d.floor()?
            } else {
                d.ceil()?
            }),
            v => Value::Float(if f == Func::Floor {
                as_f64(v).floor()
            } else {
                as_f64(v).ceil()
            }),
        },
        Func::Replace => Value::Text(text(&args[0])?.replace(&text(&args[1])?, &text(&args[2])?)),
        Func::Repeat => {
            let s = text(&args[0])?;
            let n = usize::try_from(int(&args[1])?).unwrap_or(0);
            if s.len().saturating_mul(n) > 1 << 30 {
                return Err(Error::out_of_range("requested length too large"));
            }
            Value::Text(s.repeat(n))
        }
        Func::Left | Func::Right => {
            let s = text(&args[0])?;
            let (n, len) = (int(&args[1])?, s.chars().count() as i64);
            // The characters kept: `n` of them, or all but `-n`.
            let k = if n >= 0 { n.min(len) } else { (len + n).max(0) } as usize;
            Value::Text(if f == Func::Left {
                s.chars().take(k).collect()
            } else {
                s.chars().skip(len as usize - k).collect()
            })
        }
        Func::Strpos => {
            if let (Value::Bytea(s), Value::Bytea(sub)) = (&args[0], &args[1]) {
                let at = if sub.is_empty() {
                    Some(0)
                } else {
                    s.windows(sub.len()).position(|w| w == &sub[..])
                };
                return Ok(Value::Int(at.map_or(0, |i| i as i64 + 1)));
            }
            let (s, sub) = (text(&args[0])?, text(&args[1])?);
            Value::Int(
                s.find(&sub)
                    .map_or(0, |b| s[..b].chars().count() as i64 + 1),
            )
        }
        Func::Sqrt => {
            let x = as_f64(&args[0]);
            if x < 0.0 {
                return Err(Error::invalid_parameter(
                    "cannot take square root of a negative number",
                ));
            }
            Value::Float(x.sqrt())
        }
        Func::Power => Value::Float(as_f64(&args[0]).powf(as_f64(&args[1]))),
        Func::Exp => {
            let y = as_f64(&args[0]).exp();
            if y.is_infinite() {
                return Err(Error::out_of_range("value out of range: overflow"));
            }
            Value::Float(y)
        }
        Func::Ln | Func::Log10 => Value::Float(log_of(as_f64(&args[0]), f == Func::Log10)?),
        Func::Log => match &args[..] {
            [x] => Value::Float(log_of(as_f64(x), true)?),
            [b, x] => {
                let (b, x) = (log_of(as_f64(b), false)?, log_of(as_f64(x), false)?);
                if b == 0.0 {
                    return Err(Error::division_by_zero("division by zero"));
                }
                Value::Float(x / b)
            }
            _ => return Err(Error::internal("log's arguments")),
        },
        Func::Sin => Value::Float(as_f64(&args[0]).sin()),
        Func::Cos => Value::Float(as_f64(&args[0]).cos()),
        Func::Tan => Value::Float(as_f64(&args[0]).tan()),
        Func::Cot => Value::Float(1.0 / as_f64(&args[0]).tan()),
        Func::Asin | Func::Acos => {
            let x = as_f64(&args[0]);
            if !(-1.0..=1.0).contains(&x) {
                return Err(Error::out_of_range("input is out of range"));
            }
            Value::Float(if f == Func::Asin { x.asin() } else { x.acos() })
        }
        Func::Atan => Value::Float(as_f64(&args[0]).atan()),
        Func::Atan2 => Value::Float(as_f64(&args[0]).atan2(as_f64(&args[1]))),
        Func::Degrees => Value::Float(as_f64(&args[0]).to_degrees()),
        Func::Radians => Value::Float(as_f64(&args[0]).to_radians()),
        Func::Chr => {
            let n = int(&args[0])?;
            if n == 0 {
                return Err(Error::program_limit("null character not permitted"));
            }
            let c = u32::try_from(n).ok().and_then(char::from_u32);
            match c {
                Some(c) => Value::Text(c.to_string()),
                None => {
                    return Err(Error::program_limit(if n < 0 {
                        "character number must be positive".to_string()
                    } else {
                        format!("requested character not valid for encoding: {n}")
                    }));
                }
            }
        }
        Func::Timezone => {
            let zone = zone_arg(&args[0])?;
            match &args[1] {
                Value::TimestampTz(t) => Value::Timestamp(zone.to_local(*t)),
                Value::Timestamp(t) => Value::TimestampTz(zone.to_utc(*t)),
                v => {
                    return Err(Error::undefined_function(format!(
                        "function timezone(text, {}) does not exist",
                        type_name(v)
                    )));
                }
            }
        }
        Func::LikeEscape => Value::Text(like_escape(&text(&args[0])?, &text(&args[1])?)?),
        Func::Ascii => Value::Int(
            text(&args[0])?
                .chars()
                .next()
                .map_or(0, |c| i64::from(u32::from(c))),
        ),
        Func::Trunc => {
            let digits = args.get(1).map(int).transpose()?.unwrap_or(0);
            match &args[0] {
                Value::Numeric(d) => Value::Numeric(d.trunc(digits.clamp(-100, 100) as i32)?),
                Value::Int(i) => Value::Int(*i),
                v => {
                    let m = 10f64.powi(digits as i32);
                    Value::Float((as_f64(v) * m).trunc() / m)
                }
            }
        }
        Func::Sign => match &args[0] {
            Value::Int(i) => Value::Int(i.signum()),
            Value::Numeric(d) => Value::Numeric(Decimal::from_i64(i64::from(d.signum()))),
            v => {
                let x = as_f64(v);
                Value::Float(if x == 0.0 || x.is_nan() {
                    x
                } else {
                    x.signum()
                })
            }
        },
        Func::Mod => binary(BinaryOp::Mod, args[0].clone(), args[1].clone())?,
        Func::Extract | Func::DatePart => {
            let unit = text(&args[0])?;
            let d = match &args[1] {
                Value::Date(d) => dt::extract_date(&unit, *d)?,
                Value::Timestamp(t) => dt::extract_ts(&unit, *t, false)?,
                Value::TimestampTz(t) => dt::extract_ts(&unit, *t, true)?,
                Value::Interval(i) => dt::extract_interval(&unit, *i)?,
                Value::Time(t) => dt::extract_time(&unit, *t)?,
                v => {
                    return Err(Error::undefined_function(format!(
                        "function {}(text, {}) does not exist",
                        f.name(),
                        type_name(v)
                    )));
                }
            };
            if f == Func::Extract {
                Value::Numeric(d)
            } else {
                Value::Float(d.to_f64())
            }
        }
        Func::DateTrunc => {
            let unit = text(&args[0])?;
            // A timestamptz is cut on its local clock: the session's zone,
            // or the one named third.
            let zone = match args.get(2) {
                Some(z) => zone_arg(z)?,
                None => crate::tz::session(),
            };
            let on_clock = |t: i64| -> Result<i64> {
                Ok(zone.to_utc(dt::date_trunc(&unit, zone.to_local(t))?))
            };
            match &args[1] {
                Value::Timestamp(t) => Value::Timestamp(dt::date_trunc(&unit, *t)?),
                Value::TimestampTz(t) => Value::TimestampTz(on_clock(*t)?),
                Value::Date(d) => Value::TimestampTz(on_clock(dt::from_local(dt::date_to_ts(*d)))?),
                Value::Interval(i) => Value::Interval(dt::interval_trunc(&unit, *i)?),
                Value::Time(t) => Value::Interval(dt::interval_trunc(
                    &unit,
                    dt::Interval {
                        months: 0,
                        days: 0,
                        micros: *t,
                    },
                )?),
                v => {
                    return Err(Error::undefined_function(format!(
                        "function date_trunc(text, {}) does not exist",
                        type_name(v)
                    )));
                }
            }
        }
        Func::MakeTime => {
            let (h, m) = (int(&args[0])?, int(&args[1])?);
            Value::Time(dt::make_time(h, m, as_f64(&args[2]))?)
        }
        Func::MakeDate => {
            let (y, m, d) = (int(&args[0])?, int(&args[1])?, int(&args[2])?);
            let field = |v: i64| u32::try_from(v).unwrap_or(0);
            Value::Date(dt::date_from_ymd(y, field(m), field(d))?)
        }
        Func::Age => {
            let ts = |v: &Value| {
                v.as_timestamp().ok_or_else(|| {
                    Error::undefined_function(format!(
                        "function age({}) does not exist",
                        type_name(v)
                    ))
                })
            };
            // A timestamptz's fields are its local time's.
            let ts = |v: &Value| match v {
                Value::TimestampTz(t) => Ok(dt::local(*t)),
                v => ts(v),
            };
            let (a, b) = match args.as_slice() {
                [b] => (
                    dt::date_to_ts(dt::ts_to_date(dt::local(dt::now()?))),
                    ts(b)?,
                ),
                [a, b, ..] => (ts(a)?, ts(b)?),
                [] => unreachable!("arity checked"),
            };
            Value::Interval(dt::age(a, b))
        }
        Func::JustifyDays | Func::JustifyHours | Func::JustifyInterval => {
            let Value::Interval(i) = &args[0] else {
                return Err(Error::undefined_function(format!(
                    "function {}({}) does not exist",
                    f.name(),
                    type_name(&args[0])
                )));
            };
            Value::Interval(match f {
                Func::JustifyDays => dt::justify_days(*i),
                Func::JustifyHours => i.justify_hours(),
                _ => dt::justify_interval(*i),
            })
        }
        Func::ToTimestamp => {
            let secs = as_f64(&args[0]);
            if !secs.is_finite() {
                return Err(Error::datetime_overflow("timestamp out of range"));
            }
            Value::TimestampTz(dt::from_unix_micros((secs * 1e6).round() as i64)?)
        }
        Func::CharFit => {
            let Value::Char(s) = &args[0] else {
                return Ok(args[0].clone());
            };
            let n = u32::try_from(int(&args[1])?).unwrap_or(0);
            Value::Char(crate::types::fit_char(s, n, true)?)
        }
        Func::NumericFit => {
            let Value::Numeric(d) = &args[0] else {
                return Ok(args[0].clone());
            };
            let p = u32::try_from(int(&args[1])?).unwrap_or(0);
            let s = u32::try_from(int(&args[2])?).unwrap_or(0);
            Value::Numeric(d.fit(p, s)?)
        }
        // The rest before the NULL check above.
        _ => unreachable!("{} is evaluated above", f.name()),
    })
}

/// `a[lo:hi]` (1-based, inclusive, a bound `None` when left out): the
/// bounds clamped to the elements there are, as PostgreSQL slices arrays;
/// `NULL` for a `NULL` value or bound.
fn slice(a: Value, lo: Option<Value>, hi: Option<Value>) -> Result<Value> {
    let int = |b: Option<Value>, default: i64| match b {
        None => Some(default),
        Some(Value::Int(n)) => Some(n),
        Some(_) => None, // NULL
    };
    let count = match &a {
        Value::Array(items) => items.len(),
        Value::Ext(t, _) => match t.imp().elements() {
            Some(e) => e.count(&a)?,
            None => return Ok(Value::Null),
        },
        _ => return Ok(Value::Null),
    };
    let (Some(lo), Some(hi)) = (int(lo, 1), int(hi, count as i64)) else {
        return Ok(Value::Null);
    };
    let from = lo.clamp(1, count as i64 + 1) as usize - 1;
    let to = (hi.clamp(0, count as i64) as usize).max(from);
    Ok(match a {
        Value::Array(items) => Value::Array(items[from..to].to_vec()),
        Value::Ext(t, _) => t
            .imp()
            .elements()
            .expect("checked above")
            .slice(&a, from, to)?,
        _ => unreachable!("matched above"),
    })
}

/// `a` with element `i` (1-based) replaced by `v`: an array grows with
/// `NULL`s to reach it (a `NULL` array is an empty one, as PostgreSQL's
/// one-dimensional arrays); a type with elements by position (a vector)
/// keeps its length, so a position past it is an error.
pub(crate) fn with_element(a: Value, i: Value, v: Value) -> Result<Value> {
    let Value::Int(n) = i else {
        return Err(Error::array_subscript(
            "array subscript in assignment must not be null",
        ));
    };
    match a {
        Value::Array(_) | Value::Null if n < 1 => {
            Err(Error::array_subscript("array subscript out of range"))
        }
        Value::Array(mut items) => {
            let at = n as usize - 1;
            if items.len() <= at {
                items.resize(at + 1, Value::Null);
            }
            items[at] = v;
            Ok(Value::Array(items))
        }
        Value::Null => {
            let mut items = vec![Value::Null; n as usize];
            items[n as usize - 1] = v;
            Ok(Value::Array(items))
        }
        Value::Ext(t, _) => {
            let e = t.imp().elements().ok_or_else(|| {
                Error::type_mismatch(format!("cannot subscript type {}", t.name()))
            })?;
            let count = e.count(&a)?;
            if n < 1 || n as usize > count {
                return Err(Error::array_subscript(format!(
                    "{} subscript {n} out of range: it has {count}",
                    t.name()
                )));
            }
            e.with(&a, n as usize - 1, &v)
        }
        _ => Err(Error::type_mismatch(
            "cannot subscript a value that is not an array",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        for (s, p, want) in [
            ("hello", "h%", true),
            ("hello", "%llo", true),
            ("hello", "h_llo", true),
            ("hello", "h_lo", false),
            ("hello", "%", true),
            ("", "%", true),
            ("", "_", false),
            ("a%b", "a\\%b", true),
            ("axb", "a\\%b", false),
            ("abcabc", "%bc%bc", true),
            ("mississippi", "%iss%pi", true),
            // `_` is a character, not a byte.
            ("héllo", "h_llo", true),
            ("héllo", "h__llo", false),
            ("hé", "%_", true),
            ("a_b", "a\\_b", true),
            ("axb", "a\\_b", false),
        ] {
            assert_eq!(like(s, p), want, "{s} LIKE {p}");
        }
    }

    #[test]
    fn arithmetic() {
        use BinaryOp::*;
        assert_eq!(
            binary(Div, Value::Int(7), Value::Int(2)).unwrap(),
            Value::Int(3)
        );
        assert_eq!(
            binary(Div, Value::Int(7), Value::Float(2.0)).unwrap(),
            Value::Float(3.5)
        );
        assert_eq!(
            binary(Add, Value::Int(i64::MAX), Value::Int(1))
                .unwrap_err()
                .code,
            "22003"
        );
        assert_eq!(
            binary(Mod, Value::Int(1), Value::Int(0)).unwrap_err().code,
            "22012"
        );
        assert_eq!(
            binary(Concat, Value::Text("a".into()), Value::Int(1)).unwrap(),
            Value::Text("a1".into())
        );
        assert!(binary(Eq, Value::Null, Value::Int(1)).unwrap().is_null());
    }
}
