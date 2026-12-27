// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A table of another database of this server, `database.schema.table`
//! (PLAN.md §M30 A8 `server` reach, A11): bound against that database's
//! catalog and read there, as that database has it.
//!
//! What decides is the other database's: whether the role may enter it
//! (`CONNECT`), its privileges and policies, its audit log.  A statement writes there through
//! [`crate::beside_write`].  Its snapshot
//! is one for a statement, and for a transaction block ([`Held`]), but
//! another than this database's: a transaction writes in one of them
//! ([`one_store`]).
//!
//! [`Held`]: crate::foreign::Held

use std::cell::Cell;
use std::sync::Arc;

use nucleus_kv::{Kv, KvTxn, MAIN_BRANCH, Timestamp, TxnOptions};

use crate::access::{Reach, Who};
use crate::error::{Error, Result};
use crate::privileges::{CONNECT, Checker, DATABASE, Kind};

/// Another database, as the statement reads it.
#[derive(Clone)]
pub struct There {
    /// Its name.
    pub name: String,
    kv: Arc<dyn Kv>,
    /// Who reads.
    who: Arc<Who>,
}

// (Of a server's databases, by the store.)
impl PartialEq for There {
    fn eq(&self, other: &There) -> bool {
        self.kv.instance() == other.kv.instance() && self.who == other.who
    }
}

impl std::fmt::Debug for There {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("There").field("name", &self.name).finish()
    }
}

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// Whether this runs in another database than the statement's.
pub(crate) fn inside() -> bool {
    INSIDE.with(Cell::get)
}

/// One database's snapshot, held for the statement or the block.
pub(crate) struct Snapshot {
    instance: u64,
    at: Timestamp,
    /// `None` while something reads through it.
    txn: Option<Box<dyn KvTxn>>,
    /// Its database, for what follows a commit.
    kv: Arc<dyn Kv>,
    /// The rows there held until the transaction ends (dropped after
    /// `txn`).
    claims: crate::claims::Claims,
    /// What is to be told there once it commits.
    channels: crate::notify::Channels,
    _sends: crate::notify::Transaction,
    /// The session is one of its readers: `DROP DATABASE` counts them.
    _reading: crate::sessions::Reading,
}

impl Snapshot {
    /// `kv`'s, as a transaction of `options` begun after `depth`
    /// savepoints.
    fn begin(kv: &Arc<dyn Kv>, options: TxnOptions, depth: usize) -> Result<Snapshot> {
        let reading = crate::sessions::read_beside(kv);
        let mut txn = kv.begin(options)?;
        let mut claims = crate::claims::Claims::default();
        let channels = crate::notify::Channels::default();
        for _ in 0..depth {
            txn.savepoint()?;
            claims.savepoint();
            channels.savepoint();
        }
        Ok(Snapshot {
            instance: kv.instance(),
            at: txn.read_ts(),
            txn: Some(txn),
            kv: Arc::clone(kv),
            claims,
            _sends: channels.transaction(),
            channels,
            _reading: reading,
        })
    }

    /// Whether the transaction wrote there.
    pub(crate) fn wrote(&self) -> bool {
        self.txn.as_ref().is_some_and(|t| !t.wrote_nothing())
    }

    /// Commits what was written there, if anything was.
    pub(crate) fn commit(mut self) -> Result<bool> {
        let wrote = self.wrote();
        if let Some(txn) = self.txn.take() {
            if !wrote {
                txn.rollback();
                return Ok(false);
            }
            let sends = self.channels.committing();
            let at = txn.commit()?;
            if let Some(s) = sends {
                s.done(at.into());
            }
            // (Its upkeep failing is not the statement's failure.)
            let _ = crate::index_method::after_statement(&self.kv, true);
        }
        Ok(wrote)
    }

    /// A savepoint of the transaction's.
    pub(crate) fn savepoint(&mut self) -> Result<()> {
        if let Some(t) = &mut self.txn {
            t.savepoint()?;
        }
        self.claims.savepoint();
        self.channels.savepoint();
        Ok(())
    }

    /// Back to savepoint `at` of `depth`, which stays.
    pub(crate) fn rollback_to(&mut self, at: usize, depth: usize) -> Result<()> {
        if let Some(t) = &mut self.txn {
            for _ in at + 1..depth {
                t.rollback_to_savepoint()?;
                t.release_savepoint();
            }
            t.rollback_to_savepoint()?;
        }
        self.claims.rollback_to(at);
        self.channels.rollback_to(at);
        Ok(())
    }

