// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Federation (PLAN.md §M24): tables whose rows live elsewhere — a file,
//! another database, an HTTP API — read where they are.
//!
//! A *connector* ([`Connector`], `Registry::add_connector`, principle 12)
//! knows one kind of source: `csv`, `parquet`, `postgres`, `nucleus`, ….
//! The catalog holds three objects for it, as SQL/MED (ISO/IEC 9075-9)
//! and PostgreSQL's foreign data wrappers name them:
//!
//! - a *server* — `CREATE SERVER s FOREIGN DATA WRAPPER postgres OPTIONS
//!   (host 'db', dbname 'sales')` — where a source is and of what kind;
//!   its owner's, used by whom they grant `USAGE ON SERVER s`;
//! - a *user mapping* — `CREATE USER MAPPING FOR r SERVER s OPTIONS (user
//!   'reporting', secret 'sales_pw')` — what a role logs in as there (a
//!   role's own, else `PUBLIC`'s); a credential only as a secret
//!   (§[`crate::secrets`]), never as an option's text;
//! - a *foreign table* — `CREATE FOREIGN TABLE t (…) SERVER s OPTIONS
//!   (table 'orders')` — a source's rows as a table, read like one
//!   (`SELECT` on it, its owner's to grant); its columns given, or asked
//!   of the source when it is made.
//!
//! A file is read without them, too: `FROM 'data/orders.csv'`,
//! `read_csv('…')`, `read_parquet('s3://…')` — the connector named by the
//! function or the file's extension.
//!
//! **What is sent.**  A statement's conditions on a foreign table's
//! columns are offered to its connector one conjunct at a time
//! ([`Connector::bid`]); it answers what it does with each: *exact*
//! (the rows it returns all match: the condition is not checked again),
//! *inexact* (it skips rows it can — a Parquet row group's statistics —
//! and the condition is checked again here) or nothing (checked here).  A
//! `LIMIT` is sent only when every condition was exact.  The bid is made
//! when the statement is planned, from the options alone: planning
//! touches no file and no network.  `EXPLAIN` shows what was sent.
//!
//! **What may be read.**  A server's or a file's locations
//! ([`Connector::locations`]) are checked against the database's
//! `external_roots` (directories) and `external_urls` (URL prefixes),
//! when the object is made and at every read: an administrator may read
//! any; anyone else only what is listed (`42501`).  A connector that
//! follows a redirect checks each target ([`Context::check_url`]).
//!
//! Records are in the catalog, `00 29`: servers `00 29 00 <name>`, user
//! mappings `00 29 01 <server> 00 <role>`, foreign tables `00 29 02
//! <name>`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use nucleus_kv::KvTxn;

use crate::access;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::ext::CallContext;
pub use crate::foreign_try::Attempt;
use crate::privileges::{self, Kind};
use crate::secrets::Revealed;
use crate::types::{DataType, Row, Value};
use crate::vector::{Sel, TimeKind, Vector};

pub use crate::models::Options;

const SERVERS: [u8; 3] = [0x00, 0x29, 0x00];
const MAPPINGS: [u8; 3] = [0x00, 0x29, 0x01];
const TABLES: [u8; 3] = [0x00, 0x29, 0x02];
/// A foreign table's statistics (`ANALYZE`), by its name.
const STATISTICS: [u8; 3] = [0x00, 0x29, 0x03];
/// Attached remote catalogs (`ATTACH SERVER s AS name`, §M24.5 Y8), by name.
const ATTACHED: [u8; 3] = [0x00, 0x29, 0x04];
const VERSION: u8 = 1;

/// The role a user mapping for everyone is made for.
pub const PUBLIC: &str = "public";

// ---------------------------------------------------------------------
// The connector contract
// ---------------------------------------------------------------------

/// A comparison a connector is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `=`.
    Eq,
    /// `<>`.
    Ne,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
}

impl Op {
    /// Its SQL.
    pub fn sql(self) -> &'static str {
        match self {
            Op::Eq => "=",
            Op::Ne => "<>",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
        }
    }

    /// Whether `ordering` (a value against the constant) satisfies it.
    pub fn holds(self, ordering: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::*;
        match self {
            Op::Eq => ordering == Equal,
            Op::Ne => ordering != Equal,
            Op::Lt => ordering == Less,
            Op::Le => ordering != Greater,
            Op::Gt => ordering == Greater,
            Op::Ge => ordering != Less,
        }
    }
}

/// One conjunct of a statement's condition on a foreign table, as a
/// connector is offered it: a column (its position among the table's
/// columns) against constants.
#[derive(Clone, Debug, PartialEq)]
pub enum Conjunct {
    /// `column op value` (never NULL).
    Compare {
        /// The column.
        column: usize,
        /// The comparison.
        op: Op,
        /// The constant, of the column's type.
        value: Value,
    },
    /// `column IS [NOT] NULL`.
    IsNull {
        /// The column.
        column: usize,
        /// `IS NOT NULL`.
        negated: bool,
    },
    /// `column IN (values)` (none NULL).
    In {
        /// The column.
        column: usize,
        /// The constants.
        values: Vec<Value>,
    },
    /// `column [I]LIKE pattern`.
    Like {
        /// The column.
        column: usize,
        /// The pattern (`%`, `_`, `\` escapes).
        pattern: String,
        /// `ILIKE`.
        case_insensitive: bool,
    },
    /// The column's value may be one of a join's keys (PLAN.md §M24.5
    /// Y9): too many to send as `IN`, sent as a Bloom filter — a row it
    /// keeps may still join nothing.  Made only for a join's keys, never
    /// of a statement's conditions; a connector that cannot test it bids
    /// `Support::No`.
    Bloom {
        /// The column.
        column: usize,
        /// The keys.
        filter: KeyFilter,
    },
}

impl Conjunct {
    /// It over column `column + by` (a joined table's columns after the
    /// other's).
    pub fn moved(&self, by: usize) -> Conjunct {
        let mut c = self.clone();
        match &mut c {
            Conjunct::Compare { column, .. }
            | Conjunct::IsNull { column, .. }
            | Conjunct::In { column, .. }
            | Conjunct::Like { column, .. }
            | Conjunct::Bloom { column, .. } => *column += by,
        }
        c
    }

    /// Its column.
    pub fn column(&self) -> usize {
        match self {
            Conjunct::Compare { column, .. }
            | Conjunct::IsNull { column, .. }
            | Conjunct::In { column, .. }
            | Conjunct::Like { column, .. }
            | Conjunct::Bloom { column, .. } => *column,
        }
    }

    /// It shown, its columns named by `names`.
    pub fn show(&self, names: &[String]) -> String {
        let n = |c: &usize| names.get(*c).cloned().unwrap_or_else(|| format!("#{c}"));
        match self {
            Conjunct::Compare { column, op, value } => {
                format!("{} {} {}", n(column), op.sql(), literal(value))
            }
            Conjunct::IsNull { column, negated } => format!(
                "{} IS {}NULL",
                n(column),
                if *negated { "NOT " } else { "" }
            ),
            Conjunct::In { column, values } => format!(
                "{} IN ({})",
                n(column),
                values.iter().map(literal).collect::<Vec<_>>().join(", ")
            ),
            Conjunct::Like {
                column,
                pattern,
                case_insensitive,
            } => format!(
                "{} {} {}",
                n(column),
                if *case_insensitive { "ILIKE" } else { "LIKE" },
                literal(&Value::Text(pattern.clone()))
            ),
            Conjunct::Bloom { column, filter } => format!(
                "{} IN bloom({} keys, {} bytes)",
                n(column),
                filter.keys(),
                filter.bytes().len()
            ),
        }
    }
}

fn literal(v: &Value) -> String {
    match v {
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Null => "NULL".into(),
        v => v.to_string(),
    }
}

/// What a connector does with a conjunct it is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// Every row it returns matches: not checked again.
    Exact,
    /// It skips rows it can; the rest are checked again.
    Inexact,
    /// Not sent: checked on the rows it returns.
    No,
}

/// What an ordering sorts on.
#[derive(Clone, Debug, PartialEq)]
pub enum OrderKey {
    /// A column's value.
    Column(usize),
    /// A column's distance to a constant, by a distance operator
    /// (`<->`, `<=>`, `<#>`, `<+>`: pgvector's and nucleus's alike).
    Distance {
        /// The column.
        column: usize,
        /// The operator.
        op: String,
        /// The constant.
        to: Value,
    },
}

/// One key of an ordering offered to a connector (`ORDER BY … LIMIT n`).
#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    /// What it sorts on.
    pub key: OrderKey,
    /// Descending.
    pub desc: bool,
    /// `NULL`s first.
    pub nulls_first: bool,
}

impl Order {
    /// Its column.
    pub fn column(&self) -> usize {
        match &self.key {
            OrderKey::Column(c) | OrderKey::Distance { column: c, .. } => *c,
        }
    }

    /// As EXPLAIN shows it.
    pub fn show(&self, names: &[String]) -> String {
        let n = |c: &usize| names.get(*c).cloned().unwrap_or_else(|| format!("#{c}"));
        let mut s = match &self.key {
            OrderKey::Column(c) => n(c),
            OrderKey::Distance { column, op, to } => format!("{} {op} {}", n(column), to.render()),
        };
        if self.desc {
            s.push_str(" DESC");
        }
        if self.nulls_first != self.desc {
            s.push_str(if self.nulls_first {
                " NULLS FIRST"
            } else {
                " NULLS LAST"
            });
        }
        s
    }
}

/// What a read asks of a connector.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    /// The columns read (positions, ascending); the others may be NULL in
    /// the rows returned.  `None`: every one.
    pub columns: Option<Vec<usize>>,
    /// The conjuncts sent, each one it bid [`Support::Exact`] or
    /// [`Support::Inexact`] for.
    pub conjuncts: Vec<Conjunct>,
    /// The most rows wanted (sent only when every condition was exact).
    pub limit: Option<u64>,
    /// The order wanted, with `limit` (a top-n the connector took: the
    /// first `limit` rows by it, in it).  Empty: any order.
    pub order: Vec<Order>,
    /// Groups and aggregates the connector took ([`Connector::aggregates`]):
    /// its rows are then the groups' (the conjuncts filter the table's
    /// rows before; the limit counts groups).
    pub aggregate: Option<Aggregation>,
    /// Another table of the server joined to this one
    /// ([`Connector::joins`]): the columns, conjuncts and order are then
    /// the joined rows'.
    pub join: Option<Join>,
    /// Rows chosen at random, each with this chance
    /// ([`Connector::sampling`]; `ANALYZE`'s).
    pub sample: Option<f64>,
}

/// An aggregate a connector may compute where the rows are (PLAN.md
/// §M24.5 Y4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggFunc {
    /// `count(*)`, `count(column)`.
    Count,
    /// `sum(column)`.
    Sum,
    /// `min(column)`.
    Min,
    /// `max(column)`.
    Max,
}

impl AggFunc {
    /// Its SQL name.
    pub fn sql(self) -> &'static str {
        match self {
            AggFunc::Count => "count",
            AggFunc::Sum => "sum",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
        }
    }
}

/// One aggregate of an [`Aggregation`]: its function over a column (a
/// position among the table's), or `count(*)`.
#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    /// The function.
    pub func: AggFunc,
    /// Its column; `None`: `count(*)`.
    pub column: Option<usize>,
}

/// `GROUP BY` and aggregates sent to a source: the rows it returns are
/// one a group (one in all without groups), each the group's columns'
/// values then each aggregate's, as PostgreSQL's `SELECT g…, agg… FROM t
/// WHERE … GROUP BY g…` gives them.
#[derive(Clone, Debug, PartialEq)]
pub struct Aggregation {
    /// The columns grouped by (positions among the table's).
    pub group: Vec<usize>,
    /// The aggregates.
    pub aggs: Vec<AggCall>,
}

/// A change sent to a source ([`Connector::modify`], PLAN.md §M24.5 Y4).
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// `INSERT`: rows of the values of `columns` (positions; the others
    /// the source's defaults).
    Insert {
        /// The columns given.
        columns: Vec<usize>,
        /// The rows, a value a column given, each of its column's type.
        rows: Vec<crate::types::Row>,
    },
    /// `UPDATE`: the rows matching every conjunct get these values.
    Update {
        /// Column and value, each of its column's type.
        set: Vec<(usize, Value)>,
        /// The rows changed (all when none).
        conjuncts: Vec<Conjunct>,
    },
    /// `DELETE` of the rows matching every conjunct (all when none).
    Delete {
        /// The rows deleted.
        conjuncts: Vec<Conjunct>,
    },
}

/// What `UPDATE` computes with ([`Computed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arith {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
}

impl Arith {
    /// The SQL operator.
    pub fn sql(self) -> &'static str {
        match self {
            Arith::Add => "+",
            Arith::Sub => "-",
            Arith::Mul => "*",
        }
    }
}

/// A column an `UPDATE` sets from the row as it was: `target = column`, or
/// `target = column + 1` (§M30).
#[derive(Clone, Debug, PartialEq)]
pub struct Computed {
    /// The column set.
    pub target: usize,
    /// The column read, of the same type.
    pub column: usize,
    /// What is done to it, with a value of that type, a whole number or a
    /// `numeric`; `None`: it is copied.
    pub then: Option<(Arith, Value)>,
}

/// What a [`Change`] asks beyond itself ([`Connector::modify_more`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct More {
    /// The columns an `UPDATE` computes, beside those its `set` gives
    /// values: all from the row as it was before any was set.
    pub computed: Vec<Computed>,
    /// `RETURNING`: the columns asked back of each row changed, as they
    /// are after it (a deleted row's as they were).
    pub returning: Option<Vec<usize>>,
}

/// A remote transaction a connector holds for the local one (PLAN.md
/// §M24.5 Y4, [`Context::transaction`]): its reads and writes share it —
/// one snapshot — and it ends with the local transaction, committed just
/// before it (as postgres_fdw's: without two-phase commit, a local commit
/// that then fails leaves the remote one done — `40003`), rolled back
/// with it, its savepoints the local ones'.
pub trait Remote: Send {
    /// What the connector reads and writes through (downcast by it).
    fn handle(&self) -> std::sync::Arc<dyn std::any::Any + Send + Sync>;
    /// Whether it changed anything there.
    fn wrote(&self) -> bool;
    /// Commits it.
    fn commit(&mut self) -> Result<()>;
    /// Rolls it back (errors ignored: it is gone either way).
    fn rollback(&mut self);
    /// Sets savepoint `name`.
    fn savepoint(&mut self, name: &str) -> Result<()>;
    /// Back to savepoint `name` (kept; later ones gone).
    fn rollback_to(&mut self, name: &str) -> Result<()>;
    /// Releases savepoint `name` (and later ones).
    fn release(&mut self, name: &str) -> Result<()>;
}

struct HeldRemote {
    key: String,
    /// How many local savepoints there were when it began.
    depth: usize,
    remote: Box<dyn Remote>,
}

/// The remote transactions of one local transaction ([`Remote`]); rolled
/// back when dropped unless committed.
#[derive(Default)]
pub struct Held {
    remotes: Vec<HeldRemote>,
    /// The snapshots of this server's other databases it reads.
    pub(crate) beside: Vec<crate::beside::Snapshot>,
    /// The transaction is a block, of statements to come.
    pub(crate) block: bool,
    /// Something was written where nothing undoes it.
    pub(crate) sent: bool,
    /// How this one was begun: those of the other databases are so.
    pub(crate) options: nucleus_kv::TxnOptions,
    /// The local savepoints now.
    depth: usize,
}

fn savepoint_name(n: usize) -> String {
    format!("nucleus_savepoint_{n}")
}

impl Held {
    /// Of a block's.
    pub(crate) fn of_a_block() -> Held {
        let mut held = Held::default();
        held.block = true;
        held
    }

    /// Of a transaction begun with `options`.
    pub(crate) fn of(options: nucleus_kv::TxnOptions) -> Held {
        let mut held = Held::default();
        held.options = nucleus_kv::TxnOptions {
            read_only: options.read_only || options.at.is_some(),
            at: None,
            ..options
        };
        held
    }

    /// Whether it wrote to a foreign table.
    pub(crate) fn wrote_remotely(&self) -> bool {
        self.remotes.iter().any(|r| r.remote.wrote())
    }

    /// Whether it wrote in another database.
    pub(crate) fn wrote_beside(&self) -> bool {
        self.beside.iter().any(crate::beside::Snapshot::wrote)
    }

