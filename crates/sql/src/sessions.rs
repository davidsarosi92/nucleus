// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The sessions a front end admitted (PLAN.md §M14.25), for
//! `nc_catalog.sessions`: who each is, where it connected from and how,
//! the access rule that admitted it, its ceiling and its active roles —
//! fixed at login, the current role following `SET ROLE`.
//!
//! The list lives in the process, by database (a process may serve
//! several); an administrator, and a member of a role `monitor_roles`
//! names, sees every session of their branch — of every branch, on the
//! main one: another branch's administrator is one there only —, anyone
//! else their own login's.
//!
//! **What each does** (gh #69; PostgreSQL's `pg_stat_activity`, by its
//! documentation): the statement it runs or ran last, since when, and its
//! transaction ([`crate::cancel::Requests::doing`]).  A statement's text
//! may hold values, so it is shown to who sees every session and to its
//! own person alone: a login shared by many — by tokens, or an identity
//! provider's claims — is not one person.
//!
//! **Stopping one**: `nc_cancel_statement(session [, statement])` and
//! `nc_end_session(session)`, for an administrator and the session's own
//! person; both recorded in the audit log.  Statements are numbered in
//! their session, so that one named with its number is stopped alone: a
//! cancellation that comes late does not stop the statement after it, as
//! `pg_cancel_backend` may.  On a cluster's node the number's upper bits
//! are the node's, so another node's is told as that and never taken for
//! one of this node's.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use nucleus_kv::{Kv, KvTxn};

use crate::access::Who;
use crate::cancel::{Doing, Requests};
use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, CallContext, Registry, Returns, ScalarFunction, Signature, Volatility,
};
use crate::types::{DataType, Value};

/// A session, as `nc_catalog.sessions` shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Its number (unique in the process, and in a cluster).
    pub id: u64,
    /// The role it acts as (`current_user`).
    pub user: String,
    /// The role it logged in as.
    pub session_user: String,
    /// Where and how it connected.
    pub context: crate::access::Context,
    /// The access rule that admitted it.
    pub rule: Option<String>,
    /// Its ceiling: read only.
    pub read_only: bool,
    /// Its ceiling: only what this role may do as well.
    pub as_role: Option<String>,
    /// The roles whose privileges it had at login.
    pub roles: Vec<String>,
    /// When it logged in (µs since 2000-01-01 UTC).
    pub started: i64,
    /// The branch it is over.
    pub branch: String,
    /// The token it logged in with.
    pub token: Option<String>,
    /// Its login's claims.
    pub claims: BTreeMap<String, String>,
}

/// A session as the current role sees it ([`visible`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    /// Who it is.
    pub info: Info,
    /// What it does; its text only if the role may see it.
    pub doing: Doing,
}

impl Shown {
    /// `active`, `idle`, `in transaction` or `failed transaction`.
    pub fn state(&self) -> &'static str {
        match &self.doing {
            d if d.active => "active",
            d if d.failed => "failed transaction",
            d if d.transaction.is_some() => "in transaction",
            _ => "idle",
        }
    }
}

impl Info {
    /// The client's address.
    pub fn client(&self) -> Option<crate::inet::Net> {
        self.context.client_addr.map(crate::rules::host)
    }
}

/// The number of the session the current statement runs in, if it is
/// listed.
pub fn current() -> Option<u64> {
    crate::budget::requests()?.number()
}

type Table = BTreeMap<u64, (Info, Arc<Requests>)>;

static NEXT: AtomicU64 = AtomicU64::new(1);
static NODE: AtomicU64 = AtomicU64::new(0);
static SESSIONS: Mutex<BTreeMap<u64, Table>> = Mutex::new(BTreeMap::new());

/// Where a node's number starts in its sessions': 2^40 sessions of a node
/// first, and with nodes under 2^13 a number a JavaScript client reads
/// exactly.
const NODE_SHIFT: u32 = 40;

/// This server's node of a cluster's ranges, or none.
pub fn set_node(id: Option<u64>) {
    // (One the numbers have no room for is not in them.)
    let id = id.filter(|&n| n < 1 << (63 - NODE_SHIFT)).unwrap_or(0);
    NODE.store(id, Ordering::Release);
}

/// The node whose sessions these are, on a cluster.
pub fn node() -> Option<u64> {
    Some(NODE.load(Ordering::Acquire)).filter(|&n| n != 0)
}

