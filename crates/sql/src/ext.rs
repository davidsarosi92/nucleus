// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The extension API (PLAN.md principle 12, §M14.19): what a module adds to
//! the SQL layer, and the [`Registry`] it adds it to.
//!
//! A module is a [`Module`]: a name and a `register` that adds functions,
//! schemas and catalog views.  The built-in ones register the same way
//! ([`Registry::builtin`]); a session runs against one registry
//! ([`crate::Session::with_registry`]), so different front ends can offer
//! different modules — the PostgreSQL front end adds `pg-compat`, `ncp`
//! does not.
//!
//! ```
//! use std::sync::Arc;
//! use nucleus_sql::ext::*;
//! use nucleus_sql::{DataType, Value};
//!
//! struct Double;
//! impl ScalarFunction for Double {
//!     fn name(&self) -> &str { "double" }
//!     fn arity(&self) -> std::ops::RangeInclusive<usize> { 1..=1 }
//!     fn resolve(&self, _: &[ArgInfo]) -> nucleus_sql::Result<Signature> {
//!         Ok(Signature::new(vec![Arg::Untyped(DataType::BigInt)], Returns::Type(Some(DataType::BigInt))))
//!     }
//!     fn call(&self, _: &CallContext, args: &[Value]) -> nucleus_sql::Result<Value> {
//!         match args[0] { Value::Int(i) => Ok(Value::Int(i * 2)), _ => Ok(Value::Null) }
//!     }
//! }
//!
//! struct Sample;
//! impl Module for Sample {
//!     fn name(&self) -> &str { "sample" }
//!     fn register(&self, r: &mut Registry) -> nucleus_sql::Result<()> {
//!         r.add_function(&["double"], Arc::new(Double))
//!     }
//! }
//!
//! let mut registry = Registry::builtin();
//! registry.add(&Sample).unwrap();
//! ```
//!
//! The interfaces are versioned ([`API_VERSION`], principle 6); a change
//! that breaks a module raises it.
//!
//! **This module is the SQL layer's whole public API for modules**: a
//! module (`modules/`) uses `nucleus_sql::ext` and nothing else of this
//! crate — CI checks it (PLAN.md §M14.19) — so the rest can change freely.
//! Everything a module needs is re-exported here: sessions and statements,
//! values, the read-only catalog.

use std::collections::HashMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::{Arc, OnceLock};

use nucleus_kv::KvTxn;

pub use crate::ast::Statement;
pub use crate::budget::{paused, time_left};
pub use crate::cancel::{Requests, Running};
pub use crate::copy::Chunk as CopyChunk;
pub use crate::databases;
pub use crate::datetime::{
    Interval, parse_date, parse_interval, parse_time_of_day, parse_timestamp,
};
pub use crate::decimal::Decimal;
pub use crate::enums::Labels;
pub use crate::error::{Error, Result};
pub use crate::index_method::{IndexMethod, RowRef};
pub use crate::inet::Net;
/// A string appended to `out` as JSON text, quoted and escaped — the
/// writer `jsonb`'s text is made by — for a module that writes JSON.
pub use crate::json::text::write_str as json_string;
pub use crate::parser::{parse, parse_with_text};
pub use crate::role_settings;
pub use crate::secrets::Revealed;
pub use crate::session::{OutColumn, Output, Session, Sink, TxnStatus, command_tag, read_only};
/// The sessions, what each runs, and stopping one.
pub use crate::sessions;
pub use crate::statements::redacted;
pub use crate::stats::Sample;
pub use crate::storage::{BatchSource, NewRow, RowIter, Scan as StorageScan, TableStorage};
pub use crate::text::{Analyzer, Token};
pub use crate::types::{DataType, Row, Value};
/// A time zone, and a closure run with values written and cast in one
/// (what a protocol module does outside a statement).
pub use crate::tz::{Tz as TimeZone, with_zone};
/// The vectorized executor's columns, as batch capabilities see them.
pub use crate::vector::{Batch, Mantissas, Sel, TimeKind, Vector, VectorBuilder};
/// HMAC-SHA-256 (`nucleus-crypto`'s), for a module to sign a request.
pub use nucleus_crypto::hmac_sha256;
/// SHA-256 (`nucleus-crypto`'s), for a module to check what it fetched.
pub use nucleus_crypto::sha256;
/// Base64 (RFC 4648, padded; `nucleus-crypto`'s), for a module's
/// requests and responses (a KMS's keys in JSON).
pub use nucleus_crypto::{base64_decode, base64_encode};

/// The catalog, read-only, as modules see it: table definitions and their
/// constraints.
pub mod catalog {
    pub use crate::ast::FkAction;
    pub use crate::catalog::{
        Column, Constraint, ConstraintKind, ForeignKey, Index, Table, constraints, tables,
    };
    pub use crate::fk::referenced_key;
    pub use crate::roles::{Membership, Role, all as roles, memberships};
}

/// Federation's connector contract (PLAN.md §M24, [`crate::foreign`]).
pub mod foreign {
    pub use crate::foreign::{
        AggCall, AggFunc, Aggregation, Arith, Attempt, Change, Columns, Computed, Conjunct,
        Connector, Context, Join, JoinKind, Location, More, Op, Options, Order, OrderKey, Part,
        Policy, Remote, RemoteTable, Request, Rows, SourceColumn, Support, matches, may_match,
        select,
    };
}

/// Schemas as modules see them ([`crate::schemas`]): those made, the parts
/// of a relation's name as the catalog gives it (`Table::name`), and what
/// a `search_path` finds.
pub mod schemas {
    pub use crate::definitions::ident;
    pub use crate::schemas::{
        PROBE, PUBLIC, SEARCH_PATH, Schema, all, current_path, effective, of_text, parts_of, plain,
        qualified, schema_of, shown,
    };
}

/// The domains as modules see them, read-only ([`crate::usertypes`]).
pub mod usertypes {
    pub use crate::usertypes::{Check, Domain, UserType, all, definition};
}

/// The stored functions and procedures as modules see them, read-only
/// ([`crate::routines`]).
pub mod routines {
    pub use crate::routine_uses::type_sql;
    pub use crate::routines::{Argument, Fires, Mode, Routine, RoutineKind, all};
}

/// The triggers and the event triggers as modules see them, read-only
/// ([`crate::triggers`]).
pub mod triggers {
    pub use crate::triggers::events::{Did, EventTrigger, Object, On, all as all_events, did};
    pub use crate::triggers::{EVENTS, Event, Timing, Trigger, all, depth, function_name};
}

/// The views as modules see them, read-only ([`crate::views`]).
pub mod views {
    pub use crate::binder::view_write::updatable;
    pub use crate::views::{Check, View, all, definition};
}

/// The sequences as modules see them, read-only ([`crate::sequences`]):
/// their definitions and the values last handed out.
pub mod sequences {
    pub use crate::sequences::{Sequence, all, last_value, type_word};
}

/// The statements the running session prepared (`PREPARE`), by name.
pub fn prepared_statements() -> Vec<(String, std::sync::Arc<crate::prepared::Prepared>)> {
    crate::prepared::all()
}

/// `LISTEN` and `NOTIFY`: what a front end hands over, and the function
/// under a module's own name.
pub mod notify {
    pub use crate::notify::{Mailbox, Notification, NotifyFn, listening};
}

/// Advisory locks: their functions, under names of a module's own.
pub mod advisory {
    pub use crate::advisory::{Key, Shown, all, functions};
}

/// The range types' values, taken apart and made.
pub mod ranges {
    pub use crate::rangetypes::{Bound, bounds, element, empty, make};
}

/// The `vector` type as modules see it ([`crate::vectors`]): its values
/// from and to components, checked as the type checks them.
pub mod vectors {
    pub use crate::vectors::{MAX_DIMS, checked, components, data_type, dims, value};
}

/// The `sparsevec` type as modules see it ([`crate::sparse`]): its values
/// from and to dimensions and non-zero components, checked as the type
/// checks them.
pub mod sparse {
    pub use crate::sparse::{Sparse, data_type};
}