    /// Whether the transaction reached no remote one.
    pub(crate) fn is_empty(&self) -> bool {
        self.remotes.is_empty() && self.beside.is_empty()
    }

    /// Commits each remote transaction (the first failure rolls back the
    /// rest and is the error); whether one of them wrote.
    pub(crate) fn commit(&mut self) -> Result<bool> {
        let mut wrote = false;
        // (One of them wrote, at most, and then nothing else did.)
        for s in std::mem::take(&mut self.beside) {
            wrote |= s.commit()?;
        }
        let mut failed = None;
        for mut r in std::mem::take(&mut self.remotes) {
            if failed.is_some() {
                r.remote.rollback();
                continue;
            }
            wrote |= r.remote.wrote();
            if let Err(e) = r.remote.commit() {
                failed = Some(e);
            }
        }
        failed.map_or(Ok(wrote), Err)
    }

    /// Commits `txn`, the transaction of `kv` itself, and what it did
    /// elsewhere: in several databases of this server, in all of them or
    /// in none ([`crate::together`]).  `channels`: what it sends in `kv`.
    pub(crate) fn commit_with(
        &mut self,
        kv: &std::sync::Arc<dyn nucleus_kv::Kv>,
        txn: Box<dyn nucleus_kv::KvTxn>,
        channels: &crate::notify::Channels,
    ) -> Result<nucleus_kv::Timestamp> {
        let wrote = self.beside.iter().filter(|s| s.wrote()).count();
        if wrote + usize::from(!txn.wrote_nothing()) < 2 {
            // The foreign tables' remote transactions first.
            let wrote = match self.commit() {
                Ok(w) => w,
                Err(e) => {
                    txn.rollback();
                    return Err(e);
                }
            };
            let sends = channels.committing();
            let at = txn.commit().map_err(|e| unknown_if(wrote, e.into()))?;
            if let Some(s) = sends {
                s.done(at.into());
            }
            return Ok(at);
        }
        crate::beside::commit_all(std::mem::take(&mut self.beside), kv, txn, channels)
    }

    /// Rolls each back.
    pub(crate) fn rollback(&mut self) {
        self.beside.clear();
        for mut r in std::mem::take(&mut self.remotes) {
            r.remote.rollback();
        }
    }

    /// How many local savepoints there are.
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// A local savepoint set: one in each.
    pub(crate) fn savepoint(&mut self) -> Result<()> {
        self.depth += 1;
        for s in &mut self.beside {
            s.savepoint()?;
        }
        let name = savepoint_name(self.depth);
        for r in &mut self.remotes {
            r.remote.savepoint(&name)?;
        }
        Ok(())
    }

    /// Back to local savepoint `at` (0-based, kept): one begun after it
    /// rolled back whole.
    pub(crate) fn rollback_to(&mut self, at: usize) -> Result<()> {
        let n = at + 1;
        for s in &mut self.beside {
            s.rollback_to(at, self.depth)?;
        }
        let mut kept = Vec::new();
        let mut failed = None;
        for mut r in std::mem::take(&mut self.remotes) {
            if r.depth >= n {
                r.remote.rollback();
                continue;
            }
            if failed.is_none()
                && let Err(e) = r.remote.rollback_to(&savepoint_name(n))
            {
                failed = Some(e);
            }
            kept.push(r);
        }
        self.remotes = kept;
        self.depth = n;
        failed.map_or(Ok(()), Err)
    }

    /// Local savepoint `at` (0-based) and those after it released.
    pub(crate) fn release(&mut self, at: usize) -> Result<()> {
        for s in &mut self.beside {
            s.release(at, self.depth);
        }
        for r in &mut self.remotes {
            let first = r.depth.max(at) + 1;
            if first <= self.depth {
                r.remote.release(&savepoint_name(first))?;
            }
            r.depth = r.depth.min(at);
        }
        self.depth = at;
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.rollback();
    }
}

thread_local! {
    /// The running statement's local transaction's remote ones, while it
    /// runs on this thread (`None` elsewhere: a worker's reads hold none).
    static HELD: std::cell::RefCell<Option<Held>> = const { std::cell::RefCell::new(None) };
}

/// Makes `held` the running statement's remote transactions; what was
/// there before, to [`uninstall`] with.
pub(crate) fn install(held: Held) -> Option<Held> {
    HELD.with(|h| h.replace(Some(held)))
}

/// `f` of the running statement's; `None` where none are installed.
pub(crate) fn current<R>(f: impl FnOnce(&mut Held) -> R) -> Option<R> {
    HELD.with(|h| h.borrow_mut().as_mut().map(f))
}

/// The running statement's remote transactions taken back, `before`
/// restored.
pub(crate) fn uninstall(before: Option<Held>) -> Held {
    HELD.with(|h| h.replace(before)).unwrap_or_default()
}

/// `e`, a local commit's failure, as `40003` when the remote transactions
/// committed before it wrote (their writes stay: the client must not
/// simply run it again).
pub(crate) fn unknown_if(wrote: bool, e: Error) -> Error {
    if wrote {
        Error::completion_unknown(format!(
            "the foreign tables' changes were committed, the local transaction was not: {}",
            e.message
        ))
    } else {
        e
    }
}

/// How two tables are joined ([`Join`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// `JOIN`: the pairs that match.
    Inner,
    /// `LEFT JOIN`: those, and each left row no right row matches, its
    /// right columns NULL.
    Left,
}

/// A join of two tables of one server sent to it (PLAN.md §M24.5 Y4):
/// the read's table on the left, this one's on the right, their columns
/// one after the other (the right's from `left_width`).  The request's
/// conjuncts are tested on the joined rows (`WHERE`); `right_conjuncts`
/// choose the right rows before they are joined (`ON`).
#[derive(Clone, Debug, PartialEq)]
pub struct Join {
    /// Inner or left.
    pub kind: JoinKind,
    /// The right table's own options (its name there).
    pub right: Options,
    /// The right table's name here (as `EXPLAIN` shows it).
    pub right_name: String,
    /// How many columns the left table has.
    pub left_width: usize,
    /// The pairs of columns equal (a left column, a right one; positions
    /// among the joined columns).
    pub keys: Vec<(usize, usize)>,
    /// The right rows' conditions (positions among the joined columns).
    pub right_conjuncts: Vec<Conjunct>,
}

impl Aggregation {
    /// It shown, the columns named by `names`.
    pub fn show(&self, names: &[String]) -> String {
        let n = |c: usize| names.get(c).cloned().unwrap_or_else(|| format!("#{c}"));
        let aggs: Vec<String> = self
            .aggs
            .iter()
            .map(|a| match a.column {
                None => "count(*)".to_string(),
                Some(c) => format!("{}({})", a.func.sql(), n(c)),
            })
            .collect();
        let mut s = aggs.join(", ");
        if !self.group.is_empty() {
            let g: Vec<String> = self.group.iter().map(|&c| n(c)).collect();
            s.push_str(&format!(" GROUP BY {}", g.join(", ")));
        }
        s
    }
}

impl Request {
    /// Whether column `c` is read.
    pub fn reads(&self, c: usize) -> bool {
        self.columns.as_ref().is_none_or(|cs| cs.contains(&c))
    }
}

/// A source's column.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceColumn {
    /// Its name.
    pub name: String,
    /// Its type.
    pub ty: DataType,
    /// Whether it may be NULL.
    pub nullable: bool,
}

/// A table a source has, for `IMPORT FOREIGN SCHEMA`.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteTable {
    /// Its name there.
    pub name: String,
    /// Its columns.
    pub columns: Vec<SourceColumn>,
    /// The options a foreign table for it is made with (`table 'name'`).
    pub options: Vec<(String, String)>,
}

/// A place a connector reads, checked against the database's lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// A local file or directory (`external_roots`).
    Path(String),
    /// A URL (`external_urls`).
    Url(String),
}

/// Rows a connector returns.
pub type Rows = Box<dyn Iterator<Item = Result<Row>> + Send>;

/// Rows a connector returns as columns ([`Connector::scan_columns`]): a
/// vector per column of the table — typed as the vectorized executor's
/// scans make them (an integer type's `Int`, `double precision`'s `Float`,
/// `text`'s `Text`, a date's or a time's `Time`, `numeric`'s `Dec` or
/// values; any type as `Values`), a column not read a `NULL` constant —
/// and the rows in play: those the request's exact conjuncts let through
/// ([`select`] tests them).  Text is UTF-8 (a value made of other bytes
/// is made with replacement characters).
#[derive(Clone, Debug)]
pub struct Columns {
    /// Positions.
    pub len: usize,
    /// A vector per column, each of `len` positions (or a constant).
    pub vectors: Vec<Vector>,
    /// The rows in play.
    pub sel: Sel,
}

/// A part of a read as columns: its batches, in order, read when asked
/// for — perhaps on another thread than the one that asked for the parts.
pub type Part = Box<dyn Iterator<Item = Result<Columns>> + Send>;

/// What a connector is given when it reads.
pub struct Context<'a> {
    call: &'a CallContext<'a>,
    secret: Option<Revealed>,
    admin: bool,
}

impl<'a> Context<'a> {
    /// The statement's context (its transaction, its registry).
    pub fn call(&self) -> &CallContext<'a> {
        self.call
    }

    /// The secret the user mapping or the server names (`secret 'name'`).
    pub fn secret(&self) -> Option<&Revealed> {
        self.secret.as_ref()
    }

    /// What the reader may read, kept for the read (a redirect's target,
    /// a pattern's files are checked by it as they come).
    pub fn policy(&self) -> Policy {
        Policy::of(self.call.txn(), self.admin)
    }

    /// The time the statement has left (its `statement_timeout`), to bound
    /// a connector's waits by.
    pub fn time_left(&self) -> Option<std::time::Duration> {
        crate::budget::time_left()
    }

    /// Said before a write to a system (`title`) without transactions:
    /// what is written there stays, whatever becomes of the local
    /// transaction.  So it is refused in a block (`25001`), whose
    /// `ROLLBACK` would not undo it; and the statement is not run again
    /// after a conflict here.
    pub fn beyond_recall(&self, title: &str) -> Result<()> {
        HELD.with(|h| match h.borrow_mut().as_mut() {
            Some(held) if held.block => Err(Error::active_txn(format!(
                "a write to {title} cannot run inside a transaction block"
            ))
            .with_hint(format!(
                "{title} has no transactions: a ROLLBACK would leave there what was written."
            ))),
            Some(held) => {
                held.sent = true;
                Ok(())
            }
            None => Ok(()),
        })
    }

    /// The remote transaction held for the local one under `key` (a
    /// connection's identity: its server and user), begun by `open` the
    /// first time ([`Remote`]); `None` where the read runs without the
    /// local transaction's (a worker's thread, a call outside a session):
    /// the connector then uses a transaction of its own.
    pub fn transaction(
        &self,
        key: &str,
        open: &mut dyn FnMut() -> Result<Box<dyn Remote>>,
    ) -> Result<Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>> {
        // (Another database's server of the same name is another.)
        let key = &match crate::beside::inside() {
            true => format!(
                "{}\0{key}",
                crate::datetime::current_kv().map_or(0, |kv| kv.instance())
            ),
            false => key.to_string(),
        };
        HELD.with(|h| {
            let mut h = h.borrow_mut();
            let Some(held) = h.as_mut() else {
                return Ok(None);
            };
            if let Some(r) = held.remotes.iter().find(|r| r.key == *key) {
                return Ok(Some(r.remote.handle()));
            }
            let remote = open()?;
            let handle = remote.handle();
            held.remotes.push(HeldRemote {
                key: key.to_string(),
                depth: held.depth,
                remote,
            });
            Ok(Some(handle))
        })
    }
}

/// A kind of source (PLAN.md §M24).
pub trait Connector: Send + Sync {
    /// Its name: `FOREIGN DATA WRAPPER name`, `read_<name>(…)`.
    fn name(&self) -> &str;

    /// The file extensions it reads (`FROM 'x.csv'`), lower case, without
    /// the dot.
    fn extensions(&self) -> &[&str] {
        &[]
    }

    /// Checks options — a server's, a mapping's and a table's together —
    /// when an object is made (`22023` for a wrong one).
    fn check(&self, options: &Options) -> Result<()> {
        let _ = options;
        Ok(())
    }

    /// How what goes to a server of `options` and back is secured:
    /// `verified` (encrypted, its certificate checked), `pinned` (held to
    /// one certificate), `unverified` (encrypted for whoever answers), `if
    /// offered`, `none`, `local` (not beyond this machine) or `refused`
    /// (its options are no longer taken); `None`: no server is spoken to.
    fn secured(&self, options: &Options) -> Option<&'static str> {
        let of = |u: &str| match u.split_once("://") {
            Some((s, _)) if s.eq_ignore_ascii_case("https") => Some("verified"),
            Some((s, rest)) if s.eq_ignore_ascii_case("http") => {
                Some(if loopback(rest) { "local" } else { "none" })
            }
            _ => None,
        };
        // (An object store's address is its endpoint's, not its URL's.)
        if let Some(how) = options.get("endpoint").and_then(of) {
            return Some(how);
        }
        self.locations(options).iter().find_map(|l| match l {
            Location::Url(u) => of(u),
            Location::Path(_) => None,
        })
    }

    /// The options a server alone may give — where it is and how the
    /// connection to it is secured —, not a mapping, a foreign table or an
    /// attachment: whoever makes one of those would else send another
    /// role's login where they like.  Refused elsewhere (`42501`).
    fn server_options(&self) -> &[&str] {
        &[]
    }

    /// Checks a server's options as `CREATE` and `ALTER SERVER` write
    /// them, by an administrator (`admin`) or another role.
    fn check_server(&self, options: &Options, admin: bool) -> Result<()> {
        let _ = (options, admin);
        Ok(())
    }

    /// The places the options make it read: checked against the
    /// database's lists when an object is made and at every read.
    fn locations(&self, options: &Options) -> Vec<Location>;

    /// What it does with `conjunct`, from the options alone (no I/O).
    fn bid(&self, options: &Options, columns: &[SourceColumn], conjunct: &Conjunct) -> Support {
        let _ = (options, columns, conjunct);
        Support::No
    }

    /// Whether it returns the first rows by `order` when asked with a
    /// limit (`ORDER BY … LIMIT n` sent: a top-n), from the options alone.
    /// It must order as nucleus does — text by its bytes, `NULL`s where
    /// asked — or decline.  Default: no.
    fn sorts(&self, options: &Options, columns: &[SourceColumn], order: &[Order]) -> bool {
        let _ = (options, columns, order);
        false
    }

    /// Whether it computes `aggregation` where the rows are, as
    /// PostgreSQL would (the same groups and values nucleus's own
    /// aggregates give); a read then asks it in [`Request::aggregate`].
    /// Default: no.
    fn aggregates(
        &self,
        options: &Options,
        columns: &[SourceColumn],
        aggregation: &Aggregation,
    ) -> bool {
        let _ = (options, columns, aggregation);
        false
    }

    /// Whether it joins the table of `options` to another of its server
    /// as `join` says, where the rows are, with the answer nucleus's
    /// join would give (`columns`: both tables', the left's first).
    /// Default: no.
    fn joins(&self, options: &Options, columns: &[SourceColumn], join: &Join) -> bool {
        let _ = (options, columns, join);
        false
    }

    /// Whether it writes at all ([`modify`](Self::modify)): what `ATTACH
    /// SERVER … OPTIONS (writable 'true')` asks before it promises to.
    /// Default: no.
    fn writes(&self) -> bool {
        false
    }

    /// Makes `change` to the source (`INSERT`, `UPDATE`, `DELETE` on a
    /// foreign table), in the local transaction's remote one where it
    /// holds one ([`Context::transaction`]); the rows changed.  Default:
    /// refused (`0A000`).
    fn modify(
        &self,
        cx: &Context,
        options: &Options,
        columns: &[SourceColumn],
        change: &Change,
    ) -> Result<u64> {
        let _ = (cx, options, columns, change);
        Err(Error::feature(format!(
            "{} foreign tables cannot be written",
            self.name()
        )))
    }

    /// [`modify`](Self::modify) with what `more` asks beside `change`: the
    /// rows changed and, asked for, each as a row of the table's width
    /// (a column not asked for `NULL`).  What the source would answer
    /// otherwise than nucleus is refused, nothing written.  Default:
    /// refused (`0A000`) where `more` asks anything.
    fn modify_more(
        &self,
        cx: &Context,
        options: &Options,
        columns: &[SourceColumn],
        change: &Change,
        more: &More,
    ) -> Result<(u64, Vec<crate::types::Row>)> {
        if more.returning.is_some() {
            return Err(Error::feature(format!(
                "RETURNING is not supported on a {} foreign table",
                self.name()
            )));
        }
        if let Some(c) = more.computed.first() {
            return Err(Error::feature(format!(
                "SET {} on a {} foreign table takes a value, not one computed from its rows",
                columns[c.target].name,
                self.name()
            )));
        }
        Ok((self.modify(cx, options, columns, change)?, Vec::new()))
    }

    /// The chance to give each row of a read with [`Request::sample`]
    /// for about `size` of them to come back (`ANALYZE`'s sample; I/O
    /// allowed: a catalog's count).  `None`: the connector does not
    /// sample — every row is read, and sampled here.  Default: `None`.
    fn sampling(&self, cx: &Context, options: &Options, size: usize) -> Result<Option<f64>> {
        let _ = (cx, options, size);
        Ok(None)
    }

    /// Roughly how many rows the source has, from the options alone.
    fn estimate(&self, options: &Options) -> Option<f64> {
        let _ = options;
        None
    }

    /// The source's columns (a foreign table made without them, a file
    /// read by name).
    fn columns(&self, cx: &Context, options: &Options) -> Result<Vec<SourceColumn>>;

    /// Reads: rows of `columns` (the table's, in order), each value of
    /// its column's type or NULL — and only those the request's sent
    /// conjuncts let through, when it bid them exact.
    fn scan(
        &self,
        cx: &Context,
        options: &Options,
        columns: &[SourceColumn],
        request: &Request,
    ) -> Result<Rows>;

    /// Whether it may read as columns ([`scan_columns`](Self::scan_columns)),
    /// from the options alone: a statement over it is then planned for
    /// the vectorized executor.  Default: no.
    fn batches(&self, options: &Options) -> bool {
        let _ = options;
        false
    }

    /// Reads as columns, what [`scan`](Self::scan) reads as rows: parts,
    /// each a run of the rows in order and independent of the others
    /// (a Parquet file's row groups, a file of a pattern), so the
    /// vectorized executor may read them on several threads; the rows of
    /// all of them in order are `scan`'s.  `None`: not for this request
    /// (it is then read by `scan`).  Asked only without a limit.
    fn scan_columns(
        &self,
        cx: &Context,
        options: &Options,
        columns: &[SourceColumn],
        request: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let _ = (cx, options, columns, request);
        Ok(None)
    }

    /// Connects to the server of `options` and logs in, to say whether it
    /// answers, in how long, or where it failed; no longer than a
    /// connection may take.  `None`: no server is spoken to that could be
    /// tried so.  Default: `None`.
    fn attempt(&self, cx: &Context, options: &Options) -> Result<Option<Attempt>> {
        let _ = (cx, options);
        Ok(None)
    }

    /// Asks the server at `options`' address what it is, without a login.
    /// Default: refused (`0A000`).
    fn ask(&self, cx: &Context, options: &Options) -> Result<Attempt> {
        let _ = (cx, options);
        Err(Error::feature(format!(
            "foreign data wrapper \"{}\" asks nothing without a login",
            self.name()
        )))
    }

    /// The tables of a remote schema (`IMPORT FOREIGN SCHEMA`).
    fn tables(&self, cx: &Context, options: &Options, schema: &str) -> Result<Vec<RemoteTable>> {
        let _ = (cx, options, schema);
        Err(Error::feature(format!(
            "foreign data wrapper \"{}\" cannot list a remote schema",
            self.name()
        )))
    }
}

