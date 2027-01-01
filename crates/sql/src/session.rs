// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A SQL session: runs statements, with PostgreSQL's transaction rules.
//!
//! - Outside `BEGIN`, each statement runs in its own transaction
//!   (autocommit) and is retried on a serialization conflict, up to 10
//!   times — safe because the statement is all the transaction does.
//! - Inside `BEGIN … COMMIT`, an error aborts the transaction: later
//!   statements fail with `25P02` until `ROLLBACK` (or `COMMIT`, which then
//!   rolls back), or `ROLLBACK TO` a savepoint set before it.  A conflict at
//!   `COMMIT` is `40001`; the client retries.
//! - The KV transaction starts with the first statement after `BEGIN`, so
//!   `SET TRANSACTION` may follow `BEGIN`.
//! - DDL is transactional: the catalog lives in the same store.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use nucleus_kv::{Isolation, Kv, KvTxn, TxnOptions};

use crate::ast::{AsOf, IsolationLevel, Statement, TableConstraint, TxnMode};
use crate::binder::{Binder, GivenCte, Scope};
use crate::catalog::{self, Column, Index, Table};
use crate::dml;
use crate::error::{Error, Result};
use crate::exec;
use crate::expr::Ctx;
use crate::ext::Registry;
use crate::optimizer::optimize;
use crate::parser::{parse, parse_expr};
use crate::schemas::{self, beside, plain};
use crate::types::{DataType, Row, Value};

/// A statement's parameter types and result columns.
type Described = (Vec<Option<DataType>>, Option<Vec<OutColumn>>);

/// A result column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutColumn {
    /// Name.
    pub name: String,
    /// Type (`text` when unknown).
    pub ty: DataType,
    /// Known never to be `NULL` ([`crate::binder::ScopeCol::not_null`]).
    pub not_null: bool,
}

/// What a statement returns.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// Rows.
    Rows {
        /// The columns.
        columns: Vec<OutColumn>,
        /// The rows.
        rows: Vec<Row>,
    },
    /// A command tag: `CREATE TABLE`, `INSERT 0 3`, `BEGIN`, …
    Command(String),
}

/// Where a statement's rows go ([`Session::run_into`]): a query's as the
/// executor produces them, so a result never has to fit in memory; any
/// other statement's (`RETURNING`, `SHOW`, `EXPLAIN`) once it is done.  And
/// where `COPY … FROM STDIN` takes its data from: the client, through the
/// front end.
pub trait Sink {
    /// The result's columns, before its first row (a statement without
    /// rows calls neither).
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()>;
    /// The next row.  `Break`: neither it nor any after it is wanted — the
    /// statement ends there, as if its result had.  An error stops the
    /// statement with it.
    fn row(&mut self, row: Row) -> Result<ControlFlow<()>>;

    /// Whether it takes a query's rows as [`batch`](Sink::batch)es of
    /// columns when the executor has them so (a columnar result: no value
    /// per cell).  No by default.
    fn takes_batches(&self) -> bool {
        false
    }

    /// The next rows, as a batch of columns (its rows in play, in order):
    /// [`row`](Sink::row) for each by default.  `Break(k)`: the batch's
    /// first `k` rows were taken, and no more are wanted.
    fn batch(&mut self, batch: &crate::vector::Batch) -> Result<ControlFlow<usize>> {
        for (k, i) in batch.sel.iter().enumerate() {
            if self.row(batch.row(i))?.is_break() {
                return Ok(ControlFlow::Break(k));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// `COPY … FROM STDIN` begins: the columns its data holds.  A front end
    /// that cannot take data from its client refuses (the default).
    fn copy_in(&mut self, _columns: &[OutColumn]) -> Result<()> {
        Err(Error::feature(
            "COPY FROM STDIN needs a client that sends the data (a driver's copy, or ncsql's \\copy)",
        ))
    }

    /// The next piece of `COPY`'s data; `None` at its end.
    fn copy_data(&mut self) -> Result<Option<crate::copy::Chunk>> {
        Ok(None)
    }

    /// `COPY … TO STDOUT` begins: the columns of the data it sends.  By
    /// default its lines come as rows of one text column, `copy`; a front
    /// end that passes data to its client as it is (PostgreSQL's
    /// `CopyOut`) takes them so instead.
    fn copy_out(&mut self, _columns: &[OutColumn]) -> Result<()> {
        self.columns(&[OutColumn {
            name: "copy".into(),
            ty: DataType::Text,
            not_null: true,
        }])
    }

    /// A line of `COPY … TO`'s data, its end of line (`\n`) included.
    /// `Break`: no more is wanted.
    fn copy_line(&mut self, mut line: String) -> Result<ControlFlow<()>> {
        line.pop();
        self.row(vec![Value::Text(line)])
    }
}

/// A sink keeping the whole result: what [`Session::run`] returns.
#[derive(Default)]
pub(crate) struct Collect {
    pub(crate) columns: Option<Vec<OutColumn>>,
    pub(crate) rows: Vec<Row>,
}

impl Sink for Collect {
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.columns = Some(columns.to_vec());
        Ok(())
    }
    fn row(&mut self, row: Row) -> Result<ControlFlow<()>> {
        self.rows.push(row);
        Ok(ControlFlow::Continue(()))
    }
}

/// A sink counting what passes to another: whether anything did (a
/// statement that sent part of its result is not retried) and the rows,
/// for the statement statistics.
struct Counted<'s> {
    sink: &'s mut dyn Sink,
    started: bool,
    rows: u64,
    /// The ids returned, for a read record: the `id` column's position
    /// and its values.
    cited: Option<(Option<usize>, Vec<String>)>,
}

impl Counted<'_> {
    fn cite(&mut self, row: &[Value]) {
        if let Some((Some(c), ids)) = self.cited.as_mut()
            && ids.len() < READ_IDS
            && let Some(v) = row.get(*c)
        {
            ids.push(v.render());
        }
    }
}

impl Sink for Counted<'_> {
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.started = true;
        if let Some((c, ids)) = self.cited.as_mut() {
            // (A retried statement starts again.)
            *c = columns.iter().position(|c| c.name == "id");
            ids.clear();
        }
        self.sink.columns(columns)
    }
    fn copy_in(&mut self, columns: &[OutColumn]) -> Result<()> {
        // (Data taken from the client cannot be taken again: no retry.)
        self.started = true;
        self.sink.copy_in(columns)
    }
    fn copy_data(&mut self) -> Result<Option<crate::copy::Chunk>> {
        self.sink.copy_data()
    }
    fn copy_out(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.started = true;
        self.sink.copy_out(columns)
    }
    fn copy_line(&mut self, line: String) -> Result<ControlFlow<()>> {
        let flow = self.sink.copy_line(line)?;
        if flow.is_continue() {
            self.rows += 1;
        }
        Ok(flow)
    }
    fn row(&mut self, row: Row) -> Result<ControlFlow<()>> {
        if self.cited.is_some() {
            self.cite(&row);
        }
        let flow = self.sink.row(row)?;
        if flow.is_continue() {
            self.rows += 1;
        }
        Ok(flow)
    }
    fn takes_batches(&self) -> bool {
        self.sink.takes_batches()
    }
    fn batch(&mut self, batch: &crate::vector::Batch) -> Result<ControlFlow<usize>> {
        let flow = self.sink.batch(batch)?;
        let taken = match flow {
            ControlFlow::Continue(()) => batch.sel.len(),
            ControlFlow::Break(k) => k,
        };
        if self.cited.is_some() {
            for i in batch.sel.iter().take(taken) {
                self.cite(&batch.row(i));
            }
        }
        self.rows += taken as u64;
        Ok(flow)
    }
}

/// A sink keeping the whole result, `COPY`'s data read from a reader
/// ([`Session::run_copy`]).
struct FromReader<'r> {
    all: Collect,
    data: &'r mut dyn std::io::Read,
}

impl Sink for FromReader<'_> {
    fn columns(&mut self, columns: &[OutColumn]) -> Result<()> {
        self.all.columns(columns)
    }
    fn row(&mut self, row: Row) -> Result<ControlFlow<()>> {
        self.all.row(row)
    }
    fn copy_in(&mut self, _columns: &[OutColumn]) -> Result<()> {
        Ok(())
    }
    fn copy_data(&mut self) -> Result<Option<crate::copy::Chunk>> {
        let mut buf = vec![0u8; 1 << 16];
        let n = self
            .data
            .read(&mut buf)
            .map_err(|e| Error::bad_copy_format(format!("could not read COPY data: {e}")))?;
        buf.truncate(n);
        Ok((n > 0).then_some(crate::copy::Chunk::Bytes(buf)))
    }
}

/// Hands a finished statement's rows to `sink`; its command tag.
fn deliver(stmt: &Statement, out: Output, sink: &mut dyn Sink) -> Result<String> {
    let tag = command_tag(stmt, &out);
    if let Output::Rows { columns, rows } = out {
        sink.columns(&columns)?;
        // A plan's lines, a lint's findings: a relation as people write it
        // (a query's rows are data, as they are).
        let ours = matches!(
            stmt,
            Statement::Explain(..)
                | Statement::Lint(_)
                | Statement::Describe(_)
                | Statement::Summarize(_)
        );
        for mut row in rows {
            if ours {
                for v in &mut row {
                    crate::ncatalog::show(v);
                }
            }
            if sink.row(row)?.is_break() {
                break;
            }
        }
    }
    Ok(tag)
}

/// The command tag of a statement's output, as clients show it: the
/// output's own for commands, else `INSERT 0 n`, `UPDATE n`, `DELETE n`
/// (with `RETURNING`), `SHOW`, `EXPLAIN` or `SELECT n`.
pub fn command_tag(stmt: &Statement, out: &Output) -> String {
    match out {
        Output::Command(tag) => tag.clone(),
        Output::Rows { rows, .. } => match stmt {
            Statement::WithStatement { body, .. } => command_tag(body, out),
            Statement::Beside { statement, .. } => command_tag(statement, out),
            Statement::Call { .. } => "CALL".into(),
            Statement::Do { .. } => "DO".into(),
            Statement::Insert { .. } => format!("INSERT 0 {}", rows.len()),
            Statement::Update { .. } => format!("UPDATE {}", rows.len()),
            Statement::Delete { .. } => format!("DELETE {}", rows.len()),
            Statement::Merge { .. } => format!("MERGE {}", rows.len()),
            Statement::Show(_) => "SHOW".into(),
            Statement::Explain(..) => "EXPLAIN".into(),
            Statement::Take { .. } => format!("TAKE {}", rows.len()),
            Statement::EndTask { .. } => "FAIL 1".into(),
            _ => format!("SELECT {}", rows.len()),
        },
    }
}

/// Where the session is with transactions (PostgreSQL's
/// `ReadyForQuery` status).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnStatus {
    /// Not in a transaction block.
    Idle,
    /// In a transaction block.
    InBlock,
    /// In a failed transaction block.
    Failed,
}

struct Block {
    txn: Option<Box<dyn KvTxn>>,
    /// `now()` of the transaction: when it started.
    now: i64,
    mode: TxnMode,
    /// Its transaction reads a past snapshot.
    past: bool,
    failed: bool,
    /// An index dropped in it: its entries removed once it commits
    /// (`crate::online_index::after_statement`).
    dropped: bool,
    /// It left records waiting for the audit chain.
    audited: bool,
    /// Its savepoints' names, the innermost last: the transaction holds
    /// one savepoint for each (set when it begins, for those before).
    savepoints: Vec<String>,
    /// The remote transactions its reads and writes of foreign tables
    /// hold (PLAN.md §M24.5 Y4), rolled back when it is dropped.
    foreign: crate::foreign::Held,
    /// Its deferred foreign key checks, made as it commits.
    deferred: crate::deferred::Deferred,
    /// The rows its locking reads hold — after `txn`: released once that
    /// is committed or rolled back.
    claims: crate::claims::Claims,
    /// Its advisory locks, let go of as it ends (after [`Block::txn`]).
    #[expect(dead_code, reason = "held to be dropped")]
    locks: crate::advisory::Transaction,
    /// What it would send, forgotten as it ends.
    #[expect(dead_code, reason = "held to be dropped")]
    sends: crate::notify::Transaction,
    /// Its `search_path`, which is the transaction's.
    path: BlockPath,
}

/// A session's `search_path` in a transaction block (`None`: the default).
#[derive(Default)]
struct BlockPath {
    /// Before the block: what a rollback goes back to.
    before: Option<String>,
    /// What a commit leaves (`SET LOCAL` changes only the present one).
    after: Option<String>,
    /// The present one and `after` at each savepoint.
    saved: Vec<(Option<String>, Option<String>)>,
}

/// The session setting whose time (or `commit n`) every statement and
/// transaction reads at (PLAN.md §M14.14).
pub const READ_AS_OF: &str = "read_as_of";

/// The session setting naming the request its queries serve: while it is
/// set, each query's read is recorded in the audit log — the commit it
/// read, its tables, the ids it returned (PLAN.md §M14.24 R5).
pub const REQUEST_ID: &str = "request_id";

/// The session setting naming the client's trace (a W3C `traceparent`):
/// its statements' spans are children of that span (PLAN.md §M14.18 O2b).
pub const TRACEPARENT: &str = "traceparent";

/// A sqlcommenter comment's `traceparent='…'` in a statement's text
/// (`SELECT … /*traceparent='00-…-01'*/`): only inside a `/* */` comment.
fn commented_traceparent(text: &str) -> Option<&str> {
    let mut rest = text;
    while let Some(open) = rest.find("/*") {
        let body = &rest[open + 2..];
        let close = body.find("*/")?;
        let comment = &body[..close];
        if let Some(at) = comment.find("traceparent='") {
            let value = &comment[at + 13..];
            return value.find('\'').map(|end| &value[..end]);
        }
        rest = &body[close + 2..];
    }
    None
}

/// Ids a read record keeps at most.
const READ_IDS: usize = 1000;

/// The tries a DDL statement on its own has against conflicts (a data
/// statement's: 10), each after a backoff (at most about 2 ms).
const DDL_RETRIES: u32 = 40;

/// A session over a database.
pub struct Session {
    kv: Arc<dyn Kv>,
    registry: Arc<Registry>,
    block: Option<Block>,
    default_isolation: IsolationLevel,
    /// `default_transaction_read_only`: its transactions are read-only
    /// unless they say `READ WRITE`.
    default_read_only: bool,
    settings: BTreeMap<String, String>,
    /// The database's format record has been checked (or written).
    format_checked: bool,
    /// The text of a statement that reached another database, for its log.
    beside_text: Option<String>,
    /// Queries by text that call a routine that may write: each runs in a
    /// transaction that may.
    writers: std::collections::HashSet<String>,
    /// Its newest commit, or snapshot read: `nc_last_commit()`, a token a
    /// replica waits for (PLAN.md §M17.5 R3).
    last_commit: u64,
    /// Who its statements run as.
    who: Arc<crate::access::Who>,
    /// Who it logged in as (`SET ROLE` changes `who`, not this).
    login: Arc<crate::access::Who>,
    /// Its place in `nc_catalog.sessions`, once a front end admitted it.
    listed: Option<crate::sessions::Entry>,
    /// What its database's metrics count.
    counts: Arc<crate::per_database::Counts>,
    /// Its client's requests, each cancelled by its number.
    requests: Arc<crate::cancel::Requests>,
    /// When its last statements ran (µs), for a rate ceiling.
    recent: std::collections::VecDeque<i64>,
    /// The next statement's text as its names were resolved along the
    /// `search_path`, where that changed it: what the index advisor plans.
    planned_text: Option<String>,
    /// The `search_path` the client asked for as it connected
    /// ([`Session::start_search_path`]): what `RESET` goes back to.
    start_path: Option<String>,
    /// What its role's sessions begin with ([`crate::role_settings`]), and
    /// what `RESET` goes back to.
    begins: BTreeMap<String, String>,
    /// As the login left it ([`Session::reuse`]).
    begun: Begun,
    /// The next statement's text, for the audit log ([`Session::note_text`]).
    text: Option<String>,
    /// Whether its statements go to the audit log (not a session of the
    /// server's own, as one that checks a membership's condition).
    audited: bool,
    /// What its statements read of the catalog, kept while it holds
    /// ([`crate::catalog_cache`]) …
    catalog: crate::catalog_cache::CatalogCache,
    /// … for this identity (held, so a new one is never at its address):
    /// a plan was checked for who ran it.
    catalog_who: Arc<crate::access::Who>,
    /// Its `currval`s and `lastval` ([`crate::sequences`]).
    sequences: Arc<std::sync::Mutex<crate::sequences::SessionValues>>,
    /// Statements as parsed, by their text ([`Session::parse`]).
    parsed: crate::by_text::ByText<String, Parsed>,
    /// Statements' keys in the statistics, by their text
    /// ([`crate::statements::normalize`]).
    normalized: crate::by_text::ByText<String, Arc<(String, String)>>,
    /// The secrets presented for subjects whose users hold their keys
    /// ([`Session::present_subject_key`]): in memory, until it ends.
    presented: Arc<crate::sealed::Presented>,
    /// Its live queries (`SUBSCRIBE`; PLAN.md §M16.6 S2).
    live: crate::live::Subscriptions,
    /// What it keeps of its devices' shapes between their rounds.
    synced: crate::sync::rounds::Rounds,
    /// Its prepared statements (`PREPARE`, PLAN.md §M30 A7).
    prepared: crate::prepared::Statements,
    /// Its advisory locks (PLAN.md §M30 A7).
    advisory: crate::advisory::Held,
    /// The channels it listens to, and what its transaction sends.
    channels: crate::notify::Channels,
    /// What its last statement said beside its result.
    notices: Vec<crate::notices::Notice>,
}

/// A text's statements, each with its own text.
pub type Parsed = Arc<[(Statement, String)]>;

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

/// Records a login refused before a session could be had — a wrong
/// password, a token not accepted — in `kv`'s audit log.
pub fn audit_refused_login(
    kv: &Arc<dyn Kv>,
    user: &str,
    context: crate::access::Context,
    code: &str,
    detail: &str,
) -> Result<()> {
    crate::metrics::LOGINS_REFUSED.inc(&context.front_end);
    let mut s = Session::new(kv.clone());
    let mut who = crate::access::Who::system();
    who.session_user = user.to_string();
    who.user = user.to_string();
    who.superuser = false;
    who.context = context;
    s.login = Arc::new(who);
    s.audit_login(false, code, detail)
}

/// A query of a `WHEN` condition over a connection's context: `$1` the
/// client's address (`source`, an `inet`), `$2` the authentication method
/// (`auth`), `$3` the front end, `$4` TLS.
fn condition_query(condition: &str) -> String {
    format!(
        "SELECT ({condition}) FROM (SELECT $1::inet AS source, $2::text AS auth, \
         $3::text AS front_end, $4::boolean AS tls) AS connection"
    )
}

pub(crate) fn columns_of(
    cols: impl IntoIterator<Item = (String, Option<DataType>)>,
) -> Vec<OutColumn> {
    cols.into_iter()
        .map(|(name, ty)| OutColumn {
            name,
            ty: ty.unwrap_or(DataType::Text),
            not_null: false,
        })
        .collect()
}

fn options(mode: &TxnMode, default: IsolationLevel, read_only: bool) -> TxnOptions {
    let level = mode.isolation.unwrap_or(default);
    TxnOptions {
        isolation: if level == IsolationLevel::Serializable {
            Isolation::Serializable
        } else {
            Isolation::Snapshot
        },
        read_only: mode.read_only.unwrap_or(read_only),
        at: None,
    }
}

/// The session setting that makes its transactions read-only unless they
/// say `READ WRITE`, and the one that is its transaction's own (gh #71).
const DEFAULT_READ_ONLY: &str = "default_transaction_read_only";
const READ_ONLY: &str = "transaction_read_only";

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// A setting that is on or off.
fn switch(name: &str, value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "t" | "y" => Ok(true),
        "off" | "false" | "no" | "0" | "f" | "n" => Ok(false),
        _ => Err(Error::invalid_parameter(format!(
            "parameter \"{name}\" requires a Boolean value"
        ))),
    }
}

/// A session's settings, default isolation and default read-only as its
/// login left them.
type Begun = (BTreeMap<String, String>, IsolationLevel, bool);

/// Whether a statement changes the database in transactions of its own,
/// outside the one its session would begin for it.  (`SYNC` looks itself:
/// a device may read through one that writes nothing.  `VACUUM`,
/// `CHECKPOINT` and `BACKUP` change no data.)
fn writes_apart(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::SetTableOptions { .. }
            | Statement::SetStorage { .. }
            | Statement::AlterColumnType {
                concurrently: true,
                ..
            }
            | Statement::CreateIndex {
                concurrently: true,
                ..
            }
            | Statement::CreateBranch { .. }
            | Statement::DropBranch { .. }
            | Statement::ResetBranch { .. }
            | Statement::Database(_)
            | Statement::RotateKey { .. }
            | Statement::SetStoragePolicy { .. }
            | Statement::SetRetention { .. }
    )
}

/// Whether a statement of definitions runs in transactions of its own
/// ([`Session::run_apart`]).
fn runs_apart(stmt: &Statement) -> bool {
    writes_apart(stmt) || matches!(stmt, Statement::Backup { .. })
}

/// Whether a statement is about what the server keeps for all of its
/// databases ([`crate::databases`]).
fn server_wide(stmt: &Statement) -> bool {
    match stmt {
        Statement::CreateRole { .. }
        | Statement::AlterRole { .. }
        | Statement::AlterRoleSet(_)
        | Statement::RenameRole { .. }
        | Statement::DropRole { .. }
        | Statement::GrantRole { .. }
        | Statement::RevokeRole { .. }
        | Statement::CreateToken { .. }
        | Statement::DropToken { .. }
        | Statement::CreateAccessRule(..)
        | Statement::DropAccessRule { .. } => true,
        Statement::Grant { target, .. } => target.kind == crate::privileges::Kind::Database,
        _ => false,
    }
}

fn in_failed_block() -> Error {
    Error::in_failed_txn(
        "current transaction is aborted, commands ignored until end of transaction block",
    )
}

/// Whether a statement may name a relation or a type: not one about the
/// session or its transaction.
fn names_relations(stmt: &Statement) -> bool {
    !matches!(
        stmt,
        Statement::Begin(_)
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::RollbackTo(_)
            | Statement::Release(_)
            | Statement::SetTransaction(_)
            | Statement::SetCharacteristics(_)
            | Statement::Set { .. }
            | Statement::SetPath { .. }
            | Statement::Reset(_)
            | Statement::DiscardAll
            | Statement::SetRole(_)
            | Statement::SetConstraints { .. }
            | Statement::Show(_)
            | Statement::Changes { .. }
            | Statement::Unsubscribe(_)
            | Statement::Execute { .. }
            | Statement::Deallocate(_)
            | Statement::Notifications(_)
    )
}

/// Whether a statement is about the session or its transaction, or writes
/// in transactions of its own: none a routine's body has.
pub(crate) fn of_a_session(stmt: &Statement) -> bool {
    writes_apart(stmt) || scheduled_never(stmt)
}

/// Whether a statement is about the session, its transaction or its
/// client: none a schedule runs.
pub(crate) fn scheduled_never(stmt: &Statement) -> bool {
    !names_relations(stmt)
        || matches!(
            stmt,
            Statement::Copy { .. }
                | Statement::CopyTo { .. }
                | Statement::Subscribe { .. }
                | Statement::Prepare { .. }
                | Statement::Listen(_)
                | Statement::Unlisten(_)
                | Statement::Explain(..)
        )
}

/// The columns of `stmt`'s rows, bound by `binder`.
pub(crate) fn columns_bound(
    binder: &mut Binder,
    stmt: &Statement,
) -> Result<Option<Vec<OutColumn>>> {
    let txn = binder.txn();
    Session::columns_in(binder, txn, stmt)
}

/// The columns of a statement of a routine's body, bound with its
/// privileges checked.
pub(crate) fn columns_checked(
    txn: &dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
) -> Result<Option<Vec<OutColumn>>> {
    Ok(Session::describe_in(txn, reg, stmt)?.1)
}

/// How many parameters `stmt` takes, bound with its privileges checked.
pub(crate) fn parameters_checked(
    txn: &dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
) -> Result<usize> {
    Ok(Session::describe_in(txn, reg, stmt)?.0.len())
}

/// Whether a statement only reads (a query, `EXPLAIN`, `SHOW`, `ANALYZE
/// QUERY`, `SUMMARIZE`).
pub fn read_only(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Query(_)
            | Statement::CopyTo { .. }
            | Statement::Explain(..)
            | Statement::Show(_)
            | Statement::SetConstraints { .. }
            | Statement::Lint(_)
            | Statement::Summarize(_)
            | Statement::Describe(_)
            // (They write nothing that is stored.)
            | Statement::Listen(_)
            | Statement::Unlisten(_)
            | Statement::Notify { .. }
    )
}

impl Session {
    /// A new session with the built-in functions and views
    /// ([`Registry::builtin`]).
    pub fn new(kv: Arc<dyn Kv>) -> Self {
        Self::with_registry(kv, Registry::shared_builtin())
    }

    /// A new session with the functions and views of `registry`.
    pub fn with_registry(kv: Arc<dyn Kv>, registry: Arc<Registry>) -> Self {
        crate::metrics::register();
        crate::catalog_cache::watch(&*kv);
        crate::databases::enter(&kv);
        let counts = crate::per_database::of(&*kv);
        Self {
            kv,
            counts,
            registry,
            block: None,
            default_isolation: IsolationLevel::Snapshot,
            default_read_only: false,
            settings: BTreeMap::new(),
            format_checked: false,
            beside_text: None,
            writers: Default::default(),
            last_commit: 0,
            who: Arc::new(crate::access::Who::system()),
            login: Arc::new(crate::access::Who::system()),
            listed: None,
            requests: Default::default(),
            recent: std::collections::VecDeque::new(),
            text: None,
            planned_text: None,
            start_path: None,
            begins: BTreeMap::new(),
            begun: (BTreeMap::new(), IsolationLevel::Snapshot, false),
            audited: true,
            catalog: Default::default(),
            catalog_who: Arc::new(crate::access::Who::system()),
            sequences: Default::default(),
            parsed: Default::default(),
            normalized: Default::default(),
            presented: Default::default(),
            live: Default::default(),
            synced: Default::default(),
            prepared: Default::default(),
            advisory: Default::default(),
            channels: Default::default(),
            notices: Vec::new(),
        }
    }

    /// Logs the session in as `user` (authenticated already): its
    /// statements run as that role from now on (`28000` if the database
    /// has no such role and is claimed — [`crate::roles`]).
    pub fn login(&mut self, user: &str) -> Result<()> {
        let txn = self.kv.begin(TxnOptions::read_only())?;
        let who = Arc::new(crate::roles::login_identity(&*txn, user)?);
        let number = crate::databases::number(self.kv.instance());
        if !who.ceiling.admits_database(number) {
            return Err(match number {
                0 => Error::insufficient_privilege(
                    "permission denied: the token is held to other databases",
                ),
                _ => crate::databases::unknown_here(&*self.kv, &crate::databases::here(&*txn)?),
            });
        }
        // CONNECT on the database (PUBLIC has it unless revoked).
        let database = crate::databases::here(&*txn)?;
        crate::access::with_who(&who, || {
            crate::privileges::Checker::new().require(
                &*txn,
                crate::privileges::Kind::Database,
                &database,
                crate::privileges::CONNECT,
                None,
            )
        })
        .map_err(|e| match e.code {
            // Closed to the role: as if it were not there.
            "42501" if database != crate::privileges::DATABASE => {
                crate::databases::unknown_here(&*self.kv, &database)
            }
            _ => e,
        })?;
        self.begins = crate::role_settings::of(&*txn, &who.user)?;
        self.login = who;
        self.who = self.login.clone();
        self.start_path = None;
        self.begin_again();
        self.begun = (
            self.settings.clone(),
            self.default_isolation,
            self.default_read_only,
        );
        Ok(())
    }

    /// The settings as the login's role begins with them.  One that no
    /// longer holds (its value one of another release's) is left out.
    fn begin_again(&mut self) {
        self.settings.clear();
        self.set_path(None);
        self.default_isolation = IsolationLevel::Snapshot;
        self.default_read_only = false;
        for (name, value) in self.begins.clone() {
            if let Err(e) = self.begin_with(&name, &value) {
                nucleus_platform::log!(
                    "nucleus: role {}: the setting {name} is left out: {}",
                    self.login.user,
                    e.message
                );
            }
        }
    }

    /// Sets what a session begins with.
    fn begin_with(&mut self, name: &str, value: &str) -> Result<()> {
        if name == schemas::SEARCH_PATH {
            // (What a client asks for as it connects comes later, over it.)
            self.start_path = Some(value.to_string());
            self.set_path(None);
            return Ok(());
        }
        if name == DEFAULT_READ_ONLY {
            self.set_default_read_only(switch(name, value)?);
            return Ok(());
        }
        self.set(name, value)
    }

    /// Whether a session can begin with what `c` sets.
    fn may_begin_with(&self, c: &crate::role_settings::Change) -> Result<()> {
        let (Some(name), Some(value)) = (&c.name, &c.value) else {
            return Ok(());
        };
        if [READ_ONLY, READ_AS_OF, TRACEPARENT, REQUEST_ID].contains(&name.as_str()) {
            return Err(Error::cant_change(format!(
                "parameter \"{name}\" is one session's own, not a role's"
            )));
        }
        Session::with_registry(self.kv.clone(), self.registry.clone()).begin_with(name, value)
    }

    /// Logs the session in as an identity provider's subject
    /// (authenticated already, [`crate::access::Identity`]): as its role,
    /// with the roles it was granted for the session — those that exist and
    /// are not administrators — and its claims.
    pub fn login_as(&mut self, identity: &crate::access::Identity) -> Result<()> {
        // The role must exist and may log in — even in an unclaimed
        // database, whose bootstrap admits any name as its administrator
        // (that is for the server's own credentials, not an issuer's).
        {
            let txn = self.kv.begin(TxnOptions::read_only())?;
            if identity.user.starts_with(crate::tokens::PREFIX)
                || !crate::roles::get(&*txn, &identity.user)?.is_some_and(|r| r.login)
            {
                return Err(Error::invalid_authorization(format!(
                    "role \"{}\" does not exist or may not log in",
                    identity.user
                )));
            }
        }
        self.login(&identity.user)?;
        let txn = self.kv.begin(TxnOptions::read_only())?;
        let mut who = (*self.login).clone();
        for r in &identity.roles {
            if crate::roles::get(&*txn, r)?.is_some_and(|role| !role.superuser) {
                who.session_roles.insert(r.clone());
            }
        }
        who.claims = identity
            .claims
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        self.login = Arc::new(who);
        self.who = self.login.clone();
        Ok(())
    }

    /// Readies the session for its caller's next request, if it is as a
    /// login left it — no transaction open, no `SET`, no `SET ROLE`, no
    /// live query, no subject's key presented — so a front end that
    /// answers a request at a time (GraphQL, REST, gRPC; issue #28) logs
    /// the same caller in again on it ([`login`](Self::login) and
    /// [`admit_again`](Self::admit_again), every check made again), and
    /// keeps what it parsed and read of the catalog.  What belongs to one
    /// request goes: its place in `nc_catalog.sessions` (taken again at
    /// the admission), its `currval`s, its statement-rate window.
    /// `false`: not to be reused.
    pub fn reuse(&mut self) -> bool {
        let clean = self.block.is_none()
            && self.settings == self.begun.0
            && self.default_isolation == self.begun.1
            && self.default_read_only == self.begun.2
            && Arc::ptr_eq(&self.who, &self.login)
            && self.live.is_empty()
            && self.presented.is_empty();
        if clean {
            self.listed = None;
            self.requests = Default::default();
            self.recent.clear();
            self.text = None;
            *self
                .sequences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
        }
        clean
    }

    /// `DISCARD ALL`: the session as a login leaves it — its settings and
    /// default isolation reset, `SET ROLE` undone, its live queries ended,
    /// the subjects' keys it presented forgotten (their secrets zeroed),
    /// its `currval`s and `lastval` gone.  What [`reuse`](Self::reuse)
    /// asks of a session, so a pool's connection lent again holds nothing
    /// of the last borrower's.  Kept: the login, what it read of the
    /// catalog.  Not inside a transaction block (`25001`), as
    /// PostgreSQL's.
    pub fn discard_all(&mut self) -> Result<()> {
        if self.block.is_some() {
            return Err(Error::active_txn(
                "DISCARD ALL cannot run inside a transaction block",
            ));
        }
        self.begin_again();
        self.who = self.login.clone();
        self.live = Default::default();
        self.synced = Default::default();
        self.prepared = Default::default();
        self.advisory.forget();
        self.channels.forget();
        self.presented = Default::default();
        *self
            .sequences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
        Ok(())
    }

    fn set_default_read_only(&mut self, on: bool) {
        self.default_read_only = on;
        self.settings
            .insert(DEFAULT_READ_ONLY.into(), on_off(on).into());
    }

    /// The branch the session is over ([`Kv::branch_name`]).
    pub fn branch_name(&self) -> String {
        self.kv.branch_name()
    }