/// Where backups are kept, as modules add places ([`crate::backup`],
/// PLAN.md §M14.18 O3b): a repository's files, and the scheme of URLs a
/// module's repositories have (`s3://…`).
pub mod backups {
    pub use crate::backup::{Opener, Restored, Target, Until, register_target, restore_to};
}

/// Secrets as modules see them ([`crate::secrets`]): a keyring for the
/// process, and a value revealed to a provider.
pub mod secrets {
    pub use crate::secrets::{Keyring, Revealed, StaticKey, set_keyring};
}

/// Embedding models as modules see them ([`crate::models`]): a provider,
/// what it is given and gives, the files a model keeps.
pub mod models {
    pub use crate::models::{
        FileRef, Files, Input, MAX_DIMENSIONS, ModelProvider, Options, Request, Spec, retry_after,
        retry_hint,
    };
}

/// The kernels of a neural network's forward pass (`nucleus-kernels`,
/// PLAN.md §M14.22 E3b): an f32 matrix product whose every output is one
/// chain of fused multiply-adds (the same bits on any number of threads
/// and at every CPU level), GELU, softmax, layer normalization.
pub mod kernels {
    pub use nucleus_kernels::{
        MR, NR, PackedB, add_assign, erf, exp, gelu, layer_norm, level, level_name, matmul,
        softmax_rows,
    };
}

/// Text analysis as modules see it ([`crate::text`]): an analyzer by
/// name, the terms it gives a text at their positions and bytes.
pub mod text {
    pub use crate::text::{Analyzer, Token, named, register_builtins, tokens};
}

/// Requests on a collection's documents compiled to SQL — what `ncp`'s
/// `O` message runs, and the MongoDB module (§M16 Q4, Q5).
pub mod documents {
    pub use crate::documents::{Op, Request, statement};
}

/// The extension point for protocol adapters (PLAN.md §M16.5 S6, D21):
/// JSON appended to a stream, a stream's entries read in order from a
/// `seq` with gaps named, a JSON request's members.
pub mod adapters {
    pub use crate::adapters::{Member, Subscription, append_json, members};
    /// The retention's trim of every stream, as the server's maintenance
    /// runs it (what makes a gap).
    pub use crate::stream::trim_all;
}

/// `json` values: their text.
pub mod json {
    pub use crate::json::to_text;
}

/// A bound expression ([`crate::expr`]), as [`ScalarFunction::rewrite`]
/// and [`ScalarFunction::found`] read and give them.
pub use crate::expr::Expr;

/// Who the current statement runs as ([`crate::access`]).
pub use crate::access::{Context, Who, current as current_who};
/// Records a login refused before a session could be had ([`crate::audit`]).
pub use crate::session::audit_refused_login;

/// The version of this interface.
pub const API_VERSION: u32 = 1;

/// A module: a set of additions to the registry.
pub trait Module: Send + Sync {
    /// The module's name, unique in a registry (`builtin`, `pg-compat`).
    fn name(&self) -> &str;

    /// Adds the module's functions, schemas and views.
    fn register(&self, registry: &mut Registry) -> Result<()>;
}

/// What the binder knows of an argument before the call is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArgInfo {
    /// Its type (`None`: unknown — `NULL` or a parameter not yet typed).
    pub ty: Option<DataType>,
    /// A string literal, whose type can still be chosen (as PostgreSQL's
    /// `unknown`).
    pub text_literal: bool,
}

/// How the binder treats an argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// As it is.
    Keep,
    /// An untyped argument (a string literal, `NULL`, a parameter) takes
    /// this type; a typed one stays as it is.
    Untyped(DataType),
    /// Converted to this type (after [`Arg::Untyped`]'s typing).
    Convert(DataType),
    /// All `Common` arguments are converted to their common type.
    Common,
}

/// The result type of a call.
#[derive(Clone, Debug, PartialEq)]
pub enum Returns {
    /// This type (`None`: unknown).
    Type(Option<DataType>),
    /// The common type of the [`Arg::Common`] arguments.
    Common,
    /// The call is this constant (its value depends only on the argument
    /// types, as `pg_typeof`'s); the arguments are not evaluated.
    Constant(Value),
}

/// How a call is typed: per argument, and the result.
#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    /// One per argument.
    pub args: Vec<Arg>,
    /// The result.
    pub returns: Returns,
}

impl Signature {
    /// A signature.
    pub fn new(args: Vec<Arg>, returns: Returns) -> Self {
        Self { args, returns }
    }

    /// Every argument kept, returning `ty`.
    pub fn keep(n: usize, ty: Option<DataType>) -> Self {
        Self::new(vec![Arg::Keep; n], Returns::Type(ty))
    }
}

/// What a function or view sees when it runs.
pub struct CallContext<'a> {
    txn: &'a dyn KvTxn,
    registry: &'a Registry,
}

impl<'a> CallContext<'a> {
    /// A context.
    pub fn new(txn: &'a dyn KvTxn, registry: &'a Registry) -> Self {
        Self { txn, registry }
    }

    /// The statement's transaction (catalog reads go through it).
    pub fn txn(&self) -> &'a dyn KvTxn {
        self.txn
    }

    /// The session's registry.
    pub fn registry(&self) -> &'a Registry {
        self.registry
    }

    /// Fills `buf` with unpredictable bytes, from the database's platform
    /// (never the host directly: a simulation stays reproducible).
    pub fn random(&self, buf: &mut [u8]) -> Result<()> {
        crate::datetime::random_bytes(buf)
    }

    /// The transaction's start (`now()`), as µs since 2000-01-01 UTC.
    pub fn now(&self) -> Result<i64> {
        crate::datetime::now()
    }

    /// The time now (`clock_timestamp()`), as µs since 2000-01-01 UTC.
    pub fn clock(&self) -> Result<i64> {
        crate::datetime::clock()
    }
}

/// Unless the statement's role is a superuser, `42501` (`what` needs
/// one): for functions that administer the server.
pub fn require_superuser(what: &str) -> Result<()> {
    crate::access::require_superuser(what)
}

/// Whether a function's result depends only on its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Volatility {
    /// The same arguments give the same result, always: a mapping that
    /// defines an ordering or an index may use it.
    Immutable,
    /// The same within a statement (`now()`, catalog lookups).
    Stable,
    /// Anything (`gen_random_uuid()`, `clock_timestamp()`).
    Volatile,
}

impl Volatility {
    /// Its SQL word.
    pub fn word(self) -> &'static str {
        match self {
            Volatility::Immutable => "immutable",
            Volatility::Stable => "stable",
            Volatility::Volatile => "volatile",
        }
    }
}

/// A scalar function.
pub trait ScalarFunction: Send + Sync {
    /// The name `EXPLAIN` shows.
    fn name(&self) -> &str;

    /// The argument counts accepted.
    fn arity(&self) -> RangeInclusive<usize>;

    /// Types a call, from what is known of its arguments; an error refuses
    /// the call at bind time.
    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature>;

    /// Whether a `NULL` argument makes the result `NULL` without a call
    /// (the default); `false` if the function handles `NULL`s itself.
    fn strict(&self) -> bool {
        true
    }

    /// How its result may vary (the default, `Volatile`, assumes the
    /// worst).
    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    /// Whether workers may call it, each on its own rows (PostgreSQL's
    /// `PARALLEL SAFE`): by default, unless it is volatile.  A volatile
    /// function whose calls do not depend on one another — a draw from a
    /// per-thread generator — says so here, and its scans run on every
    /// CPU.
    fn parallel_safe(&self) -> bool {
        self.volatility() != Volatility::Volatile
    }

    /// A multi-valued index part's ([`crate::multikey::Each`]): itself.
    /// By default none.
    fn as_each(&self) -> Option<&crate::multikey::Each> {
        None
    }