fn connectors() -> &'static RwLock<HashMap<String, Arc<dyn Connector>>> {
    static C: OnceLock<RwLock<HashMap<String, Arc<dyn Connector>>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Registers a connector for the process (`Registry::add_connector`): a
/// later one of a name replaces the earlier (each registry an embedding
/// application builds adds its modules' again).
pub fn register(c: Arc<dyn Connector>) -> Result<()> {
    let mut m = connectors().write().unwrap_or_else(|e| e.into_inner());
    m.insert(c.name().to_ascii_lowercase(), c);
    Ok(())
}

/// The connector named `name`.
pub fn connector(name: &str) -> Result<Arc<dyn Connector>> {
    let m = connectors().read().unwrap_or_else(|e| e.into_inner());
    m.get(&name.to_ascii_lowercase()).cloned().ok_or_else(|| {
        let mut known: Vec<&String> = m.keys().collect();
        known.sort();
        Error::undefined_object(format!("foreign data wrapper \"{name}\" does not exist"))
            .with_hint(if known.is_empty() {
                "this server has no connectors (the files and pg-fdw modules add them)".into()
            } else {
                format!(
                    "there are: {}",
                    known
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    })
}

/// The connector that reads files ending in `.ext` (`FROM 'x.ext'`).
pub fn by_extension(path: &str) -> Option<Arc<dyn Connector>> {
    let lower = path.to_ascii_lowercase();
    // A URL's query and fragment are no part of its name; a path's `?`
    // is a pattern's.
    let url = lower.contains("://") && !lower.starts_with("file://");
    let base = if url {
        lower.split(['?', '#']).next().unwrap_or(&lower)
    } else {
        &lower
    };
    // `x.csv.gz`: the extension before a compression's.
    let mut parts: Vec<&str> = base.rsplit('/').next().unwrap_or(base).split('.').collect();
    if parts.len() > 2 && matches!(parts.last(), Some(&("gz" | "zst" | "zstd"))) {
        parts.pop();
    }
    let ext = parts.last()?;
    let m = connectors().read().unwrap_or_else(|e| e.into_inner());
    let mut names: Vec<&String> = m.keys().collect();
    names.sort();
    names
        .into_iter()
        .map(|n| &m[n])
        .find(|c| c.extensions().contains(ext))
        .cloned()
}

// ---------------------------------------------------------------------
// The catalog
// ---------------------------------------------------------------------

/// A server.
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    /// Its name.
    pub name: String,
    /// Its connector.
    pub wrapper: String,
    /// Its maker.
    pub owner: String,
    /// Its options.
    pub options: Vec<(String, String)>,
}

/// A user mapping.
#[derive(Clone, Debug, PartialEq)]
pub struct Mapping {
    /// The server.
    pub server: String,
    /// The role (`public`: everyone's).
    pub role: String,
    /// Its options.
    pub options: Vec<(String, String)>,
}

/// A foreign table.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignTable {
    /// Its name.
    pub name: String,
    /// Its server.
    pub server: String,
    /// Its maker.
    pub owner: String,
    /// Its columns.
    pub columns: Vec<SourceColumn>,
    /// Its options.
    pub options: Vec<(String, String)>,
}

fn write_options(w: &mut Writer, o: &[(String, String)]) {
    w.u32(o.len() as u32);
    for (k, v) in o {
        w.str(k).str(v);
    }
}

fn read_options(r: &mut Reader) -> Result<Vec<(String, String)>> {
    let n = r.u32()?;
    (0..n).map(|_| Ok((r.str()?, r.str()?))).collect()
}

fn key(prefix: &[u8], parts: &[&str]) -> Vec<u8> {
    let mut k = prefix.to_vec();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            k.push(0);
        }
        k.extend_from_slice(p.as_bytes());
    }
    k
}

impl Server {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(VERSION)
            .str(&self.name)
            .str(&self.wrapper)
            .str(&self.owner);
        write_options(&mut w, &self.options);
        w.0
    }

    fn decode(b: &[u8]) -> Result<Server> {
        let mut r = Reader::new(b);
        let _ = r.u8()?;
        Ok(Server {
            name: r.str()?,
            wrapper: r.str()?,
            owner: r.str()?,
            options: read_options(&mut r)?,
        })
    }
}

impl Mapping {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(VERSION).str(&self.server).str(&self.role);
        write_options(&mut w, &self.options);
        w.0
    }

    fn decode(b: &[u8]) -> Result<Mapping> {
        let mut r = Reader::new(b);
        let _ = r.u8()?;
        Ok(Mapping {
            server: r.str()?,
            role: r.str()?,
            options: read_options(&mut r)?,
        })
    }
}

/// A server's remote schema attached under a name (`ATTACH SERVER s AS
/// name`, PLAN.md §M24.5 Y8): its tables read as `name.table`, their
/// columns asked when first used, nothing imported.
#[derive(Clone, Debug, PartialEq)]
pub struct Attached {
    /// The name its tables are read under.
    pub name: String,
    /// The server.
    pub server: String,
    /// Its maker.
    pub owner: String,
    /// Its options (`schema`: the remote schema; `writable`: whether its
    /// tables are written; others each table's).
    pub options: Vec<(String, String)>,
}

impl Attached {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(VERSION)
            .str(&self.name)
            .str(&self.server)
            .str(&self.owner);
        write_options(&mut w, &self.options);
        w.0
    }

    fn decode(b: &[u8]) -> Result<Attached> {
        let mut r = Reader::new(b);
        let _ = r.u8()?;
        Ok(Attached {
            name: r.str()?,
            server: r.str()?,
            owner: r.str()?,
            options: read_options(&mut r)?,
        })
    }

    /// The remote schema.
    pub fn schema(&self) -> &str {
        self.options
            .iter()
            .find(|(k, _)| k == "schema")
            .map_or("public", |(_, v)| v.as_str())
    }

    /// Whether its tables are written, not only read (gh #77): off unless
    /// its maker says so.
    pub fn writable(&self) -> bool {
        writable_of(&self.options).unwrap_or(false)
    }
}

/// The attachment's own options: what is left goes to each of its tables.
fn of_its_tables(options: &[(String, String)]) -> Vec<(String, String)> {
    let own = |k: &str| k == "schema" || k == "writable";
    options.iter().filter(|(k, _)| !own(k)).cloned().collect()
}

/// The option `writable` (`22023` for what is no boolean).
fn writable_of(options: &[(String, String)]) -> Result<bool> {
    let Some((_, v)) = options.iter().find(|(k, _)| k == "writable") else {
        return Ok(false);
    };
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => Err(Error::invalid_parameter(format!(
            "option \"writable\" is true or false, not \"{v}\""
        ))),
    }
}

impl ForeignTable {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(VERSION)
            .str(&self.name)
            .str(&self.server)
            .str(&self.owner);
        w.u32(self.columns.len() as u32);
        for c in &self.columns {
            w.str(&c.name);
            crate::catalog::write_type(&mut w, c.ty);
            w.u8(c.nullable as u8);
        }
        write_options(&mut w, &self.options);
        w.0
    }

    fn decode(b: &[u8]) -> Result<ForeignTable> {
        let mut r = Reader::new(b);
        let _ = r.u8()?;
        let (name, server, owner) = (r.str()?, r.str()?, r.str()?);
        let n = r.u32()?;
        let mut columns = Vec::with_capacity(n as usize);
        for _ in 0..n {
            columns.push(SourceColumn {
                name: r.str()?,
                ty: crate::catalog::read_type(&mut r)?,
                nullable: r.u8()? != 0,
            });
        }
        Ok(ForeignTable {
            name,
            server,
            owner,
            columns,
            options: read_options(&mut r)?,
        })
    }

    /// Its column names.
    pub fn names(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.name.clone()).collect()
    }
}

fn scan_prefix(txn: &dyn KvTxn, prefix: &[u8]) -> Result<Vec<Vec<u8>>> {
    let end = nucleus_kv::prefix_end(prefix).expect("a prefix");
    let mut out = Vec::new();
    for e in txn.scan(
        std::ops::Bound::Included(prefix),
        std::ops::Bound::Excluded(&end[..]),
    )? {
        out.push(e?.1.to_vec());
    }
    Ok(out)
}

/// Server `name`.
pub fn server(txn: &dyn KvTxn, name: &str) -> Result<Option<Server>> {
    txn.get(&key(&SERVERS, &[name]))?
        .map(|b| Server::decode(&b))
        .transpose()
}

fn existing_server(txn: &dyn KvTxn, name: &str) -> Result<Server> {
    server(txn, name)?
        .ok_or_else(|| Error::undefined_object(format!("server \"{name}\" does not exist")))
}

/// Every server, by name.
pub fn servers(txn: &dyn KvTxn) -> Result<Vec<Server>> {
    scan_prefix(txn, &SERVERS)?
        .iter()
        .map(|b| Server::decode(b))
        .collect()
}

/// Every user mapping, by server and role.
pub fn mappings(txn: &dyn KvTxn) -> Result<Vec<Mapping>> {
    scan_prefix(txn, &MAPPINGS)?
        .iter()
        .map(|b| Mapping::decode(b))
        .collect()
}

/// Foreign table `name`.
pub fn table(txn: &dyn KvTxn, name: &str) -> Result<Option<ForeignTable>> {
    txn.get(&key(&TABLES, &[name]))?
        .map(|b| ForeignTable::decode(&b))
        .transpose()
}

/// Every foreign table, by name.
pub fn tables(txn: &dyn KvTxn) -> Result<Vec<ForeignTable>> {
    scan_prefix(txn, &TABLES)?
        .iter()
        .map(|b| ForeignTable::decode(b))
        .collect()
}

/// The mapping `role` reads server `server` with: its own, else
/// `PUBLIC`'s.
pub fn mapping_for(txn: &dyn KvTxn, server: &str, role: &str) -> Result<Option<Mapping>> {
    for r in [role, PUBLIC] {
        if let Some(b) = txn.get(&key(&MAPPINGS, &[server, r]))? {
            return Ok(Some(Mapping::decode(&b)?));
        }
    }
    Ok(None)
}

/// Option names that hold a credential, refused as text (a secret names
/// it instead).
fn credential(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret_access_key",
        "token",
        "api_key",
        "private_key",
    ]
    .iter()
    .any(|c| n == *c || n.ends_with(&format!("_{c}")))
}

/// Checks options as written: each named once, no credential as text,
/// and a `secret` that exists and the maker may use.
fn check_written(txn: &dyn KvTxn, options: &[(String, String)]) -> Result<()> {
    let mut seen: Vec<&str> = Vec::new();
    for (k, v) in options {
        if seen.contains(&k.as_str()) {
            return Err(Error::invalid_parameter(format!(
                "option \"{k}\" given twice"
            )));
        }
        seen.push(k);
        if credential(k) {
            return Err(Error::invalid_parameter(format!(
                "option \"{k}\" would keep a credential as text"
            ))
            .with_hint(
                "keep it in a secret (CREATE SECRET name VALUE '…') and name that: secret 'name'",
            ));
        }
        if k == "secret" {
            if crate::secrets::get(txn, v)?.is_none() {
                return Err(Error::undefined_object(format!(
                    "secret \"{v}\" does not exist"
                )));
            }
            privileges::Checker::new().require(txn, Kind::Secret, v, privileges::USAGE, None)?;
        }
    }
    Ok(())
}

/// Options merged, the later's winning: a server's, a mapping's, a
/// table's.
pub fn merged(layers: &[&[(String, String)]]) -> Options {
    let mut out: Vec<(String, String)> = Vec::new();
    for layer in layers {
        for (k, v) in layer.iter() {
            match out.iter_mut().find(|(o, _)| o == k) {
                Some(slot) => slot.1 = v.clone(),
                None => out.push((k.clone(), v.clone())),
            }
        }
    }
    Options(out)
}

/// The options of `server`, of a mapping (`login`) and of what `maker` made
/// over them (`own`: a foreign table, an attachment), merged — where the
/// login still goes where the server says (PLAN.md §M30 A13): the
/// connector's [`Connector::server_options`] are the server's alone, and a
/// secret not the maker's own is not sent to another origin than the
/// server's, unless the maker is an administrator.  Checked at every read,
/// for whoever reads: what a role made is read with the reader's login.
fn layered(
    txn: &dyn KvTxn,
    c: &dyn Connector,
    server: &Server,
    login: &[(String, String)],
    own: &[(String, String)],
    maker: Option<&str>,
) -> Result<Options> {
    let refused = |what: String| {
        Error::insufficient_privilege(what).with_hint(format!(
            "Where a login is sent is the server's to say: ALTER SERVER {} OPTIONS (…).",
            server.name
        ))
    };
    for (k, v) in login.iter().chain(own) {
        if c.server_options().contains(&k.as_str())
            && !server.options.iter().any(|(sk, sv)| sk == k && sv == v)
        {
            return Err(refused(format!(
                "option \"{k}\" is given by server \"{}\" alone",
                server.name
            )));
        }
    }
    let o = merged(&[&server.options, login, own]);
    if o.get("secret").is_some() && !own.iter().any(|(k, _)| k == "secret") {
        let origins = |o: &Options| -> Vec<String> {
            (c.locations(o).into_iter())
                .filter_map(|l| match l {
                    Location::Url(u) => origin(&u),
                    Location::Path(_) => None,
                })
                .collect()
        };
        let home = origins(&merged(&[&server.options, login]));
        if let Some(away) = origins(&o).into_iter().find(|u| !home.contains(u)) {
            let trusted = match maker {
                None => false,
                Some(crate::access::SYSTEM_USER) => true,
                Some(r) => crate::roles::get(txn, r)?.is_some_and(|r| r.superuser),
            };
            if !trusted {
                return Err(refused(format!(
                    "the secret of server \"{}\" is not sent to {away}",
                    server.name
                )));
            }
        }
    }
    Ok(o)
}

