// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A table of another database of this server, `database.schema.table`
//! (PLAN.md §M30 A8 `server` reach, A11): bound against that database's
//! catalog and read there, as that database has it.
//!
//! What decides is the other database's: whether the role may enter it
//! (`CONNECT`), its privileges and policies, its audit log.  Nothing is written there.  Its snapshot
//! is one for a statement, and for a transaction block ([`Held`]), but
//! another than this database's: no transaction spans two.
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
    /// The session is one of its readers: `DROP DATABASE` counts them.
    _reading: crate::sessions::Reading,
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
        if there.sealed() && !kv.sealed() {
            return Err(Error::prerequisite(format!(
                "database \"{name}\" is encrypted, this one is not: its rows would be written \
                 here in the clear"
            ))
            .with_hint("Encrypt this one: nucleus keys <dir> encrypt."));
        }
        // (The access rules are the server's: their ceiling holds already.)
        let mut who = (*crate::access::current()).clone();
        // Nothing is written there, by no function either.
        who.ceiling.read_only = true;
        if who.ceiling.tables.is_some() {
            return Err(Error::insufficient_privilege(format!(
                "permission denied: database \"{name}\": this session is held to tables of its \
                 own database"
            )));
        }
        Ok(Some(There {
            name: name.to_string(),
            kv: there,
            who: Arc::new(who),
        }))
    }

    /// Runs `f` in this database: its catalog, its settings, the role as
    /// it is there; the tables its checks look at noted as its own.
    /// Nothing the statement keeps by a name, a number or a key of its own
    /// database is seen by `f`, nor does `f` add to it ([`alone`]).
    fn within<T>(&self, f: impl FnOnce() -> T) -> T {
        let (now, _, st) =
            crate::datetime::current_times().unwrap_or_else(|| (0, self.kv.clone(), 0));
        let before = INSIDE.with(|i| i.replace(true));
        let out = crate::datetime::with_times(now, &self.kv, st, || {
            crate::access::with_who(&self.who, || {
                crate::audit::beside(&self.name, &self.kv, &self.who, || {
                    crate::catalog_cache::with(Default::default(), || alone(f)).0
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
                return self.within(|| f(&*txn));
            }
            None => {
                let reading = crate::sessions::read_beside(&self.kv);
                let txn = self.kv.begin(TxnOptions::read_only())?;
                crate::foreign::current(|held| {
                    held.beside.push(Snapshot {
                        instance,
                        at: txn.read_ts(),
                        txn: None,
                        _reading: reading,
                    });
                });
                txn
            }
        };
        let out = self.within(|| f(&*txn));
        crate::foreign::current(|held| {
            if let Some(s) = held.beside.iter_mut().find(|s| s.instance == instance) {
                s.txn = Some(txn);
            }
        });
        out
    }
}

/// Runs `f`, in another database, without what a statement or a session
/// keeps for its own: rows written and not yet stored (by a table's
/// number), what routines wrote and hold (by its key), the arguments and
/// transition tables of the routine that runs (by name), sequences'
/// values, notifications, locks, subjects' keys, a transaction to end.
fn alone<T>(f: impl FnOnce() -> T) -> T {
    let mut sequences = crate::sequences::SessionValues::default();
    sequences.read_only = true;
    let sequences = Arc::new(std::sync::Mutex::new(sequences));
    let mut claims = crate::claims::Claims::default();
    crate::routines::apart(|| {
        crate::renewal::forbidden(|| {
            crate::routine_uses::unnoted(|| {
                crate::triggers::without_transitions(|| {
                    crate::catalog::without_hypothetical(|| {
                        crate::sequences::with_session(&sequences, || {
                            crate::notify::unsent(|| {
                                crate::advisory::untaken(|| {
                                    crate::sealed::with_presented(&Arc::default(), || {
                                        crate::claims::lend(&mut claims, f)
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