    /// Whether the session is over the store `kv` (a branch's, or the
    /// main one): a session kept for reuse serves only the database it
    /// was made for.
    pub fn is_over(&self, kv: &Arc<dyn Kv>) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.kv), Arc::as_ptr(kv))
    }

    /// Whether it may speak as another server: a replica following this
    /// one, a node of its cluster.  Its login is a role's with
    /// `REPLICATION`, or an administrator's.
    pub fn may_replicate(&self) -> Result<bool> {
        if self.login.token.is_some() {
            return Ok(self.who.superuser);
        }
        let txn = self.kv.begin(TxnOptions::read_only())?;
        Ok(self.who.superuser
            || crate::roles::get(&*txn, &self.login.session_user)?.is_some_and(|r| r.replication))
    }

    /// Admits the logged-in session as connected in `context`, if an
    /// access rule does ([`crate::rules`], `28000` otherwise), under the
    /// rule's ceiling; the context is the session's from then on.
    pub fn admit(&mut self, context: crate::access::Context) -> Result<()> {
        self.admit_recording(context, true)
    }

    /// [`admit`](Self::admit) for a login recorded already — the same
    /// caller with the same proof again on one connection (a request at a
    /// time over HTTP, PLAN.md §M16.6b W2): admitted, it is not recorded
    /// again; refused, it is.
    pub fn admit_again(&mut self, context: crate::access::Context) -> Result<()> {
        self.admit_recording(context, false)
    }

    fn admit_recording(&mut self, context: crate::access::Context, admitted: bool) -> Result<()> {
        let mut who = (*self.login).clone();
        who.context = context.clone();
        let r = self.admit_quietly(context);
        // Every login is in the audit log, admitted or refused here.
        let (ok, code, detail) = match &r {
            Ok(()) => (
                true,
                String::new(),
                match &self.login.rule {
                    Some(rule) => format!("admitted by access rule {rule}"),
                    None => "admitted".to_string(),
                },
            ),
            Err(e) => (false, e.code.to_string(), e.message.clone()),
        };
        if !ok {
            self.login = Arc::new(who);
        }
        if !ok || admitted {
            self.audit_login(ok, &code, &detail)?;
        }
        r
    }

    fn admit_quietly(&mut self, context: crate::access::Context) -> Result<()> {
        let suspended = self.suspended(&context)?;
        let txn = self.kv.begin(TxnOptions::read_only())?;
        // CONNECTION LIMIT (administrators are not held to it).
        if !self.login.superuser
            && let Some(limit) =
                crate::roles::get(&*txn, &self.login.session_user)?.and_then(|r| r.connection_limit)
            && crate::sessions::count_of(&self.kv, &self.login.session_user) >= limit as usize
        {
            return Err(Error::too_many_connections(format!(
                "too many connections for role \"{}\"",
                self.login.session_user
            )));
        }
        if !self.login.superuser {
            crate::databases::room(&self.kv)?;
        }
        if self.login.superuser && !crate::superusers::admitted(&*txn, &context)? {
            return Err(crate::superusers::refused(
                "28000",
                &self.login.session_user,
                &context,
            ));
        }
        let rule = crate::rules::admit(&*txn, &self.login.session_user, &context, &suspended)?;
        let mut who = (*self.login).clone();
        who.suspended = suspended;
        if let Some(r) = &rule
            && let crate::rules::Action::Allow { read_only, as_role } = &r.action
        {
            who.ceiling.read_only |= *read_only;
            if as_role.is_some() {
                who.ceiling.as_role = as_role.clone();
            }
        }
        who.rule = rule.map(|r| r.name);
        who.context = context;
        self.begins_as(who, &*txn)?;
        // Counted from here on by a `DROP DATABASE`: one that did not see
        // this session has closed the database before.
        crate::databases::still_there(&self.kv).inspect_err(|_| self.listed = None)?;
        Ok(())
    }

    /// A schedule's session: `user`'s, whom nobody let in — the access
    /// rules and limits of connections are not its.
    pub(crate) fn run_as(&mut self, user: &str) -> Result<()> {
        let context = crate::access::Context {
            front_end: crate::schedules::FRONT_END.into(),
            ..Default::default()
        };
        let suspended = self.suspended(&context)?;
        let txn = self.kv.begin(TxnOptions::read_only())?;
        let mut who = crate::roles::login_identity(&*txn, user)?;
        who.suspended = suspended;
        who.context = context;
        self.begins_as(who, &*txn)
    }

    /// The session is `who`'s from now on, and listed.
    fn begins_as(&mut self, who: crate::access::Who, txn: &dyn KvTxn) -> Result<()> {
        let roles = crate::roles::effective_for(txn, &who)?;
        let started = crate::datetime::from_system(self.kv.wall_clock());
        self.listed = Some(crate::sessions::register(
            &self.kv,
            &self.requests,
            crate::sessions::Info {
                id: 0,
                branch: self.kv.branch_name(),
                token: who.token.clone(),
                claims: who.claims.clone(),
                user: who.user.clone(),
                session_user: who.session_user.clone(),
                context: who.context.clone(),
                rule: who.rule.clone(),
                read_only: who.ceiling.read_only,
                as_role: who.ceiling.as_role.clone(),
                roles: roles.into_iter().collect(),
                started,
            },
        ));
        self.login = Arc::new(who);
        self.who = self.login.clone();
        Ok(())
    }

    /// The memberships under a `WHEN` condition a connection of `context`
    /// does not meet: not held in its session.
    fn suspended(
        &self,
        context: &crate::access::Context,
    ) -> Result<std::collections::BTreeSet<(String, String)>> {
        let mut suspended = std::collections::BTreeSet::new();
        let conditional: Vec<crate::roles::Membership> = {
            let txn = self.kv.begin(TxnOptions::read_only())?;
            crate::roles::memberships(&*txn)?
                .into_iter()
                .filter(|m| m.condition.is_some())
                .collect()
        };
        if !conditional.is_empty() {
            let mut probe = Session::with_registry(self.kv.clone(), self.registry.clone());
            probe.audited = false;
            let params = [
                context.client_addr.map_or(Value::Null, |a| {
                    Value::Text(crate::rules::host(a).host_text())
                }),
                Value::Text(context.auth_method.clone()),
                Value::Text(context.front_end.clone()),
                Value::Bool(context.tls),
            ];
            for m in conditional {
                let text = condition_query(m.condition.as_deref().unwrap_or("false"));
                let holds = parse(&text).and_then(|stmts| probe.run(&stmts[0], &params));
                let holds = matches!(
                    holds,
                    Ok(Output::Rows { rows, .. }) if rows.first().and_then(|r| r.first()) == Some(&Value::Bool(true))
                );
                if !holds {
                    suspended.insert((m.role, m.member));
                }
            }
        }
        Ok(suspended)
    }

    /// A rate ceiling (statements a minute): `53400` when over it.
    fn charge_rate(&mut self, who: &crate::access::Who) -> Result<()> {
        let Some(rate) = who.ceiling.rate else {
            return Ok(());
        };
        let now = crate::datetime::from_system(self.kv.wall_clock());
        while self.recent.front().is_some_and(|&t| t <= now - 60_000_000) {
            self.recent.pop_front();
        }
        if self.recent.len() >= rate as usize {
            return Err(Error::configuration_limit(format!(
                "more than {rate} statements a minute, the session's budget"
            )));
        }
        self.recent.push_back(now);
        Ok(())
    }

    /// The session's `read_as_of`, when set: its statements and
    /// transactions read the snapshot of that time (or commit) — PLAN.md
    /// §M14.14.
    fn read_as_of(&self) -> Option<AsOf> {
        let v = self.settings.get(READ_AS_OF)?.trim().trim_matches('\'');
        if v.is_empty() {
            return None;
        }
        let text = |s: &str| crate::ast::Expr::Literal(Value::Text(s.into()));
        Some(match v.strip_prefix("commit ") {
            Some(n) => AsOf::Commit(text(n.trim())),
            None => AsOf::Time(text(v)),
        })
    }

    /// The snapshot `as_of` names ([`crate::time_travel::snapshot`]).
    fn snapshot_of(&self, as_of: &AsOf) -> Result<nucleus_kv::Timestamp> {
        crate::time_travel::snapshot(&self.kv, &self.registry, as_of)
    }

    /// The next statement's budget: the session's `statement_timeout` (or
    /// the database's), and the ceiling's — the tighter of each.
    fn budget(&self, who: &crate::access::Who) -> Result<crate::budget::Budget> {
        self.budget_inputs(who).budget(None)
    }

    /// What a statement's budget is made of, taken when it starts.
    fn budget_inputs(&self, who: &crate::access::Who) -> BudgetInputs {
        BudgetInputs {
            session: BUDGET_SETTINGS.map(|n| self.settings.get(n).cloned()),
            kv: Arc::clone(&self.kv),
            ceiling: who.ceiling.timeout,
            max_scan: who.ceiling.max_scan,
            max_rows: who.ceiling.max_rows,
            requests: Arc::clone(&self.requests),
            now: crate::datetime::from_system(self.kv.wall_clock()),
        }
    }

    /// The session's time zone (its `TimeZone` setting): what its values'
    /// text is written in outside a statement (a client's rows,
    /// [`crate::tz::with_zone`]).
    pub fn time_zone(&self) -> crate::tz::Tz {
        self.settings
            .get("timezone")
            .map_or(crate::tz::Tz::UTC, |s| crate::tz::of_setting(s))
    }

    /// The `TimeZone` setting as it was given, if it was.
    pub fn time_zone_setting(&self) -> Option<&str> {
        self.settings.get("timezone").map(String::as_str)
    }

    /// Sets the session's time zone (a client's start-up `TimeZone`):
    /// false, unchanged, for a zone it does not know.
    pub fn set_time_zone(&mut self, zone: &str) -> bool {
        if crate::tz::setting_zone(zone).is_none() {
            return false;
        }
        self.settings.insert("timezone".into(), zone.to_string());
        true
    }

    /// Who the session's statements run as.
    pub fn who(&self) -> &crate::access::Who {
        &self.who
    }

    /// The first statement of a session checks the database's format
    /// ([`catalog::check_format`]).
    fn check_format(&mut self, txn: &mut dyn KvTxn) -> Result<()> {
        if !self.format_checked {
            self.format_checked = crate::catalog::check_format(txn, &self.registry)?;
        }
        Ok(())
    }

    /// The same in a transaction of its own, before one that may write in
    /// another database: the record a new database is given is a write in
    /// this one ([`crate::beside::one_store`]).  What goes wrong is met
    /// again, and told, by the check in the transaction.
    fn check_format_apart(&mut self) {
        if self.format_checked || self.kv.is_replica() {
            return;
        }
        let Ok(mut txn) = self.kv.begin(TxnOptions::default()) else {
            return;
        };
        let kept = crate::catalog::check_format(txn.as_mut(), &self.registry);
        self.format_checked = matches!(kept, Ok(true)) && txn.commit().is_ok();
    }

    /// The session's registry.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The id of subject `subject` (its text, as `FORGET SUBJECT` takes it)
    /// in the store of subject keys, and the store.
    fn subject_id(
        &self,
        subject: &str,
    ) -> Result<(
        crate::subject_keys::Id,
        Arc<dyn crate::subject_keys::SubjectKeys>,
    )> {
        let store = crate::subject_keys::of(self.kv.instance()).ok_or_else(|| {
            Error::prerequisite(
                "no store of subject keys is set (nucleus_sql::subject_keys::set_subject_keys)",
            )
        })?;
        let pepper = store
            .pepper(true)
            .map_err(Error::io)?
            .ok_or_else(|| Error::internal("no pepper made"))?;
        Ok((crate::subject_keys::id(&pepper, subject), store))
    }

    /// Presents `secret` — 32 bytes only the user has: a passkey's PRF
    /// output, a device's key — for subject `subject` (PLAN.md §M14.30
    /// K4b): the session's statements then read and write the subject's
    /// sealed rows whose key the user holds.  Kept in the session's memory
    /// only, never written or logged; it goes with the session.  A secret
    /// that does not open a held key is refused (`28000`); one for a
    /// subject whose key the user does not hold (yet) is kept as given.
    pub fn present_subject_key(&mut self, subject: &str, secret: [u8; 32]) -> Result<()> {
        let (id, store) = self.subject_id(subject)?;
        if let Some((kid, w)) = store.held_of(&[id]).map_err(Error::io)?.pop().flatten()
            && crate::subject_keys::unwrap(&crate::subject_keys::user_key(&secret, &id), &kid, &w)
                .is_none()
        {
            return Err(Error::invalid_authorization(
                "the key presented does not open the subject's key",
            ));
        }
        Arc::make_mut(&mut self.presented).insert(id, secret);
        Ok(())
    }

    /// Gives subject `subject`'s key into its user's keeping, wrapped
    /// under `secret` (PLAN.md §M14.30 K4b): from then on only the wrapped
    /// key is kept, and the subject's sealed rows open only in a session
    /// that presents it — the operator's included.  An administrator's
    /// (`42501`); the secret is presented in this session too.  A key
    /// lost is the rows lost: nothing else opens them.
    pub fn hold_subject_key(&mut self, subject: &str, secret: [u8; 32]) -> Result<()> {
        if !self.who.superuser {
            return Err(crate::access::denied(
                "giving a subject's key into its user's keeping",
            ));
        }
        let (id, store) = self.subject_id(subject)?;
        let snapshot: u64 = {
            let txn = self.kv.begin(TxnOptions::read_only())?;
            txn.read_ts()
                .to_string()
                .parse()
                .map_err(|_| Error::internal("a snapshot's commit"))?
        };
        let user = crate::subject_keys::user_key(&secret, &id);
        let held = store.hold(&id, snapshot, &mut |kid, key| {
            crate::subject_keys::wrap(&user, kid, key)
        });
        // What threads kept of the key in the clear goes either way.
        crate::subject_keys::changed();
        held.map_err(Error::invalid_parameter)?;
        Arc::make_mut(&mut self.presented).insert(id, secret);
        Ok(())
    }

    /// The transaction status.
    pub fn status(&self) -> TxnStatus {
        match &self.block {
            None => TxnStatus::Idle,
            Some(b) if b.failed => TxnStatus::Failed,
            Some(_) => TxnStatus::InBlock,
        }
    }

    /// Parses and runs every statement in `sql`; stops at the first error.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Output>> {
        let mut out = Vec::new();
        for (stmt, text) in self.parse(sql)?.iter() {
            self.note_text(text);
            out.push(self.run(stmt, &[])?);
        }
        Ok(out)
    }

    /// `sql`'s statements, each with its text
    /// ([`crate::parser::parse_with_text`]) — kept by the text the second
    /// time it comes ([`crate::by_text`]): parsing reads nothing but it.
    pub fn parse(&mut self, sql: &str) -> Result<Parsed> {
        if let Some(p) = self.parsed.get(sql) {
            return Ok(p.clone());
        }
        let p: Parsed = crate::parser::parse_with_text(sql)?.into();
        if self.parsed.admits(sql) {
            self.parsed.keep(sql.to_string(), p.clone());
        }
        Ok(p)
    }

    /// The text of the statement [`Session::run`] runs next, for the audit
    /// log (front ends note it; without it the log names the command).
    pub fn note_text(&mut self, text: &str) {
        self.text = Some(text.to_string());
    }

    /// Appends `record` to the audit log in a transaction of its own (a
    /// refusal, a read, a login), retried on conflicts.
    fn audit_apart(&self, record: crate::audit::Record) -> Result<()> {
        Self::audit_in(&self.kv, record)
    }

    /// Records the statement in the audit logs of the databases it read
    /// beside its own ([`crate::beside`]), where their settings ask for it.
    fn audit_beside(&mut self, stmt: &Statement, r: &Result<Output>) -> Result<()> {
        let all = crate::audit::end_beside();
        if all.is_empty() {
            return Ok(());
        }
        let text = self.beside_text.take();
        let from = crate::databases::here(&*self.kv.begin(TxnOptions::read_only())?)?;
        for b in all {
            let now = crate::datetime::from_system(b.kv.wall_clock());
            let record = crate::datetime::with_now(now, &b.kv, || -> Result<_> {
                let txn = b.kv.begin(TxnOptions::read_only())?;
                let wanted = crate::catalog_cache::with(Default::default(), || {
                    crate::audit::wanted(&*txn, &b.who, &b.tables)
                });
                if !wanted.0? {
                    return Ok(None);
                }
                let mut record = Self::statement_record(&b.who, stmt, text.as_deref(), r);
                record
                    .detail
                    .push_str(&format!("\n-- from database {from}"));
                Ok(Some(record))
            })?;
            if let Some(record) = record {
                Self::audit_in(&b.kv, record)?;
            }
        }
        Ok(())
    }

    /// The records a transaction just committed left waiting, chained.  It
    /// has committed: what goes wrong here is no failure of its statement,
    /// and the next append chains them.
    fn chain_audit(&self) {
        if let Err(e) = crate::audit::chain_waiting(&*self.kv) {
            nucleus_platform::log!("nucleus: audit records left to chain: {}", e.message);
        }
    }

    /// Appends `record` to the audit log of `kv`'s database.
    fn audit_in(kv: &Arc<dyn Kv>, record: crate::audit::Record) -> Result<()> {
        // A replica's own records cannot join the chain its primary
        // writes: they go to the server's log (PLAN.md §M17.5).
        if kv.is_replica() {
            crate::audit::to_log(&record);
            return Ok(());
        }
        let mut attempt = 0;
        loop {
            // In turn with this process's other appends to the chain.
            let _turn = crate::audit::turn(kv.instance());
            // Not waiting for synchronous replicas: a replica's own login
            // writes one (PLAN.md §M17.5 R3).
            let mut txn = kv.begin_local()?;
            let r = crate::audit::append(txn.as_mut(), record.clone()).and_then(|()| {
                txn.commit()?;
                Ok(())
            });
            match r {
                // It stopped taking writes meanwhile (its lease ran out,
                // it stepped down): as a replica's.
                Err(e) if e.code == "25006" && kv.is_replica() => {
                    crate::audit::to_log(&record);
                    return Ok(());
                }
                Err(e) if e.code == "40001" && attempt < 20 => {
                    attempt += 1;
                    kv.back_off(attempt);
                }
                r => return r,
            }
        }
    }

    /// Records a login (admitted or refused) in the audit log.
    pub fn audit_login(&self, ok: bool, code: &str, detail: &str) -> Result<()> {
        let now = crate::datetime::from_system(self.kv.wall_clock());
        let record = crate::datetime::with_now(now, &self.kv, || {
            crate::audit::record_of(&self.login, "login", ok, code, detail)
        });
        self.audit_apart(record)
    }

    /// Runs one statement with parameter values; its whole result.
    pub fn run(&mut self, stmt: &Statement, params: &[Value]) -> Result<Output> {
        let mut all = Collect::default();
        let out = self.run_into(stmt, params, &mut all)?;
        Ok(match all.columns {
            Some(columns) => Output::Rows {
                columns,
                rows: all.rows,
            },
            None => Output::Command(out),
        })
    }

    /// Waits until stream `name` has an entry after `after` (its newest
    /// `seq`), or `timeout` (at most an hour) has passed (PLAN.md §M16.5
    /// S4) — as `stream_wait` would, but holding no transaction while it
    /// waits: its newest `seq` is read as a statement (its privileges),
    /// then the engine is waited on outside any snapshot.
    pub fn wait_stream(
        &mut self,
        name: &str,
        after: i64,
        timeout: std::time::Duration,
    ) -> Result<i64> {
        let stmt = crate::parser::parse("SELECT stream_wait($1, $2, 0)")?.remove(0);
        let now = match self.run(&stmt, &[Value::Text(name.into()), Value::Int(after)])? {
            Output::Rows { rows, .. } => match rows.first().and_then(|r| r.first()) {
                Some(Value::Int(n)) => *n,
                _ => return Err(Error::internal("stream_wait gave no number")),
            },
            _ => return Err(Error::internal("stream_wait gave no rows")),
        };
        if now > after || timeout.is_zero() {
            return Ok(now);
        }
        let head = {
            let txn = self.kv.begin(TxnOptions {
                read_only: true,
                ..TxnOptions::default()
            })?;
            crate::stream::head_key(&crate::stream::of(&*txn, name)?)
        };
        let wait = timeout.min(std::time::Duration::from_secs(3600));
        let mut last = now;
        crate::cancel::wait(
            wait,
            || self.requests.check(),
            |t| {
                last = self.kv.wait_appended(&head, after.max(0) as u64, t)? as i64;
                Ok(last > after)
            },
        )?;
        Ok(last)
    }

    /// Runs one statement, `COPY … FROM STDIN`'s data read from `data`; its
    /// whole result.
    pub fn run_copy(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        data: &mut dyn std::io::Read,
    ) -> Result<Output> {
        let mut sink = FromReader {
            all: Collect::default(),
            data,
        };
        let out = self.run_into(stmt, params, &mut sink)?;
        Ok(match sink.all.columns {
            Some(columns) => Output::Rows {
                columns,
                rows: sink.all.rows,
            },
            None => Output::Command(out),
        })
    }

    /// Runs one statement with parameter values, its rows into `sink` (a
    /// query's as they are produced); its command tag.
    pub fn run_into(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<String> {
        crate::budget::refuse_if_stopping()?;
        if let Some((stmt, text, values)) = self.prepared_for(stmt, params)? {
            self.text = Some(text);
            return self.run_into(&stmt, &values, sink);
        }
        // (Of one that said something and was not asked.)
        drop(crate::notices::take());
        // What `nc_catalog.sessions` shows of it, if the session is there.
        let listed = self.listed.is_some();
        if listed {
            let now = crate::datetime::from_system(self.kv.wall_clock());
            self.requests.statement_begins(self.text.as_deref(), now);
        }
        // (A request of several statements cancelled between two.)
        let r = self.requests.check().and_then(|()| {
            let last = self.last_commit;
            crate::tokens_commit::with_last(last, || {
                self.with_catalog(|s| {
                    // Its names without a schema looked up along the
                    // session's path, once, before anything reads them.
                    let resolved = s.resolved(stmt, None)?;
                    let (resolved, planned) = resolved.unzip();
                    s.planned_text = planned;
                    let stmt = resolved.as_ref().unwrap_or(stmt);
                    let r = s.run_statement(stmt, params, sink);
                    s.audit_beside(stmt, &r)?;
                    r.and_then(|out| deliver(stmt, out, sink))
                        .map_err(crate::hint::complete)
                })
            })
        });
        if listed {
            let now = crate::datetime::from_system(self.kv.wall_clock());
            self.requests.statement_ends(self.status(), now);
        }
        self.notices = crate::notices::take();
        r
    }

    /// What the last statement said beside its result, or its error
    /// (`RAISE NOTICE`): once.
    pub fn take_notices(&mut self) -> Vec<crate::notices::Notice> {
        std::mem::take(&mut self.notices)
    }

    /// What `EXECUTE` (or `EXPLAIN EXECUTE`) runs in its place: the
    /// prepared statement, its text and its parameters' values.  `None`:
    /// another statement.
    #[allow(clippy::type_complexity)]
    fn prepared_for(
        &mut self,
        stmt: &Statement,
        params: &[Value],
    ) -> Result<Option<(Statement, String, Vec<Value>)>> {
        let (inner, explain) = match stmt {
            Statement::Explain(inner, options) => (&**inner, Some(options)),
            stmt => (stmt, None),
        };
        let Statement::Execute { name, args, text } = inner else {
            return Ok(None);
        };
        let r = self.arguments_of(name, args, text, params);
        if r.is_err()
            && let Some(b) = &mut self.block
        {
            b.failed = true;
        }
        let (p, values) = r?;
        Ok(Some(match explain {
            None => (p.statement.clone(), p.text.clone(), values),
            Some(options) => (
                Statement::Explain(Box::new(p.statement.clone()), *options),
                format!("EXPLAIN {}", p.text),
                values,
            ),
        }))
    }

    fn arguments_of(
        &mut self,
        name: &str,
        args: &[crate::ast::Expr],
        text: &str,
        params: &[Value],
    ) -> Result<(Arc<crate::prepared::Prepared>, Vec<Value>)> {
        if self.status() == TxnStatus::Failed {
            return Err(in_failed_block());
        }
        let p = self.prepared.get(name)?;
        p.takes(name, args.len())?;
        let plain = |e| crate::prepared::plain(e, params);
        let values = match args.iter().map(plain).collect::<Option<Vec<Value>>>() {
            Some(values) => values,
            None => {
                // (Evaluated as a query's columns are.)
                let sql = format!("SELECT {text}");
                let stmt = crate::parser::parse_one(&sql)?;
                self.text = Some(sql);
                match self.run(&stmt, params)? {
                    Output::Rows { mut rows, .. } if rows.len() == 1 => rows.remove(0),
                    _ => return Err(Error::internal("arguments without a row")),
                }
            }
        };
        let zone = self.time_zone();
        let cast = |v, t| self.with_reading(|txn| crate::enums::cast(txn, v, t));
        let values = crate::tz::with_zone(zone, || p.arguments(name, values, cast))?;
        Ok((p, values))
    }

    /// `f` with the block's transaction, or one of its own.
    fn with_reading<T>(&self, f: impl FnOnce(&dyn KvTxn) -> Result<T>) -> Result<T> {
        match self.block.as_ref().and_then(|b| b.txn.as_deref()) {
            Some(t) => f(t),
            None => f(self.kv.begin(TxnOptions::read_only())?.as_ref()),
        }
    }

    /// `PREPARE`.
    fn prepare(
        &mut self,
        name: &str,
        types: &[crate::ast::SqlType],
        statement: &Statement,
        text: &str,
    ) -> Result<()> {
        if self.status() == TxnStatus::Failed {
            return Err(in_failed_block());
        }
        let (params, columns) = match types {
            [] => self.describe(statement, Some(text))?,
            _ => self.describe_with(statement, types)?,
        };
        let whole = self.text.clone().unwrap_or_else(|| text.to_string());
        self.prepared.keep(
            name,
            crate::prepared::Prepared {
                statement: statement.clone(),
                text: text.to_string(),
                whole,
                params,
                columns,
                at: crate::datetime::from_system(self.kv.wall_clock()),
            },
        )
    }

    /// Where the notifications for the session are put, while it listens
    /// to a channel (`LISTEN`): for a front end that hands them over
    /// unasked.
    pub fn mailbox(&self) -> Option<Arc<crate::notify::Mailbox>> {
        self.channels.mailbox()
    }

    /// Sets the `search_path` the client asked for as it connected (its
    /// text, as `SET` takes it): the session's, and what `RESET
    /// search_path` and `DISCARD ALL` go back to.
    pub fn start_search_path(&mut self, path: &str) {
        let names = schemas::path_names(path);
        self.start_path = Some(schemas::path_text(&names));
        self.set_path(None);
    }

    /// `SET name = value`, of a setting that is no transaction's.
    fn set(&mut self, name: &str, value: &str) -> Result<()> {
        // (`DEFAULT`: as the role's sessions begin.)
        if value.eq_ignore_ascii_case("default")
            && let Some(value) = self.begins.get(name).cloned()
            && !name.contains('.')
            && !value.eq_ignore_ascii_case("default")
        {
            return self.set(name, &value);
        }
        if crate::access::CONTEXT_SETTINGS.contains(&name) {
            return Err(Error::cant_change(format!(
                "parameter \"{name}\" cannot be changed: it is how the session connected"
            )));
        }
        if name.starts_with(crate::access::CLAIMS) {
            return Err(Error::cant_change(format!(
                "parameter \"{name}\" cannot be changed: it is a claim of the login"
            )));
        }
        if name == "work_mem" {
            crate::dbsettings::memory(value)?;
        }
        if name == "lock_timeout" {
            if value.eq_ignore_ascii_case("default") {
                self.settings.remove("lock_timeout");
                return Ok(());
            }
            crate::dbsettings::duration(value)?;
        }
        if name == "timezone" {
            // `DEFAULT` / `LOCAL`: UTC, the server's.
            if ["default", "local"].contains(&value.to_ascii_lowercase().as_str()) {
                self.settings.remove("timezone");
                return Ok(());
            }
            if crate::tz::setting_zone(value).is_none() {
                return Err(Error::invalid_parameter(format!(
                    "invalid value for parameter \"TimeZone\": \"{value}\""
                ))
                .with_hint(
                    "A zone's name (Europe/Budapest), UTC, or a POSIX string (UTC+3, EST5EDT).",
                ));
            }
        }
        if name == TRACEPARENT
            && !value.is_empty()
            && nucleus_platform::trace::parse_traceparent(value).is_none()
        {
            return Err(Error::invalid_parameter(
                "traceparent is a W3C trace context: 00-<32 hex>-<16 hex>-<2 hex>",
            ));
        }
        if name == REQUEST_ID && (value.len() > 200 || value.chars().any(char::is_control)) {
            return Err(Error::invalid_parameter(
                "a request id is at most 200 bytes, on one line",
            ));
        }
        if name == crate::notices::CLIENT_MIN_MESSAGES {
            if value.eq_ignore_ascii_case("default") {
                self.settings.remove(name);
                return Ok(());
            }
            if crate::notices::Level::least(value).is_none() {
                return Err(Error::invalid_parameter(format!(
                    "invalid value for parameter \"{name}\": \"{value}\""
                ))
                .with_hint(
                    "Available values: debug5, debug4, debug3, debug2, debug1, log, \
                     notice, warning, error.",
                ));
            }
        }
        if name == "batch_size" {
            crate::dbsettings::batch(value)?;
        }
        if name == "parallel_workers" {
            crate::dbsettings::workers(value)?;
        }
        if name == crate::hnsw::EF_SEARCH_SETTING {
            crate::hnsw::check_ef_search(value)?;
        }
        if name == crate::embedding::PENDING_SETTING {
            crate::embedding::PendingRows::parse(value)?;
        }
        if name == "default_transaction_isolation" || name == "transaction_isolation" {
            self.default_isolation = match value.to_ascii_lowercase().trim_matches('\'') {
                "serializable" => IsolationLevel::Serializable,
                "repeatable read" | "read committed" | "read uncommitted" | "snapshot" => {
                    IsolationLevel::Snapshot
                }
                v => {
                    return Err(Error::invalid_parameter(format!(
                        "invalid value for parameter \"{name}\": \"{v}\""
                    )));
                }
            };
        }
        self.settings.insert(name.to_string(), value.to_string());
        Ok(())
    }

    /// The session's `search_path` from now on (`None`: the one it
    /// started with, else the default).
    fn set_path(&mut self, path: Option<String>) {
        match path.or_else(|| self.start_path.clone()) {
            Some(p) => self.settings.insert(schemas::SEARCH_PATH.into(), p),
            None => self.settings.remove(schemas::SEARCH_PATH),
        };
    }

    /// `stmt` with every name it writes without a schema given the one the
    /// session's `search_path` finds it in ([`crate::schemas::resolve`]) —
    /// `None` when it stays as it is: with the usual path and no schema
    /// named after the user, a bare name is `public`'s.  `text` is the
    /// statement's, or the one noted ([`Session::note_text`]).
    fn resolved(
        &self,
        stmt: &Statement,
        text: Option<&str>,
    ) -> Result<Option<(Statement, String)>> {
        if !names_relations(stmt) {
            return Ok(None);
        }
        let path = self.settings.get(schemas::SEARCH_PATH).map(String::as_str);
        let own;
        let txn: &dyn KvTxn = match &self.block {
            // (Its error is the block's: nothing runs in it any more.)
            Some(b) if b.failed => return Ok(None),
            Some(b) if b.txn.is_some() => b.txn.as_deref().expect("checked"),
            _ => {
                own = self.kv.begin(TxnOptions::read_only())?;
                own.as_ref()
            }
        };
        if !schemas::matters(txn, path, &self.who.user)? {
            return Ok(None);
        }
        let Some(text) = text.or(self.text.as_deref()) else {
            // (A front end's own statement, of names it knows.)
            return Ok(None);
        };
        // (The text last noted may be another statement's: a front end that
        // runs its own notes none.)
        if crate::parser::parse_one(text).ok().as_ref() != Some(stmt) {
            return Ok(None);
        }
        let path = path.unwrap_or(schemas::DEFAULT_PATH);
        let sql = crate::access::with_who(&self.who, || {
            schemas::resolve(txn, &self.registry, text, path)
        })?;
        match sql {
            Some(sql) => Ok(Some((crate::parser::parse_one(&sql)?, sql))),
            None => Ok(None),
        }
    }

    /// The session's requests: a front end begins one for each its client
    /// sends ([`crate::cancel::Requests::begin`]), and another connection
    /// cancels it by its number.
    pub fn requests(&self) -> &Arc<crate::cancel::Requests> {
        &self.requests
    }

    /// The session's newest commit, or snapshot read: its commit token
    /// (`nc_last_commit()`, sent in Ready from protocol version 12).
    pub fn last_commit(&self) -> u64 {
        self.last_commit
    }

    /// What `read` derives from the catalog as this session sees it —
    /// a front end's schema (gh #27) —, kept in the session's catalog
    /// cache by `name` while no commit writes the catalog (§M14.20 W8):
    /// `read` runs again only after one has.  Inside a transaction block
    /// (its snapshot, its own writes) it always runs.
    pub fn catalog_memo<T: Clone + Send + 'static>(
        &mut self,
        name: &str,
        read: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if self.block.is_some() || self.read_as_of().is_some() {
            return read(self);
        }
        let txn = self.kv.begin(TxnOptions::read_only())?;
        self.with_catalog(|s| {
            crate::catalog_cache::memo(&*txn, crate::catalog_cache::Part::Module, name, || read(s))
        })
    }

    /// Whether its transaction — the open block's, else the next
    /// statement's — is read-only as declared: by the block, the session's
    /// default, its login's ceiling or a past snapshot.
    fn reads_only(&self) -> bool {
        self.who.ceiling.read_only
            || self.read_as_of().is_some()
            || match &self.block {
                Some(b) => b.mode.read_only == Some(true) || b.mode.as_of.is_some(),
                None => self.default_read_only,
            }
    }

    /// Runs `f` as the session's identity, with the session's catalog cache
    /// lent to this thread: every statement goes through here, and so does
    /// one only described — binding may run a function (`AS OF`).
    fn with_catalog<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        if !Arc::ptr_eq(&self.catalog_who, &self.who) {
            // Another identity: what was read for the last one is not
            // this one's.  The same identity again (a login repeated on
            // a session a front end reuses, [`Session::reuse`]) keeps it.
            if *self.catalog_who != *self.who {
                self.catalog = Default::default();
            }
            self.catalog_who = self.who.clone();
        }
        // Whether a transaction would be read-only as declared: there
        // `nextval` is refused, as PostgreSQL refuses it.
        let read_only = self.reads_only();
        let values = self.sequences.clone();
        if let Ok(mut v) = values.lock() {
            v.read_only = read_only;
        }
        let mut cache = std::mem::take(&mut self.catalog);
        // The roles are the server's: another database's session asks
        // before each statement whether they changed.
        if let Some(home) = crate::databases::home_of(self.kv.instance()) {
            cache.at_home(&*home);
        }
        let who = Arc::clone(&self.who);
        let (out, cache) = crate::sequences::with_session(&values, || {
            let prepared = self.prepared.clone();
            let advisory = self.advisory.clone();
            let timeout = self.settings.get("lock_timeout").cloned();
            let channels = self.channels.clone();
            let replica = self.kv.is_replica();
            prepared.lend(|| {
                advisory.lend(timeout.as_deref(), || {
                    channels.lend(replica, || {
                        crate::catalog_cache::with(cache, || {
                            crate::access::with_who(&who, || f(self))
                        })
                    })
                })
            })
        });
        self.catalog = cache;
        out
    }

    /// The database that keeps what `stmt` is about, if that is not the
    /// session's: it runs there, in a transaction of its own (none spans
    /// two databases).
    fn kept_elsewhere(&self, stmt: &Statement) -> Result<Option<Arc<dyn Kv>>> {
        if server_wide(stmt) {
            return Ok(crate::databases::home_of(self.kv.instance()));
        }
        match stmt {
            Statement::AlterDatabaseSet { database, .. } if self.who.superuser => {
                crate::databases::other(&self.kv, database)
            }
            _ => Ok(None),
        }
    }

    /// Runs a statement: one about the session itself returns its output,
    /// the rest hand their rows to `sink` and return their command tag.
    fn run_statement(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<Output> {
        // What writes in transactions of its own never meets the one
        // below, which refuses a write by itself.
        if self.block.is_none()
            && (self.who.ceiling.read_only || self.default_read_only)
            && writes_apart(stmt)
        {
            return Err(crate::access::read_only_here());
        }
        if let Statement::AlterRoleSet(c) = stmt {
            self.may_begin_with(c)?;
        }
        // (`ON TABLE t` here is this database's `t`.)
        let held;
        let stmt = match stmt {
            Statement::CreateToken {
                databases: None,
                tables: Some(_),
                ..
            } if crate::databases::number(self.kv.instance()) != 0 => {
                let here = crate::databases::here(&*self.kv.begin(TxnOptions::read_only())?)?;
                let mut token = stmt.clone();
                if let Statement::CreateToken { databases, .. } = &mut token {
                    *databases = Some(vec![here]);
                }
                held = token;
                &held
            }
            stmt => stmt,
        };
        if let Some(there) = self.kept_elsewhere(stmt)? {
            if self.block.is_some() {
                return Err(Error::active_txn(
                    "a statement about what another database keeps cannot run inside a \
                     transaction block of this one",
                )
                .with_hint(
                    "The server's roles, tokens, access rules and databases are kept in the \
                     main database: run it outside the block, or there.",
                ));
            }
            let here = std::mem::replace(&mut self.kv, there);
            let (r, _) = crate::catalog_cache::with(Default::default(), || {
                self.run_statement(stmt, params, sink)
            });
            self.kv = here;
            return r;
        }
        if self.block.is_none() && runs_apart(stmt) {
            return self.run_apart(stmt, params, sink);
        }
        self.dispatch(stmt, params, sink)
    }

    /// A statement of definitions that runs in transactions of its own:
    /// as the session's identity with its settings, the event triggers
    /// around it, and in the audit log, as those in one transaction.
    fn run_apart(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<Output> {
        let mut who = (*self.who).clone();
        who.settings = self.settings.clone();
        let who = Arc::new(who);
        self.charge_rate(&who)?;
        let text = self.text.take();
        crate::access::with_who(&who, || {
            let r = self.between_events(stmt, |s| s.dispatch(stmt, params, sink));
            if self.audited {
                let now = crate::datetime::from_system(self.kv.wall_clock());
                let record = crate::datetime::with_now(now, &self.kv, || {
                    Self::statement_record(&who, stmt, text.as_deref(), &r)
                });
                self.audit_apart(record)?;
            }
            r
        })
    }

    /// Runs `f`, which does `stmt` in transactions of its own, the event
    /// triggers before and after it in one of theirs each: one that fails
    /// before refuses the statement, one after does not undo it.
    fn between_events(
        &mut self,
        stmt: &Statement,
        f: impl FnOnce(&mut Self) -> Result<Output>,
    ) -> Result<Output> {
        use crate::triggers::events;
        if !events::watched(&*self.kv.begin(TxnOptions::read_only())?, stmt)? {
            return f(self);
        }
        let before = self.events_of(stmt, events::Part::Before)?;
        let out = f(self)?;
        if let events::Part::After(_) = before {
            self.events_of(stmt, before)?;
        }
        Ok(out)
    }

    /// The event triggers of one side of `stmt` in a transaction, tried
    /// again on a conflict; the other side to come.
    fn events_of(
        &mut self,
        stmt: &Statement,
        part: crate::triggers::events::Part,
    ) -> Result<crate::triggers::events::Part> {
        let who = crate::access::current();
        let mut attempt = 0;
        loop {
            let budget = self.budget(&who)?;
            let (r, next) = crate::triggers::events::alone(part.clone(), || {
                crate::budget::with_budget(budget, || {
                    self.run_unaudited(stmt, &[], &mut Collect::default())
                })
            });
            match r {
                Ok(_) => return Ok(next),
                Err(e) if e.code == "40001" && attempt < 20 => {
                    attempt += 1;
                    self.kv.back_off(attempt);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn dispatch(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<Output> {
        match stmt {
            Statement::Begin(mode) => {
                if self.block.is_none() {
                    let mut mode = mode.clone();
                    if self.default_read_only {
                        mode.read_only.get_or_insert(true);
                    }
                    self.block = Some(Block {
                        txn: None,
                        now: 0,
                        mode,
                        past: false,
                        failed: false,
                        dropped: false,
                        audited: false,
                        savepoints: Vec::new(),
                        foreign: crate::foreign::Held::of_a_block(),
                        deferred: Default::default(),
                        claims: Default::default(),
                        locks: self.advisory.transaction(),
                        sends: self.channels.transaction(),
                        path: BlockPath {
                            before: self.settings.get(schemas::SEARCH_PATH).cloned(),
                            after: self.settings.get(schemas::SEARCH_PATH).cloned(),
                            saved: Vec::new(),
                        },
                    });
                }
                Ok(Output::Command("BEGIN".into()))
            }
            Statement::Commit => {
                // The triggers that wait for it, as a statement of the
                // block's.
                let waits = |b: &Block| !b.failed && b.deferred.has_events();
                if self.block.as_ref().is_some_and(waits) {
                    let now = Statement::SetConstraints {
                        names: None,
                        deferred: false,
                    };
                    let mut nowhere = Collect::default();
                    let mut sink = Counted {
                        sink: &mut nowhere,
                        started: false,
                        rows: 0,
                        cited: None,
                    };
                    if let Err(e) = self.run_statement(&now, &[], &mut sink) {
                        self.run_statement(&Statement::Rollback, &[], &mut sink)?;
                        return Err(e);
                    }
                }
                let Some(mut block) = self.block.take() else {
                    return Ok(Output::Command("COMMIT".into()));
                };
                let path = std::mem::take(&mut block.path);
                self.set_path(path.before);
                if block.failed {
                    return Ok(Output::Command("ROLLBACK".into()));
                }
                if let Some(txn) = block.txn.take() {
                    if let Err(e) = self.check_deferred(&block, &*txn) {
                        txn.rollback();
                        return Err(e);
                    }
                    let committed = (block.foreign).commit_with(&self.kv, txn, &self.channels)?;
                    self.last_commit = self.last_commit.max(committed.into());
                    if block.audited {
                        self.chain_audit();
                    }
                    if block.dropped {
                        crate::online_index::mark_dropped();
                    }
                    self.after_statement(true);
                }
                self.set_path(path.after);
                Ok(Output::Command("COMMIT".into()))
            }
            Statement::Rollback => {
                if let Some(block) = self.block.take() {
                    self.set_path(block.path.before);
                    if let Some(t) = block.txn {
                        t.rollback();
                    }
                }
                Ok(Output::Command("ROLLBACK".into()))
            }
            Statement::Savepoint(name) => {
                let Some(block) = &mut self.block else {
                    return Err(Error::no_active_txn(
                        "SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                if block.failed {
                    return Err(Error::in_failed_txn(
                        "current transaction is aborted, commands ignored until end of transaction block",
                    ));
                }
                if let Some(txn) = &mut block.txn
                    && let Err(e) = txn.savepoint()
                {
                    block.failed = true;
                    return Err(e.into());
                }
                if let Err(e) = block.foreign.savepoint() {
                    block.failed = true;
                    return Err(e);
                }
                block.savepoints.push(name.clone());
                block.deferred.savepoint();
                block.claims.savepoint();
                self.advisory.savepoint();
                self.channels.savepoint();
                let now = self.settings.get(schemas::SEARCH_PATH).cloned();
                block.path.saved.push((now, block.path.after.clone()));
                Ok(Output::Command("SAVEPOINT".into()))
            }
            Statement::RollbackTo(name) => {
                let Some(block) = &mut self.block else {
                    return Err(Error::no_active_txn(
                        "ROLLBACK TO SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                // The innermost of the name (names may repeat).
                let Some(at) = block.savepoints.iter().rposition(|n| n == name) else {
                    block.failed = true;
                    return Err(Error::invalid_savepoint(format!(
                        "savepoint \"{name}\" does not exist"
                    )));
                };
                if let Some(txn) = &mut block.txn {
                    // The ones inside it go, their writes now its own.
                    for _ in at + 1..block.savepoints.len() {
                        txn.release_savepoint();
                    }
                    if let Err(e) = txn.rollback_to_savepoint() {
                        block.failed = true;
                        return Err(e.into());
                    }
                }
                if let Err(e) = block.foreign.rollback_to(at) {
                    block.failed = true;
                    return Err(e);
                }
                block.savepoints.truncate(at + 1);
                block.deferred.rollback_to(at);
                block.claims.rollback_to(at);
                self.advisory.rollback_to(at);
                self.channels.rollback_to(at);
                block.path.saved.truncate(at + 1);
                block.failed = false;
                if let Some((now, after)) = block.path.saved.last().cloned() {
                    block.path.after = after;
                    self.set_path(now);
                }
                Ok(Output::Command("ROLLBACK".into()))
            }
            Statement::Release(name) => {
                let Some(block) = &mut self.block else {
                    return Err(Error::no_active_txn(
                        "RELEASE SAVEPOINT can only be used in transaction blocks",
                    ));
                };
                if block.failed {
                    return Err(Error::in_failed_txn(
                        "current transaction is aborted, commands ignored until end of transaction block",
                    ));
                }
                let Some(at) = block.savepoints.iter().rposition(|n| n == name) else {
                    block.failed = true;
                    return Err(Error::invalid_savepoint(format!(
                        "savepoint \"{name}\" does not exist"
                    )));
                };
                if let Some(txn) = &mut block.txn {
                    for _ in at..block.savepoints.len() {
                        txn.release_savepoint();
                    }
                }
                if let Err(e) = block.foreign.release(at) {
                    block.failed = true;
                    return Err(e);
                }
                block.savepoints.truncate(at);
                block.deferred.release(at);
                block.claims.release(at);
                self.advisory.release(at);
                self.channels.release(at);
                block.path.saved.truncate(at);
                Ok(Output::Command("RELEASE".into()))
            }
            Statement::SetTableOptions { table, options } => {
                // Copied in transactions of its own, while others use
                // the table.
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "ALTER TABLE … SET (…) cannot run inside a transaction block",
                    ));
                }
                let mut engine = None;
                let mut sync_conflict = None;
                for (key, value) in options {
                    match key.to_ascii_lowercase().as_str() {
                        "engine" => engine = Some(catalog::TableEngine::named(value)?),
                        "sync_conflict" => sync_conflict = Some(value),
                        other => {
                            return Err(Error::invalid_parameter(format!(
                                "unrecognized parameter \"{other}\" (ALTER TABLE … SET takes engine, sync_conflict)"
                            )));
                        }
                    }
                }
                {
                    let txn = self.kv.begin(TxnOptions::read_only())?;
                    crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                    crate::stream::refuse_change(&*txn, stmt)?;
                    catalog::table(&*txn, table)?;
                }
                if let Some(rule) = sync_conflict {
                    crate::sync::set_rule(&self.kv, &self.registry, table, rule)?;
                }
                if let Some(engine) = engine {
                    let now = crate::datetime::from_system(self.kv.wall_clock());
                    crate::datetime::with_now(now, &self.kv, || {
                        crate::convert::set_engine(&self.kv, table, engine)
                    })?;
                }
                Ok(Output::Command("ALTER TABLE".into()))
            }
            Statement::SetStorage {
                table,
                kinds,
                columns,
            } => {
                // In transactions of its own, a part at a time, while
                // others use the table.
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "ALTER TABLE … SET STORAGE cannot run inside a transaction block",
                    ));
                }
                let target = {
                    let txn = self.kv.begin(TxnOptions::read_only())?;
                    crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                    crate::stream::refuse_change(&*txn, stmt)?;
                    let t = catalog::table(&*txn, table)?;
                    crate::convert::target(&t, kinds, columns.as_deref())?
                };
                let now = crate::datetime::from_system(self.kv.wall_clock());
                crate::datetime::with_now(now, &self.kv, || {
                    crate::convert::set_storage(&self.kv, table, target)
                })?;
                Ok(Output::Command("ALTER TABLE".into()))
            }
            Statement::AlterColumnType {
                table,
                column,
                ty,
                typmod,
                using,
                using_text,
                concurrently: true,
            } => {
                // In transactions of its own, a part at a time, while
                // others use the table.
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "ALTER COLUMN … TYPE … CONCURRENTLY cannot run inside a transaction block",
                    ));
                }
                {
                    let txn = self.kv.begin(TxnOptions::read_only())?;
                    crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                    crate::stream::refuse_change(&*txn, stmt)?;
                }
                let using = using.as_ref().zip(using_text.as_deref());
                let now = crate::datetime::from_system(self.kv.wall_clock());
                crate::datetime::with_now(now, &self.kv, || {
                    crate::retype::alter(&self.kv, &self.registry, table, column, ty, typmod, using)
                })?;
                Ok(Output::Command("ALTER TABLE".into()))
            }
            Statement::CreateIndex {
                concurrently: true, ..
            } => {
                // In transactions of its own, a part at a time, while
                // others write the table.
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "CREATE INDEX CONCURRENTLY cannot run inside a transaction block",
                    ));
                }
                {
                    let txn = self.kv.begin(TxnOptions::read_only())?;
                    crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                    crate::stream::refuse_change(&*txn, stmt)?;
                }
                let now = crate::datetime::from_system(self.kv.wall_clock());
                crate::datetime::with_now(now, &self.kv, || {
                    crate::online_index::create(&self.kv, &self.registry, stmt, false)
                })?;
                Ok(Output::Command("CREATE INDEX".into()))
            }
            Statement::Forget { .. } if self.block.is_some() => Err(Error::active_txn(
                "FORGET SUBJECT cannot run inside a transaction block",
            )),
            // Live queries: each run at a snapshot of its own, waits with
            // no transaction held (PLAN.md §M16.6 S2).
            Statement::Sync(_) if self.block.is_some() => Err(Error::active_txn(
                "SYNC cannot run inside a transaction block",
            )),
            Statement::Sync(sync) => {
                // As the session's identity, each read under a statement's
                // budget of its own (not the wait), as a live query's.
                let mut who = (*self.who).clone();
                who.settings = self.settings.clone();
                // (Its transactions are its own: those that write look.)
                who.ceiling.read_only |= self.default_read_only;
                let who = Arc::new(who);
                self.charge_rate(&who)?;
                let presented = Arc::clone(&self.presented);
                let mut rounds = std::mem::take(&mut self.synced);
                let this = &*self;
                let budget = || this.budget(&who);
                let now = crate::datetime::from_system(this.kv.wall_clock());
                let r = crate::datetime::with_now(now, &this.kv, || {
                    crate::access::with_who(&who, || {
                        crate::sealed::with_presented(&presented, || {
                            let ctx = crate::live::Context {
                                kv: &*this.kv,
                                reg: &this.registry,
                                budget: &budget,
                                requests: &this.requests,
                            };
                            crate::sync::run(&ctx, &mut rounds, sync, params)
                        })
                    })
                });
                self.synced = rounds;
                r
            }
            Statement::Subscribe { .. } | Statement::Changes { .. } | Statement::Unsubscribe(_)
                if self.block.is_some() =>
            {
                Err(Error::active_txn(
                    "SUBSCRIBE, CHANGES and UNSUBSCRIBE cannot run inside a transaction block",
                ))
            }
            Statement::Subscribe { .. } | Statement::Changes { .. } | Statement::Unsubscribe(_) => {
                // As the session's identity (its privileges, its policies,
                // the subjects' keys it presented), each run under a
                // statement's budget of its own (not the wait).
                let mut who = (*self.who).clone();
                who.settings = self.settings.clone();
                let who = Arc::new(who);
                self.charge_rate(&who)?;
                let presented = Arc::clone(&self.presented);
                let mut live = std::mem::take(&mut self.live);
                let this = &*self;
                let budget = || this.budget(&who);
                // The database's clock for the runs' deadlines (a
                // `statement_timeout`): these statements run outside
                // `run_statement`, which sets it for the others.
                let now = crate::datetime::from_system(this.kv.wall_clock());
                let r = crate::datetime::with_now(now, &this.kv, || {
                    crate::access::with_who(&who, || {
                        crate::sealed::with_presented(&presented, || {
                            let ctx = crate::live::Context {
                                kv: &*this.kv,
                                reg: &this.registry,
                                budget: &budget,
                                requests: &this.requests,
                            };
                            match stmt {
                                Statement::Subscribe { name, query } => {
                                    live.subscribe(&ctx, name, query, params)
                                }
                                Statement::Changes { name, wait } => {
                                    live.changes(&ctx, name, wait.as_ref(), params)
                                }
                                Statement::Unsubscribe(name) => live.unsubscribe(name.as_deref()),
                                _ => unreachable!(),
                            }
                        })
                    })
                });
                self.live = live;
                r
            }
            Statement::Backup { to, full, keep } => {
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "BACKUP cannot run inside a transaction block",
                    ));
                }
                if !self.who.superuser {
                    return Err(crate::access::denied("BACKUP needs a superuser"));
                }
                let done = crate::backup::backup_all(&self.kv, to, *full, *keep)?;
                Ok(Output::Rows {
                    columns: crate::backup::RESULT
                        .iter()
                        .map(|&(name, ty)| OutColumn {
                            name: name.to_string(),
                            ty,
                            not_null: false,
                        })
                        .collect(),
                    rows: done.iter().map(crate::backup::Backup::row).collect(),
                })
            }
            Statement::Database(c) => {
                if self.block.is_some() {
                    return Err(Error::active_txn(format!(
                        "{} cannot run inside a transaction block",
                        c.tag()
                    )));
                }
                crate::access::with_who(&self.who, || c.run(&self.kv))?;
                Ok(Output::Command(c.tag().into()))
            }
            Statement::CreateBranch { .. }
            | Statement::DropBranch { .. }
            | Statement::ResetBranch { .. } => {
                let (verb, tag) = match stmt {
                    Statement::CreateBranch { .. } => ("CREATE BRANCH", "CREATE BRANCH"),
                    Statement::DropBranch { .. } => ("DROP BRANCH", "DROP BRANCH"),
                    _ => ("ALTER BRANCH … RESET", "ALTER BRANCH"),
                };
                if self.block.is_some() {
                    return Err(Error::active_txn(format!(
                        "{verb} cannot run inside a transaction block"
                    )));
                }
                if !self.who.superuser {
                    return Err(crate::access::denied(&format!("{verb} needs a superuser")));
                }
                match stmt {
                    Statement::CreateBranch { name, from, as_of } => {
                        let registry = Arc::clone(&self.registry);
                        crate::branches::create(&self.kv, name, from.as_deref(), &|base| {
                            as_of
                                .as_ref()
                                .map(|a| crate::time_travel::snapshot(base, &registry, a))
                                .transpose()
                        })?
                    }
                    Statement::DropBranch { name, if_exists } => {
                        if crate::branches::drop(&self.kv, name, *if_exists)? {
                            let main = self.kv.branch(nucleus_kv::MAIN_BRANCH)?;
                            let off = crate::schedules::branch_dropped(&main, name)?;
                            if !off.is_empty() {
                                crate::notices::send(
                                    crate::notices::Level::Notice,
                                    Error::with_state(
                                        "00000",
                                        format!(
                                            "schedules of the branch are off: {}",
                                            off.join(", ")
                                        ),
                                    ),
                                );
                            }
                        }
                    }
                    Statement::ResetBranch { name } => crate::branches::reset(&self.kv, name)?,
                    _ => unreachable!(),
                }
                Ok(Output::Command(tag.into()))
            }
            Statement::Vacuum { analyze, tables } => {
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "VACUUM cannot run inside a transaction block",
                    ));
                }
                crate::privileges::authorize_ddl(
                    &*self.kv.begin(TxnOptions::read_only())?,
                    &self.registry,
                    stmt,
                )?;
                self.kv.vacuum()?;
                if *analyze {
                    let each: Vec<Option<String>> = if tables.is_empty() {
                        vec![None]
                    } else {
                        tables.iter().cloned().map(Some).collect()
                    };
                    for table in each {
                        self.run(&Statement::Analyze(table), &[])?;
                    }
                }
                Ok(Output::Command("VACUUM".into()))
            }
            Statement::Checkpoint => {
                if !self.who.superuser {
                    return Err(crate::access::denied("CHECKPOINT needs a superuser"));
                }
                // (In a transaction block too, as PostgreSQL's: it is about
                // what is committed.)
                self.kv.checkpoint()?;
                Ok(Output::Command("CHECKPOINT".into()))
            }
            Statement::RotateKey { purpose } => {
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "ROTATE KEY cannot run inside a transaction block",
                    ));
                }
                if !self.who.superuser {
                    return Err(crate::access::denied("ROTATE KEY needs a superuser"));
                }
                crate::keys::rotate(&self.kv, purpose)?;
                Ok(Output::Command("ROTATE KEY".into()))
            }
            Statement::SetStoragePolicy { table, policy } => {
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "ALTER TABLE … SET STORAGE POLICY cannot run inside a transaction block",
                    ));
                }
                let now = crate::datetime::from_system(self.kv.wall_clock());
                let mut txn = self.kv.begin(TxnOptions::default())?;
                crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                crate::stream::refuse_change(&*txn, stmt)?;
                crate::datetime::with_now(now, &self.kv, || {
                    crate::partition::set_policy(
                        txn.as_mut(),
                        &self.registry,
                        table,
                        policy.as_ref(),
                    )
                })?;
                txn.commit()?;
                // Applied now, and from time to time after (the server).
                crate::partition::apply_policies(&self.kv, Some(table), now)?;
                Ok(Output::Command("ALTER TABLE".into()))
            }
            Statement::SetRetention { table, after } if self.block.is_none() => {
                // Set, then applied at once, and from time to time after
                // (the server's maintenance, §M17 TS4).
                let now = crate::datetime::from_system(self.kv.wall_clock());
                let mut txn = self.kv.begin(TxnOptions::default())?;
                crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                crate::stream::refuse_change(&*txn, stmt)?;
                crate::partition::set_retention(
                    txn.as_mut(),
                    &self.registry,
                    table,
                    after.as_ref(),
                )?;
                txn.commit()?;
                if after.is_some() {
                    crate::partition::apply_retention(&self.kv, &self.registry, Some(table), now)?;
                }
                Ok(Output::Command("ALTER TABLE".into()))
            }
            Statement::SetTransaction(mode) => {
                match &mut self.block {
                    Some(b) if b.txn.is_some() => {
                        return Err(Error::active_txn(
                            "SET TRANSACTION ISOLATION LEVEL must be called before any query",
                        ));
                    }
                    Some(b) => {
                        b.mode.isolation = mode.isolation.or(b.mode.isolation);
                        b.mode.read_only = mode.read_only.or(b.mode.read_only);
                        if mode.as_of.is_some() {
                            b.mode.as_of.clone_from(&mode.as_of);
                        }
                    }
                    None => {}
                }
                Ok(Output::Command("SET".into()))
            }
            Statement::SetCharacteristics(mode) => {
                if let Some(level) = mode.isolation {
                    self.default_isolation = level;
                    let shown = if level == IsolationLevel::Serializable {
                        "serializable"
                    } else {
                        "repeatable read"
                    };
                    self.settings
                        .insert("default_transaction_isolation".into(), shown.into());
                }
                if let Some(on) = mode.read_only {
                    self.set_default_read_only(on);
                }
                Ok(Output::Command("SET".into()))
            }
            Statement::SetPath { path, local } => {
                match &mut self.block {
                    Some(b) if !local => b.path.after = path.clone(),
                    // (`SET LOCAL` outside a block is over as it ends.)
                    None if *local => return Ok(Output::Command("SET".into())),
                    _ => {}
                }
                self.set_path(path.clone());
                Ok(Output::Command("SET".into()))
            }
            Statement::Set { name, value } if name == DEFAULT_READ_ONLY => {
                self.set_default_read_only(
                    !value.eq_ignore_ascii_case("default") && switch(name, value)?,
                );
                Ok(Output::Command("SET".into()))
            }
            // The open transaction's own, as `SET TRANSACTION READ ONLY`.
            Statement::Set { name, value } if name == READ_ONLY => {
                let mode = TxnMode {
                    read_only: Some(switch(name, value)?),
                    ..TxnMode::default()
                };
                self.run_statement(&Statement::SetTransaction(mode), params, sink)
            }
            Statement::Set { name, value } => {
                self.set(name, value)?;
                Ok(Output::Command("SET".into()))
            }
            Statement::Prepare {
                name,
                types,
                statement,
                text,
            } => {
                let r = self.prepare(name, types, statement, text);
                if r.is_err()
                    && let Some(b) = &mut self.block
                {
                    b.failed = true;
                }
                r.map(|()| Output::Command("PREPARE".into()))
            }
            Statement::Deallocate(name) => {
                self.prepared.forget(name.as_deref())?;
                let tag = match name {
                    Some(_) => "DEALLOCATE",
                    None => "DEALLOCATE ALL",
                };
                Ok(Output::Command(tag.into()))
            }
            Statement::Notifications(wait) => {
                if self.block.is_some() {
                    return Err(Error::active_txn(
                        "NOTIFICATIONS cannot run inside a transaction block",
                    ));
                }
                let wait = crate::live::wait_of(wait.as_ref(), params)?;
                let Some(mailbox) = self.channels.mailbox() else {
                    return Err(Error::prerequisite("the session listens to no channel")
                        .with_hint("LISTEN channel first"));
                };
                crate::cancel::wait(wait, || self.requests.check(), |t| Ok(mailbox.wait(t)))?;
                let rows = mailbox.take()?.into_iter().map(|n| {
                    vec![
                        Value::Text(n.channel.clone()),
                        Value::Text(n.payload.clone()),
                        n.session.map_or(Value::Null, |s| Value::Int(s as i64)),
                    ]
                });
                Ok(Output::Rows {
                    columns: notification_columns(),
                    rows: rows.collect(),
                })
            }
            Statement::DiscardAll => {
                self.discard_all()?;
                Ok(Output::Command("DISCARD ALL".into()))
            }
            Statement::Reset(name) => {
                match name {
                    Some(n) => {
                        self.settings.remove(n);
                        if n == "default_transaction_isolation" {
                            self.default_isolation = IsolationLevel::Snapshot;
                        }
                        if n == DEFAULT_READ_ONLY {
                            self.default_read_only = false;
                        }
                        if let Some(value) = self.begins.get(n).cloned() {
                            self.begin_with(n, &value)?;
                        }
                    }
                    None => {
                        self.begin_again();
                        if let Some(b) = &mut self.block {
                            b.path.after = None;
                        }
                    }
                }
                Ok(Output::Command("RESET".into()))
            }
            Statement::Show(name) => {
                let value = match name.as_str() {
                    "transaction_isolation" | "default_transaction_isolation" => {
                        let level = self
                            .block
                            .as_ref()
                            .and_then(|b| b.mode.isolation)
                            .unwrap_or(self.default_isolation);
                        if level == IsolationLevel::Serializable {
                            "serializable"
                        } else {
                            "repeatable read"
                        }
                        .to_string()
                    }
                    READ_ONLY => on_off(self.reads_only()).into(),
                    DEFAULT_READ_ONLY => on_off(self.default_read_only).into(),
                    "server_version" => "16.0 (nucleus)".into(),
                    schemas::SEARCH_PATH => self
                        .settings
                        .get(schemas::SEARCH_PATH)
                        .cloned()
                        .unwrap_or_else(|| schemas::DEFAULT_PATH.into()),
                    "server_encoding" | "client_encoding" => "UTF8".into(),
                    "timezone" => self
                        .settings
                        .get("timezone")
                        .cloned()
                        .unwrap_or_else(|| "UTC".into()),
                    other => self.settings.get(other).cloned().ok_or_else(|| {
                        Error::undefined_object(format!(
                            "unrecognized configuration parameter \"{other}\""
                        ))
                    })?,
                };
                Ok(Output::Rows {
                    columns: vec![OutColumn {
                        name: name.clone(),
                        ty: DataType::Text,
                        not_null: false,
                    }],
                    rows: vec![vec![Value::Text(value)]],
                })
            }
            Statement::SetRole(role) => {
                let who = match self.block.as_ref().and_then(|b| b.txn.as_ref()) {
                    Some(txn) => {
                        crate::roles::set_role(txn.as_ref(), &self.login, role.as_deref())?
                    }
                    None => {
                        let txn = self.kv.begin(TxnOptions::read_only())?;
                        crate::roles::set_role(&*txn, &self.login, role.as_deref())?
                    }
                };
                if let Some(l) = &self.listed {
                    l.set_user(&who.user);
                }
                self.who = Arc::new(who);
                Ok(Output::Command("SET".into()))
            }
            _ => {
                let mut who = (*self.who).clone();
                who.settings = self.settings.clone();
                // (For `current_setting`; `off` is what it says unset.)
                if self.reads_only() {
                    who.settings.insert(READ_ONLY.into(), "on".into());
                }
                let who = Arc::new(who);
                self.charge_rate(&who)?;
                // The database's settings read by the statement's own
                // transaction, unless its embeddings are waited for first.
                let waits = self
                    .settings
                    .get(crate::embedding::PENDING_SETTING)
                    .is_some_and(|v| {
                        crate::embedding::PendingRows::parse(v).ok()
                            == Some(crate::embedding::PendingRows::Wait)
                    });
                let (budget, pending) = if waits {
                    (self.budget(&who)?, None)
                } else {
                    let inputs = self.budget_inputs(&who);
                    let pending: crate::budget::Pending = Box::new(move |txn| inputs.budget(txn));
                    let unsettled = crate::budget::Budget {
                        max_scan: who.ceiling.max_scan,
                        max_rows: who.ceiling.max_rows,
                        requests: crate::cancel::Of(Some(Arc::clone(&self.requests))),
                        ..Default::default()
                    };
                    (unsettled, Some(pending))
                };
                self.wait_for_embeddings(stmt, &budget)?;
                let presented = Arc::clone(&self.presented);
                crate::access::with_who(&who, || {
                    crate::sealed::with_presented(&presented, || {
                        crate::budget::with_budget_pending(budget, pending, || {
                            self.run_in_txn(stmt, params, sink)
                        })
                    })
                })
            }
        }
    }

    /// `embedding.pending = wait`: before a query takes its snapshot, the
    /// embedding columns' jobs done (§M14.22 E4b).
    fn wait_for_embeddings(
        &mut self,
        stmt: &Statement,
        budget: &crate::budget::Budget,
    ) -> Result<()> {
        let wait = self
            .settings
            .get(crate::embedding::PENDING_SETTING)
            .is_some_and(|v| {
                crate::embedding::PendingRows::parse(v).ok()
                    == Some(crate::embedding::PendingRows::Wait)
            });
        if !wait || !matches!(stmt, Statement::Query(_)) {
            return Ok(());
        }
        if self.block.as_ref().is_some_and(|b| b.txn.is_some()) {
            return Err(Error::active_txn(
                "embedding.pending = wait needs a query that begins its transaction (its snapshot would not see the vectors)",
            ));
        }
        crate::embedding::drain(&self.kv, &self.registry, budget)
    }

    /// Runs a statement in a transaction, its rows into `sink`; its
    /// command tag (as `Output::Command`).
    fn run_in_txn(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<Output> {
        let text = self.text.take();
        let planned = self.planned_text.take();
        if !self.audited {
            // A session of the database's own (a probe): neither audited
            // nor in the statement statistics.
            return self.run_unaudited(stmt, params, sink);
        }
        let (start, read, models) = (
            self.kv.elapsed(),
            crate::budget::scanned(),
            crate::budget::model_cost(),
        );
        // Its span's start, while a trace exporter is installed.
        let traced = nucleus_platform::trace::enabled().then(|| self.kv.wall_clock());
        crate::audit::begin_statement();
        // A query serving a request: its read recorded.
        let request = match stmt {
            Statement::Query(_) => self
                .settings
                .get(REQUEST_ID)
                .filter(|v| !v.is_empty())
                .cloned(),
            _ => None,
        };
        if request.is_some() {
            crate::audit::begin_read();
        }
        let mut counted = Counted {
            sink,
            started: false,
            rows: 0,
            cited: request.as_ref().map(|_| (None, Vec::new())),
        };
        crate::sessions::begin_acts();
        let r = self.run_in_txn_audited(stmt, params, text.as_deref(), &mut counted);
        // (For the logs of the databases it reached: `audit_beside`.)
        self.beside_text = text.clone().filter(|_| crate::audit::was_beside());
        crate::audit::end_statement();
        let noted = crate::audit::end_read();
        // What it stopped of other sessions, done whether or not it went
        // through itself.
        for detail in crate::sessions::end_acts() {
            let now = crate::datetime::from_system(self.kv.wall_clock());
            let record = crate::datetime::with_now(now, &self.kv, || {
                crate::audit::record_of(&crate::access::current(), "session", true, "", &detail)
            });
            self.audit_apart(record)?;
        }
        if let (Some(request), Some((tables, Some(at))), Ok(_)) = (&request, noted, &r) {
            let ids = counted.cited.take().map(|(_, ids)| ids).unwrap_or_default();
            let statement = text.as_deref().map_or_else(
                || "(a query)".to_string(),
                |t| crate::statements::redacted(t).into_owned(),
            );
            let params = params
                .iter()
                .enumerate()
                .map(|(i, v)| format!("${} = {}", i + 1, literal(v)))
                .collect::<Vec<_>>()
                .join(", ");
            let detail =
                crate::audit::read_detail(request, &at, &tables, &ids, &params, &statement);
            let now = crate::datetime::from_system(self.kv.wall_clock());
            let record = crate::datetime::with_now(now, &self.kv, || {
                crate::audit::record_of(&crate::access::current(), "read", true, "", &detail)
            });
            self.audit_apart(record)?;
        }
        let elapsed = self.kv.elapsed().saturating_sub(start).saturating_sub(
            std::time::Duration::from_micros(crate::budget::waited() as u64),
        );
        let rows_read = crate::budget::scanned().saturating_sub(read);
        let models = crate::budget::model_cost().since(&models);
        let rows_returned = match &r {
            Ok(_) if counted.started => counted.rows,
            Ok(out) => crate::statements::rows_of(out),
            Err(_) => 0,
        };
        self.counts.statement(read_only(stmt), r.is_ok(), elapsed);
        crate::metrics::statement(
            read_only(stmt),
            r.is_ok(),
            elapsed,
            rows_read,
            rows_returned,
            &models,
        );
        // In the statistics when its text is known (every front end
        // notes it, and `execute`).
        let Some(text) = text.as_deref() else {
            if let Some(began) = traced {
                self.trace_statement(began, elapsed, None, stmt, &r, rows_read, rows_returned);
            }
            return r;
        };
        let normalized = match crate::statements::normalized_again(text)
            .or_else(|| self.normalized.get(text).cloned())
        {
            Some(n) => n,
            None => {
                let n = Arc::new(crate::statements::normalize(text));
                if self.normalized.admits(text) {
                    self.normalized.keep(text.to_string(), n.clone());
                }
                n
            }
        };
        if let Some(began) = traced {
            self.trace_statement(
                began,
                elapsed,
                Some((text, &normalized.1)),
                stmt,
                &r,
                rows_read,
                rows_returned,
            );
        }
        crate::statements::record(
            &self.kv,
            crate::statements::Run {
                text: planned.as_deref().unwrap_or(text),
                normalized: &normalized,
                user: &crate::access::current().user,
                elapsed,
                rows_read,
                models,
                rows_returned,
                ok: r.is_ok(),
                at: crate::datetime::from_system(self.kv.wall_clock()),
            },
        );
        r
    }

    /// The span of a statement that began at `began` and took `elapsed`
    /// (PLAN.md §M14.18 O2b), to the trace exporter: in the client's
    /// trace when it named one — a sqlcommenter comment's `traceparent`
    /// in the statement, else the session's `traceparent` setting — or
    /// in a trace of its own, sampled as the exporter says.  Its text is
    /// the normalized one: constants are `$n`, as in
    /// `nc_catalog.statements`.
    #[allow(clippy::too_many_arguments)]
    fn trace_statement(
        &self,
        began: std::time::SystemTime,
        elapsed: std::time::Duration,
        text: Option<(&str, &str)>,
        stmt: &Statement,
        r: &Result<Output>,
        rows_read: u64,
        rows_returned: u64,
    ) {
        use nucleus_platform::trace::{self, Attr};
        let Some(sink) = trace::sink() else { return };
        let ctx = text
            .and_then(|(t, _)| commented_traceparent(t))
            .or_else(|| self.settings.get(TRACEPARENT).map(String::as_str))
            .and_then(trace::parse_traceparent)
            .unwrap_or_else(trace::new_trace);
        if !ctx.sampled {
            return;
        }
        let start_nanos = began
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let shown = text.map(|(_, shown)| shown);
        let name = shown.and_then(|s| s.split_whitespace().next()).map_or_else(
            || {
                if read_only(stmt) {
                    "query".to_string()
                } else {
                    "statement".to_string()
                }
            },
            str::to_ascii_uppercase,
        );
        let who = crate::access::current();
        let mut attributes = vec![
            ("db.system.name", Attr::Text("nucleus".into())),
            (
                "db.namespace",
                Attr::Text(crate::databases::as_named(&*self.kv)),
            ),
            ("db.operation.name", Attr::Text(name.clone())),
            ("db.user", Attr::Text(who.user.clone())),
            (
                "nucleus.front_end",
                Attr::Text(who.context.front_end.clone()),
            ),
            ("nucleus.rows_read", Attr::Int(rows_read as i64)),
            ("db.response.returned_rows", Attr::Int(rows_returned as i64)),
        ];
        if let Some(shown) = shown {
            attributes.push(("db.query.text", Attr::Text(shown.to_string())));
        }
        let error = r.as_ref().err().map(|e| {
            attributes.push(("db.response.status_code", Attr::Text(e.code.to_string())));
            e.message.clone()
        });
        sink.record(trace::Span {
            trace_id: ctx.trace_id,
            span_id: trace::span_id(),
            parent: ctx.parent,
            name,
            start_nanos,
            end_nanos: start_nanos
                .saturating_add(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)),
            attributes,
            error,
        });
    }

    fn run_unaudited(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
    ) -> Result<Output> {
        match self.run_alone(stmt, params, sink, read_only(stmt)) {
            Err(e) if crate::routines::wants_to_write(&e) => {
                // (It says it all again.)
                drop(crate::notices::take());
                self.run_alone(stmt, params, sink, false)
            }
            r => r,
        }
    }

    /// [`Session::run_unaudited`] in a transaction that `reads` only, or
    /// may write.
    fn run_alone(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        sink: &mut dyn Sink,
        reads: bool,
    ) -> Result<Output> {
        let forced = self.default_read_only || self.kv.is_replica();
        let opts = options(
            &TxnMode::default(),
            self.default_isolation,
            reads || self.default_read_only,
        );
        let mut txn = self.kv.begin(opts)?;
        let now = crate::datetime::from_system(self.kv.wall_clock());
        let before = crate::foreign::install(crate::foreign::Held::of(opts));
        // (Held until the transaction has ended.)
        let mut claims = crate::claims::Claims::default();
        let out = crate::datetime::with_now(now, &self.kv, || {
            crate::claims::lend(&mut claims, || {
                crate::deferred::alone(txn.as_mut(), &self.registry, |txn| {
                    crate::routines::reading(reads && !forced, || {
                        execute(txn, &self.registry, stmt, params, sink)
                    })
                })
            })
        });
        let mut held = crate::foreign::uninstall(before);
        let out = out?;
        let committed = held.commit_with(&self.kv, txn, &self.channels)?;
        let out = self.after_commit(stmt, out, committed)?;
        self.after_statement(!opts.read_only);
        Ok(Output::Command(deliver(stmt, out, sink)?))
    }

    /// What a statement does once its transaction committed, before its
    /// rows go out: a `FORGET`'s scrub (§M14.24 R2b).
    fn after_commit(
        &self,
        stmt: &Statement,
        out: Output,
        committed: nucleus_kv::Timestamp,
    ) -> Result<Output> {
        match stmt {
            Statement::Forget { .. } => {
                crate::forget::finish(&self.kv, &self.registry, out, committed)
            }
            _ => Ok(out),
        }
    }

    /// After a statement outside a transaction block, or a block's
    /// commit (`wrote`: one that may have written): the index methods'
    /// upkeep (an HNSW index's seal, fold and compaction), which this
    /// session pays for — the writers' while they write, after reads too
    /// once they stop, so rows left waiting are folded for the searches.
    /// Its failure is not the statement's: the next one tries again.
    fn after_statement(&self, wrote: bool) {
        let _ = crate::index_method::after_statement(&self.kv, wrote);
        // A dropped index's entries (`DROP INDEX` committed).
        let _ = crate::online_index::after_statement(&self.kv);
        // The embedding columns' jobs, unless a background worker runs
        // them (§M14.22 E4b).
        let _ = crate::embedding::after_statement(&self.kv, &self.registry);
    }

    /// Whether a statement changes the catalog: always in the audit log.
    fn is_ddl(stmt: &Statement) -> bool {
        !matches!(
            stmt,
            Statement::Query(_)
                | Statement::Locking(_)
                | Statement::Insert { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
                | Statement::Merge { .. }
                | Statement::WithStatement { .. }
                | Statement::Beside { .. }
                | Statement::Truncate { .. }
                | Statement::Call { .. }
                | Statement::Do { .. }
                | Statement::Copy { .. }
                | Statement::CopyTo { .. }
                | Statement::Remember(_)
                | Statement::Explain(..)
                | Statement::Lint(_)
                | Statement::Summarize(_)
                | Statement::Describe(_)
                | Statement::Show(_)
                | Statement::Begin(_)
                | Statement::Commit
                | Statement::Rollback
                | Statement::Savepoint(_)
                | Statement::RollbackTo(_)
                | Statement::Release(_)
                | Statement::SetTransaction(_)
                | Statement::SetCharacteristics(_)
                | Statement::Set { .. }
| Statement::SetPath { .. }
                | Statement::Reset(_)
                | Statement::DiscardAll
                | Statement::SetRole(_)
                | Statement::SetConstraints { .. }
                // A stream's and a queue's reads and writes: data's.
                | Statement::Consume { .. }
                | Statement::Take { .. }
                | Statement::EndTask { .. }
                // Sync: a device's reads and writes, data's.
                | Statement::Sync(_)
                // Live queries: reads.
                | Statement::Subscribe { .. }
                | Statement::Changes { .. }
                | Statement::Unsubscribe(_)
                | Statement::Prepare { .. }
                | Statement::Execute { .. }
                | Statement::Deallocate(_)
                | Statement::Listen(_)
                | Statement::Unlisten(_)
                | Statement::Notify { .. }
                | Statement::Notifications(_)
        )
    }

    /// The block's deferred foreign keys checked, as it commits: within a
    /// statement's budget of its own (its timeout, its cancellation).
    fn check_deferred(&self, block: &Block, txn: &dyn KvTxn) -> Result<()> {
        if block.deferred.is_empty() {
            return Ok(());
        }
        let budget = self.budget(&self.who)?;
        crate::datetime::with_now(block.now, &self.kv, || {
            crate::access::with_who(&self.who, || {
                crate::budget::with_budget(budget, || block.deferred.check(txn, &self.registry))
            })
        })
    }

    /// `ALTER TABLE … VALIDATE CONSTRAINT` outside a block: its rows read
    /// at a snapshot, no writer and no other DDL held up.
    fn validate_alone(
        &self,
        stmt: &Statement,
        table: &str,
        name: &str,
        text: Option<&str>,
    ) -> Result<Output> {
        let now = crate::datetime::from_system(self.kv.wall_clock());
        let r = crate::datetime::with_now(now, &self.kv, || {
            if self.who.ceiling.read_only || self.default_read_only || self.kv.is_replica() {
                return Err(crate::access::read_only_here());
            }
            {
                let txn = self.kv.begin(TxnOptions::read_only())?;
                crate::budget::settle(&*txn)?;
                crate::privileges::authorize_ddl(&*txn, &self.registry, stmt)?;
                crate::stream::refuse_change(&*txn, stmt)?;
            }
            crate::fk::validate_alone(&self.kv, &self.registry, table, name, &mut || Ok(()))
        })
        .map(|()| Output::Command("ALTER TABLE".into()));
        let who = crate::access::current();
        let record = crate::datetime::with_now(now, &self.kv, || {
            Self::statement_record(&who, stmt, text, &r)
        });
        self.audit_apart(record)?;
        r
    }

    /// The audit record of a statement that ran (`out`) or was refused.
    fn statement_record(
        who: &crate::access::Who,
        stmt: &Statement,
        text: Option<&str>,
        r: &Result<Output>,
    ) -> crate::audit::Record {
        let kind = if Self::is_ddl(stmt) {
            "ddl"
        } else {
            "statement"
        };
        let detail = match (text, r) {
            (Some(t), _) => crate::statements::redacted(t).into_owned(),
            (None, Ok(Output::Command(tag))) => tag.clone(),
            (None, _) => "(a statement)".to_string(),
        };
        let (ok, code) = match r {
            Ok(_) => (true, String::new()),
            Err(e) => (false, e.code.to_string()),
        };
        let detail = crate::audit::with_sources(detail);
        crate::audit::record_of(who, kind, ok, &code, &detail)
    }

    fn run_in_txn_audited(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        text: Option<&str>,
        sink: &mut Counted,
    ) -> Result<Output> {
        let ddl = Self::is_ddl(stmt);
        let default = self.default_isolation;
        // A block about to begin its transaction at a past snapshot: the
        // block's `AS OF`, else the session's `read_as_of`.
        let past = match &self.block {
            Some(b) if b.txn.is_none() && !b.failed => b
                .mode
                .as_of
                .clone()
                .or_else(|| self.read_as_of())
                .map(|a| self.snapshot_of(&a)),
            _ => None,
        };
        // (Not of what may only read: that writes nothing, no format either.)
        let begins = (self.block.as_ref())
            .map(|b| b.txn.is_none() && !b.failed && !b.mode.read_only.unwrap_or(false));
        if begins.unwrap_or_else(|| writes_beside(stmt))
            && !self.who.ceiling.read_only
            && !self.default_read_only
            && past.is_none()
        {
            self.check_format_apart();
        }
        if let Some(block) = &mut self.block {
            if block.failed {
                return Err(Error::in_failed_txn(
                    "current transaction is aborted, commands ignored until end of transaction block",
                ));
            }
            let first = block.txn.is_none();
            self.advisory.took();
            if first {
                let mut opts = options(&block.mode, default, false);
                opts.read_only |= self.who.ceiling.read_only;
                match past {
                    Some(Ok(at)) => {
                        opts.at = Some(at);
                        block.past = true;
                    }
                    Some(Err(e)) => {
                        block.failed = true;
                        return Err(e);
                    }
                    None => {}
                }
                let mut txn = self.kv.begin(opts)?;
                // The block's savepoints so far: none has a write after it.
                for _ in &block.savepoints {
                    txn.savepoint()?;
                }
                block.txn = Some(txn);
                block.foreign.options = crate::foreign::Held::of(opts).options;
                if block.now == 0 {
                    block.now = crate::datetime::from_system(self.kv.wall_clock());
                }
            }
            let past = block.past;
            let txn = block.txn.as_mut().expect("just started");
            let r = if self.format_checked {
                Ok(())
            } else {
                crate::catalog::check_format(txn.as_mut(), &self.registry)
                    .map(|ok| self.format_checked = ok)
            };
            let now = block.now;
            let before = crate::foreign::install(std::mem::take(&mut block.foreign));
            let waiting = crate::deferred::install(std::mem::take(&mut block.deferred));
            let claims = &mut block.claims;
            let r = r.and_then(|()| {
                crate::datetime::with_now(now, &self.kv, || {
                    crate::catalog_cache::with_text(stmt, text, || {
                        crate::claims::lend(claims, || {
                            let mut run =
                                || execute(txn.as_mut(), &self.registry, stmt, params, sink);
                            match past {
                                true => crate::time_travel::past(run),
                                false => run(),
                            }
                        })
                    })
                })
            });
            block.foreign = crate::foreign::uninstall(before);
            block.deferred = crate::deferred::uninstall(waiting);
            // An index dropped: the block's, until it commits.
            block.dropped |= crate::online_index::take_dropped();
            // In a block a result is handed over at once: nothing commits.
            let r = r.and_then(|out| deliver(stmt, out, sink).map(Output::Command));
            // Recorded in the block's transaction when it went through and
            // the block may write (a block rolled back takes it with it);
            // else apart.
            let who = crate::access::current();
            let mut apart = None;
            let read_none = crate::audit::noted().is_empty();
            // A read's record is no write of the block's, which may be for
            // another database (§M30 A14); one that wrote there wrote
            // nothing here.
            let beside = block.foreign.wrote_beside() || (read_only(stmt) && txn.wrote_nothing());
            let wanted = crate::datetime::with_now(now, &self.kv, || -> Result<bool> {
                if !ddl
                    && !crate::audit::wanted(txn.as_ref(), &who, &crate::audit::end_statement())?
                {
                    return Ok(false);
                }
                let record = Self::statement_record(&who, stmt, text, &r);
                if r.is_ok()
                    && !beside
                    && !block.mode.read_only.unwrap_or(false)
                    && !who.ceiling.read_only
                    && !self.kv.is_replica()
                {
                    crate::audit::wait(&*self.kv, txn.as_mut(), record)?;
                    block.audited = true;
                } else {
                    apart = Some(record);
                }
                Ok(true)
            });
            if r.is_err() {
                block.failed = true;
            }
            // What follows an advisory lock sees what its last holder
            // committed: a block that has taken one and read no table
            // begins again.
            if self.advisory.took()
                && first
                && read_none
                && r.is_ok()
                && read_only(stmt)
                && block.foreign.is_empty()
                && txn.wrote_nothing()
                && let Some(txn) = block.txn.take()
            {
                txn.rollback();
            }
            wanted?;
            if let Some(record) = apart {
                self.audit_apart(record)?;
            }
            return r;
        }
        if let Statement::AlterTable {
            table,
            change: crate::ast::TableChange::ValidateConstraint(name),
        } = stmt
        {
            return self.validate_alone(stmt, table, name, text);
        }
        // Autocommit, retried on conflicts.
        let mut opts = options(&TxnMode::default(), default, read_only(stmt));
        opts.read_only |= self.who.ceiling.read_only || self.default_read_only;
        if let Some(as_of) = self.read_as_of() {
            opts.at = Some(self.snapshot_of(&as_of)?);
        }
        // A query found to call a routine that may write runs again in a
        // transaction that may; one known to at once.
        let may = !opts.read_only || {
            !self.who.ceiling.read_only
                && !self.default_read_only
                && !self.kv.is_replica()
                && opts.at.is_none()
        };
        if may
            && opts.read_only
            && !self.writers.is_empty()
            && text.is_some_and(|t| self.writers.contains(t))
        {
            opts.read_only = false;
        }
        let mut attempt = 0;
        loop {
            // (Each try says it all again.)
            drop(crate::notices::take());
            // DDL one at a time in this process (`audit::ddl_turn`), till
            // this try ends: two at once never both commit.
            // Among a cluster's servers too (`Kv::schema_turn`, gh #62).
            let turn = if ddl {
                crate::audit::ddl_turn(self.kv.instance())?.map(|t| {
                    let mut go_on = || crate::budget::check_cancelled().is_ok();
                    (self.kv.schema_turn(&mut go_on), t)
                })
            } else {
                None
            };
            crate::budget::check_cancelled()?;
            let mut txn = self.kv.begin(opts)?;
            let now = crate::datetime::from_system(self.kv.wall_clock());
            let who = crate::access::current();
            let mut apart = None;
            // (A `TAKE` run again after a conflict spreads its choice.)
            crate::queue::set_retry(attempt);
            // The budget's database settings read here, at the present (a
            // snapshot in the past would give the past's).
            let settled = match opts.at {
                None => crate::budget::settle(&*txn),
                Some(_) => Ok(()),
            };
            let before = crate::foreign::install(crate::foreign::Held::of(opts));
            // (Released as this try ends, its transaction before them.)
            let mut claims = crate::claims::Claims::default();
            let _locks = self.advisory.transaction();
            let _sends = self.channels.transaction();
            // What a procedure's `COMMIT` ends (`None`: this statement
            // calls none).
            let hosted = matches!(stmt, Statement::Call { .. } | Statement::Do { .. });
            let kv = Arc::clone(&self.kv);
            let before_commit = || -> std::rc::Rc<dyn Fn(&mut dyn KvTxn) -> Result<()>> {
                let (who, stmt, text) = (who.clone(), stmt.clone(), text.map(str::to_string));
                let kv = Arc::clone(&kv);
                std::rc::Rc::new(move |txn| {
                    let touched = crate::audit::end_statement();
                    crate::audit::begin_statement();
                    if !txn.wrote_nothing() && crate::audit::wanted(&*txn, &who, &touched)? {
                        let done = Ok(Output::Command(String::new()));
                        let record = Self::statement_record(&who, &stmt, text.as_deref(), &done);
                        crate::audit::wait(&*kv, txn, record)?;
                    }
                    Ok(())
                })
            };
            let mut ended = None;
            let r = settled
                .and_then(|()| self.check_format(txn.as_mut()))
                .and_then(|()| {
                    crate::datetime::with_now(now, &self.kv, || {
                        crate::catalog_cache::with_text(stmt, text, || {
                            crate::claims::lend(&mut claims, || {
                                crate::deferred::alone(txn.as_mut(), &self.registry, |txn| {
                                    crate::routines::reading(may && opts.read_only, || {
                                        let mut run = || {
                                            let mut run =
                                                || execute(txn, &self.registry, stmt, params, sink);
                                            match opts.at {
                                                Some(_) => crate::time_travel::past(run),
                                                None => run(),
                                            }
                                        };
                                        if !hosted {
                                            return run();
                                        }
                                        let r;
                                        (r, ended) =
                                            crate::renewal::host(opts, before_commit(), run);
                                        r
                                    })
                                })
                            })
                        })
                    })
                });
            if let Some(at) = ended {
                self.last_commit = self.last_commit.max(at.into());
            }
            if matches!(&r, Err(e) if crate::routines::wants_to_write(e)) {
                crate::foreign::uninstall(before);
                opts.read_only = false;
                if let Some(t) = text {
                    if self.writers.len() >= 256 {
                        self.writers.clear();
                    }
                    self.writers.insert(t.to_string());
                }
                continue;
            }
            // (Rolled back when dropped, unless committed below.)
            let mut held = crate::foreign::uninstall(before);
            let sent = held.sent;
            // In the statement's transaction when it went through and may
            // write; else apart (a read, a refusal).
            // (A procedure's own commits may have left theirs too.)
            let mut waits = ended.is_some();
            let decided = crate::datetime::with_now(now, &self.kv, || -> Result<()> {
                let touched = crate::audit::end_statement();
                crate::audit::begin_statement();
                if ddl || crate::audit::wanted(txn.as_ref(), &who, &touched)? {
                    let record = Self::statement_record(&who, stmt, text, &r);
                    // One that changed nothing (`CREATE … IF NOT EXISTS` of
                    // what is there) records apart, in turn with this
                    // process's other records: in its transaction, the
                    // chain's head was all it wrote, and twenty at once
                    // conflicted past their retries.
                    if r.is_ok() && !opts.read_only && !self.kv.is_replica() && !txn.wrote_nothing()
                    {
                        crate::audit::wait(&*self.kv, txn.as_mut(), record)?;
                        waits = true;
                    } else {
                        apart = Some(record);
                    }
                }
                Ok(())
            });
            // A finished statement's rows (`RETURNING`) are handed over
            // once it has committed, so a retried one sends them once.
            let r = decided.and(r).and_then(|out| {
                let committed = held.commit_with(&self.kv, txn, &self.channels)?;
                self.last_commit = self.last_commit.max(committed.into());
                let out = self.after_commit(stmt, out, committed)?;
                deliver(stmt, out, sink).map(Output::Command)
            });
            if waits && (r.is_ok() || ended.is_some()) {
                self.chain_audit();
            }
            match r {
                // DDL (a `CREATE INDEX`, an `ALTER COLUMN … TYPE`) that
                // met a write committed under it: run online instead
                // (issue #18) — unless it cannot be, and runs again.
                Err(e) if e.code == "40001" && crate::online_index::may_fall_back(stmt) => {
                    // (Its build may take long: others' DDL goes on.)
                    drop(turn);
                    let online = crate::datetime::with_now(now, &self.kv, || {
                        crate::online_index::instead(&self.kv, &self.registry, stmt)
                    });
                    let out = match online {
                        Ok(None) => {
                            attempt += 1;
                            self.kv.back_off(attempt);
                            continue;
                        }
                        Ok(Some(tag)) => Ok(Output::Command(tag.into())),
                        Err(e) => Err(e),
                    };
                    let record = crate::datetime::with_now(now, &self.kv, || {
                        Self::statement_record(&who, stmt, text, &out)
                    });
                    self.audit_apart(record)?;
                    if out.is_ok() {
                        self.after_statement(true);
                    }
                    return out;
                }
                // (Not once part of a query's result has gone out.)  A
                // DDL statement, rare and each writing the catalog's shared
                // keys (the table ids' sequence),
                // has more tries: 20 creating tables at once lost 10 tries
                // one in three.
                Err(e)
                    if e.code == "40001"
                        && attempt < if ddl { DDL_RETRIES } else { 10 }
                        && !sink.started
                        // (What it committed stays: not twice.)
                        && ended.is_none()
                        && !sent =>
                {
                    attempt += 1;
                    // (Not held through the wait: others' DDL goes on.)
                    drop(turn);
                    self.kv.back_off(attempt);
                }
                // A `TAKE` that lost every try to other takers: no task is
                // free for it now — every one it reached was taken
                // meanwhile — so none, as a `SKIP LOCKED` read finds none,
                // rather than an error each consumer must retry (16 takers
                // on a queue's last few tasks met it every few thousand).
                Err(e)
                    if e.code == "40001"
                        && !sink.started
                        && matches!(stmt, Statement::Take { .. }) =>
                {
                    let Statement::Take { queue, columns, .. } = stmt else {
                        unreachable!("matched above")
                    };
                    let txn = self.kv.begin(nucleus_kv::TxnOptions::read_only())?;
                    let columns = crate::queue::take_columns(&*txn, queue, columns)?;
                    return Ok(Output::Rows {
                        columns,
                        rows: Vec::new(),
                    });
                }
                r => {
                    if let Some(record) = apart
                        && !matches!(&r, Err(e) if e.code == "40001")
                    {
                        self.audit_apart(record)?;
                    }
                    if r.is_ok() {
                        self.after_statement(!opts.read_only);
                    }
                    return r;
                }
            }
        }
    }

    /// The parameter types and result columns of a statement, without
    /// running it (for the extended query protocol) — kept by its `text`,
    /// when given, while the catalog holds.
    pub fn describe(
        &mut self,
        stmt: &Statement,
        text: Option<&str>,
    ) -> Result<(Vec<Option<DataType>>, Option<Vec<OutColumn>>)> {
        // Under a clock: binding a table read `AS OF` names its snapshot
        // (a time evaluated now).
        let now = crate::datetime::from_system(self.kv.wall_clock());
        let kv = Arc::clone(&self.kv);
        if let Statement::Execute { name, args, .. } = stmt {
            let p = self.prepared.get(name)?;
            p.takes(name, args.len())?;
            let mut params = Vec::new();
            for (a, t) in args.iter().zip(&p.params) {
                if let crate::ast::Expr::Param(n) = a {
                    params.resize(params.len().max(*n), None);
                    params[n - 1] = *t;
                }
            }
            return Ok((params, p.columns.clone()));
        }
        self.with_catalog(|s| {
            let resolved = s.resolved(stmt, text)?;
            let stmt = resolved.as_ref().map_or(stmt, |(stmt, _)| stmt);
            crate::datetime::with_now(now, &kv, || s.describe_here(stmt, text))
        })
    }

    /// [`Session::describe`], the first parameters' types given.
    fn describe_with(
        &mut self,
        stmt: &Statement,
        types: &[crate::ast::SqlType],
    ) -> Result<Described> {
        let now = crate::datetime::from_system(self.kv.wall_clock());
        let kv = Arc::clone(&self.kv);
        self.with_catalog(|s| {
            let resolved = s.resolved(stmt, None)?;
            let stmt = resolved.as_ref().map_or(stmt, |(stmt, _)| stmt);
            crate::datetime::with_now(now, &kv, || {
                s.with_reading(|txn| {
                    let mut binder = Binder::new(txn, &s.registry).checked();
                    binder.params = types
                        .iter()
                        .map(|t| Ok(Some(crate::binder::column_type(txn, &s.registry, t)?)))
                        .collect::<Result<_>>()?;
                    let columns = Self::columns_in(&mut binder, txn, stmt)?;
                    Ok((binder.params, columns))
                })
            })
        })
    }

    fn describe_here(
        &mut self,
        stmt: &Statement,
        text: Option<&str>,
    ) -> Result<(Vec<Option<DataType>>, Option<Vec<OutColumn>>)> {
        let own;
        let txn: &dyn KvTxn = match self.block.as_ref().and_then(|b| b.txn.as_deref()) {
            Some(t) => t,
            None => {
                own = self.kv.begin(TxnOptions::read_only())?;
                own.as_ref()
            }
        };
        let Some(text) = text else {
            return Self::describe_in(txn, &self.registry, stmt);
        };
        let reg = &self.registry;
        let d = crate::catalog_cache::memo_fitting(
            txn,
            crate::catalog_cache::Part::Describe,
            text,
            |d: &Arc<(Statement, Described)>| d.0 == *stmt,
            || Ok(Arc::new((stmt.clone(), Self::describe_in(txn, reg, stmt)?))),
        )?;
        Ok(d.1.clone())
    }

    /// [`Session::describe`] in `txn`.
    fn describe_in(txn: &dyn KvTxn, reg: &Registry, stmt: &Statement) -> Result<Described> {
        let mut binder = Binder::new(txn, reg).checked();
        let columns = Self::columns_in(&mut binder, txn, stmt)?;
        Ok((binder.params, columns))
    }

    /// The columns of `stmt`'s rows, if it has rows, bound by `binder`
    /// (its parameters' types noted there).
    fn columns_in(
        binder: &mut Binder,
        txn: &dyn KvTxn,
        stmt: &Statement,
    ) -> Result<Option<Vec<OutColumn>>> {
        if let Some(ret) = crate::triggers::instead::describe(binder, stmt)? {
            return Ok(ret.map(|(_, columns)| columns));
        }
        Ok(match stmt {
            Statement::WithStatement {
                recursive,
                ctes,
                body,
            } => {
                // Each data-modifying CTE given as its columns, no rows.
                let mut all = Vec::with_capacity(ctes.len());
                let described = |binder: &mut Binder, stmt: &Statement, all: &[GivenCte]| match stmt
                {
                    Statement::Beside {
                        database,
                        statement,
                    } => crate::beside_write::describe(binder, database, statement, all),
                    stmt => Self::columns_in(binder, txn, stmt),
                };
                for cte in ctes {
                    let given = match cte {
                        crate::ast::StatementCte::Query(cte) => GivenCte::Query {
                            cte: cte.clone(),
                            recursive: *recursive,
                        },
                        crate::ast::StatementCte::Modifying {
                            name,
                            columns,
                            statement,
                        } => match described(binder, statement, &all)? {
                            Some(cols) => GivenCte::Rows {
                                name: name.clone(),
                                aliases: columns.clone(),
                                columns: cols.into_iter().map(|c| (c.name, Some(c.ty))).collect(),
                                rows: vec![],
                            },
                            None => GivenCte::Unreturning(name.clone()),
                        },
                    };
                    binder.give_ctes(std::slice::from_ref(&given))?;
                    all.push(given);
                }
                described(binder, body, &all)?
            }
            Statement::Beside {
                database,
                statement,
            } => crate::beside_write::describe(binder, database, statement, &[])?,
            Statement::Call { name, args } => {
                let (r, _) = binder.procedure(name, args)?;
                let columns = r.output(txn)?;
                (!columns.is_empty())
                    .then(|| columns_of(columns.into_iter().map(|(n, t)| (n, Some(t)))))
            }
            Statement::Locking(q) => {
                Self::columns_in(binder, txn, &Statement::Query((**q).clone()))?
            }
            Statement::Query(q) => {
                let b = binder.query(q)?;
                Some(
                    b.scope
                        .cols
                        .into_iter()
                        .map(|c| OutColumn {
                            name: c.name,
                            ty: c.ty.unwrap_or(DataType::Text),
                            not_null: c.not_null,
                        })
                        .collect(),
                )
            }
            Statement::Subscribe { query, .. } => {
                let b = binder.query(query)?;
                let cols: Vec<OutColumn> = b
                    .scope
                    .cols
                    .into_iter()
                    .map(|c| OutColumn {
                        name: c.name,
                        ty: c.ty.unwrap_or(DataType::Text),
                        not_null: c.not_null,
                    })
                    .collect();
                Some(crate::live::out_columns(&cols))
            }
            Statement::Consume {
                stream, columns, ..
            } => Some(crate::stream::columns(txn, stream, columns)?),
            Statement::Take { queue, columns, .. } => {
                Some(crate::queue::take_columns(txn, queue, columns)?)
            }
            Statement::EndTask { fail: true, .. } => Some(crate::queue::fail_columns()),
            Statement::Sync(crate::ast::Sync::Exchange(_) | crate::ast::Sync::Request(_)) => {
                Some(crate::sync::out_columns())
            }
            Statement::Notifications(wait) => {
                if let Some(crate::ast::Wait::Param(n)) = wait {
                    binder.note_param(n - 1, Some(DataType::BigInt));
                }
                Some(notification_columns())
            }
            Statement::Lint(_) => Some(columns_of(
                ["rule", "place", "finding", "fix"].map(|c| (c.to_string(), Some(DataType::Text))),
            )),
            Statement::Summarize(_) => Some(crate::summarize::columns()),
            Statement::Describe(_) => Some(describe_columns()),
            Statement::Explain(..) => Some(vec![OutColumn {
                name: "QUERY PLAN".into(),
                ty: DataType::Text,
                not_null: false,
            }]),
            Statement::CreateToken { .. } => Some(columns_of(
                ["name", "login", "secret"].map(|c| (c.to_string(), Some(DataType::Text))),
            )),
            Statement::Remember(r) => {
                binder.query(&crate::memory::clauses(r))?;
                let (t, _) = crate::memory::store(txn, &r.store)?;
                Some(vec![
                    OutColumn {
                        name: crate::memory::RESULT[0].into(),
                        ty: t.columns[0].ty,
                        not_null: false,
                    },
                    OutColumn {
                        name: crate::memory::RESULT[1].into(),
                        ty: DataType::Text,
                        not_null: false,
                    },
                ])
            }
            Statement::Forget { subject } => {
                let q = crate::ast::Query {
                    with: None,
                    body: crate::ast::SetExpr::Select(Box::new(crate::ast::Select {
                        distinct: false,
                        distinct_on: Vec::new(),
                        items: vec![crate::ast::SelectItem::Expr {
                            expr: subject.clone(),
                            alias: None,
                        }],
                        from: vec![],
                        filter: None,
                        group_by: vec![],
                        grouping_sets: None,
                        having: None,
                        windows: vec![],
                    })),
                    order_by: vec![],
                    limit: None,
                    offset: None,
                    locking: Vec::new(),
                };
                binder.query(&q)?;
                Some(columns_of(
                    crate::forget::RESULT.map(|(name, ty)| (name.to_string(), Some(ty))),
                ))
            }
            Statement::Show(name) => Some(vec![OutColumn {
                name: name.clone(),
                ty: DataType::Text,
                not_null: false,
            }]),
            Statement::Backup { .. } => Some(columns_of(
                crate::backup::RESULT.map(|(name, ty)| (name.to_string(), Some(ty))),
            )),
            Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
                if crate::foreign_write::elsewhere(txn, stmt)? =>
            {
                let call = crate::ext::CallContext::new(txn, binder.registry());
                let t = crate::foreign_write::target(&call, stmt)?.expect("checked");
                crate::foreign_write::describe(binder, &t, stmt)?.map(columns_of)
            }
            Statement::Insert {
                table,
                alias,
                columns,
                overriding,
                source,
                on_conflict,
                returning,
            } => {
                // `VALUES ($1, …)`: a parameter takes its target column's type.
                let via = binder.through_only(table, on_conflict.is_some(), "ON CONFLICT")?;
                let t = match &via {
                    Some(v) => v.table.clone(),
                    None => catalog::table(txn, table)?,
                };
                let targets: Vec<usize> = match columns {
                    _ if via.is_some() => dml::targets_through(&t, columns, via.as_ref())?,
                    None => (0..t.columns.len()).collect(),
                    Some(names) => names.iter().filter_map(|n| t.column(n)).collect(),
                };
                let (source, _) = dml::insert_source(txn, &t, &targets, *overriding, source)?;
                let source = &*source;
                if let crate::ast::SetExpr::Values(rows) = &source.body {
                    for row in rows {
                        for (j, e) in row.iter().enumerate() {
                            if let (crate::ast::Expr::Param(n), Some(&c)) = (e, targets.get(j)) {
                                binder.note_param(n - 1, Some(t.columns[c].ty));
                            }
                        }
                    }
                }
                let types = targets.iter().map(|&c| t.columns[c].ty).collect();
                let _ = binder.insert_source(source, types)?;
                // `DO UPDATE SET c = $1`: its parameters' types too.
                if let Some(oc) = on_conflict {
                    dml::describe_upsert(binder, &t, alias.as_deref(), oc)?;
                }
                returning_columns(binder, txn, table, alias.as_deref(), returning)?
            }
            Statement::Merge { .. } => crate::joined::describe(binder, stmt)?,
            Statement::Update { from, .. } if !from.is_empty() => {
                crate::joined::describe(binder, stmt)?
            }
            Statement::Delete { using, .. } if !using.is_empty() => {
                crate::joined::describe(binder, stmt)?
            }
            Statement::Update {
                table,
                alias,
                assignments,
                filter,
                returning,
                ..
            } => {
                let via = binder.through(table)?;
                let t = match &via {
                    Some(v) => v.table.clone(),
                    None => catalog::table(txn, table)?,
                };
                let scope = crate::binder::view_write::scope_of(via.as_ref(), &t, alias.as_deref());
                for (col, e) in assignments {
                    let at = match &via {
                        Some(v) => Some(v.column(col, "update")?),
                        None => t.column(col),
                    };
                    let e = match at {
                        Some(c) => dml::assigned(binder.txn(), &t, c, e)?,
                        None => std::borrow::Cow::Borrowed(e),
                    };
                    // A parameter assigned to a column takes its type.
                    if let (crate::ast::Expr::Param(n), Some(c)) = (&*e, at) {
                        binder.note_param(n - 1, Some(t.columns[c].ty));
                    }
                    binder.expr(&e, &scope)?;
                }
                if let Some(f) = filter {
                    binder.condition(f, &scope)?;
                }
                returning_columns(binder, txn, table, alias.as_deref(), returning)?
            }
            Statement::Delete {
                table,
                alias,
                filter,
                returning,
                ..
            } => {
                let via = binder.through(table)?;
                let t = match &via {
                    Some(v) => v.table.clone(),
                    None => catalog::table(txn, table)?,
                };
                if let Some(f) = filter {
                    let scope =
                        crate::binder::view_write::scope_of(via.as_ref(), &t, alias.as_deref());
                    binder.condition(f, &scope)?;
                }
                returning_columns(binder, txn, table, alias.as_deref(), returning)?
            }
            _ => None,
        })
    }
}