/// An `http` or `https` URL's scheme, host and port.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split(['/', '?', '#', '\\']).next()?;
    Some(format!("{scheme}://{}", host.to_ascii_lowercase()))
}

fn object_exists(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    crate::schemas::is_relation(txn, name)
}

/// `CREATE SERVER [IF NOT EXISTS] name FOREIGN DATA WRAPPER w OPTIONS (…)`.
pub fn create_server(
    txn: &mut dyn KvTxn,
    name: &str,
    wrapper: &str,
    options: &[(String, String)],
    if_not_exists: bool,
) -> Result<()> {
    if server(&*txn, name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::duplicate_object(format!(
            "server \"{name}\" already exists"
        )));
    }
    let c = connector(wrapper)?;
    check_written(&*txn, options)?;
    let o = Options(options.to_vec());
    c.check(&o)?;
    let admin = access::current().superuser;
    c.check_server(&o, admin)?;
    for l in c.locations(&o) {
        allowed(&*txn, &l, admin)?;
    }
    let s = Server {
        name: name.to_string(),
        wrapper: c.name().to_ascii_lowercase(),
        owner: access::current().user.clone(),
        options: options.to_vec(),
    };
    txn.put(&key(&SERVERS, &[name]), &s.encode())?;
    Ok(())
}

/// How the link to `s` is secured ([`Connector::secured`]).
pub fn secured(s: &Server) -> Option<&'static str> {
    let c = connector(&s.wrapper).ok()?;
    let o = Options(s.options.clone());
    match c.check(&o) {
        Err(_) => Some("refused"),
        Ok(()) => c.secured(&o),
    }
}

/// Whether the host of `rest`, a URL after its `://`, is this machine's
/// loopback.
fn loopback(rest: &str) -> bool {
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = match host.strip_prefix('[') {
        Some(h) => h.split(']').next().unwrap_or(h),
        None => host.split(':').next().unwrap_or(host),
    };
    host.eq_ignore_ascii_case("localhost")
        || (host.parse::<std::net::IpAddr>()).is_ok_and(|a| a.to_canonical().is_loopback())
}

/// The setting: the least a link to another system may be (`any`,
/// `encrypted`, `verified`).
pub const LEAST: &str = "foreign_tls";

/// [`LEAST`]'s value checked, as it is kept.
pub(crate) fn check_least(v: &str) -> Result<String> {
    match v.to_ascii_lowercase().as_str() {
        v @ ("any" | "encrypted" | "verified") => Ok(v.to_string()),
        _ => Err(Error::invalid_parameter("any, encrypted or verified")),
    }
}

/// Refuses a link secured `how` where [`LEAST`], the server's or this
/// database's, asks for more: from anyone, whoever wrote its options.
fn secured_enough(txn: &dyn KvTxn, how: Option<&str>, to: &str) -> Result<()> {
    let have = match how {
        None | Some("local" | "verified" | "pinned") => return Ok(()),
        Some("unverified") => 1,
        Some(_) => 0,
    };
    let server = crate::databases::at_home(txn, |t| crate::dbsettings::set_to(t, LEAST))?;
    let own = crate::dbsettings::set_to(txn, LEAST)?;
    let least = |v: &Option<String>| match v.as_deref() {
        Some("verified") => 2,
        Some("encrypted") => 1,
        _ => 0,
    };
    let (whose, least) = match (least(&server), least(&own)) {
        (s, o) if s >= o => ("the server's", s),
        (_, o) => ("this database's", o),
    };
    if have >= least {
        return Ok(());
    }
    Err(Error::insufficient_privilege(format!(
        "the link to {to} is not secured enough: {whose} setting {LEAST} is {}",
        if least == 2 { "verified" } else { "encrypted" }
    ))
    .with_hint(match how {
        Some("bridged") => {
            "A driver makes its own link beyond the bridge: how it is secured is not known here."
        }
        _ => {
            "ALTER SERVER … OPTIONS (SET tls 'verify'), with tls_ca or tls_pin for a certificate \
             of your own."
        }
    }))
}

/// The servers beyond this machine whose link is encrypted for whoever
/// answers, or not at all, and how.
pub fn weak_servers(txn: &dyn KvTxn) -> Result<Vec<(String, &'static str)>> {
    Ok(servers(txn)?
        .into_iter()
        .filter_map(|s| match secured(&s)? {
            how @ ("unverified" | "if offered" | "none") => Some((s.name, how)),
            _ => None,
        })
        .collect())
}

/// The servers whose options are no longer taken, and why: defined by an
/// earlier release, they fail where they are used.
pub fn refused_servers(txn: &dyn KvTxn) -> Result<Vec<(String, Error)>> {
    Ok(servers(txn)?
        .into_iter()
        .filter_map(|s| {
            let c = connector(&s.wrapper).ok()?;
            let e = c.check(&Options(s.options)).err()?;
            Some((s.name, e))
        })
        .collect())
}

/// `DROP SERVER [IF EXISTS] name [CASCADE]`: with `CASCADE`, its user
/// mappings and foreign tables too; its mappings always.
pub fn drop_server(txn: &mut dyn KvTxn, name: &str, if_exists: bool, cascade: bool) -> Result<()> {
    if server(&*txn, name)?.is_none() {
        if if_exists {
            return Ok(());
        }
        return Err(Error::undefined_object(format!(
            "server \"{name}\" does not exist"
        )));
    }
    let using: Vec<ForeignTable> = tables(&*txn)?
        .into_iter()
        .filter(|t| t.server == name)
        .collect();
    if !using.is_empty() && !cascade {
        return Err(Error::dependent_objects(format!(
            "cannot drop server \"{name}\" because foreign tables depend on it: {}",
            using
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .with_hint("use DROP ... CASCADE to drop the dependent objects too"));
    }
    let attached: Vec<Attached> = attachments(&*txn)?
        .into_iter()
        .filter(|a| a.server == name)
        .collect();
    if !attached.is_empty() && !cascade {
        return Err(Error::dependent_objects(format!(
            "cannot drop server \"{name}\" because attachments depend on it: {}",
            attached
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .with_hint("use DROP ... CASCADE to drop the dependent objects too"));
    }
    for a in attached {
        txn.delete(&key(&ATTACHED, &[&a.name]))?;
    }
    for t in using {
        drop_table(txn, &t.name, false)?;
    }
    for m in mappings(&*txn)?.into_iter().filter(|m| m.server == name) {
        txn.delete(&key(&MAPPINGS, &[&m.server, &m.role]))?;
    }
    txn.delete(&key(&SERVERS, &[name]))?;
    privileges::forget(txn, Kind::Server, name)
}

/// `ALTER SERVER name OPTIONS (…)`: options set, added or dropped.
pub fn alter_server(txn: &mut dyn KvTxn, name: &str, changes: &[OptionChange]) -> Result<()> {
    let mut s = existing_server(&*txn, name)?;
    s.options = changed(&s.options, changes)?;
    check_written(&*txn, &s.options)?;
    let c = connector(&s.wrapper)?;
    let o = Options(s.options.clone());
    c.check(&o)?;
    let admin = access::current().superuser;
    c.check_server(&o, admin)?;
    for l in c.locations(&o) {
        allowed(&*txn, &l, admin)?;
    }
    txn.put(&key(&SERVERS, &[name]), &s.encode())?;
    Ok(())
}

/// One change of `ALTER … OPTIONS (…)`.
#[derive(Clone, Debug, PartialEq)]
pub enum OptionChange {
    /// `[ADD] name 'value'`.
    Add(String, String),
    /// `SET name 'value'`.
    Set(String, String),
    /// `DROP name`.
    Drop(String),
}

fn changed(
    options: &[(String, String)],
    changes: &[OptionChange],
) -> Result<Vec<(String, String)>> {
    let mut o = options.to_vec();
    for c in changes {
        match c {
            OptionChange::Add(k, v) => {
                if o.iter().any(|(n, _)| n == k) {
                    return Err(Error::duplicate_object(format!(
                        "option \"{k}\" provided more than once"
                    )));
                }
                o.push((k.clone(), v.clone()));
            }
            OptionChange::Set(k, v) => match o.iter_mut().find(|(n, _)| n == k) {
                Some(slot) => slot.1 = v.clone(),
                None => {
                    return Err(Error::undefined_object(format!("option \"{k}\" not found")));
                }
            },
            OptionChange::Drop(k) => {
                let before = o.len();
                o.retain(|(n, _)| n != k);
                if o.len() == before {
                    return Err(Error::undefined_object(format!("option \"{k}\" not found")));
                }
            }
        }
    }
    Ok(o)
}

/// `CREATE USER MAPPING [IF NOT EXISTS] FOR role SERVER s OPTIONS (…)`.
pub fn create_mapping(
    txn: &mut dyn KvTxn,
    role: &str,
    server_name: &str,
    options: &[(String, String)],
    if_not_exists: bool,
) -> Result<()> {
    let s = existing_server(&*txn, server_name)?;
    let role = resolve_role(role);
    // (An unclaimed database's administrator is no role of it.)
    let known = role == PUBLIC || role == access::current().user;
    if !known && crate::roles::get(&*txn, &role)?.is_none() {
        return Err(Error::undefined_object(format!(
            "role \"{role}\" does not exist"
        )));
    }
    may_map(&*txn, &s, &role)?;
    let k = key(&MAPPINGS, &[server_name, &role]);
    if txn.get(&k)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::duplicate_object(format!(
            "user mapping for \"{role}\" already exists for server \"{server_name}\""
        )));
    }
    check_written(&*txn, options)?;
    let c = connector(&s.wrapper)?;
    c.check(&layered(&*txn, &*c, &s, options, &[], None)?)?;
    let m = Mapping {
        server: server_name.to_string(),
        role: role.clone(),
        options: options.to_vec(),
    };
    txn.put(&k, &m.encode())?;
    Ok(())
}

/// `ALTER USER MAPPING FOR role SERVER s OPTIONS (…)`.
pub fn alter_mapping(
    txn: &mut dyn KvTxn,
    role: &str,
    server_name: &str,
    changes: &[OptionChange],
) -> Result<()> {
    let s = existing_server(&*txn, server_name)?;
    let role = resolve_role(role);
    may_map(&*txn, &s, &role)?;
    let k = key(&MAPPINGS, &[server_name, &role]);
    let Some(b) = txn.get(&k)? else {
        return Err(Error::undefined_object(format!(
            "user mapping for \"{role}\" does not exist for server \"{server_name}\""
        )));
    };
    let mut m = Mapping::decode(&b)?;
    m.options = changed(&m.options, changes)?;
    check_written(&*txn, &m.options)?;
    let c = connector(&s.wrapper)?;
    c.check(&layered(&*txn, &*c, &s, &m.options, &[], None)?)?;
    txn.put(&k, &m.encode())?;
    Ok(())
}

/// `DROP USER MAPPING [IF EXISTS] FOR role SERVER s`.
pub fn drop_mapping(
    txn: &mut dyn KvTxn,
    role: &str,
    server_name: &str,
    if_exists: bool,
) -> Result<()> {
    let role = resolve_role(role);
    let k = key(&MAPPINGS, &[server_name, &role]);
    if txn.get(&k)?.is_none() {
        if if_exists {
            return Ok(());
        }
        return Err(Error::undefined_object(format!(
            "user mapping for \"{role}\" does not exist for server \"{server_name}\""
        )));
    }
    if let Some(s) = server(&*txn, server_name)? {
        may_map(&*txn, &s, &role)?;
    }
    txn.delete(&k)?;
    Ok(())
}

fn resolve_role(role: &str) -> String {
    match role.to_ascii_lowercase().as_str() {
        "current_user" | "user" | "current_role" | "session_user" => access::current().user.clone(),
        "public" => PUBLIC.to_string(),
        _ => role.to_string(),
    }
}

/// A mapping is made by the server's owner (or an administrator), or by
/// a role for itself when it may use the server (as PostgreSQL).
fn may_map(txn: &dyn KvTxn, s: &Server, role: &str) -> Result<()> {
    let who = access::current();
    if who.superuser || who.user == s.owner {
        return Ok(());
    }
    if role == who.user {
        return privileges::Checker::new().require(
            txn,
            Kind::Server,
            &s.name,
            privileges::USAGE,
            None,
        );
    }
    Err(Error::insufficient_privilege(format!(
        "must be owner of server {}",
        s.name
    )))
}

/// `CREATE FOREIGN TABLE [IF NOT EXISTS] name [(columns)] SERVER s
/// OPTIONS (…)`: its columns asked of the source when none are given.
pub fn create_table(
    txn: &mut dyn KvTxn,
    registry: &crate::ext::Registry,
    name: &str,
    columns: Vec<SourceColumn>,
    server_name: &str,
    options: &[(String, String)],
    if_not_exists: bool,
) -> Result<()> {
    if object_exists(&*txn, name)? {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::duplicate_table(format!(
            "relation \"{name}\" already exists"
        )));
    }
    crate::schemas::holds_new(&*txn, name)?;
    let s = existing_server(&*txn, server_name)?;
    privileges::Checker::new().require(
        &*txn,
        Kind::Server,
        server_name,
        privileges::USAGE,
        None,
    )?;
    check_written(&*txn, options)?;
    let mut t = ForeignTable {
        name: name.to_string(),
        server: server_name.to_string(),
        owner: access::current().user.clone(),
        columns,
        options: options.to_vec(),
    };
    let c = connector(&s.wrapper)?;
    let user = access::current().user.clone();
    let mapping = mapping_for(&*txn, server_name, &user)?;
    let o = layered(
        &*txn,
        &*c,
        &s,
        mapping.as_ref().map_or(&[][..], |m| &m.options[..]),
        &t.options,
        Some(&t.owner),
    )?;
    c.check(&o)?;
    let admin = access::current().superuser;
    for l in c.locations(&o) {
        allowed(&*txn, &l, admin)?;
    }
    if t.columns.is_empty() {
        let call = CallContext::new(&*txn, registry);
        let cx = context(&call, &*c, &o, admin)?;
        t.columns = c.columns(&cx, &o)?;
        if t.columns.is_empty() {
            return Err(Error::invalid_parameter(format!(
                "the source of foreign table \"{name}\" has no columns"
            )));
        }
    }
    let mut seen = Vec::new();
    for col in &t.columns {
        if seen.contains(&&col.name) {
            return Err(Error::duplicate_column(format!(
                "column \"{}\" specified more than once",
                col.name
            )));
        }
        seen.push(&col.name);
    }
    txn.put(&key(&TABLES, &[name]), &t.encode())?;
    Ok(())
}

/// `DROP FOREIGN TABLE [IF EXISTS] name`; its grants go with it.
pub fn drop_table(txn: &mut dyn KvTxn, name: &str, if_exists: bool) -> Result<()> {
    if table(&*txn, name)?.is_none() {
        if if_exists {
            return Ok(());
        }
        return Err(Error::undefined_table(format!(
            "foreign table \"{name}\" does not exist"
        )));
    }
    txn.delete(&key(&TABLES, &[name]))?;
    txn.delete(&key(&STATISTICS, &[name]))?;
    privileges::forget(txn, Kind::Table, name)
}

/// A foreign table's statistics, from its last `ANALYZE` (none when its
/// columns have changed since).
fn statistics(txn: &dyn KvTxn, t: &ForeignTable) -> Result<Option<crate::stats::TableStats>> {
    let Some(b) = txn.get(&key(&STATISTICS, &[&t.name]))? else {
        return Ok(None);
    };
    Ok(crate::stats::TableStats::decode(&b)
        .ok()
        .filter(|s| s.columns.len() == t.columns.len()))
}

/// `ANALYZE` of foreign table `name` (PLAN.md §M24.5 Y4): a sample of
/// its rows — chosen by the source where its connector samples
/// ([`Connector::sampling`]: PostgreSQL's `TABLESAMPLE`), else every row
/// read and sampled here — made into the statistics a local table's
/// `ANALYZE` makes (rows, NULLs, distinct values, histograms), kept for
/// the planner's estimates.  Needs `SELECT` on it.
pub fn analyze(
    txn: &mut dyn KvTxn,
    registry: &crate::ext::Registry,
    name: &str,
) -> Result<crate::stats::TableStats> {
    let t = table(&*txn, name)?.ok_or_else(|| {
        Error::undefined_table(format!("foreign table \"{name}\" does not exist"))
    })?;
    privileges::Checker::new().require(&*txn, Kind::Table, name, privileges::SELECT, None)?;
    let stats = {
        let call = CallContext::new(&*txn, registry);
        let mut source = Source::of_table(&*txn, &t)?;
        source.stats = None;
        let (c, o, admin) = source.opened(&call)?;
        let cx = context(&call, &*c, &o, admin)?;
        let size = crate::stats::SAMPLE;
        let chance = c.sampling(&cx, &o, size)?.filter(|p| *p > 0.0 && *p < 1.0);
        let request = Request {
            sample: chance,
            ..Request::default()
        };
        let mut seed = [0u8; 8];
        crate::datetime::random_bytes(&mut seed)?;
        let mut sample = crate::stats::Sample::new(size, u64::from_le_bytes(seed));
        for row in source.scan(&call, &request)? {
            let row = row?;
            sample.offer(|| Ok(row))?;
        }
        let seen = sample.seen();
        let rows = sample.into_rows();
        // Rows chosen there stand for 1/chance as many.
        let total = match chance {
            Some(p) => (seen as f64 / p).round() as u64,
            None => seen,
        };
        crate::stats::TableStats {
            rows: total,
            columns: (0..t.columns.len())
                .map(|i| crate::stats::column_stats(&rows, total, i))
                .collect(),
            groups: Vec::new(),
            dependencies: Vec::new(),
        }
    };
    txn.put(&key(&STATISTICS, &[name]), &stats.encode())?;
    Ok(stats)
}

/// Names an attachment cannot take: the schemas of nucleus's own.
pub(crate) const RESERVED_SCHEMAS: [&str; 5] = [
    "public",
    "pg_catalog",
    "information_schema",
    "nc_catalog",
    "recurring",
];

/// Attachment `name`.
pub fn attached(txn: &dyn KvTxn, name: &str) -> Result<Option<Attached>> {
    txn.get(&key(&ATTACHED, &[name]))?
        .map(|b| Attached::decode(&b))
        .transpose()
}

/// Every attachment, by name.
pub fn attachments(txn: &dyn KvTxn) -> Result<Vec<Attached>> {
    scan_prefix(txn, &ATTACHED)?
        .iter()
        .map(|b| Attached::decode(b))
        .collect()
}

/// `ATTACH SERVER s AS name [OPTIONS (schema 'remote', …)]`: the server's
/// USAGE needed; nothing asked of the server yet.
pub fn attach(
    txn: &mut dyn KvTxn,
    server_name: &str,
    name: &str,
    options: &[(String, String)],
    if_not_exists: bool,
) -> Result<()> {
    let s = existing_server(&*txn, server_name)?;
    privileges::Checker::new().require(
        &*txn,
        Kind::Server,
        server_name,
        privileges::USAGE,
        None,
    )?;
    if RESERVED_SCHEMAS.contains(&name) {
        return Err(Error::invalid_schema(format!(
            "\"{name}\" is a schema of nucleus's own: attach under another name"
        )));
    }
    if crate::schemas::get(&*txn, name)?.is_some() {
        return Err(Error::duplicate_schema(format!(
            "schema \"{name}\" already exists: attach under another name"
        )));
    }
    if attached(&*txn, name)?.is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(Error::duplicate_object(format!(
            "attachment \"{name}\" already exists"
        )));
    }
    check_written(&*txn, options)?;
    let c = connector(&s.wrapper)?;
    if writable_of(options)? && !c.writes() {
        return Err(Error::feature(format!(
            "{} servers are only read: option \"writable\" is not for them",
            s.wrapper
        )));
    }
    let rest = of_its_tables(options);
    let o = layered(&*txn, &*c, &s, &[], &rest, Some(&access::current().user))?;
    c.check(&o)?;
    let a = Attached {
        name: name.to_string(),
        server: server_name.to_string(),
        owner: access::current().user.clone(),
        options: options.to_vec(),
    };
    txn.put(&key(&ATTACHED, &[name]), &a.encode())?;
    Ok(())
}

