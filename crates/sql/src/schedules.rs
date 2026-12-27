// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Statements the database runs by itself at their times (`CREATE
//! SCHEDULE`, PLAN.md §M30 A10).
//!
//! Three records: the schedule (`00 32 <name>`, in the catalog), what it
//! is at (`00 33 <id>`: its next time, what runs; `00 33 <id> 01`: until
//! when the one that runs it is heard of), and its runs (`00 34 <id>
//! <number>`).  The last two are not the catalog's: a run is not to have
//! every session read its definitions anew.
//!
//! **Once per time due.**  A run begins by a transaction that moves the
//! schedule to its next time and says who runs it ([`claim`]): of several
//! servers of a cluster that see it due, one commits.  It then says every
//! [`BEAT`] that it still runs.  One not heard of for [`LEASE`] was lost
//! in the middle; whether its statement committed cannot be known, so it
//! is not run again: its run is `unknown`, and the log warns.  On one
//! server, a run left by a process before this one is as lost at once.
//!
//! A statement runs in a session of its own ([`execute`]) as the
//! schedule's owner, with the rights the owner has then, and on the
//! schedule's branch if it names one.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use nucleus_kv::{Kv, KvTxn, MAIN_BRANCH, TxnOptions};

use crate::ast::Statement;
use crate::datetime::{format_timestamp, from_system, parse_interval};
use crate::definitions::{ident, literal};
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::ext::Registry;
use crate::session::{OutColumn, Session, Sink};
use crate::types::{Row, Value};

pub mod cron;

use cron::Cron;

/// Schedules: `00 32 <name>`.
const PREFIX: &[u8] = &[0x00, 0x32];
/// What each is at: `00 33 <id>`.
const STATES: [u8; 2] = [0x00, 0x33];
/// Their runs: `00 34 <id> <number>`.
const RUNS: [u8; 2] = [0x00, 0x34];

/// The version of a schedule's record.
const SCHEDULE_VERSION: u8 = 1;
/// The version of its state's.
const SCHEDULE_STATE_VERSION: u8 = 1;
/// The version of a run's.
const SCHEDULE_RUN_VERSION: u8 = 1;

/// The front end a schedule's session names.
pub const FRONT_END: &str = "schedule";

const SECOND: i64 = 1_000_000;
/// Later than this, a time was missed: no server was there to run it.
const LATE: i64 = 60 * SECOND;
/// How long the one that runs a statement may be silent.
const LEASE: i64 = 60 * SECOND;
/// How often it is heard of.
const BEAT: i64 = 15 * SECOND;
/// How often what is due is looked for, at the least.
const TURN: Duration = Duration::from_secs(1);
/// How long one that stops waits for its runs to end.
const ENDING: Duration = Duration::from_secs(60);
/// The statements a server runs at once, all its databases' together; what
/// is due more waits.
const AT_ONCE: usize = 8;
/// How many of them one database's may be where the server has several:
/// some that never end do not keep the others' from beginning.
const OF_ONE: usize = 6;
/// The runs kept of a schedule, the newest (and none older than
/// `schedule_history`).
const KEPT: u64 = 10_000;
/// How much of an error, of notices a run keeps.
const TEXT: usize = 4000;

/// When a schedule runs.
#[derive(Clone, Debug, PartialEq)]
pub enum When {
    /// `CRON line [TIME ZONE zone]`.
    Cron {
        /// The line, as written.
        line: String,
        /// Its zone.
        zone: String,
    },
    /// `EVERY interval`: counted from when it was made.
    Every {
        /// As written.
        text: String,
        /// In microseconds.
        micros: i64,
    },
}

/// A schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    /// Its name.
    pub name: String,
    /// Its number, the same under every name it has.
    id: u64,
    /// Who it runs as.
    pub owner: String,
    /// When.
    pub when: When,
    /// The branch it runs on (`None`: the main one).
    pub branch: Option<String>,
    /// Whether times missed are made up by one run (`ON MISSED RUN`).
    pub make_up: bool,
    /// `TIME LIMIT`, in microseconds.
    pub limit: Option<i64>,
    /// `SET name = value` for its session.
    pub settings: Vec<(String, String)>,
    /// What it runs.
    pub statement: String,
    /// Whether it does.
    pub enabled: bool,
    /// Why not, where a person did not switch it off.
    pub reason: Option<String>,
    /// When it was made, or its times last changed.
    since: i64,
    /// `COMMENT ON SCHEDULE`.
    pub comment: Option<String>,
}

/// What a schedule is at.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// When it runs next.
    pub next: Option<i64>,
    /// `RUN SCHEDULE`: when, by whom.
    asked: Option<(i64, String)>,
    /// The number of its last run.
    runs: u64,
    /// What runs.
    pub running: Option<Running>,
}

/// A run that goes on.
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    number: u64,
    /// The process that runs it.
    process: u64,
    /// Since when.
    pub since: i64,
}

/// A run, or a time without one.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// Its number, from 1.
    pub number: u64,
    /// The time it was due.
    pub due: i64,
    /// When it began.
    pub started: Option<i64>,
    /// When it ended.
    pub finished: Option<i64>,
    /// How it went.
    pub status: Status,
    /// What it did (`UPDATE 3`).
    pub result: Option<String>,
    /// Its error.
    pub error: Option<(String, String)>,
    /// What the statement said beside.
    pub notices: Option<String>,
    /// Who asked for it (`RUN SCHEDULE`).
    pub asked_by: Option<String>,
    /// The cluster's node that ran it.
    pub node: Option<u64>,
}

/// How a run went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// It goes on.
    Running,
    /// Done.
    Succeeded,
    /// An error.
    Failed,
    /// The one before it still ran.
    Skipped,
    /// No server was there (`ON MISSED SKIP`).
    Missed,
    /// Lost in the middle: done or not.
    Unknown,
}

impl Status {
    const ALL: [Status; 6] = [
        Status::Running,
        Status::Succeeded,
        Status::Failed,
        Status::Skipped,
        Status::Missed,
        Status::Unknown,
    ];

    /// Its name.
    pub fn word(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
            Status::Skipped => "skipped",
            Status::Missed => "missed",
            Status::Unknown => "unknown",
        }
    }
}

// ---------------------------------------------------------------- statements

/// What `CREATE SCHEDULE` says, and `ALTER SCHEDULE` changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// `CRON '…'`.
    pub cron: Option<String>,
    /// `TIME ZONE '…'`.
    pub zone: Option<String>,
    /// `EVERY '…'`.
    pub every: Option<String>,
    /// `ON BRANCH name`.
    pub branch: Option<String>,
    /// `ON MISSED RUN | SKIP`.
    pub make_up: Option<bool>,
    /// `TIME LIMIT '…'`.
    pub limit: Option<String>,
    /// `SET name = value` (`None`: `FROM CURRENT`).
    pub settings: Vec<(String, Option<String>)>,
    /// `AS statement`.
    pub statement: Option<String>,
}

/// A statement about schedules.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// `CREATE SCHEDULE [IF NOT EXISTS] name …`.
    Create(String, Options, bool),
    /// `ALTER SCHEDULE name …`.
    Alter(String, Options),
    /// `ALTER SCHEDULE name RENAME TO new`.
    Rename(String, String),
    /// `ALTER SCHEDULE name OWNER TO role`.
    Owner(String, String),
    /// `ALTER SCHEDULE name ENABLE | DISABLE`.
    Enabled(String, bool),
    /// `COMMENT ON SCHEDULE name IS …`.
    Comment(String, Option<String>),
    /// `RUN SCHEDULE name`.
    Run(String),
    /// `DROP SCHEDULE [IF EXISTS] name, …`.
    Drop(Vec<String>, bool),
}