fn sessions() -> MutexGuard<'static, BTreeMap<u64, Table>> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A database's identity in the list, the same through each of its
/// branches: its instance, or (not told apart) its address.
fn database(kv: &Arc<dyn Kv>) -> u64 {
    match kv.database_instance() {
        0 => Arc::as_ptr(kv) as *const () as usize as u64,
        i => i,
    }
}

/// A session's place in the list, until it is dropped.
#[derive(Debug)]
pub struct Entry {
    database: u64,
    id: u64,
}

/// Lists a session, what it does read from `requests`.
pub fn register(kv: &Arc<dyn Kv>, requests: &Arc<Requests>, mut info: Info) -> Entry {
    let id = NODE.load(Ordering::Acquire) << NODE_SHIFT | NEXT.fetch_add(1, Ordering::Relaxed);
    info.id = id;
    requests.set_number(id);
    let database = database(kv);
    crate::metrics::SESSIONS_OPENED.inc(&info.context.front_end);
    crate::per_database::of(&**kv).opened();
    sessions()
        .entry(database)
        .or_default()
        .insert(id, (info, Arc::clone(requests)));
    Entry { database, id }
}

impl Entry {
    /// The session acts as `user` now (`SET ROLE`).
    pub fn set_user(&self, user: &str) {
        if let Some((info, _)) = sessions()
            .get_mut(&self.database)
            .and_then(|t| t.get_mut(&self.id))
        {
            info.user = user.to_string();
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut all = sessions();
        if let Some(t) = all.get_mut(&self.database) {
            t.remove(&self.id);
            if t.is_empty() {
                all.remove(&self.database);
            }
        }
    }
}

/// How many sessions of `kv`'s server there are, in all its databases.
pub fn count_all(kv: &Arc<dyn Kv>) -> usize {
    let of = crate::databases::of_server(kv);
    let all = sessions();
    of.iter()
        .filter_map(|i| all.get(i))
        .map(BTreeMap::len)
        .sum::<usize>()
        .max(all.get(&database(kv)).map_or(0, BTreeMap::len))
}

/// How many sessions of `kv`'s database there are, its branches' too.
pub fn count(kv: &Arc<dyn Kv>) -> usize {
    sessions().get(&database(kv)).map_or(0, BTreeMap::len)
}

type Readers = BTreeMap<u64, BTreeMap<u64, Option<Arc<Requests>>>>;

static READERS: Mutex<Readers> = Mutex::new(BTreeMap::new());

/// A session of another database reads this one ([`crate::beside`]), until
/// it is dropped.
pub(crate) struct Reading {
    database: u64,
    id: u64,
}

/// The current session is a reader of `kv`'s database.
pub(crate) fn read_beside(kv: &Arc<dyn Kv>) -> Reading {
    let (database, id) = (database(kv), NEXT.fetch_add(1, Ordering::Relaxed));
    READERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(database)
        .or_default()
        .insert(id, crate::budget::requests());
    Reading { database, id }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let mut all = READERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(of) = all.get_mut(&self.database) {
            of.remove(&self.id);
            if of.is_empty() {
                all.remove(&self.database);
            }
        }
    }
}

/// How many statements and blocks of other databases read `kv`'s.
pub(crate) fn readers(kv: &Arc<dyn Kv>) -> usize {
    let all = READERS.lock().unwrap_or_else(|e| e.into_inner());
    all.get(&database(kv)).map_or(0, BTreeMap::len)
}

/// Ends every session of `kv`'s database (it is dropped), and those of
/// others that read it.
pub(crate) fn end_all(kv: &Arc<dyn Kv>) {
    // (Ended with the list let go: ending one may take it off the list.)
    let mut all: Vec<Arc<Requests>> = sessions()
        .get(&database(kv))
        .map_or_else(Vec::new, |t| t.values().map(|(_, r)| r.clone()).collect());
    let readers = READERS.lock().unwrap_or_else(|e| e.into_inner());
    let of = readers.get(&database(kv));
    all.extend(of.into_iter().flat_map(BTreeMap::values).flatten().cloned());
    drop(readers);
    for r in all {
        r.end();
    }
}