/// `DETACH [IF EXISTS] name`: its maker's, or an administrator's.
pub fn detach(txn: &mut dyn KvTxn, name: &str, if_exists: bool) -> Result<()> {
    let Some(a) = attached(&*txn, name)? else {
        if if_exists {
            return Ok(());
        }
        return Err(Error::undefined_object(format!(
            "attachment \"{name}\" does not exist"
        )));
    };
    let who = access::current();
    if !who.superuser && who.user != a.owner {
        return Err(Error::insufficient_privilege(format!(
            "must be the owner of attachment {name}"
        )));
    }
    txn.delete(&key(&ATTACHED, &[name]))?;
    forget_attached(name);
    Ok(())
}

/// How long an attachment's remote tables are kept once asked.
const ATTACHED_KEPT: std::time::Duration = std::time::Duration::from_secs(60);

type KeptTables = HashMap<Vec<u8>, (std::time::Instant, Arc<Vec<RemoteTable>>)>;

/// The remote tables asked of attachments, by attachment, server, role
/// and mapping (any change asks again).
fn kept_tables() -> &'static std::sync::Mutex<KeptTables> {
    static K: OnceLock<std::sync::Mutex<KeptTables>> = OnceLock::new();
    K.get_or_init(Default::default)
}

fn forget_attached(name: &str) {
    let mut k = kept_tables().lock().unwrap_or_else(|e| e.into_inner());
    k.retain(|key, _| !key.starts_with(&key_of_attachment(name)));
}

fn key_of_attachment(name: &str) -> Vec<u8> {
    let mut k = name.as_bytes().to_vec();
    k.push(0);
    k
}

/// `42P01`: attachment `a`'s remote schema has no table `table`.
pub(crate) fn not_attached(a: &Attached, table: &str) -> Error {
    Error::undefined_table(format!("relation \"{}.{table}\" does not exist", a.name)).with_hint(
        format!(
            "{} is server {}'s schema {}: its tables are those it has",
            a.name,
            a.server,
            a.schema()
        ),
    )
}

/// The remote table `table` of attachment `a` as a source — `None` when
/// the remote schema has no such table.  Reading needs the server's
/// USAGE; the remote tables are asked of the server once a minute.
pub fn attached_source(call: &CallContext, a: &Attached, table: &str) -> Result<Option<Source>> {
    let txn = call.txn();
    let s = existing_server(txn, &a.server)?;
    privileges::Checker::new().require(txn, Kind::Server, &a.server, privileges::USAGE, None)?;
    let user = access::current().user.clone();
    let mapping = mapping_for(txn, &a.server, &user)?;
    let rest = of_its_tables(&a.options);
    let c = connector(&s.wrapper)?;
    let o = layered(
        txn,
        &*c,
        &s,
        mapping.as_ref().map_or(&[][..], |m| &m.options[..]),
        &rest,
        Some(&a.owner),
    )?;
    let admin = access::current().superuser;
    for l in c.locations(&o) {
        allowed(txn, &l, admin)?;
    }
    let mut k = key_of_attachment(&a.name);
    k.extend_from_slice(&a.encode());
    k.extend_from_slice(&s.encode());
    k.extend_from_slice(user.as_bytes());
    k.push(0);
    if let Some(m) = &mapping {
        k.extend_from_slice(&m.encode());
    }
    let now = std::time::Instant::now();
    let cached = {
        let mut g = kept_tables().lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|_, (at, _)| now.duration_since(*at) < ATTACHED_KEPT);
        g.get(&k).map(|(_, t)| t.clone())
    };
    let found = match cached {
        Some(t) => t,
        None => {
            let cx = context(call, &*c, &o, admin)?;
            let t = Arc::new(c.tables(&cx, &o, a.schema())?);
            let mut g = kept_tables().lock().unwrap_or_else(|e| e.into_inner());
            if g.len() >= 256 {
                g.clear();
            }
            g.insert(k, (now, t.clone()));
            t
        }
    };
    let Some(rt) = found.iter().find(|t| t.name == table) else {
        return Ok(None);
    };
    let mut options = rt.options.clone();
    for (k, v) in &rest {
        if !options.iter().any(|(n, _)| n == k) {
            options.push((k.clone(), v.clone()));
        }
    }
    Ok(Some(Source {
        name: format!("{}.{}", a.name, rt.name),
        wrapper: s.wrapper,
        server: Some(a.server.clone()),
        options,
        server_options: s.options,
        owner: Some(a.owner.clone()),
        columns: rt.columns.clone(),
        aggregate: None,
        join: None,
        stats: None,
    }))
}

/// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (…) | EXCEPT (…)] FROM SERVER
/// s INTO local [OPTIONS (…)]`: a foreign table for each of the remote
/// schema's tables, under its own name (one already there is an error,
/// as PostgreSQL's).  The names made.
pub fn import_schema(
    txn: &mut dyn KvTxn,
    registry: &crate::ext::Registry,
    remote: &str,
    server_name: &str,
    filter: &ImportFilter,
    into: &str,
    options: &[(String, String)],
) -> Result<Vec<String>> {
    crate::schemas::holds_new(&*txn, &crate::schemas::qualified(into, ""))?;
    let s = existing_server(&*txn, server_name)?;
    privileges::Checker::new().require(
        &*txn,
        Kind::Server,
        server_name,
        privileges::USAGE,
        None,
    )?;
    check_written(&*txn, options)?;
    let c = connector(&s.wrapper)?;
    let user = access::current().user.clone();
    let mapping = mapping_for(&*txn, server_name, &user)?;
    let o = layered(
        &*txn,
        &*c,
        &s,
        mapping.as_ref().map_or(&[][..], |m| &m.options[..]),
        options,
        Some(&user),
    )?;
    let admin = access::current().superuser;
    for l in c.locations(&o) {
        allowed(&*txn, &l, admin)?;
    }
    let found = {
        let call = CallContext::new(&*txn, registry);
        let cx = context(&call, &*c, &o, admin)?;
        c.tables(&cx, &o, remote)?
    };
    let mut made = Vec::new();
    for rt in found {
        let wanted = match filter {
            ImportFilter::All => true,
            ImportFilter::LimitTo(names) => names.contains(&rt.name),
            ImportFilter::Except(names) => !names.contains(&rt.name),
        };
        if !wanted {
            continue;
        }
        let name = crate::schemas::qualified(into, &rt.name);
        if object_exists(&*txn, &name)? {
            return Err(Error::duplicate_table(format!(
                "relation \"{name}\" already exists"
            )));
        }
        let mut topts = rt.options.clone();
        for (k, v) in options {
            if !topts.iter().any(|(n, _)| n == k) {
                topts.push((k.clone(), v.clone()));
            }
        }
        let t = ForeignTable {
            name,
            server: server_name.to_string(),
            owner: user.clone(),
            columns: rt.columns,
            options: topts,
        };
        txn.put(&key(&TABLES, &[&t.name]), &t.encode())?;
        made.push(t.name);
    }
    Ok(made)
}

/// Which remote tables `IMPORT FOREIGN SCHEMA` imports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportFilter {
    /// Every one.
    All,
    /// `LIMIT TO (…)`.
    LimitTo(Vec<String>),
    /// `EXCEPT (…)`.
    Except(Vec<String>),
}

/// `ALTER TABLE t OWNER TO role` of a foreign table; `false`: `name` is
/// none.
pub(crate) fn set_owner(txn: &mut dyn KvTxn, name: &str, to: &str) -> Result<bool> {
    let Some(mut t) = table(&*txn, name)? else {
        return Ok(false);
    };
    privileges::new_owner(txn, Kind::Table, name, &t.owner, to)?;
    t.owner = to.to_string();
    txn.put(&key(&TABLES, &[&t.name]), &t.encode())?;
    Ok(true)
}

/// A role renamed: its mappings follow.
pub fn rename_role(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut m in mappings(&*txn)?.into_iter().filter(|m| m.role == from) {
        txn.delete(&key(&MAPPINGS, &[&m.server, &m.role]))?;
        m.role = to.to_string();
        txn.put(&key(&MAPPINGS, &[&m.server, &m.role]), &m.encode())?;
    }
    for s in servers(&*txn)?.into_iter().filter(|s| s.owner == from) {
        let mut s = s;
        s.owner = to.to_string();
        txn.put(&key(&SERVERS, &[&s.name]), &s.encode())?;
    }
    for t in tables(&*txn)?.into_iter().filter(|t| t.owner == from) {
        let mut t = t;
        t.owner = to.to_string();
        txn.put(&key(&TABLES, &[&t.name]), &t.encode())?;
    }
    Ok(())
}

/// What `role` owns here, for `DROP ROLE` (`server s`, `foreign table t`).
pub fn owned_by(txn: &dyn KvTxn, role: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = servers(txn)?
        .into_iter()
        .filter(|s| s.owner == role)
        .map(|s| format!("server {}", s.name))
        .collect();
    out.extend(
        tables(txn)?
            .into_iter()
            .filter(|t| t.owner == role)
            .map(|t| format!("foreign table {}", t.name)),
    );
    out.extend(
        mappings(txn)?
            .into_iter()
            .filter(|m| m.role == role)
            .map(|m| format!("user mapping for {} on server {}", m.role, m.server)),
    );
    Ok(out)
}

// ---------------------------------------------------------------------
// What may be read
// ---------------------------------------------------------------------

/// What a reader may read: everything (an administrator), else what is
/// under the database's `external_roots` and `external_urls` when the
/// read began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    admin: bool,
    roots: Vec<String>,
    urls: Vec<String>,
}

