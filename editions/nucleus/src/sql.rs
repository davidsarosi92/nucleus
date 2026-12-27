// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus sql` / `ncsql`: the nucleus SQL shell (PLAN.md §M14.6) — over a
//! local database directory, or connected to a nucleus server.
//!
//! Its backslash commands read `nc_catalog`, nucleus's own catalog, so
//! they work the same locally and over the network (and show what psql's
//! `\d` cannot: table ids, key prefixes, statistics).  A line beginning
//! `db.` is a request on a collection's documents, as MongoDB's shell
//! writes it (`db.people.find({age: {$gt: 30}}).sort({age: -1})`; PLAN.md
//! §M16 Q4), compiled to the statement a driver's request is.

#[path = "mongosh.rs"]
mod mongosh;

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;
use std::time::Instant;

use nucleus_client::{Client, Config, Format, TxnStatus as RemoteStatus, Value};
use nucleus_kv::Database;
use nucleus_sql::{Output, Session, TxnStatus};

type Result<T> = std::result::Result<T, String>;

/// A local database: its directory — under its data key when it is
/// encrypted (`keys`' settings; PLAN.md §M14.30 K2e) — or `:memory:`,
/// one in this process, gone when it ends (as the embedded editions take
/// the name).
pub fn open_local(dir: &str, keys: &crate::keys::KeyOptions) -> Result<Database> {
    if dir == MEMORY {
        Database::open_in_memory(nucleus_kv::Options::in_memory())
            .map_err(|e| format!("{dir}: {e}"))
    } else {
        crate::keys::open_database(dir, &keys.settings(dir), nucleus_kv::Options::default())
    }
}

/// The name of a database in memory.
pub const MEMORY: &str = ":memory:";

const USAGE: &str = "\
usage: ncsql [<dir>] [options]          (also: nucleus sql …)
  <dir>                     open a local database directory
  :memory:                  a database in memory, gone when the shell ends
  -h, --host <host[:port]>  connect to a nucleus server (default 127.0.0.1:20035);
                            several, comma-separated: a primary and its replicas
      --target <t>          with several: primary (default), any, replica,
                            prefer-replica
  -p, --port <port>
  -U, --user <name>         (default nucleus)
  -d, --database <name>     (default nucleus; a branch's name for a branch)
      --password <pw>       or NCPASSWORD (default nucleus; refused, asked on a terminal)
      --tls                 TLS, the server's certificate checked (Mozilla's roots)
      --tls-ca <pem file>   TLS, the certificate checked against this CA
      --tls-no-verify       TLS without checking the certificate (encrypted only)
      --tls-cert <pem file> --tls-key <pem file>
                            show the server a client certificate (mutual TLS)
      --token <jwt>         log in with an identity token (or NCTOKEN)
  -c <sql>                  run one command and exit
Without -c it reads statements from stdin (a shell on a terminal).
";

const HELP: &str = "\
Statements end with ;.  Commands (they read nc_catalog):
  \\l                 the server's databases, those you may enter (also \\databases)
  \\c [<database>]    another database of the server, or a branch, as the same
                     user; without a name, the main one (also \\connect)
  \\d                 tables (also \\dt, \\tables)
  \\d <table>         a table or a view: columns, keys, indexes, foreign keys, checks
  \\dv                views (also \\views)
  \\indexes [<table>] indexes (also \\di)
  \\fks [<table>]     foreign keys, from or to the table
  \\stats <table>     statistics gathered by ANALYZE
  \\lint <statement>  what in a statement is likely slow or wrong (ANALYZE QUERY)
  \\statements        the statements that took the most time (nc_catalog.statements)
  \\copy <table> [(<columns>)] FROM '<file>' [WITH (FORMAT csv, HEADER, …)]
                     load a file (text or CSV) into a table: COPY FROM STDIN
  \\schemas           schemas (also \\dn)
  \\routines [<name>] stored functions and procedures (also \\df); with a
                     name, those of it and how they are defined
  \\types             types (also \\dT)
  \\wait <stream> [<after> [<ms>]]
                     wait for a stream's entry after seq <after> (by default
                     its newest now), at most <ms> (by default 30000): its
                     newest seq — no transaction held while waiting
  \\live [<batches> [<ms>]] <query>
                     subscribe to a query (SUBSCRIBE): its result, then each
                     commit's change to it as (nc_ts, nc_diff, columns…)
                     rows, until <batches> came (by default 10) or <ms>
                     (by default 30000) passed without one; no transaction
                     held while waiting
  \\timing [on|off]   show how long each command takes
  \\echo TEXT         print TEXT (a script's marker)
  \\conninfo          what this shell is connected to
  \\?                 this help
  \\q                 quit
";

/// A result table: column names and text cells (`None` = NULL).
pub(crate) struct Table {
    pub(crate) columns: Vec<String>,
    /// The columns' types, by name (`boolean`, `integer`, … ; `text` when
    /// not known): `nucleus mcp` types its JSON by them (the `ncsql`
    /// binary, which prints text, does not read them).
    #[allow(dead_code)]
    pub(crate) types: Vec<String>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
}

pub(crate) enum Res {
    Rows(Table),
    Command(String),
}

/// A failed statement.
pub(crate) struct Failure {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) hint: Option<String>,
    /// More about it, and where in a routine it came about.
    pub(crate) detail: Option<String>,
    pub(crate) context: Option<String>,
}

impl From<nucleus_sql::Error> for Failure {
    fn from(e: nucleus_sql::Error) -> Self {
        let more = e.more.map(|m| *m).unwrap_or_default();
        Failure {
            code: e.code.into(),
            message: e.message,
            hint: e.hint,
            detail: more.detail,
            context: more.context,
        }
    }
}

impl From<nucleus_client::ServerError> for Failure {
    fn from(e: nucleus_client::ServerError) -> Self {
        Failure {
            code: e.code,
            message: e.message,
            hint: e.hint,
            detail: e.said.detail,
            context: e.said.context,
        }
    }
}

/// A notice, as the shell shows it: beside the results, not among them.
fn notice(level: &str, says: Failure) {
    eprintln!("{level}:  {}{}", says.message, says.beside());
}

impl Failure {
    /// The lines after its message.
    fn beside(&self) -> String {
        let lines = [
            ("DETAIL", &self.detail),
            ("HINT", &self.hint),
            ("CONTEXT", &self.context),
        ];
        let one =
            |(what, s): (&str, &Option<String>)| s.as_ref().map(|s| format!("\n{what}:  {s}"));
        lines.into_iter().filter_map(one).collect()
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ERROR:  {} ({}){}",
            self.message,
            self.code,
            self.beside()
        )
    }
}

/// `\\copy t [(cols)] FROM 'file' [options]` as the `COPY … FROM STDIN` it
/// runs, and the file.
fn copy_command(rest: &str) -> Option<(String, String)> {
    let lower = rest.to_ascii_lowercase();
    let at = lower.find(" from ")?;
    let (target, after) = (rest[..at].trim(), rest[at + 6..].trim_start());
    let (file, options) = if let Some(q) = after.strip_prefix('\'') {
        let end = q.find('\'')?;
        (q[..end].to_string(), &q[end + 1..])
    } else {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        (after[..end].to_string(), &after[end..])
    };
    if target.is_empty() || file.is_empty() {
        return None;
    }
    Some((format!("COPY {target} FROM STDIN{options}"), file))
}

/// Where statements run (one per process: its size does not matter).
#[allow(clippy::large_enum_variant)]
pub(crate) enum Backend {
    Local {
        session: Session,
        db: Database,
        dir: String,
    },
    Remote(Client),
}

