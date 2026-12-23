// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Old versions removed on a cluster's node (gh #61): a thread of each
//! [`KvNode`].
//!
//! **The ranges' versions.**  A cluster keeps a version of a key for every
//! commit that wrote it, on each of its replicas.  The leader of a range
//! collects them up to a threshold, the cluster's time less the history
//! kept ([`KvConfig::history`](crate::kvnode::KvConfig::history)): it looks
//! for keys with something to remove in a snapshot of its own store, off
//! Raft's thread, and proposes them ([`TxnOp::Collect`]), a few hundred a
//! command, a pause after each four times as long as it took.  Every
//! member removes the same, and from then on reads nothing below the
//! threshold (`nucleus_raft::mvcc`, *Collection*).  A range is looked
//! through when enough of its versions were written over since — a
//! thousand, and a fifth of the keys the last look left (PostgreSQL's
//! autovacuum thresholds, as a server's own tables are swept by) — and are
//! older than the history; and, as those counts are kept in memory, twice
//! after a start: at once, and when all that was written before it is old
//! enough.
//!
//! **Transactions' records** (gh #64) go the same way, found by the same
//! look: once a transaction is older than the history, its record is
//! removed — a committed one's after the leader made sure none of its
//! intents is left, which its own store shows for the ranges it has a
//! member of, and the others' leaders are asked for
//! ([`nucleus_raft::txn::settle`]).  A new record counts as a version
//! written over does.
//!
//! **The node's store.**  Its keys are read at its newest snapshot alone —
//! the cluster's timestamps are part of the keys — so what is deleted
//! there is swept as on a single server ([`crate::Sweeper`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, KvTxn, TxnOptions};
use nucleus_raft::host::Answer;
use nucleus_raft::kv::Op;
use nucleus_raft::multi::GroupId;
use nucleus_raft::mvcc::{Record, TxnId, TxnOp, TxnOut, garbage};
use nucleus_raft::range;
use nucleus_raft::time::Hybrid;
use nucleus_raft::txn::{Old, block_on, settle};
use nucleus_storage::compat;

use crate::clusterkv::NodeTransport;
use crate::kvnode::KvNode;
use crate::{Stop, Sweeper, VACUUM_CHECK_EVERY, VACUUM_PAUSE_FACTOR};

/// The keys a command collects at most, the stored entries looked at for
/// them, and the entries its apply removes.
const KEYS: usize = 512;
const ENTRIES: usize = 8_192;
const MOST: u32 = 4_096;

/// Versions written over before a range is looked through, however small,
/// and the share of the keys the last look left it takes besides.
const FLOOR: u64 = 1_000;
const SHARE: u64 = 5;

/// What is known of a range here.
#[derive(Debug, Default)]
struct Known {
    /// Its count of versions written over, by when it was read, oldest
    /// first: one from before the history, then those within it.
    counts: VecDeque<(Hybrid, u64)>,
    /// The count up to which it was collected, and the keys left then.
    collected: u64,
    kept: u64,
    /// Looked through once the threshold is here, whatever the counts.
    at: Option<Hybrid>,
}

impl Known {
    /// Its count is `n` at `now`, `gone` the threshold.
    fn count(&mut self, now: Hybrid, gone: Hybrid, n: u64) {
        if self.counts.back().is_none_or(|&(_, last)| n < last) {
            // First seen, or counted anew (its member here replaced): what
            // came before is not known.
            *self = Known {
                at: Some(Hybrid::ZERO),
                ..Known::default()
            };
        }
        self.counts.push_back((now, n));
        while self.counts.get(1).is_some_and(|&(ts, _)| ts <= gone) {
            self.counts.pop_front();
        }
    }

    /// The versions written over by `gone`, as far as counted.
    fn old(&self, gone: Hybrid) -> u64 {
        self.counts
            .front()
            .filter(|(ts, _)| *ts <= gone)
            .map_or(0, |c| c.1)
    }

    fn due(&self, gone: Hybrid) -> bool {
        self.at.is_some_and(|at| at <= gone)
            || self.old(gone).saturating_sub(self.collected) >= FLOOR + self.kept / SHARE
    }

    /// Looked through up to `gone`, at `now`.
    fn done(&mut self, now: Hybrid, gone: Hybrid, kept: u64) {
        self.collected = self.old(gone);
        self.kept = kept;
        self.at = match self.at {
            Some(Hybrid::ZERO) => Some(now),
            at => at.filter(|&at| at > gone),
        };
    }
}

/// The collector of node `node`, whose store `db` is, until `stop`.
pub(crate) fn run(node: &Weak<KvNode>, db: Database, history: Duration, stop: &Stop) {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    let mut sweeper = Sweeper::new(kv.as_ref());
    let mut known = BTreeMap::new();
    // (A short history, a test's, is looked at as often.)
    let every = (history / 16).clamp(Duration::from_millis(100), VACUUM_CHECK_EVERY);
    let mut swept = Instant::now();
    while !stop.wait(every) {
        let Some(node) = node.upgrade() else { return };
        collect(&node, &db, history, stop, &mut known);
        drop(node);
        if swept.elapsed() >= every.max(VACUUM_CHECK_EVERY.min(history)) {
            sweeper.turn(kv.as_ref(), stop);
            swept = Instant::now();
        }
    }
}

