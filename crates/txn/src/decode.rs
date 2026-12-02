//! The log decoded into commits (PLAN.md §M17.5 R1, D25): what a replica
//! applies.
//!
//! The store's log holds key batches in commit order, each with a `meta`.
//! A commit's batch carries its timestamp — one past the last — and every
//! other batch (a large transaction's spilled intents, a savepoint's
//! undoing of them, the vacuum's rewrites and deletes, a fresh range's
//! mark) the last commit's: a batch whose meta passes every meta before it
//! is a commit, at that timestamp, and only a commit changes what a
//! snapshot sees.
//!
//! A commit's writes are its versions at its timestamp — and, for a
//! transaction that spilled, its intents, logged in batches before the
//! commit and gathered here by transaction id until its status record
//! (`00 02 | id → ts`) comes with the commit (PostgreSQL's reorder
//! buffer).  An intent deleted before then (a savepoint rolled back, the
//! transaction aborted) is dropped; a transaction that ends without a
//! status leaves intents the vacuum may sweep with no delete logged (and
//! one cut short by a crash, intents nobody deletes): [`LogReader`] drops
//! them once past a point of the log where the transaction no longer ran
//! ([`Decoder::forget_except`]).  A version deleted is the vacuum's (a delete is a tombstone
//! version): passed over.  A commit's time, with a retention by time, is
//! its commit-time record.
//!
//! Not in the log, and so not decoded: what a transaction writes into a
//! fresh range without the WAL (D16; turned off while a replica follows),
//! and branches (§M14.13).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use nucleus_storage::{Lsn, Store, decode_logged};

use crate::engine::{Inner, Timestamp};
use crate::error::{Error, Result};
use crate::mvcc::{STATUS, decode_key, decode_time, decode_value, intent_of, is_reserved};

/// A user key's write: its value, `None` a delete.
pub type Write = (Vec<u8>, Option<Vec<u8>>);

/// A commit as the log holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Its timestamp.
    pub ts: Timestamp,
    /// Its time (µs since the Unix epoch), with a retention by time.
    pub time: Option<u64>,
    /// What it wrote, by user key, ascending, each key once.
    pub writes: Vec<Write>,
}

/// Turns the log's records, in order, into commits.
#[derive(Debug, Default)]
pub struct Decoder {
    /// The last commit's timestamp seen (or given: commits at or before
    /// it are already had, and passed over).
    last: u64,
    /// Commits at or before this one are not returned.
    after: u64,
    /// Spilled intents by transaction, until its commit.
    pending: HashMap<u64, BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    /// Their bytes.
    pending_bytes: usize,
    /// Where each such transaction's first intent is in the log: decoding
    /// again must start there to gather it ([`Decoder::restart`]).
    firsts: HashMap<u64, Lsn>,
}

fn corrupt(reason: &'static str) -> Error {
    Error::Corrupt(reason)
}

impl Decoder {
    /// A decoder of the log from a record where no commit after `after`
    /// has begun to be logged: commits at or before `after` are passed
    /// over (a replica has them), the ones after it returned.
    pub fn new(after: Timestamp) -> Self {
        Self {
            last: after.0,
            after: after.0,
            ..Self::default()
        }
    }

    /// The last commit's timestamp the log has shown.
    pub fn last(&self) -> Timestamp {
        Timestamp(self.last)
    }

    /// The bytes of spilled intents held for transactions not yet
    /// committed.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Transactions with spilled intents held.
    pub fn pending(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.keys().copied()
    }

    /// Drops the intents of every transaction `running` does not name: a
    /// transaction that ended without committing, read up to a point of
    /// the log after which no commit of theirs can come (its owner took
    /// `running` before reading there).
    pub fn forget_except(&mut self, running: impl Fn(u64) -> bool) {
        let mut gone = 0;
        self.pending.retain(|id, writes| {
            let keep = running(*id);
            if !keep {
                gone += writes
                    .iter()
                    .map(|(k, v)| k.len() + v.as_ref().map_or(0, Vec::len))
                    .sum::<usize>();
            }
            keep
        });
        self.firsts.retain(|id, _| self.pending.contains_key(id));
        self.pending_bytes -= gone;
    }