fn returning_columns(
    binder: &mut Binder,
    txn: &dyn KvTxn,
    table: &str,
    alias: Option<&str>,
    items: &[crate::ast::SelectItem],
) -> Result<Option<Vec<OutColumn>>> {
    if items.is_empty() {
        return Ok(None);
    }
    if let Some(v) = binder.through(table)? {
        let scope = v.scope_as(alias);
        let mut cols = Vec::new();
        for item in items {
            match item {
                crate::ast::SelectItem::Expr { expr, alias } => {
                    let (_, ty) = binder.expr(expr, &scope)?;
                    cols.push(OutColumn {
                        name: alias
                            .clone()
                            .unwrap_or_else(|| crate::binder::default_name(expr)),
                        ty: ty.unwrap_or(DataType::Text),
                        not_null: false,
                    });
                }
                _ => cols.extend(v.whole(binder)?.into_iter().map(|(_, name, ty)| OutColumn {
                    name,
                    ty,
                    not_null: false,
                })),
            }
        }
        return Ok(Some(cols));
    }
    let t = catalog::table(txn, table)?;
    let scope = dml::table_scope_as(&t, alias);
    let mut cols = Vec::new();
    for item in items {
        match item {
            crate::ast::SelectItem::Expr { expr, alias } => {
                let (x, ty) = binder.expr(expr, &scope)?;
                let name = alias
                    .clone()
                    .unwrap_or_else(|| crate::binder::default_name(expr));
                let not_null = match x {
                    crate::expr::Expr::Column(i) => scope.cols.get(i).is_some_and(|c| c.not_null),
                    crate::expr::Expr::Literal(v) => !v.is_null(),
                    _ => false,
                };
                cols.push(OutColumn {
                    name,
                    ty: ty.unwrap_or(DataType::Text),
                    not_null,
                });
            }
            _ => cols.extend(t.columns.iter().map(|c| OutColumn {
                name: c.name.clone(),
                ty: c.ty,
                not_null: !c.nullable,
            })),
        }
    }
    Ok(Some(cols))
}