    /// For a function of two arguments that can be true only when its
    /// first lies in a range computed from its second (`inet <<= cidr`):
    /// two functions of the second giving that range's bounds, inclusive,
    /// in the first's type and order.  The binder adds `first >= low(second)
    /// AND first <= high(second)` beside the call, which an index on the
    /// first can scan.  The default: none.
    fn implied_range(&self) -> Option<(Arc<dyn ScalarFunction>, Arc<dyn ScalarFunction>)> {
        None
    }

    /// For a function whose value means something only on the rows of a
    /// condition (`text_score`: BM25, of the rows `body @@ q` holds for):
    /// that condition over its arguments `args`.  A hybrid ranking takes
    /// its rows from there (PLAN.md §M14.21 T7).  By default none.
    fn found(&self, args: &[crate::expr::Expr]) -> Option<crate::expr::Expr> {
        let _ = args;
        None
    }

    /// The call computing the same value as this one of `args` (bound and
    /// converted as its signature says) more cheaply — on every row, the
    /// same value, `NULL` where this one gives `NULL`.  pg-compat's
    /// `to_tsvector(cfg, col) @@ to_tsquery(cfg, q)` is `col @@ q'` by the
    /// analyzer `cfg`, which a text index serves (PLAN.md §M14.21 T8).
    /// The binder binds the call it gives in this one's place.  By default
    /// none.
    fn rewrite(&self, args: &[crate::expr::Expr]) -> Option<crate::expr::Expr> {
        let _ = args;
        None
    }

    /// For a function of an operator's condition (`highlight(body @@ q)`,
    /// PLAN.md §M14.21 T6): the operator.  Where its first argument is
    /// that operator's call, the binder binds the call
    /// [`bind_condition`](Self::bind_condition) gives in its place.  By
    /// default none.
    fn of_condition(&self) -> Option<&str> {
        None
    }

    /// The call in place of this one of an operator's condition
    /// ([`of_condition`](Self::of_condition)): given the operator's
    /// operands — typed as its signature converted them — and this call's
    /// other arguments, the function to call and its arguments.
    #[allow(clippy::type_complexity)]
    fn bind_condition(
        &self,
        operands: &[(crate::expr::Expr, Option<DataType>)],
        rest: &[(crate::expr::Expr, Option<DataType>)],
    ) -> Result<(
        Arc<dyn ScalarFunction>,
        Vec<(crate::expr::Expr, Option<DataType>)>,
    )> {
        let _ = (operands, rest);
        Err(Error::internal("a function of no condition"))
    }

    /// The stored routine it calls ([`crate::routines`]), if it does.
    fn routine(&self) -> Option<&crate::routines::Routine> {
        None
    }

    /// The names and the types of the fields of the record it makes, where
    /// they are known (a table's whole row).
    fn fields(&self) -> Option<Arc<Vec<crate::composites::Attribute>>> {
        None
    }

    /// Whether `other` is this function: by name, which a registry has
    /// once (stored routines share theirs).
    fn same(&self, other: &dyn ScalarFunction) -> bool {
        other.routine().is_none() && self.name() == other.name()
    }

    /// Computes the value.
    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value>;

    /// A batch kernel (the vectorized executor, PLAN.md §M14.20): the
    /// values for the rows `sel` of argument vectors of `len` positions —
    /// those [`call`](Self::call) gives, `NULL`s and errors included (the
    /// kernel handles `NULL` arguments itself, strict or not).  `None`: no
    /// kernel for these arguments, and `call` is made a row at a time (the
    /// default).
    fn call_batch(
        &self,
        cx: &CallContext<'_>,
        args: &[&Vector],
        len: usize,
        sel: &Sel,
    ) -> Option<Result<Vector>> {
        let _ = (cx, args, len, sel);
        None
    }
}

/// A registered function, as a bound expression holds it.  Two are equal
/// when their names are (a registry has one function per name).
#[derive(Clone)]
pub struct FnRef(Arc<dyn ScalarFunction>);

impl FnRef {
    /// A reference to `f`.
    pub fn new(f: Arc<dyn ScalarFunction>) -> Self {
        Self(f)
    }
}

impl std::ops::Deref for FnRef {
    type Target = dyn ScalarFunction;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl PartialEq for FnRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.same(&*other.0)
    }
}

impl fmt::Debug for FnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name())
    }
}

/// The common type of arguments, as the binder unifies [`Arg::Common`]
/// ones: string literals take the others' type, or `text` if all are.
pub fn common_type(args: &[ArgInfo]) -> Result<Option<DataType>> {
    let mut ty = None;
    for a in args.iter().filter(|a| !a.text_literal) {
        ty = crate::binder::unify(ty, a.ty)?;
    }
    if ty.is_none() && args.iter().any(|a| a.text_literal) {
        ty = Some(DataType::Text);
    }
    Ok(ty)
}

/// An aggregate function.  The engine groups rows, skips rows whose first
/// argument is `NULL` (unless [`Aggregate::keeps_nulls`]), applies
/// `DISTINCT` and `ORDER BY` inside the call, and feeds each group's rows
/// to a fresh [`Accumulator`].
pub trait Aggregate: Send + Sync {
    /// Its name.
    fn name(&self) -> &str;

    /// The argument counts accepted.
    fn arity(&self) -> RangeInclusive<usize>;

    /// Whether `name(*)` is accepted (fed with no arguments).
    fn accepts_star(&self) -> bool {
        false
    }

    /// Whether rows whose first argument is `NULL` are fed too.
    fn keeps_nulls(&self) -> bool {
        false
    }

    /// Whether it never fails, whatever rows of its argument types it is
    /// fed (`count`, `min`, `max`; not a sum, which can overflow): a
    /// capability — the optimizer may then aggregate rows a join would
    /// drop before it does (eager aggregation, PLAN.md §M14.20 V13).
    fn infallible(&self) -> bool {
        false
    }

    /// Whether its result is the same whatever the order its rows come in
    /// (`count`, `sum`, `min`; not `array_agg`): a capability — a
    /// `DISTINCT` call may then be fed its values grouped first, the
    /// other aggregates beside it combining partial states (PLAN.md
    /// §M14.20 W6).
    fn order_free(&self) -> bool {
        false
    }

    /// Whether it is an **ordered-set** aggregate, called `name(direct
    /// arguments) WITHIN GROUP (ORDER BY x)` (`percentile_cont`, `mode`):
    /// the binder then gives it the arguments `[x, direct…, descending]`,
    /// the last a `boolean` constant, and refuses `WITHIN GROUP` on any
    /// other aggregate and a call of this one without it.
    fn ordered_set(&self) -> bool {
        false
    }

    /// Checks an ordered-set call's direct arguments known when it is
    /// bound (`None`: not a constant), as its result would — so a bad
    /// constant is an error even over no rows (PostgreSQL's final
    /// functions check them first).  By default nothing.
    fn check_direct(&self, direct: &[Option<Value>]) -> Result<()> {
        let _ = direct;
        Ok(())
    }

    /// Types a call (as [`ScalarFunction::resolve`]; [`Returns::Constant`]
    /// is not allowed).
    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature>;

    /// A fresh state, for one group.
    fn start(&self) -> Box<dyn Accumulator>;

    /// The states of many groups, fed a batch at a time by the vectorized
    /// executor (PLAN.md §M14.20): a capability — an aggregate without it
    /// is fed through [`start`](Self::start)'s accumulators, a row at a
    /// time, with the same result.
    fn grouped(&self) -> Option<Box<dyn GroupAccumulator>> {
        None
    }
}

/// The states of an aggregate's groups ([`Aggregate::grouped`]).  Groups
/// are numbered from 0, in the order they were first seen.
pub trait GroupAccumulator {
    /// Makes room for `groups` groups (never fewer than before).
    fn resize(&mut self, groups: usize);

    /// About the bytes a group's state takes: what a grouping counts
    /// against `work_mem` for it.  By default a guess.
    fn group_bytes(&self) -> usize {
        96
    }

    /// Feeds, for each `i`, row `rows[i]` of the batch's argument vectors
    /// to group `groups[i]`, in that order (rows whose first argument is
    /// `NULL` already left out unless the aggregate keeps them).
    fn update(
        &mut self,
        rows: &[u32],
        groups: &[u32],
        args: &[&crate::vector::Vector],
    ) -> Result<()>;

