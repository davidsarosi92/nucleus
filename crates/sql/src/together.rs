// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A transaction that wrote in several databases of a server commits in
//! all of them or in none (PLAN.md §M30 A14).
//!
//! Two-phase commit between stores of one process, with presumed abort
//! (Gray, 1978; Mohan, Lindsay and Obermarck, 1986):
//!
//! 1. it is **prepared** in every database it wrote in but the server's
//!    main one: each makes every check of its commit and has all it needs
//!    on disk ([`KvTxn::prepare`]);
//! 2. it is **decided** in the main one: a record of the decision
//!    ([`DECISIONS`]) commits there with what it wrote there.  That commit
//!    is the transaction's: before it, it happened nowhere, after it
//!    everywhere;
//! 3. it **commits** in the others, which nothing can refuse any more —
//!    and nobody waits for the disk again: a crash finds them prepared.
//!
//! After a crash each database, as it is opened, asks the main one about
//! what it finds prepared ([`settle`]): decided, it commits; no decision,
//! it is rolled back.  The main one is opened first and is asked before
//! anyone enters, so no session ever meets a transaction in doubt.
//!
//! A decision is kept until every database of it has the commit on disk:
//! the next such transaction takes it away, or the next start.
//!
//! Nothing here waits for anybody's lock, so two such transactions cannot
//! wait for each other: one of them is told `40001`, as within a database.
//!
//! What it is not: one snapshot of all.  Whoever reads two databases reads
//! each at a moment of its own, and may see such a transaction in one of
//! them and not yet in the other.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, Weak};

use nucleus_kv::{Kv, KvTxn, Prepared, Timestamp, TxnOptions};

use crate::databases;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};

/// The decisions, in the server's main database: `00 37 <id>`, the numbers
/// of the databases that were prepared.
const DECISIONS: [u8; 2] = [0x00, 0x37];
const VERSION: u8 = 1;

/// A transaction's id, the same in every database.
pub(crate) type Id = [u8; 16];

fn key(id: &Id) -> Vec<u8> {
    let mut k = DECISIONS.to_vec();
    k.extend_from_slice(id);
    k
}

/// A decision every database of which has committed: to be taken away once
/// those commits are on disk.
pub(crate) struct Done {
    id: Id,
    /// (Not kept open by this: one dropped meanwhile waits for nothing.)
    stores: Vec<Weak<dyn Kv>>,
}

/// One database's part of a transaction.
pub(crate) struct Part {
    pub(crate) kv: Arc<dyn Kv>,
    pub(crate) txn: Box<dyn KvTxn>,
}

/// Commits `parts`, of two databases or more, together; when each did, in
/// their order.
pub(crate) fn commit(parts: Vec<Part>) -> Result<Vec<Timestamp>> {
    let instance = parts[0].kv.instance();
    let home = databases::home_of(instance).unwrap_or_else(|| Arc::clone(&parts[0].kv));
    let mut id = Id::default();
    home.random_bytes(&mut id);

    let mut main = None;
    let mut others: Vec<(usize, Arc<dyn Kv>, Box<dyn Prepared>)> = Vec::new();
    let mut numbers = Vec::new();
    let mut at = vec![None; parts.len()];
    for (i, part) in parts.into_iter().enumerate() {
        if part.kv.instance() == home.instance() {
            main = Some((i, part.txn));
            continue;
        }
        numbers.push(databases::number(part.kv.instance()));
        // (An error: those prepared before are rolled back as they drop.)
        others.push((i, part.kv, part.txn.prepare(id)?));
    }
    let (here, mut txn) = match main {
        Some((i, txn)) => (Some(i), txn),
        None => (None, home.begin(TxnOptions::default())?),
    };
    let mut record = Writer::default();
    record.u8(VERSION).u32(numbers.len() as u32);
    for n in numbers {
        record.u64(n);
    }
    txn.put(&key(&id), &record.0)?;
    let done = take_away(&home, txn.as_mut())?;
    match txn.commit() {
        Ok(ts) => {
            if let Some(i) = here {
                at[i] = Some(ts);
            }
        }
        Err(e) => {
            databases::decided(&home, done);
            // Refused, it wrote nothing.  Anything else — the disk failed —
            // leaves open whether the decision is there: then the others
            // wait for the next start, which sees.
            let refused = matches!(
                e,
                nucleus_kv::Error::Conflict { .. }
                    | nucleus_kv::Error::ReadOnly
                    | nucleus_kv::Error::SnapshotTooOld
                    | nucleus_kv::Error::KeyTooLarge(_)
            );
            if refused {
                return Err(e.into());
            }
            for (_, _, p) in others {
                p.leave();
            }
            return Err(Error::completion_unknown(format!(
                "whether the transaction committed is not known until the server starts again: {e}"
            )));
        }
    }
    let mut stores = Vec::new();
    let mut failed = None;
    for (i, kv, p) in others {
        match p.commit() {
            Ok(ts) => {
                at[i] = Some(ts);
                stores.push(Arc::downgrade(&kv));
            }
            Err(e) => failed = Some(e),
        }
    }
    if let Some(e) = failed {
        // (The decision stays: the next start finishes it.)
        return Err(Error::completion_unknown(format!(
            "the transaction committed, but one of its databases shows it only once the server \
             has started again: {e}"
        )));
    }
    databases::decided(&home, vec![Done { id, stores }]);
    at.into_iter()
        .map(|ts| ts.ok_or_else(|| Error::internal("a part that did not commit")))
        .collect()
}

