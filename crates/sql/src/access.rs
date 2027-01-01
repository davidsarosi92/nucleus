// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Who a statement runs as (PLAN.md §M14.25): the session's user, the
//! role it has set (`SET ROLE`), and whether that is an administrator.
//!
//! As [`crate::datetime::with_now`] does for the statement's time, the
//! session puts its identity in place for the statement it runs
//! ([`with_who`]); the binder, the executor and DDL read it
//! ([`current`]).  Outside a session — an embedded database, the
//! internals — the identity is [`Who::system`]: the bootstrap
//! administrator.

use std::cell::RefCell;
use std::sync::Arc;

use crate::error::{Error, Result};

/// The name of the bootstrap administrator, and of a session that has not
/// logged in.
pub const SYSTEM_USER: &str = "nucleus";

/// An identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Who {
    /// How far what runs now may read (a routine's `REACH`).
    pub reach: Reach,
    /// The role the session logged in as (`session_user`).
    pub session_user: String,
    /// The role it acts as (`current_user`): the session user, or the one
    /// `SET ROLE` chose.
    pub user: String,
    /// Whether the role it acts as is an administrator.
    pub superuser: bool,
    /// The session's settings (`SET name = value`), for
    /// `current_setting()` — and so for row-level security policies.
    pub settings: std::collections::BTreeMap<String, String>,
    /// The token the session logged in with ([`crate::tokens`]), by name.
    pub token: Option<String>,
    /// What the session may do at most, whatever its roles may.
    pub ceiling: Ceiling,
    /// Roles the login granted for this session only (an identity
    /// provider's claims, [`Identity::roles`]): the session user has their
    /// privileges as if a member, while it acts as itself.
    pub session_roles: std::collections::BTreeSet<String>,
    /// The login's claims (an identity token's), read only:
    /// `current_setting('nucleus.claims.<name>')`.
    pub claims: std::collections::BTreeMap<String, String>,
    /// Where and how the session connected (none for a local one).
    pub context: Context,
    /// The access rule that admitted it ([`crate::rules`]).
    pub rule: Option<String>,
    /// Memberships `(role, member)` whose `WHEN` condition the connection
    /// does not meet: not held in this session.
    pub suspended: std::collections::BTreeSet<(String, String)>,
}

/// How far a statement reads (PLAN.md §M30 A8): where a table is says it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// This database, any schema, any node of its cluster.
    Database,
    /// Another database of this server.
    Server,
    /// An attached server, a foreign table, a file.
    #[default]
    Remote,
}

impl Reach {
    /// Its SQL word.
    pub fn word(self) -> &'static str {
        match self {
            Reach::Database => "database",
            Reach::Server => "server",
            Reach::Remote => "remote",
        }
    }

    /// The one `word` names.
    pub fn named(word: &str) -> Option<Reach> {
        [Reach::Database, Reach::Server, Reach::Remote]
            .into_iter()
            .find(|r| r.word().eq_ignore_ascii_case(word.trim()))
    }
}

/// `2F004` where what is read (`what`) is further than the routine that
/// reads it may reach.
pub fn may_reach(to: Reach, what: &str) -> Result<()> {
    let limit = current().reach;
    if to <= limit {
        return Ok(());
    }
    Err(Error::reading_not_permitted(format!(
        "{what} is {} reach: the function or procedure may read as far as {}",
        to.word(),
        limit.word()
    ))
    .with_hint(
        "Its REACH says how far, as does the database's setting routine_reach, the shorter \
         of the two.",
    ))
}

/// Where and how a session connected: what access rules decide by, and
/// what the session can read (`nucleus.client_addr`, `nucleus.front_end`,
/// `nucleus.auth_method`, `nucleus.tls`, `nucleus.access_rule`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Context {
    /// The client's address (behind a trusted proxy, the one it names).
    pub client_addr: Option<std::net::IpAddr>,
    /// The front end (`ncp`, `pg`; empty for a local session).
    pub front_end: String,
    /// How it authenticated: `password`, `token`, `certificate`, `oidc`,
    /// `ldap`, `trust`.
    pub auth_method: String,
    /// Over TLS.
    pub tls: bool,
    /// How the TLS session's keys were agreed on (`X25519MLKEM768`); not
    /// kept in the audit log.
    pub key_agreement: Option<String>,
}

/// The settings a session's connection context gives, which no `SET` can
/// change.
pub const CONTEXT_SETTINGS: &[&str] = &[
    "nucleus.client_addr",
    "nucleus.front_end",
    "nucleus.auth_method",
    "nucleus.tls",
    "nucleus.access_rule",
];

impl Who {
    /// A context setting's value ([`CONTEXT_SETTINGS`]).
    pub fn context_setting(&self, name: &str) -> Option<String> {
        let c = &self.context;
        match name {
            "nucleus.client_addr" => c.client_addr.map(|a| crate::rules::host(a).host_text()),
            "nucleus.front_end" => Some(c.front_end.clone()),
            "nucleus.auth_method" => Some(c.auth_method.clone()),
            "nucleus.tls" => Some(if c.tls { "on" } else { "off" }.into()),
            "nucleus.access_rule" => self.rule.clone(),
            _ => None,
        }
    }
}