/// An `INSERT`, `UPDATE` or `DELETE` run, `given` its statement's CTEs.
pub(crate) fn modify(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    params: &[Value],
    given: &[GivenCte],
) -> Result<dml::Written> {
    if let Statement::Beside {
        database,
        statement,
    } = stmt
    {
        return crate::beside_write::modify(txn, reg, database, statement, params, given);
    }
    // Bound once: kept by its text once the text came again.  (A write
    // given CTEs' rows has none; what a trigger is given is that run's.)
    let text = crate::catalog_cache::statement_text()
        .filter(|_| given.is_empty() && !crate::triggers::has_transitions())
        .filter(|t| crate::catalog_cache::admits(crate::catalog_cache::Part::Write, t));
    if let Some(text) = text {
        let kept = dml::KeptWrite::of(&*txn, reg, stmt, &text)?;
        if let Some(w) = kept.run(txn, reg, params)? {
            return Ok(w);
        }
    }
    if let Some(w) = crate::foreign_write::modify(txn, reg, stmt, params, given)? {
        return Ok(w);
    }
    match stmt {
        Statement::Insert {
            table,
            alias,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        } => dml::insert(
            txn,
            reg,
            table,
            alias.as_deref(),
            columns,
            *overriding,
            source,
            on_conflict.as_deref(),
            returning,
            params,
            given,
        ),
        Statement::Update {
            table,
            alias,
            assignments,
            from,
            filter,
            returning,
        } => dml::update(
            txn,
            reg,
            table,
            alias.as_deref(),
            assignments,
            from,
            filter.as_ref(),
            returning,
            params,
            given,
        ),
        Statement::Delete {
            table,
            alias,
            using,
            filter,
            returning,
        } => dml::delete(
            txn,
            reg,
            table,
            alias.as_deref(),
            using,
            filter.as_ref(),
            returning,
            params,
            given,
        ),
        Statement::Merge {
            table,
            alias,
            source,
            on,
            clauses,
            returning,
        } => crate::joined::merge(
            txn,
            reg,
            table,
            alias.as_deref(),
            source,
            on,
            clauses,
            returning,
            params,
            given,
        ),
        _ => Err(Error::internal("not an INSERT, UPDATE, DELETE or MERGE")),
    }
}