/// Takes away, in `txn`, the decisions done with: which they were.
fn take_away(home: &Arc<dyn Kv>, txn: &mut dyn KvTxn) -> Result<Vec<Done>> {
    let mut done = databases::take_decided(home);
    let mut kept = Vec::new();
    done.retain_mut(|d| {
        // (Prepared since, they are on disk already, most often.)
        if (d.stores.iter().filter_map(Weak::upgrade)).all(|kv| kv.sync_commits().is_ok()) {
            return true;
        }
        kept.push(Done {
            id: d.id,
            stores: std::mem::take(&mut d.stores),
        });
        false
    });
    databases::decided(home, kept);
    for d in &done {
        txn.delete(&key(&d.id))?;
    }
    Ok(done)
}

/// The decisions kept in `home`: the databases of each.
pub(crate) fn decisions(home: &Arc<dyn Kv>) -> Result<BTreeMap<Id, Vec<u64>>> {
    let end = nucleus_kv::prefix_end(&DECISIONS).expect("a catalog prefix");
    let txn = home.begin(TxnOptions::read_only())?;
    let mut all = BTreeMap::new();
    for e in txn.scan(Bound::Included(&DECISIONS), Bound::Excluded(&end))? {
        let (k, v) = e?;
        let id = (k[2..].try_into()).map_err(|_| Error::internal("a decision's key"))?;
        let mut r = Reader::new(&v);
        if r.u8()? != VERSION {
            return Err(Error::internal("unknown version of a decision"));
        }
        let n = r.u32()?;
        all.insert(id, (0..n).map(|_| r.u64()).collect::<Result<_>>()?);
    }
    Ok(all)
}

/// Ends what `kv` was opened with prepared, as `decisions` say: with none,
/// it happened nowhere.
pub(crate) fn settle(kv: &Arc<dyn Kv>, decisions: &BTreeMap<Id, Vec<u64>>) -> Result<()> {
    for id in kv.in_doubt() {
        kv.decide(id, decisions.contains_key(&id), crate::stream::fill)?;
    }
    Ok(())
}

/// Takes away the decisions no database waits for: `unsettled` says
/// whether one still may.
pub(crate) fn clear(
    home: &Arc<dyn Kv>,
    decisions: &BTreeMap<Id, Vec<u64>>,
    unsettled: impl Fn(u64) -> bool,
) -> Result<()> {
    let gone: Vec<&Id> = (decisions.iter())
        .filter(|(_, all)| !all.iter().any(|&n| unsettled(n)))
        .map(|(id, _)| id)
        .collect();
    if gone.is_empty() || home.is_replica() {
        return Ok(());
    }
    databases::change(home, |txn| {
        for id in &gone {
            txn.delete(&key(id))?;
        }
        Ok(())
    })
}