/// Expressions for the catalog's names ([`Shell::table_names`]).
struct TableNames {
    /// Of a view of tables.
    name: &'static str,
    /// Of what has a `table_name`.
    table: &'static str,
    /// A foreign key's `referenced_table`.
    referenced: &'static str,
    /// What a foreign key's definition says after its actions.
    attributes: &'static str,
    /// Whether the server has views (they came with schemas).
    views: bool,
}

impl TableNames {
    /// As a server from before schemas has them.
    const PLAIN: TableNames = TableNames {
        name: "name",
        table: "table_name",
        referenced: "referenced_table",
        attributes: "''",
        views: false,
    };
}

thread_local! {
    /// A remote session's time zone, as `SHOW timezone` last told.
    static REMOTE_ZONE: std::cell::RefCell<nucleus_sql::tz::Tz> =
        const { std::cell::RefCell::new(nucleus_sql::tz::Tz::UTC) };
}

/// What gives up the statement that runs, on Ctrl-C.
enum Stopper {
    /// A server's session: asked over a connection of its own.
    Remote(Box<nucleus_client::CancelToken>),
    /// A local session's request, by its number.
    Local(Arc<nucleus_sql::cancel::Requests>, u64),
}

/// The statement that runs, if one does.
static RUNNING: std::sync::Mutex<Option<Stopper>> = std::sync::Mutex::new(None);

/// Ctrl-C: the statement that runs given up (each once: a second Ctrl-C
/// while it still ends is a shell to leave); `false` when none does.
fn give_up() -> bool {
    let stopper = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take();
    match stopper {
        Some(Stopper::Remote(token)) => match token.cancel() {
            Ok(_) => true,
            Err(e) => {
                eprintln!("the statement could not be cancelled: {e}");
                false
            }
        },
        Some(Stopper::Local(requests, n)) => {
            requests.cancel(n);
            true
        }
        None => false,
    }
}

/// [`RUNNING`] cleared when the statement ends.
struct Stoppable;

impl Stoppable {
    fn new(stopper: Option<Stopper>) -> Self {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = stopper;
        Self
    }
}

impl Drop for Stoppable {
    fn drop(&mut self) {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// Between a local database's directory and its branch, as described.
const ON_BRANCH: &str = ", branch ";

impl Backend {
    /// Whether its catalog names schemas (a server's of 0.5.0 on).
    pub(crate) fn has_schemas(&mut self) -> bool {
        match self {
            Backend::Local { .. } => true,
            // (Refused — in a block that failed — as its next statement.)
            Backend::Remote(_) => !matches!(
                self.execute(nucleus_sql::schemas::PROBE).as_deref(),
                Ok([Ok(Res::Rows(t))])
                    if t.rows.first().is_some_and(|r| r[0].as_deref() == Some("0"))
            ),
        }
    }

    /// Runs `sql`; stops at the first failing statement.  `Err` only for a
    /// lost connection.
    pub(crate) fn execute(&mut self, sql: &str) -> Result<Vec<std::result::Result<Res, Failure>>> {
        match self {
            Backend::Local { session, .. } => {
                let stmts = match session.parse(sql) {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(vec![Err(e.into())]);
                    }
                };
                let mut out = Vec::new();
                let running = session.requests().begin();
                let requests = Arc::clone(session.requests());
                let _stoppable = Stoppable::new(
                    requests
                        .running()
                        .map(|n| Stopper::Local(Arc::clone(&requests), n)),
                );
                for (stmt, text) in stmts.iter() {
                    session.note_text(text);
                    // Its timestamptz values written in the session's zone.
                    let zone = session.time_zone();
                    let ran = session.run(stmt, &[]);
                    for n in session.take_notices() {
                        notice(n.level.name(), n.says.into());
                    }
                    match ran {
                        Ok(Output::Command(tag)) => out.push(Ok(Res::Command(tag))),
                        Ok(Output::Rows { columns, rows }) => {
                            out.push(Ok(Res::Rows(nucleus_sql::tz::with_zone(zone, || Table {
                                types: columns.iter().map(|c| c.ty.name().to_string()).collect(),
                                columns: columns.into_iter().map(|c| c.name).collect(),
                                rows: rows
                                    .into_iter()
                                    .map(|r| {
                                        r.into_iter()
                                            .map(|v| (!v.is_null()).then(|| v.render()))
                                            .collect()
                                    })
                                    .collect(),
                            }))))
                        }
                        Err(e) => {
                            out.push(Err(e.into()));
                            break;
                        }
                    }
                }
                drop(running);
                Ok(out)
            }
            Backend::Remote(c) => {
                let stoppable =
                    Stoppable::new(c.cancel_token().map(|t| Stopper::Remote(Box::new(t))));
                let results = c
                    .query(sql, &[], Format::Text)
                    .map_err(|e| format!("connection lost: {e}"))?;
                drop(stoppable);
                for n in c.take_notices() {
                    notice(&n.level, n.says.into());
                }
                // The server's session zone, asked again after a SET or a
                // RESET (it sends instants; the shell writes them there).
                if results.iter().any(|r| {
                    r.as_ref()
                        .is_ok_and(|r| r.command == "SET" || r.command == "RESET")
                }) {
                    let zone = c
                        .query("SHOW timezone", &[], Format::Text)
                        .ok()
                        .and_then(|r| r.into_iter().next())
                        .and_then(|r| r.ok())
                        .and_then(|r| r.rows.into_iter().next())
                        .and_then(|row| row.into_iter().next())
                        .and_then(|v| match v {
                            Value::Text(s) => nucleus_sql::tz::setting_zone(&s),
                            _ => None,
                        })
                        .unwrap_or(nucleus_sql::tz::Tz::UTC);
                    REMOTE_ZONE.with(|z| *z.borrow_mut() = zone);
                }
                let zone = REMOTE_ZONE.with(|z| z.borrow().clone());
                Ok(results
                    .into_iter()
                    .map(|r| match r {
                        Ok(r) if r.has_rows => Ok(Res::Rows(Table {
                            types: r
                                .columns
                                .iter()
                                .map(|c| {
                                    use nucleus_client::Type as T;
                                    match c.ty {
                                        T::Bool => "boolean",
                                        T::SmallInt => "smallint",
                                        T::Integer => "integer",
                                        T::Int => "bigint",
                                        T::Real => "real",
                                        T::Float => "double precision",
                                        T::Json => "json",
                                        _ => "text",
                                    }
                                    .to_string()
                                })
                                .collect(),
                            columns: r.columns.into_iter().map(|c| c.name).collect(),
                            rows: r
                                .rows
                                .into_iter()
                                .map(|row| {
                                    row.into_iter()
                                        .map(|v| match v {
                                            Value::Null => None,
                                            Value::Text(s) => Some(s),
                                            Value::TimestampTz(t) => Some(
                                                nucleus_sql::tz::with_zone(zone.clone(), || {
                                                    nucleus_sql::datetime::format_timestamp(t, true)
                                                }),
                                            ),
                                            v => Some(v.to_string()),
                                        })
                                        .collect()
                                })
                                .collect(),
                        })),
                        // nucleus's command tags: the command, and the row
                        // count where it means something.
                        Ok(r) => Ok(Res::Command(match r.command.as_str() {
                            "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
                                format!("{} {}", r.command, r.count)
                            }
                            _ => r.command,
                        })),
                        Err(e) => Err(e.into()),
                    })
                    .collect())
            }
        }
    }