/// `WITH … statement` with data-modifying CTEs or before `INSERT`,
/// `UPDATE` or `DELETE`: the CTEs run first, in order, each given the
/// CTEs before it — a query's rows and a data-modifying statement's
/// `RETURNING` rows kept (a query read once, where it stands, as
/// PostgreSQL materializes it: a statement after it reads what it read,
/// not what was written since) —, then the statement, given them all.
/// A part reading a table itself sees the writes of the parts before it
/// (PostgreSQL's all read the statement's snapshot); `WITH RECURSIVE`'s
/// queries are bound where they are read.
fn with_statement(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    recursive: bool,
    ctes: &[crate::ast::StatementCte],
    body: &Statement,
    params: &[Value],
    sink: &mut dyn Sink,
) -> Result<Output> {
    let mut given = Vec::with_capacity(ctes.len());
    for cte in ctes {
        given.push(match cte {
            crate::ast::StatementCte::Query(cte) if !recursive => {
                let ro: &dyn KvTxn = &*txn;
                let mut binder = Binder::new(ro, reg).checked();
                binder.give_ctes(&given)?;
                let bound = binder.query(&cte.query)?;
                let plan = optimize(bound.plan, ro);
                let mut ctx = Ctx::new(ro, reg, params);
                ctx.needed = crate::prune::needed(&plan);
                let mut rows = Vec::new();
                for row in exec::build(&plan, &ctx, None)? {
                    rows.push(row?);
                    crate::budget::charge_rows(rows.len())?;
                }
                GivenCte::Rows {
                    name: cte.name.clone(),
                    aliases: cte.columns.clone(),
                    columns: bound
                        .scope
                        .cols
                        .into_iter()
                        .map(|c| (c.name, c.ty))
                        .collect(),
                    rows,
                }
            }
            crate::ast::StatementCte::Query(cte) => GivenCte::Query {
                cte: cte.clone(),
                recursive,
            },
            crate::ast::StatementCte::Modifying {
                name,
                columns,
                statement,
            } => match modify(txn, reg, statement, params, &given)?.returning {
                Some((cols, rows)) => GivenCte::Rows {
                    name: name.clone(),
                    aliases: columns.clone(),
                    columns: cols,
                    rows,
                },
                None => GivenCte::Unreturning(name.clone()),
            },
        });
    }
    let tag = match body {
        body if tag_of(body).is_some() => tag_of(body).unwrap_or_default(),
        Statement::Query(q) => {
            let ro: &dyn KvTxn = &*txn;
            let mut binder = Binder::new(ro, reg).checked();
            binder.give_ctes(&given)?;
            let bound = binder.query(q)?;
            let plan = optimize(bound.plan, ro);
            let mut ctx = Ctx::new(ro, reg, params);
            ctx.needed = crate::prune::needed(&plan);
            sink.columns(&columns_of(
                bound.scope.cols.into_iter().map(|c| (c.name, c.ty)),
            ))?;
            let mut n = 0;
            for row in exec::build(&plan, &ctx, None)? {
                let row = row?;
                crate::budget::charge_rows(n + 1)?;
                if sink.row(row)?.is_break() {
                    break;
                }
                n += 1;
            }
            return Ok(Output::Command(format!("SELECT {n}")));
        }
        _ => return Err(Error::internal("a WITH statement's body")),
    };
    Ok(written(tag, modify(txn, reg, body, params, &given)?))
}

/// Whether `stmt` names a database whose table it writes.
fn writes_beside(stmt: &Statement) -> bool {
    match stmt {
        Statement::Beside { .. } => true,
        Statement::WithStatement { ctes, body, .. } => {
            writes_beside(body)
                || ctes.iter().any(|c| match c {
                    crate::ast::StatementCte::Modifying { statement, .. } => {
                        writes_beside(statement)
                    }
                    crate::ast::StatementCte::Query(_) => false,
                })
        }
        _ => false,
    }
}

/// The command tag of a statement that writes rows, before their number.
fn tag_of(stmt: &Statement) -> Option<&'static str> {
    match stmt {
        Statement::Insert { .. } => Some("INSERT 0"),
        Statement::Update { .. } => Some("UPDATE"),
        Statement::Delete { .. } => Some("DELETE"),
        Statement::Merge { .. } => Some("MERGE"),
        Statement::Beside { statement, .. } => tag_of(statement),
        _ => None,
    }
}

/// Whether `stmt` writes a table by other tables' rows
/// ([`crate::joined`]).
fn joins(stmt: &Statement) -> bool {
    match stmt {
        Statement::Merge { .. } => true,
        Statement::Update { from, .. } => !from.is_empty(),
        Statement::Delete { using, .. } => !using.is_empty(),
        _ => false,
    }
}

fn written(tag: &str, w: dml::Written) -> Output {
    match w.returning {
        Some((cols, rows)) => Output::Rows {
            columns: columns_of(cols),
            rows,
        },
        None => Output::Command(format!("{tag} {}", w.count)),
    }
}

/// A query bound, checked and optimized: what a session keeps of it by
/// its text while the catalog holds ([`crate::catalog_cache`]).
pub(crate) struct Planned {
    /// The query (an entry is used for the same one only).
    query: crate::ast::Query,
    /// Boxed: the plan's nodes are where `needed` says (by address).
    plan: Box<crate::plan::Plan>,
    needed: crate::expr::Kept<usize, Vec<bool>>,
    columns: Vec<OutColumn>,
    /// The tables its privilege checks looked at.
    touched: Vec<String>,
    /// It calls a routine that may write ([`crate::routines::may_write`]).
    writes: bool,
    /// It read a real-time view (§M17 TS5): planned again each run.
    once: bool,
    /// What its rows' work cost, as measured (gh #31).
    costs: crate::exec::RowCosts,
}

/// Binds (checking privileges), optimizes and prunes `q`, to be kept.
fn plan_query(txn: &dyn KvTxn, reg: &Registry, q: &crate::ast::Query) -> Result<Arc<Planned>> {
    let before = crate::audit::noted();
    let ((bound, once), writes) = crate::routines::binding(|| {
        crate::matview::binding(|| Binder::new(txn, reg).checked().query(q))
    });
    let bound = bound?;
    let plan = Box::new(optimize(bound.plan, txn));
    let needed = crate::prune::needed(&plan);
    let touched = crate::audit::noted()
        .into_iter()
        .filter(|t| !before.contains(t))
        .collect();
    Ok(Arc::new(Planned {
        query: q.clone(),
        plan,
        needed,
        columns: columns_of(bound.scope.cols.into_iter().map(|c| (c.name, c.ty))),
        touched,
        writes,
        once,
        costs: Default::default(),
    }))
}

/// The settings a statement's budget is made of.
const BUDGET_SETTINGS: [&str; 4] = [
    "statement_timeout",
    "work_mem",
    "batch_size",
    "parallel_workers",
];

/// What a statement's budget is made of: the session's settings, else the
/// database's; a token's ceiling; when it started.
struct BudgetInputs {
    session: [Option<String>; 4],
    kv: Arc<dyn Kv>,
    ceiling: Option<i64>,
    max_scan: Option<u64>,
    max_rows: Option<u64>,
    requests: Arc<crate::cancel::Requests>,
    now: i64,
}

impl BudgetInputs {
    /// The budget, the database's settings read through `txn` (`None`: a
    /// read-only transaction of its own, begun only if one is needed).
    fn budget(self, txn: Option<&dyn KvTxn>) -> Result<crate::budget::Budget> {
        let mut own: Option<Box<dyn KvTxn>> = None;
        let mut values = Vec::with_capacity(4);
        for (name, set) in BUDGET_SETTINGS.iter().zip(&self.session) {
            values.push(match (set, txn) {
                (Some(v), _) => v.clone(),
                (None, Some(t)) => crate::dbsettings::get(t, name)?,
                (None, None) => {
                    if own.is_none() {
                        own = Some(self.kv.begin(TxnOptions::read_only())?);
                    }
                    crate::dbsettings::get(own.as_deref().expect("just begun"), name)?
                }
            });
        }
        let timeout = crate::dbsettings::duration(&values[0])?;
        let work_mem = crate::dbsettings::memory(&values[1])?;
        let batch = crate::dbsettings::batch(&values[2])?;
        let workers = match crate::dbsettings::workers(&values[3])? {
            0 => self.kv.parallelism(),
            n => n,
        };
        let timeout = [(timeout > 0).then_some(timeout), self.ceiling]
            .into_iter()
            .flatten()
            .min();
        Ok(crate::budget::Budget {
            deadline: timeout.map(|t| self.now + t),
            max_scan: self.max_scan,
            max_rows: self.max_rows,
            work_mem: Some(work_mem),
            batch: Some(batch),
            workers: Some(workers),
            requests: crate::cancel::Of(Some(self.requests)),
        })
    }
}

/// Runs a statement inside `txn`.
///
/// A query's rows go to `sink` as they are produced, and its output is its
/// command tag; any other statement's output is returned whole.
pub fn execute(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    params: &[Value],
    sink: &mut dyn Sink,
) -> Result<Output> {
    crate::audit::read_at(txn.read_ts());
    let _apart = crate::storage::apart();
    if Session::is_ddl(stmt) {
        crate::catalog_cache::changed();
    }
    let out = crate::routines::statement(txn, reg, |txn| match Session::is_ddl(stmt) {
        true => crate::triggers::events::around(txn, reg, stmt, |txn| {
            execute_statement(txn, reg, stmt, params, sink)
        }),
        false => execute_statement(txn, reg, stmt, params, sink),
    });
    // The tables it wrote: their storages finish (a merge of recent
    // writes) — unless it failed, and its writes go with it.
    let done = crate::storage::statement_done(txn, out.is_ok());
    let out = out?;
    done?;
    crate::beside::one_store(&*txn)?;
    Ok(out)
}

/// `DROP SCHEMA … CASCADE`: everything in `schema` dropped, each as its
/// own statement drops it (so what depends on it elsewhere goes by the
/// same rules, and each must be the role's to drop).
fn empty_schema(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    schema: &str,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (cascade, if_exists) = (true, true);
    // What makes other tables (a queue its dead letters', a table its
    // feeds and partitions) takes them along: what is left is read again.
    let rank = |t: &Table| match () {
        _ if crate::queue::is_queue(t) => 0,
        _ if t.materialized.is_some() => 1,
        _ if t.partition_of.is_some() => 3,
        _ => 2,
    };
    for v in crate::views::all(&*txn)? {
        if schemas::schema_of(&v.name) == schema && crate::views::get(&*txn, &v.name)?.is_some() {
            let drop = Statement::DropView {
                names: vec![v.name],
                if_exists,
                cascade,
            };
            execute_statement(txn, reg, &drop, &[], sink)?;
        }
    }
    let routines: Vec<_> = crate::routines::all(&*txn)?
        .into_iter()
        .filter(|r| schemas::schema_of(&r.name) == schema)
        .map(Arc::new)
        .collect();
    drop_routines(txn, reg, &routines, cascade, sink)?;
    for (kind, name) in schemas::contents(&*txn, schema)? {
        if kind == "property graph" {
            crate::graphs::drop(txn, &name, true)?;
        }
    }
    let mut tables: Vec<Table> = catalog::tables(&*txn)?
        .into_iter()
        .filter(|t| schemas::schema_of(&t.name) == schema)
        .collect();
    tables.sort_by_key(rank);
    for t in tables {
        if catalog::get_table(&*txn, &t.name)?.is_none() {
            continue;
        }
        let names = vec![t.name.clone()];
        let stmt = if crate::queue::is_queue(&t) {
            Statement::DropQueue { names, if_exists }
        } else if t.materialized.is_some() {
            Statement::DropMaterializedView {
                names,
                if_exists,
                cascade,
            }
        } else if crate::stream::is_stream(&t) {
            match t.stream.as_ref().and_then(|s| s.source) {
                Some(_) => Statement::DropChangefeed { names, if_exists },
                None => Statement::DropStream { names, if_exists },
            }
        } else {
            Statement::DropTable {
                names,
                if_exists,
                cascade,
            }
        };
        execute_statement(txn, reg, &stmt, &[], sink)?;
    }
    let mut types = Vec::new();
    for (kind, name) in schemas::contents(&*txn, schema)? {
        match kind {
            "foreign table" => crate::foreign::drop_table(txn, &name, true)?,
            "sequence" => crate::sequences::drop(txn, &[name], true, true)?,
            "type" => types.push(name),
            _ => {
                return Err(Error::dependent_objects(format!(
                    "cannot drop schema {schema}: {kind} {} is still in it",
                    schemas::shown(&name)
                )));
            }
        }
    }
    // Each once those made of it are gone.
    while !types.is_empty() {
        let (before, mut kept, mut why) = (types.len(), Vec::new(), None);
        for name in types {
            drop_users(txn, reg, &name, sink)?;
            match crate::usertypes::drop(txn, &name, true, false) {
                Ok(()) => {}
                Err(e) => {
                    why = Some(e);
                    kept.push(name);
                }
            }
        }
        if let Some(e) = why.filter(|_| kept.len() == before) {
            return Err(e);
        }
        types = kept;
    }
    Ok(())
}