    /// Feeds rows `0..len` all to group `group` (a grand total over a whole
    /// batch), leaving out those whose first argument is `NULL` when
    /// `skip_nulls`.  By default through [`update`](Self::update).
    fn update_all(
        &mut self,
        len: usize,
        group: u32,
        skip_nulls: bool,
        args: &[&crate::vector::Vector],
    ) -> Result<()> {
        let rows = all_rows(len, skip_nulls, args);
        self.update(&rows, &vec![group; rows.len()], args)
    }

    /// Whether [`partial`](Self::partial) and [`combine`](Self::combine)
    /// work: what aggregating in parallel needs (PLAN.md §M14.20).
    fn combinable(&self) -> bool {
        false
    }

    /// Group `group`'s state as one value, to be
    /// [`combine`](Self::combine)d into another accumulator of the same
    /// aggregate.
    fn partial(&mut self, group: usize) -> Result<Value> {
        let _ = group;
        Err(crate::error::Error::internal(
            "an aggregate that cannot be combined",
        ))
    }

    /// Adds a [`partial`](Self::partial) state to group `group`, as if its
    /// rows had come after the group's.
    fn combine(&mut self, group: usize, partial: Value) -> Result<()> {
        let _ = (group, partial);
        Err(crate::error::Error::internal(
            "an aggregate that cannot be combined",
        ))
    }

    /// Group `group`'s result, after its last row.
    fn finish(&mut self, group: usize) -> Result<Value>;

    /// Whether [`finish`](Self::finish) leaves the group's state as it
    /// was, so the group can take more rows and be finished again — a
    /// window frame growing from its partition's start reads its result at
    /// each row from one state (PostgreSQL's read-only final functions).
    /// By default no: the window then finishes a copy
    /// ([`partial`](Self::partial) combined into a fresh group).
    fn finish_keeps_state(&self) -> bool {
        false
    }
}

/// Rows `0..len`, without those whose first argument is `NULL` when
/// `skip_nulls` ([`GroupAccumulator::update_all`]).
pub fn all_rows(len: usize, skip_nulls: bool, args: &[&crate::vector::Vector]) -> Vec<u32> {
    match args.first() {
        Some(a) if skip_nulls => (0..len as u32)
            .filter(|&r| !a.is_null(r as usize))
            .collect(),
        _ => (0..len as u32).collect(),
    }
}

/// One group's state of an aggregate.
pub trait Accumulator {
    /// Takes one row's arguments.
    fn add(&mut self, args: &[Value]) -> Result<()>;

    /// The result, after the last row (or none).
    fn finish(&mut self) -> Result<Value>;
}

/// A registered aggregate, as a plan holds it.  Equal when names are.
#[derive(Clone)]
pub struct AggRef(Arc<dyn Aggregate>);

impl AggRef {
    /// A reference to `a`.
    pub fn new(a: Arc<dyn Aggregate>) -> Self {
        Self(a)
    }

    /// Whether both refer to the same aggregate (not only one so named).
    pub fn same(&self, other: &AggRef) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::ops::Deref for AggRef {
    type Target = dyn Aggregate;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl PartialEq for AggRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.name() == other.0.name()
    }
}

impl fmt::Debug for AggRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name())
    }
}

/// How a table function call is typed: per argument, and its columns (a
/// single column is named after the function, or its alias).
#[derive(Clone, Debug, PartialEq)]
pub struct TableSignature {
    /// One per argument.
    pub args: Vec<Arg>,
    /// The output columns: name and type.
    pub columns: Vec<(String, Option<DataType>)>,
}

/// A function in `FROM`: `generate_series(1, 10)`, `unnest(array)`.
pub trait TableFunction: Send + Sync {
    /// Its name.
    fn name(&self) -> &str;

    /// The argument counts accepted.
    fn arity(&self) -> RangeInclusive<usize>;

    /// Types a call.
    fn resolve(&self, args: &[ArgInfo]) -> Result<TableSignature>;

    /// Its rows, for these argument values.
    fn rows(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Vec<Row>>;

    /// Its rows as they are read, so a large result need not fit in
    /// memory.  By default [`rows`](Self::rows)'s.
    fn stream(
        &self,
        cx: &CallContext<'_>,
        args: &[Value],
    ) -> Result<Box<dyn Iterator<Item = Result<Row>>>> {
        Ok(Box::new(self.rows(cx, args)?.into_iter().map(Ok)))
    }

    /// Whether its rows may be made on any thread, a call on each — a
    /// function of its arguments alone (`generate_series`,
    /// `json_path_query`): then a lateral call of it, a left row at a
    /// time, runs on every CPU with the scan below it.  By default not.
    fn parallel_safe(&self) -> bool {
        false
    }
}

/// A registered table function, as a plan holds it.  Equal when names are.
#[derive(Clone)]
pub struct TableFnRef(Arc<dyn TableFunction>);

impl TableFnRef {
    /// A reference to `f`.
    pub fn new(f: Arc<dyn TableFunction>) -> Self {
        Self(f)
    }
}

impl std::ops::Deref for TableFnRef {
    type Target = dyn TableFunction;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl PartialEq for TableFnRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.name() == other.0.name()
    }
}

impl fmt::Debug for TableFnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name())
    }
}

/// A read-only table computed when it is scanned: `nc_catalog.tables`,
/// `pg_catalog.pg_class`, …
pub trait CatalogView: Send + Sync {
    /// Its schema (registered with [`Registry::add_schema`]).
    fn schema(&self) -> &str;

    /// Its name.
    fn name(&self) -> &str;

    /// Its columns.
    fn columns(&self) -> Vec<(String, DataType)>;

    /// Its rows, now.
    fn rows(&self, cx: &CallContext<'_>) -> Result<Vec<Row>>;
}

/// A registered view, as a plan holds it.  Equal when schema and name are.
#[derive(Clone)]
pub struct ViewRef(Arc<dyn CatalogView>);

impl std::ops::Deref for ViewRef {
    type Target = dyn CatalogView;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl PartialEq for ViewRef {
    fn eq(&self, other: &Self) -> bool {
        (self.0.schema(), self.0.name()) == (other.0.schema(), other.0.name())
    }
}

impl fmt::Debug for ViewRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.0.schema(), self.0.name())
    }
}

/// A schema: a namespace of catalog views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// Its name.
    pub name: String,
    /// What it holds.
    pub description: String,
    /// Whether unqualified names find its views (after the user's tables),
    /// as PostgreSQL's `pg_catalog`.
    pub searched: bool,
}

/// Everything a session can use: functions, schemas and catalog views, by
/// name, from the modules added.
#[derive(Clone, Default)]
pub struct Registry {
    modules: Vec<String>,
    functions: HashMap<String, FnRef>,
    aggregates: HashMap<String, AggRef>,
    table_functions: HashMap<String, TableFnRef>,
    schemas: Vec<Schema>,
    views: Vec<ViewRef>,
    /// Types by name and alias.
    types: HashMap<String, DataType>,
    /// Every type, in registration order, with the module that registered
    /// it.
    type_list: Vec<(DataType, String)>,
    /// Operators outside the grammar's own, by symbol and operand types.
    operators: HashMap<(String, DataType, DataType), FnRef>,
    /// The module whose `register` is running.
    registering: String,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("modules", &self.modules)
            .finish_non_exhaustive()
    }
}

fn duplicate(what: &str, name: &str) -> Error {
    Error::duplicate_object(format!("{what} \"{name}\" is already registered"))
}

impl Registry {
    /// A registry with nothing in it — not even the built-ins.
    pub fn empty() -> Self {
        Self::default()
    }

    /// The built-in module alone: every built-in function, `public` and
    /// `nc_catalog`.
    pub fn builtin() -> Self {
        let mut r = Self::empty();
        r.add(&crate::builtin::Builtin)
            .expect("the built-in module registers");
        r
    }