    /// Runs `COPY … FROM STDIN` (`sql`) with `data`: its command tag.  `Err`
    /// only for a lost connection.
    pub(crate) fn copy(
        &mut self,
        sql: &str,
        data: &mut dyn std::io::Read,
    ) -> Result<std::result::Result<String, Failure>> {
        match self {
            Backend::Local { session, .. } => {
                let stmt = match nucleus_sql::parser::parse(sql) {
                    Ok(mut s) if s.len() == 1 => s.pop().expect("one"),
                    Ok(_) => {
                        return Ok(Err(nucleus_sql::Error::syntax(
                            "\\copy takes one statement",
                        )
                        .into()));
                    }
                    Err(e) => return Ok(Err(e.into())),
                };
                session.note_text(sql);
                match session.run_copy(&stmt, &[], data) {
                    Ok(Output::Command(tag)) => Ok(Ok(tag)),
                    Ok(Output::Rows { rows, .. }) => Ok(Ok(format!("SELECT {}", rows.len()))),
                    Err(e) => Ok(Err(e.into())),
                }
            }
            Backend::Remote(c) => match c.copy_in(sql, data) {
                Ok(n) => Ok(Ok(format!("COPY {n}"))),
                Err(nucleus_client::Error::Server(e)) => Ok(Err(e.into())),
                Err(e) => Err(format!("connection lost: {e}")),
            },
        }
    }

    /// The prompt's transaction mark: none, `*` in a block, `!` failed.
    fn mark(&self) -> &'static str {
        let (block, failed) = match self {
            Backend::Local { session, .. } => (
                session.status() == TxnStatus::InBlock,
                session.status() == TxnStatus::Failed,
            ),
            Backend::Remote(c) => (
                c.status() == RemoteStatus::InBlock,
                c.status() == RemoteStatus::Failed,
            ),
        };
        if failed {
            "!"
        } else if block {
            "*"
        } else {
            ""
        }
    }

    /// Waits until stream `stream` has an entry after `after` or `ms` have
    /// passed, holding no transaction (PLAN.md §M16.5 S4): its newest seq.
    fn wait_stream(&mut self, stream: &str, after: i64, ms: u32) -> Result<i64> {
        match self {
            Backend::Local { session, .. } => session
                .wait_stream(
                    stream,
                    after,
                    std::time::Duration::from_millis(u64::from(ms)),
                )
                .map_err(|e| format!("ERROR:  {} ({})", e.message, e.code)),
            Backend::Remote(c) => c.wait_stream(stream, after, ms).map_err(|e| match e {
                nucleus_client::Error::Server(e) => format!("ERROR:  {} ({})", e.message, e.code),
                e => e.to_string(),
            }),
        }
    }

    fn describe(&self) -> String {
        match self {
            Backend::Local { dir, .. } => format!("local database {dir}"),
            Backend::Remote(c) => {
                let cfg = c.config();
                format!(
                    "database \"{}\" as user \"{}\" on {}:{} ({}, session {})",
                    cfg.database,
                    cfg.user,
                    cfg.host,
                    cfg.port,
                    c.server_version(),
                    c.session_id()
                )
            }
        }
    }

    /// The name of the database, or the branch, it is in.
    fn database(&self) -> &str {
        let name = match self {
            Backend::Local { dir, .. } => dir.rsplit_once(ON_BRANCH).map_or("", |(_, b)| b),
            Backend::Remote(c) => &c.config().database,
        };
        match name {
            "" => nucleus_server::DATABASE_NAME,
            n => n,
        }
    }

    /// Branch `name` of the same database, reached as this one is (a dry
    /// run's, PLAN.md §M14.16 M4).  Let go with [`release`](Self::release):
    /// the database is this one's.
    pub(crate) fn on_branch(&self, name: &str) -> Result<Backend> {
        match self {
            Backend::Local { db, dir, .. } => {
                let kv: Arc<dyn nucleus_kv::Kv> = Arc::new(db.clone());
                let data = nucleus_server::branch_of(&kv, name).map_err(|e| e.message)?;
                Ok(Backend::Local {
                    session: Session::with_registry(data, registry()),
                    db: db.clone(),
                    dir: format!(
                        "{}{ON_BRANCH}{name}",
                        dir.rsplit_once(ON_BRANCH).map_or(&**dir, |(d, _)| d)
                    ),
                })
            }
            Backend::Remote(c) => {
                let mut cfg = c.config().clone();
                cfg.database = name.to_string();
                Client::connect(cfg)
                    .map(Backend::Remote)
                    .map_err(|e| format!("{name}: {e}"))
            }
        }
    }

    /// Lets a backend [`on_branch`](Self::on_branch) made go, its
    /// database left open.
    pub(crate) fn release(self) -> Result<()> {
        match self {
            Backend::Local { .. } => Ok(()),
            Backend::Remote(c) => c.close().map_err(|e| e.to_string()),
        }
    }

    pub(crate) fn close(self) -> Result<()> {
        match self {
            Backend::Local { session, db, .. } => {
                drop(session);
                db.close().map_err(|e| e.to_string())
            }
            Backend::Remote(c) => c.close().map_err(|e| e.to_string()),
        }
    }
}