/// Who an identity provider says a client is (a bearer token's subject).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    /// The role it logs in as.
    pub user: String,
    /// Roles granted for the session (they must exist and not be
    /// administrators; others are left out).
    pub roles: Vec<String>,
    /// Claims, as text (an array's items joined by commas, an object as
    /// JSON).
    pub claims: std::collections::BTreeMap<String, String>,
}

/// The prefix under which a session's claims are settings.
pub const CLAIMS: &str = "nucleus.claims.";

/// A ceiling on a session's privileges (a token's, §M14.25's access
/// rules'): it narrows what the roles may do, never widens it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ceiling {
    /// No statement may write (`25006`).
    pub read_only: bool,
    /// The only tables it may touch (`None`: any); none may be created.
    pub tables: Option<std::collections::BTreeSet<String>>,
    /// The only databases of the server it may enter or read, by number, 0
    /// the main one (`None`: any its role may).
    pub databases: Option<std::collections::BTreeSet<u64>>,
    /// Only what this role may do as well (an access rule's `AS ROLE`).
    pub as_role: Option<String>,
    /// The longest a statement may run (µs).
    pub timeout: Option<i64>,
    /// The most rows a statement may read.
    pub max_scan: Option<u64>,
    /// The most rows a statement may return.
    pub max_rows: Option<u64>,
    /// The most statements a minute.
    pub rate: Option<u32>,
}

impl Ceiling {
    /// Whether it lets database `id` be entered.
    pub fn admits_database(&self, id: u64) -> bool {
        self.databases.as_ref().is_none_or(|d| d.contains(&id))
    }

    /// Whether it lets `table` be touched.
    pub fn admits_table(&self, table: &str) -> bool {
        self.tables.as_ref().is_none_or(|t| t.contains(table))
    }
}

impl Who {
    /// The bootstrap administrator.
    pub fn system() -> Who {
        Who {
            reach: Reach::default(),
            session_user: SYSTEM_USER.into(),
            user: SYSTEM_USER.into(),
            superuser: true,
            settings: Default::default(),
            token: None,
            ceiling: Ceiling::default(),
            session_roles: Default::default(),
            claims: Default::default(),
            context: Context::default(),
            rule: None,
            suspended: Default::default(),
        }
    }
}

thread_local! {
    static WHO: RefCell<Option<Arc<Who>>> = const { RefCell::new(None) };
}

/// Who the current statement runs as (to run its work on other threads as
/// them).
pub fn current_who() -> Option<Arc<Who>> {
    WHO.with(|w| w.borrow().clone())
}

/// Runs `f` as `who`.
pub fn with_who<T>(who: &Arc<Who>, f: impl FnOnce() -> T) -> T {
    // (Put back though `f` panics: the thread may serve another next.)
    struct Back(Option<Arc<Who>>);
    impl Drop for Back {
        fn drop(&mut self) {
            let before = self.0.take();
            WHO.with(|w| *w.borrow_mut() = before);
        }
    }
    let _back = Back(WHO.with(|w| w.replace(Some(who.clone()))));
    f()
}

/// Runs `f` as the system itself: its own upkeep, which no role asked for
/// — never anything a role chose (a function, an expression).
pub(crate) fn as_system<T>(f: impl FnOnce() -> T) -> T {
    with_who(&Arc::new(Who::system()), f)
}

impl Who {
    /// This one with the rights of `owner`; what a token or a rule keeps
    /// the session from stays kept.
    pub(crate) fn lent(&self, txn: &dyn nucleus_kv::KvTxn, owner: &str) -> Result<Who> {
        let mut who = self.clone();
        if who.user != owner {
            who.superuser =
                owner == SYSTEM_USER || crate::roles::get(txn, owner)?.is_some_and(|o| o.superuser);
            who.user = owner.to_string();
            who.session_roles.clear();
            who.suspended.clear();
        }
        Ok(who)
    }
}

/// Runs `f`, what the system does by itself with table `t`, with the
/// rights of its owner: the functions its triggers, defaults, checks and
/// sources call are the owner's to choose, and must not have the system's.
pub(crate) fn as_owner<T>(
    txn: &dyn nucleus_kv::KvTxn,
    t: &crate::catalog::Table,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(owner) = &t.owner else {
        return f();
    };
    let who = current().lent(txn, owner)?;
    with_who(&Arc::new(who), f)
}

/// Who the current statement runs as: the system, where nobody was named
/// (its upkeep).  What decides over a definition asks [`current_who`], and
/// refuses when nobody was ([`crate::privileges::authorize_ddl`]).
pub fn current() -> Arc<Who> {
    WHO.with(|w| w.borrow().clone())
        .unwrap_or_else(|| Arc::new(Who::system()))
}

/// The error of a write where only reading is allowed.
pub(crate) fn read_only_here() -> Error {
    Error::read_only("cannot execute this in a read-only transaction")
}

/// [`read_only_here`] if the current identity may only read: asked by
/// what writes in transactions of its own.
pub(crate) fn refuse_read_only() -> Result<()> {
    if current().ceiling.read_only {
        return Err(read_only_here());
    }
    Ok(())
}

/// `42501`: `what` needs an administrator.
pub fn denied(what: &str) -> Error {
    Error::insufficient_privilege(format!("permission denied: {what}"))
}

/// Unless the current role is an administrator, `42501`.
pub fn require_superuser(what: &str) -> Result<()> {
    if current().superuser {
        Ok(())
    } else {
        Err(denied(&format!("{what} needs a superuser")))
    }
}