    /// [`Registry::builtin`], built once and shared.
    pub fn shared_builtin() -> Arc<Registry> {
        static R: OnceLock<Arc<Registry>> = OnceLock::new();
        R.get_or_init(|| Arc::new(Registry::builtin())).clone()
    }

    /// Adds a module.  Fails if one of that name, or anything it registers,
    /// is already there; the registry is then unchanged.
    pub fn add(&mut self, module: &dyn Module) -> Result<()> {
        if self.modules.iter().any(|m| m == module.name()) {
            return Err(duplicate("module", module.name()));
        }
        let mut next = self.clone();
        next.registering = module.name().to_string();
        module.register(&mut next)?;
        next.registering.clear();
        next.modules.push(module.name().to_string());
        *self = next;
        Ok(())
    }

    /// The modules added, in order.
    pub fn modules(&self) -> &[String] {
        &self.modules
    }

    /// Whether a scalar function or aggregate is called `name` (they share
    /// one namespace: a call does not say which it is).
    fn callable(&self, name: &str) -> bool {
        self.functions.contains_key(name) || self.aggregates.contains_key(name)
    }

    /// Registers `f` under each of `names`.
    pub fn add_function(&mut self, names: &[&str], f: Arc<dyn ScalarFunction>) -> Result<()> {
        if let Some(n) = names.iter().find(|n| self.callable(n)) {
            return Err(duplicate("function", n));
        }
        let f = FnRef(f);
        for n in names {
            self.functions.insert((*n).to_string(), f.clone());
        }
        Ok(())
    }

    /// The function called `name`.
    pub fn function(&self, name: &str) -> Option<&FnRef> {
        self.functions.get(name)
    }

    /// Registers aggregate `a` under each of `names`.
    pub fn add_aggregate(&mut self, names: &[&str], a: Arc<dyn Aggregate>) -> Result<()> {
        if let Some(n) = names.iter().find(|n| self.callable(n)) {
            return Err(duplicate("function", n));
        }
        let a = AggRef(a);
        for n in names {
            self.aggregates.insert((*n).to_string(), a.clone());
        }
        Ok(())
    }

    /// Adds a table storage (PLAN.md §M14.20): tables then name it in
    /// `CREATE TABLE … WITH (storage = name)`.  Storages are kept for the
    /// process (tables of every database may use them).
    pub fn add_storage(&mut self, s: Arc<dyn crate::storage::TableStorage>) -> Result<()> {
        crate::storage::register(s)
    }

    /// Adds a connector (PLAN.md §M24): servers then name it in `CREATE
    /// SERVER … FOREIGN DATA WRAPPER name`, files are read by it by
    /// `read_<name>(…)` or their extension.  Kept for the process.
    pub fn add_connector(&mut self, c: Arc<dyn crate::foreign::Connector>) -> Result<()> {
        crate::foreign::register(c)
    }

    /// Adds an index access method (PLAN.md §M14.12 V4b): indexes then
    /// name it in `CREATE INDEX … USING name`.  Methods are kept for the
    /// process, as storages.
    pub fn add_index_method(&mut self, m: Arc<dyn crate::index_method::IndexMethod>) -> Result<()> {
        crate::index_method::register(m)
    }

    /// Adds a text analyzer (PLAN.md §M14.21): text indexes and search
    /// functions then name it.  Analyzers are kept for the process, as
    /// index methods are.
    pub fn add_analyzer(&mut self, a: Arc<dyn crate::text::Analyzer>) -> Result<()> {
        crate::text::add(a);
        Ok(())
    }

    /// Adds an embedding model provider (PLAN.md §M14.22): models then
    /// name it in `CREATE MODEL … USING name`.  Providers are kept for
    /// the process, as analyzers are.
    pub fn add_model_provider(&mut self, p: Arc<dyn crate::models::ModelProvider>) -> Result<()> {
        crate::models::register(p)
    }

    /// The aggregate called `name`.
    pub fn aggregate(&self, name: &str) -> Option<&AggRef> {
        self.aggregates.get(name)
    }

    /// Registers table function `f`.
    pub fn add_table_function(&mut self, f: Arc<dyn TableFunction>) -> Result<()> {
        if self.table_functions.contains_key(f.name()) {
            return Err(duplicate("table function", f.name()));
        }
        self.table_functions
            .insert(f.name().to_string(), TableFnRef(f));
        Ok(())
    }

    /// The table function called `name`.
    pub fn table_function(&self, name: &str) -> Option<&TableFnRef> {
        self.table_functions.get(name)
    }

    /// Whether something callable has this name.
    pub fn has_function(&self, name: &str) -> bool {
        self.functions.contains_key(name)
            || self.aggregates.contains_key(name)
            || self.table_functions.contains_key(name)
    }

    /// Every function name, sorted.
    pub fn function_names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.functions.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    /// Every aggregate name, sorted.
    pub fn aggregate_names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.aggregates.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    /// Registers a schema.
    pub fn add_schema(&mut self, name: &str, description: &str, searched: bool) -> Result<()> {
        if self.schema(name).is_some() {
            return Err(duplicate("schema", name));
        }
        self.schemas.push(Schema {
            name: name.into(),
            description: description.into(),
            searched,
        });
        Ok(())
    }

    /// The schema `name`.
    pub fn schema(&self, name: &str) -> Option<&Schema> {
        self.schemas.iter().find(|s| s.name == name)
    }

    /// Every schema, in registration order.
    pub fn schemas(&self) -> &[Schema] {
        &self.schemas
    }

    /// Registers a view; its schema must be registered.
    pub fn add_view(&mut self, v: Arc<dyn CatalogView>) -> Result<()> {
        if self.schema(v.schema()).is_none() {
            return Err(Error::invalid_schema(format!(
                "schema \"{}\" is not registered",
                v.schema()
            )));
        }
        if self.view(Some(v.schema()), v.name()).is_some() {
            return Err(duplicate("view", &format!("{}.{}", v.schema(), v.name())));
        }
        self.views.push(ViewRef(v));
        Ok(())
    }

    /// The view `schema.name`; without a schema, the first one in a
    /// searched schema.
    pub fn view(&self, schema: Option<&str>, name: &str) -> Option<&ViewRef> {
        match schema {
            Some(s) => self
                .views
                .iter()
                .find(|v| v.schema() == s && v.name() == name),
            None => self.schemas.iter().filter(|s| s.searched).find_map(|s| {
                self.views
                    .iter()
                    .find(|v| v.schema() == s.name && v.name() == name)
            }),
        }
    }

    /// Every view, in registration order.
    pub fn views(&self) -> &[ViewRef] {
        &self.views
    }

    /// Registers a type under its name and aliases.
    pub fn add_type(&mut self, t: Arc<dyn Type>) -> Result<()> {
        let names: Vec<String> = std::iter::once(t.name())
            .chain(t.aliases().iter().copied())
            .map(str::to_string)
            .collect();
        if let Some(n) = names.iter().find(|n| self.types.contains_key(*n)) {
            return Err(duplicate("type", n));
        }
        let r = intern(t)?;
        lawful(r.imp())?;
        self.add_type_as(&names, DataType::Ext(r));
        Ok(())
    }

    /// Registers a built-in type (its values are native variants).
    pub(crate) fn add_builtin_type(&mut self, names: &[&str], ty: DataType) {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        self.add_type_as(&names, ty);
    }

    fn add_type_as(&mut self, names: &[String], ty: DataType) {
        for n in names {
            self.types.insert(n.clone(), ty);
        }
        self.type_list.push((ty, self.registering.clone()));
    }

    /// Registers operator `symbol` for operands of types `left` and
    /// `right`, computed by `f` (called with the two operands).  The
    /// grammar's own operators (`+`, `=`, `||`, …) are not taken.
    pub fn add_operator(
        &mut self,
        symbol: &str,
        left: DataType,
        right: DataType,
        f: Arc<dyn ScalarFunction>,
    ) -> Result<()> {
        if !is_user_operator(symbol) {
            return Err(Error::invalid_parameter(format!(
                "{symbol} is not an operator a module can bring (the grammar has its own)"
            )));
        }
        let key = (symbol.to_string(), left, right);
        if self.operators.contains_key(&key) {
            return Err(duplicate("operator", symbol));
        }
        self.operators.insert(key, FnRef(f));
        Ok(())
    }