/// One look at the node's ranges: those it leads and that are due
/// collected.
fn collect(
    node: &Arc<KvNode>,
    db: &Database,
    history: Duration,
    stop: &Stop,
    known: &mut BTreeMap<GroupId, Known>,
) {
    let status = node.status();
    if !compat::open(status.level, &compat::COLLECT) {
        return;
    }
    // Behind a timestamp the cluster gave out: never ahead of its clock.
    let Some(now) = node.timestamps(1) else {
        return;
    };
    let back = u64::try_from(history.as_micros()).unwrap_or(u64::MAX);
    let gone = Hybrid::at(now.micros().saturating_sub(back));
    known.retain(|g, _| status.over.contains_key(g));
    for (g, &n) in &status.over {
        known.entry(*g).or_default().count(now, gone, n);
    }
    for (desc, leader) in &status.led {
        if *leader != Some(node.id()) || desc.id == nucleus_raft::driver::SYSTEM {
            continue;
        }
        let Some(k) = known.get_mut(&desc.id).filter(|k| k.due(gone)) else {
            continue;
        };
        if let Some(kept) = collect_range(node, db, desc, gone, stop) {
            k.done(now, gone, kept);
        }
    }
}

/// Whether range `id`'s member here has no threshold yet.
fn never_collected(t: &dyn KvTxn, id: GroupId) -> nucleus_kv::Result<bool> {
    Ok(range::load(t, id)?.is_some_and(|s| s.range.gone == Hybrid::ZERO))
}

/// The records found, with the committed ones' writes not known here to be
/// resolved.
fn old(t: &dyn KvTxn, records: Vec<(Vec<u8>, TxnId, Record)>) -> nucleus_kv::Result<Vec<Old>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let mut here = Vec::new();
    for id in range::stored(t)? {
        here.extend(range::load(t, id)?.map(|s| s.range));
    }
    records
        .into_iter()
        .map(|(anchor, txn, record)| {
            let open = range::unresolved(t, &here, &record.writes, txn, record.ts)?;
            Ok(Old {
                anchor,
                txn,
                record,
                open,
            })
        })
        .collect()
}

/// Range `desc` collected up to `gone`: the keys left.  `None`: not
/// through (the range moved, split, or the node stops): looked at again
/// with the next turn.
fn collect_range(
    node: &Arc<KvNode>,
    db: &Database,
    desc: &nucleus_raft::range::Descriptor,
    gone: Hybrid,
    stop: &Stop,
) -> Option<u64> {
    let mut from = desc.start.clone();
    let mut kept = 0;
    loop {
        let began = Instant::now();
        // (A snapshot a piece: none is held for long.)
        let found = db.begin(TxnOptions::read_only()).and_then(|t| {
            let t = t.as_ref();
            let mut f = garbage(t, &from, desc.end.as_deref(), gone, KEYS, ENTRIES)?;
            let records = std::mem::take(&mut f.records);
            Ok((f, old(t, records)?, never_collected(t, desc.id)?))
        });
        let (found, old, first) = match found {
            Ok(f) => f,
            Err(e) => {
                nucleus_platform::log!("nucleus-server: collecting range {}: {e}", desc.id);
                return None;
            }
        };
        kept += found.kept;
        let mut records = Vec::new();
        if !old.is_empty() {
            match NodeTransport::new(Arc::clone(node), false) {
                Ok(t) => records = block_on(settle(&t, old)),
                Err(e) => {
                    nucleus_platform::log!("nucleus-server: collecting range {}: {e}", desc.id);
                    return None;
                }
            }
            if stop.stopped() {
                return None;
            }
        }
        // (A range never collected is told its threshold even with nothing
        // to remove: from it on its records keep what their removal needs.)
        let mut left = first || !found.keys.is_empty() || !records.is_empty();
        while left {
            let op = Op::Txn(TxnOp::Collect {
                start: desc.start.clone(),
                threshold: gone,
                keys: found.keys.clone(),
                most: MOST,
                records: std::mem::take(&mut records),
            });
            let Answer::Done(Some(out)) = node.call_here(op) else {
                return None;
            };
            let Some(TxnOut::Collected(_, more)) = TxnOut::decode(&out) else {
                return None;
            };
            left = more;
            if stop.stopped() {
                return None;
            }
        }
        from = match found.next {
            Some(n) => n,
            None => return Some(kept),
        };
        let worked = began.elapsed().min(Duration::from_millis(50));
        if stop.wait(worked * VACUUM_PAUSE_FACTOR) {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(n: u64) -> Hybrid {
        Hybrid::at(n)
    }

    #[test]
    fn a_range_is_due_by_what_is_old_enough() {
        let mut k = Known::default();
        // First seen: at once, and once more when its past is old.
        k.count(at(1_000), at(900), 0);
        assert!(k.due(at(900)));
        k.done(at(1_000), at(900), 10_000);
        k.count(at(1_050), at(950), 5_000);
        assert!(!k.due(at(950)), "nothing of the 5,000 is old enough");
        k.count(at(1_100), at(1_000), 5_000);
        assert!(k.due(at(1_000)), "its past is");
        k.done(at(1_100), at(1_000), 10_000);
        assert_eq!((k.at, k.collected), (None, 0));
        // Then by the counts: a thousand, and a fifth of 10,000.
        k.count(at(1_150), at(1_050), 5_000);
        assert!(k.due(at(1_050)));
        k.done(at(1_150), at(1_050), 10_000);
        k.count(at(1_200), at(1_100), 7_999);
        k.count(at(1_300), at(1_200), 8_000);
        assert!(!k.due(at(1_200)), "2,999");
        k.count(at(1_400), at(1_300), 8_000);
        assert!(k.due(at(1_300)));
        // Counted anew: its past is not known again.
        k.done(at(1_400), at(1_300), 10_000);
        k.count(at(1_500), at(1_400), 3);
        assert!(k.due(at(1_400)));
    }
}