fn list(txn: &dyn KvTxn, setting: &str) -> Vec<String> {
    crate::dbsettings::get(txn, setting)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

impl Policy {
    /// The current database's, for a reader who is an administrator or
    /// not.
    pub fn of(txn: &dyn KvTxn, admin: bool) -> Policy {
        Policy {
            admin,
            roots: if admin {
                Vec::new()
            } else {
                list(txn, "external_roots")
            },
            urls: if admin {
                Vec::new()
            } else {
                list(txn, "external_urls")
            },
        }
    }

    /// Whether the reader is an administrator (the server's own
    /// credentials, its environment's, are only theirs to use).
    pub fn admin(&self) -> bool {
        self.admin
    }

    /// Checks a location (`42501`).
    pub fn check(&self, l: &Location) -> Result<()> {
        if self.admin {
            return Ok(());
        }
        let (setting, what, kind, prefixes) = match l {
            Location::Path(p) => ("external_roots", p.as_str(), "file", &self.roots),
            Location::Url(u) => ("external_urls", u.as_str(), "URL", &self.urls),
        };
        if prefixes.iter().any(|p| under(what, p)) {
            return Ok(());
        }
        Err(Error::insufficient_privilege(format!(
            "reading the {kind} {what} is not allowed: it is not under the database's {setting}"
        ))
        .with_hint(format!(
            "an administrator lists it: ALTER DATABASE nucleus SET {setting} = '<prefix>, …'"
        )))
    }

    /// Whether a connection for `url` may go to a private, loopback or
    /// link-local address: an administrator's may, and a URL listed in
    /// `external_urls` may (the administrator listed it); else not (a
    /// user cannot make the server reach its own network).
    pub fn private_addresses(&self, url: &str) -> bool {
        self.admin || self.urls.iter().any(|p| under(url, p))
    }
}

/// Whether `what` is `prefix` or below it: a path below a directory, a
/// URL below a prefix — at a boundary (`/data` is not `/database`), and
/// never through `..`.
pub(crate) fn under(what: &str, prefix: &str) -> bool {
    if what.split(['/', '\\']).any(|seg| seg == "..") {
        return false;
    }
    let prefix = prefix.trim_end_matches('/');
    let lw = what.to_ascii_lowercase();
    let lp = prefix.to_ascii_lowercase();
    // A URL's scheme and host compare without case; the rest as written.
    let (w, p) = if lp.contains("://") {
        let host_end = |s: &str| {
            s.find("://")
                .map(|i| i + 3)
                .map_or(0, |i| s[i..].find('/').map_or(s.len(), |j| i + j))
        };
        let (wh, ph) = (host_end(what), host_end(prefix));
        if lw[..wh.min(lw.len())] != lp[..ph.min(lp.len())] {
            return false;
        }
        (&what[wh.min(what.len())..], &prefix[ph.min(prefix.len())..])
    } else {
        (what, prefix)
    };
    match w.strip_prefix(p) {
        Some(rest) => {
            p.is_empty() || rest.is_empty() || rest.starts_with('/') || rest.starts_with('?')
        }
        None => false,
    }
}

/// Checks a location: an administrator's any; anyone else's only under
/// the database's `external_roots` (paths) or `external_urls` (URLs).
pub fn allowed(txn: &dyn KvTxn, l: &Location, admin: bool) -> Result<()> {
    Policy::of(txn, admin).check(l)
}

/// Server `name`'s connector, and its options with the current role's
/// mapping — or why this server does not connect with those.  An error:
/// there is no such server, or the role may not use it.
#[allow(clippy::type_complexity)]
pub(crate) fn as_current(
    txn: &dyn KvTxn,
    name: &str,
) -> Result<(Arc<dyn Connector>, Result<Options>)> {
    let s = existing_server(txn, name)?;
    privileges::Checker::new().require(txn, Kind::Server, name, privileges::USAGE, None)?;
    let c = connector(&s.wrapper)?;
    let mapping = mapping_for(txn, name, &access::current().user)?;
    let login = mapping.as_ref().map_or(&[][..], |m| &m.options[..]);
    let o = layered(txn, &*c, &s, login, &[], None).and_then(|o| c.check(&o).map(|()| o));
    Ok((c, o))
}

/// Where `options` lead, as the audit log and an answer name it.
pub(crate) fn shown_address(c: &dyn Connector, options: &Options) -> Option<String> {
    c.locations(options).into_iter().next().map(|l| match l {
        Location::Url(u) => crate::audit::shown_place(&u),
        Location::Path(p) => p,
    })
}

/// `f` with a context to connect as `options` say, the places they lead to
/// allowed to the current role and noted for the audit log.
pub(crate) fn with_context<T>(
    call: &CallContext,
    c: &dyn Connector,
    options: &Options,
    f: &mut dyn FnMut(&Context) -> Result<T>,
) -> Result<T> {
    let admin = access::current().superuser;
    let cx = context(call, c, options, admin)?;
    for l in c.locations(options) {
        allowed(call.txn(), &l, admin)?;
        let (Location::Path(p) | Location::Url(p)) = &l;
        crate::audit::read_from(p);
    }
    f(&cx)
}

fn context<'a>(
    call: &'a CallContext<'a>,
    c: &dyn Connector,
    options: &Options,
    admin: bool,
) -> Result<Context<'a>> {
    crate::access::may_reach(crate::access::Reach::Remote, "another system or a file")?;
    if let how @ Some(_) = c.secured(options) {
        let to = shown_address(c, options).unwrap_or_else(|| c.name().to_string());
        secured_enough(call.txn(), how, &to)?;
    }
    let name = match options.get("secret") {
        Some(s) => Some(s.to_string()),
        None => scoped_secret(call.txn(), &c.locations(options))?,
    };
    let secret = match name {
        Some(s) => Some(crate::secrets::reveal(call.txn(), &s)?),
        None => None,
    };
    Ok(Context {
        call,
        secret,
        admin,
    })
}

// ---------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------

/// What a plan reads: a foreign table, or a file named in the statement.
#[derive(Clone, PartialEq)]
pub struct Source {
    /// The name `EXPLAIN` shows (the table's, the file's).
    pub name: String,
    /// Its connector.
    pub wrapper: String,
    /// The foreign table's server, or `None` for a file read by name.
    pub server: Option<String>,
    /// The table's options (a file's: its location and those given).
    pub options: Vec<(String, String)>,
    /// The server's options when the statement was planned (what bids
    /// and estimates are made from; a read takes them anew).
    pub server_options: Vec<(String, String)>,
    /// Who made the foreign table, or attached its schema.
    pub owner: Option<String>,
    /// Its columns.
    pub columns: Vec<SourceColumn>,
    /// Groups and aggregates its connector computes (§M24.5 Y4), and the
    /// columns it then returns (the groups', the aggregates').
    pub aggregate: Option<(Aggregation, Vec<SourceColumn>)>,
    /// Another table of its server joined to it there (§M24.5 Y4); its
    /// columns are then both tables'.
    pub join: Option<Join>,
    /// A foreign table's statistics, from its last `ANALYZE` (§M24.5 Y4).
    pub stats: Option<std::sync::Arc<crate::stats::TableStats>>,
}

impl std::fmt::Debug for Source {
    // Options may name places, never credentials (those are secrets): a
    // plan's debug form shows the name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Source({} using {})", self.name, self.wrapper)
    }
}

impl Source {
    /// A foreign table's.
    pub fn of_table(txn: &dyn KvTxn, t: &ForeignTable) -> Result<Source> {
        let s = existing_server(txn, &t.server)?;
        Ok(Source {
            name: t.name.clone(),
            wrapper: s.wrapper,
            server: Some(t.server.clone()),
            options: t.options.clone(),
            server_options: s.options,
            owner: Some(t.owner.clone()),
            columns: t.columns.clone(),
            aggregate: None,
            join: None,
            stats: statistics(txn, t)?.map(std::sync::Arc::new),
        })
    }

    /// A file read by name (`FROM 'x.csv'`, `read_csv('x.csv', …)`): its
    /// columns asked of the connector now.
    pub fn of_file(
        call: &CallContext,
        wrapper: &str,
        location: &str,
        options: Vec<(String, String)>,
    ) -> Result<Source> {
        let c = connector(wrapper)?;
        check_written(call.txn(), &options)?;
        let mut all = vec![("location".to_string(), location.to_string())];
        all.extend(options);
        let o = Options(all.clone());
        c.check(&o)?;
        let admin = access::current().superuser;
        for l in c.locations(&o) {
            allowed(call.txn(), &l, admin)?;
        }
        let cx = context(call, &*c, &o, admin)?;
        let columns = c.columns(&cx, &o)?;
        Ok(Source {
            name: location.to_string(),
            wrapper: c.name().to_ascii_lowercase(),
            server: None,
            options: all,
            server_options: Vec::new(),
            owner: None,
            columns,
            aggregate: None,
            join: None,
            stats: None,
        })
    }

    /// Its column names (the table's; a join's by their tables').
    pub fn names(&self) -> Vec<String> {
        match &self.join {
            None => self.columns.iter().map(|c| c.name.clone()).collect(),
            Some(j) => self
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let t = if i < j.left_width {
                        &self.name
                    } else {
                        &j.right_name
                    };
                    format!("{t}.{}", c.name)
                })
                .collect(),
        }
    }

    /// Whether its connector joins the table to another of its server
    /// as `join` says (no I/O); `columns` both tables'.
    pub fn joins(&self, columns: &[SourceColumn], join: &Join) -> bool {
        connector(&self.wrapper).is_ok_and(|c| c.joins(&self.plan_options(), columns, join))
    }

    /// The columns a read returns: the table's, or the groups' and the
    /// aggregates' when its connector aggregates.
    pub fn output(&self) -> &[SourceColumn] {
        match &self.aggregate {
            Some((_, out)) => out,
            None => &self.columns,
        }
    }

    /// Whether its connector computes `aggregation` (no I/O).
    pub fn aggregates(&self, aggregation: &Aggregation) -> bool {
        connector(&self.wrapper)
            .is_ok_and(|c| c.aggregates(&self.plan_options(), &self.columns, aggregation))
    }

    /// The options the connector plans with: the server's, then the
    /// table's (no mapping's: a plan is not a user's).
    fn plan_options(&self) -> Options {
        merged(&[&self.server_options, &self.options])
    }

    /// What its connector does with each of `conjuncts` (no I/O).
    pub fn bid(&self, conjuncts: &[Conjunct]) -> Vec<Support> {
        let Ok(c) = connector(&self.wrapper) else {
            return vec![Support::No; conjuncts.len()];
        };
        let o = self.plan_options();
        conjuncts
            .iter()
            .map(|cj| c.bid(&o, &self.columns, cj))
            .collect()
    }

    /// Whether its connector takes a top-n by `order` (no I/O).
    pub fn sorts(&self, order: &[Order]) -> bool {
        connector(&self.wrapper).is_ok_and(|c| c.sorts(&self.plan_options(), &self.columns, order))
    }

    /// Roughly how many rows it has: as many as its last whole read
    /// returned, else its connector's guess.
    pub fn estimate(&self) -> Option<f64> {
        if self.join.is_some() {
            return None;
        }
        if let Some(s) = &self.stats {
            return Some(s.rows as f64);
        }
        if let Some(n) = observed()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.identity())
        {
            return Some(*n as f64);
        }
        connector(&self.wrapper)
            .ok()?
            .estimate(&self.plan_options())
    }

    /// Its measured costs' key (PLAN.md §M24.5 Y9): its server's, else
    /// its connector's and name's.
    pub fn cost_key(&self) -> String {
        match &self.server {
            Some(s) => format!("server {s}"),
            None => format!("{} {}", self.wrapper, self.name),
        }
    }

    /// Its measured costs, when it was read before (in this process).
    pub fn cost(&self) -> Option<SourceCost> {
        costs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.cost_key())
            .copied()
    }

    /// What it reads, as a key: its connector, server and options.
    fn identity(&self) -> String {
        let mut k = format!(
            "{}\u{0}{}",
            self.wrapper,
            self.server.as_deref().unwrap_or("")
        );
        for (o, v) in &self.options {
            k.push('\u{0}');
            k.push_str(o);
            k.push('=');
            k.push_str(v);
        }
        k
    }

    /// Reads it as the current user: `SELECT` on a foreign table and
    /// `USAGE` on its server checked by the binder; here its user mapping,
    /// its locations, and the values' types (a connector's value of
    /// another type is cast, one that does not cast is an error).
    pub fn scan(&self, call: &CallContext, request: &Request) -> Result<Rows> {
        let (c, o, admin) = self.opened(call)?;
        let cx = context(call, &*c, &o, admin)?;
        let mut request = request.clone();
        if let Some((a, _)) = &self.aggregate {
            request.aggregate = Some(a.clone());
            request.columns = None;
        }
        request.join.clone_from(&self.join);
        let request = &request;
        let started = std::time::Instant::now();
        let rows = c.scan(&cx, &o, &self.columns, request)?;
        let types: Vec<DataType> = self.output().iter().map(|c| c.ty).collect();
        let names: Vec<String> = self.output().iter().map(|c| c.name.clone()).collect();
        let width = types.len();
        let source = self.name.clone();
        // A whole read's rows, counted for the next plans' estimates.
        let rows: Rows = Box::new(Observed {
            rows,
            // (Not a read of groups: they are not the table's rows.)
            key: (request.conjuncts.is_empty()
                && request.limit.is_none()
                && request.aggregate.is_none()
                && request.join.is_none()
                && request.sample.is_none())
            .then(|| self.identity()),
            count: 0,
            clock: Clock {
                key: self.cost_key(),
                started,
                first: None,
                inside: std::time::Duration::ZERO,
            },
        });
        Ok(Box::new(rows.map(move |r| {
            let mut row = r?;
            if row.len() != width {
                return Err(Error::internal(format!(
                    "the source of {source} returned a row of {} columns, not {width}",
                    row.len()
                )));
            }
            for (i, v) in row.iter_mut().enumerate() {
                if matches!(v, Value::Null) || v.data_type() == Some(types[i]) {
                    continue;
                }
                let taken = std::mem::replace(v, Value::Null);
                *v = taken.cast(types[i]).map_err(|e| {
                    Error::invalid_text(format!(
                        "column \"{}\" of {source}: {}",
                        names[i], e.message
                    ))
                })?;
            }
            Ok(row)
        })))
    }

    /// Whether its connector writes ([`Connector::writes`]).
    pub(crate) fn writes(&self) -> bool {
        connector(&self.wrapper).is_ok_and(|c| c.writes())
    }

    /// Makes `change` to it as the current user ([`Connector::modify`]):
    /// its user mapping and locations as a read's.
    /// The rows `more` asks back, each of the table's columns' types.
    pub fn modify(
        &self,
        call: &CallContext,
        change: &Change,
        more: &More,
    ) -> Result<(u64, Vec<crate::types::Row>)> {
        let (c, o, admin) = self.opened(call)?;
        let cx = context(call, &*c, &o, admin)?;
        let (n, mut rows) = c.modify_more(&cx, &o, &self.columns, change, more)?;
        for row in &mut rows {
            if row.len() != self.columns.len() {
                return Err(Error::internal(format!(
                    "the source of {} returned a row of {} columns, not {}",
                    self.name,
                    row.len(),
                    self.columns.len()
                )));
            }
            for (v, c) in row.iter_mut().zip(&self.columns) {
                if !matches!(v, Value::Null) && v.data_type() != Some(c.ty) {
                    *v = std::mem::replace(v, Value::Null).cast(c.ty)?;
                }
            }
        }
        Ok((n, rows))
    }

    /// Whether its connector may read it as columns (no I/O; not when it
    /// aggregates).
    pub fn batches(&self) -> bool {
        self.aggregate.is_none()
            && connector(&self.wrapper).is_ok_and(|c| c.batches(&self.plan_options()))
    }

    /// [`scan`](Self::scan) as columns ([`Connector::scan_columns`]): the
    /// same checks, the vectors' types checked (another type's values
    /// cast, as a row's are).  `None` when the connector reads it as rows
    /// only (or under a limit).
    pub fn scan_columns(&self, call: &CallContext, request: &Request) -> Result<Option<Vec<Part>>> {
        if request.limit.is_some() || self.aggregate.is_some() {
            return Ok(None);
        }
        let (c, o, admin) = self.opened(call)?;
        let cx = context(call, &*c, &o, admin)?;
        let started = std::time::Instant::now();
        let Some(parts) = c.scan_columns(&cx, &o, &self.columns, request)? else {
            return Ok(None);
        };
        let shared = std::sync::Arc::new(Columned {
            cost_key: self.cost_key(),
            started,
            first_ns: std::sync::atomic::AtomicU64::new(0),
            busy_ns: std::sync::atomic::AtomicU64::new(0),
            source: self.name.clone(),
            columns: self.columns.clone(),
            key: request.conjuncts.is_empty().then(|| self.identity()),
            rows: std::sync::atomic::AtomicU64::new(0),
            left: std::sync::atomic::AtomicUsize::new(parts.len()),
            failed: std::sync::atomic::AtomicBool::new(false),
        });
        if parts.is_empty() {
            shared.ended();
        }
        Ok(Some(
            parts
                .into_iter()
                .map(|p| -> Part {
                    Box::new(CheckedPart {
                        part: p,
                        shared: shared.clone(),
                        done: false,
                    })
                })
                .collect(),
        ))
    }

    /// Its connector, the options a read takes (the server's, the current
    /// user's mapping's, its own) with its locations checked, and whether
    /// the user is an administrator.
    fn opened(&self, call: &CallContext) -> Result<(Arc<dyn Connector>, Options, bool)> {
        let txn = call.txn();
        let c = connector(&self.wrapper)?;
        let who = access::current();
        let o = match &self.server {
            Some(name) => {
                let s = existing_server(txn, name)?;
                let m = mapping_for(txn, name, &who.user)?;
                layered(
                    txn,
                    &*c,
                    &s,
                    m.as_ref().map_or(&[][..], |m| &m.options[..]),
                    &self.options,
                    self.owner.as_deref(),
                )?
            }
            None => Options(self.options.clone()),
        };
        let locations = c.locations(&o);
        for l in &locations {
            allowed(txn, l, who.superuser)?;
            let (Location::Path(p) | Location::Url(p)) = l;
            crate::audit::read_from(p);
        }
        Ok((c, o, who.superuser))
    }
}