    /// Where decoding must start again to give the commits after the last
    /// one it gave, being at `at` in the log: there, or at the first
    /// intent of a transaction it holds (PostgreSQL's `restart_lsn`).
    pub fn restart(&self, at: Lsn) -> Lsn {
        self.firsts
            .values()
            .copied()
            .chain([at])
            .min()
            .unwrap_or(at)
    }

    /// One record of the log, at `lsn`: the commit it is, if it is one
    /// after the decoder's start.
    pub fn feed(&mut self, lsn: Lsn, payload: &[u8]) -> Result<Option<Commit>> {
        let logged = decode_logged(payload)?;
        if !logged.moves.is_empty() {
            return Err(corrupt(
                "a logged batch moves values, which no transaction does",
            ));
        }
        let commit = logged.meta > self.last;
        let ts = logged.meta;
        let mut writes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut committed = Vec::new();
        let mut time = None;
        let ops = logged
            .ops
            .into_iter()
            .chain(logged.deferred.into_iter().map(|(k, v)| (k, Some(v))));
        for (key, value) in ops {
            if is_reserved(&key) {
                if let (true, Some(v)) = (commit, &value) {
                    if let Some(id) = key.strip_prefix(&STATUS[..]) {
                        let id = u64::from_be_bytes(
                            id.try_into()
                                .map_err(|_| corrupt("a status record's key"))?,
                        );
                        let at = u64::from_be_bytes(
                            v.as_slice()
                                .try_into()
                                .map_err(|_| corrupt("a status record's value"))?,
                        );
                        if at != ts {
                            return Err(corrupt("a commit's status record names another commit"));
                        }
                        committed.push(id);
                    } else if let Some((at, us)) = decode_time(&key, v)
                        && at == ts
                    {
                        time = Some(us);
                    }
                }
                continue;
            }
            let Some((user, vts)) = decode_key(&key) else {
                return Err(corrupt("a key that is neither a version nor reserved"));
            };
            let stored = |v: &[u8]| {
                decode_value(v)
                    .map(|v| v.map(<[u8]>::to_vec))
                    .ok_or_else(|| corrupt("a malformed value"))
            };
            if let Some(id) = intent_of(vts) {
                self.firsts.entry(id).or_insert(lsn);
                let pending = self.pending.entry(id).or_default();
                let old = match &value {
                    Some(v) => pending.insert(user.clone(), stored(v)?),
                    None => pending.remove(&user),
                };
                if let Some(old) = old {
                    self.pending_bytes -= user.len() + old.as_ref().map_or(0, Vec::len);
                }
                if let Some(Some(v)) = pending.get(&user) {
                    self.pending_bytes += user.len() + v.len();
                } else if pending.contains_key(&user) {
                    self.pending_bytes += user.len();
                }
                if pending.is_empty() {
                    self.pending.remove(&id);
                    self.firsts.remove(&id);
                }
            } else if let (true, true, Some(v)) = (commit, vts == ts, &value) {
                writes.insert(user, stored(v)?);
            }
            // A version deleted, or written at another time: the vacuum's.
        }
        if !commit {
            return Ok(None);
        }
        self.last = ts;
        for id in committed {
            // Written again after it spilled, the commit's version is the
            // write (and the intent was deleted in the same batch).
            self.firsts.remove(&id);
            for (k, v) in self.pending.remove(&id).unwrap_or_default() {
                self.pending_bytes -= k.len() + v.as_ref().map_or(0, Vec::len);
                writes.entry(k).or_insert(v);
            }
        }
        if ts <= self.after {
            return Ok(None);
        }
        Ok(Some(Commit {
            ts: Timestamp(ts),
            time,
            writes: writes.into_iter().collect(),
        }))
    }
}