impl Change {
    /// Its command tag.
    pub fn tag(&self) -> &'static str {
        match self {
            Change::Create(..) => "CREATE SCHEDULE",
            Change::Comment(..) => "COMMENT",
            Change::Run(_) => "RUN SCHEDULE",
            Change::Drop(..) => "DROP SCHEDULE",
            _ => "ALTER SCHEDULE",
        }
    }

    /// Does it.
    pub(crate) fn run(&self, txn: &mut dyn KvTxn, reg: &Registry) -> Result<()> {
        if crate::datetime::current_kv().is_some_and(|kv| kv.branch_name() != MAIN_BRANCH) {
            return Err(Error::feature(
                "schedules are kept on the main branch: a statement about one runs there",
            )
            .with_hint("ON BRANCH name makes one that runs on a branch."));
        }
        match self {
            Change::Create(name, o, if_not_exists) => create(txn, reg, name, o, *if_not_exists),
            Change::Alter(name, o) => alter(txn, reg, name, o),
            Change::Rename(name, to) => {
                let mut s = owned(&*txn, name)?;
                if get(&*txn, to)?.is_some() {
                    return Err(exists(to));
                }
                txn.delete(&key(name))?;
                s.name = to.clone();
                put(txn, &s)
            }
            Change::Owner(name, to) => {
                let mut s = owned(&*txn, name)?;
                crate::schemas::may_be_owner(&*txn, to)?;
                s.owner = to.clone();
                put(txn, &s)
            }
            Change::Enabled(name, on) => {
                let mut s = owned(&*txn, name)?;
                if *on {
                    known_branch(s.branch.as_deref())?;
                }
                s.enabled = *on;
                s.reason = None;
                put(txn, &s)?;
                planned(txn, &s)
            }
            Change::Comment(name, text) => {
                let mut s = owned(&*txn, name)?;
                s.comment = text.clone();
                put(txn, &s)
            }
            Change::Run(name) => ask(txn, name),
            Change::Drop(names, if_exists) => {
                for name in names {
                    if *if_exists && get(&*txn, name)?.is_none() {
                        continue;
                    }
                    let s = owned(&*txn, name)?;
                    txn.delete(&key(name))?;
                    for prefix in [STATES, RUNS] {
                        let all = crate::catalog::scan_prefix(&*txn, &of(prefix, s.id))?;
                        for (k, _) in all {
                            txn.delete(&k)?;
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

fn key(name: &str) -> Vec<u8> {
    [PREFIX, name.as_bytes()].concat()
}

fn of(prefix: [u8; 2], id: u64) -> Vec<u8> {
    [&prefix[..], &id.to_be_bytes()].concat()
}

fn lease_key(id: u64) -> Vec<u8> {
    [&of(STATES, id)[..], &[1]].concat()
}

fn run_key(id: u64, number: u64) -> Vec<u8> {
    [&of(RUNS, id)[..], &number.to_be_bytes()].concat()
}

fn exists(name: &str) -> Error {
    Error::duplicate_object(format!("schedule \"{name}\" already exists"))
}

/// The schedule `name`.
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<Option<Schedule>> {
    txn.get(&key(name))?
        .map(|b| Schedule::decode(&b))
        .transpose()
}

/// Every schedule, by name.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Schedule>> {
    (crate::catalog::scan_prefix(txn, PREFIX)?.iter())
        .map(|(_, v)| Schedule::decode(v))
        .collect()
}

fn put(txn: &mut dyn KvTxn, s: &Schedule) -> Result<()> {
    Ok(txn.put(&key(&s.name), &s.encode())?)
}

/// What `s` is at.
pub fn state(txn: &dyn KvTxn, s: &Schedule) -> Result<State> {
    Ok((txn.get(&of(STATES, s.id))?)
        .map(|b| State::decode(&b))
        .transpose()?
        .unwrap_or_default())
}

fn put_state(txn: &mut dyn KvTxn, id: u64, s: &State) -> Result<()> {
    Ok(txn.put(&of(STATES, id), &s.encode())?)
}

/// The runs of `s`, the oldest first.
pub fn runs(txn: &dyn KvTxn, s: &Schedule) -> Result<Vec<Run>> {
    (crate::catalog::scan_prefix(txn, &of(RUNS, s.id))?.iter())
        .map(|(_, v)| Run::decode(v))
        .collect()
}

/// The last run of `s`.
pub fn last_run(txn: &dyn KvTxn, s: &Schedule, at: &State) -> Result<Option<Run>> {
    txn.get(&run_key(s.id, at.runs))?
        .map(|b| Run::decode(&b))
        .transpose()
}

/// Whether the current role may see `s`: its own (a role's it is a member
/// of too), an administrator any.
fn visible(txn: &dyn KvTxn, s: &Schedule) -> Result<bool> {
    let who = crate::access::current();
    Ok(who.superuser
        || who.user == s.owner
        || crate::roles::effective_for(txn, &who)?.contains(&s.owner))
}

fn owned(txn: &dyn KvTxn, name: &str) -> Result<Schedule> {
    let s = get(txn, name)?
        .ok_or_else(|| Error::undefined_object(format!("schedule \"{name}\" does not exist")))?;
    if !visible(txn, &s)? {
        return Err(Error::insufficient_privilege(format!(
            "must be owner of schedule {name}"
        )));
    }
    // A session under a ceiling would change what runs without it.
    unlimited()?;
    Ok(s)
}

/// `42501` in a session that may do less than its role: what a schedule
/// runs has the whole of the role's rights.
fn unlimited() -> Result<()> {
    if crate::access::current().ceiling != Default::default() {
        return Err(Error::insufficient_privilege(
            "a session limited by a token or an access rule cannot make, change or run a \
             schedule: it runs with all its owner's rights",
        ));
    }
    Ok(())
}

fn known_branch(branch: Option<&str>) -> Result<()> {
    let Some(b) = branch else {
        return Ok(());
    };
    let kv = crate::datetime::current_kv();
    let there = match &kv {
        Some(kv) => kv.branches()?.iter().any(|x| x.name == b),
        None => false,
    };
    if !there {
        return Err(Error::undefined_database(format!(
            "branch \"{b}\" does not exist"
        )));
    }
    Ok(())
}

fn now() -> Result<i64> {
    crate::datetime::clock()
}

impl When {
    /// The first time after `after`, for one counted from `since`.
    fn next(&self, since: i64, after: i64) -> Result<Option<i64>> {
        Ok(match self {
            When::Cron { line, zone } => Cron::parse(line)?.next(&zone_of(zone)?, after),
            When::Every { micros, .. } => (after - since)
                .div_euclid(*micros)
                .checked_add(1)
                .and_then(|n| n.checked_mul(*micros))
                .and_then(|n| n.checked_add(since)),
        })
    }

    fn every(text: &str) -> Result<When> {
        let i = parse_interval(text)?;
        if i.months != 0 {
            return Err(Error::feature("EVERY with months or years").with_hint(
                "Months are not of one length: CRON '0 0 1 * *' runs on the first of each.",
            ));
        }
        let micros = i64::from(i.days) * 86_400 * SECOND + i.micros;
        if micros < SECOND {
            return Err(Error::invalid_parameter(
                "EVERY takes an interval of a second or more",
            ));
        }
        Ok(When::Every {
            text: text.trim().to_string(),
            micros,
        })
    }
}

fn zone_of(name: &str) -> Result<crate::tz::Tz> {
    crate::tz::setting_zone(name)
        .ok_or_else(|| Error::invalid_parameter(format!("time zone \"{name}\" not recognized")))
}

impl Schedule {
    /// Its next `n` times after `after`, in its zone.
    fn times(&self, mut after: i64, n: usize) -> Result<Vec<String>> {
        let tz = match &self.when {
            When::Cron { zone, .. } => zone_of(zone)?,
            When::Every { .. } => crate::tz::session(),
        };
        let mut out = Vec::new();
        while out.len() < n
            && let Some(at) = self.when.next(self.since, after)?
        {
            out.push(crate::tz::with_zone(tz.clone(), || {
                format_timestamp(at, true)
            }));
            after = at;
        }
        Ok(out)
    }

    /// Takes `o` in; whether its times changed.
    fn set(&mut self, txn: &dyn KvTxn, reg: &Registry, o: &Options) -> Result<bool> {
        let when = match (&o.cron, &o.every, &o.zone) {
            (Some(_), Some(_), _) => {
                return Err(Error::syntax("a schedule has CRON or EVERY, not both"));
            }
            (None, Some(e), None) => Some(When::every(e)?),
            (None, Some(_), Some(_)) => {
                return Err(Error::syntax(
                    "TIME ZONE goes with CRON: EVERY counts the time that passes",
                ));
            }
            (None, None, None) => None,
            (cron, None, zone) => {
                let (line, old) = match (&self.when, cron) {
                    (When::Cron { zone, .. }, Some(l)) => (l.clone(), Some(zone.clone())),
                    (_, Some(l)) => (l.clone(), None),
                    (When::Cron { line, .. }, None) => (line.clone(), None),
                    (When::Every { .. }, None) => {
                        return Err(Error::syntax(
                            "TIME ZONE goes with CRON: EVERY counts the time that passes",
                        ));
                    }
                };
                Cron::parse(&line)?;
                let zone = zone.clone().or(old).unwrap_or_else(|| "UTC".into());
                zone_of(&zone)?;
                Some(When::Cron { line, zone })
            }
        };
        if let Some(b) = &o.branch {
            self.branch = Some(b.clone()).filter(|b| b != MAIN_BRANCH && b != "nucleus");
            known_branch(self.branch.as_deref())?;
        }
        if let Some(m) = o.make_up {
            self.make_up = m;
        }
        if let Some(l) = &o.limit {
            self.limit = Some(crate::dbsettings::duration(l)?).filter(|&l| l > 0);
        }
        for (name, value) in &o.settings {
            let value = crate::routines::own_setting(name, value.as_deref(), "schedule")?;
            self.settings.retain(|(k, _)| k != name);
            self.settings.push((name.clone(), value));
        }
        if let Some(text) = &o.statement {
            self.statement = text.clone();
        }
        if o.statement.is_some() || !o.settings.is_empty() {
            self.check(txn, reg)?;
        }
        let changed = when.is_some();
        if let Some(w) = when {
            self.when = w;
            self.since = now()?;
        }
        Ok(changed)
    }

    /// Whether its statement can be run: one, not about a session, writing
    /// no other system; bound, where it reads or writes tables.
    fn check(&self, txn: &dyn KvTxn, reg: &Registry) -> Result<()> {
        let s = self.parsed()?;
        if crate::session::scheduled_never(&s) || matches!(s, Statement::Schedule(_)) {
            return Err(Error::feature(
                "a statement about schedules, its session or its transaction in a schedule",
            )
            .with_hint("Several statements are a procedure's: CREATE PROCEDURE, then CALL."));
        }
        let mut who = crate::access::Who::clone(&crate::access::current());
        who.context.front_end = FRONT_END.into();
        for (k, v) in &self.settings {
            who.settings.insert(k.clone(), v.clone());
        }
        // Its names looked up as they are when it runs, where it does.
        let branch = match (&self.branch, crate::datetime::current_kv()) {
            (Some(b), Some(kv)) => Some(kv.branch(b)?),
            _ => None,
        };
        let there = (branch.as_ref())
            .map(|kv| kv.begin(TxnOptions::read_only()))
            .transpose()?;
        let txn = there.as_deref().unwrap_or(txn);
        // (What the session keeps of the catalog is of its own branch.)
        let bound = || {
            crate::foreign_write::refused(txn, &s)?;
            if matches!(
                s,
                Statement::Query(_)
                    | Statement::Insert { .. }
                    | Statement::Update { .. }
                    | Statement::Delete { .. }
                    | Statement::Merge { .. }
                    | Statement::WithStatement { .. }
                    | Statement::Beside { .. }
                    | Statement::Call { .. }
            ) && crate::session::parameters_checked(txn, reg, &s)? > 0
            {
                return Err(Error::undefined_parameter("there is no parameter $1")
                    .with_hint("Nobody is there to give a schedule's statement one."));
            }
            Ok(())
        };
        crate::access::with_who(&Arc::new(who), || {
            crate::catalog_cache::with(Default::default(), bound).0
        })
    }

    fn parsed(&self) -> Result<Statement> {
        let mut all = crate::parser::parse(&self.statement)?;
        match all.len() {
            1 => Ok(all.remove(0)),
            _ => Err(Error::syntax("a schedule runs one statement")),
        }
    }

    /// The statement that makes it.
    pub fn definition(&self) -> String {
        let mut s = format!("CREATE SCHEDULE {}", ident(&self.name));
        match &self.when {
            When::Cron { line, zone } => {
                s.push_str(&format!(" CRON {}", literal(line)));
                if zone != "UTC" {
                    s.push_str(&format!(" TIME ZONE {}", literal(zone)));
                }
            }
            When::Every { text, .. } => s.push_str(&format!(" EVERY {}", literal(text))),
        }
        if let Some(b) = &self.branch {
            s.push_str(&format!(" ON BRANCH {}", ident(b)));
        }
        if !self.make_up {
            s.push_str(" ON MISSED SKIP");
        }
        if let Some(l) = self.limit {
            s.push_str(&format!(" TIME LIMIT {}", literal(&limit_text(l))));
        }
        for (k, v) in &self.settings {
            s.push_str(&crate::routine_uses::setting_sql(k, v));
        }
        s.push_str(" AS ");
        s.push_str(&self.statement);
        s
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(SCHEDULE_VERSION).str(&self.name).u64(self.id);
        w.str(&self.owner);
        match &self.when {
            When::Cron { line, zone } => w.u8(0).str(line).str(zone),
            When::Every { text, micros } => w.u8(1).str(text).u64(*micros as u64),
        };
        w.opt_str(self.branch.as_deref())
            .u8(u8::from(self.make_up) | u8::from(self.enabled) << 1);
        w.u64(self.limit.unwrap_or(0) as u64)
            .u32(self.settings.len() as u32);
        for (k, v) in &self.settings {
            w.str(k).str(v);
        }
        w.str(&self.statement)
            .opt_str(self.reason.as_deref())
            .u64(self.since as u64)
            .opt_str(self.comment.as_deref());
        w.0
    }

    fn decode(b: &[u8]) -> Result<Schedule> {
        let mut r = Reader::new(b);
        version(r.u8()?, SCHEDULE_VERSION, "a schedule's")?;
        let (name, id, owner) = (r.str()?, r.u64()?, r.str()?);
        let when = match r.u8()? {
            0 => When::Cron {
                line: r.str()?,
                zone: r.str()?,
            },
            _ => When::Every {
                text: r.str()?,
                micros: r.u64()? as i64,
            },
        };
        let branch = r.opt_str()?;
        let flags = r.u8()?;
        let limit = Some(r.u64()? as i64).filter(|&l| l > 0);
        let mut settings = Vec::new();
        for _ in 0..r.u32()? {
            settings.push((r.str()?, r.str()?));
        }
        Ok(Schedule {
            name,
            id,
            owner,
            when,
            branch,
            make_up: flags & 1 != 0,
            enabled: flags & 2 != 0,
            limit,
            settings,
            statement: r.str()?,
            reason: r.opt_str()?,
            since: r.u64()? as i64,
            comment: r.opt_str()?,
        })
    }
}

fn version(found: u8, known: u8, what: &str) -> Result<()> {
    if found != known {
        return Err(Error::internal(format!(
            "{what} record is of version {found}, this release reads {known}"
        )));
    }
    Ok(())
}

/// A time limit as `TIME LIMIT` takes it.
pub fn limit_text(micros: i64) -> String {
    match micros % 1000 {
        0 => format!("{}ms", micros / 1000),
        _ => format!("{micros}us"),
    }
}

impl State {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(SCHEDULE_STATE_VERSION).u64(self.runs);
        put_time(&mut w, self.next);
        put_time(&mut w, self.asked.as_ref().map(|a| a.0));
        w.opt_str(self.asked.as_ref().map(|a| a.1.as_str()));
        put_time(&mut w, self.running.as_ref().map(|r| r.since));
        if let Some(r) = &self.running {
            w.u64(r.number).u64(r.process);
        }
        w.0
    }

    fn decode(b: &[u8]) -> Result<State> {
        let mut r = Reader::new(b);
        version(r.u8()?, SCHEDULE_STATE_VERSION, "a schedule's state's")?;
        let runs = r.u64()?;
        let next = time(&mut r)?;
        let asked = time(&mut r)?.zip(r.opt_str()?);
        let running = match time(&mut r)? {
            Some(since) => Some(Running {
                since,
                number: r.u64()?,
                process: r.u64()?,
            }),
            None => None,
        };
        Ok(State {
            next,
            asked,
            runs,
            running,
        })
    }
}

fn put_time(w: &mut Writer, t: Option<i64>) {
    w.u8(u8::from(t.is_some()));
    if let Some(t) = t {
        w.u64(t as u64);
    }
}

fn time(r: &mut Reader<'_>) -> Result<Option<i64>> {
    Ok(match r.u8()? {
        0 => None,
        _ => Some(r.u64()? as i64),
    })
}

impl Run {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(SCHEDULE_RUN_VERSION).u64(self.number);
        put_time(&mut w, Some(self.due));
        put_time(&mut w, self.started);
        put_time(&mut w, self.finished);
        let status = Status::ALL.iter().position(|s| *s == self.status);
        w.u8(status.unwrap_or(0) as u8)
            .opt_str(self.result.as_deref())
            .opt_str(self.error.as_ref().map(|e| e.0.as_str()))
            .opt_str(self.error.as_ref().map(|e| e.1.as_str()))
            .opt_str(self.notices.as_deref())
            .opt_str(self.asked_by.as_deref())
            .u64(self.node.unwrap_or(0));
        w.0
    }

    fn decode(b: &[u8]) -> Result<Run> {
        let mut r = Reader::new(b);
        version(r.u8()?, SCHEDULE_RUN_VERSION, "a schedule's run's")?;
        Ok(Run {
            number: r.u64()?,
            due: time(&mut r)?.unwrap_or(0),
            started: time(&mut r)?,
            finished: time(&mut r)?,
            status: (Status::ALL.get(r.u8()? as usize).copied())
                .ok_or_else(|| Error::internal("an unknown status of a schedule's run"))?,
            result: r.opt_str()?,
            error: r.opt_str()?.zip(r.opt_str()?),
            notices: r.opt_str()?,
            asked_by: r.opt_str()?,
            node: Some(r.u64()?).filter(|&n| n != 0),
        })
    }
}

fn create(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    name: &str,
    o: &Options,
    if_not_exists: bool,
) -> Result<()> {
    use crate::privileges::{CREATE, Checker, Kind};
    let database = crate::databases::here(&*txn)?;
    Checker::new().require(&*txn, Kind::Database, &database, CREATE, None)?;
    unlimited()?;
    if get(&*txn, name)?.is_some() {
        return match if_not_exists {
            true => Ok(()),
            false => Err(exists(name)),
        };
    }
    if o.cron.is_none() && o.every.is_none() {
        return Err(Error::syntax("a schedule needs CRON or EVERY"));
    }
    let mut id = [0; 8];
    crate::datetime::random_bytes(&mut id)?;
    // Its names are looked up as they are here, now.
    let path = crate::schemas::current_path();
    let settings = match path == crate::schemas::DEFAULT_PATH {
        true => Vec::new(),
        false => vec![(crate::schemas::SEARCH_PATH.to_string(), path)],
    };
    let mut s = Schedule {
        name: name.to_string(),
        id: u64::from_be_bytes(id),
        owner: crate::access::current().user.clone(),
        // (Replaced: one of the two is given.)
        when: When::Every {
            text: String::new(),
            micros: 0,
        },
        branch: None,
        make_up: true,
        limit: None,
        settings,
        statement: String::new(),
        enabled: true,
        reason: None,
        since: now()?,
        comment: None,
    };
    s.set(&*txn, reg, o)?;
    put(txn, &s)?;
    planned(txn, &s)?;
    told(&s)
}

fn alter(txn: &mut dyn KvTxn, reg: &Registry, name: &str, o: &Options) -> Result<()> {
    let mut s = owned(&*txn, name)?;
    // (What it runs is run as its owner: bound with the owner's rights.)
    let who = crate::access::current().lent(&*txn, &s.owner)?;
    let changed = crate::access::with_who(&Arc::new(who), || s.set(&*txn, reg, o))?;
    put(txn, &s)?;
    if changed {
        planned(txn, &s)?;
        told(&s)?;
    }
    Ok(())
}

/// Writes when `s` runs next, from now on.
fn planned(txn: &mut dyn KvTxn, s: &Schedule) -> Result<()> {
    let mut at = state(&*txn, s)?;
    at.next = match s.enabled {
        true => s.when.next(s.since, now()?)?,
        false => None,
    };
    put_state(txn, s.id, &at)
}

/// Says when `s` runs next.
fn told(s: &Schedule) -> Result<()> {
    if s.enabled {
        let times = s.times(now()?, 3)?.join(", ");
        crate::notices::send(
            crate::notices::Level::Notice,
            Error::with_state("00000", format!("schedule \"{}\" runs at {times}", s.name)),
        );
    }
    Ok(())
}

/// `RUN SCHEDULE`: at the server's next turn, whether it is on or not.
fn ask(txn: &mut dyn KvTxn, name: &str) -> Result<()> {
    let s = owned(&*txn, name)?;
    known_branch(s.branch.as_deref())?;
    let mut at = state(&*txn, &s)?;
    if at.running.is_some() || at.asked.is_some() {
        return Err(Error::object_in_use(format!(
            "schedule \"{name}\" is running"
        )));
    }
    at.asked = Some((now()?, crate::access::current().user.clone()));
    put_state(txn, s.id, &at)
}

/// The schedules of `role`, as `DROP ROLE` names them.
pub fn owned_by(txn: &dyn KvTxn, role: &str) -> Result<Vec<String>> {
    Ok(all(txn)?
        .into_iter()
        .filter(|s| s.owner == role)
        .map(|s| format!("schedule {}", s.name))
        .collect())
}

/// Schedules of `from` become `to`'s (a renamed role).
pub fn rename_owner(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    for mut s in all(&*txn)? {
        if s.owner == from {
            s.owner = to.to_string();
            put(txn, &s)?;
        }
    }
    Ok(())
}

/// Branch `name` is dropped: its schedules are switched off, for good — one
/// made later under its name is another.  They are kept on `main`; their
/// names.
pub(crate) fn branch_dropped(main: &Arc<dyn Kv>, name: &str) -> Result<Vec<String>> {
    let gone = again(main, |txn| {
        let mut gone = Vec::new();
        for mut s in all(&*txn)? {
            if s.branch.as_deref() != Some(name) || !s.enabled {
                continue;
            }
            s.enabled = false;
            s.reason = Some(format!("branch \"{name}\" was dropped"));
            put(txn, &s)?;
            let mut at = state(&*txn, &s)?;
            (at.next, at.asked) = (None, None);
            put_state(txn, s.id, &at)?;
            gone.push(s.name);
        }
        Ok(gone)
    })?;
    if !gone.is_empty() {
        nucleus_platform::log!(
            "nucleus: branch \"{name}\" was dropped: its schedules are off: {}",
            gone.join(", ")
        );
    }
    Ok(gone)
}

// ---------------------------------------------------------------- they run

/// `f` in a transaction of `kv`, again where another came between.
fn again<T>(kv: &Arc<dyn Kv>, f: impl Fn(&mut dyn KvTxn) -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        let mut txn = kv.begin(TxnOptions::default())?;
        let r = f(txn.as_mut()).and_then(|v| {
            txn.commit()?;
            Ok(v)
        });
        match r {
            Err(e) if e.code == "40001" && attempt < 40 => {
                attempt += 1;
                kv.back_off(attempt);
            }
            r => return r,
        }
    }
}

/// A run to do.
#[derive(Clone, Debug)]
struct Job {
    schedule: Schedule,
    number: u64,
}

/// What a schedule needs at `now`: to be looked at by [`claim`].
fn wants(s: &Schedule, at: &State, now: i64) -> bool {
    at.asked.is_some() || s.enabled && at.next.is_some_and(|n| n <= now)
}

/// This process as a turn begins.
struct Me {
    process: u64,
    /// Whether it has the database alone: one server, no cluster.
    alone: bool,
    /// The runs it has: of which schedule, their numbers.
    active: Vec<(u64, u64)>,
}

/// What a turn did about a schedule.
#[derive(Default)]
struct Done {
    /// The run it began: to do.
    job: Option<Job>,
    /// A time without a run: skipped, missed.
    without: Option<Status>,
    /// The run before was lost.
    lost: bool,
}

/// Whether the process that runs `r` of schedule `id` is lost at `now`.
fn lost(txn: &dyn KvTxn, id: u64, r: &Running, now: i64, me: &Me) -> Result<bool> {
    // (One of its own whose beginning or end it could not write.)
    if r.process == me.process {
        return Ok(!me.active.contains(&(id, r.number)));
    }
    if me.alone {
        return Ok(true);
    }
    let heard = match txn.get(&lease_key(id))? {
        Some(b) if b.len() == 8 => i64::from_be_bytes(b[..8].try_into().expect("8")),
        _ => r.since,
    };
    Ok(now - heard > LEASE)
}

/// What there is to do with schedule `name` at `now`, done in one
/// transaction: a lost run told, a time that cannot be kept told, a run
/// begun (`room`: whether there is room for one) — for the caller to do.
fn claim(txn: &mut dyn KvTxn, name: &str, now: i64, me: &Me, room: bool) -> Result<Done> {
    let mut done = Done::default();
    let Some(s) = get(&*txn, name)? else {
        return Ok(done);
    };
    let mut at = state(&*txn, &s)?;
    let before = at.clone();
    if let Some(r) = &at.running
        && lost(&*txn, s.id, r, now, me)?
    {
        if let Some(b) = txn.get(&run_key(s.id, r.number))? {
            let mut run = Run::decode(&b)?;
            run.status = Status::Unknown;
            txn.put(&run_key(s.id, r.number), &run.encode())?;
        }
        at.running = None;
        done.lost = true;
    }
    let mut run = Run {
        number: at.runs + 1,
        due: now,
        started: None,
        finished: None,
        status: Status::Skipped,
        result: None,
        error: None,
        notices: None,
        asked_by: None,
        node: crate::sessions::node(),
    };
    let due = at.next.filter(|&n| s.enabled && n <= now);
    let mut told = false;
    if at.running.is_some() {
        // (One asked for waits for it.)
        if let Some(due) = due {
            run.due = due;
            told = true;
        }
    } else if let Some((_, by)) = at.asked.clone().filter(|_| room) {
        run.asked_by = Some(by);
        run.status = Status::Running;
        at.asked = None;
        told = true;
    } else if let Some(due) = due {
        run.due = due;
        if now - due > LATE && !s.make_up {
            run.status = Status::Missed;
            told = true;
        } else if room {
            run.status = Status::Running;
            told = true;
        }
    }
    let begins = told && run.status == Status::Running;
    if told {
        if run.asked_by.is_none() {
            at.next = s.when.next(s.since, now)?;
        }
        at.runs = run.number;
        if begins {
            run.started = Some(now);
            at.running = Some(Running {
                number: run.number,
                process: me.process,
                since: now,
            });
            txn.put(&lease_key(s.id), &now.to_be_bytes())?;
        } else {
            run.node = None;
        }
        txn.put(&run_key(s.id, run.number), &run.encode())?;
    }
    if at != before {
        put_state(txn, s.id, &at)?;
    }
    if begins {
        done.job = Some(Job {
            schedule: s,
            number: run.number,
        });
    } else if told {
        done.without = Some(run.status);
    }
    Ok(done)
}

/// How a run ended.
struct Outcome {
    result: Result<String>,
    notices: Option<String>,
}

/// Writes that run `number` of `s` ended so, and lets old runs go.
fn finish(kv: &Arc<dyn Kv>, job: &Job, me: u64, o: &Outcome) -> Result<()> {
    let id = job.schedule.id;
    again(kv, |txn| {
        let now = from_system(kv.wall_clock());
        // (Dropped meanwhile: nobody asks.)
        let Some(b) = txn.get(&run_key(id, job.number))? else {
            return Ok(());
        };
        let mut run = Run::decode(&b)?;
        run.finished = Some(now);
        run.notices = o.notices.clone();
        match &o.result {
            Ok(tag) => {
                run.status = Status::Succeeded;
                run.result = Some(tag.clone());
            }
            Err(e) => {
                run.status = Status::Failed;
                run.error = Some((e.code.to_string(), cut(&e.message)));
            }
        }
        txn.put(&run_key(id, job.number), &run.encode())?;
        let mut at = state(&*txn, &job.schedule)?;
        if (at.running.as_ref()).is_some_and(|r| r.number == job.number && r.process == me) {
            at.running = None;
            put_state(txn, id, &at)?;
            txn.delete(&lease_key(id))?;
        }
        prune(txn, id, job.number, now)
    })
}

/// Deletes the runs of schedule `id` past `schedule_history`, and past
/// [`KEPT`]: a few at a time, each time one ends.
fn prune(txn: &mut dyn KvTxn, id: u64, last: u64, now: i64) -> Result<()> {
    let keep = crate::dbsettings::get(&*txn, crate::dbsettings::SCHEDULE_HISTORY)?;
    let since = match keep.eq_ignore_ascii_case("infinity") {
        true => i64::MIN,
        false => now.saturating_sub(crate::dbsettings::duration(&keep)?),
    };
    let start = of(RUNS, id);
    let end = nucleus_kv::prefix_end(&start).expect("a prefix with an end");
    let mut gone = Vec::new();
    {
        use std::ops::Bound;
        let old = txn.scan(Bound::Included(&start[..]), Bound::Excluded(&end[..]))?;
        for e in old.take(100) {
            let (k, v) = e?;
            let r = Run::decode(&v)?;
            if r.number + KEPT > last && r.due >= since || r.status == Status::Running {
                break;
            }
            gone.push(k);
        }
    }
    for k in gone {
        txn.delete(&k)?;
    }
    Ok(())
}

fn cut(s: &str) -> String {
    match s.char_indices().nth(TEXT) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Counts a statement's rows.
#[derive(Default)]
struct Count(Option<u64>);

impl Sink for Count {
    fn columns(&mut self, _: &[OutColumn]) -> Result<()> {
        self.0 = Some(0);
        Ok(())
    }

    fn row(&mut self, _: Row) -> Result<ControlFlow<()>> {
        *self.0.get_or_insert(0) += 1;
        Ok(ControlFlow::Continue(()))
    }
}

/// Runs the statement of `job`, as its owner, on its branch.
fn execute(
    kv: &Arc<dyn Kv>,
    reg: &Arc<Registry>,
    job: &Job,
    begun: impl FnOnce(Arc<crate::cancel::Requests>),
) -> Outcome {
    let s = &job.schedule;
    let mut notices = None;
    let run = || -> Result<String> {
        let over = match &s.branch {
            None => Arc::clone(kv),
            Some(b) => match kv.branch(b) {
                Ok(k) => k,
                Err(e) => {
                    if !kv.branches()?.iter().any(|x| x.name == *b) {
                        branch_dropped(kv, b)?;
                        return Err(Error::undefined_database(format!(
                            "branch \"{b}\" does not exist"
                        )));
                    }
                    return Err(e.into());
                }
            },
        };
        let mut session = Session::with_registry(over, Arc::clone(reg));
        session.run_as(&s.owner)?;
        begun(Arc::clone(session.requests()));
        for (k, v) in &s.settings {
            session.execute(crate::routine_uses::setting_sql(k, v).trim())?;
        }
        if let Some(l) = s.limit {
            session.execute(&format!(
                "SET statement_timeout = {}",
                literal(&limit_text(l))
            ))?;
        }
        let stmt = s.parsed()?;
        // A statement that is one transaction was taken back whole where
        // another came between; what commits on its way is not repeated.
        let whole = !matches!(stmt, Statement::Call { .. } | Statement::Do { .. });
        let mut attempt = 0;
        loop {
            let _running = session.requests().begin();
            session.note_text(&s.statement);
            let mut count = Count::default();
            let r = session.run_into(&stmt, &[], &mut count);
            let said: Vec<String> = (session.take_notices().iter())
                .take(100)
                .map(|n| format!("{}: {}", n.level.name(), n.says.message))
                .collect();
            notices = (!said.is_empty()).then(|| cut(&said.join("\n")));
            match r {
                Err(e) if e.code == "40001" && whole && attempt < 20 => {
                    attempt += 1;
                    kv.back_off(attempt);
                }
                r => {
                    return r.map(|tag| match count.0 {
                        Some(1) => "1 row".into(),
                        Some(n) => format!("{n} rows"),
                        None => tag,
                    });
                }
            }
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(Error::internal("the schedule's statement panicked")));
    Outcome { result, notices }
}

/// What a runner does now.
#[derive(Default)]
struct Work {
    stop: bool,
    active: Vec<Active>,
}

/// A run of this process that goes on.
struct Active {
    /// Its schedule and its number.
    run: (u64, u64),
    /// The session's requests, once it is there.
    requests: Option<Arc<crate::cancel::Requests>>,
    /// When it was last told of.
    told: i64,
}

/// The thread that runs a database's schedules, until it is dropped or
/// [`stop`](Runner::stop)ped.
pub struct Runner {
    work: Arc<(Mutex<Work>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Runner {
    /// Stops it: what runs is stopped, and recorded so.
    pub fn stop(&mut self) {
        {
            let mut w = lock(&self.work);
            w.stop = true;
            for r in w.active.iter().filter_map(|a| a.requests.as_ref()) {
                r.end();
            }
            self.work.1.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock(w: &Arc<(Mutex<Work>, Condvar)>) -> std::sync::MutexGuard<'_, Work> {
    w.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs the schedules of database `kv` (a server's, one of a cluster's, an
/// embedded one where asked) until the [`Runner`] is dropped.  Nothing on a
/// replica, while it is one.  `alone`: no other server runs any of them (it
/// is no cluster's), so what another process left running is lost at once.
pub fn serve(kv: Arc<dyn Kv>, reg: Arc<Registry>, alone: bool) -> Runner {
    crate::metrics::register();
    let work: Arc<(Mutex<Work>, Condvar)> = Arc::default();
    let mut me = [0; 8];
    kv.random_bytes(&mut me);
    let me = Me {
        process: u64::from_be_bytes(me),
        alone,
        active: Vec::new(),
    };
    let mine = Arc::clone(&work);
    let share = Arc::new(Sharer::new(&kv));
    let thread = std::thread::spawn(move || {
        let mut said = None;
        loop {
            let wait = match kv.is_replica() {
                true => Ok(TURN),
                false => turn(&kv, &reg, &mine, &me, &share),
            };
            // (The same trouble told once.)
            let wait = match wait {
                Ok(w) => {
                    said = None;
                    w
                }
                // (Read while another server wrote: read again.)
                Err(e) if e.code == "40001" => TURN / 10,
                Err(e) => {
                    if said.as_ref() != Some(&e.message) {
                        nucleus_platform::log!("nucleus: schedules: {}", e.message);
                        said = Some(e.message);
                    }
                    TURN
                }
            };
            let (w, _) = (mine.1)
                .wait_timeout_while(lock(&mine), wait, |w| !w.stop)
                .unwrap_or_else(|e| e.into_inner());
            if w.stop {
                break;
            }
        }
        // What runs was stopped: its end is written before the database
        // closes.
        let (w, _) = (mine.1)
            .wait_timeout_while(lock(&mine), ENDING, |w| !w.active.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        if !w.active.is_empty() {
            nucleus_platform::log!("nucleus: a schedule's run has not ended, and is left");
        }
    });
    Runner {
        work,
        thread: Some(thread),
    }
}

/// What one database of a server has of the places its schedules share.
#[derive(Clone, Copy, Default)]
struct Share {
    /// Its runs that go on.
    active: usize,
    /// Something of it is due and found no place.
    waits: bool,
}

/// A server's databases, by their number.
type Shares = BTreeMap<u64, Share>;

/// Whether database `of` may begin one more: there is a place, and one is
/// left for each other database that waits and has fewer.
fn may_begin(shares: &Shares, of: u64) -> bool {
    let mine = shares.get(&of).map_or(0, |s| s.active);
    let taken: usize = shares.values().map(|s| s.active).sum();
    let before = shares
        .iter()
        .filter(|(id, s)| **id != of && s.waits && s.active < mine)
        .count();
    let most = if shares.len() > 1 { OF_ONE } else { AT_ONCE };
    mine < most && taken + before < AT_ONCE
}

/// The shares of the servers of this process, by their home's instance.
fn shares() -> std::sync::MutexGuard<'static, HashMap<u64, Shares>> {
    static ALL: OnceLock<Mutex<HashMap<u64, Shares>>> = OnceLock::new();
    ALL.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A database's place among those, while its schedules are run.
struct Sharer {
    home: u64,
    id: u64,
}

impl Sharer {
    fn new(kv: &Arc<dyn Kv>) -> Self {
        let home = crate::databases::home_of(kv.instance());
        let s = Sharer {
            home: home.map_or_else(|| kv.database_instance(), |h| h.database_instance()),
            id: crate::databases::number(kv.instance()),
        };
        (shares().entry(s.home).or_default()).insert(s.id, Share::default());
        s
    }

    fn change<T>(&self, f: impl FnOnce(&mut Shares) -> T) -> T {
        f(shares().entry(self.home).or_default())
    }

    /// A place taken, if there is one.
    fn take(&self) -> bool {
        self.change(|all| {
            let may = may_begin(all, self.id);
            if may {
                all.entry(self.id).or_default().active += 1;
            }
            may
        })
    }

    /// One given back.
    fn give(&self) {
        self.change(|all| {
            if let Some(s) = all.get_mut(&self.id) {
                s.active = s.active.saturating_sub(1);
            }
        });
    }

    fn waits(&self, waits: bool) {
        self.change(|all| all.entry(self.id).or_default().waits = waits);
    }
}

impl Drop for Sharer {
    fn drop(&mut self) {
        let mut all = shares();
        if let Some(s) = all.get_mut(&self.home) {
            s.remove(&self.id);
            if s.is_empty() {
                all.remove(&self.home);
            }
        }
    }
}

/// Begins what is due; how long until something may be.
fn turn(
    kv: &Arc<dyn Kv>,
    reg: &Arc<Registry>,
    work: &Arc<(Mutex<Work>, Condvar)>,
    me: &Me,
    share: &Arc<Sharer>,
) -> Result<Duration> {
    if crate::budget::stopping() {
        return Ok(TURN);
    }
    let now = from_system(kv.wall_clock());
    let mut look = Vec::new();
    let mut soonest = i64::MAX;
    // (Before anything is read: one that ends meanwhile has written so.)
    let mut me = Me {
        active: lock(work).active.iter().map(|a| a.run).collect(),
        ..*me
    };
    {
        let txn = kv.begin(TxnOptions::read_only())?;
        for s in all(&*txn)? {
            let at = state(&*txn, &s)?;
            let gone = match &at.running {
                Some(r) => lost(&*txn, s.id, r, now, &me)?,
                None => false,
            };
            if gone || wants(&s, &at, now) {
                look.push(s.name.clone());
            } else if let Some(n) = at.next.filter(|_| s.enabled) {
                soonest = soonest.min(n - now);
            }
        }
    }
    // One in trouble holds up no other.
    let mut trouble = Ok(());
    let mut waits = false;
    for name in look {
        me.active = lock(work).active.iter().map(|a| a.run).collect();
        let room = share.take();
        let done = kv.begin(TxnOptions::default()).map_err(Error::from);
        let done = done.and_then(|mut txn| {
            let done = claim(txn.as_mut(), &name, now, &me, room)?;
            txn.commit()?;
            Ok(done)
        });
        if room && !matches!(&done, Ok(Done { job: Some(_), .. })) {
            share.give();
        }
        let done = match done {
            Ok(d) => d,
            // Another server's turn came first.
            Err(e) if e.code == "40001" => continue,
            Err(e) => {
                trouble = Err(e);
                continue;
            }
        };
        waits |= !room && done.without.is_none();
        if done.lost {
            crate::metrics::SCHEDULE_RUNS.inc(Status::Unknown.word());
            nucleus_platform::log!(
                "nucleus: WARNING: schedule \"{name}\": the server that ran it was lost in the \
                 middle: whether its statement was done is not known, and it is not run again"
            );
        }
        if let Some(s) = done.without {
            crate::metrics::SCHEDULE_RUNS.inc(s.word());
        }
        if let Some(job) = done.job {
            start(kv, reg, work, me.process, job, now, share);
        }
    }
    share.waits(waits);
    // Those that run are heard of.
    let due: Vec<u64> = (lock(work).active.iter_mut())
        .filter(|a| now - a.told >= BEAT)
        .map(|a| {
            a.told = now;
            a.run.0
        })
        .collect();
    if !me.alone {
        for id in due {
            again(kv, |txn| {
                // (Not where it ended meanwhile.)
                if txn.get(&lease_key(id))?.is_some() {
                    txn.put(&lease_key(id), &now.to_be_bytes())?;
                }
                Ok(())
            })?;
        }
    }
    trouble?;
    Ok(TURN.min(Duration::from_micros(soonest.max(1_000) as u64)))
}

/// Runs `job` on a thread of its own.
fn start(
    kv: &Arc<dyn Kv>,
    reg: &Arc<Registry>,
    work: &Arc<(Mutex<Work>, Condvar)>,
    me: u64,
    job: Job,
    now: i64,
    share: &Arc<Sharer>,
) {
    let run = (job.schedule.id, job.number);
    lock(work).active.push(Active {
        run,
        requests: None,
        told: now,
    });
    let (kv, reg, work) = (Arc::clone(kv), Arc::clone(reg), Arc::clone(work));
    let share = Arc::clone(share);
    std::thread::spawn(move || {
        let name = &job.schedule.name;
        let o = execute(&kv, &reg, &job, |requests| {
            let mut w = lock(&work);
            if w.stop {
                requests.end();
            }
            if let Some(a) = w.active.iter_mut().find(|a| a.run == run) {
                a.requests = Some(requests);
            }
        });
        crate::metrics::SCHEDULE_RUNS.inc(match &o.result {
            Ok(_) => Status::Succeeded.word(),
            Err(_) => Status::Failed.word(),
        });
        if let Err(e) = &o.result {
            nucleus_platform::log!(
                "nucleus: schedule \"{name}\" failed: {} ({})",
                e.message,
                e.code
            );
        }
        if let Err(e) = finish(&kv, &job, me, &o) {
            nucleus_platform::log!(
                "nucleus: schedule \"{name}\": its run's end could not be recorded: {}",
                e.message
            );
        }
        share.give();
        let mut w = lock(&work);
        w.active.retain(|a| a.run != run);
        work.1.notify_all();
    });
}

/// Rows of `nc_catalog.schedules`.
pub(crate) fn rows(txn: &dyn KvTxn) -> Result<Vec<Row>> {
    let text = |s: &str| Value::Text(s.into());
    let opt = |s: Option<&str>| s.map_or(Value::Null, text);
    let time = |t: Option<i64>| t.map_or(Value::Null, Value::TimestampTz);
    let mut out = Vec::new();
    for s in here(txn)? {
        let at = state(txn, &s)?;
        let last = last_run(txn, &s, &at)?;
        let (cron, zone, every) = match &s.when {
            When::Cron { line, zone } => (Some(line), Some(zone), None),
            When::Every { text, .. } => (None, None, Some(text)),
        };
        out.push(vec![
            text(&s.name),
            opt(cron.map(String::as_str)),
            opt(zone.map(String::as_str)),
            opt(every.map(String::as_str)),
            text(s.branch.as_deref().unwrap_or(MAIN_BRANCH)),
            text(if s.make_up { "run" } else { "skip" }),
            s.limit.map_or(Value::Null, |l| text(&limit_text(l))),
            text(&s.statement),
            Value::Bool(s.enabled),
            opt(s.reason.as_deref()),
            time(at.next),
            time(at.running.as_ref().map(|r| r.since)),
            time(last.as_ref().map(|r| r.started.unwrap_or(r.due))),
            opt(last.as_ref().map(|r| r.status.word())),
            text(&s.owner),
            text(&s.definition()),
            opt(s.comment.as_deref()),
        ]);
    }
    Ok(out)
}

/// The schedules the current role may see: on a branch none, for they are
/// the main one's.
pub(crate) fn here(txn: &dyn KvTxn) -> Result<Vec<Schedule>> {
    if crate::datetime::current_kv().is_some_and(|kv| kv.branch_name() != MAIN_BRANCH) {
        return Ok(Vec::new());
    }
    let mut out = all(txn)?;
    let mut e = Ok(());
    out.retain(|s| {
        visible(txn, s).unwrap_or_else(|x| {
            e = Err(x);
            false
        })
    });
    e.map(|()| out)
}

/// Rows of `nc_catalog.schedule_runs`.
pub(crate) fn run_rows(txn: &dyn KvTxn) -> Result<Vec<Row>> {
    let opt = |s: Option<&str>| s.map_or(Value::Null, |s| Value::Text(s.into()));
    let time = |t: Option<i64>| t.map_or(Value::Null, Value::TimestampTz);
    let mut out = Vec::new();
    for s in here(txn)? {
        for r in runs(txn, &s)? {
            out.push(vec![
                Value::Text(s.name.as_str().into()),
                Value::Int(r.number as i64),
                Value::Text(r.status.word().into()),
                time(Some(r.due)),
                time(r.started),
                time(r.finished),
                opt(r.result.as_deref()),
                opt(r.error.as_ref().map(|e| e.0.as_str())),
                opt(r.error.as_ref().map(|e| e.1.as_str())),
                opt(r.notices.as_deref()),
                opt(r.asked_by.as_deref()),
                r.node.map_or(Value::Null, |n| Value::Int(n as i64)),
            ]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_read_back() {
        let mut s = Schedule {
            name: "n".into(),
            id: 7,
            owner: "o".into(),
            when: When::Cron {
                line: "0 3 * * *".into(),
                zone: "Europe/Budapest".into(),
            },
            branch: Some("b".into()),
            make_up: false,
            limit: Some(1_500_000),
            settings: vec![("search_path".into(), "a, b".into())],
            statement: "CALL f()".into(),
            enabled: false,
            reason: Some("r".into()),
            since: -5,
            comment: None,
        };
        assert_eq!(Schedule::decode(&s.encode()).unwrap(), s);
        s.when = When::every("90 minutes").unwrap();
        (s.make_up, s.limit) = (true, None);
        assert_eq!(Schedule::decode(&s.encode()).unwrap(), s);
        for running in [None, Some((1, 2, -3))] {
            let at = State {
                next: running.map(|r| r.2),
                asked: running.map(|_| (4, "a".into())),
                runs: 9,
                running: running.map(|(number, process, since)| Running {
                    number,
                    process,
                    since,
                }),
            };
            assert_eq!(State::decode(&at.encode()).unwrap(), at);
        }
        for status in Status::ALL {
            let r = Run {
                number: 3,
                due: -1,
                started: None,
                finished: Some(4),
                status,
                result: Some("x".into()),
                error: Some(("22012".into(), "m".into())),
                notices: None,
                asked_by: Some("u".into()),
                node: Some(2),
            };
            assert_eq!(Run::decode(&r.encode()).unwrap(), r);
        }
    }

    /// Of several servers one begins what is due; one silent for a minute
    /// is lost, one heard of is not.
    #[test]
    fn claims() {
        let kv: Arc<dyn Kv> = Arc::new(
            nucleus_kv::Database::open_in_memory(nucleus_kv::Options::in_memory()).unwrap(),
        );
        let mut s = Session::new(Arc::clone(&kv));
        s.execute("CREATE SCHEDULE q EVERY '10 s' AS SELECT 1")
            .unwrap();
        let start = from_system(kv.wall_clock());
        let of = |process| Me {
            process,
            alone: false,
            active: Vec::new(),
        };
        let claimed = |me: &Me, at: i64| {
            again(&kv, |txn| claim(txn, "q", start + at * SECOND, me, true)).unwrap()
        };
        // Both see it due; the second's transaction does not commit.
        let mut one = kv.begin(TxnOptions::default()).unwrap();
        let mut two = kv.begin(TxnOptions::default()).unwrap();
        for (txn, me) in [(&mut one, of(1)), (&mut two, of(2))] {
            let done = claim(txn.as_mut(), "q", start + 11 * SECOND, &me, true).unwrap();
            assert!(done.job.is_some());
        }
        one.commit().unwrap();
        assert!(two.commit().is_err());
        // It runs: the next time is skipped, by whoever sees it.
        let done = claimed(&of(2), 21);
        assert!(done.job.is_none() && !done.lost);
        assert_eq!(done.without, Some(Status::Skipped));
        assert!(!claimed(&of(2), 70).lost);
        // Not heard of since it began.
        let done = claimed(&of(2), 72);
        assert!(done.lost && done.job.is_none());
        assert!(claimed(&of(2), 82).job.is_some());
        // One that no longer runs what it says it does is lost at once.
        let done = claimed(&of(2), 83);
        assert!(done.lost && done.job.is_none());
    }

    #[test]
    fn databases_share_the_places() {
        let of = |all: &[(u64, usize, bool)]| -> Shares {
            all.iter()
                .map(|&(id, active, waits)| (id, Share { active, waits }))
                .collect()
        };
        // Alone it has them all.
        assert!(may_begin(&of(&[(0, 7, false)]), 0));
        assert!(!may_begin(&of(&[(0, 8, false)]), 0));
        // Beside another not, though that one does nothing.
        assert!(may_begin(&of(&[(0, 5, false), (1, 0, false)]), 0));
        assert!(!may_begin(&of(&[(0, 6, false), (1, 0, false)]), 0));
        assert!(may_begin(&of(&[(0, 6, true), (1, 1, false)]), 1));
        // All together no more than one alone.
        assert!(!may_begin(&of(&[(0, 5, false), (1, 3, true)]), 1));
        // The last place is the one's that waits with fewer.
        let last = of(&[(0, 5, true), (1, 2, true), (2, 0, true)]);
        assert!(!may_begin(&last, 0));
        assert!(!may_begin(&last, 1));
        assert!(may_begin(&last, 2));
    }

    #[test]
    fn every_so_often() {
        let w = When::every("15 minutes").unwrap();
        let m = 60 * SECOND;
        assert_eq!(w.next(m, m).unwrap(), Some(16 * m));
        assert_eq!(w.next(m, 16 * m).unwrap(), Some(31 * m));
        assert_eq!(w.next(m, 100 * m).unwrap(), Some(106 * m));
        assert_eq!(When::every("1 month").unwrap_err().code, "0A000");
        assert_eq!(When::every("10 ms").unwrap_err().code, "22023");
        assert_eq!(When::every("-1 day").unwrap_err().code, "22023");
    }
}
