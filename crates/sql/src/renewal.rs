// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `COMMIT` and `ROLLBACK` in a procedure (PLAN.md §M30 A8 F4): the
//! statement's transaction ends and the next begins in its place
//! ([`nucleus_kv::KvTxn::replace`]), with all the session keeps beside it.
//!
//! Only a `CALL` or `DO` that is its own transaction may ([`host`]), and
//! there only procedures' bodies: under a function, or in a block that
//! handles errors, it may not ([`forbidden`]) — what called it would go on
//! in a transaction it did not begin.

use std::cell::RefCell;
use std::rc::Rc;

use nucleus_kv::{KvTxn, Timestamp, TxnOptions};

use crate::error::{Error, Result};
use crate::ext::Registry;

/// What the session does in a transaction before it commits.
type Before = Rc<dyn Fn(&mut dyn KvTxn) -> Result<()>>;

#[derive(Clone)]
struct Host {
    opts: TxnOptions,
    before: Before,
    may: bool,
    last: Option<Timestamp>,
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// Runs `f`, a statement that is a transaction of its own begun with
/// `opts`, which it may end and begin again; `before` is run in each before
/// it commits there.  With it, the last commit made so, if any was.
pub(crate) fn host<R>(
    opts: TxnOptions,
    before: Before,
    f: impl FnOnce() -> R,
) -> (R, Option<Timestamp>) {
    let own = Host {
        opts,
        before,
        may: true,
        last: None,
    };
    let outer = HOST.with(|h| h.replace(Some(own)));
    let r = f();
    let own = HOST.with(|h| h.replace(outer));
    (r, own.and_then(|h| h.last))
}

/// Runs `f`, in which the transaction may not end.
pub(crate) fn forbidden<R>(f: impl FnOnce() -> R) -> R {
    let set = |to: bool| {
        HOST.with(|h| {
            h.borrow_mut()
                .as_mut()
                .is_some_and(|h| std::mem::replace(&mut h.may, to))
        })
    };
    let may = set(false);
    let r = f();
    set(may);
    r
}

/// `COMMIT` (or `ROLLBACK`): `txn` ends, and is the next.
pub(crate) fn end(txn: &mut dyn KvTxn, reg: &Registry, commit: bool) -> Result<()> {
    let host = HOST
        .with(|h| h.borrow().clone())
        .filter(|h| h.may)
        .ok_or_else(|| {
            Error::with_state("2D000", "invalid transaction termination").with_hint(
                "A procedure ends the transaction only when CALL (or DO) runs outside a \
                 transaction block, and not under a function or in a block with EXCEPTION.",
            )
        })?;
    let kv =
        crate::datetime::current_kv().ok_or_else(|| Error::internal("a transaction's store"))?;
    // What waited for its end, checked; its own settings end with it.
    let deferred = crate::deferred::current(std::mem::take).unwrap_or_default();
    if commit {
        deferred.check(&*txn, reg)?;
        (host.before)(txn)?;
    }
    // (One that only reads stands in its place while it ends: the next
    // sees what it committed.)
    let between = kv.begin(TxnOptions::read_only())?;
    let old = txn.replace(between)?;
    let mut held = crate::foreign::current(std::mem::take).unwrap_or_default();
    if commit {
        let wrote = held.commit()?;
        let sends = crate::notify::current(|c| c.committing()).flatten();
        let at = old
            .commit()
            .map_err(|e| crate::foreign::unknown_if(wrote, e.into()))?;
        if let Some(s) = sends {
            s.done(at.into());
        }
        HOST.with(|h| {
            if let Some(h) = h.borrow_mut().as_mut() {
                h.last = Some(at);
            }
        });
    } else {
        old.rollback();
    }
    // Its row claims and locks are let go of, what it would send is gone.
    crate::claims::current(|c| drop(std::mem::take(c)));
    crate::advisory::current(|l| drop(l.transaction()));
    crate::notify::current(|n| drop(n.transaction()));
    crate::catalog_cache::changed();
    txn.replace(kv.begin(host.opts)?)?;
    crate::datetime::renew_now(crate::datetime::from_system(kv.wall_clock()));
    Ok(())
}