    /// The operator `symbol` for these operand types.
    pub fn operator(&self, symbol: &str, left: DataType, right: DataType) -> Option<&FnRef> {
        self.operators.get(&(symbol.to_string(), left, right))
    }

    /// The type an untyped right operand of `symbol` takes after a `left`
    /// one, when `left`'s operators of that symbol all take another type
    /// on their right: `text` if one does, else the only one.  `None`
    /// when one takes `left` itself, or none is registered.
    pub fn operand_for(&self, symbol: &str, left: DataType) -> Option<DataType> {
        let rights: Vec<DataType> = self
            .operators
            .keys()
            .filter(|(s, l, _)| s == symbol && *l == left)
            .map(|(_, _, r)| *r)
            .collect();
        if rights.is_empty() || rights.contains(&left) {
            return None;
        }
        if rights.contains(&DataType::Text) {
            return Some(DataType::Text);
        }
        (rights.len() == 1).then(|| rights[0])
    }

    /// Every registered operator: symbol, operand types, function.
    pub fn operators(&self) -> Vec<(&str, DataType, DataType, &FnRef)> {
        let mut v: Vec<_> = self
            .operators
            .iter()
            .map(|((s, l, r), f)| (s.as_str(), *l, *r, f))
            .collect();
        v.sort_by(|a, b| (a.0, a.1.name(), a.2.name()).cmp(&(b.0, b.1.name(), b.2.name())));
        v
    }

    /// Makes `name` another name for type `ty` (pg-compat's `int4`, `oid`).
    pub fn add_alias(&mut self, name: &str, ty: DataType) -> Result<()> {
        if self.types.contains_key(name) {
            return Err(duplicate("type", name));
        }
        self.types.insert(name.to_string(), ty);
        Ok(())
    }

    /// The type a name (or alias) means.
    pub fn type_named(&self, name: &str) -> Option<DataType> {
        self.types.get(name).copied()
    }

    /// Every type, in registration order, with the module that registered
    /// it.
    pub fn types(&self) -> &[(DataType, String)] {
        &self.type_list
    }

    /// Every name the registry knows `ty` by, sorted.
    pub fn type_aliases(&self, ty: DataType) -> Vec<String> {
        let mut v: Vec<String> = self
            .types
            .iter()
            .filter(|(_, t)| **t == ty)
            .map(|(n, _)| n.clone())
            .collect();
        v.sort();
        v
    }
}

// ------------------------------------------------------------------ types

/// A type: its names, its text form and its abilities (PLAN.md §M14.19,
/// "Type capabilities").  Every type is one — the built-in ones too, whose
/// values are native [`Value`] variants; a registered type's values are
/// [`Value::Ext`]: the type and the value's **canonical** bytes.
///
/// Each ability is its own interface, and a type has it or not; the
/// engine asks before it relies on one, and refuses at bind or DDL time
/// — naming the ability — what a type cannot do.
pub trait Type: std::any::Any + Send + Sync {
    /// Its name, unique (`uuid`): what SQL and the catalog call it.
    fn name(&self) -> &str;

    /// Other names SQL accepts for it.
    fn aliases(&self) -> &[&str] {
        &[]
    }

    /// Its category, for `nc_catalog.types` (`number`, `text`, …).
    fn category(&self) -> &str {
        "other"
    }

    /// A value from its text form (literals, casts from `text`, the text
    /// wire format).  A registered type returns [`Value::ext`].
    fn input(&self, text: &str) -> Result<Value>;

    /// A value's text form.  `input(output(v))` is `v` (a law).
    fn output(&self, v: &Value) -> String;

    /// `=`, `<>`, `IN`, `DISTINCT`, `GROUP BY`, set operations, `UNIQUE`.
    fn equality(&self) -> Option<&dyn Equality> {
        None
    }

    /// Hashing consistent with equality: hash joins and hash aggregation.
    fn hashing(&self) -> Option<&dyn Hashing> {
        None
    }

    /// A total order: `<` …, `ORDER BY`, `min` / `max`, range predicates.
    fn ordering(&self) -> Option<&dyn TotalOrder> {
        None
    }

    /// An order-preserving key encoding: primary keys, indexes, index
    /// range scans.
    fn key_encoding(&self) -> Option<&dyn KeyEncoding> {
        None
    }

    /// A distance (`ORDER BY a <-> b`).
    fn distance(&self) -> Option<&dyn Distance> {
        None
    }

    /// Arithmetic between two of its values (`+`, `-`, `*`, `||`): a
    /// vector's, component-wise.
    fn arithmetic(&self) -> Option<&dyn Arithmetic> {
        None
    }

    /// Elements by position: `v[i]`, slices `v[lo:hi]` and `UPDATE …
    /// SET v[i] = x` (a vector's components).
    fn elements(&self) -> Option<&dyn Elements> {
        None
    }

    /// Accepts the modifier `n` of `name(n)` (`vector(3)`); by default
    /// the type takes none.
    fn modifier(&self, n: u32) -> Result<()> {
        let _ = n;
        Err(Error::syntax(format!(
            "type {} takes no modifier",
            self.name()
        )))
    }

    /// A value of the type made to fit the modifier `n` a column or a cast
    /// gave it (checked on every write).
    fn fit(&self, v: Value, n: u32) -> Result<Value> {
        let _ = n;
        Ok(v)
    }

    /// A cast of another type's value `v` into this one (`CAST(x AS t)`),
    /// beside text's; `None`: no such cast.
    fn cast_from(&self, v: &Value) -> Option<Result<Value>> {
        let _ = v;
        None
    }

    /// A cast of this type's value `v` into `to`, beside text's; `None`:
    /// no such cast.
    fn cast_to(&self, v: &Value, to: DataType) -> Option<Result<Value>> {
        let _ = (v, to);
        None
    }

    /// The aggregate `name` over values of this type, when the type has
    /// its own (`avg` of vectors: a centroid) — chosen over the
    /// registry's by the first argument's type.
    fn aggregate(&self, name: &str) -> Option<Arc<dyn Aggregate>> {
        let _ = name;
        None
    }

    /// The function `name` of a value of this type, when the type has its
    /// own (`lower` of a range: its lower bound) — chosen over the
    /// registry's by the first argument's type.
    fn function(&self, name: &str) -> Option<Arc<dyn ScalarFunction>> {
        let _ = name;
        None
    }

    /// Whether the nucleus protocol sends its values as text, columns of
    /// it described as text's: for a type clients have no value for.
    /// [`Type::wire_output`] then gives the text.
    fn travels_as_text(&self) -> bool {
        false
    }

    /// Its values' form on the nucleus protocol, when that is not their
    /// canonical bytes (`None`, the default): `json` travels as its text,
    /// which every language parses, where its binary form none does.
    fn wire_output(&self, v: &Value) -> Option<Vec<u8>> {
        let _ = v;
        None
    }

    /// A value from the form [`Type::wire_output`] gives, when that is not
    /// the canonical bytes — or from the canonical bytes, checked as the
    /// text form's input checks them, where going through the text costs
    /// (a vector's: formatted and parsed again, three quarters of a
    /// load's time).  `None` (the default): through the text form.
    fn wire_input(&self, bytes: &[u8]) -> Option<Result<Value>> {
        let _ = bytes;
        None
    }

    /// Whether its values stay in their row however long they are — read
    /// with it, by the KV's own overflow pages — rather than out of line
    /// past [`crate::large::THRESHOLD`] (PLAN.md §M14.26): for a type whose
    /// values are read whole with their row nearly always (a vector's: a
    /// search reads the rows it finds for their distance).  An update of
    /// another column rewrites them with the row.
    fn stored_with_row(&self) -> bool {
        false
    }

    /// The version of its stored form (rows record it per value).
    fn encoding_version(&self) -> u16 {
        1
    }