    /// Savepoint `at` of `depth` and those after it released.
    pub(crate) fn release(&mut self, at: usize, depth: usize) {
        if let Some(t) = &mut self.txn {
            for _ in at..depth {
                t.release_savepoint();
            }
        }
        self.claims.release(at);
        self.channels.release(at);
    }
}

/// Commits `own`, `kv`'s, and those of the other databases `beside` that
/// were written in, together ([`crate::together`]).  When `own` did.
pub(crate) fn commit_all(
    beside: Vec<Snapshot>,
    kv: &Arc<dyn Kv>,
    own: Box<dyn KvTxn>,
    channels: &crate::notify::Channels,
) -> Result<Timestamp> {
    let read_at = own.read_ts();
    let mut parts = Vec::new();
    let mut sends = Vec::new();
    let mut rest = Vec::new();
    let mine = !own.wrote_nothing();
    if mine {
        parts.push(crate::together::Part {
            kv: Arc::clone(kv),
            txn: own,
        });
        sends.push(channels.committing());
    } else {
        own.rollback();
    }
    for mut s in beside {
        if s.wrote()
            && let Some(txn) = s.txn.take()
        {
            parts.push(crate::together::Part {
                kv: Arc::clone(&s.kv),
                txn,
            });
            sends.push(s.channels.committing());
        }
        // (Its claims, and its place among the readers of its database,
        // until all have committed.)
        rest.push(s);
    }
    let at = crate::together::commit(parts)?;
    for (s, at) in sends.into_iter().zip(&at) {
        if let Some(s) = s {
            s.done((*at).into());
        }
    }
    for s in &rest {
        // (Its upkeep failing is not the statement's failure.)
        let _ = crate::index_method::after_statement(&s.kv, true);
    }
    Ok(if mine { at[0] } else { read_at })
}

/// A transaction that writes in several databases, refused.
fn several(remotely: bool) -> Error {
    if remotely {
        return Error::feature(
            "a transaction that writes in another database and in a foreign server's table",
        )
        .with_hint("Commit what was written, then write in the other.");
    }
    Error::feature("a transaction that writes in more than one database").with_hint(format!(
        "Commit what was written, then write in the other; or have an administrator let a \
         transaction write in several, whole or not at all: ALTER DATABASE … SET {} = 'several'.",
        crate::beside_write::SETTING
    ))
}

/// Refuses to write in `there` when the transaction has written elsewhere.
pub(crate) fn may_write(txn: &dyn KvTxn, there: &There) -> Result<()> {
    let instance = there.kv.instance();
    let (remotely, elsewhere) = crate::foreign::current(|held| {
        let elsewhere = (held.beside.iter()).any(|s| s.instance != instance && s.wrote());
        (held.wrote_remotely(), elsewhere)
    })
    .unwrap_or_default();
    if remotely
        || (!txn.wrote_nothing() || elsewhere) && !crate::beside_write::several_allowed(txn)?
    {
        return Err(several(remotely));
    }
    Ok(())
}

/// Refuses a statement that wrote in this database, or in another system,
/// when the transaction has written in another database: as it ends.
pub(crate) fn one_store(txn: &dyn KvTxn) -> Result<()> {
    let (beside, remotely) = crate::foreign::current(|held| {
        let beside = held.beside.iter().any(Snapshot::wrote);
        (beside, beside && held.wrote_remotely())
    })
    .unwrap_or_default();
    if remotely || beside && !txn.wrote_nothing() && !crate::beside_write::several_allowed(txn)? {
        return Err(several(remotely));
    }
    Ok(())
}

/// Whether the statement's own database is encrypted.
fn sealed_here() -> bool {
    crate::datetime::current_kv().is_some_and(|kv| kv.sealed())
}