/// The secret `foreign_secrets` scopes to `locations` (§M24.5 Y3), for
/// a read that names none: the longest prefix any of them is under —
/// when the current user may use that secret, else none.
fn scoped_secret(txn: &dyn KvTxn, locations: &[Location]) -> Result<Option<String>> {
    let scopes = crate::dbsettings::get(txn, "foreign_secrets")?;
    if scopes.is_empty() {
        return Ok(None);
    }
    let mut best: Option<(&str, &str)> = None;
    for pair in scopes.split(',') {
        let Some((prefix, secret)) = pair.rsplit_once('=') else {
            continue;
        };
        let (prefix, secret) = (prefix.trim(), secret.trim());
        let applies = locations.iter().any(|l| {
            let (Location::Path(p) | Location::Url(p)) = l;
            under(p, prefix)
        });
        if applies && best.is_none_or(|(b, _)| prefix.len() > b.len()) {
            best = Some((prefix, secret));
        }
    }
    let Some((_, secret)) = best else {
        return Ok(None);
    };
    let usable = crate::secrets::get(txn, secret)?.is_some()
        && privileges::Checker::new()
            .require(txn, Kind::Secret, secret, privileges::USAGE, None)
            .is_ok();
    Ok(usable.then(|| secret.to_string()))
}

/// The rows each source's last whole read returned (PLAN.md §M24 X8: the
/// estimate corrected by what was measured), for this process.
fn observed() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    static O: OnceLock<std::sync::Mutex<HashMap<String, u64>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// A source's measured costs (PLAN.md §M24.5 Y9): what its reads took
/// until their first row, and a row after — moving averages of its last
/// reads, kept while the process runs.  The planner weighs a source's
/// rows by them ([`crate::optimizer`]'s join order).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceCost {
    /// Reads measured.
    pub reads: u64,
    /// Until a read's first row, µs.
    pub startup_us: f64,
    /// A row after it, µs (`None`: no read gave a second row).
    pub row_us: Option<f64>,
}

/// How much a new read moves a cost.
const COST_WEIGHT: f64 = 0.3;

fn costs() -> &'static std::sync::Mutex<HashMap<String, SourceCost>> {
    static C: OnceLock<std::sync::Mutex<HashMap<String, SourceCost>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// A read's times recorded: its first row after `startup`, then `row_us`
/// a row over `rows` rows (a per-row time of fewer than 16 rows is not
/// taken: their fetch is mostly the first's).
fn record_cost(key: String, startup: std::time::Duration, row_us: Option<f64>, rows: u64) {
    let startup_us = startup.as_secs_f64() * 1e6;
    let row_us = row_us.filter(|_| rows >= 16);
    let mut c = costs().lock().unwrap_or_else(|e| e.into_inner());
    if c.len() > 10_000 {
        c.clear();
    }
    let mix = |old: f64, new: f64| old + COST_WEIGHT * (new - old);
    c.entry(key)
        .and_modify(|k| {
            k.reads += 1;
            k.startup_us = mix(k.startup_us, startup_us);
            k.row_us = match (k.row_us, row_us) {
                (Some(o), Some(n)) => Some(mix(o, n)),
                (o, n) => n.or(o),
            };
        })
        .or_insert(SourceCost {
            reads: 1,
            startup_us,
            row_us,
        });
}

/// Every source's measured costs, by key (`nc_catalog.foreign_costs`).
pub fn source_costs() -> Vec<(String, SourceCost)> {
    let mut v: Vec<(String, SourceCost)> = costs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, c)| (k.clone(), *c))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// A source's rows, counted; the count kept when they end.
struct Observed {
    rows: Rows,
    key: Option<String>,
    count: u64,
    clock: Clock,
}

/// A read's times (PLAN.md §M24.5 Y9): until its first row, and inside
/// the source after it — not the time its rows spend above.
struct Clock {
    key: String,
    started: std::time::Instant,
    first: Option<std::time::Duration>,
    inside: std::time::Duration,
}

impl Drop for Observed {
    fn drop(&mut self) {
        if let Some(first) = self.clock.first {
            let rows = self.count.saturating_sub(1);
            record_cost(
                std::mem::take(&mut self.clock.key),
                first,
                (rows > 0).then(|| self.clock.inside.as_secs_f64() * 1e6 / rows as f64),
                rows,
            );
        }
    }
}

impl Iterator for Observed {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        let t = std::time::Instant::now();
        let r = self.rows.next();
        match self.clock.first {
            None if matches!(r, Some(Ok(_))) => {
                self.clock.first = Some(self.clock.started.elapsed())
            }
            Some(_) => self.clock.inside += t.elapsed(),
            None => {}
        }
        match &r {
            Some(Ok(_)) => self.count += 1,
            Some(Err(_)) => self.key = None,
            None => {
                if let Some(k) = self.key.take() {
                    let mut o = observed().lock().unwrap_or_else(|e| e.into_inner());
                    if o.len() > 10_000 {
                        o.clear();
                    }
                    o.insert(k, self.count);
                }
            }
        }
        r
    }
}

/// What the parts of a read as columns share: its counts, for the next
/// plans' estimates (as [`Observed`] counts a read as rows).
struct Columned {
    /// Its costs' key, when it began, its first batch's time (ns, 0: none
    /// yet) and its parts' time inside the source after (PLAN.md §M24.5
    /// Y9).
    cost_key: String,
    started: std::time::Instant,
    first_ns: std::sync::atomic::AtomicU64,
    busy_ns: std::sync::atomic::AtomicU64,
    source: String,
    columns: Vec<SourceColumn>,
    /// The source's identity, for a whole read.
    key: Option<String>,
    rows: std::sync::atomic::AtomicU64,
    /// Parts not ended yet.
    left: std::sync::atomic::AtomicUsize,
    failed: std::sync::atomic::AtomicBool,
}

impl Columned {
    /// Every part ended: the rows counted, unless one failed.
    fn ended(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let first = self.first_ns.load(Relaxed);
        if first > 0 && !self.failed.load(Relaxed) {
            let rows = self.rows.load(Relaxed);
            record_cost(
                self.cost_key.clone(),
                std::time::Duration::from_nanos(first),
                (rows > 0).then(|| self.busy_ns.load(Relaxed) as f64 / 1e3 / rows as f64),
                rows,
            );
        }
        if let Some(k) = &self.key
            && !self.failed.load(Relaxed)
        {
            let mut o = observed().lock().unwrap_or_else(|e| e.into_inner());
            if o.len() > 10_000 {
                o.clear();
            }
            o.insert(k.clone(), self.rows.load(Relaxed));
        }
    }

    /// `c` checked: a vector a column, each of its column's type (another
    /// type's values cast, the rows in play only, as a read as rows casts
    /// the rows it returns).
    fn checked(&self, mut c: Columns) -> Result<Columns> {
        let width = self.columns.len();
        if c.vectors.len() != width {
            return Err(Error::internal(format!(
                "the source of {} returned a batch of {} columns, not {width}",
                self.source,
                c.vectors.len()
            )));
        }
        if let Sel::Rows(r) = &c.sel
            && r.last().is_some_and(|&i| i as usize >= c.len)
        {
            return Err(Error::internal(format!(
                "the source of {} selected rows past its batch",
                self.source
            )));
        }
        for (i, v) in c.vectors.iter_mut().enumerate() {
            let ty = self.columns[i].ty;
            match fits(v, ty, c.len) {
                Some(true) => continue,
                Some(false) => {}
                None => {
                    return Err(Error::internal(format!(
                        "the source of {} returned a vector of another length",
                        self.source
                    )));
                }
            }
            let mut values = vec![Value::Null; c.len];
            for r in c.sel.iter() {
                let x = v.value(r);
                values[r] = if x.is_null() || x.data_type() == Some(ty) {
                    x
                } else {
                    x.cast(ty).map_err(|e| {
                        Error::invalid_text(format!(
                            "column \"{}\" of {}: {}",
                            self.columns[i].name, self.source, e.message
                        ))
                    })?
                };
            }
            *v = Vector::typed(values);
        }
        Ok(c)
    }
}

/// Whether `v` is a vector of `len` positions of type `ty`'s values as
/// the vectorized executor takes them (`None`: of another length).
fn fits(v: &Vector, ty: DataType, len: usize) -> Option<bool> {
    let n = |nulls: &Option<Vec<bool>>| nulls.as_ref().is_none_or(|n| n.len() == len);
    let (size, right) = match v {
        Vector::Const(x) => return Some(x.is_null() || x.data_type() == Some(ty)),
        Vector::Int(d, nulls) => (
            d.len() == len && n(nulls),
            matches!(
                ty,
                DataType::SmallInt | DataType::Integer | DataType::BigInt
            ),
        ),
        Vector::Float(d, nulls) => (d.len() == len && n(nulls), ty == DataType::Float),
        Vector::Bool(d, nulls) => (d.len() == len && n(nulls), ty == DataType::Bool),
        Vector::Text(o, b, nulls) | Vector::Char(o, b, nulls) => (
            o.len() == len + 1
                && n(nulls)
                && o.windows(2).all(|w| w[0] <= w[1])
                && o.last().is_some_and(|&e| e as usize <= b.len()),
            ty == if matches!(v, Vector::Char(..)) {
                DataType::Char
            } else {
                DataType::Text
            },
        ),
        Vector::Time(k, d, nulls) => (
            d.len() == len && n(nulls),
            matches!(
                (k, ty),
                (TimeKind::Date, DataType::Date)
                    | (TimeKind::Time, DataType::Time)
                    | (TimeKind::Timestamp, DataType::Timestamp)
                    | (TimeKind::TimestampTz, DataType::TimestampTz)
            ),
        ),
        Vector::Dec(_, m, nulls) => (m.len() == len && n(nulls), ty == DataType::Numeric),
        Vector::Values(vs) => (
            vs.len() == len,
            vs.iter().all(|x| x.is_null() || x.data_type() == Some(ty)),
        ),
        // (Only a store's scan hands dictionaries to the filter that asked.)
        Vector::Dict(_, c, _) => (c.len() == len, false),
    };
    size.then_some(right)
}

/// A part of a read as columns, its batches checked and counted.
struct CheckedPart {
    part: Part,
    shared: Arc<Columned>,
    done: bool,
}

impl Iterator for CheckedPart {
    type Item = Result<Columns>;

    fn next(&mut self) -> Option<Result<Columns>> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.done {
            return None;
        }
        let t = std::time::Instant::now();
        let next = self.part.next();
        let spent = t.elapsed().as_nanos() as u64;
        if matches!(next, Some(Ok(_))) {
            let since = (self.shared.started.elapsed().as_nanos() as u64).max(1);
            if self
                .shared
                .first_ns
                .compare_exchange(0, since, Relaxed, Relaxed)
                .is_err()
            {
                self.shared.busy_ns.fetch_add(spent, Relaxed);
            }
        }
        match next {
            Some(Ok(c)) => {
                let c = self.shared.checked(c);
                match &c {
                    Ok(c) => {
                        self.shared.rows.fetch_add(c.sel.len() as u64, Relaxed);
                    }
                    Err(_) => self.shared.failed.store(true, Relaxed),
                }
                Some(c)
            }
            Some(Err(e)) => {
                self.shared.failed.store(true, Relaxed);
                Some(Err(e))
            }
            None => {
                self.done = true;
                if self.shared.left.fetch_sub(1, Relaxed) == 1 {
                    self.shared.ended();
                }
                None
            }
        }
    }
}

/// The rows of `sel` whose values in `vectors` (a vector a column) match
/// every one of `conjuncts`: a connector's own test of the conjuncts it
/// bid exact, a batch at a time (as [`matches`] tests a row).
pub fn select(conjuncts: &[Conjunct], vectors: &[Vector], mut sel: Sel) -> Sel {
    for c in conjuncts {
        if sel.is_empty() {
            break;
        }
        sel = selected(c, &vectors[c.column()], &sel);
    }
    sel
}

/// The rows of `sel` whose values in `v` match `c`.
fn selected(c: &Conjunct, v: &Vector, sel: &Sel) -> Sel {
    fn keep(sel: &Sel, mut f: impl FnMut(usize) -> bool) -> Sel {
        Sel::Rows(sel.iter().filter(|&i| f(i)).map(|i| i as u32).collect())
    }
    let nulls = v.nulls();
    let null = |i: usize| nulls.is_some_and(|n| n[i]);
    match (c, v) {
        (Conjunct::IsNull { negated, .. }, _) => keep(sel, |i| v.is_null(i) != *negated),
        (
            Conjunct::Compare {
                op,
                value: Value::Int(x),
                ..
            },
            Vector::Int(d, _),
        ) => keep(sel, |i| !null(i) && op.holds(d[i].cmp(x))),
        (
            Conjunct::Compare {
                op,
                value: Value::Float(x),
                ..
            },
            Vector::Float(d, _),
        ) => keep(sel, |i| {
            !null(i) && op.holds(crate::types::total_cmp(d[i], *x))
        }),
        (
            Conjunct::Compare {
                op,
                value: Value::Text(x),
                ..
            },
            Vector::Text(o, b, _),
        ) => keep(sel, |i| {
            !null(i) && op.holds(b[o[i] as usize..o[i + 1] as usize].cmp(x.as_bytes()))
        }),
        (Conjunct::Compare { op, value, .. }, Vector::Time(k, d, _))
            if TimeKind::of(value).is_some_and(|(kv, _)| kv == *k) =>
        {
            let x = TimeKind::of(value).map_or(0, |(_, x)| x);
            keep(sel, |i| !null(i) && op.holds(d[i].cmp(&x)))
        }
        (Conjunct::In { values, .. }, Vector::Int(d, _))
            if values.iter().all(|x| matches!(x, Value::Int(_))) =>
        {
            let set: std::collections::HashSet<i64> = values
                .iter()
                .filter_map(|x| match x {
                    Value::Int(i) => Some(*i),
                    _ => None,
                })
                .collect();
            keep(sel, |i| !null(i) && set.contains(&d[i]))
        }
        (Conjunct::In { values, .. }, Vector::Text(o, b, _))
            if values.iter().all(|x| matches!(x, Value::Text(_))) =>
        {
            let set: std::collections::HashSet<&[u8]> = values
                .iter()
                .filter_map(|x| match x {
                    Value::Text(s) => Some(s.as_bytes()),
                    _ => None,
                })
                .collect();
            keep(sel, |i| {
                !null(i) && set.contains(&b[o[i] as usize..o[i + 1] as usize])
            })
        }
        _ => keep(sel, |i| holds(c, &v.value(i))),
    }
}

// ---------------------------------------------------------------------
// Conditions as conjuncts
// ---------------------------------------------------------------------