/// The spilling transactions at one point of the log
/// (`Inner::spill_horizon`).
#[derive(Clone, Debug)]
pub(crate) struct Horizon {
    /// The log's end then.
    pub(crate) end: Lsn,
    /// The next transaction id to spill then.
    pub(crate) next: u64,
    /// Those spilling then.
    pub(crate) running: BTreeSet<u64>,
}

/// A commit read from the log, and where it ends there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    /// The commit.
    pub commit: Commit,
    /// The LSN after its record.
    pub end: Lsn,
    /// Where decoding must start again to give the commits after it
    /// ([`Decoder::restart`]): what a replica keeps with it.
    pub restart: Lsn,
}

/// The commits of a database's log as they come ([`crate::Engine::read_commits`]).
pub struct LogReader {
    store: Arc<Store>,
    engine: Weak<Inner>,
    decoder: Decoder,
    at: Lsn,
    /// Taken while the decoder held intents; applied once read past.
    horizon: Option<Horizon>,
}

impl std::fmt::Debug for LogReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogReader")
            .field("at", &self.at)
            .field("last", &self.decoder.last())
            .finish_non_exhaustive()
    }
}

impl LogReader {
    pub(crate) fn new(engine: &Arc<Inner>, from: Lsn, after: Timestamp) -> Self {
        Self {
            store: Arc::clone(&engine.store),
            engine: Arc::downgrade(engine),
            decoder: Decoder::new(after),
            at: from,
            horizon: None,
        }
    }

    /// Drops the intents of transactions ended without committing: those
    /// the decoder held when a horizon was taken, below its next id and
    /// not running then, once the reader is past its end (where any commit
    /// of theirs would be).  Otherwise they would be held — and the log
    /// with them, from their first intent — for ever.
    fn sweep(&mut self) {
        if let Some(h) = &self.horizon
            && self.at >= h.end
        {
            self.decoder
                .forget_except(|id| id >= h.next || h.running.contains(&id));
            self.horizon = None;
        }
        if self.horizon.is_none()
            && self.decoder.pending.keys().next().is_some()
            && let Some(engine) = self.engine.upgrade()
        {
            self.horizon = Some(engine.spill_horizon());
        }
    }

    /// Where it is in the log.
    pub fn at(&self) -> Lsn {
        self.at
    }

    /// Where reading must start again to give the commits after the last
    /// one given ([`Decoder::restart`]).
    pub fn restart(&self) -> Lsn {
        self.decoder.restart(self.at)
    }

    /// The decoder ([`Decoder::forget_except`], its pending bytes).
    pub fn decoder(&mut self) -> &mut Decoder {
        &mut self.decoder
    }

    /// The next commits in the log, at most `max`, waiting up to `timeout`
    /// for the log to grow when none is there yet: none after it.
    pub fn next(&mut self, max: usize, timeout: Duration) -> Result<Vec<Read>> {
        self.sweep();
        let mut out = Vec::new();
        for waited in [false, true] {
            if waited {
                if !out.is_empty() {
                    break;
                }
                self.store.wait_log(self.at, timeout);
            }
            loop {
                let until = self.store.log_durable();
                if self.at >= until || out.len() >= max {
                    break;
                }
                let decoder = &mut self.decoder;
                let mut failed = None;
                let next = self.store.read_log(self.at, until, |lsn, end, payload| {
                    match decoder.feed(lsn, payload) {
                        Ok(Some(commit)) => {
                            let restart = decoder.restart(end);
                            out.push(Read {
                                commit,
                                end,
                                restart,
                            });
                        }
                        Ok(None) => {}
                        Err(e) => {
                            failed = Some(e);
                            return Ok(false);
                        }
                    }
                    Ok(out.len() < max)
                })?;
                if let Some(e) = failed {
                    return Err(e);
                }
                if next == self.at {
                    break;
                }
                self.at = next;
                self.sweep();
            }
        }
        Ok(out)
    }
}