    /// A value's canonical bytes now, from the bytes an older encoding
    /// version stored: values are upgraded as they are read, and written
    /// in the current version (`ALTER TYPE t UPGRADE` rewrites them all).
    fn upgrade(&self, from: u16, bytes: &[u8]) -> Result<Vec<u8>> {
        let _ = bytes;
        Err(Error::feature(format!(
            "type {} cannot read its encoding version {from}",
            self.name()
        )))
    }

    /// Whether values upgraded from version `from` have other keys than
    /// before (their key encoding changed too): then the keys holding them
    /// are rewritten before anything uses them — by the first transaction
    /// that may write.
    fn upgrade_changes_keys(&self, from: u16) -> bool {
        let _ = from;
        false
    }

    /// Some of its values — edge cases first — on which registration
    /// checks the laws ([`crate::laws`]): a type that breaks one is not
    /// registered.  (The test kit checks many more, generated.)
    fn examples(&self) -> Vec<Value> {
        Vec::new()
    }
}

/// Equality.  A registered type's is on canonical bytes
/// ([`CanonicalBytes`]), which is what makes hashing agree with it.
pub trait Equality: Send + Sync {
    /// Whether `a` and `b` (non-`NULL`, of the type) are equal.
    fn equal(&self, a: &Value, b: &Value) -> Result<bool>;
}

/// Hashing, consistent with [`Equality`].
pub trait Hashing: Send + Sync {
    /// Feeds `v` to `state`.
    fn hash(&self, v: &Value, state: &mut dyn std::hash::Hasher);
}

/// A total order, consistent with [`Equality`].
pub trait TotalOrder: Send + Sync {
    /// Compares two non-`NULL` values of the type.
    fn compare(&self, a: &Value, b: &Value) -> Result<std::cmp::Ordering>;
}

/// An order-preserving, self-delimiting key encoding: bytewise order of the
/// encodings is the type's [`TotalOrder`].
pub trait KeyEncoding: Send + Sync {
    /// Appends `v`'s encoding to `out`.
    fn encode(&self, v: &Value, out: &mut Vec<u8>);

    /// The value at the start of `b` and the bytes it took.
    fn decode(&self, b: &[u8]) -> Result<(Value, usize)>;
}

/// Arithmetic between two values of a type ([`Type::arithmetic`]).
pub trait Arithmetic: Send + Sync {
    /// The operators it has, of `+`, `-`, `*` and `||`.
    fn operators(&self) -> &[&str];

    /// For `a op b` whose right side is not of the type (`json - text`):
    /// the type it is taken as, given what it is (`None`: untyped — a
    /// string literal, a parameter, `NULL`); `None` when the type has no
    /// such operator.  The default: none (both sides of the type).
    fn other_operand(&self, op: &str, b: Option<DataType>) -> Option<DataType> {
        let _ = (op, b);
        None
    }

    /// `a op b`, two non-`NULL` values of the type (or the right one of
    /// the type [`other_operand`](Self::other_operand) chose).
    fn apply(&self, op: &str, a: &Value, b: &Value) -> Result<Value>;
}

/// A value's elements by position ([`Type::elements`]).  SQL's
/// positions are 1-based; these are 0-based and in range — what is out
/// of range, `NULL` or empty the caller decides, the same for every type
/// (as for arrays).
pub trait Elements: Send + Sync {
    /// The type of an element.
    fn element_type(&self) -> DataType;

    /// How many elements a non-`NULL` value has.
    fn count(&self, v: &Value) -> Result<usize>;

    /// Element `i`.
    fn get(&self, v: &Value, i: usize) -> Result<Value>;

    /// Elements `from..to` as a value of the type (`from <= to`; an empty
    /// one is the type's to refuse).
    fn slice(&self, v: &Value, from: usize, to: usize) -> Result<Value>;

    /// `v` with element `i` replaced by `x` (of the element type, not
    /// `NULL` unless the type allows it).
    fn with(&self, v: &Value, i: usize, x: &Value) -> Result<Value>;
}

/// A distance.
pub trait Distance: Send + Sync {
    /// The operator SQL writes it with (`<->`).
    fn operator(&self) -> &str;

    /// The distance between two non-`NULL` values of the type.
    fn distance(&self, a: &Value, b: &Value) -> Result<f64>;
}

/// Equality and hashing on a registered type's canonical bytes — the only
/// equality such a type may have, since [`Value`]'s own comparison of
/// [`Value::Ext`] is on its bytes too.
pub struct CanonicalBytes;

impl Equality for CanonicalBytes {
    fn equal(&self, a: &Value, b: &Value) -> Result<bool> {
        Ok(a.ext_bytes() == b.ext_bytes())
    }
}

impl Hashing for CanonicalBytes {
    fn hash(&self, v: &Value, state: &mut dyn std::hash::Hasher) {
        state.write(v.ext_bytes().unwrap_or_default());
    }
}

/// A registered type, as a [`DataType::Ext`] or [`Value::Ext`] holds it:
/// interned once per name, so it is small and `Copy`.  Equal when the
/// names are.
#[derive(Clone, Copy)]
pub struct TypeRef(&'static TypeEntry);

/// An interned type.
pub struct TypeEntry {
    name: &'static str,
    id: u32,
    imp: Arc<dyn Type>,
    /// Itself as an array's element, its array's name and descriptor
    /// (made when first asked for).
    element: OnceLock<DataType>,
    array_name: OnceLock<String>,
    array: OnceLock<crate::builtin::ArrayOf>,
}

/// A registered type's stable id: the FNV-1a hash of its name — the same
/// in every process and database, so rows and keys can carry it (two names
/// with one id are refused at registration).
pub fn type_id_of(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

impl TypeRef {
    /// The type's name.
    pub fn name(self) -> &'static str {
        self.0.name
    }

    /// Its implementation.
    pub fn imp(self) -> &'static dyn Type {
        &*self.0.imp
    }

    /// Its stable id ([`type_id_of`] its name).
    pub fn id(self) -> u32 {
        self.0.id
    }

    /// The type as an array type holds its element's.
    pub(crate) fn as_element(self) -> &'static DataType {
        self.0.element.get_or_init(|| DataType::Ext(self))
    }

    /// Its array type's name (`json[]`).
    pub(crate) fn array_name(self) -> &'static str {
        self.0
            .array_name
            .get_or_init(|| format!("{}[]", self.0.name))
    }

    /// Its array type's descriptor.
    pub(crate) fn array_type(self) -> &'static dyn Type {
        self.0
            .array
            .get_or_init(|| crate::builtin::ArrayOf::new(self))
    }

    /// The interned type called `name`, if a registry has registered one
    /// in this process.
    pub fn named(name: &str) -> Option<TypeRef> {
        if let Some(t) = LAST_NAMED.get()
            && t.name() == name
        {
            return Some(t);
        }
        let t = interned().lock().unwrap_or_else(|e| e.into_inner());
        let found = t.by_name.get(name).copied();
        remember(&LAST_NAMED, found);
        found
    }

    /// The interned `name`, or a stand-in for a type this process has no
    /// implementation of (a database naming a module's type that is not
    /// linked in): it can be named, and every use of a value fails.
    pub fn named_or_missing(name: &str) -> TypeRef {
        Self::named(name).unwrap_or_else(|| {
            intern(Arc::new(Missing(name.to_string()))).expect("not yet interned")
        })
    }

    /// The interned type with stable id `id`, or a stand-in (named by the
    /// id) when this process has none.
    pub fn by_id(id: u32) -> TypeRef {
        if let Some(t) = LAST_BY_ID.get()
            && t.id() == id
        {
            return t;
        }
        let found = {
            let t = interned().lock().unwrap_or_else(|e| e.into_inner());
            t.by_id.get(&id).copied()
        };
        remember(&LAST_BY_ID, found);
        found.unwrap_or_else(|| Self::named_or_missing(&format!("type #{id:08x}")))
    }
}