/// Whether the current role may enter database `name`, as `txn`'s sees it.
pub(crate) fn may_enter(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    let who = crate::access::current();
    if who.ceiling.databases.is_some() {
        match crate::databases::id_of(txn, name) {
            Ok(id) if who.ceiling.admits_database(id) => {}
            Ok(_) => return Ok(false),
            Err(e) if e.code == "3D000" => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Checker::new().has(txn, Kind::Database, name, CONNECT, None)
}

impl There {
    /// Database `name`, for a statement of the one `txn` reads; `None`: it
    /// is that one.  `3D000` alike where there is none and where the role
    /// may not enter it.
    pub(crate) fn find(txn: &dyn KvTxn, name: &str) -> Result<Option<There>> {
        let Some(mut t) = There::other(txn, name)? else {
            return Ok(None);
        };
        if t.kv.sealed() && !sealed_here() {
            return Err(Error::prerequisite(format!(
                "database \"{name}\" is encrypted, this one is not: its rows would be written \
                 here in the clear"
            ))
            .with_hint("Encrypt this one: nucleus keys <dir> encrypt."));
        }
        // Nothing is written there, by no function either.
        let mut who = (*t.who).clone();
        who.ceiling.read_only = true;
        t.who = Arc::new(who);
        Ok(Some(t))
    }

    /// [`find`](Self::find), for a statement that writes there.
    pub(crate) fn find_to_write(txn: &dyn KvTxn, name: &str) -> Result<Option<There>> {
        let there = There::other(txn, name)?;
        if there.as_ref().is_some_and(|t| !t.kv.sealed()) && sealed_here() {
            return Err(Error::prerequisite(format!(
                "this database is encrypted, \"{name}\" is not: its rows would be written there \
                 in the clear"
            ))
            .with_hint("Encrypt that one: nucleus keys <dir> encrypt."));
        }
        Ok(there)
    }

    fn other(txn: &dyn KvTxn, name: &str) -> Result<Option<There>> {
        let kv = crate::datetime::current_kv()
            .ok_or_else(|| Error::internal("another database read outside a statement"))?;
        if crate::databases::current_name()? == name {
            return Ok(None);
        }
        if inside() {
            return Err(Error::feature(format!(
                "database \"{name}\" read from within another one"
            ))
            .with_hint("A statement reads other databases by its own words only."));
        }
        if crate::time_travel::in_the_past() {
            return Err(Error::feature(
                "another database in a statement at a past time: its snapshot would be the present's",
            )
            .with_hint("Connect to it and read it AS OF that time."));
        }
        crate::access::may_reach(Reach::Server, &format!("database \"{name}\""))?;
        let home = match crate::databases::home_of(kv.instance()) {
            Some(home) => home,
            // (A branch's roles and grants are its own: they open nothing
            // outside it.)
            None if kv.branch_name() != MAIN_BRANCH => {
                return Err(Error::feature("another database read from a branch")
                    .with_hint("Read it from the main branch."));
            }
            None => kv.clone(),
        };
        if !crate::databases::serves(&home) {
            return Err(
                Error::feature("another database: this server keeps one database")
                    .with_hint("Several are kept by a server of one machine, without replicas: not by a cluster."),
            );
        }
        if !may_enter(txn, name)? {
            return Err(crate::databases::unknown(name));
        }
        let there = match name {
            DATABASE => home,
            _ => crate::databases::named(&home, name)?
                .ok_or_else(|| crate::databases::unknown(name))?,
        };
        // (The access rules are the server's: their ceiling holds already.)
        let who = crate::access::current();
        if who.ceiling.tables.is_some() {
            return Err(Error::insufficient_privilege(format!(
                "permission denied: database \"{name}\": this session is held to tables of its \
                 own database"
            )));
        }
        Ok(Some(There {
            name: name.to_string(),
            kv: there,
            who,
        }))
    }

    /// Runs `f` in this database: its catalog, its settings, the role as
    /// it is there; the tables its checks look at noted as its own.
    /// Nothing the statement keeps by a name, a number or a key of its own
    /// database is seen by `f`, nor does `f` add to it ([`alone`]).
    fn within<T>(&self, writes: Option<Writes>, f: impl FnOnce() -> T) -> T {
        let (now, _, st) =
            crate::datetime::current_times().unwrap_or_else(|| (0, self.kv.clone(), 0));
        let before = INSIDE.with(|i| i.replace(true));
        let out = crate::datetime::with_times(now, &self.kv, st, || {
            crate::access::with_who(&self.who, || {
                crate::audit::beside(&self.name, &self.kv, &self.who, || {
                    crate::catalog_cache::with(Default::default(), || alone(writes, f)).0
                })
            })
        });
        INSIDE.with(|i| i.set(before));
        out
    }

    /// Runs `f` in this database, over the statement's snapshot of it.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&dyn KvTxn) -> Result<T>) -> Result<T> {
        let instance = self.kv.instance();
        let lent = crate::foreign::current(|held| {
            let s = held.beside.iter_mut().find(|s| s.instance == instance)?;
            Some((s.at, s.txn.take()))
        });
        let txn = match lent.flatten() {
            Some((_, Some(txn))) => txn,
            // (Read by what is around this: the same snapshot again.)
            Some((at, None)) => {
                let txn = self.kv.begin(TxnOptions {
                    at: Some(at),
                    ..TxnOptions::read_only()
                })?;
                return self.within(None, || f(&*txn));
            }
            None => self.lent()?.0,
        };
        let out = self.within(None, || f(&*txn));
        crate::foreign::current(|held| {
            if let Some(s) = held.beside.iter_mut().find(|s| s.instance == instance) {
                s.txn = Some(txn);
            }
        });
        out
    }

    /// The statement's transaction there, begun if there is none yet,
    /// taken out of what is held.
    fn lent(&self) -> Result<Lent> {
        let instance = self.kv.instance();
        let (there, options, depth) = crate::foreign::current(|held| {
            let there = held.beside.iter().any(|s| s.instance == instance);
            (there, held.options, held.depth())
        })
        .unwrap_or((false, TxnOptions::read_only(), 0));
        let mut new = match there {
            true => None,
            // (Of the transaction's own kind: it may write there later, in
            // the same snapshot.)
            false => Some(Snapshot::begin(&self.kv, options, depth)?),
        };
        if let Some(s) = &mut new
            && crate::foreign::current(|_| ()).is_none()
        {
            // (Nothing holds it for the statement: this reader's alone.)
            let txn = s.txn.take().expect("just begun");
            return Ok((txn, Default::default(), Default::default()));
        }
        crate::foreign::current(|held| {
            held.beside.extend(new);
            let s = held.beside.iter_mut().find(|s| s.instance == instance)?;
            Some((
                s.txn.take()?,
                std::mem::take(&mut s.claims),
                s.channels.clone(),
            ))
        })
        .flatten()
        .ok_or_else(|| Error::internal("another database written while it is read"))
    }

    /// Runs `f`, a statement's write, in this database: in the
    /// transaction's own there, which commits as this one does.  Its
    /// constraints are checked as it ends, deferred ones too.
    pub(crate) fn write<T>(
        &self,
        reg: &crate::ext::Registry,
        f: impl FnOnce(&mut dyn KvTxn) -> Result<T>,
    ) -> Result<T> {
        let instance = self.kv.instance();
        let (mut txn, mut claims, channels) = self.lent()?;
        let writes = Writes {
            claims: &mut claims,
            channels: &channels,
        };
        let out = self.within(Some(writes), || {
            crate::catalog::check_format(txn.as_mut(), reg)?;
            crate::deferred::alone(txn.as_mut(), reg, |txn| {
                let _apart = crate::storage::apart();
                let out = crate::routines::statement(txn, reg, f);
                let done = crate::storage::statement_done(txn, out.is_ok());
                let out = out?;
                done?;
                Ok(out)
            })
        });
        crate::foreign::current(|held| {
            if let Some(s) = held.beside.iter_mut().find(|s| s.instance == instance) {
                s.txn = Some(txn);
                s.claims = claims;
            }
        });
        out
    }
}

/// A transaction there taken out of what is held, with its rows' claims
/// and its notifications.
type Lent = (
    Box<dyn KvTxn>,
    crate::claims::Claims,
    crate::notify::Channels,
);

/// What a statement that writes there adds to its transaction there.
struct Writes<'a> {
    claims: &'a mut crate::claims::Claims,
    channels: &'a crate::notify::Channels,
}