/// How many of `user`'s there are: in every database of the server — but
/// a branch of the main one has roles of its own, and counts its own.
pub fn count_of(kv: &Arc<dyn Kv>, user: &str) -> usize {
    let home = crate::databases::home_of(kv.instance());
    let branch = match &home {
        Some(_) => nucleus_kv::MAIN_BRANCH.to_string(),
        None => kv.branch_name(),
    };
    let main = home.as_ref().unwrap_or(kv);
    let of = crate::databases::of_server(kv);
    let all = sessions();
    let count = |t: &Table, any: bool| {
        t.values()
            .filter(|(i, _)| i.session_user == user && (any || i.branch == branch))
            .count()
    };
    let mut n = all.get(&database(main)).map_or(0, |t| count(t, false));
    if branch == nucleus_kv::MAIN_BRANCH {
        n += of[1..]
            .iter()
            .filter_map(|i| all.get(i))
            .map(|t| count(t, true))
            .sum::<usize>();
    }
    n
}

/// Whether `info`'s session is `who`'s own: the same login — and the same
/// token, the same subject, where the login is one many share.
fn own(who: &Who, info: &Info) -> bool {
    let same_claims = match who.claims.get("sub") {
        Some(sub) => info.claims.get("sub") == Some(sub),
        None => who.claims.is_empty() || who.claims == info.claims,
    };
    who.session_user == info.session_user
        && (who.token.is_none() || who.token == info.token)
        && same_claims
}

/// Whether `who` is an administrator with nothing that narrows what they
/// may do to some role or tables.
fn administers(who: &Who) -> bool {
    who.superuser && who.ceiling.as_role.is_none() && who.ceiling.tables.is_none()
}

/// The sessions of the database the current statement (its transaction
/// `txn`) runs in that the current role may see.
pub fn visible(txn: &dyn KvTxn) -> Result<Vec<Shown>> {
    let Some(kv) = crate::datetime::current_kv() else {
        return Ok(Vec::new());
    };
    let who = crate::access::current();
    let mut monitors = false;
    if !administers(&who) && who.ceiling.as_role.is_none() && who.ceiling.tables.is_none() {
        for role in crate::dbsettings::get(txn, "monitor_roles")?
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            monitors |= crate::roles::is_member(txn, &who.user, role)?;
        }
    }
    let texts = administers(&who) || monitors;
    let branch = kv.branch_name();
    let main = branch == nucleus_kv::MAIN_BRANCH;
    let all = sessions();
    Ok(all
        .get(&database(&kv))
        .into_iter()
        .flat_map(|t| t.values())
        .filter(|(i, _)| {
            if who.superuser || monitors {
                main || i.branch == branch
            } else {
                i.branch == branch && i.session_user == who.session_user
            }
        })
        .map(|(i, r)| {
            let mut doing = r.doing();
            doing.text = doing
                .text
                .filter(|_| texts || (i.branch == branch && own(&who, i)))
                .map(|t| crate::statements::redacted(&t).into_owned());
            Shown {
                info: i.clone(),
                doing,
            }
        })
        .collect())
}

/// Forgets the statements of `kv`'s sessions that hold one of `values` (an
/// erasure).
pub fn erase(kv: &Arc<dyn Kv>, values: &[String]) {
    if let Some(t) = sessions().get(&database(kv)) {
        for (_, r) in t.values() {
            r.erase(values);
        }
    }
}

/// The numbers of the current database's sessions, whoever's they are.
pub fn numbers() -> Vec<u64> {
    crate::datetime::current_kv().map_or_else(Vec::new, |kv| {
        sessions()
            .get(&database(&kv))
            .map_or_else(Vec::new, |t| t.keys().copied().collect())
    })
}

/// The session `id`, for the current role to stop; `None`: there is none.
/// `42501` if it is neither the role's own nor the role an administrator,
/// `22023` if it is another node's.
fn reach(id: u64) -> Result<Option<(Info, Arc<Requests>)>> {
    let who = crate::access::current();
    if who.ceiling.read_only {
        return Err(Error::read_only(
            "a read-only session may not stop another session's work",
        ));
    }
    let at = id >> NODE_SHIFT;
    if at != 0 && Some(at) != node() {
        return Err(Error::invalid_parameter(format!(
            "session {id} is one of node {at}'s: connect to that node to stop it"
        )));
    }
    let kv = crate::datetime::current_kv()
        .ok_or_else(|| Error::internal("a session stopped outside a statement"))?;
    let found = sessions()
        .get(&database(&kv))
        .and_then(|t| t.get(&id))
        .cloned();
    let Some((info, requests)) = found else {
        return Ok(None);
    };
    let branch = kv.branch_name();
    let here = info.branch == branch;
    if (administers(&who) && (here || branch == nucleus_kv::MAIN_BRANCH))
        || (here && own(&who, &info))
    {
        Ok(Some((info, requests)))
    } else {
        Err(crate::access::denied(&format!(
            "session {id} is another role's (a superuser may stop it)"
        )))
    }
}