/// Prints a table in psql's aligned style.
fn print_table(out: &mut dyn Write, t: &Table, title: Option<&str>) -> std::io::Result<()> {
    let cells: Vec<Vec<&str>> = t
        .rows
        .iter()
        .map(|r| r.iter().map(|c| c.as_deref().unwrap_or("")).collect())
        .collect();
    let mut widths: Vec<usize> = t.columns.iter().map(|c| c.chars().count()).collect();
    for r in &cells {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |vals: &[&str]| -> String {
        vals.iter()
            .zip(&widths)
            .map(|(v, w)| format!(" {v}{} ", " ".repeat(w - v.chars().count())))
            .collect::<Vec<_>>()
            .join("|")
    };
    if let Some(title) = title {
        writeln!(out, "{title}")?;
    }
    let names: Vec<&str> = t.columns.iter().map(String::as_str).collect();
    writeln!(out, "{}", line(&names))?;
    writeln!(
        out,
        "{}",
        widths
            .iter()
            .map(|w| "-".repeat(w + 2))
            .collect::<Vec<_>>()
            .join("+")
    )?;
    for r in &cells {
        writeln!(out, "{}", line(r))?;
    }
    writeln!(
        out,
        "({} row{})",
        t.rows.len(),
        if t.rows.len() == 1 { "" } else { "s" }
    )
}

/// A SQL string literal.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

struct Shell {
    backend: Backend,
    timing: bool,
}

impl Shell {
    /// Runs SQL text and prints the results; whether everything succeeded.
    /// A `db.<collection>.<method>(…)` request: the statement it compiles
    /// to, run (an error in it printed as a statement's).
    fn run_request(&mut self, text: &str, out: &mut dyn Write) -> Result<bool> {
        let sql = mongosh::parse(text).and_then(|r| {
            nucleus_sql::documents::statement(&r)
                .map_err(|e| format!("ERROR:  {} ({})", e.message, e.code))
        });
        match sql {
            Ok(sql) => self.run_sql(&sql, out),
            Err(e) => {
                let e = if e.starts_with("ERROR:") {
                    e
                } else {
                    format!("ERROR:  {e}")
                };
                writeln!(out, "{e}").map_err(|e| e.to_string())?;
                Ok(false)
            }
        }
    }

    fn run_sql(&mut self, sql: &str, out: &mut dyn Write) -> Result<bool> {
        let started = Instant::now();
        let results = self.backend.execute(sql)?;
        // As psql's: the time until the results are in, not their printing.
        let took = started.elapsed();
        let mut ok = true;
        for r in results {
            match r {
                Ok(Res::Command(tag)) => writeln!(out, "{tag}"),
                Ok(Res::Rows(t)) => print_table(out, &t, None),
                Err(f) => {
                    ok = false;
                    writeln!(out, "{f}")
                }
            }
            .map_err(|e| e.to_string())?;
        }
        if self.timing {
            writeln!(out, "Time: {:.3} ms", took.as_secs_f64() * 1000.0)
                .map_err(|e| e.to_string())?;
        }
        Ok(ok)
    }

    /// Runs a catalog query for a command; `None` if it failed (printed).
    fn fetch(&mut self, sql: &str, out: &mut dyn Write) -> Result<Option<Table>> {
        for r in self.backend.execute(sql)? {
            match r {
                Ok(Res::Rows(t)) => return Ok(Some(t)),
                Ok(Res::Command(_)) => {}
                Err(f) => {
                    writeln!(out, "{f}").map_err(|e| e.to_string())?;
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    fn show(&mut self, sql: &str, title: Option<&str>, out: &mut dyn Write) -> Result<bool> {
        Ok(match self.fetch(sql, out)? {
            Some(t) => {
                print_table(out, &t, title).map_err(|e| e.to_string())?;
                true
            }
            None => false,
        })
    }

    /// `\live`: `query` subscribed to; its result printed, then up to
    /// `batches` batches of its changes, each as it comes, until `ms` pass
    /// without one; then unsubscribed.
    fn live(&mut self, query: &str, batches: u32, ms: u32, out: &mut dyn Write) -> Result<bool> {
        const NAME: &str = "nc_shell_live";
        let mut ok = self.run_sql(&format!("SUBSCRIBE {NAME} AS {query}"), out)?;
        let mut came = 0;
        while ok && came < batches {
            match self.fetch(&format!("CHANGES {NAME} WAIT {ms}"), out)? {
                Some(t) if t.rows.is_empty() => break,
                Some(t) => {
                    print_table(out, &t, None).map_err(|e| e.to_string())?;
                    out.flush().map_err(|e| e.to_string())?;
                    came += 1;
                }
                None => ok = false,
            }
        }
        // Gone with an error already; else ended here.
        let _ = self.backend.execute(&format!("UNSUBSCRIBE {NAME}"))?;
        Ok(ok)
    }

    /// A backslash command; whether it succeeded (`None`: quit).
    fn command(&mut self, line: &str, out: &mut dyn Write) -> Result<Option<bool>> {
        let mut words = line.split_whitespace();
        let cmd = words.next().unwrap_or("");
        let arg = words.next().map(|a| a.trim_matches('"').to_string());
        let filter = |col: &str| {
            arg.as_ref()
                .map_or(String::new(), |t| format!(" WHERE {col} = {}", quote(t)))
        };
        let named = if line.starts_with("\\d")
            || line.starts_with("\\stats")
            || line.starts_with("\\fks")
            || line.starts_with("\\tables")
            || line.starts_with("\\indexes")
            || line.starts_with("\\views")
        {
            self.table_names()
        } else {
            TableNames::PLAIN
        };
        let (table, referenced) = (named.table, named.referenced);
        let ok = match (cmd, &arg) {
            ("\\q", _) => return Ok(None),
            ("\\?", _) => {
                write!(out, "{HELP}").map_err(|e| e.to_string())?;
                true
            }
            ("\\l" | "\\databases", _) => self.show(
                "SELECT name, owner, CASE WHEN current THEN 'yes' ELSE '' END AS current, \
                 connection_limit AS \"connection limit\", coalesce(comment, '') AS comment \
                 FROM nc_catalog.databases ORDER BY name",
                Some("Databases"),
                out,
            )?,
            ("\\c" | "\\connect", _) => {
                let name = arg.as_deref().unwrap_or(nucleus_server::DATABASE_NAME);
                match self.backend.on_branch(name) {
                    Ok(there) => {
                        // (The one left ends with its block, rolled back.)
                        let left = std::mem::replace(&mut self.backend, there);
                        let _ = left.release();
                        writeln!(out, "Connected to {}.", self.backend.describe())
                            .map_err(|e| e.to_string())?;
                        true
                    }
                    // A script does not go on in the database it meant to leave.
                    Err(e) if !std::io::stdin().is_terminal() => return Err(e),
                    Err(e) => {
                        writeln!(out, "{e}\nStill in \"{}\".", self.backend.database())
                            .map_err(|e| e.to_string())?;
                        false
                    }
                }
            }
            ("\\d" | "\\dt" | "\\tables", None) => self.show(
                &format!(
                    "SELECT {} AS \"table\", columns, indexes, foreign_keys AS \"foreign keys\", \
                     referenced_by AS \"referenced by\", analyzed_rows AS \"analyzed rows\" \
                     FROM nc_catalog.tables ORDER BY 1",
                    named.name
                ),
                Some("Tables"),
                out,
            )?,
            ("\\d", Some(t)) => self.describe_table(t, out)?,
            ("\\dv" | "\\views", _) if named.views => self.show(
                &format!(
                    "SELECT {name} AS \"view\", owner, array_to_string(columns, ', ') AS columns, \
                     array_to_string(reads, ', ') AS reads, updatable, \
                     coalesce(comment, '') AS comment FROM nc_catalog.views{} ORDER BY 1",
                    filter(named.name),
                    name = named.name,
                ),
                Some("Views"),
                out,
            )?,
            ("\\indexes" | "\\di", _) => self.show(
                &format!(
                    "SELECT {table} AS \"table\", name AS index, index_id AS id, columns, \
                     is_unique AS \"unique\", is_primary AS \"primary\" FROM nc_catalog.indexes{} \
                     ORDER BY 1, index_id",
                    filter(table)
                ),
                Some("Indexes"),
                out,
            )?,
            ("\\fks", _) => self.show(
                &format!(
                    "SELECT {table} AS \"table\", name, columns, {referenced} AS \"references\", \
                     referenced_columns AS \"referenced columns\", on_delete AS \"on delete\", \
                     on_update AS \"on update\" FROM nc_catalog.foreign_keys{} ORDER BY 1, name",
                    arg.as_ref().map_or(String::new(), |t| format!(
                        " WHERE {table} = {q} OR {referenced} = {q}",
                        q = quote(t)
                    ))
                ),
                Some("Foreign keys"),
                out,
            )?,
            ("\\stats", Some(t)) => self.show(
                &format!(
                    "SELECT column_name AS \"column\", rows, nulls, distinct_values AS \"distinct\", \
                     histogram FROM nc_catalog.statistics WHERE {table} = {} ORDER BY column_name",
                    quote(t)
                ),
                Some(&format!("Statistics of \"{t}\" (from ANALYZE)")),
                out,
            )?,
            ("\\schemas" | "\\dn", _) => {
                let owner = if self.backend.has_schemas() { "owner, " } else { "" };
                self.show(
                    &format!("SELECT name, {owner}description FROM nc_catalog.schemas ORDER BY name"),
                    Some("Schemas"),
                    out,
                )?
            }
            ("\\routines" | "\\df", None) => self.show(
                "SELECT identity AS name, kind, returns, language, volatility, \
                 CASE WHEN is_security_definer THEN 'definer' ELSE 'caller' END AS \"runs as\", \
                 reach, is_enabled AS enabled, owner FROM nc_catalog.routines ORDER BY 1",
                Some("Routines"),
                out,
            )?,
            ("\\routines" | "\\df", Some(name)) => self.show(
                &format!(
                    "SELECT identity AS name, is_enabled AS enabled, owner, comment, definition \
                     FROM nc_catalog.routines WHERE name = {q} \
                     OR CASE schema_name WHEN 'public' THEN '' ELSE schema_name || '.' END || name = {q} \
                     ORDER BY 1",
                    q = quote(name)
                ),
                Some(&format!("Routines called \"{name}\"")),
                out,
            )?,
            ("\\types" | "\\dT", _) => self.show(
                "SELECT name, category, aliases FROM nc_catalog.types",
                Some("Types"),
                out,
            )?,
            ("\\wait", Some(stream)) => {
                let rest: Vec<&str> = line.split_whitespace().skip(2).collect();
                let number = |i: usize| rest.get(i).map(|w| w.parse::<i64>());
                let after = match number(0) {
                    None => None,
                    Some(Ok(n)) => Some(n),
                    Some(Err(_)) => {
                        writeln!(out, "\\wait <stream> [<after> [<ms>]]: numbers").map_err(|e| e.to_string())?;
                        return Ok(Some(false));
                    }
                };
                let ms = match number(1) {
                    None => 30_000,
                    Some(Ok(n)) if (0..=3_600_000).contains(&n) => n as u32,
                    Some(_) => {
                        writeln!(out, "\\wait: <ms> is 0 to 3600000").map_err(|e| e.to_string())?;
                        return Ok(Some(false));
                    }
                };
                // By default after its newest now: the next entry.
                let after = match after {
                    Some(n) => Ok(n),
                    None => self.backend.wait_stream(stream, i64::MAX, 0),
                };
                match after.and_then(|a| self.backend.wait_stream(stream, a, ms).map(|n| (a, n))) {
                    Ok((a, n)) => {
                        let what = if n > a { "has an entry after" } else { "has none yet after" };
                        writeln!(out, "Stream \"{stream}\" {what} {a}: its newest seq is {n}.")
                            .map_err(|e| e.to_string())?;
                        true
                    }
                    Err(e) => {
                        writeln!(out, "{e}").map_err(|e| e.to_string())?;
                        false
                    }
                }
            }
            ("\\live", Some(_)) => {
                let rest = line.trim_start().strip_prefix("\\live").unwrap_or("").trim();
                // Up to two numbers before the query: batches, then ms.
                let mut numbers = Vec::new();
                let mut query = rest;
                while numbers.len() < 2 {
                    match query.split_once(char::is_whitespace) {
                        Some((n, q)) if n.parse::<u32>().is_ok() => {
                            numbers.push(n.parse::<u32>().unwrap_or(0));
                            query = q.trim_start();
                        }
                        _ => break,
                    }
                }
                let batches = numbers.first().copied().unwrap_or(10);
                let ms = numbers.get(1).copied().unwrap_or(30_000);
                if ms > 3_600_000 {
                    writeln!(out, "\\live: <ms> is 0 to 3600000").map_err(|e| e.to_string())?;
                    return Ok(Some(false));
                }
                self.live(query.trim().trim_end_matches(';'), batches, ms, out)?
            }
            ("\\timing", _) => {
                self.timing = match arg.as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !self.timing,
                };
                writeln!(out, "Timing is {}.", if self.timing { "on" } else { "off" })
                    .map_err(|e| e.to_string())?;
                true
            }
            ("\\echo", _) => {
                let text = line.trim_start().strip_prefix("\\echo").unwrap_or("").trim();
                writeln!(out, "{text}").map_err(|e| e.to_string())?;
                true
            }
            ("\\conninfo", _) => {
                writeln!(out, "Connected to {}.", self.backend.describe()).map_err(|e| e.to_string())?;
                if matches!(self.backend, Backend::Remote(_))
                    && let Some(t) = self.fetch(
                        "SELECT current_user, coalesce(current_setting('nucleus.client_addr', true), '?'), \
                         current_setting('nucleus.auth_method'), current_setting('nucleus.tls'), \
                         coalesce(current_setting('nucleus.access_rule', true), '(no rules)')",
                        out,
                    )?
                    && let Some(r) = t.rows.first()
                {
                    let cell = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                    writeln!(
                        out,
                        "Acting as \"{}\", seen from {} — authenticated by {}, TLS {}, admitted by {}.",
                        cell(0),
                        cell(1),
                        cell(2),
                        cell(3),
                        cell(4)
                    )
                    .map_err(|e| e.to_string())?;
                }
                true
            }
            ("\\lint", Some(_)) => {
                let statement = line.trim_start()[cmd.len()..].trim().trim_end_matches(';');
                match self.fetch(&format!("ANALYZE QUERY {statement}"), out)? {
                    Some(t) if t.rows.is_empty() => {
                        writeln!(out, "No findings.").map_err(|e| e.to_string())?;
                        true
                    }
                    Some(t) => {
                        print_table(out, &t, Some("Findings")).map_err(|e| e.to_string())?;
                        true
                    }
                    None => false,
                }
            }
            ("\\copy", _) => {
                let rest = line.trim_start()[cmd.len()..].trim().trim_end_matches(';');
                let Some((sql, file)) = copy_command(rest) else {
                    writeln!(out, "usage: \\copy <table> [(<columns>)] FROM '<file>' [WITH (…)]")
                        .map_err(|e| e.to_string())?;
                    return Ok(Some(false));
                };
                let mut f = match std::fs::File::open(&file) {
                    Ok(f) => std::io::BufReader::new(f),
                    Err(e) => {
                        writeln!(out, "{file}: {e}").map_err(|e| e.to_string())?;
                        return Ok(Some(false));
                    }
                };
                match self.backend.copy(&sql, &mut f)? {
                    Ok(tag) => {
                        writeln!(out, "{tag}").map_err(|e| e.to_string())?;
                        true
                    }
                    Err(e) => {
                        writeln!(out, "{e}").map_err(|e| e.to_string())?;
                        false
                    }
                }
            }
            ("\\lint", None) => {
                writeln!(out, "\\lint needs a statement").map_err(|e| e.to_string())?;
                false
            }
            ("\\statements", _) => self.show(
                "SELECT query, calls, errors, round(total_ms::numeric, 3) AS \"total ms\", \
                 round(mean_ms::numeric, 3) AS \"mean ms\", rows_read AS \"rows read\", \
                 rows_returned AS \"rows returned\" FROM nc_catalog.statements \
                 ORDER BY total_ms DESC LIMIT 20",
                Some("Statements (most time first)"),
                out,
            )?,
            ("\\stats", None) => {
                writeln!(out, "\\stats needs a table name").map_err(|e| e.to_string())?;
                false
            }
            _ => {
                writeln!(out, "invalid command {cmd}; try \\? for help").map_err(|e| e.to_string())?;
                false
            }
        };
        Ok(Some(ok))
    }

    /// How the catalog's names are written: with their schema, `app.t`,
    /// except `public`'s.
    fn table_names(&mut self) -> TableNames {
        if !self.backend.has_schemas() {
            return TableNames::PLAIN;
        }
        TableNames {
            name: "(CASE schema_name WHEN 'public' THEN name ELSE schema_name || '.' || name END)",
            table: "(CASE schema_name WHEN 'public' THEN table_name ELSE schema_name || '.' || table_name END)",
            referenced: "(CASE referenced_schema WHEN 'public' THEN referenced_table ELSE referenced_schema || '.' || referenced_table END)",
            views: true,
            attributes: "(CASE WHEN is_deferrable THEN ' deferrable' ELSE '' END \
                || CASE WHEN is_deferred THEN ' initially deferred' ELSE '' END \
                || CASE WHEN is_validated THEN '' ELSE ' not valid' END)",
        }
    }

    /// `\d view`: its columns, its options, its query; `false`: no view of
    /// this name.
    fn describe_view(&mut self, v: &str, name: &str, out: &mut dyn Write) -> Result<bool> {
        let q = quote(v);
        let Some(info) = self.fetch(
            &format!(
                "SELECT schema_name, name, owner, definition, security_invoker, security_barrier, \
                 check_option, comment FROM nc_catalog.views WHERE {name} = {q}"
            ),
            out,
        )?
        else {
            return Ok(false);
        };
        let Some(row) = info.rows.first() else {
            return Ok(false);
        };
        let cell = |i: usize| row[i].clone().unwrap_or_default();
        let Some(cols) = self.fetch(
            &format!(
                "SELECT name AS \"column\", type FROM nc_catalog.view_columns \
                 WHERE schema_name = {} AND view_name = {} ORDER BY position",
                quote(&cell(0)),
                quote(&cell(1))
            ),
            out,
        )?
        else {
            return Ok(false);
        };
        print_table(
            out,
            &cols,
            Some(&format!("View \"{v}\" (owner {})", cell(2))),
        )
        .map_err(|e| e.to_string())?;
        if let Some(comment) = &row[7] {
            writeln!(out, "Comment: {comment}").map_err(|e| e.to_string())?;
        }
        let mut options = Vec::new();
        for (i, o) in [(4, "security_invoker"), (5, "security_barrier")] {
            if matches!(cell(i).as_str(), "t" | "true") {
                options.push(o.to_string());
            }
        }
        if let Some(c) = &row[6] {
            options.push(format!("check_option={c}"));
        }
        if !options.is_empty() {
            writeln!(out, "Options: {}", options.join(", ")).map_err(|e| e.to_string())?;
        }
        writeln!(out, "Definition:\n    {}", cell(3)).map_err(|e| e.to_string())?;
        Ok(true)
    }

    /// `\d table`, from nc_catalog.
    fn describe_table(&mut self, t: &str, out: &mut dyn Write) -> Result<bool> {
        let q = quote(t);
        let TableNames {
            name,
            table,
            referenced,
            attributes,
            views,
        } = self.table_names();
        let Some(info) = self.fetch(
            &format!(
                "SELECT table_id, key_prefix, analyzed_rows, has_row_id, comment FROM nc_catalog.tables WHERE {name} = {q}"
            ),
            out,
        )?
        else {
            return Ok(false);
        };
        if info.rows.is_empty() && views && self.describe_view(t, name, out)? {
            return Ok(true);
        }
        let Some(row) = info.rows.first() else {
            writeln!(out, "Did not find a table named \"{t}\".").map_err(|e| e.to_string())?;
            return Ok(false);
        };
        let cell = |i: usize| row[i].clone().unwrap_or_default();
        let analyzed = match &row[2] {
            Some(n) => format!("analyzed: {n} rows"),
            None => "not analyzed".into(),
        };
        // A collection, a stream or a queue says so (PLAN.md §M15 D3,
        // §M16.5 S2, S5).
        let kind = match self.fetch(
            &format!(
                "SELECT (SELECT count(*) FROM nc_catalog.collections WHERE {name} = {q}), \
                 (SELECT count(*) FROM nc_catalog.streams WHERE {name} = {q}), \
                 (SELECT count(*) FROM nc_catalog.queues WHERE {name} = {q})"
            ),
            out,
        )? {
            Some(c) if c.rows.first().and_then(|r| r[0].as_deref()) == Some("1") => "Collection",
            Some(c) if c.rows.first().and_then(|r| r[1].as_deref()) == Some("1") => "Stream",
            Some(c) if c.rows.first().and_then(|r| r[2].as_deref()) == Some("1") => "Queue",
            _ => "Table",
        };
        let title = format!(
            "{kind} \"{t}\" (id {}, key prefix {}, {analyzed}{})",
            cell(0),
            cell(1),
            if cell(3) == "t" || cell(3) == "true" {
                ", hidden row id"
            } else {
                ""
            }
        );
        let Some(cols) = self.fetch(
            &format!(
                "SELECT name AS \"column\", type, CASE WHEN nullable THEN '' ELSE 'not null' END AS nullable, \
                 default_expr AS \"default\", coalesce(comment, '') AS comment FROM nc_catalog.columns \
                 WHERE {table} = {q} ORDER BY position"
            ),
            out,
        )?
        else {
            return Ok(false);
        };
        print_table(out, &cols, Some(&title)).map_err(|e| e.to_string())?;
        if let Some(comment) = &row[4] {
            writeln!(out, "Comment: {comment}").map_err(|e| e.to_string())?;
        }
        let sections = [
            (
                "Indexes",
                format!(
                    "SELECT name, CASE WHEN is_primary THEN 'PRIMARY KEY ' WHEN is_unique THEN 'UNIQUE ' ELSE '' END \
                     || '(' || array_to_string(columns, ', ') || ')' || ', index ' || index_id \
                     FROM nc_catalog.indexes WHERE {table} = {q} ORDER BY index_id"
                ),
            ),
            (
                "Foreign keys",
                format!(
                    "SELECT name, '(' || array_to_string(columns, ', ') || ') -> ' || {referenced} || ' (' \
                     || array_to_string(referenced_columns, ', ') || ')' \
                     || CASE WHEN on_delete <> 'no action' THEN ' on delete ' || on_delete ELSE '' END \
                     || CASE WHEN on_update <> 'no action' THEN ' on update ' || on_update ELSE '' END \
                     || {attributes} \
                     FROM nc_catalog.foreign_keys WHERE {table} = {q} ORDER BY name"
                ),
            ),
            (
                "Referenced by",
                format!(
                    "SELECT name, {table} || ' (' || array_to_string(columns, ', ') || ') -> (' \
                     || array_to_string(referenced_columns, ', ') || ')' \
                     FROM nc_catalog.foreign_keys WHERE {referenced} = {q} ORDER BY {table}, name"
                ),
            ),
            (
                "Checks",
                format!(
                    "SELECT name, definition FROM nc_catalog.constraints \
                     WHERE {table} = {q} AND kind = 'check' ORDER BY name"
                ),
            ),
        ];
        for (heading, sql) in sections {
            let Some(rows) = self.fetch(&sql, out)? else {
                return Ok(false);
            };
            if rows.rows.is_empty() {
                continue;
            }
            writeln!(out, "{heading}:").map_err(|e| e.to_string())?;
            for r in &rows.rows {
                let name = r[0].clone().unwrap_or_default();
                let what = r[1].clone().unwrap_or_default();
                writeln!(out, "    {name}  {what}").map_err(|e| e.to_string())?;
            }
        }
        Ok(true)
    }

    fn interactive(&mut self, out: &mut dyn Write) -> Result<()> {
        let stdin = std::io::stdin();
        let interactive = stdin.is_terminal();
        if interactive {
            writeln!(
                out,
                "ncsql (nucleus {}) — {}\nEnd statements with ;   \\? for help, \\q to quit.",
                env!("CARGO_PKG_VERSION"),
                self.backend.describe()
            )
            .map_err(|e| e.to_string())?;
        }
        let mut buf = String::new();
        let mut line = String::new();
        let mut ok = true;
        loop {
            if interactive {
                let prompt = format!(
                    "{}{}{} ",
                    self.backend.database(),
                    self.backend.mark(),
                    if buf.trim().is_empty() { "=>" } else { "->" }
                );
                write!(out, "{prompt}").map_err(|e| e.to_string())?;
            }
            // What is written goes out before waiting for more input (the
            // output is buffered when it is not a terminal).
            out.flush().map_err(|e| e.to_string())?;
            line.clear();
            if stdin
                .lock()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?
                == 0
            {
                break;
            }
            if buf.trim().is_empty() {
                let t = line.trim();
                if matches!(t, "quit" | "exit") {
                    break;
                }
                if t.starts_with('\\') {
                    match self.command(t, out)? {
                        None => break,
                        Some(r) => ok &= r,
                    }
                    continue;
                }
            }
            if buf.trim().is_empty() && line.trim_start().starts_with('.') {
                // A chained call on a line of its own: its request ran.
                writeln!(
                    out,
                    "ERROR:  {} belongs on the line of its db.… request",
                    line.trim()
                )
                .map_err(|e| e.to_string())?;
                ok = false;
                continue;
            }
            buf.push_str(&line);
            if mongosh::is_request(&buf) {
                if mongosh::complete(&buf) {
                    ok &= self.run_request(&buf, out)?;
                    buf.clear();
                }
                continue;
            }
            // (Not a `;` inside a string, a `$$ … $$` or a comment.)
            if line.contains(';') && nucleus_sql::lexer::ends_statement(&buf) {
                ok &= self.run_sql(&buf, out)?;
                buf.clear();
            }
        }
        if mongosh::is_request(&buf) {
            ok &= self.run_request(&buf, out)?;
        } else if !buf.trim().is_empty() {
            ok &= self.run_sql(&buf, out)?;
        }
        if ok || interactive {
            Ok(())
        } else {
            Err("a statement failed".into())
        }
    }
}

/// `ncsql …` / `nucleus sql …`.
/// Where to connect: a local directory or a server, from the command
/// line's connection options (shared by `nucleus sql` and `nucleus mcp`).
pub(crate) struct Target {
    dir: Option<String>,
    cfg: Config,
    remote: bool,
    explicit_password: Option<String>,
    tls: Option<nucleus_tls::ClientTls>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    /// The key hierarchy's options, for a local directory (§M14.30 K1).
    keys: crate::keys::KeyOptions,
}

impl Target {
    pub(crate) fn new(client_name: &str) -> Self {
        Self {
            dir: None,
            cfg: Config {
                client_name: client_name.into(),
                ..Config::default()
            },
            remote: false,
            explicit_password: None,
            tls: None,
            tls_cert: None,
            tls_key: None,
            keys: crate::keys::KeyOptions::default(),
        }
    }

    /// Takes `a` if it is a connection option (its value from `value`) or
    /// the directory; whether it did.
    pub(crate) fn option(
        &mut self,
        a: &str,
        value: &mut dyn FnMut(&str) -> Result<String>,
    ) -> Result<bool> {
        match a {
            "-h" | "--host" => {
                // Several, comma-separated: a primary and its replicas
                // (PLAN.md §M17.5 R5).
                let h = value("a host")?;
                let mut servers = h.split(',').filter(|p| !p.is_empty()).map(host_port);
                let (host, port) = servers.next().ok_or("a host")??;
                self.cfg.host = host;
                if let Some(port) = port {
                    self.cfg.port = port;
                }
                self.cfg.hosts = servers
                    .map(|r| r.map(|(h, p)| (h, p.unwrap_or(nucleus_client::DEFAULT_PORT))))
                    .collect::<Result<_>>()?;
                self.remote = true;
            }
            "--target" => {
                self.cfg.target = value("a target")?.parse()?;
            }
            "-p" | "--port" => {
                self.cfg.port = value("a port")?
                    .parse()
                    .map_err(|_| "bad port".to_string())?;
                self.remote = true;
            }
            "-U" | "--user" => self.cfg.user = value("a user name")?,
            "-d" | "--database" => self.cfg.database = value("a database name")?,
            "--password" => self.explicit_password = Some(value("a password")?),
            "--tls" => self.tls = Some(nucleus_tls::ClientTls::new()),
            "--tls-ca" => {
                let file = value("a CA file")?;
                self.tls = Some(
                    nucleus_tls::ClientTls::with_ca_file(file.as_ref())
                        .map_err(|e| format!("--tls-ca: {e}"))?,
                );
            }
            "--tls-no-verify" => self.tls = Some(nucleus_tls::ClientTls::without_verification()),
            "--tls-cert" => self.tls_cert = Some(value("a certificate file")?),
            "--token" => self.cfg.token = Some(value("a token")?),
            "--tls-key" => self.tls_key = Some(value("a key file")?),
            k if self.keys.take_with(k, value)? => {}
            s if s.starts_with('-') => return Ok(false),
            s => {
                if self.dir.replace(s.to_string()).is_some() {
                    return Err(format!("more than one database directory\n{USAGE}"));
                }
            }
        }
        Ok(true)
    }

    /// Opens the directory or connects to the server.
    pub(crate) fn open(mut self) -> Result<Backend> {
        match (self.tls_cert, self.tls_key) {
            (Some(cert), Some(key)) => {
                let t = self.tls.unwrap_or_default();
                self.tls = Some(
                    t.with_client_certificate_files(cert.as_ref(), key.as_ref())
                        .map_err(|e| format!("--tls-cert: {e}"))?,
                );
            }
            (None, None) => {}
            _ => return Err("--tls-cert and --tls-key go together".into()),
        }
        let mut cfg = self.cfg;
        cfg.tls = self
            .tls
            .map(|t| Arc::new(t) as Arc<dyn nucleus_client::Tls>);
        if self.dir.is_some() && self.remote {
            return Err("give a directory or a server, not both".into());
        }
        let password = self
            .explicit_password
            .or_else(|| std::env::var("NCPASSWORD").ok());
        let ask = password.is_none();
        if let Some(pw) = password {
            cfg.password = Some(pw);
        }
        if cfg.token.is_none() {
            cfg.token = std::env::var("NCTOKEN").ok();
        }
        let ask = ask && cfg.token.is_none();
        Ok(match self.dir {
            Some(dir) => {
                let db = open_local(&dir, &self.keys)?;
                let kv: Arc<dyn nucleus_kv::Kv> = Arc::new(db.clone());
                // Secrets sealed as the server seals them: its key file
                // (none for a database in memory: no secrets kept).
                if dir != MEMORY {
                    // The backups' key, as the server's
                    // (NUCLEUS_BACKUP_KEY_FILE).
                    nucleus_server::backups::load_key(None)?;
                    // The key hierarchy as the server's (§M14.30 K1).
                    // Subjects' keys too (BACKUP TO, FORGET SUBJECT).
                    crate::keys::install(&dir, &kv, self.keys.settings(&dir), None, None)?;
                }
                // -d: a branch of it (PLAN.md §M14.13).
                let data = nucleus_server::branch_of(&kv, &cfg.database)
                    .map_err(|e| format!("{dir}: {}", e.message))?;
                Backend::Local {
                    session: Session::with_registry(data, registry()),
                    db,
                    dir,
                }
            }
            None => Backend::Remote(connect(cfg, ask)?),
        })
    }
}

/// Connects to the server.  Refused the default password where none was
/// given (`--password`, `NCPASSWORD`, `--token`) and asked on a terminal,
/// asks for one there, its echo off, and tries once more — as psql asks
/// (`docker exec -it … nucleus sql` in a server's container, whose
/// password is not the default).
fn connect(mut cfg: Config, ask: bool) -> Result<Client> {
    let failed = |e: &dyn std::fmt::Display, cfg: &Config| {
        format!("cannot connect to {}:{}: {e}", cfg.host, cfg.port)
    };
    match Client::connect(cfg.clone()) {
        Ok(client) => Ok(client),
        Err(nucleus_client::Error::Server(e)) if ask && e.code == "28P01" => {
            let prompt = format!("password for {}: ", cfg.user);
            match nucleus_platform::terminal::read_password(&prompt).map_err(|e| e.to_string())? {
                Some(pw) => {
                    cfg.password = Some(pw);
                    Client::connect(cfg.clone()).map_err(|e| failed(&e, &cfg))
                }
                None => Err(failed(&e, &cfg)),
            }
        }
        Err(e) => Err(failed(&e, &cfg)),
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let mut command = None;
    let mut target = Target::new("ncsql");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
        if target.option(a, &mut value)? {
            continue;
        }
        match a.as_str() {
            "-c" => command = Some(value("a command")?),
            "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            s => return Err(format!("unknown option {s}\n{USAGE}")),
        }
    }
    let backend = target.open()?;
    // Ctrl-C gives up the statement that runs; without one, it leaves.
    nucleus_signals::on_interrupt(give_up)?;
    let mut shell = Shell {
        backend,
        timing: false,
    };
    // Line-buffered on a terminal; buffered into a pipe or a file, as
    // psql's stdio is — a line a `write` costs a statement's printing
    // several system calls.
    let stdout = std::io::stdout();
    let mut out: Box<dyn Write> = if stdout.is_terminal() {
        Box::new(stdout.lock())
    } else {
        Box::new(std::io::BufWriter::new(stdout.lock()))
    };
    let result = match command {
        Some(c) => {
            let ok = if c.trim_start().starts_with('\\') {
                shell.command(c.trim(), &mut out)?.unwrap_or(true)
            } else if mongosh::is_request(&c) {
                shell.run_request(&c, &mut out)?
            } else {
                shell.run_sql(&c, &mut out)?
            };
            if ok {
                Ok(())
            } else {
                Err("the command failed".into())
            }
        }
        None => shell.interactive(&mut out),
    };
    let flushed = out.flush().map_err(|e| e.to_string());
    let closed = shell.backend.close();
    result.and(flushed).and(closed)
}

/// The edition's registry: the built-in module and the embedding
/// providers (`embeddings`: remote APIs; `local-models`: models run in
/// the process).  Built once; building it registers the providers for
/// the process, so local sessions (`nucleus sql <dir>`) have them too.
pub(crate) fn registry() -> std::sync::Arc<nucleus_sql::ext::Registry> {
    static R: std::sync::OnceLock<std::sync::Arc<nucleus_sql::ext::Registry>> =
        std::sync::OnceLock::new();
    R.get_or_init(|| {
        let mut r = nucleus_sql::ext::Registry::builtin();
        r.add(&nucleus_embeddings::Embeddings)
            .expect("the embeddings module registers");
        r.add(&nucleus_local_models::LocalModels)
            .expect("the local-models module registers");
        // Federation's connectors (PLAN.md §M24): files, PostgreSQL,
        // another nucleus, other systems.
        nucleus_files::connect::register(&mut r).expect("the files module registers");
        // (Checked as the options say, §M30 A13; between two nucleus
        // servers TLS 1.3 alone.)
        fn checked(c: &nucleus_client::Check) -> std::io::Result<nucleus_tls::ClientTls> {
            use nucleus_client::Check;
            use nucleus_tls::ClientTls;
            Ok(match c {
                Check::Public => ClientTls::new(),
                Check::Authority(pem) => ClientTls::with_ca_pem(pem.as_bytes())?,
                Check::Pinned(sha256) => ClientTls::pinned(*sha256),
            })
        }
        r.add_connector(std::sync::Arc::new(nucleus_pg_fdw::Postgres::new(
            Some(Box::new(|c| Ok(std::sync::Arc::new(checked(c)?)))),
            Some(std::sync::Arc::new(
                nucleus_tls::ClientTls::without_verification(),
            )),
        )))
        .expect("the pg-fdw module registers");
        r.add_connector(std::sync::Arc::new(nucleus_ncp_fdw::Nucleus::new(Some(
            Box::new(|c| Ok(std::sync::Arc::new(checked(c)?.latest_only()?))),
        ))))
        .expect("the ncp-fdw module registers");
        // Other systems (§M30 A15), their links by one rule.
        let encryption = nucleus_mysql_fdw::Encryption {
            verified: Some(std::sync::Arc::new(|c: &nucleus_client::Check| {
                Ok(std::sync::Arc::new(checked(c)?) as std::sync::Arc<dyn nucleus_client::Tls>)
            })),
            unverified: Some(std::sync::Arc::new(
                nucleus_tls::ClientTls::without_verification(),
            )),
        };
        r.add_connector(std::sync::Arc::new(nucleus_mysql_fdw::connector(
            encryption.clone(),
        )))
        .expect("the mysql-fdw module registers");
        r.add_connector(std::sync::Arc::new(nucleus_clickhouse_fdw::connector(
            encryption.clone(),
        )))
        .expect("the clickhouse-fdw module registers");
        r.add_connector(std::sync::Arc::new(nucleus_odbc_fdw::connector(
            encryption.clone(),
        )))
        .expect("the odbc-fdw module registers");
        r.add_connector(std::sync::Arc::new(nucleus_sqlserver_fdw::connector(
            encryption.clone(),
        )))
        .expect("the sqlserver-fdw module registers");
        r.add_connector(std::sync::Arc::new(nucleus_trino_fdw::connector(
            encryption,
        )))
        .expect("the trino-fdw module registers");
        r.add_view(std::sync::Arc::new(nucleus_server::replication::View))
            .expect("nc_catalog.replication registers");
        r.add_view(std::sync::Arc::new(nucleus_server::cluster::View))
            .expect("nc_catalog.cluster registers");
        r.add_view(std::sync::Arc::new(nucleus_server::kvnode::NodesView))
            .expect("nc_catalog.nodes registers");
        r.add_view(std::sync::Arc::new(nucleus_server::kvnode::RangesView))
            .expect("nc_catalog.cluster_ranges registers");
        r.add_function(
            &["nc_decommission"],
            std::sync::Arc::new(nucleus_server::kvnode::Decommission),
        )
        .expect("nc_decommission registers");
        r.add_function(
            &["nc_place"],
            std::sync::Arc::new(nucleus_server::kvnode::Place),
        )
        .expect("nc_place registers");
        r.add_function(
            &["follower_read_timestamp"],
            std::sync::Arc::new(nucleus_server::kvnode::FollowerReadTimestamp),
        )
        .expect("follower_read_timestamp registers");
        r.add_function(
            &["nc_promote"],
            std::sync::Arc::new(nucleus_server::replication::Promote),
        )
        .expect("nc_promote registers");
        r.add_function(
            &["nc_drop_slot"],
            std::sync::Arc::new(nucleus_server::replication::DropSlot),
        )
        .expect("nc_drop_slot registers");
        std::sync::Arc::new(r)
    })
    .clone()
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`.
pub(crate) fn host_port(h: &str) -> Result<(String, Option<u16>)> {
    if let Some(rest) = h.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p.parse().map_err(|_| "bad port".to_string())?),
            None => None,
        };
        return Ok((host.to_string(), port));
    }
    Ok(match h.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() && !host.contains(':') => {
            (host.to_string(), port.parse().ok())
        }
        _ => (h.to_string(), None),
    })
}