// The type each thread last looked up, by name and by id: a column of
// values decodes one type a value, and the interning table's lock taken
// for each — by every worker of a parallel scan — was where a scan of
// vectors waited most (§M14.12 V2).  Only a real type is kept: a
// stand-in for a missing one may give way to the real one, a real one is
// never replaced.
thread_local! {
    static LAST_NAMED: std::cell::Cell<Option<TypeRef>> = const { std::cell::Cell::new(None) };
    static LAST_BY_ID: std::cell::Cell<Option<TypeRef>> = const { std::cell::Cell::new(None) };
}

fn remember(
    last: &'static std::thread::LocalKey<std::cell::Cell<Option<TypeRef>>>,
    t: Option<TypeRef>,
) {
    if let Some(t) = t
        && !is_missing(t)
    {
        last.set(Some(t));
    }
}

impl PartialEq for TypeRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.name == other.0.name
    }
}

impl Eq for TypeRef {}

impl std::hash::Hash for TypeRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.name.hash(state);
    }
}

impl fmt::Debug for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.name)
    }
}

/// Whether `symbol` is an operator outside the grammar's own: one the
/// lexer reads as a [`crate::lexer::Token::UserOp`].
pub fn is_user_operator(symbol: &str) -> bool {
    matches!(
        crate::lexer::tokenize(symbol).as_deref(),
        Ok([(crate::lexer::Token::UserOp(s), 0)]) if s == symbol
    )
}

/// A type's [`Distance`], as the function its operator calls.
pub struct DistanceFn {
    ty: DataType,
    name: String,
}

impl DistanceFn {
    /// The distance of `ty` (which must have one).
    pub fn of(ty: DataType) -> FnRef {
        let t = crate::builtin::type_of(ty);
        let op = t.distance().map_or("", |d| d.operator()).to_string();
        FnRef::new(Arc::new(DistanceFn {
            ty,
            name: format!("{op}({})", t.name()),
        }))
    }
}

impl ScalarFunction for DistanceFn {
    fn name(&self) -> &str {
        &self.name
    }
    fn arity(&self) -> RangeInclusive<usize> {
        2..=2
    }
    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![Arg::Untyped(self.ty); 2],
            Returns::Type(Some(DataType::Float)),
        ))
    }
    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }
    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let d = crate::builtin::type_of(self.ty)
            .distance()
            .ok_or_else(|| Error::internal("a distance without one"))?;
        Ok(Value::Float(d.distance(&args[0], &args[1])?))
    }
}

/// A registered type's modifier applied to a value ([`Type::fit`]), as a
/// cast to `type(n)` calls it.
pub struct FitFn {
    ty: DataType,
    n: u32,
    name: String,
}

impl FitFn {
    /// `ty`'s modifier `n`.
    pub fn of(ty: DataType, n: u32) -> FnRef {
        let t = crate::builtin::type_of(ty);
        FnRef::new(Arc::new(FitFn {
            ty,
            n,
            name: format!("{}({n})", t.name()),
        }))
    }
}

impl ScalarFunction for FitFn {
    fn name(&self) -> &str {
        &self.name
    }
    fn arity(&self) -> RangeInclusive<usize> {
        1..=1
    }
    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![Arg::Untyped(self.ty)],
            Returns::Type(Some(self.ty)),
        ))
    }
    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }
    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        crate::builtin::type_of(self.ty).fit(args[0].clone(), self.n)
    }
}

/// A type's [`Arithmetic`] operator, as the function it calls.
pub struct ArithmeticFn {
    ty: DataType,
    op: &'static str,
    /// The right side's type, when not `ty` ([`Arithmetic::other_operand`]).
    other: Option<DataType>,
    name: String,
}

impl ArithmeticFn {
    /// `op` (one of `+ - * ||`) of `ty` (which has it).
    pub fn of(ty: DataType, op: &'static str) -> FnRef {
        let t = crate::builtin::type_of(ty);
        FnRef::new(Arc::new(ArithmeticFn {
            ty,
            op,
            other: None,
            name: format!("{op}({})", t.name()),
        }))
    }

    /// `op` of `ty` with a right side of type `other`.
    pub fn mixed(ty: DataType, op: &'static str, other: DataType) -> FnRef {
        let t = crate::builtin::type_of(ty);
        FnRef::new(Arc::new(ArithmeticFn {
            ty,
            op,
            other: Some(other),
            name: format!(
                "{op}({},{})",
                t.name(),
                crate::builtin::type_of(other).name()
            ),
        }))
    }
}

impl ScalarFunction for ArithmeticFn {
    fn name(&self) -> &str {
        &self.name
    }
    fn arity(&self) -> RangeInclusive<usize> {
        2..=2
    }
    fn resolve(&self, _: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![
                Arg::Untyped(self.ty),
                Arg::Untyped(self.other.unwrap_or(self.ty)),
            ],
            Returns::Type(Some(self.ty)),
        ))
    }
    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }
    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        crate::builtin::type_of(self.ty)
            .arithmetic()
            .ok_or_else(|| Error::internal("arithmetic without it"))?
            .apply(self.op, &args[0], &args[1])
    }
}

/// Refuses a type whose examples break a law.
pub(crate) fn lawful(t: &dyn Type) -> Result<()> {
    let problems = crate::laws::check_values(t, &t.examples());
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::invalid_parameter(format!(
        "type {} breaks the laws its abilities promise: {}",
        t.name(),
        problems.join("; ")
    )))
}

/// Every interned type, by name and by id.
#[derive(Default)]
struct Interned {
    by_name: HashMap<String, TypeRef>,
    by_id: HashMap<u32, TypeRef>,
}

fn interned() -> &'static std::sync::Mutex<Interned> {
    static T: OnceLock<std::sync::Mutex<Interned>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Interns `t`: the same implementation under a name returns the same
/// [`TypeRef`]; another one under a taken name is refused.  A stand-in for
/// a missing type gives way to the real one.
fn intern(t: Arc<dyn Type>) -> Result<TypeRef> {
    let mut map = interned().lock().unwrap_or_else(|e| e.into_inner());
    let rust_type = |t: &dyn Type| (t as &dyn std::any::Any).type_id();
    let missing = std::any::TypeId::of::<Missing>();
    if let Some(r) = map.by_name.get(t.name()) {
        let existing = r.imp();
        if rust_type(existing) == rust_type(&*t) {
            return Ok(*r);
        }
        if rust_type(existing) != missing {
            return Err(duplicate("type", t.name()));
        }
    }
    let id = type_id_of(t.name());
    if let Some(other) = map.by_id.get(&id)
        && other.name() != t.name()
        && rust_type(other.imp()) != missing
    {
        return Err(Error::duplicate_object(format!(
            "type {} has the id of type {} (rename one)",
            t.name(),
            other.name()
        )));
    }
    let entry: &'static TypeEntry = Box::leak(Box::new(TypeEntry {
        name: Box::leak(t.name().to_string().into_boxed_str()),
        id,
        imp: t,
        element: OnceLock::new(),
        array_name: OnceLock::new(),
        array: OnceLock::new(),
    }));
    let r = TypeRef(entry);
    map.by_name.insert(entry.name.to_string(), r);
    if rust_type(r.imp()) != missing || !map.by_id.contains_key(&id) {
        map.by_id.insert(id, r);
    }
    Ok(r)
}

/// Whether `t` is the stand-in for a type this process has no
/// implementation of.
pub fn is_missing(t: TypeRef) -> bool {
    (t.imp() as &dyn std::any::Any).type_id() == std::any::TypeId::of::<Missing>()
}

/// The stand-in for a type a database names but this process lacks.
struct Missing(String);

impl Missing {
    fn error(&self) -> Error {
        Error::undefined_object(format!(
            "type {} is not available: no module registered it in this build",
            self.0
        ))
    }
}

impl Type for Missing {
    fn name(&self) -> &str {
        &self.0
    }
    fn input(&self, _: &str) -> Result<Value> {
        Err(self.error())
    }
    fn output(&self, v: &Value) -> String {
        let hex: String = v
            .ext_bytes()
            .unwrap_or_default()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("\\x{hex}")
    }
}