/// `e` (over a foreign table's columns) as a conjunct a connector is
/// offered, if it is one: a column against constants.
pub(crate) fn conjunct(e: &crate::expr::Expr, columns: &[SourceColumn]) -> Option<Conjunct> {
    use crate::ast::BinaryOp;
    use crate::expr::Expr;
    let constant = |e: &Expr, ty: DataType| -> Option<Value> {
        match e {
            Expr::Literal(Value::Null) => None,
            Expr::Literal(v) if v.data_type() == Some(ty) => Some(v.clone()),
            Expr::Literal(v) => v
                .clone()
                .cast(ty)
                .ok()
                .filter(|v| !matches!(v, Value::Null)),
            _ => None,
        }
    };
    let column = |e: &Expr| -> Option<usize> {
        match e {
            Expr::Column(c) if *c < columns.len() => Some(*c),
            _ => None,
        }
    };
    match e {
        Expr::Binary(op, l, r) => {
            let op = match op {
                BinaryOp::Eq => Op::Eq,
                BinaryOp::NotEq => Op::Ne,
                BinaryOp::Lt => Op::Lt,
                BinaryOp::LtEq => Op::Le,
                BinaryOp::Gt => Op::Gt,
                BinaryOp::GtEq => Op::Ge,
                _ => return None,
            };
            let flip = |op: Op| match op {
                Op::Lt => Op::Gt,
                Op::Le => Op::Ge,
                Op::Gt => Op::Lt,
                Op::Ge => Op::Le,
                o => o,
            };
            if let Some(c) = column(l) {
                let value = constant(r, columns[c].ty)?;
                return Some(Conjunct::Compare {
                    column: c,
                    op,
                    value,
                });
            }
            let c = column(r)?;
            let value = constant(l, columns[c].ty)?;
            Some(Conjunct::Compare {
                column: c,
                op: flip(op),
                value,
            })
        }
        Expr::IsNull(x, negated) => Some(Conjunct::IsNull {
            column: column(x)?,
            negated: *negated,
        }),
        Expr::InList(x, list, false) => {
            let c = column(x)?;
            let values = list
                .iter()
                .map(|v| constant(v, columns[c].ty))
                .collect::<Option<Vec<_>>>()?;
            Some(Conjunct::In { column: c, values })
        }
        Expr::Like {
            expr,
            pattern,
            negated: false,
            case_insensitive,
        } => {
            let c = column(expr)?;
            if columns[c].ty != DataType::Text {
                return None;
            }
            match &**pattern {
                Expr::Literal(Value::Text(p)) => Some(Conjunct::Like {
                    column: c,
                    pattern: p.clone(),
                    case_insensitive: *case_insensitive,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether a value matches a conjunct (a connector's own check, after
/// the values are read: `Support::Exact` by filtering).
pub fn matches(c: &Conjunct, row: &[Value]) -> bool {
    holds(c, &row[c.column()])
}

/// Whether a value of the conjunct's column matches it.
fn holds(c: &Conjunct, v: &Value) -> bool {
    match c {
        Conjunct::IsNull { negated, .. } => matches!(v, Value::Null) != *negated,
        _ if matches!(v, Value::Null) => false,
        Conjunct::Compare { op, value, .. } => cmp(v, value).is_some_and(|o| op.holds(o)),
        Conjunct::In { values, .. } => values
            .iter()
            .any(|x| cmp(v, x) == Some(std::cmp::Ordering::Equal)),
        Conjunct::Like {
            pattern,
            case_insensitive,
            ..
        } => match v {
            Value::Text(s) if *case_insensitive => {
                crate::expr::like(&s.to_lowercase(), &pattern.to_lowercase())
            }
            Value::Text(s) => crate::expr::like(s, pattern),
            _ => false,
        },
        Conjunct::Bloom { filter, .. } => filter.may_contain(v),
    }
}

/// A conjunct's range for a column's minimum and maximum (a file's
/// statistics): whether rows in `[min, max]` may match — `false` only
/// when none can.
pub fn may_match(c: &Conjunct, min: &Value, max: &Value, nulls: Option<u64>, rows: u64) -> bool {
    use std::cmp::Ordering::*;
    let all_null = nulls == Some(rows) && rows > 0;
    match c {
        Conjunct::IsNull { negated: false, .. } => nulls != Some(0),
        Conjunct::IsNull { negated: true, .. } => !all_null,
        _ if all_null => false,
        _ if matches!(min, Value::Null) || matches!(max, Value::Null) => true,
        Conjunct::Compare { op, value, .. } => {
            let (Some(lo), Some(hi)) = (cmp(value, min), cmp(value, max)) else {
                return true;
            };
            match op {
                Op::Eq => lo != Less && hi != Greater,
                Op::Ne => !(lo == Equal && hi == Equal),
                Op::Lt => cmp(min, value) == Some(Less),
                Op::Le => lo != Less,
                Op::Gt => cmp(max, value) == Some(Greater),
                Op::Ge => hi != Greater,
            }
        }
        Conjunct::In { values, .. } => values.iter().any(|v| {
            !matches!(
                (cmp(v, min), cmp(v, max)),
                (Some(Less), _) | (_, Some(Greater))
            )
        }),
        Conjunct::Like { .. } | Conjunct::Bloom { .. } => true,
    }
}

/// Two values compared as SQL does (`None`: incomparable or NULL).
fn cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    a.sql_cmp(b).ok().flatten()
}

// ---------------------------------------------------------------------
// A join's keys sent to a foreign scan (PLAN.md §M24 X8)
// ---------------------------------------------------------------------

/// Up to this many distinct keys are sent as `IN (…)`; more, as their
/// range and a Bloom filter of them.
pub(crate) const BIND_LIST: usize = 1000;

/// Up to this many distinct keys make a Bloom filter (a bind join's local
/// side is read only so far: `exec`'s `BIND_ROWS`); more, the range alone.
pub(crate) const BIND_FILTER: usize = 100_000;

/// The foreign scans `col` of `plan`'s rows comes from unchanged, with
/// nothing between that keeps a row a join would drop: each scan and its
/// column.
fn foreign_sources<'p>(
    plan: &'p crate::plan::Plan,
    col: usize,
    out: &mut Vec<(&'p crate::plan::Plan, usize)>,
) -> bool {
    use crate::plan::{JoinType, Plan};
    match plan {
        Plan::Foreign { source, .. } if source.aggregate.is_some() => false,
        Plan::Foreign { .. } => {
            out.push((plan, col));
            true
        }
        Plan::Filter { input, .. }
        | Plan::Secure { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Distinct { input } => foreign_sources(input, col, out),
        Plan::Project { input, exprs } => match exprs.get(col) {
            Some(crate::expr::Expr::Column(c)) => foreign_sources(input, *c, out),
            _ => false,
        },
        Plan::Join {
            left, right, kind, ..
        } => {
            let lw = left.width();
            match kind {
                JoinType::Inner if col >= lw => foreign_sources(right, col - lw, out),
                JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti if col < lw => {
                    foreign_sources(left, col, out)
                }
                _ => false,
            }
        }
        Plan::Append { inputs, .. } => inputs.iter().all(|p| foreign_sources(p, col, out)),
        _ => false,
    }
}

/// Whether a key of `plan` (its columns `keys`) comes from a foreign scan.
pub(crate) fn feeds_foreign(plan: &crate::plan::Plan, keys: &[crate::expr::Expr]) -> bool {
    keys.iter().any(|k| {
        let mut out = Vec::new();
        matches!(k, crate::expr::Expr::Column(c) if foreign_sources(plan, *c, &mut out) && !out.is_empty())
    })
}

/// The distinct values of each key over `rows` (a row with a NULL key
/// left out: it joins nothing), each list cut past `BIND_FILTER`, with
/// each key's least and greatest — `None` for a key whose values did not
/// evaluate or compare.
pub(crate) struct KeySet {
    values: Vec<Value>,
    min: Option<Value>,
    max: Option<Value>,
    over: bool,
}

pub(crate) fn key_sets<'r>(
    rows: impl Iterator<Item = Result<std::borrow::Cow<'r, Row>>>,
    keys: &[crate::expr::Expr],
    ctx: &crate::expr::Ctx,
    outer: Option<&crate::expr::Env>,
) -> Vec<Option<KeySet>> {
    let mut out: Vec<Option<KeySet>> = (0..keys.len())
        .map(|_| {
            Some(KeySet {
                values: Vec::new(),
                min: None,
                max: None,
                over: false,
            })
        })
        .collect();
    let mut seen: Vec<std::collections::HashSet<Value>> =
        vec![std::collections::HashSet::new(); keys.len()];
    for r in rows {
        let Ok(r) = r else {
            return (0..keys.len()).map(|_| None).collect();
        };
        let e = crate::exec::env(&r, ctx, outer);
        let Ok(vals) = keys.iter().map(|k| k.eval(&e)).collect::<Result<Vec<_>>>() else {
            return (0..keys.len()).map(|_| None).collect();
        };
        if vals.iter().any(Value::is_null) {
            continue;
        }
        for ((v, slot), seen) in vals.into_iter().zip(out.iter_mut()).zip(seen.iter_mut()) {
            let Some(set) = slot else { continue };
            if set.min.as_ref().is_none_or(|m| v.sort_cmp(m).is_lt()) {
                set.min = Some(v.clone());
            }
            if set.max.as_ref().is_none_or(|m| v.sort_cmp(m).is_gt()) {
                set.max = Some(v.clone());
            }
            if !set.over && seen.insert(v.clone()) {
                if set.values.len() == BIND_FILTER {
                    set.over = true;
                    set.values = Vec::new();
                    seen.clear();
                } else {
                    set.values.push(v);
                }
            }
        }
    }
    out
}

/// The conjuncts that send `set` for a foreign scan's column of type `ty`:
/// `IN (…)` while few, else the range; none when a value does not cast.
fn key_conjuncts(set: &KeySet, column: usize, ty: DataType) -> Vec<Conjunct> {
    let cast = |v: &Value| v.clone().cast(ty).ok().filter(|v| !v.is_null());
    let Some(min) = set.min.as_ref() else {
        // No key at all: nothing joins — an empty IN keeps no row.
        return vec![Conjunct::In {
            column,
            values: Vec::new(),
        }];
    };
    if !set.over && set.values.len() <= BIND_LIST {
        let values: Option<Vec<Value>> = set.values.iter().map(cast).collect();
        return values.map_or_else(Vec::new, |values| vec![Conjunct::In { column, values }]);
    }
    let mut out = match (cast(min), set.max.as_ref().and_then(cast)) {
        (Some(lo), Some(hi)) => vec![
            Conjunct::Compare {
                column,
                op: Op::Ge,
                value: lo,
            },
            Conjunct::Compare {
                column,
                op: Op::Le,
                value: hi,
            },
        ],
        _ => Vec::new(),
    };
    if !set.over {
        let values: Option<Vec<Value>> = set.values.iter().map(cast).collect();
        if let Some(values) = values {
            out.push(Conjunct::Bloom {
                column,
                filter: KeyFilter::of(ty, &values),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------
// A join's many keys as a Bloom filter (PLAN.md §M24.5 Y9)
// ---------------------------------------------------------------------

/// A key's bits in a [`KeyFilter`]: about 0.5 % of other values pass.
const FILTER_BITS_PER_KEY: usize = 12;

/// Odd salts, a bit of a block's word each (Parquet's split-block
/// filter's, so its layout is one known elsewhere).
const FILTER_SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// A set of keys as a split-block Bloom filter (Putze, Sanders and
/// Singler's cache-efficient blocked filters, in Parquet's layout):
/// 256-bit blocks of eight 32-bit little-endian words; a key's
/// [`crate::stablehash::hash_value`] — the same on every machine and
/// version — picks a block by its high 32 bits and a bit in each word by
/// its low 32 bits times a salt.  Its keys are of one type (`ty`): a
/// value tested is first cast to it.  `bloom_contains(filter, value)`
/// tests a value where the filter was sent (another nucleus).
#[derive(Clone, PartialEq)]
pub struct KeyFilter {
    ty: DataType,
    bytes: Arc<[u8]>,
    keys: usize,
}

impl std::fmt::Debug for KeyFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "KeyFilter({} keys, {} bytes)",
            self.keys,
            self.bytes.len()
        )
    }
}

impl KeyFilter {
    /// The filter of `keys`, values of `ty` (none NULL).
    pub fn of(ty: DataType, keys: &[Value]) -> KeyFilter {
        let blocks = (keys.len() * FILTER_BITS_PER_KEY).div_ceil(256).max(1);
        let mut words = vec![0u32; blocks * 8];
        for k in keys {
            let h = crate::stablehash::hash_value(k);
            let (i, x) = filter_block(h, blocks);
            for (w, s) in words[i * 8..i * 8 + 8].iter_mut().zip(FILTER_SALT) {
                *w |= 1 << (x.wrapping_mul(s) >> 27);
            }
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        KeyFilter {
            ty,
            bytes: bytes.into(),
            keys: keys.len(),
        }
    }

    /// Its keys' type.
    pub fn ty(&self) -> DataType {
        self.ty
    }

    /// Its bytes: what is sent, and what `bloom_contains` takes.
    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    /// How many keys made it.
    pub fn keys(&self) -> usize {
        self.keys
    }

    /// Whether `v` may be one of its keys (`false`: certainly not; a value
    /// that does not cast to its type: may).
    pub fn may_contain(&self, v: &Value) -> bool {
        if v.is_null() {
            return false;
        }
        let h = if v.data_type() == Some(self.ty) {
            crate::stablehash::hash_value(v)
        } else {
            match v.clone().cast(self.ty) {
                Ok(c) if !c.is_null() => crate::stablehash::hash_value(&c),
                _ => return true,
            }
        };
        filter_has(&self.bytes, h).unwrap_or(true)
    }
}

/// The block (of `blocks`) a hash goes to, and the word bits' source.
fn filter_block(h: u64, blocks: usize) -> (usize, u32) {
    ((((h >> 32) * blocks as u64) >> 32) as usize, h as u32)
}

/// Whether a filter's `bytes` may hold hash `h` — `None` when they are not
/// a filter (empty, or not whole blocks).
pub fn filter_has(bytes: &[u8], h: u64) -> Option<bool> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(32) {
        return None;
    }
    let (i, x) = filter_block(h, bytes.len() / 32);
    let block = &bytes[i * 32..i * 32 + 32];
    Some(FILTER_SALT.iter().enumerate().all(|(j, &s)| {
        let w = u32::from_le_bytes(block[j * 4..j * 4 + 4].try_into().unwrap());
        w & (1 << (x.wrapping_mul(s) >> 27)) != 0
    }))
}

/// `bloom_contains(filter bytea, value)`: whether `value` may be one of
/// the keys of a [`KeyFilter`]'s bytes (`false`: certainly not) — how
/// another nucleus tests the filter a join's keys were sent as.
struct BloomContains;

impl crate::ext::ScalarFunction for BloomContains {
    fn name(&self) -> &str {
        "bloom_contains"
    }
    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        2..=2
    }
    fn resolve(&self, args: &[crate::ext::ArgInfo]) -> Result<crate::ext::Signature> {
        use crate::ext::{Arg, Returns, Signature};
        if args[0].ty.is_some_and(|t| t != DataType::Bytea) {
            return Err(Error::undefined_function(format!(
                "function bloom_contains({}, …) does not exist",
                args[0].ty.unwrap()
            ))
            .with_hint("bloom_contains takes a filter's bytes (bytea) and a value."));
        }
        Ok(Signature::new(
            vec![Arg::Untyped(DataType::Bytea), Arg::Keep],
            Returns::Type(Some(DataType::Bool)),
        ))
    }
    fn volatility(&self) -> crate::ext::Volatility {
        crate::ext::Volatility::Immutable
    }
    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let Value::Bytea(b) = &args[0] else {
            return Ok(Value::Null);
        };
        if args[1].is_null() {
            return Ok(Value::Bool(false));
        }
        filter_has(b, crate::stablehash::hash_value(&args[1]))
            .map(Value::Bool)
            .ok_or_else(|| {
                Error::invalid_parameter("a Bloom filter's bytes are whole 32-byte blocks")
            })
    }
}

/// Registers `bloom_contains`.
pub(crate) fn register_functions(r: &mut crate::ext::Registry) -> Result<()> {
    r.add_function(&["bloom_contains"], Arc::new(BloomContains))
}

/// Hands a join's keys (`sets`, of its side's `keys`) to the foreign scans
/// below `side` they meet: each scan sends them where its connector bids
/// (a bind join's keys, a dynamic filter) — the join drops the rest anyway.
pub(crate) fn bind_keys(
    ctx: &crate::expr::Ctx,
    side: &crate::plan::Plan,
    keys: &[crate::expr::Expr],
    sets: &[Option<KeySet>],
) {
    let mut registry = ctx.foreign_keys.borrow_mut();
    for (key, set) in keys.iter().zip(sets) {
        let (crate::expr::Expr::Column(c), Some(set)) = (key, set) else {
            continue;
        };
        let mut scans = Vec::new();
        if !foreign_sources(side, *c, &mut scans) {
            continue;
        }
        for (node, col) in scans {
            let crate::plan::Plan::Foreign { source, .. } = node else {
                continue;
            };
            let scan = node as *const crate::plan::Plan as usize;
            let Some(ty) = source.columns.get(col).map(|c| c.ty) else {
                continue;
            };
            let sent = key_conjuncts(set, col, ty);
            let bids = source.bid(&sent);
            let entry = registry.entry(scan).or_default();
            entry.retain(|c| c.column() != col);
            for (c, b) in sent.into_iter().zip(bids) {
                if b != Support::No {
                    entry.push(c);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_filter_keeps_its_keys_and_few_others() {
        let keys: Vec<Value> = (1..=50_000).map(|g| Value::Int(g * 20)).collect();
        let f = KeyFilter::of(DataType::BigInt, &keys);
        assert_eq!(f.bytes().len(), 75_008);
        assert!(keys.iter().all(|k| f.may_contain(k)));
        let others = (1..=1_000_000i64)
            .filter(|i| i % 20 != 0 && f.may_contain(&Value::Int(*i)))
            .count();
        // 0.53 % measured; Bloom's bound for 12 bits a key, blocked: ~1 %.
        assert!(others < 9_500, "{others} of 950000 pass");
        assert!(!f.may_contain(&Value::Null));
        // The bytes alone, as another nucleus tests them.
        let h = crate::stablehash::hash_value(&Value::Int(40));
        assert_eq!(filter_has(f.bytes(), h), Some(true));
        assert_eq!(filter_has(&f.bytes()[..31], h), None);
        assert_eq!(filter_has(&[], h), None);
        // No keys: one empty block, nothing passes.
        let none = KeyFilter::of(DataType::Text, &[]);
        assert_eq!(none.bytes().len(), 32);
        assert!(!none.may_contain(&Value::Text("x".into())));
    }
}