/// Runs `f`, in another database, without what a statement or a session
/// keeps for its own: rows written and not yet stored (by a table's
/// number), what routines wrote and hold (by its key), the arguments and
/// transition tables of the routine that runs (by name), sequences'
/// values, notifications, locks, subjects' keys, a transaction to end.
fn alone<T>(writes: Option<Writes>, f: impl FnOnce() -> T) -> T {
    let mut sequences = crate::sequences::SessionValues::default();
    sequences.read_only = writes.is_none();
    let sequences = Arc::new(std::sync::Mutex::new(sequences));
    let mut none = crate::claims::Claims::default();
    let (claims, channels) = match writes {
        Some(w) => (w.claims, Some(w.channels)),
        None => (&mut none, None),
    };
    let f = || match channels {
        Some(c) => c.lend(false, f),
        None => f(),
    };
    crate::routines::apart(|| {
        crate::renewal::forbidden(|| {
            crate::routine_uses::unnoted(|| {
                crate::triggers::without_transitions(|| {
                    crate::catalog::without_hypothetical(|| {
                        crate::sequences::with_session(&sequences, || {
                            crate::notify::unsent(|| {
                                crate::advisory::untaken(|| {
                                    crate::sealed::with_presented(&Arc::default(), || {
                                        crate::claims::lend(claims, f)
                                    })
                                })
                            })
                        })
                    })
                })
            })
        })
    })
}