/// Stops the statement session `id` runs — only its statement `statement`,
/// if given.  Whether one was stopped: `false` if there is no such
/// session, or it does not run it (any more).
pub fn cancel_statement(id: u64, statement: Option<u64>) -> Result<bool> {
    let Some((info, requests)) = reach(id)? else {
        return Ok(false);
    };
    let stopped = requests.cancel_statement(statement);
    if let Some(n) = stopped {
        acted(format!(
            "cancelled statement {n} of session {id} ({})",
            info.session_user
        ));
    }
    Ok(stopped.is_some())
}

/// Ends session `id`: its transaction rolled back, its connection closed.
/// `false` if there is none (any more).
pub fn end(id: u64) -> Result<bool> {
    let Some((info, requests)) = reach(id)? else {
        return Ok(false);
    };
    let ended = requests.end();
    if ended {
        acted(format!("ended session {id} ({})", info.session_user));
    }
    Ok(ended)
}

thread_local! {
    /// What the current statement stopped, for the audit log.
    static ACTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn acted(what: String) {
    ACTS.with(|a| a.borrow_mut().push(what));
}

/// A statement begins: nothing stopped yet.
pub(crate) fn begin_acts() {
    ACTS.with(|a| a.borrow_mut().clear());
}

/// What it stopped.
pub(crate) fn end_acts() -> Vec<String> {
    ACTS.with(|a| std::mem::take(&mut *a.borrow_mut()))
}

/// How many sessions are open, by front end — every database's in the
/// process (the metrics, PLAN.md §M14.18).
pub fn by_front_end() -> BTreeMap<String, usize> {
    let mut n = BTreeMap::new();
    for (i, _) in sessions().values().flat_map(|t| t.values()) {
        *n.entry(i.context.front_end.clone()).or_default() += 1;
    }
    n
}

/// How many are open, by their database's instance.
pub(crate) fn by_database() -> BTreeMap<u64, usize> {
    sessions().iter().map(|(&d, t)| (d, t.len())).collect()
}

/// The functions on sessions.
#[derive(Clone, Copy)]
enum Function {
    /// `nc_session_id()`: the session's own number (NULL: not listed).
    Id,
    /// `nc_cancel_statement(session [, statement])`.
    Cancel,
    /// `nc_end_session(session)`.
    End,
}

impl ScalarFunction for Function {
    fn name(&self) -> &str {
        match self {
            Function::Id => "nc_session_id",
            Function::Cancel => "nc_cancel_statement",
            Function::End => "nc_end_session",
        }
    }

    fn arity(&self) -> RangeInclusive<usize> {
        match self {
            Function::Id => 0..=0,
            Function::Cancel => 1..=2,
            Function::End => 1..=1,
        }
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            args.iter()
                .map(|_| Arg::Untyped(DataType::BigInt))
                .collect(),
            Returns::Type(Some(match self {
                Function::Id => DataType::BigInt,
                _ => DataType::Bool,
            })),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        if let Function::Id = self {
            return Ok(current().map_or(Value::Null, |n| Value::Int(n as i64)));
        }
        let mut numbers = [0; 2];
        for (n, arg) in numbers.iter_mut().zip(args) {
            let Value::Int(v) = arg else {
                return Ok(Value::Null);
            };
            // (No session, and no statement, has a number under 1.)
            *n = u64::try_from(*v).unwrap_or(0);
        }
        Ok(Value::Bool(match self {
            Function::End => end(numbers[0])?,
            _ => cancel_statement(numbers[0], (args.len() > 1).then_some(numbers[1]))?,
        }))
    }
}

/// Registers `nc_session_id`, `nc_cancel_statement` and `nc_end_session`.
pub fn register_functions(r: &mut Registry) -> Result<()> {
    for f in [Function::Id, Function::Cancel, Function::End] {
        r.add_function(&[f.name()], Arc::new(f))?;
    }
    Ok(())
}