/// What a relation about to go (or a `column` of it) leaves without: the
/// views that read it and, over a view, the materialized ones.  Dropped
/// too with `CASCADE`, else refused (`2BP01`); `going` go anyway.
#[allow(clippy::too_many_arguments)]
fn drop_dependents(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    kind: &str,
    name: &str,
    column: Option<&str>,
    going: &[String],
    cascade: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let going = |n: &String| going.contains(n);
    let views: Vec<String> = crate::views::dependents(&*txn, name, column)?
        .into_iter()
        .map(|v| v.name)
        .filter(|n| !going(n))
        .collect();
    let mut kept: Vec<String> = Vec::new();
    if kind == "view" {
        for t in catalog::tables(&*txn)? {
            if let Some(m) = &t.materialized
                && !going(&t.name)
                && crate::alter::names_table(&m.query, name)
            {
                kept.push(t.name);
            }
        }
    }
    let routines = crate::routine_uses::of_relation(&*txn, name, column)?;
    if views.is_empty() && kept.is_empty() && routines.is_empty() {
        return Ok(());
    }
    if !cascade {
        let what = views
            .iter()
            .map(|v| format!("view {v}"))
            .chain(kept.iter().map(|v| format!("materialized view {v}")))
            .chain(
                routines
                    .iter()
                    .map(|r| format!("{} {}", r.kind.word(), r.signature())),
            )
            .collect::<Vec<_>>()
            .join(", ");
        let of = match column {
            Some(c) => format!("column {c} of {kind} {name}"),
            None => format!("{kind} {name}"),
        };
        return Err(Error::dependent_objects(format!(
            "cannot drop {of} because other objects depend on it: {what}"
        ))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
    }
    // (One may have gone with another.)
    for v in views {
        let drop = Statement::DropView {
            names: vec![v],
            if_exists: true,
            cascade,
        };
        execute_dependent(txn, reg, &drop, sink)?;
    }
    if !kept.is_empty() {
        let drop = Statement::DropMaterializedView {
            names: kept,
            if_exists: true,
            cascade,
        };
        execute_dependent(txn, reg, &drop, sink)?;
    }
    drop_routines(txn, reg, &routines, cascade, sink)
}

/// Drops `going` — under `cascade` with what calls them, else `2BP01` if
/// anything but they themselves does.
fn drop_routines(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    going: &[Arc<crate::routines::Routine>],
    cascade: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    use crate::routine_uses::User;
    // Those that call them too, and theirs; what else calls any of them.
    let mut going = going.to_vec();
    let mut users = Vec::new();
    let mut i = 0;
    while let Some(r) = going.get(i).cloned() {
        i += 1;
        for u in crate::routine_uses::users(txn, reg, &r)? {
            if let User::Routine(o) = &u
                && going.iter().any(|g| g.object() == o.object())
            {
                continue;
            }
            if !cascade {
                return Err(Error::dependent_objects(format!(
                    "cannot drop {} {} because other objects depend on it: {}",
                    r.kind.word(),
                    r.signature(),
                    u.shown()
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            match u {
                User::Routine(o) => going.push(o),
                u => users.push(u),
            }
        }
    }
    // (The routines last: what is left of a table is bound as it changes.)
    for u in users {
        if let User::SyncRule(t) = &u {
            if let Some(mut t) = catalog::get_table(&*txn, t)? {
                t.sync_conflict = None;
                catalog::update_table(txn, &t)?;
            }
            continue;
        }
        match execute_dependent(txn, reg, &crate::routine_uses::statement(&u)?, sink) {
            // (It went with another: an index with its column.)
            Err(e) if ["42704", "42P01", "42703"].contains(&e.code) => {}
            r => r?,
        }
    }
    for r in going {
        if crate::routines::by_object(&*txn, &r.object())?.is_some() {
            crate::routines::drop(txn, &r)?;
        }
    }
    Ok(())
}

/// Drops what depends on something its role may drop: with it, whoever
/// owns it (PostgreSQL's rule).
fn execute_dependent(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    sink: &mut dyn Sink,
) -> Result<()> {
    let mut who = (*crate::access::current()).clone();
    who.superuser = true;
    crate::access::with_who(&std::sync::Arc::new(who), || {
        execute_statement(txn, reg, stmt, &[], sink)
    })
    .map(|_| ())
}

/// Runs `change`, which must leave every view that could be read one that
/// still can.
/// `DROP TYPE … CASCADE`: the columns that have type `name`, and the
/// types made over it with theirs.
fn drop_users(txn: &mut dyn KvTxn, reg: &Registry, name: &str, sink: &mut dyn Sink) -> Result<()> {
    for t in crate::usertypes::types_using(&*txn, name)? {
        drop_users(txn, reg, &t, sink)?;
        crate::usertypes::drop(txn, &t, true, false)?;
    }
    let routines = crate::routine_uses::of_type(&*txn, name)?;
    drop_routines(txn, reg, &routines, true, sink)?;
    for (table, column) in crate::usertypes::columns_using(&*txn, name)? {
        let stmt = crate::parser::parse_one(&format!(
            "ALTER TABLE {} DROP COLUMN {} CASCADE",
            crate::definitions::ident(&table),
            crate::definitions::ident(&column)
        ))?;
        execute_statement(txn, reg, &stmt, &[], sink)?;
    }
    Ok(())
}

fn keeping_views(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    what: &str,
    change: impl FnOnce(&mut dyn KvTxn) -> Result<()>,
) -> Result<()> {
    let before = crate::views::broken(&*txn, reg)?;
    change(txn)?;
    let after = crate::views::broken(&*txn, reg)?;
    match after.into_iter().find(|v| !before.contains(v)) {
        Some(v) => Err(Error::dependent_objects(format!(
            "cannot {what} because other objects depend on it: view {v}"
        ))),
        None => Ok(()),
    }
}

pub(crate) fn execute_statement(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    params: &[Value],
    sink: &mut dyn Sink,
) -> Result<Output> {
    crate::privileges::authorize_ddl(&*txn, reg, stmt)?;
    crate::stream::refuse_change(&*txn, stmt)?;
    crate::deferred::refuse_change(&*txn, reg, stmt)?;
    Ok(match stmt {
        Statement::SetConstraints { names, deferred } => {
            crate::deferred::set(txn, reg, names.as_deref(), *deferred)?;
            Output::Command("SET CONSTRAINTS".into())
        }
        // The session's own (no transaction of theirs).
        Statement::Sync(_) => {
            return Err(Error::active_txn("SYNC runs as a statement of its own"));
        }
        Statement::Subscribe { .. } | Statement::Changes { .. } | Statement::Unsubscribe(_) => {
            return Err(Error::active_txn(
                "SUBSCRIBE, CHANGES and UNSUBSCRIBE run as statements of their own",
            ));
        }
        Statement::SetStorage { .. } | Statement::SetStoragePolicy { .. } => {
            return Err(Error::active_txn(
                "ALTER TABLE … SET STORAGE runs as a statement of its own",
            ));
        }
        Statement::SetTableOptions { .. } => {
            return Err(Error::active_txn(
                "ALTER TABLE … SET (…) runs as a statement of its own",
            ));
        }
        Statement::AlterColumnType {
            concurrently: true, ..
        } => {
            return Err(Error::active_txn(
                "ALTER COLUMN … TYPE … CONCURRENTLY runs as a statement of its own",
            ));
        }
        Statement::Vacuum { .. } => {
            return Err(Error::active_txn(
                "VACUUM cannot run inside a transaction block",
            ));
        }
        Statement::Checkpoint => {
            return Err(Error::active_txn(
                "CHECKPOINT runs as a statement of its own",
            ));
        }
        Statement::RotateKey { .. } => {
            return Err(Error::active_txn(
                "ROTATE KEY cannot run inside a transaction block",
            ));
        }
        Statement::Backup { .. } => {
            return Err(Error::active_txn(
                "BACKUP cannot run inside a transaction block",
            ));
        }
        Statement::Database(c) => {
            return Err(Error::active_txn(format!(
                "{} cannot run inside a transaction block",
                c.tag()
            )));
        }
        Statement::CreateBranch { .. }
        | Statement::DropBranch { .. }
        | Statement::ResetBranch { .. } => {
            return Err(Error::active_txn(
                "a branch is made, dropped or reset outside a transaction block",
            ));
        }
        Statement::AttachPartition {
            table,
            partition,
            bound,
        } => {
            attach_partition(txn, reg, table, partition, bound)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::DetachPartition {
            table,
            partition,
            drop,
        } => {
            detach_partition(txn, table, partition)?;
            if *drop {
                let stmt = Statement::DropTable {
                    names: vec![partition.clone()],
                    if_exists: false,
                    cascade: false,
                };
                execute_statement(txn, reg, &stmt, params, sink)?;
            }
            Output::Command("ALTER TABLE".into())
        }
        Statement::Query(_) | Statement::Locking(_) => {
            // (A locking read's rows are held as they are returned:
            // `crate::locking`.)
            let q: &crate::ast::Query = match stmt {
                Statement::Query(q) => q,
                Statement::Locking(q) => q,
                _ => unreachable!("matched above"),
            };
            let ro: &dyn KvTxn = &*txn;
            let text = crate::catalog_cache::statement_text();
            // A read by key with its key inline: run as its shape, the key
            // a parameter, its plan kept by the shape's text (§M14.33 R2).
            let shaped = text
                .as_ref()
                .filter(|_| params.is_empty())
                .and_then(|_| crate::shape::by_key(ro, q));
            let (q, params, text) = match &shaped {
                Some(s) => (
                    &s.query,
                    &s.values[..],
                    text.map(|t| format!("\u{1}{}", crate::statements::normalized_once(&t).0)),
                ),
                None => (q, params, text),
            };
            // Kept by its text once the text came again; else planned
            // here, as it is run.
            let text =
                text.filter(|t| crate::catalog_cache::admits(crate::catalog_cache::Part::Plan, t));
            // (What a trigger is given is that run's.)
            let text = text.filter(|_| !crate::triggers::has_transitions());
            let (kept, fresh);
            let mut ctx = Ctx::new(ro, reg, params);
            ctx.memoize = true;
            let plan = match text {
                Some(text) => {
                    kept = crate::catalog_cache::memo_fitting(
                        ro,
                        crate::catalog_cache::Part::Plan,
                        &text,
                        |p: &Arc<Planned>| p.query == *q && !p.once,
                        || plan_query(ro, reg, q),
                    )?;
                    if kept.writes {
                        crate::routines::may_write()?;
                    }
                    // What its checks looked at (for the audit log).
                    for t in &kept.touched {
                        crate::audit::touched(t);
                    }
                    ctx.needed = kept.needed.clone();
                    ctx.row_costs = Some(&kept.costs);
                    sink.columns(&kept.columns)?;
                    &*kept.plan
                }
                None => {
                    let bound = Binder::new(ro, reg).checked().query(q)?;
                    fresh = optimize(bound.plan, ro);
                    ctx.needed = crate::prune::needed(&fresh);
                    sink.columns(&columns_of(
                        bound.scope.cols.into_iter().map(|c| (c.name, c.ty)),
                    ))?;
                    &fresh
                }
            };
            let mut n = 0;
            let batches = if sink.takes_batches() {
                crate::vector::batches(plan, &ctx, None)?
            } else {
                None
            };
            if let Some(batches) = batches {
                'out: for b in batches {
                    let b = b?;
                    if crate::budget::charge_rows(n + b.sel.len()).is_err() {
                        // Past the budget within this batch: its rows up to
                        // it, then the error, as row by row.
                        for i in b.sel.iter() {
                            crate::budget::charge_rows(n + 1)?;
                            if sink.row(b.row(i))?.is_break() {
                                break 'out;
                            }
                            n += 1;
                        }
                        continue;
                    }
                    match sink.batch(&b)? {
                        ControlFlow::Continue(()) => n += b.sel.len(),
                        ControlFlow::Break(k) => {
                            n += k;
                            break;
                        }
                    }
                }
            } else {
                for row in exec::build(plan, &ctx, None)? {
                    let row = row?;
                    crate::budget::charge_rows(n + 1)?;
                    if sink.row(row)?.is_break() {
                        break;
                    }
                    n += 1;
                }
            }
            Output::Command(format!("SELECT {n}"))
        }
        Statement::Beside {
            database,
            statement,
        } => match tag_of(statement) {
            Some(tag) => written(tag, modify(txn, reg, stmt, params, &[])?),
            None => Output::Command(format!(
                "COPY {}",
                crate::beside_write::copy(txn, reg, database, statement, sink)?
            )),
        },
        Statement::Copy {
            table,
            columns,
            options,
        } => Output::Command(format!(
            "COPY {}",
            crate::copy::copy_from(txn, reg, table, columns, options, sink)?
        )),
        Statement::CopyTo { source, options } => Output::Command(format!(
            "COPY {}",
            crate::copy::copy_to(&*txn, reg, source, options, params, sink)?
        )),
        Statement::Comment {
            table,
            column,
            text,
        } => {
            let mut t = catalog::table(&*txn, table)?;
            crate::privileges::Checker::new().require_owner(
                &*txn,
                crate::privileges::Kind::Table,
                table,
            )?;
            // An empty comment is none (as PostgreSQL has it).
            let text = text.clone().filter(|s| !s.is_empty());
            match column {
                None => t.comment = text,
                Some(c) => {
                    let i = t.column(c).ok_or_else(|| {
                        Error::undefined_column(format!(
                            "column \"{c}\" of relation \"{table}\" does not exist"
                        ))
                    })?;
                    t.columns[i].comment = text;
                }
            }
            catalog::update_table(txn, &t)?;
            Output::Command("COMMENT".into())
        }
        Statement::Summarize(source) => crate::summarize::run(txn, reg, source, params)?,
        Statement::Describe(inner) => {
            let (params, columns) = Session::describe_in(&*txn, reg, inner)?;
            let mut rows = Vec::new();
            for (i, t) in params.iter().enumerate() {
                rows.push(vec![
                    Value::Text("parameter".into()),
                    Value::Int(i as i64 + 1),
                    Value::Null,
                    t.map_or(Value::Null, |t| Value::Text(describe_type(t))),
                    Value::Bool(true),
                ]);
            }
            for (i, c) in columns.unwrap_or_default().into_iter().enumerate() {
                rows.push(vec![
                    Value::Text("column".into()),
                    Value::Int(i as i64 + 1),
                    Value::Text(c.name),
                    Value::Text(describe_type(c.ty)),
                    Value::Bool(!c.not_null),
                ]);
            }
            Output::Rows {
                columns: describe_columns(),
                rows,
            }
        }
        Statement::Lint(inner) => {
            let ro: &dyn KvTxn = &*txn;
            let (plan, changed) = match &**inner {
                other if joins(other) => {
                    return Err(Error::feature(
                        "ANALYZE QUERY of a MERGE, an UPDATE … FROM or a DELETE … USING",
                    ));
                }
                Statement::Query(q) => (
                    optimize(Binder::new(ro, reg).checked().query(q)?.plan, ro),
                    None,
                ),
                Statement::Update { table, filter, .. }
                | Statement::Delete { table, filter, .. } => (
                    dml::explain_scan(ro, reg, table, filter.as_ref())?,
                    catalog::get_table(ro, table)?,
                ),
                _ => {
                    return Err(Error::feature(
                        "ANALYZE QUERY supports queries, UPDATE and DELETE",
                    ));
                }
            };
            let text = |s: String| Value::Text(s);
            Output::Rows {
                columns: columns_of(
                    ["rule", "place", "finding", "fix"]
                        .map(|c| (c.to_string(), Some(DataType::Text))),
                ),
                rows: crate::lint::lint(ro, &plan, changed.as_ref())?
                    .into_iter()
                    .map(|f| {
                        vec![
                            text(f.rule.into()),
                            text(f.place),
                            text(f.finding),
                            text(f.fix),
                        ]
                    })
                    .collect(),
            }
        }
        Statement::Explain(inner, options) if options.analyze => {
            let ro: &dyn KvTxn = &*txn;
            let Statement::Query(q) = &**inner else {
                return Err(Error::feature("EXPLAIN ANALYZE supports queries"));
            };
            let plan = optimize(Binder::new(ro, reg).checked().query(q)?.plan, ro);
            let clock = if options.timing {
                crate::datetime::current_kv()
            } else {
                None
            };
            let profile = crate::profile::Profile::new(clock.clone());
            let mut ctx = Ctx::new(ro, reg, params);
            ctx.profile = Some(&profile);
            // The columns the query reads, as it runs without EXPLAIN (a
            // column table's lookups read every column without: TPC-H Q19
            // 18.6 s against 49 ms).
            ctx.needed = crate::prune::needed(&plan);
            ctx.memoize = true;
            let start = clock.as_ref().map(|k| k.elapsed());
            let models = crate::budget::model_cost();
            let rows = exec::collect(&plan, &ctx, None)?.len();
            let models = crate::budget::model_cost().since(&models);
            let total = clock.zip(start).map(|(k, s)| k.elapsed().saturating_sub(s));
            Output::Rows {
                columns: vec![OutColumn {
                    name: "QUERY PLAN".into(),
                    ty: DataType::Text,
                    not_null: false,
                }],
                rows: crate::profile::with_reach(crate::profile::explain(
                    ro, &plan, &profile, rows, total, &models,
                ))
                .into_iter()
                .map(|l| vec![Value::Text(l)])
                .collect(),
            }
        }
        Statement::Explain(inner, _) if joins(inner) => Output::Rows {
            columns: vec![OutColumn {
                name: "QUERY PLAN".into(),
                ty: DataType::Text,
                not_null: false,
            }],
            rows: crate::profile::with_reach(crate::joined::explain(&*txn, reg, inner)?)
                .into_iter()
                .map(|l| vec![Value::Text(l)])
                .collect(),
        },
        Statement::Explain(inner, _) => {
            let ro: &dyn KvTxn = &*txn;
            let plan = match &**inner {
                Statement::Query(q) => optimize(Binder::new(ro, reg).checked().query(q)?.plan, ro),
                Statement::Locking(q) => {
                    optimize(Binder::new(ro, reg).checked().query(q)?.plan, ro)
                }
                Statement::Update { table, filter, .. }
                | Statement::Delete { table, filter, .. } => {
                    dml::explain_scan(ro, reg, table, filter.as_ref())?
                }
                _ => {
                    return Err(Error::feature(
                        "EXPLAIN supports queries, UPDATE, DELETE and MERGE",
                    ));
                }
            };
            let plan = crate::stats::annotate(ro, plan)?;
            Output::Rows {
                columns: vec![OutColumn {
                    name: "QUERY PLAN".into(),
                    ty: DataType::Text,
                    not_null: false,
                }],
                rows: crate::profile::with_reach(plan.explain())
                    .into_iter()
                    .map(|l| vec![Value::Text(l)])
                    .collect(),
            }
        }
        Statement::CreateTable {
            name,
            columns,
            constraints,
            like,
            if_not_exists,
            options,
            partition_by,
            every,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE TABLE".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            let opts = TableOptions::defaults()?.with(options)?;
            let taken = crate::like::take(&*txn, name, like, columns, constraints)?;
            let (columns, constraints) = match &taken {
                Some(t) => (&t.columns, &t.constraints),
                None => (columns, constraints),
            };
            create_table(
                txn,
                reg,
                name,
                columns,
                constraints,
                &opts,
                partition_by.as_ref(),
            )?;
            if let Some(every) = every {
                crate::partition::set_every(txn, reg, name, every)?;
            }
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            if let Some(t) = taken {
                crate::like::finish(txn, name, &t.comments)?;
                for s in &t.after {
                    execute_statement(txn, reg, s, params, sink)?;
                }
            }
            Output::Command("CREATE TABLE".into())
        }
        Statement::CreateTableAs {
            name,
            columns,
            query,
            if_not_exists,
            options,
            with_data,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE TABLE AS".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            let opts = TableOptions::defaults()?.with(options)?;
            let specs = query_columns(&*txn, reg, query, columns)?;
            create_table(txn, reg, name, &specs, &[], &opts, None)?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            let n = if *with_data {
                dml::insert(
                    txn,
                    reg,
                    name,
                    None,
                    &None,
                    None,
                    query,
                    None,
                    &[],
                    params,
                    &[],
                )?
                .count
            } else {
                0
            };
            Output::Command(format!("SELECT {n}"))
        }
        Statement::CreateChunkTable {
            name,
            if_not_exists,
            source,
            column,
            by,
            size,
            overlap,
            model,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE TABLE".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::chunk_tables::create(
                txn,
                reg,
                name,
                source,
                column,
                by,
                *size,
                *overlap,
                model.as_deref(),
            )?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            Output::Command("CREATE TABLE".into())
        }
        Statement::CreateCollection {
            name,
            if_not_exists,
            options,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE COLLECTION".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::collection::create(txn, reg, name, options)?;
            Output::Command("CREATE COLLECTION".into())
        }
        Statement::DropCollection {
            names,
            if_exists,
            cascade,
        } => {
            // Each a collection (or, with IF EXISTS, none at all); then
            // dropped as tables are.
            let mut there = Vec::new();
            for name in names {
                match catalog::get_table(&*txn, name)? {
                    None if *if_exists => {}
                    None => {
                        return Err(Error::undefined_table(format!(
                            "collection \"{name}\" does not exist"
                        )));
                    }
                    Some(_) => {
                        crate::collection::of(&*txn, name)?;
                        there.push(name.clone());
                    }
                }
            }
            if !there.is_empty() {
                let drop = Statement::DropTable {
                    names: there,
                    if_exists: false,
                    cascade: *cascade,
                };
                execute_statement(txn, reg, &drop, params, sink)?;
            }
            Output::Command("DROP COLLECTION".into())
        }
        Statement::AlterCollection { name, action } => {
            crate::collection::alter(txn, reg, name, action)?;
            Output::Command("ALTER COLLECTION".into())
        }
        Statement::CreateStream {
            name,
            columns,
            constraints,
            if_not_exists,
            options,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE STREAM".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::stream::create(txn, reg, name, columns, constraints, options)?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            Output::Command("CREATE STREAM".into())
        }
        Statement::CreateChangefeed {
            name,
            table,
            if_not_exists,
            options,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE CHANGEFEED".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::changefeed::create(txn, reg, name, table, options)?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            Output::Command("CREATE CHANGEFEED".into())
        }
        Statement::DropChangefeed { names, if_exists } => {
            let mut there = Vec::new();
            for name in names {
                match catalog::get_table(&*txn, name)? {
                    None if *if_exists => {}
                    None => {
                        return Err(Error::undefined_table(format!(
                            "changefeed \"{name}\" does not exist"
                        )));
                    }
                    Some(_) => {
                        crate::changefeed::check_drop(&*txn, name)?;
                        there.push(name.clone());
                    }
                }
            }
            if !there.is_empty() {
                let drop = Statement::DropTable {
                    names: there,
                    if_exists: false,
                    cascade: false,
                };
                execute_statement(txn, reg, &drop, params, sink)?;
            }
            Output::Command("DROP CHANGEFEED".into())
        }
        Statement::CreateMaterializedView {
            name,
            columns,
            query,
            text,
            options,
            if_not_exists,
            with_data,
        } => {
            crate::matview::create(
                txn,
                reg,
                name,
                columns,
                query,
                text,
                options,
                *if_not_exists,
                *with_data,
            )?;
            Output::Command("CREATE MATERIALIZED VIEW".into())
        }
        Statement::CreateView(v) => {
            crate::views::create(txn, reg, v)?;
            Output::Command("CREATE VIEW".into())
        }
        Statement::AlterView {
            name,
            if_exists,
            change,
        } => {
            crate::views::alter(txn, reg, name, *if_exists, change)?;
            Output::Command("ALTER VIEW".into())
        }
        Statement::CommentView { name, text } => {
            let mut v = crate::views::existing(&*txn, name)?;
            v.comment = text.clone().filter(|s| !s.is_empty());
            crate::views::put(txn, &v)?;
            Output::Command("COMMENT".into())
        }
        Statement::DropView {
            names,
            if_exists,
            cascade,
        } => {
            for name in names {
                if *if_exists && !schemas::is_relation(&*txn, name)? {
                    continue;
                }
                crate::views::existing(&*txn, name)?;
                drop_dependents(txn, reg, "view", name, None, names, *cascade, sink)?;
                crate::views::forget(txn, name)?;
            }
            Output::Command("DROP VIEW".into())
        }
        Statement::RefreshMaterializedView { name } => {
            crate::privileges::Checker::new().require_owner(
                &*txn,
                crate::privileges::Kind::Table,
                name,
            )?;
            crate::matview::refresh(txn, reg, name)?;
            Output::Command("REFRESH MATERIALIZED VIEW".into())
        }
        Statement::DropMaterializedView {
            names,
            if_exists,
            cascade,
        } => {
            let there = crate::matview::views_to_drop(&*txn, names, *if_exists)?;
            if !there.is_empty() {
                let drop = Statement::DropTable {
                    names: there,
                    if_exists: false,
                    cascade: *cascade,
                };
                execute_statement(txn, reg, &drop, params, sink)?;
            }
            Output::Command("DROP MATERIALIZED VIEW".into())
        }
        Statement::DropStream { names, if_exists } => {
            let mut there = Vec::new();
            for name in names {
                match catalog::get_table(&*txn, name)? {
                    None if *if_exists => {}
                    None => {
                        return Err(Error::undefined_table(format!(
                            "stream \"{name}\" does not exist"
                        )));
                    }
                    Some(_) => {
                        crate::stream::of(&*txn, name)?;
                        there.push(name.clone());
                    }
                }
            }
            if !there.is_empty() {
                let drop = Statement::DropTable {
                    names: there,
                    if_exists: false,
                    cascade: false,
                };
                execute_statement(txn, reg, &drop, params, sink)?;
            }
            Output::Command("DROP STREAM".into())
        }
        Statement::AlterStream { name, action } => {
            crate::stream::alter(txn, name, action)?;
            Output::Command("ALTER STREAM".into())
        }
        Statement::CreateQueue {
            name,
            columns,
            constraints,
            if_not_exists,
            options,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE QUEUE".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::queue::create(txn, reg, name, columns, constraints, options)?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            Output::Command("CREATE QUEUE".into())
        }
        Statement::DropQueue { names, if_exists } => {
            let mut there = Vec::new();
            for name in names {
                match catalog::get_table(&*txn, name)? {
                    None if *if_exists => {}
                    None => {
                        return Err(Error::undefined_table(format!(
                            "queue \"{name}\" does not exist"
                        )));
                    }
                    Some(_) => {
                        crate::queue::of(&*txn, name)?;
                        there.push(name.clone());
                    }
                }
            }
            if !there.is_empty() {
                let drop = Statement::DropTable {
                    names: there,
                    if_exists: false,
                    cascade: false,
                };
                execute_statement(txn, reg, &drop, params, sink)?;
            }
            Output::Command("DROP QUEUE".into())
        }
        Statement::AlterQueue { name, set, reset } => {
            crate::queue::alter(txn, name, set, *reset)?;
            Output::Command("ALTER QUEUE".into())
        }
        Statement::Take {
            columns,
            queue,
            limit,
            lease,
        } => crate::queue::take(
            txn,
            reg,
            queue,
            columns,
            limit.as_deref(),
            lease.as_deref(),
            params,
        )?,
        Statement::EndTask {
            fail,
            queue,
            id,
            attempt,
            error,
            retry_after,
        } => crate::queue::end(
            txn,
            reg,
            *fail,
            queue,
            id,
            attempt,
            error.as_deref(),
            retry_after.as_deref(),
            params,
        )?,
        Statement::Consume {
            columns,
            stream,
            group,
            limit,
        } => {
            // A number, or a parameter holding one.
            let value = match limit {
                None => None,
                Some(crate::ast::Expr::Literal(v)) => Some(v.clone()),
                Some(crate::ast::Expr::Param(n)) => {
                    Some(params.get(n - 1).cloned().ok_or_else(|| {
                        Error::undefined_object(format!("there is no parameter ${n}"))
                    })?)
                }
                Some(_) => {
                    return Err(Error::feature("CONSUME's LIMIT is a number or a parameter"));
                }
            };
            let limit = match value {
                None | Some(Value::Null) => None,
                Some(Value::Int(n)) => Some(n),
                Some(Value::Text(t)) => Some(
                    t.trim()
                        .parse::<i64>()
                        .map_err(|_| Error::invalid_text(format!("invalid LIMIT \"{t}\"")))?,
                ),
                Some(_) => return Err(Error::type_mismatch("LIMIT is a whole number")),
            };
            crate::stream::consume(txn, reg, stream, columns, group, limit)?
        }
        Statement::CreateMemoryStore {
            name,
            if_not_exists,
            model,
            options,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE MEMORY STORE".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            crate::memory::create(txn, reg, name, model, options)?;
            Output::Command("CREATE MEMORY STORE".into())
        }
        Statement::Remember(r) => {
            let (id, action, ty) = crate::memory::remember(txn, reg, r, params)?;
            Output::Rows {
                columns: vec![
                    OutColumn {
                        name: crate::memory::RESULT[0].into(),
                        ty,
                        not_null: false,
                    },
                    OutColumn {
                        name: crate::memory::RESULT[1].into(),
                        ty: DataType::Text,
                        not_null: false,
                    },
                ],
                rows: vec![vec![id, Value::Text(action.into())]],
            }
        }
        Statement::SetExpiry { table, column } => {
            crate::expiry::set(txn, table, column.as_deref())?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::SetRetention { table, after } => {
            crate::partition::set_retention(txn, reg, table, after.as_ref())?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::SetSubject { table, columns } => {
            crate::forget::set(txn, table, columns)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::RecordMigration {
            version,
            name,
            checksum,
        } => {
            crate::migrations::record(txn, *version, name, checksum)?;
            Output::Command("RECORD MIGRATION".into())
        }
        Statement::ForgetMigration { version } => {
            crate::migrations::forget(txn, *version)?;
            Output::Command("FORGET MIGRATION".into())
        }
        Statement::Forget { subject } => {
            let e = crate::forget::forget(txn, reg, subject, params)?;
            Output::Rows {
                columns: crate::forget::RESULT
                    .iter()
                    .map(|&(name, ty)| OutColumn {
                        name: name.to_string(),
                        ty,
                        not_null: false,
                    })
                    .collect(),
                // Whether it was scrubbed is known after the commit
                // (`forget::finish`).
                rows: vec![vec![
                    Value::Int(e.seq as i64),
                    Value::Int(e.rows as i64),
                    Value::Bool(false),
                    Value::Null,
                ]],
            }
        }
        Statement::CreatePartition {
            name,
            parent,
            bound,
            options,
            if_not_exists,
        } => {
            if catalog::get_table(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE TABLE".into()));
                }
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            create_partition(txn, reg, name, parent, bound, options)?;
            let owner = crate::access::current().user.clone();
            crate::privileges::on_create_table(txn, name, &owner)?;
            Output::Command("CREATE TABLE".into())
        }
        Statement::DropTable {
            names,
            if_exists,
            cascade,
        } => {
            let checker = crate::privileges::Checker::new();
            // A partitioned table's partitions go first, with it.
            let mut all: Vec<String> = Vec::new();
            for name in names {
                if let Some(t) = catalog::get_table(&*txn, name)?
                    && t.partition_by.is_some()
                {
                    for p in crate::partition::partitions(&*txn, &t)? {
                        all.push(p.name);
                    }
                }
                all.push(name.clone());
            }
            // With CASCADE, a table's chunk tables go first, with it.
            if *cascade {
                let mut with_chunks = Vec::new();
                for name in &all {
                    if let Some(t) = catalog::get_table(&*txn, name)? {
                        for (child, fk) in &t.referenced_by {
                            let ct = catalog::table(&*txn, child)?;
                            if ct.chunks.as_ref().is_some_and(|s| s.fk == *fk)
                                && !all.contains(child)
                                && !with_chunks.contains(child)
                            {
                                with_chunks.push(child.clone());
                            }
                        }
                    }
                    with_chunks.push(name.clone());
                }
                all = with_chunks;
            }
            let names = &all;
            for name in names {
                match catalog::get_table(&*txn, name)? {
                    Some(mut t) => {
                        checker.require_owner(&*txn, crate::privileges::Kind::Table, name)?;
                        let kind = if t.materialized.is_some() {
                            "materialized view"
                        } else {
                            "table"
                        };
                        drop_dependents(txn, reg, kind, name, None, names, *cascade, sink)?;
                        // Its changefeeds (with CASCADE) first; a feed
                        // leaves its table's list.
                        let mut feeds = crate::changefeed::on_drop(txn, &t, names, *cascade)?;
                        // A queue's dead letters go with it.
                        feeds.extend(crate::queue::on_drop(txn, &t, names)?);
                        // Its continuous views (with CASCADE); a view
                        // leaves its table's lists.
                        feeds.extend(crate::matview::on_drop(txn, &t, names, *cascade)?);
                        if !feeds.is_empty() {
                            let drop = Statement::DropTable {
                                names: feeds,
                                if_exists: false,
                                cascade: false,
                            };
                            execute_statement(txn, reg, &drop, params, sink)?;
                            t = catalog::table(&*txn, name)?;
                        }
                        crate::graphs::cascade(txn, name, None, *cascade)?;
                        crate::privileges::forget(txn, crate::privileges::Kind::Table, name)?;
                        crate::policies::forget(txn, name)?;
                        crate::triggers::forget(txn, name)?;
                        crate::tokens::forget_table(txn, name)?;
                        // Foreign keys of other tables referencing it.
                        for (child_name, fk_name) in t.referenced_by.clone() {
                            if child_name == t.name || names.contains(&child_name) {
                                continue;
                            }
                            if !*cascade {
                                return Err(Error::dependent_objects(format!(
                                    "cannot drop table {name} because other objects depend on it: constraint {fk_name} on table {child_name}"
                                )));
                            }
                            let mut child = catalog::table(&*txn, &child_name)?;
                            if let Some(i) =
                                child.foreign_keys.iter().position(|f| f.name == fk_name)
                            {
                                child.foreign_keys.remove(i);
                                catalog::update_table(txn, &child)?;
                            }
                        }
                        // Its own foreign keys, from the tables they reference.
                        while let Some(i) = t.foreign_keys.iter().position(|f| f.table != t.name) {
                            crate::fk::detach(txn, &mut t, i)?;
                        }
                        catalog::drop_table(txn, &t)?;
                        // The sequences its columns own.
                        crate::sequences::drop_owned(txn, name, None, *cascade)?;
                    }
                    None if crate::views::get(&*txn, name)?.is_some() => {
                        return Err(
                            Error::wrong_object_type(format!("\"{name}\" is not a table"))
                                .with_hint("Use DROP VIEW to remove a view."),
                        );
                    }
                    None if *if_exists => {}
                    None => {
                        return Err(Error::undefined_table(format!(
                            "table \"{name}\" does not exist"
                        )));
                    }
                }
            }
            Output::Command("DROP TABLE".into())
        }
        Statement::CreateIndex { unique, .. } => {
            let Some((mut t, ix)) = define_index(&*txn, reg, stmt, false)? else {
                return Ok(Output::Command("CREATE INDEX".into()));
            };
            let name = &ix.name.clone();
            t.indexes.push(ix);
            // Before it is filled: a sealed table's index on a sealed column.
            crate::sealed::check_table(&*txn, &t)?;
            t.next_index_id += 1;
            let i = t.indexes.len() - 1;
            if let Some(p) = &t.partition_by {
                if *unique
                    && !p
                        .columns
                        .iter()
                        .all(|c| !t.indexes[i].has_exprs() && t.indexes[i].columns.contains(c))
                {
                    return Err(Error::feature(
                        "a unique index of a partitioned table must include the partition key",
                    ));
                }
                // On each partition too.
                for mut part in crate::partition::partitions(&*txn, &t)? {
                    let mut px = t.indexes[i].clone();
                    px.id = part.next_index_id;
                    px.name = beside(
                        &part.name,
                        &format!("{}_{}", plain(name), plain(&part.name)),
                    );
                    part.indexes.push(px);
                    part.next_index_id += 1;
                    let j = part.indexes.len() - 1;
                    dml::backfill_index(txn, reg, &part, j)?;
                    catalog::update_table(txn, &part)?;
                }
            }
            dml::backfill_index(txn, reg, &t, i)?;
            catalog::update_table(txn, &t)?;
            Output::Command("CREATE INDEX".into())
        }
        Statement::SetColumnModel {
            table,
            column,
            model,
        } => {
            refuse_partitioned(&*txn, table, "ALTER COLUMN … SET MODEL")?;
            crate::embedding::set_model(txn, reg, table, column, model)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::AlterColumnType {
            table,
            column,
            ty,
            typmod,
            using,
            ..
        } => {
            refuse_partitioned(&*txn, table, "ALTER COLUMN … TYPE")?;
            alter_column_type(txn, reg, table, column, ty, typmod, using.as_ref())?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::AlterTable { table, change } => {
            if let crate::ast::TableChange::DropColumn {
                column, cascade, ..
            } = change
            {
                let c = Some(column.as_str());
                drop_dependents(txn, reg, "table", table, c, &[], *cascade, sink)?;
            }
            crate::alter::alter_table(txn, reg, table, change)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::RenameIndex {
            name,
            to,
            if_exists,
        } => {
            crate::alter::rename_index(txn, name, to, *if_exists)?;
            Output::Command("ALTER INDEX".into())
        }
        Statement::AlterType { type_name, action } => {
            alter_type(txn, reg, type_name, action)?;
            Output::Command("ALTER TYPE".into())
        }
        Statement::CreateRole { .. }
        | Statement::AlterRole { .. }
        | Statement::RenameRole { .. }
        | Statement::DropRole { .. }
        | Statement::GrantRole { .. }
        | Statement::RevokeRole { .. } => {
            if let Statement::GrantRole {
                condition: Some(c), ..
            } = stmt
            {
                // The condition must make sense over a connection.
                let probe = crate::parser::parse(&condition_query(c))?;
                let crate::ast::Statement::Query(q) = &probe[0] else {
                    return Err(Error::syntax("a bad condition"));
                };
                let b = Binder::new(&*txn, reg).query(q)?;
                if b.scope
                    .cols
                    .first()
                    .and_then(|c| c.ty)
                    .is_some_and(|t| t != DataType::Bool)
                {
                    return Err(Error::type_mismatch("a WHEN condition must be a boolean"));
                }
            }
            Output::Command(crate::roles::run(txn, stmt)?)
        }
        Statement::AlterRoleSet(c) => {
            crate::role_settings::change(txn, c)?;
            Output::Command("ALTER ROLE".into())
        }
        Statement::CreateToken {
            name,
            role,
            read_only,
            databases,
            tables,
            valid_until,
            budget,
        } => {
            let (t, secret) = crate::tokens::create(
                txn,
                name,
                role.as_deref(),
                &crate::tokens::HeldTo {
                    read_only: *read_only,
                    databases: databases.as_deref(),
                    tables: tables.as_deref(),
                },
                valid_until.as_deref(),
                budget.clone(),
            )?;
            Output::Rows {
                columns: columns_of([
                    ("name".to_string(), Some(DataType::Text)),
                    ("login".to_string(), Some(DataType::Text)),
                    ("secret".to_string(), Some(DataType::Text)),
                ]),
                rows: vec![vec![
                    Value::Text(t.name),
                    Value::Text(t.login),
                    Value::Text(secret),
                ]],
            }
        }
        Statement::CreateAccessRule(rule, place) => {
            crate::rules::create(txn, rule.clone(), place)?;
            Output::Command("CREATE ACCESS RULE".into())
        }
        Statement::DropAccessRule { name, if_exists } => {
            crate::rules::drop(txn, name, *if_exists)?;
            Output::Command("DROP ACCESS RULE".into())
        }
        Statement::AlterDatabaseSet {
            database,
            name,
            value,
        } => {
            crate::dbsettings::set(txn, database, name, value.as_deref())?;
            Output::Command("ALTER DATABASE".into())
        }
        Statement::DropToken { name, if_exists } => {
            crate::tokens::drop(txn, name, *if_exists)?;
            Output::Command("DROP TOKEN".into())
        }
        Statement::CreateSecret {
            name,
            given,
            if_not_exists,
        } => {
            crate::secrets::create(txn, name, given, *if_not_exists)?;
            Output::Command("CREATE SECRET".into())
        }
        Statement::AlterSecret { name, given } => {
            crate::secrets::alter(txn, name, given)?;
            Output::Command("ALTER SECRET".into())
        }
        Statement::DropSecret { name, if_exists } => {
            crate::secrets::drop(txn, name, *if_exists)?;
            Output::Command("DROP SECRET".into())
        }
        Statement::CreateModel {
            name,
            provider,
            options,
            if_not_exists,
        } => {
            crate::models::create(txn, name, provider, options, *if_not_exists)?;
            Output::Command("CREATE MODEL".into())
        }
        Statement::DropModel { name, if_exists } => {
            crate::models::drop(txn, name, *if_exists)?;
            Output::Command("DROP MODEL".into())
        }
        Statement::CreateServer {
            name,
            wrapper,
            options,
            if_not_exists,
        } => {
            crate::foreign::create_server(txn, name, wrapper, options, *if_not_exists)?;
            Output::Command("CREATE SERVER".into())
        }
        Statement::AlterServer { name, changes } => {
            crate::foreign::alter_server(txn, name, changes)?;
            Output::Command("ALTER SERVER".into())
        }
        Statement::DropServer {
            names,
            if_exists,
            cascade,
        } => {
            for n in names {
                crate::foreign::drop_server(txn, n, *if_exists, *cascade)?;
            }
            Output::Command("DROP SERVER".into())
        }
        Statement::CreateUserMapping {
            role,
            server,
            options,
            if_not_exists,
        } => {
            crate::foreign::create_mapping(txn, role, server, options, *if_not_exists)?;
            Output::Command("CREATE USER MAPPING".into())
        }
        Statement::AlterUserMapping {
            role,
            server,
            changes,
        } => {
            crate::foreign::alter_mapping(txn, role, server, changes)?;
            Output::Command("ALTER USER MAPPING".into())
        }
        Statement::DropUserMapping {
            role,
            server,
            if_exists,
        } => {
            crate::foreign::drop_mapping(txn, role, server, *if_exists)?;
            Output::Command("DROP USER MAPPING".into())
        }
        Statement::CreateForeignTable {
            name,
            columns,
            server,
            options,
            if_not_exists,
        } => {
            let mut cols = Vec::with_capacity(columns.len());
            for (n, ty, m, not_null) in columns {
                let ty = crate::binder::column_type_with(&*txn, reg, ty, m.max_len)?;
                cols.push(crate::foreign::SourceColumn {
                    name: n.clone(),
                    ty,
                    nullable: !*not_null,
                });
            }
            crate::foreign::create_table(txn, reg, name, cols, server, options, *if_not_exists)?;
            Output::Command("CREATE FOREIGN TABLE".into())
        }
        Statement::DropForeignTable { names, if_exists } => {
            for n in names {
                drop_dependents(txn, reg, "foreign table", n, None, names, false, sink)?;
                crate::foreign::drop_table(txn, n, *if_exists)?;
            }
            Output::Command("DROP FOREIGN TABLE".into())
        }
        Statement::Attach {
            server,
            name,
            options,
            if_not_exists,
        } => {
            crate::foreign::attach(txn, server, name, options, *if_not_exists)?;
            Output::Command("ATTACH".into())
        }
        Statement::Detach { name, if_exists } => {
            crate::foreign::detach(txn, name, *if_exists)?;
            Output::Command("DETACH".into())
        }
        Statement::ImportForeignSchema {
            remote,
            server,
            filter,
            into,
            options,
        } => {
            crate::foreign::import_schema(txn, reg, remote, server, filter, into, options)?;
            Output::Command("IMPORT FOREIGN SCHEMA".into())
        }
        Statement::CreateSchema {
            name,
            owner,
            if_not_exists,
        } => {
            schemas::create(txn, reg, name, owner.as_deref(), *if_not_exists)?;
            Output::Command("CREATE SCHEMA".into())
        }
        Statement::DropSchema {
            names,
            if_exists,
            cascade,
        } => {
            for name in schemas::to_drop(&*txn, names, *if_exists, *cascade)? {
                empty_schema(txn, reg, &name, sink)?;
                schemas::drop_record(txn, &name)?;
            }
            Output::Command("DROP SCHEMA".into())
        }
        Statement::RenameSchema { name, to } => {
            keeping_views(txn, reg, &format!("rename schema {name}"), |txn| {
                crate::alter::rename_schema(txn, reg, name, to)
            })?;
            Output::Command("ALTER SCHEMA".into())
        }
        Statement::SchemaOwner { name, owner } => {
            schemas::set_owner(txn, name, owner)?;
            Output::Command("ALTER SCHEMA".into())
        }
        Statement::CreateSequence {
            name,
            options,
            if_not_exists,
        } => {
            crate::sequences::create(txn, name, options, *if_not_exists)?;
            Output::Command("CREATE SEQUENCE".into())
        }
        Statement::AlterSequence {
            name,
            action,
            if_exists,
        } => {
            crate::sequences::alter(txn, name, action, *if_exists)?;
            Output::Command("ALTER SEQUENCE".into())
        }
        Statement::DropSequence {
            names,
            if_exists,
            cascade,
        } => {
            crate::sequences::drop(txn, names, *if_exists, *cascade)?;
            Output::Command("DROP SEQUENCE".into())
        }
        Statement::SetRole(_)
        | Statement::Reset(_)
        | Statement::DiscardAll
        | Statement::Prepare { .. }
        | Statement::Execute { .. }
        | Statement::Deallocate(_)
        | Statement::Notifications(_) => {
            unreachable!("handled by the session")
        }
        Statement::Listen(channel) => {
            crate::notify::listen(&*txn, channel)?;
            Output::Command("LISTEN".into())
        }
        Statement::Unlisten(channel) => {
            crate::notify::unlisten(&*txn, channel.as_deref())?;
            Output::Command("UNLISTEN".into())
        }
        Statement::Notify { channel, payload } => {
            crate::notify::notify(&*txn, channel, payload)?;
            Output::Command("NOTIFY".into())
        }
        Statement::SetRowSecurity {
            table,
            enable,
            force,
        } => {
            let mut t = catalog::table(&*txn, table)?;
            if let Some(e) = enable {
                t.row_security = *e;
            }
            if let Some(f) = force {
                t.force_row_security = *f;
            }
            catalog::update_table(txn, &t)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::CreatePolicy(p) => {
            let t = catalog::table(&*txn, &p.table)?;
            if crate::policies::get(&*txn, &p.table, &p.name)?.is_some() {
                return Err(Error::duplicate_object(format!(
                    "policy \"{}\" for table \"{}\" already exists",
                    p.name, p.table
                )));
            }
            for r in &p.roles {
                if r != crate::privileges::PUBLIC && crate::roles::get(&*txn, r)?.is_none() {
                    return Err(Error::undefined_object(format!(
                        "role \"{r}\" does not exist"
                    )));
                }
            }
            use crate::policies::Command;
            if p.check.is_some() && matches!(p.command, Command::Select | Command::Delete) {
                return Err(Error::syntax(
                    "only WITH CHECK expression allowed for INSERT; SELECT and DELETE take USING",
                ));
            }
            if p.using.is_some() && p.command == Command::Insert {
                return Err(Error::syntax(
                    "only WITH CHECK expression allowed for INSERT",
                ));
            }
            for text in p.using.iter().chain(&p.check) {
                Binder::new(&*txn, reg).condition(&parse_expr(text)?, &dml::table_scope(&t))?;
            }
            crate::policies::put(txn, p)?;
            Output::Command("CREATE POLICY".into())
        }
        Statement::Schedule(c) => {
            c.run(txn, reg)?;
            Output::Command(c.tag().into())
        }
        Statement::Trigger(t) => {
            t.run(txn, reg)?;
            Output::Command(t.tag().0.into())
        }
        Statement::DropPolicy {
            name,
            table,
            if_exists,
        } => {
            catalog::table(&*txn, table)?;
            if crate::policies::get(&*txn, table, name)?.is_none() {
                if !*if_exists {
                    return Err(Error::undefined_object(format!(
                        "policy \"{name}\" for table \"{table}\" does not exist"
                    )));
                }
            } else {
                crate::policies::delete(txn, table, name)?;
            }
            Output::Command("DROP POLICY".into())
        }
        Statement::Grant {
            items,
            target,
            grantees,
            grant_option,
            revoke,
        } => {
            use crate::privileges::Kind;
            // (A stored routine's by its number.)
            let target = &crate::routines::granted(&*txn, reg, target)?;
            for o in &target.objects {
                let known = match target.kind {
                    Kind::Function => {
                        reg.function(o).is_some()
                            || reg.aggregate(o).is_some()
                            || crate::routines::by_object(&*txn, o)?.is_some()
                    }
                    Kind::Type => {
                        reg.type_named(o).is_some() || crate::usertypes::is_type(&*txn, o)?
                    }
                    _ => true,
                };
                if !known {
                    return Err(match target.kind {
                        Kind::Function => {
                            Error::undefined_function(format!("function {o} does not exist"))
                        }
                        _ => Error::undefined_object(format!("type \"{o}\" does not exist")),
                    });
                }
            }
            crate::privileges::grant(txn, items, target, grantees, *grant_option, *revoke)?;
            Output::Command(if *revoke { "REVOKE" } else { "GRANT" }.into())
        }
        Statement::AlterDefaultPrivileges {
            kind,
            for_role,
            schemas,
            privileges,
            grantees,
            grant_option,
            revoke,
        } => {
            crate::privileges::alter_defaults(
                txn,
                *kind,
                for_role.as_deref(),
                schemas,
                *privileges,
                grantees,
                *grant_option,
                *revoke,
            )?;
            Output::Command("ALTER DEFAULT PRIVILEGES".into())
        }
        Statement::CreatePropertyGraph(def) => {
            crate::graphs::create(txn, def)?;
            Output::Command("CREATE PROPERTY GRAPH".into())
        }
        Statement::DropPropertyGraph { name, if_exists } => {
            crate::graphs::drop(txn, name, *if_exists)?;
            Output::Command("DROP PROPERTY GRAPH".into())
        }
        Statement::CreateEnum { name, labels } => {
            crate::enums::create(txn, reg, name, labels)?;
            Output::Command("CREATE TYPE".into())
        }
        Statement::CreateComposite { name, attributes } => {
            crate::composites::create(txn, reg, name, attributes)?;
            Output::Command("CREATE TYPE".into())
        }
        Statement::CreateRoutine(r) => {
            crate::routines::create(txn, reg, r)?;
            Output::Command(format!("CREATE {}", r.kind.word().to_uppercase()))
        }
        Statement::AlterRoutine { routine, change } => {
            let kind = crate::routines::alter(txn, reg, routine, change)?;
            Output::Command(format!("ALTER {}", kind.word().to_uppercase()))
        }
        Statement::DropRoutine {
            routines,
            if_exists,
            cascade,
        } => {
            // (All named, before any goes: they may call one another.)
            let mut going = Vec::new();
            for r in routines {
                going.extend(crate::routines::to_drop(&*txn, reg, r, *if_exists)?);
            }
            drop_routines(txn, reg, &going, *cascade, sink)?;
            let word = routines.first().and_then(|r| r.kind);
            Output::Command(match word {
                Some(k) => format!("DROP {}", k.word().to_uppercase()),
                None => "DROP ROUTINE".into(),
            })
        }
        Statement::CommentRoutine { routine, text } => {
            crate::routines::comment(txn, reg, routine, text.as_deref())?;
            Output::Command("COMMENT".into())
        }
        Statement::Call { name, args } => crate::routines::call(txn, reg, name, args, params)?,
        Statement::Do { language, body } => crate::routines::run_block(txn, reg, language, body)?,
        Statement::CreateDomain(d) => {
            crate::usertypes::create(txn, reg, d)?;
            Output::Command("CREATE DOMAIN".into())
        }
        Statement::AlterDomain { name, change } => {
            let what = format!("alter domain {}", schemas::shown(name));
            keeping_views(txn, reg, &what, |txn| {
                crate::usertypes::alter(txn, reg, name, change)
            })?;
            Output::Command("ALTER DOMAIN".into())
        }
        Statement::CommentType { name, text } => {
            crate::usertypes::comment(txn, name, text.as_deref())?;
            Output::Command("COMMENT".into())
        }
        Statement::DropType {
            names,
            domain,
            cascade,
            if_exists,
        } => {
            for name in names {
                if *cascade {
                    drop_users(txn, reg, name, sink)?;
                }
                let what = format!("drop type {}", schemas::shown(name));
                keeping_views(txn, reg, &what, |txn| {
                    crate::usertypes::drop(txn, name, *if_exists, *domain)
                })?;
            }
            Output::Command(if *domain { "DROP DOMAIN" } else { "DROP TYPE" }.into())
        }
        Statement::CreateStatistics {
            name,
            table,
            columns,
            if_not_exists,
        } => {
            if catalog::find_statistic(&*txn, name)?.is_some() {
                if *if_not_exists {
                    return Ok(Output::Command("CREATE STATISTICS".into()));
                }
                return Err(Error::duplicate_object(format!(
                    "statistics object \"{name}\" already exists"
                )));
            }
            let mut t = catalog::table(&*txn, table)?;
            let mut cols = Vec::with_capacity(columns.len());
            for c in columns {
                let at = t.column(c).ok_or_else(|| {
                    Error::undefined_column(format!("column \"{c}\" does not exist"))
                })?;
                if cols.contains(&at) {
                    return Err(Error::invalid_object_definition(format!(
                        "duplicate column name in statistics definition: \"{c}\""
                    )));
                }
                cols.push(at);
            }
            if cols.len() < 2 {
                return Err(Error::invalid_object_definition(
                    "extended statistics require at least 2 columns",
                ));
            }
            if cols.len() > crate::stats::GROUP_COLUMNS {
                return Err(Error::program_limit(format!(
                    "cannot have more than {} columns in statistics",
                    crate::stats::GROUP_COLUMNS
                )));
            }
            t.statistics.push(catalog::Statistic {
                name: name.clone(),
                columns: cols,
            });
            catalog::update_table(txn, &t)?;
            Output::Command("CREATE STATISTICS".into())
        }
        Statement::DropStatistics { name, if_exists } => {
            match catalog::find_statistic(&*txn, name)? {
                Some((mut t, i)) => {
                    t.statistics.remove(i);
                    catalog::update_table(txn, &t)?;
                }
                None if *if_exists => {}
                None => {
                    return Err(Error::undefined_object(format!(
                        "statistics object \"{name}\" does not exist"
                    )));
                }
            }
            Output::Command("DROP STATISTICS".into())
        }
        Statement::DropIndex { name, if_exists } => {
            // One being built online: dropped (its build stops).
            if let Some((t, b)) = catalog::find_building(&*txn, name)? {
                crate::online_index::drop_building(txn, t, b)?;
                return Ok(Output::Command("DROP INDEX".into()));
            }
            match catalog::find_index(&*txn, name)? {
                Some((mut t, i)) => {
                    if let Some((child, fk)) = crate::fk::index_users(&*txn, &t, i)?.first() {
                        return Err(Error::dependent_objects(format!(
                            "cannot drop index {name} because constraint {fk} on table {child} requires it"
                        )));
                    }
                    // Its entries removed after the drop commits.
                    let id = t.indexes.remove(i).id;
                    crate::online_index::drop_entries_later(txn, &mut t, id)?;
                }
                None if *if_exists => {}
                None => {
                    return Err(Error::undefined_object(format!(
                        "index \"{name}\" does not exist"
                    )));
                }
            }
            Output::Command("DROP INDEX".into())
        }
        Statement::AddColumn {
            table,
            column,
            if_not_exists,
        } => {
            let t = catalog::table(&*txn, table)?;
            if *if_not_exists && t.column(&column.name).is_some() {
                return Ok(Output::Command("ALTER TABLE".into()));
            }
            if t.partition_of.is_some() {
                return Err(Error::wrong_object_type(format!(
                    "cannot add a column to partition \"{table}\": add it to its partitioned table"
                )));
            }
            // A partitioned table's partitions get it too.
            if t.partition_by.is_some() {
                for p in crate::partition::partitions(&*txn, &t)? {
                    add_column(txn, reg, &p.name, column)?;
                }
            }
            add_column(txn, reg, table, column)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::AddConstraint { table, constraint } => {
            refuse_partitioned(&*txn, table, "ADD CONSTRAINT")?;
            add_constraint(txn, reg, table, constraint)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::DropConstraint {
            table,
            name,
            if_exists,
        } => {
            refuse_partitioned(&*txn, table, "DROP CONSTRAINT")?;
            if let Some(t) = catalog::get_table(&*txn, table)?
                && t.chunks.as_ref().is_some_and(|s| s.fk == *name)
            {
                return Err(Error::dependent_objects(format!(
                    "constraint \"{name}\" is chunk table \"{table}\"'s lineage: drop the table instead"
                )));
            }
            drop_constraint(txn, table, name, *if_exists)?;
            Output::Command("ALTER TABLE".into())
        }
        Statement::Insert { .. } => written("INSERT 0", modify(txn, reg, stmt, params, &[])?),
        Statement::Update { .. } => written("UPDATE", modify(txn, reg, stmt, params, &[])?),
        Statement::Delete { .. } => written("DELETE", modify(txn, reg, stmt, params, &[])?),
        Statement::Merge { .. } => written("MERGE", modify(txn, reg, stmt, params, &[])?),
        Statement::WithStatement {
            recursive,
            ctes,
            body,
        } => with_statement(txn, reg, *recursive, ctes, body, params, sink)?,
        Statement::Truncate {
            tables,
            only,
            cascade,
            restart,
        } => {
            truncate(txn, reg, tables, *only, *cascade, *restart, params)?;
            Output::Command("TRUNCATE TABLE".into())
        }
        Statement::Analyze(table) => {
            match table.as_deref() {
                Some(name) if crate::foreign::table(&*txn, name)?.is_some() => {
                    crate::foreign::analyze(txn, reg, name)?;
                }
                table => crate::stats::analyze(txn, table)?,
            }
            Output::Command("ANALYZE".into())
        }
        Statement::Begin(_)
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::RollbackTo(_)
        | Statement::Release(_)
        | Statement::SetTransaction(_)
        | Statement::SetCharacteristics(_)
        | Statement::Set { .. }
        | Statement::SetPath { .. }
        | Statement::Show(_) => {
            return Err(Error::internal("session statement reached the executor"));
        }
    })
}

/// `ALTER TABLE table ADD COLUMN column`.
/// `TRUNCATE`: every row of `tables` deleted — as `DELETE`, in the
/// transaction's snapshot (PostgreSQL's is not), under `DELETE`'s
/// privilege and row policies.  As PostgreSQL's: a table another
/// references by a foreign key is refused unless that one is truncated
/// too (named, or by `CASCADE`); the referencing go first.
/// The index `CREATE INDEX` defines (`stmt`), on its table as read in
/// `txn`: checked and bound, its id the table's next; `None` when it
/// exists and the statement says `IF NOT EXISTS`.  `online`: a build of
/// the same name under way (cut short) is no clash — the online build
/// finishes it.
pub(crate) fn define_index(
    txn: &dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    online: bool,
) -> Result<Option<(catalog::Table, Index)>> {
    let Statement::CreateIndex {
        name,
        table,
        columns,
        exprs,
        orderings,
        method,
        opclasses,
        options,
        partition_by,
        predicate,
        unique,
        constraint,
        if_not_exists,
        ..
    } = stmt
    else {
        return Err(Error::internal("not a CREATE INDEX"));
    };
    let access = match method {
        Some(m) => crate::index_method::named(m)?,
        None => None,
    };
    // `PARTITION BY (c, …)`: the columns after the indexed ones,
    // the method's `partition_by` option their number.
    let (columns, exprs, orderings, opclasses, options) = &{
        let (mut c, mut x, mut o, mut p, mut w) = (
            columns.clone(),
            exprs.clone(),
            orderings.clone(),
            opclasses.clone(),
            options.clone(),
        );
        if !partition_by.is_empty() {
            if access.is_none() {
                return Err(Error::feature(
                    "PARTITION BY is for an index method's index (USING method)",
                ));
            }
            if w.iter().any(|(k, _)| k == "partition_by") {
                return Err(Error::invalid_parameter(
                    "give the partitioning columns once: PARTITION BY or WITH (partition_by)",
                ));
            }
            for col in partition_by {
                c.push(col.clone());
                x.push(None);
                o.push(None);
                p.push(None);
            }
            w.push(("partition_by".into(), partition_by.len().to_string()));
        }
        (c, x, o, p, w)
    };
    // A collection's part naming no column is a path in its documents
    // (PLAN.md §M15 D4): `a.b.c` the expression `doc -> 'a' -> 'b' -> 'c'`
    // — the first one of a non-`UNIQUE` index the values lax mode finds
    // there, a multi-valued part a filter document is served by (§M16 Q2).
    let mut paths = vec![None; columns.len()];
    let (columns, exprs) = &{
        let (mut c, mut x) = (columns.clone(), exprs.clone());
        if let Some(t) = catalog::get_table(txn, table)?.filter(|t| t.collection) {
            let mut first = true;
            for k in 0..c.len() {
                if x[k].is_none()
                    && t.column(&c[k]).is_none()
                    && k < columns.len() - partition_by.len()
                {
                    x[k] = Some(crate::collection::index_path_sql(&c[k], *unique || !first)?);
                    first = false;
                    paths[k] = Some(
                        std::mem::take(&mut c[k])
                            .replace("[*]", "")
                            .replace('.', "_"),
                    );
                }
            }
        }
        (c, x)
    };
    let has_exprs = exprs.iter().any(Option::is_some);
    if let Some(m) = &access {
        if *unique {
            return Err(Error::feature(format!(
                "access method \"{}\" does not support unique indexes",
                m.name()
            )));
        }
        if has_exprs {
            return Err(Error::feature(format!(
                "access method \"{}\" indexes columns, not expressions",
                m.name()
            )));
        }
        if orderings.iter().any(Option::is_some) {
            return Err(Error::feature(format!(
                "access method \"{}\" does not index in taught orderings",
                m.name()
            )));
        }
    } else {
        if let Some(o) = opclasses.iter().flatten().next() {
            return Err(Error::undefined_object(format!(
                "operator class \"{o}\" does not exist for access method \"btree\""
            )));
        }
        if let Some((k, _)) = options.first() {
            return Err(Error::invalid_parameter(format!(
                "unrecognized parameter \"{k}\" for access method \"btree\""
            )));
        }
    }
    let name = &match name {
        Some(n) => n.clone(),
        None => {
            // PostgreSQL's: table_columns_idx, numbered if taken —
            // an expression's part named by its function, or `expr`.
            let parts: Vec<String> = columns
                .iter()
                .zip(exprs)
                .zip(&paths)
                .map(|((c, e), p)| match (p, e) {
                    (Some(p), _) => p.clone(),
                    (None, None) => c.clone(),
                    (None, Some(e)) => expr_part_name(e),
                })
                .collect();
            let base = format!("{table}_{}_idx", parts.join("_"));
            let mut n = base.clone();
            let mut k = 1;
            while catalog::index_name_taken(txn, &n)? || catalog::get_table(txn, &n)?.is_some() {
                n = format!("{base}{k}");
                k += 1;
            }
            n
        }
    };
    // (One being built online: its build finishes, run again.)
    let building = catalog::find_building(txn, name)?.is_some();
    if (catalog::index_name_taken(txn, name)? && !(online && building))
        || catalog::get_table(txn, name)?.is_some()
    {
        if *if_not_exists {
            return Ok(None);
        }
        return Err(Error::duplicate_table(format!(
            "relation \"{name}\" already exists"
        )));
    }
    let t = catalog::table(txn, table)?;
    let cols = columns
        .iter()
        .zip(exprs)
        .map(|(c, e)| {
            if e.is_some() {
                return Ok(0); // set when the expression is bound
            }
            t.column(c).ok_or_else(|| {
                let e = Error::undefined_column(format!("column \"{c}\" does not exist"));
                match c.split_once('.') {
                    Some((col, key)) => e.with_hint(format!(
                        "A path (a.b) names a field of a collection's documents; for a json \
                         column, index the expression: (({col} -> '{key}'))"
                    )),
                    None => e,
                }
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut plain = Vec::new();
    for ((&c, o), e) in cols.iter().zip(orderings).zip(exprs) {
        if e.is_some() {
            if o.is_some() {
                return Err(Error::feature(
                    "an index expression in a taught ordering is not supported",
                ));
            }
            continue;
        }
        let Some(o) = o else {
            plain.push(c);
            continue;
        };
        if *unique {
            return Err(Error::feature(
                "a UNIQUE index in a taught ordering is not supported: its mapping may have ties",
            ));
        }
        let ty = t.columns[c].ty;
        if let crate::binder::OrderingUse::Mapped { result, .. } =
            Binder::new(txn, reg).ordering(Some(ty), o)?
        {
            crate::binder::require(
                result,
                &[crate::binder::Need::KeyEncoding],
                "an index in an ordering",
            )?;
        } else {
            plain.push(c);
        }
    }
    let mut ix = Index::plain(t.next_index_id, name.clone(), cols, *unique);
    ix.constraint = *constraint;
    ix.orderings = orderings.clone();
    ix.exprs = exprs
        .iter()
        .map(|e| {
            e.as_ref().map(|sql| catalog::IndexExpr {
                sql: sql.clone(),
                ty: DataType::Text,
                uses: Vec::new(),
            })
        })
        .collect();
    if let Some(sql) = predicate {
        if access.is_some() {
            return Err(Error::feature(
                "WHERE is for a B-tree index, not an index method's (USING method)",
            ));
        }
        ix.predicate = Some(catalog::IndexPredicate {
            sql: sql.clone(),
            uses: Vec::new(),
        });
    }
    bind_index_exprs(txn, reg, &t, &mut ix)?;
    match &access {
        None => require_keys(&t.columns, &plain, *unique, "an index")?,
        Some(m) => {
            ix.method = Some(m.name().to_string());
            ix.opclasses = opclasses.clone();
            ix.options = options.clone();
            m.define(&t, &mut ix)?;
        }
    }
    Ok(Some((t, ix)))
}

fn truncate(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    tables: &[String],
    only: bool,
    cascade: bool,
    restart: bool,
    params: &[Value],
) -> Result<()> {
    let mut all: Vec<catalog::Table> = Vec::new();
    for name in tables {
        let t = catalog::table(&*txn, name)?;
        if only && t.partition_by.is_some() {
            return Err(Error::wrong_object_type(format!(
                "cannot truncate only a partitioned table: \"{name}\""
            )));
        }
        if !all.iter().any(|a| a.name == t.name) {
            all.push(t);
        }
    }
    let mut i = 0;
    while i < all.len() {
        for (child, constraint) in all[i].referenced_by.clone() {
            if all.iter().any(|a| a.name == child) {
                continue;
            }
            if !cascade {
                return Err(Error::feature(format!(
                    "cannot truncate a table referenced in a foreign key constraint: \
                     table \"{child}\" references \"{}\" ({constraint}); \
                     truncate it too, or use TRUNCATE … CASCADE",
                    all[i].name
                )));
            }
            all.push(catalog::table(&*txn, &child)?);
        }
        i += 1;
    }
    // The referencing before the referenced, so no row is left pointing
    // at a deleted one (a cycle: in the order named).
    let mut order: Vec<usize> = Vec::new();
    let mut placed = vec![false; all.len()];
    while order.len() < all.len() {
        let before = order.len();
        for j in 0..all.len() {
            let waits = all[j].referenced_by.iter().any(|(c, _)| {
                c != &all[j].name
                    && all
                        .iter()
                        .enumerate()
                        .any(|(k, a)| a.name == *c && !placed[k])
            });
            if !placed[j] && !waits {
                placed[j] = true;
                order.push(j);
            }
        }
        if order.len() == before {
            let rest = (0..all.len()).filter(|j| !placed[*j]).collect::<Vec<_>>();
            for j in rest {
                placed[j] = true;
                order.push(j);
            }
        }
    }
    let mut ops = Vec::with_capacity(all.len());
    for t in &all {
        ops.push(crate::triggers::Operation::truncate(&*txn, reg, t)?);
    }
    crate::routines::settle(txn)?;
    for j in order {
        dml::delete(txn, reg, &all[j].name, None, &[], None, &[], params, &[])?;
    }
    if restart {
        for t in &all {
            crate::sequences::restart_owned(&*txn, &t.name)?;
        }
    }
    Ok(())
}

fn add_column(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    column: &crate::ast::ColumnSpec,
) -> Result<()> {
    let mut t = catalog::table(&*txn, table)?;
    if t.column(&column.name).is_some() {
        return Err(Error::duplicate_column(format!(
            "column \"{}\" of relation \"{table}\" already exists",
            column.name
        )));
    }
    if column.primary_key || column.unique {
        return Err(Error::feature(
            "ADD COLUMN with PRIMARY KEY or UNIQUE is not supported yet",
        ));
    }
    let mut column = column.clone();
    let domain = crate::usertypes::settle(
        &*txn,
        &mut column.ty,
        &mut column.max_len,
        &mut column.numeric,
    )?;
    let ty = crate::binder::column_type_with(&*txn, reg, &column.ty, column.max_len)?;
    // `serial` or identity: its sequence made first, so the rows there
    // take its values.
    let auto = crate::sequences::prepare_auto(&*txn, table, &mut column, ty)?;
    let column = &column;
    t.columns.push(Column {
        name: column.name.clone(),
        ty,
        domain,
        nullable: !column.not_null,
        default: column.default.clone(),
        max_len: column.max_len,
        numeric: column.numeric,
        comment: None,
        generated: column.generated.clone(),
        identity: auto
            .clone()
            .filter(|_| matches!(column.auto, Some(crate::ast::Auto::Identity { .. }))),
        number: 0,
    });
    if let (Some(a), Some(kind)) = (&auto, &column.auto) {
        crate::sequences::make_auto(txn, table, &column.name, kind, ty, a)?;
    }
    for (given, check) in &column.checks {
        let n = check_name(
            &t.checks,
            given,
            format!("{}_{}_check", plain(table), column.name),
        );
        t.checks.push((n, check.clone()));
    }
    catalog::note_stored_types(txn, &t.columns)?;
    crate::embedding::settle(&*txn, &mut t)?;
    dml::check_generated(&*txn, reg, &t)?;
    if let Some(g) = &column.generated {
        if column.references.is_some() {
            return Err(Error::feature(
                "ADD COLUMN … GENERATED with REFERENCES is not supported yet",
            ));
        }
        match g {
            crate::ast::Generated::Stored(_) => {
                dml::rows_are_premise(&*txn, &t)?;
                dml::generate_rows(txn, reg, &t)?
            }
            // Every row's vector, made by the workers.
            crate::ast::Generated::Embedding { .. } => {
                crate::embedding::enqueue_all(txn, reg, &t, t.columns.len() - 1)?
            }
        }
        catalog::update_table(txn, &t)?;
        return Ok(());
    }
    let w = dml::Writer::new(&*txn, reg, t.clone())?;
    // (A volatile default — `nextval` — is each row's own, and not spent
    // here.)
    let volatile = w.volatile_default(t.columns.len() - 1);
    let fill = if volatile {
        Value::Null
    } else {
        let ctx = Ctx::new(&*txn, reg, &[]);
        w.default_of(t.columns.len() - 1, &ctx)?
    };
    // A value one for every row: the rows stored before read it as theirs,
    // none rewritten (issue #18) — nor read, so no write to the table
    // makes the change fail.  A row a writer stores meanwhile under the
    // old definition is one of them.
    if !volatile
        && t.columns[t.columns.len() - 1].domain.is_none()
        && column.references.is_none()
        && column.checks.is_empty()
        && missing_fits(&*txn, reg, &t, &fill)?
    {
        // By its place in a stored row ([`Table::stored_at`]).
        let c = t.stored_width() - 1;
        if !fill.is_null() {
            t.missing.push((c, fill));
        }
        catalog::update_table(txn, &t)?;
        return Ok(());
    }
    // The rows read (a premise of the commit: a write committed
    // meanwhile was made under the old definition) or rewritten.
    dml::rows_are_premise(&*txn, &t)?;
    let has_rows = {
        let ctx = Ctx::new(&*txn, reg, &[]);
        exec::matching(&t, &crate::plan::Access::Full, None, &ctx)?
            .next()
            .transpose()?
            .is_some()
    };
    if has_rows {
        // (A volatile default: each row's own, made as it is rewritten.)
        if fill.is_null() && column.not_null && !volatile {
            return Err(Error::not_null_violation(format!(
                "column \"{}\" of relation \"{table}\" contains null values",
                column.name
            )));
        }
        if !fill.is_null()
            || column.default.is_some()
            || !column.checks.is_empty()
            || t.columns[t.columns.len() - 1].domain.is_some()
        {
            dml::rewrite_rows(txn, reg, &t)?;
        }
    }
    if let Some((name, r)) = &column.references {
        let fk = crate::fk::build(
            &*txn,
            &t,
            name.as_deref(),
            std::slice::from_ref(&column.name),
            r,
        )?;
        crate::fk::validate_existing(&*txn, reg, &t, &fk)?;
        crate::fk::attach(txn, &mut t, fk)?;
    }
    catalog::update_table(txn, &t)?;
    Ok(())
}

/// Whether the rows stored before column (the last of `t`, being added)
/// may read `fill` — its default's value, once — as theirs
/// ([`Table::missing`]) instead of being rewritten: the default the same
/// for every row (immutable; or none, `NULL`, on a column that may be
/// `NULL`), of a type whose stored value is the value itself, on a table
/// whose rows the row and column stores hold (a partitioned table's,
/// its partitions').
fn missing_fits(txn: &dyn KvTxn, reg: &Registry, t: &Table, fill: &Value) -> Result<bool> {
    let col = &t.columns[t.columns.len() - 1];
    if t.memory.is_some() || t.chunks.is_some() {
        return Ok(false);
    }
    if fill.is_null() {
        return Ok(col.nullable);
    }
    let plain = matches!(
        col.ty,
        DataType::Bool
            | DataType::SmallInt
            | DataType::Integer
            | DataType::BigInt
            | DataType::Real
            | DataType::Float
            | DataType::Text
            | DataType::Char
            | DataType::Bytea
            | DataType::Numeric
            | DataType::Date
            | DataType::Time
            | DataType::Timestamp
            | DataType::TimestampTz
            | DataType::Interval
    );
    let Some(default) = &col.default else {
        return Ok(false);
    };
    if !plain {
        return Ok(false);
    }
    let mut binder = Binder::new(txn, reg);
    let e = binder
        .expr(&crate::parser::parse_expr(default)?, &dml::table_scope(t))?
        .0;
    Ok(dml::immutability_problem(&e, t).is_none())
}

/// Refuses `what` on a partitioned table or a partition (their definitions
/// stay one).
fn refuse_partitioned(txn: &dyn KvTxn, table: &str, what: &str) -> Result<()> {
    if let Some(t) = catalog::get_table(txn, table)?
        && (t.partition_by.is_some() || t.partition_of.is_some())
    {
        return Err(Error::feature(format!(
            "{what} on a partitioned table or a partition is not supported yet"
        )));
    }
    Ok(())
}

/// The partitioning `PARTITION BY kind (names)` of `table` (whose unique
/// keys must include it: a key then lives in one partition).
fn partition_spec(
    table: &Table,
    uniques: &[(String, Vec<usize>)],
    kind: &str,
    names: &[String],
) -> Result<crate::partition::Spec> {
    use crate::partition::Kind;
    let kind = match kind {
        "range" => Kind::Range,
        "list" => Kind::List,
        "hash" => Kind::Hash,
        k => {
            return Err(Error::invalid_parameter(format!(
                "unrecognized partitioning strategy \"{k}\""
            )));
        }
    };
    let columns = names
        .iter()
        .map(|n| {
            table.column(n).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{n}\" named in partition key does not exist"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if kind == Kind::List && columns.len() != 1 {
        return Err(Error::invalid_parameter(
            "cannot use \"list\" partition strategy with more than one column",
        ));
    }
    let keys = std::iter::once(&table.primary_key)
        .filter(|k| !k.is_empty())
        .chain(uniques.iter().map(|(_, c)| c));
    for key in keys {
        if !columns.iter().all(|c| key.contains(c)) {
            return Err(Error::feature(
                "a primary key or unique constraint of a partitioned table must include the partition key",
            ));
        }
    }
    Ok(crate::partition::Spec { kind, columns })
}

/// `ALTER TABLE parent ATTACH PARTITION name bound`: an existing table of
/// the parent's columns and keys becomes its partition — its rows checked
/// against the bound and the parent's checks, its indexes and foreign keys
/// made the parent's.
fn attach_partition(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    parent_name: &str,
    name: &str,
    bound: &crate::ast::PartitionBoundSpec,
) -> Result<()> {
    use crate::partition::PartBound;
    let parent = catalog::table(&*txn, parent_name)?;
    let mut t = catalog::table(&*txn, name)?;
    if t.partition_of.is_some() || t.partition_by.is_some() {
        return Err(Error::wrong_object_type(format!(
            "\"{name}\" is already a partition or partitioned"
        )));
    }
    // A chunk table follows its documents' table by its key; a partition
    // would lose a row's chunks as the row moved to another (§M14.22 E7).
    if t.chunks.is_some() || !crate::chunk_tables::of(&*txn, reg, &t)?.is_empty() {
        return Err(Error::feature(format!(
            "\"{name}\" is a chunk table or has one: it cannot be a partition"
        )));
    }
    let same = t.columns.len() == parent.columns.len()
        && t.columns.iter().zip(&parent.columns).all(|(a, b)| {
            a.name == b.name
                && a.ty == b.ty
                && a.nullable == b.nullable
                && a.generated == b.generated
        })
        && t.primary_key == parent.primary_key;
    if !same {
        return Err(Error::invalid_parameter(format!(
            "table \"{name}\" does not have the columns (their generation too) and primary key of \"{parent_name}\""
        )));
    }
    let bound = new_bound(txn, reg, &parent, name, bound)?;
    let spec = parent.partition_by.clone().expect("partitioned");
    let others: Vec<PartBound> = crate::partition::partitions(&*txn, &parent)?
        .into_iter()
        .filter_map(|p| p.partition_of.map(|(_, b)| b))
        .collect();
    // Every row in the bound and within the parent's checks.
    {
        let w = dml::Writer::new(&*txn, reg, parent.clone())?;
        let ctx = Ctx::new(&*txn, reg, &[]);
        for r in exec::scan(&t, &crate::plan::Access::Full, &ctx, None)? {
            let (_, row) = r?;
            let key: Vec<Value> = spec.columns.iter().map(|&c| row[c].clone()).collect();
            let fits = match &bound {
                PartBound::Default => !others.iter().any(|b| crate::partition::contains(b, &key)),
                b => crate::partition::contains(b, &key),
            };
            if !fits {
                return Err(Error::check_violation(format!(
                    "partition constraint of relation \"{name}\" is violated by some row"
                )));
            }
            w.validate(&row, &ctx)?;
        }
    }
    // Its indexes become the parent's (in the parent's order: plans of the
    // parent name them by place), its foreign keys too.
    for ix in std::mem::take(&mut t.indexes) {
        let p = t.index_prefix(ix.id);
        catalog::delete_range(txn, &p, nucleus_kv::prefix_end(&p).as_deref())?;
    }
    while !t.foreign_keys.is_empty() {
        crate::fk::detach(txn, &mut t, 0)?;
    }
    t.checks = parent.checks.clone();
    for ix in &parent.indexes {
        let mut ix = ix.clone();
        ix.id = t.next_index_id;
        ix.name = beside(name, &format!("{}_{}", plain(&ix.name), plain(name)));
        t.next_index_id += 1;
        t.indexes.push(ix);
        dml::backfill_index(txn, reg, &t, t.indexes.len() - 1)?;
    }
    t.partition_of = Some((parent.name.clone(), bound));
    // Its writes change the table's continuous views (§M17 TS5).
    t.aggregates = parent.aggregates.clone();
    catalog::update_table(txn, &t)?;
    for fk in parent.foreign_keys.clone() {
        crate::fk::validate_existing(&*txn, reg, &t, &fk)?;
        crate::fk::attach(txn, &mut t, fk)?;
    }
    Ok(())
}

/// `ALTER TABLE parent DETACH PARTITION name`: the partition a table of its
/// own again.
fn detach_partition(txn: &mut dyn KvTxn, parent_name: &str, name: &str) -> Result<()> {
    let mut t = catalog::table(&*txn, name)?;
    if t.partition_of
        .as_ref()
        .is_none_or(|(p, _)| p != parent_name)
    {
        return Err(Error::wrong_object_type(format!(
            "relation \"{name}\" is not a partition of relation \"{parent_name}\""
        )));
    }
    t.partition_of = None;
    t.aggregates.clear();
    catalog::update_table(txn, &t)
}

/// The bound `bound` of a new partition `name` of `parent`, its values
/// evaluated and checked: no overlap with the other partitions, none a
/// default partition holds rows of.
fn new_bound(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    parent: &Table,
    name: &str,
    bound: &crate::ast::PartitionBoundSpec,
) -> Result<crate::partition::PartBound> {
    use crate::ast::PartitionBoundSpec as B;
    use crate::partition::{Kind, PartBound};
    let parent_name = parent.name.as_str();
    let Some(spec) = parent.partition_by.clone() else {
        return Err(Error::wrong_object_type(format!(
            "\"{parent_name}\" is not partitioned"
        )));
    };
    // The bound's values, of the key columns' types.
    let value = |txn: &dyn KvTxn, e: &crate::ast::Expr, col: usize| -> Result<Value> {
        let (bound, _) = Binder::new(txn, reg).expr(e, &Scope::default())?;
        let ctx = Ctx::new(txn, reg, &[]);
        let v = bound.eval(&crate::exec::env(&[], &ctx, None))?;
        dml::assign(txn, v, parent, col)
    };
    let bound = match (bound, spec.kind) {
        (B::Default, Kind::Hash) => {
            return Err(Error::invalid_parameter(
                "a hash-partitioned table may not have a default partition",
            ));
        }
        (B::Default, _) => PartBound::Default,
        (B::Range { from, to }, Kind::Range) => {
            let n = spec.columns.len();
            if from.len() != n || to.len() != n {
                return Err(Error::invalid_parameter(format!(
                    "a range bound has {n} values, one per key column"
                )));
            }
            let side = |vals: &[Option<crate::ast::Expr>]| -> Result<Vec<Option<Value>>> {
                vals.iter()
                    .zip(&spec.columns)
                    .map(|(v, &c)| v.as_ref().map(|e| value(&*txn, e, c)).transpose())
                    .collect()
            };
            let (from, to) = (side(from)?, side(to)?);
            let empty = from.iter().zip(&to).find_map(|(a, b)| match (a, b) {
                (None, _) | (_, None) => Some(false),
                (Some(a), Some(b)) => match a.sort_cmp(b) {
                    std::cmp::Ordering::Equal => None,
                    o => Some(o == std::cmp::Ordering::Greater),
                },
            });
            if empty.unwrap_or(true) {
                return Err(Error::invalid_parameter(format!(
                    "empty range bound specified for partition \"{name}\""
                )));
            }
            PartBound::Range { from, to }
        }
        (B::List(vals), Kind::List) => PartBound::List(
            vals.iter()
                .map(|e| value(&*txn, e, spec.columns[0]))
                .collect::<Result<_>>()?,
        ),
        (B::Hash { modulus, remainder }, Kind::Hash) => {
            if *modulus == 0 || remainder >= modulus {
                return Err(Error::invalid_parameter(
                    "the remainder of a hash partition must be less than its modulus",
                ));
            }
            PartBound::Hash {
                modulus: *modulus,
                remainder: *remainder,
            }
        }
        _ => {
            return Err(Error::invalid_parameter(format!(
                "the bound of partition \"{name}\" does not fit how \"{parent_name}\" is partitioned"
            )));
        }
    };
    let siblings = crate::partition::partitions(&*txn, parent)?;
    for s in &siblings {
        let (_, other) = s.partition_of.as_ref().expect("a partition");
        if crate::partition::overlaps(&spec, &bound, other) {
            return Err(Error::invalid_parameter(format!(
                "partition \"{name}\" would overlap partition \"{}\"",
                s.name
            )));
        }
    }
    // A default partition must not hold rows the new one would.
    if bound != PartBound::Default
        && let Some(default) = siblings
            .iter()
            .find(|s| matches!(s.partition_of, Some((_, PartBound::Default))))
    {
        let ctx = Ctx::new(&*txn, reg, &[]);
        for r in crate::exec::scan(default, &crate::plan::Access::Full, &ctx, None)? {
            let (_, row) = r?;
            let key: Vec<Value> = spec.columns.iter().map(|&c| row[c].clone()).collect();
            if crate::partition::contains(&bound, &key) {
                return Err(Error::check_violation(format!(
                    "updated partition constraint for default partition \"{}\" would be violated by some row",
                    default.name
                )));
            }
        }
    }
    Ok(bound)
}

/// A partition made for rows as they arrive (§M17 TS4): `create_partition`'s,
/// owned by `owner` (the partitioned table's), not by the role writing.
pub(crate) fn create_partition_of(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    parent: &str,
    bound: &crate::ast::PartitionBoundSpec,
    owner: Option<String>,
) -> Result<()> {
    create_partition(txn, reg, name, parent, bound, &[])?;
    let mut t = catalog::table(&*txn, name)?;
    let owner = owner.unwrap_or_else(|| crate::access::current().user.clone());
    t.owner = Some(owner.clone());
    catalog::update_table(txn, &t)?;
    crate::privileges::on_create_table(txn, name, &owner)
}

/// `CREATE TABLE name PARTITION OF parent bound WITH (options)`: a table of
/// the parent's definition — columns, keys, checks, indexes, foreign keys —
/// holding the parent's rows in `bound`.
fn create_partition(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    parent_name: &str,
    bound: &crate::ast::PartitionBoundSpec,
    options: &[(String, String)],
) -> Result<()> {
    let parent = catalog::table(&*txn, parent_name)?;
    if parent.every.is_some() && matches!(bound, crate::ast::PartitionBoundSpec::Default) {
        return Err(Error::feature(format!(
            "\"{parent_name}\" makes its partitions EVERY a width: a default partition would \
             take their rows"
        )));
    }
    let bound = new_bound(txn, reg, &parent, name, bound)?;
    // The parent's engine unless the partition's `WITH` names one; row
    // storage unless it names another.
    let opts = TableOptions {
        storage: crate::storage::ROW.to_string(),
        engine: parent.engine,
    }
    .with(options)?;
    let mut child = parent.clone();
    child.id = 0;
    child.name = name.to_string();
    // (Its own key: `<name>_pkey`, as its indexes have names of their own.)
    child.primary_key_name = None;
    for ix in &mut child.indexes {
        ix.name = beside(name, &format!("{}_{}", plain(&ix.name), plain(name)));
    }
    child.referenced_by = Vec::new();
    let fks = std::mem::take(&mut child.foreign_keys);
    child.owner = Some(crate::access::current().user.clone());
    child.comment = None;
    child.storage = opts.storage;
    child.engine = opts.engine;
    child.columnar = Vec::new();
    child.copy = crate::column_store::CopyState::Ready;
    child.partition_by = None;
    child.partition_of = Some((parent.name.clone(), bound));
    child.storage_policy = None;
    let mut child = catalog::create_table(txn, child)?;
    for fk in fks {
        crate::fk::attach(txn, &mut child, fk)?;
    }
    Ok(())
}

/// A query's columns as a new table's (`CREATE TABLE … AS`, a
/// materialized view): their names (or those given) and types.
pub(crate) fn query_columns(
    txn: &dyn KvTxn,
    reg: &Registry,
    query: &crate::ast::Query,
    columns: &[String],
) -> Result<Vec<crate::ast::ColumnSpec>> {
    let cols = Binder::new(txn, reg).checked().query(query)?.scope.cols;
    if columns.len() > cols.len() {
        return Err(Error::syntax("too many column names were specified"));
    }
    // A record is a query's value, not a column's.
    if let Some((i, c)) = cols
        .iter()
        .enumerate()
        .find(|(_, c)| c.ty == Some(DataType::Record))
    {
        return Err(Error::invalid_table_definition(format!(
            "column \"{}\" has pseudo-type record",
            columns.get(i).unwrap_or(&c.name)
        )));
    }
    let specs: Vec<_> = cols
        .into_iter()
        .enumerate()
        .map(|(i, c)| crate::ast::ColumnSpec {
            name: columns.get(i).cloned().unwrap_or(c.name),
            ty: crate::ast::SqlType::builtin(c.ty.unwrap_or(DataType::Text)),
            max_len: None,
            numeric: None,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            checks: Vec::new(),
            primary_key_name: None,
            unique_name: None,
            references: None,
            generated: None,
            auto: None,
        })
        .collect();
    Ok(specs)
}

/// A value as a literal of SQL (a text quoted, as `FORGET` looks for it
/// in the audit log).
fn literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        other => format!("'{}'", other.render().replace('\'', "''")),
    }
}

/// A new table's `WITH (storage = …, engine = …)`.
#[derive(Clone, Debug)]
pub(crate) struct TableOptions {
    /// How its rows are stored ([`crate::storage`]).
    pub storage: String,
    /// The engine holding its keys (PLAN.md §M14.28 L3).
    pub engine: catalog::TableEngine,
}

impl TableOptions {
    /// Without a `WITH`: row storage, the engine `default_table_engine`
    /// names (the B+tree unless set).
    pub(crate) fn defaults() -> Result<Self> {
        let engine = match crate::expr::setting("default_table_engine") {
            Some(name) => catalog::TableEngine::named(&name)?,
            None => catalog::TableEngine::default(),
        };
        Ok(Self {
            storage: crate::storage::ROW.to_string(),
            engine,
        })
    }

    /// These with `WITH (options)` over them.
    pub(crate) fn with(mut self, options: &[(String, String)]) -> Result<Self> {
        for (key, value) in options {
            match key.as_str() {
                "storage" => {
                    crate::storage::named(value)?;
                    self.storage = value.clone();
                }
                "engine" => self.engine = catalog::TableEngine::named(value)?,
                _ => {
                    return Err(Error::invalid_parameter(format!(
                        "unrecognized parameter \"{key}\""
                    )));
                }
            }
        }
        Ok(self)
    }
}

pub(crate) fn create_table(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    specs: &[crate::ast::ColumnSpec],
    constraints: &[TableConstraint],
    opts: &TableOptions,
    partition_by: Option<&(String, Vec<String>)>,
) -> Result<()> {
    let mut columns = Vec::new();
    let mut checks = Vec::new();
    let mut pk: Vec<usize> = Vec::new();
    let mut pk_name: Option<String> = None;
    let mut uniques: Vec<(String, Vec<usize>)> = Vec::new();
    // `serial` and identity columns: their sequences, made once the
    // table is there.
    let mut specs = specs.to_vec();
    let mut autos = Vec::new();
    for (i, s) in specs.iter_mut().enumerate() {
        if columns.iter().any(|c: &Column| c.name == s.name) {
            return Err(Error::duplicate_column(format!(
                "column \"{}\" specified more than once",
                s.name
            )));
        }
        let domain = crate::usertypes::settle(&*txn, &mut s.ty, &mut s.max_len, &mut s.numeric)?;
        let ty = crate::binder::column_type_with(&*txn, reg, &s.ty, s.max_len)?;
        let auto = crate::sequences::prepare_auto(&*txn, name, s, ty)?;
        if let Some(a) = &auto {
            autos.push((i, ty, a.clone()));
        }
        columns.push(Column {
            name: s.name.clone(),
            ty,
            domain,
            nullable: !s.not_null,
            default: s.default.clone(),
            max_len: s.max_len,
            numeric: s.numeric,
            comment: None,
            generated: s.generated.clone(),
            identity: auto.filter(|_| matches!(s.auto, Some(crate::ast::Auto::Identity { .. }))),
            number: 0,
        });
        if s.primary_key {
            if !pk.is_empty() {
                return Err(Error::syntax(format!(
                    "multiple primary keys for table \"{name}\" are not allowed"
                )));
            }
            pk = vec![i];
            pk_name.clone_from(&s.primary_key_name);
        }
        if s.unique {
            let n = s.unique_name.clone();
            uniques.push((
                n.unwrap_or_else(|| format!("{name}_{}_key", s.name)),
                vec![i],
            ));
        }
        for (given, c) in &s.checks {
            let n = check_name(&checks, given, format!("{}_{}_check", plain(name), s.name));
            checks.push((n, c.clone()));
        }
    }
    let find = |c: &String| -> Result<usize> {
        columns.iter().position(|x| &x.name == c).ok_or_else(|| {
            Error::undefined_column(format!("column \"{c}\" named in key does not exist"))
        })
    };
    for c in constraints {
        match c {
            TableConstraint::PrimaryKey(n, cols) => {
                if !pk.is_empty() {
                    return Err(Error::syntax(format!(
                        "multiple primary keys for table \"{name}\" are not allowed"
                    )));
                }
                pk = cols.iter().map(find).collect::<Result<_>>()?;
                pk_name.clone_from(n);
            }
            TableConstraint::Unique(n, cols) => {
                let idx: Vec<usize> = cols.iter().map(find).collect::<Result<_>>()?;
                let n = n
                    .clone()
                    .unwrap_or_else(|| format!("{name}_{}_key", cols.join("_")));
                uniques.push((n, idx));
            }
            TableConstraint::ForeignKey { .. } => {} // after the table is built
            // (`NOT VALID` of a table without rows: valid.)
            TableConstraint::Check(n, text, _) => {
                checks.push((
                    n.clone()
                        .unwrap_or_else(|| format!("{}_check{}", plain(name), checks.len() + 1)),
                    text.clone(),
                ));
            }
        }
    }
    // (Its usual name given: as if none was.)
    let pk_name = pk_name.filter(|n| *n != format!("{name}_pkey"));
    if let Some(n) = &pk_name {
        if uniques.iter().any(|u| u.0 == *n) || checks.iter().any(|c| c.0 == *n) {
            return Err(Error::duplicate_object(format!(
                "constraint \"{n}\" for relation \"{name}\" already exists"
            )));
        }
        catalog::key_name_free(&*txn, n)?;
    }
    require_keys(&columns, &pk, true, "a primary key")?;
    for (_, cols) in &uniques {
        require_keys(&columns, cols, true, "UNIQUE")?;
    }
    for &p in &pk {
        columns[p].nullable = false;
    }
    let mut table = Table {
        id: 0,
        name: name.to_string(),
        next_column: 0,
        sync_conflict: None,
        synced: false,
        every: None,
        retention: None,
        materialized: None,
        aggregates: Vec::new(),
        columns,
        primary_key: pk,
        primary_key_name: pk_name,
        indexes: Vec::new(),
        checks,
        unchecked: Vec::new(),
        next_index_id: 1,
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        owner: Some(crate::access::current().user.clone()),
        row_security: false,
        force_row_security: false,
        comment: None,
        storage: opts.storage.clone(),
        columnar: Vec::new(),
        copy: crate::column_store::CopyState::Ready,
        partition_by: None,
        partition_of: None,
        storage_policy: None,
        statistics: Vec::new(),
        chunks: None,
        expiry: None,
        subject: Vec::new(),
        converting: None,
        building: Vec::new(),
        dropped: Vec::new(),
        validating: Vec::new(),
        missing: Vec::new(),
        gone: Vec::new(),
        memory: None,
        collection: false,
        stream: None,
        changefeeds: Vec::new(),
        queue: None,
        engine: opts.engine,
        relative_directory: true,
    };
    if let Some((kind, names)) = partition_by {
        table.partition_by = Some(partition_spec(&table, &uniques, kind, names)?);
    }
    for (n, cols) in uniques {
        if catalog::index_name_taken(&*txn, &n)? {
            return Err(Error::duplicate_table(format!(
                "relation \"{n}\" already exists"
            )));
        }
        table
            .indexes
            .push(Index::constraint(table.next_index_id, n, cols));
        table.next_index_id += 1;
    }
    // Defaults and checks must bind now, not at the first insert.
    let w = dml::Writer::new(&*txn, reg, table.clone())?;
    let ctx = Ctx::new(&*txn, reg, &[]);
    for (i, c) in table.columns.iter().enumerate() {
        if c.default.is_some() {
            w.check_default(i, &ctx)?;
        }
    }
    for (_, text) in &table.checks {
        let _ = Binder::new(&*txn, reg).condition(&parse_expr(text)?, &dml::table_scope(&table))?;
    }
    crate::embedding::settle(&*txn, &mut table)?;
    dml::check_generated(&*txn, reg, &table)?;
    let _ = Scope::default();
    // Foreign keys: from columns, then table constraints.
    let mut fks = Vec::new();
    for s in &specs {
        if let Some((n, r)) = &s.references {
            fks.push((n.clone(), vec![s.name.clone()], r.clone()));
        }
    }
    for c in constraints {
        if let TableConstraint::ForeignKey {
            name,
            columns,
            references,
        } = c
        {
            fks.push((name.clone(), columns.clone(), references.clone()));
        }
    }
    let mut built = Vec::new();
    for (n, cols, r) in &fks {
        let fk = crate::fk::build(&*txn, &table, n.as_deref(), cols, r)?;
        // Later names must not collide with this one.
        table.foreign_keys.push(fk.clone());
        built.push(fk);
    }
    table.foreign_keys.clear();
    // Self-references are recorded on the new table, others on the
    // referenced tables (which exist).
    catalog::note_stored_types(txn, &table.columns)?;
    let mut table = catalog::create_table(txn, table)?;
    for fk in built {
        crate::fk::attach(txn, &mut table, fk)?;
    }
    catalog::update_table(txn, &table)?;
    for (i, ty, identity) in autos {
        let s = &specs[i];
        if let Some(auto) = &s.auto {
            crate::sequences::make_auto(txn, name, &s.name, auto, ty, &identity)?;
        }
    }
    Ok(())
}

/// `ALTER TABLE … ADD CONSTRAINT`.
/// The indexes that use ordering `name` of type `type_name`: (table,
/// index position).
fn ordering_users(txn: &dyn KvTxn, type_name: &str, name: &str) -> Result<Vec<(Table, usize)>> {
    let mut out = Vec::new();
    for t in catalog::tables(txn)? {
        for (i, ix) in t.indexes.iter().enumerate() {
            let uses = ix.columns.iter().zip(&ix.orderings).any(|(&c, o)| {
                o.as_deref() == Some(name)
                    && crate::builtin::type_of(t.columns[c].ty).name() == type_name
            });
            if uses {
                out.push((t.clone(), i));
            }
        }
    }
    Ok(out)
}

/// Rebuilds index `i` of `t`: its entries again, from the rows.
fn rebuild_index(txn: &mut dyn KvTxn, reg: &Registry, t: &Table, i: usize) -> Result<()> {
    let prefix = t.index_prefix(t.indexes[i].id);
    catalog::delete_range(txn, &prefix, nucleus_kv::prefix_end(&prefix).as_deref())?;
    dml::backfill_index(txn, reg, t, i)
}

/// `ALTER TYPE`: teaching a type an ordering, redefining one (rebuilding
/// the indexes that use it), or dropping one (refused while used, unless
/// `CASCADE`, which drops those indexes).
fn alter_type(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    type_name: &str,
    action: &crate::ast::TypeAction,
) -> Result<()> {
    use crate::catalog::TaughtOrdering;
    match action {
        crate::ast::TypeAction::AddValue {
            label,
            if_not_exists,
            place,
        } => return crate::enums::add_value(txn, type_name, label, *if_not_exists, place),
        crate::ast::TypeAction::RenameValue { from, to } => {
            return crate::enums::rename_value(txn, type_name, from, to);
        }
        crate::ast::TypeAction::Attributes(changes) => {
            let what = format!("alter type {}", schemas::shown(type_name));
            return keeping_views(txn, reg, &what, |txn| {
                changes
                    .iter()
                    .try_for_each(|c| crate::composites::alter(txn, reg, type_name, c))
            });
        }
        crate::ast::TypeAction::Rename(to) => {
            let what = format!("rename type {}", schemas::shown(type_name));
            return keeping_views(txn, reg, &what, |txn| {
                crate::usertypes::rename_type(txn, reg, type_name, to)
            });
        }
        crate::ast::TypeAction::Owner(to) => {
            return crate::usertypes::set_owner(txn, type_name, to);
        }
        _ => {}
    }
    let ty = reg
        .type_named(type_name)
        .ok_or_else(|| Error::undefined_object(format!("type \"{type_name}\" does not exist")))?;
    let tname = crate::builtin::type_of(ty).name().to_string();
    let builtin_name = |n: &str| {
        ty == DataType::Text && crate::binder::BYTE_ORDER.contains(&n.to_lowercase().as_str())
    };
    match action {
        crate::ast::TypeAction::AddOrdering { name, mapping } => {
            if builtin_name(name) || catalog::get_ordering(&*txn, &tname, name)?.is_some() {
                return Err(Error::duplicate_object(format!(
                    "type {tname} already has an ordering {name}"
                )));
            }
            Binder::new(&*txn, reg).bind_mapping(ty, mapping)?;
            catalog::put_ordering(
                txn,
                &TaughtOrdering {
                    type_name: tname,
                    name: name.clone(),
                    mapping: mapping.clone(),
                },
            )?;
        }
        crate::ast::TypeAction::AlterOrdering { name, mapping } => {
            if catalog::get_ordering(&*txn, &tname, name)?.is_none() {
                return Err(Error::undefined_object(format!(
                    "type {tname} has no ordering {name}"
                )));
            }
            Binder::new(&*txn, reg).bind_mapping(ty, mapping)?;
            catalog::put_ordering(
                txn,
                &TaughtOrdering {
                    type_name: tname.clone(),
                    name: name.clone(),
                    mapping: mapping.clone(),
                },
            )?;
            for (t, i) in ordering_users(&*txn, &tname, name)? {
                rebuild_index(txn, reg, &t, i)?;
            }
        }
        crate::ast::TypeAction::DropOrdering {
            name,
            if_exists,
            cascade,
        } => {
            if catalog::get_ordering(&*txn, &tname, name)?.is_none() {
                if *if_exists {
                    return Ok(());
                }
                return Err(Error::undefined_object(format!(
                    "type {tname} has no ordering {name}"
                )));
            }
            let users = ordering_users(&*txn, &tname, name)?;
            if let Some((t, i)) = users.first()
                && !*cascade
            {
                return Err(Error::dependent_objects(format!(
                    "cannot drop ordering {name} of type {tname} because index {} on table {} uses it (DROP … CASCADE drops it too)",
                    t.indexes[*i].name, t.name
                )));
            }
            for (t, i) in users {
                let id = t.indexes[i].id;
                // Read afresh: an earlier drop may have changed the table.
                let mut t = catalog::table(&*txn, &t.name)?;
                let prefix = t.index_prefix(id);
                catalog::delete_range(txn, &prefix, nucleus_kv::prefix_end(&prefix).as_deref())?;
                t.indexes.retain(|ix| ix.id != id);
                catalog::update_table(txn, &t)?;
            }
            catalog::delete_ordering(txn, &tname, name)?;
        }
        crate::ast::TypeAction::AddOperator {
            symbol,
            left,
            right,
            function,
        } => {
            let (l, r) = (
                crate::binder::column_type(&*txn, reg, left)?,
                crate::binder::column_type(&*txn, reg, right)?,
            );
            if l != ty && r != ty {
                return Err(Error::invalid_parameter(format!(
                    "an operator taught to {tname} takes a {tname}"
                )));
            }
            let (ln, rn) = (type_name_of(l), type_name_of(r));
            let taken = reg.operator(symbol, l, r).is_some()
                || (l == r
                    && crate::builtin::type_of(l)
                        .distance()
                        .is_some_and(|d| d.operator() == symbol))
                || catalog::get_operator(&*txn, symbol, &ln, &rn)?.is_some();
            if taken {
                return Err(Error::duplicate_object(format!(
                    "operator {symbol} ({ln}, {rn}) already exists"
                )));
            }
            check_function(reg, function, &[l, r])?;
            catalog::put_operator(
                txn,
                &catalog::TaughtOperator {
                    symbol: symbol.clone(),
                    left: ln,
                    right: rn,
                    function: function.clone(),
                },
            )?;
        }
        crate::ast::TypeAction::DropOperator {
            symbol,
            left,
            right,
            if_exists,
        } => {
            let (ln, rn) = (
                type_name_of(crate::binder::column_type(&*txn, reg, left)?),
                type_name_of(crate::binder::column_type(&*txn, reg, right)?),
            );
            if catalog::get_operator(&*txn, symbol, &ln, &rn)?.is_none() {
                if *if_exists {
                    return Ok(());
                }
                return Err(Error::undefined_function(format!(
                    "operator {symbol} ({ln}, {rn}) was not taught"
                )));
            }
            catalog::delete_operator(txn, symbol, &ln, &rn)?;
        }
        crate::ast::TypeAction::AddCast {
            to,
            function,
            context,
        } => {
            let target = crate::binder::column_type(&*txn, reg, to)?;
            let tn = type_name_of(target);
            if target == ty
                || !(matches!(ty, DataType::Ext(_)) || matches!(target, DataType::Ext(_)))
            {
                return Err(Error::invalid_parameter(format!(
                    "casts between built-in types are fixed; {tname} to {tn} cannot be taught"
                )));
            }
            if catalog::get_cast(&*txn, &tname, &tn)?.is_some() {
                return Err(Error::duplicate_object(format!(
                    "cast from {tname} to {tn} already exists"
                )));
            }
            check_function(reg, function, &[ty])?;
            catalog::put_cast(
                txn,
                &catalog::TaughtCast {
                    from: tname,
                    to: tn,
                    function: function.clone(),
                    context: match context {
                        2 => catalog::CastContext::Implicit,
                        1 => catalog::CastContext::Assignment,
                        _ => catalog::CastContext::Explicit,
                    },
                },
            )?;
        }
        crate::ast::TypeAction::AddValue { .. }
        | crate::ast::TypeAction::RenameValue { .. }
        | crate::ast::TypeAction::Attributes(_)
        | crate::ast::TypeAction::Rename(_)
        | crate::ast::TypeAction::Owner(_) => {
            unreachable!("handled above")
        }
        crate::ast::TypeAction::Upgrade => {
            let DataType::Ext(t) = ty else {
                return Err(Error::invalid_parameter(format!(
                    "{tname} is built in: its encoding is the build's"
                )));
            };
            catalog::upgrade_type(txn, reg, t)?;
        }
        crate::ast::TypeAction::DropCast { to, if_exists } => {
            let tn = type_name_of(crate::binder::column_type(&*txn, reg, to)?);
            if catalog::get_cast(&*txn, &tname, &tn)?.is_none() {
                if *if_exists {
                    return Ok(());
                }
                return Err(Error::undefined_object(format!(
                    "cast from {tname} to {tn} was not taught"
                )));
            }
            catalog::delete_cast(txn, &tname, &tn)?;
        }
    }
    Ok(())
}

/// `ALTER TABLE t ALTER COLUMN c TYPE ty [USING expr]`: every value
/// converted — by `expr` (over the row), else by a taught assignment or
/// implicit cast, else a built-in assignment cast — and every row, key and
/// index entry rewritten, the table's checks and keys holding afterwards.
/// One transaction: readers see the old column until it commits.
#[allow(clippy::too_many_arguments)]
/// `ALTER COLUMN … TYPE`, to a domain or from one too: the change of the
/// base type, then the values held to the new domain.
fn alter_column_type(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    column: &str,
    ty: &crate::ast::SqlType,
    typmod: &crate::ast::TypeMod,
    using: Option<&crate::ast::Expr>,
) -> Result<()> {
    let (mut ty, mut m) = (ty.clone(), *typmod);
    let domain = crate::usertypes::settle(&*txn, &mut ty, &mut m.max_len, &mut m.numeric)?;
    let mut t = catalog::table(&*txn, table)?;
    let of_domain = t.column(column).filter(|&c| t.columns[c].domain.is_some());
    if let Some(c) = of_domain {
        t.columns[c].domain = None;
        catalog::update_table(txn, &t)?;
    }
    alter_base_type(txn, reg, table, column, &ty, &m, using)?;
    if domain.is_some() {
        let mut t = catalog::table(&*txn, table)?;
        let c = t.column(column).expect("its type changed");
        t.columns[c].domain = domain;
        crate::usertypes::check_column(&*txn, reg, &t, c)?;
        catalog::update_table(txn, &t)?;
    }
    Ok(())
}

fn alter_base_type(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    column: &str,
    ty: &crate::ast::SqlType,
    typmod: &crate::ast::TypeMod,
    using: Option<&crate::ast::Expr>,
) -> Result<()> {
    let old = catalog::table(&*txn, table)?;
    let c = old.column(column).ok_or_else(|| {
        Error::undefined_column(format!(
            "column \"{column}\" of relation \"{table}\" does not exist"
        ))
    })?;
    if let Some(v) = crate::views::dependents(&*txn, table, Some(column))?.first() {
        return Err(Error::feature(format!(
            "cannot alter type of a column used by a view or rule: view {} depends on column \"{column}\"",
            v.name
        ))
        .with_hint("Drop the view, change the type, and make the view again."));
    }
    if let Some(r) = crate::routine_uses::of_relation(&*txn, table, Some(column))?.first() {
        return Err(Error::feature(format!(
            "cannot alter type of a column used by a function or procedure: {} {} depends on \
             column \"{column}\"",
            r.kind.word(),
            r.signature()
        ))
        .with_hint("Drop it, change the type, and make it again."));
    }
    let in_fk = old.foreign_keys.iter().any(|fk| fk.columns.contains(&c))
        || old.referenced_by.iter().any(|(child, name)| {
            catalog::table(&*txn, child).is_ok_and(|ct| {
                ct.foreign_keys
                    .iter()
                    .any(|fk| &fk.name == name && fk.ref_columns.contains(&c))
            })
        });
    if in_fk {
        return Err(Error::feature(format!(
            "changing the type of column \"{column}\", which a foreign key uses, is not supported yet"
        )));
    }
    // A chunk table's columns are its documents'; a chunked text stays
    // text.
    let chunked = old.referenced_by.iter().any(|(child, name)| {
        catalog::table(&*txn, child).is_ok_and(|ct| {
            ct.chunks
                .as_ref()
                .is_some_and(|s| s.fk == *name && s.column == c)
        })
    });
    if chunked || crate::chunk_tables::derives(&old, c) {
        return Err(Error::feature(format!(
            "changing the type of column \"{column}\", which a chunk table derives or chunks, is not supported"
        )));
    }
    if old.columns[c].generated.is_some() {
        return Err(Error::feature(format!(
            "changing the type of generated column \"{column}\" is not supported: drop and add it"
        )));
    }
    if old.converting.is_some() {
        return Err(Error::object_in_use(format!(
            "a column of \"{table}\" is having its type changed; wait for it to finish"
        )));
    }
    let to = crate::binder::column_type(&*txn, reg, ty)?;
    crate::binder::check_modifier(to, typmod.max_len)?;
    // Values kept as they are: no row rewritten (issue #18).
    let fit = crate::validating::fit(&old.columns[c], to, typmod.max_len, typmod.numeric);
    if using.is_none()
        && fit != crate::validating::Fit::Rewrite
        && crate::validating::in_place(&old, c)
    {
        return type_in_place(txn, reg, old, c, to, typmod, fit);
    }
    if let Some(v) = old.validating.first() {
        return Err(Error::object_in_use(format!(
            "{} of \"{table}\" is being checked; wait for it to finish",
            v.what(&old)
        )));
    }
    dml::rows_are_premise(&*txn, &old)?;
    let conversion = crate::retype::conversion_expr(&*txn, reg, &old, c, to, using)?;
    let mut new = old.clone();
    new.columns[c].ty = to;
    new.columns[c].max_len = typmod.max_len;
    new.columns[c].numeric = typmod.numeric;
    if new.primary_key.contains(&c) {
        require_keys(&new.columns, &[c], true, "a primary key")?;
    }
    // A registered method's index defined again against the new type.
    let shape = new.clone();
    for ix in &mut new.indexes {
        if !ix.uses(c) {
            continue;
        }
        if let Some(m) = crate::index_method::of(ix)? {
            m.define(&shape, ix)?;
        } else if ix.has_texts() {
            // Its expressions bound again against the new type.
            bind_index_exprs(&*txn, reg, &shape, ix)?;
            let plain: Vec<usize> = (0..ix.columns.len())
                .filter(|&k| {
                    ix.exprs[k].is_none() && ix.orderings[k].is_none() && ix.columns[k] == c
                })
                .map(|k| ix.columns[k])
                .collect();
            require_keys(&new.columns, &plain, ix.unique, "an index")?;
        } else if !ix.mapped() {
            require_keys(&new.columns, &[c], ix.unique, "an index")?;
        }
    }
    // Convert every row (against the old definition), then check it
    // against the new one.
    let w = dml::Writer::new(&*txn, reg, new.clone())?;
    let rows = {
        let ctx = Ctx::new(&*txn, reg, &[]);
        // Stashed: past work_mem in scratch space.
        let mut rows = crate::spill::Stash::new();
        for r in exec::matching(&old, &crate::plan::Access::Full, None, &ctx)? {
            let (key, mut row) = r?;
            let v = conversion.eval(&crate::expr::Env {
                row: &row,
                outer: None,
                ctx: &ctx,
            })?;
            row[c] = dml::assign(ctx.txn, v, &new, c)?;
            w.complete(&mut row, &ctx)?;
            rows.push(exec::keyed(key, row))?;
        }
        rows.seal()?
    };
    {
        let ctx = Ctx::new(&*txn, reg, &[]);
        if new.columns[c].default.is_some() {
            w.check_default(c, &ctx)?;
        }
    }
    // Every row written again whole (a partitioned table's are its
    // partitions').
    if new.partition_by.is_none() {
        new.compact();
    }
    dml::replace_rows(txn, reg, &new, rows)?;
    // Embedding columns: their texts and keys may have changed with the
    // type — every row's vector made again (a text unchanged is the
    // models' cache's).
    let embedded: Vec<usize> = crate::embedding::columns_of(&new).collect();
    if !embedded.is_empty() {
        crate::embedding::forget_table(txn, new.id)?;
        for e in embedded {
            crate::embedding::enqueue_all(txn, reg, &new, e)?;
            if crate::embedding::moving(&new, e) {
                crate::embedding::enqueue_all(txn, reg, &new, e | crate::embedding::NEXT)?;
            }
        }
    }
    txn.delete(&catalog::stats_key(&new))?; // the old type's statistics
    catalog::delete_stats_sample(txn, &new)?;
    catalog::note_stored_types(txn, &new.columns)?;
    catalog::update_table(txn, &new)
}

/// `ALTER COLUMN … TYPE` of column `c` of `old` to a type that keeps its
/// values (`crate::validating`): the catalog changed alone; a narrower
/// type's rows checked first, a premise of the commit.  A change being
/// validated online is finished so when it is this one.
fn type_in_place(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    old: Table,
    c: usize,
    to: DataType,
    typmod: &crate::ast::TypeMod,
    fit: crate::validating::Fit,
) -> Result<()> {
    use crate::validating::Fit;
    let col = crate::validating::retyped(&old.columns[c], to, typmod.max_len, typmod.numeric);
    let v = crate::catalog::Validating::Type {
        column: c,
        ty: to,
        max_len: typmod.max_len,
        numeric: typmod.numeric,
    };
    crate::validating::same_as_pending(&old, &v)?;
    if fit == Fit::Same {
        return Ok(());
    }
    if fit == Fit::Narrower {
        dml::rows_are_premise(&*txn, &old)?;
        crate::validating::check_rows(&*txn, reg, &old, c, &col)?;
    }
    if col.default.is_some() {
        let mut new = old.clone();
        new.columns[c] = col.clone();
        let w = dml::Writer::new(&*txn, reg, new)?;
        w.check_default(c, &Ctx::new(&*txn, reg, &[]))?;
    }
    crate::validating::give_type(txn, old, c, col)
}

/// `NOTIFICATIONS`' columns.
fn notification_columns() -> Vec<OutColumn> {
    columns_of(
        [
            ("channel", DataType::Text),
            ("payload", DataType::Text),
            ("session_id", DataType::BigInt),
        ]
        .map(|(n, t)| (n.to_string(), Some(t))),
    )
}

/// `DESCRIBE`'s columns.
fn describe_columns() -> Vec<OutColumn> {
    let mut c = columns_of(
        [
            ("kind", DataType::Text),
            ("position", DataType::BigInt),
            ("name", DataType::Text),
            ("type", DataType::Text),
            ("nullable", DataType::Bool),
        ]
        .map(|(n, t)| (n.to_string(), Some(t))),
    );
    for (i, c) in c.iter_mut().enumerate() {
        c.not_null = i != 2 && i != 3;
    }
    c
}

/// A type as `nc_catalog.columns` writes it, without a length or a
/// precision (a parameter or a result has none).
fn describe_type(t: DataType) -> String {
    match t {
        DataType::Array(e) => format!("{}[]", describe_type(*e)),
        DataType::Char => "char".into(),
        DataType::Timestamp => "timestamp".into(),
        DataType::TimestampTz => "timestamptz".into(),
        t => t.name().into(),
    }
}

fn type_name_of(t: DataType) -> String {
    crate::builtin::type_of(t).name().to_string()
}

/// Refuses a function the registry lacks, or that does not take
/// arguments of these types.
fn check_function(reg: &Registry, name: &str, args: &[DataType]) -> Result<()> {
    let f = reg
        .function(name)
        .ok_or_else(|| Error::undefined_function(format!("function {name} does not exist")))?;
    if !f.arity().contains(&args.len()) {
        return Err(Error::undefined_function(format!(
            "function {name} does not take {} arguments",
            args.len()
        )));
    }
    let info: Vec<crate::ext::ArgInfo> = args
        .iter()
        .map(|t| crate::ext::ArgInfo {
            ty: Some(*t),
            text_literal: false,
        })
        .collect();
    f.resolve(&info).map(|_| ())
}

/// Refuses key columns whose types have no key encoding (and, for a
/// primary key or `UNIQUE`, no equality).
/// An index expression's part's name in an index's made-up name, as
/// PostgreSQL's: the function it calls, or `expr`.
fn expr_part_name(sql: &str) -> String {
    let head: String = sql
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if !head.is_empty() && sql[head.len()..].trim_start().starts_with('(') {
        head.to_lowercase()
    } else {
        "expr".into()
    }
}

/// Binds index `ix`'s expression parts over `t` (PLAN.md §M14.15 J4):
/// each immutable, of a type keys encode (and compare, for a unique
/// index); its type, the columns it reads and its first column recorded.
/// A partial index's predicate too: the columns it reads.
pub(crate) fn bind_index_exprs(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &Table,
    ix: &mut Index,
) -> Result<()> {
    use crate::binder::{Need, require};
    let mut binder = Binder::new(txn, reg);
    if let Some(p) = &mut ix.predicate {
        let x = dml::bind_index_predicate(&mut binder, t, &p.sql)?;
        p.uses = x.columns().into_iter().collect();
        p.uses.sort_unstable();
        p.uses.dedup();
    }
    let mut multi = 0;
    for (k, e) in ix.exprs.iter_mut().enumerate() {
        let Some(e) = e else { continue };
        let (x, ty) = dml::bind_index_expr(&mut binder, t, &e.sql)?;
        // A multi-valued part (PLAN.md §M15 D5): one an index, which
        // cannot be unique (a row's own values would be its duplicates).
        if crate::multikey::of(&x).is_some() {
            multi += 1;
            if ix.unique {
                return Err(Error::feature("a multi-valued index part cannot be UNIQUE"));
            }
            if multi > 1 {
                return Err(Error::feature("an index has one multi-valued part at most"));
            }
        }
        let needs: &[Need] = if ix.unique {
            &[Need::KeyEncoding, Need::Equality]
        } else {
            &[Need::KeyEncoding]
        };
        require(ty, needs, "an index expression")?;
        let Some(ty) = ty else {
            return Err(Error::invalid_object_definition(format!(
                "an index expression must have a type; {} has none",
                e.sql
            )));
        };
        let mut uses = x.columns();
        uses.sort_unstable();
        uses.dedup();
        e.ty = ty;
        ix.columns[k] = uses[0];
        e.uses = uses;
    }
    Ok(())
}

pub(crate) fn require_keys(
    columns: &[Column],
    cols: &[usize],
    unique: bool,
    what: &str,
) -> Result<()> {
    use crate::binder::{Need, require};
    let needs: &[Need] = if unique {
        &[Need::KeyEncoding, Need::Equality]
    } else {
        &[Need::KeyEncoding]
    };
    for &c in cols {
        require(Some(columns[c].ty), needs, what)?;
    }
    Ok(())
}

fn add_constraint(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    table: &str,
    c: &TableConstraint,
) -> Result<()> {
    let mut t = catalog::table(&*txn, table)?;
    // (`NOT VALID` claims nothing of the rows there.)
    let not_valid = matches!(
        c,
        TableConstraint::Check(_, _, true)
            | TableConstraint::ForeignKey {
                references: crate::ast::References {
                    not_valid: true,
                    ..
                },
                ..
            }
    );
    if !not_valid {
        dml::rows_are_premise(&*txn, &t)?;
    }
    match c {
        TableConstraint::ForeignKey {
            name,
            columns,
            references,
        } => {
            let mut fk = crate::fk::build(&*txn, &t, name.as_deref(), columns, references)?;
            fk.validated = !not_valid;
            if !not_valid {
                crate::fk::validate_existing(&*txn, reg, &t, &fk)?;
            }
            crate::fk::attach(txn, &mut t, fk)?;
        }
        TableConstraint::Check(name, text, _) => {
            let name = crate::validating::check_name(&t, name.as_deref());
            // Being checked online (its statement cut short): checked
            // here, the record cleared.
            let pending = crate::catalog::Validating::Check {
                name: name.clone(),
                text: text.clone(),
            };
            if crate::validating::same_as_pending(&t, &pending)? {
                t.validating.clear();
            }
            if t.checks.iter().any(|(n, _)| *n == name) {
                return Err(Error::duplicate_object(format!(
                    "constraint \"{name}\" for relation \"{table}\" already exists"
                )));
            }
            if not_valid {
                // (It must bind, all the same.)
                Binder::new(&*txn, reg).condition(&parse_expr(text)?, &dml::table_scope(&t))?;
                t.unchecked.push(name.clone());
            } else {
                crate::fk::check_holds(&*txn, reg, &t, &name, text)?;
            }
            t.checks.push((name, text.clone()));
        }
        TableConstraint::Unique(name, cols) => {
            let name = name
                .clone()
                .unwrap_or_else(|| format!("{table}_{}_key", cols.join("_")));
            if catalog::index_name_taken(&*txn, &name)? {
                return Err(Error::duplicate_table(format!(
                    "relation \"{name}\" already exists"
                )));
            }
            let columns = cols
                .iter()
                .map(|c| {
                    t.column(c).ok_or_else(|| {
                        Error::undefined_column(format!(
                            "column \"{c}\" named in key does not exist"
                        ))
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            require_keys(&t.columns, &columns, true, "UNIQUE")?;
            t.indexes
                .push(Index::constraint(t.next_index_id, name, columns));
            t.next_index_id += 1;
            dml::backfill_index(txn, reg, &t, t.indexes.len() - 1)?;
        }
        TableConstraint::PrimaryKey(..) => {
            return Err(Error::feature(
                "ALTER TABLE … ADD PRIMARY KEY is not supported",
            ));
        }
    }
    catalog::update_table(txn, &t)
}

/// A check's name: the one `given`, or `usual`, numbered if one of `checks`
/// has it already.
fn check_name(checks: &[(String, String)], given: &Option<String>, usual: String) -> String {
    if let Some(n) = given {
        return n.clone();
    }
    let free = |n: &String| checks.iter().all(|c| c.0 != *n);
    std::iter::once(usual.clone())
        .chain((1..).map(|i| format!("{usual}{i}")))
        .find(free)
        .expect("numbers without end")
}

/// `ALTER TABLE … DROP CONSTRAINT`.
fn drop_constraint(txn: &mut dyn KvTxn, table: &str, name: &str, if_exists: bool) -> Result<()> {
    let mut t = catalog::table(&*txn, table)?;
    if let Some(i) = t.foreign_keys.iter().position(|f| f.name == name) {
        crate::fk::detach(txn, &mut t, i)?;
    } else if let Some(i) = t.checks.iter().position(|(n, _)| n == name) {
        t.checks.remove(i);
    } else if let Some(i) = t
        .indexes
        .iter()
        .position(|ix| ix.name == beside(table, name) && ix.unique)
    {
        if let Some((child, fk)) = crate::fk::index_users(&*txn, &t, i)?.first() {
            return Err(Error::dependent_objects(format!(
                "cannot drop constraint {name} on table {table} because constraint {fk} on table {child} requires it"
            )));
        }
        let id = t.indexes.remove(i).id;
        return crate::online_index::drop_entries_later(txn, &mut t, id);
    } else if t.is_key_constraint(&beside(table, name)) {
        return Err(Error::feature("dropping a primary key is not supported"));
    } else if if_exists {
        return Ok(());
    } else {
        return Err(Error::undefined_object(format!(
            "constraint \"{name}\" of relation \"{table}\" does not exist"
        )));
    }
    catalog::update_table(txn, &t)
}
