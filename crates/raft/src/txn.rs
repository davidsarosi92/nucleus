// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Transactions across ranges: the coordinator (PLAN.md §M21 T3–T5,
//! D29).
//!
//! A transaction reads at its timestamp — taken from the cluster's
//! source when it begins ([`crate::time`]) — and keeps its writes until
//! it commits.  Each read leaves a mark at its timestamp
//! ([`crate::mvcc`]), so a later write by another lands above it.  At
//! commit:
//!
//! - **no writes**: nothing to do — its reads are as of its timestamp;
//! - **writes on one range**: committed by one command at its timestamp
//!   (one phase, no intent, no record — CockroachDB's 1PC);
//! - **writes on several**: committed in parallel (§M21 T6) — its record
//!   staged beside its first write's key (the anchor), listing its
//!   writes, and an intent written on each key, all at once: once every
//!   intent is there at or below the staged timestamp it is committed,
//!   one round after its reads; the record is marked committed and the
//!   intents resolved after the answer.  A staging record met by
//!   another (older, or the record silent) is *recovered*: each write
//!   queried — all there, committed; one missing, prevented from ever
//!   landing below, and aborted (CockroachDB's parallel commits).
//!
//! A write pushed above its timestamp (by a read after it, or a version
//! committed since) moves the transaction there: its reads are
//! *refreshed* — checked unchanged up to the new timestamp, and marked
//! there — or it aborts with [`Error::Retry`] (CockroachDB's read
//! refreshes).  A read that meets a version within its uncertainty
//! interval moves it the same way (§M21 T5, hybrid clocks).
//!
//! Conflicts on an intent are settled by age, **wound-wait** (Rosenkrantz,
//! Stearns and Lewis 1978; Spanner): the transaction ranked older — by
//! the timestamp its first attempt began at, kept through its retries —
//! aborts the younger's record (a staging one: recovers it) and goes
//! on; the younger waits.  A wait is always on an older one, so waits
//! form no cycle; a record silent past [`EXPIRY`] is aborted (staging:
//! recovered) by whoever meets it.
//!
//! The coordinator is `async`, over a [`Transport`]: the simulator polls
//! it step by step (deterministic), a host runs it to the end
//! ([`block_on`]).  Every wait is bounded: a transaction past its
//! deadline gives up with [`Error::Unavailable`].

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use crate::mvcc::{
    Intent, OnePhase, Outcome, Put, Read, Record, RecordOp, Row, Scan, Status, TxnId, TxnOp,
    TxnOut, Written, older,
};
use crate::time::Hybrid;

/// A record silent this long (µs) is taken for abandoned (a parallel
/// commit stages its record again, so says it is alive, at least every
/// [`WAIT_MAX`] while it waits).
pub const EXPIRY: u64 = 2_000_000;
/// The first wait on an older transaction's intent (µs); doubled each
/// time, up to [`WAIT_MAX`].
pub const WAIT: u64 = 1_000;
#[allow(missing_docs)]
pub const WAIT_MAX: u64 = 100_000;
/// A younger pusher's wait on a staging record before it looks whether
/// every write is there (gh #41): past a parallel commit's round, well
/// short of the record's expiry.
const LOOK_AFTER: u64 = 16 * WAIT;

/// Times a commit given up asks for its own record at least, its deadline
/// past or not, before its outcome is left unknown ([`Error::Ambiguous`]).
/// The keys [`settle`] asks about at once.
const SETTLE_AT_ONCE: usize = 64;

const GIVE_UP_TRIES: u32 = 5;
/// How long a transaction may take, retries of its commands included
/// (µs), by default.
pub const DEADLINE: u64 = 10_000_000;

/// Why a command did not come back with its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A span's range is not where the routing said (split, merged): the
    /// coordinator asks for the bounds again.
    Moved,
    /// Not run: nowhere to run it now.
    Unavailable,
    /// Sent, no answer: it may have run.
    Ambiguous,
}

/// Where the coordinator runs: how it reaches the ranges, the source of
/// timestamps and the clock.
pub trait Transport {
    /// `op` run on the range holding its key (a span's start; a one-phase
    /// commit's keys all on it), sent again where the routing says until
    /// answered or failed.
    fn call(&self, op: TxnOp) -> impl Future<Output = Result<TxnOut, Fault>>;
    /// A timestamp from the cluster's source.
    fn timestamp(&self) -> impl Future<Output = Result<Hybrid, Fault>>;
    /// Returns once every timestamp the source hands out after it is
    /// above `ts` (commit wait: an oracle asked again until past it; a
    /// hybrid clock is past it already — see [`Txn::commit`]).
    fn wait_past(&self, ts: Hybrid) -> impl Future<Output = Result<(), Fault>>;
    /// Returns after `micros`.
    fn sleep(&self, micros: u64) -> impl Future<Output = ()>;
    /// The clock now (heartbeats, pushes, deadlines).
    fn now(&self) -> Hybrid;
    /// Where the range holding `key` ends, as the routing has it (`None`:
    /// the last range).
    fn bound(&self, key: &[u8]) -> Option<Vec<u8>>;
    /// A new transaction's id: random, never 0 (a cluster's: its
    /// coordinator's node in the high half, for [`Transport::gone`]).
    fn txn_id(&self) -> TxnId;
    /// Whether transaction `txn`'s coordinator is gone — its node, as
    /// the id names it, does not answer (killed, paused, cut off): its
    /// record is then taken for abandoned at once, not at its expiry
    /// (gh #41).  A coordinator taken for gone wrongly only retries.
    /// By default never.
    fn gone(&self, txn: TxnId) -> impl Future<Output = bool> {
        let _ = txn;
        async { false }
    }
    /// Returns once transaction `txn`'s [`Committed::finish`] is done, if
    /// a coordinator using this transport committed it and its finish is
    /// running (a client's next transaction meeting its last one's
    /// intents, gh #36) — woken when it ends, bounded: whether it waited.
    /// Its intents are then resolved (or, the finish failed, met again and
    /// pushed).  Not resolved by the waiter: an intent resolved before the
    /// record says committed would read, to another recovering it, as a
    /// write never made — and abort it.  By default never.
    fn finished(&self, txn: TxnId) -> impl Future<Output = bool> {
        let _ = txn;
        async { false }
    }
    /// Waits at most `micros` for transaction `txn`'s record beside
    /// `anchor` to leave status `seen` ([`crate::mvcc::status_of`]) —
    /// told by its range's leader the moment it does (gh #36, CockroachDB's
    /// wait queue) — and returns it if it ended then (committed or
    /// aborted).  By default a sleep of `micros`.
    fn watch(
        &self,
        anchor: &[u8],
        txn: TxnId,
        seen: u8,
        micros: u64,
    ) -> impl Future<Output = Option<Record>> {
        let _ = (anchor, txn, seen);
        async move {
            if micros > 0 {
                self.sleep(micros).await;
            }
            None
        }
    }
    /// The bound on clock offset (µs): 0 for the oracle — no uncertainty.
    fn max_offset(&self) -> u64;
    /// `ops` sent at once (a parallel commit's record and writes, a
    /// recovery's queries): their results, in order.  By default one
    /// after another.
    fn call_all(&self, ops: Vec<TxnOp>) -> impl Future<Output = Vec<Result<TxnOut, Fault>>> {
        async move {
            let mut outs = Vec::with_capacity(ops.len());
            for op in ops {
                outs.push(self.call(op).await);
            }
            outs
        }
    }
    /// A scan `op` with `fragment` (§M22 Q1): the layer above's, run by
    /// the range on the rows it read before they are sent — some passed
    /// over, others changed, as the fragment says; every row it would keep
    /// comes.  By default the fragment is left out: every row comes, which
    /// the layer above, checking each row it reads, takes as well.
    fn call_where(
        &self,
        op: TxnOp,
        fragment: &[u8],
    ) -> impl Future<Output = Result<TxnOut, Fault>> {
        let _ = fragment;
        self.call(op)
    }
    /// Scans `ops` with `fragment` sent at once (§M22: a statement's
    /// ranges read together): their results, in order.  By default one
    /// after another.
    fn call_all_where(
        &self,
        ops: Vec<TxnOp>,
        fragment: &[u8],
    ) -> impl Future<Output = Vec<Result<TxnOut, Fault>>> {
        async move {
            let mut outs = Vec::with_capacity(ops.len());
            for op in ops {
                outs.push(self.call_where(op, fragment).await);
            }
            outs
        }
    }
    /// A test's fault (§M21 T6): whether this parallel commit's
    /// coordinator dies having sent its record and all its writes but
    /// one.  Never, but in the simulator.
    fn die(&self) -> bool {
        false
    }
}

macro_rules! delegate {
    () => {
        fn call(&self, op: TxnOp) -> impl Future<Output = Result<TxnOut, Fault>> {
            (**self).call(op)
        }
        fn timestamp(&self) -> impl Future<Output = Result<Hybrid, Fault>> {
            (**self).timestamp()
        }
        fn wait_past(&self, ts: Hybrid) -> impl Future<Output = Result<(), Fault>> {
            (**self).wait_past(ts)
        }
        fn sleep(&self, micros: u64) -> impl Future<Output = ()> {
            (**self).sleep(micros)
        }
        fn now(&self) -> Hybrid {
            (**self).now()
        }
        fn bound(&self, key: &[u8]) -> Option<Vec<u8>> {
            (**self).bound(key)
        }
        fn txn_id(&self) -> TxnId {
            (**self).txn_id()
        }
        fn max_offset(&self) -> u64 {
            (**self).max_offset()
        }
        fn call_all(&self, ops: Vec<TxnOp>) -> impl Future<Output = Vec<Result<TxnOut, Fault>>> {
            (**self).call_all(ops)
        }
        fn call_where(
            &self,
            op: TxnOp,
            fragment: &[u8],
        ) -> impl Future<Output = Result<TxnOut, Fault>> {
            (**self).call_where(op, fragment)
        }
        fn call_all_where(
            &self,
            ops: Vec<TxnOp>,
            fragment: &[u8],
        ) -> impl Future<Output = Vec<Result<TxnOut, Fault>>> {
            (**self).call_all_where(ops, fragment)
        }
        fn finished(&self, txn: TxnId) -> impl Future<Output = bool> {
            (**self).finished(txn)
        }
        fn gone(&self, txn: TxnId) -> impl Future<Output = bool> {
            (**self).gone(txn)
        }
        fn watch(
            &self,
            anchor: &[u8],
            txn: TxnId,
            seen: u8,
            micros: u64,
        ) -> impl Future<Output = Option<Record>> {
            (**self).watch(anchor, txn, seen, micros)
        }
        fn die(&self) -> bool {
            (**self).die()
        }
    };
}

impl<T: Transport + ?Sized> Transport for &T {
    delegate!();
}

impl<T: Transport + ?Sized> Transport for std::sync::Arc<T> {
    delegate!();
}

/// Why a transaction did not commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Aborted, nothing of it took effect: run it again (as a new
    /// attempt of the same rank, [`Txn::retry`]).
    Retry(&'static str),
    /// Not committed, nothing of it took effect: the cluster could not be
    /// reached in time.
    Unavailable,
    /// May or may not have committed: an answer to its commit was lost.
    Ambiguous,
    /// A read in the past ([`Txn::at`]) below what its range was collected
    /// up to (gh #61): what it asks for is gone.
    TooOld,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Retry(why) => write!(f, "transaction aborted, to retry: {why}"),
            Error::Unavailable => f.write_str("transaction not committed: cluster unavailable"),
            Error::Ambiguous => f.write_str("transaction's commit unknown: its answer was lost"),
            Error::TooOld => f.write_str("snapshot too old: its versions were collected"),
        }
    }
}

impl std::error::Error for Error {}

fn fault(f: Fault) -> Error {
    match f {
        Fault::Ambiguous => Error::Ambiguous,
        Fault::Moved | Fault::Unavailable => Error::Unavailable,
    }
}

/// `a` and `b` as span ends (`None`: past the last key): the lower.
fn min_end(a: Option<&[u8]>, b: Option<&[u8]>) -> Option<Vec<u8>> {
    match (a, b) {
        (None, x) | (x, None) => x.map(<[u8]>::to_vec),
        (Some(a), Some(b)) => Some(a.min(b).to_vec()),
    }
}

/// Keys `[start, end)` a transaction scanned (`end` `None`: to the last).
type Span = (Vec<u8>, Option<Vec<u8>>);

/// A transaction under way.
#[derive(Debug)]
pub struct Txn<T: Transport> {
    t: T,
    id: TxnId,
    /// Its rank: when its first attempt began.
    rank: Hybrid,
    /// It reads at this.
    ts: Hybrid,
    /// Versions up to this may have been written before it began.
    limit: Hybrid,
    /// Its clock's micros at begin, and the deadline's.
    deadline: u64,
    /// Spans it scanned.
    reads: Vec<Span>,
    /// Keys it read, each once, with the value it read: read again, the
    /// value is the same (no write goes in below a read mark, and a move
    /// refreshes each first) — a statement's catalog keys are read once
    /// a transaction, not once a statement.
    seen: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Its savepoints, the innermost last: what each key written since
    /// was before (`None`: not written).
    #[allow(clippy::type_complexity)]
    savepoints: Vec<BTreeMap<Vec<u8>, Option<Option<Vec<u8>>>>>,
    /// Its commands' count (for the tests' and benchmarks' counts).
    pub calls: u64,
    /// Its timestamp was named by who asked ([`Txn::at`]): never moved.
    fixed: bool,
}

impl<T: Transport> Txn<T> {
    /// Begun: a timestamp taken.  `rank`: an earlier attempt's (a retry
    /// keeps its age).
    pub async fn begin(t: T, rank: Option<Hybrid>) -> Result<Self, Error> {
        let start = t.now().micros();
        let ts = t.timestamp().await.map_err(fault)?;
        let off = t.max_offset();
        let limit = if off == 0 {
            ts
        } else {
            Hybrid::new(ts.micros() + off + 1, 0)
        };
        let id = t.txn_id();
        Ok(Self {
            t,
            id,
            rank: rank.unwrap_or(ts),
            ts,
            limit,
            deadline: start + DEADLINE,
            reads: Vec::new(),
            seen: BTreeMap::new(),
            writes: BTreeMap::new(),
            savepoints: Vec::new(),
            calls: 0,
            fixed: false,
        })
    }

    /// A read-only transaction at `ts`, a timestamp in the past (PLAN.md
    /// §M25 G4: `AS OF`) — nothing uncertain, the reader named its time:
    /// what its transport reads there, a member near it may answer when
    /// its range is closed past `ts` ([`crate::node::Node::closed_read`]).
    pub fn at(t: T, ts: Hybrid) -> Self {
        let start = t.now().micros();
        let id = t.txn_id();
        Self {
            t,
            id,
            rank: ts,
            ts,
            limit: ts,
            deadline: start + DEADLINE,
            reads: Vec::new(),
            seen: BTreeMap::new(),
            writes: BTreeMap::new(),
            savepoints: Vec::new(),
            calls: 0,
            fixed: true,
        }
    }

    /// Its id.
    pub fn id(&self) -> TxnId {
        self.id
    }

    /// Its rank (pass it to the next attempt).
    pub fn rank(&self) -> Hybrid {
        self.rank
    }

    /// Its timestamp now.
    pub fn ts(&self) -> Hybrid {
        self.ts
    }

    /// The next attempt after `Retry`: a new transaction of the same rank.
    pub async fn retry(self) -> Result<Self, Error> {
        let rank = self.rank;
        Txn::begin(self.t, Some(rank)).await
    }

    fn late(&self) -> Result<(), Error> {
        if self.t.now().micros() > self.deadline {
            Err(Error::Unavailable)
        } else {
            Ok(())
        }
    }

    async fn call(&mut self, op: TxnOp) -> Result<TxnOut, Fault> {
        self.calls += 1;
        self.t.call(op).await
    }

    async fn must(&mut self, op: TxnOp) -> Result<TxnOut, Error> {
        self.late()?;
        self.call(op).await.map_err(fault)
    }

    /// Key `k`'s value as of its timestamp (its own write, if it wrote it).
    pub async fn get(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if let Some(v) = self.writes.get(k).or_else(|| self.seen.get(k)) {
            return Ok(v.clone());
        }
        let mut wait = WAIT;
        loop {
            let op = TxnOp::Read {
                key: k.to_vec(),
                ts: self.ts,
                limit: self.limit,
                txn: Some(self.id),
            };
            match self.must(op).await? {
                TxnOut::Read(Read::Value(v, _)) => {
                    self.seen.insert(k.to_vec(), v.clone());
                    return Ok(v);
                }
                TxnOut::Read(Read::Uncertain(at)) => self.move_to(at).await?,
                TxnOut::Read(Read::Locked(i)) => self.conflict(k, &i, &mut wait).await?,
                _ => return Err(Error::Unavailable),
            }
        }
    }

    /// Each of `keys`' values as of its timestamp (its own writes, if it
    /// wrote them), in their order: those of one range read in one command
    /// ([`TxnOp::Reads`]), every range's sent at once (§M22 Q3: a lookup
    /// join's keys).
    pub async fn get_many(&mut self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        let mut out: Vec<Option<Option<Vec<u8>>>> = keys
            .iter()
            .map(|k| self.writes.get(*k).or_else(|| self.seen.get(*k)).cloned())
            .collect();
        let mut wait = WAIT;
        loop {
            // The keys left, in order, cut where their ranges end.
            let mut left: Vec<usize> = (0..keys.len()).filter(|&i| out[i].is_none()).collect();
            if left.is_empty() {
                break;
            }
            left.sort_by(|&a, &b| keys[a].cmp(keys[b]));
            left.dedup_by(|a, b| keys[*a] == keys[*b]);
            let mut groups: Vec<Vec<usize>> = Vec::new();
            let mut bound: Option<Option<Vec<u8>>> = None;
            for i in left {
                let inside = match &bound {
                    Some(b) => b.as_deref().is_none_or(|e| keys[i] < e),
                    None => false,
                };
                if !inside {
                    bound = Some(self.t.bound(keys[i]));
                    groups.push(Vec::new());
                }
                if let Some(g) = groups.last_mut() {
                    g.push(i);
                }
            }
            let ops: Vec<TxnOp> = groups
                .iter()
                .map(|g| TxnOp::Reads {
                    keys: g.iter().map(|&i| keys[i].to_vec()).collect(),
                    ts: self.ts,
                    limit: self.limit,
                    txn: Some(self.id),
                })
                .collect();
            self.late()?;
            self.calls += ops.len() as u64;
            let outs = self.t.call_all(ops).await;
            let mut uncertain: Option<Hybrid> = None;
            let mut locked: Option<(Vec<u8>, Intent)> = None;
            for (g, got) in groups.iter().zip(outs) {
                let reads = match got {
                    // The range cut or moved: its keys again, cut anew.
                    Err(Fault::Moved) => continue,
                    Err(f) => return Err(fault(f)),
                    Ok(TxnOut::Reads(reads)) if reads.len() == g.len() => reads,
                    Ok(_) => return Err(Error::Unavailable),
                };
                for (&i, read) in g.iter().zip(reads) {
                    match read {
                        Read::Value(v, _) => {
                            self.seen.insert(keys[i].to_vec(), v.clone());
                            out[i] = Some(v);
                        }
                        Read::Uncertain(at) => uncertain = uncertain.max(Some(at)),
                        Read::Locked(intent) => {
                            if locked.is_none() {
                                locked = Some((keys[i].to_vec(), intent));
                            }
                        }
                    }
                }
            }
            // The same key asked twice: read once.
            for i in 0..keys.len() {
                if out[i].is_none()
                    && let Some(v) = self.seen.get(keys[i])
                {
                    out[i] = Some(v.clone());
                }
            }
            if let Some(at) = uncertain {
                self.move_to(at).await?;
            } else if let Some((k, intent)) = locked {
                self.conflict(&k, &intent, &mut wait).await?;
            }
        }
        Ok(out.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// Each of `spans`' rows (`[start, end)`), in order, as of its
    /// timestamp, its own writes among them: the spans of one range read in
    /// one command ([`TxnOp::Scans`]), every range's sent at once (§M22: a
    /// lookup join's key prefixes); a span a range's end cuts read on in
    /// the next round.
    pub async fn scan_many(&mut self, spans: &[(&[u8], &[u8])]) -> Result<Vec<Vec<Row>>, Error> {
        // Rows a span gives at most a round (a lookup's are a few).
        const PAGE: u32 = 1024;
        let fresh = || -> Vec<Option<Vec<u8>>> {
            spans
                .iter()
                .map(|(a, b)| (a < b).then(|| a.to_vec()))
                .collect()
        };
        // Per span: its rows so far, and where it goes on (`None`: read).
        let mut rows: Vec<Vec<Row>> = vec![Vec::new(); spans.len()];
        let mut at = fresh();
        let mut wait = WAIT;
        loop {
            let mut left: Vec<usize> = (0..spans.len()).filter(|&i| at[i].is_some()).collect();
            if left.is_empty() {
                break;
            }
            left.sort_by(|&a, &b| at[a].cmp(&at[b]));
            // Cut by range: each span's piece up to its range's end.
            let mut groups: Vec<Vec<(usize, Vec<u8>, Vec<u8>)>> = Vec::new();
            let mut bound: Option<Option<Vec<u8>>> = None;
            for i in left {
                let cur = at[i].clone().unwrap_or_default();
                let inside = match &bound {
                    Some(b) => b.as_deref().is_none_or(|e| cur.as_slice() < e),
                    None => false,
                };
                if !inside {
                    bound = Some(self.t.bound(&cur));
                    groups.push(Vec::new());
                }
                let end = spans[i].1;
                let piece = match bound.as_ref().and_then(Option::as_deref) {
                    Some(b) if b < end => b.to_vec(),
                    _ => end.to_vec(),
                };
                if let Some(g) = groups.last_mut() {
                    g.push((i, cur, piece));
                }
            }
            let ops: Vec<TxnOp> = groups
                .iter()
                .map(|g| TxnOp::Scans {
                    spans: g.iter().map(|(_, a, b)| (a.clone(), b.clone())).collect(),
                    ts: self.ts,
                    limit: self.limit,
                    txn: Some(self.id),
                    max: PAGE,
                })
                .collect();
            self.late()?;
            self.calls += ops.len() as u64;
            let outs = self.t.call_all(ops).await;
            let mut uncertain: Option<Hybrid> = None;
            let mut locked: Option<(Vec<u8>, Intent)> = None;
            for (g, got) in groups.iter().zip(outs) {
                let scans = match got {
                    // The range cut or moved: its spans again, cut anew.
                    Err(Fault::Moved) => continue,
                    Err(f) => return Err(fault(f)),
                    Ok(TxnOut::Scans(scans)) if scans.len() == g.len() => scans,
                    Ok(_) => return Err(Error::Unavailable),
                };
                for ((i, _, piece), scan) in g.iter().zip(scans) {
                    match scan {
                        Scan::Rows(got, resume) => {
                            rows[*i].extend(got);
                            at[*i] = match resume {
                                Some(k) => Some(k),
                                None if piece.as_slice() < spans[*i].1 => Some(piece.clone()),
                                None => None,
                            };
                        }
                        // Read again from where it was, once resolved.
                        Scan::Locked(k, intent) => {
                            if locked.is_none() {
                                locked = Some((k, intent));
                            }
                        }
                        Scan::Uncertain(t) => uncertain = uncertain.max(Some(t)),
                    }
                }
            }
            if let Some(t) = uncertain {
                // Its timestamp moved: every span read again at it.
                self.move_to(t).await?;
                rows.iter_mut().for_each(Vec::clear);
                at = fresh();
            } else if let Some((k, intent)) = locked {
                self.conflict(&k, &intent, &mut wait).await?;
            }
        }
        Ok(spans
            .iter()
            .zip(rows)
            .map(|((a, b), got)| {
                self.reads.push((a.to_vec(), Some(b.to_vec())));
                let mut all: BTreeMap<Vec<u8>, Vec<u8>> = got.into_iter().collect();
                for (k, v) in self
                    .writes
                    .range(a.to_vec()..)
                    .take_while(|(k, _)| k.as_slice() < *b)
                {
                    match v {
                        Some(v) => all.insert(k.clone(), v.clone()),
                        None => all.remove(k),
                    };
                }
                all.into_iter().collect()
            })
            .collect())
    }

    /// Keys `[start, end)` (`end` `None`: to the last) with their values,
    /// at most `max`, in order — its own writes among them.
    pub async fn scan(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
        max: usize,
    ) -> Result<(Vec<Row>, Option<Vec<u8>>), Error> {
        self.scan_where(start, end, max, None).await
    }

    /// Whether this transaction has written a key in `[start, end)`
    /// (`end` `None`: to the last key) — which a range's own reads do not
    /// see until it commits.
    pub fn writes_in(&self, start: &[u8], end: Option<&[u8]>) -> bool {
        self.writes
            .range(start.to_vec()..)
            .next()
            .is_some_and(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
    }

    /// [`Txn::scan`], each range running `fragment` on the rows it read
    /// ([`Transport::call_where`], §M22 Q1): the rows it keeps, perhaps
    /// changed, and every row it would keep — `max` counting the rows the
    /// ranges read, so fewer may come with a key to go on from.  Its own
    /// writes come as written (the layer above checks them as every row).
    pub async fn scan_where(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
        max: usize,
        fragment: Option<&[u8]>,
    ) -> Result<(Vec<Row>, Option<Vec<u8>>), Error> {
        let mine = self
            .writes
            .range(start.to_vec()..)
            .take_while(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
            .count();
        // Its own deletes may hide some: read that many more.
        let want = max.saturating_add(mine);
        let mut wait = WAIT;
        'again: loop {
            let mut rows: Vec<Row> = Vec::new();
            let mut cur = start.to_vec();
            let stop: Option<Vec<u8>> = loop {
                let piece = min_end(end, self.t.bound(&cur).as_deref());
                let left = u32::try_from(want - rows.len()).unwrap_or(u32::MAX);
                let op = TxnOp::Scan {
                    start: cur.clone(),
                    end: piece.clone(),
                    ts: self.ts,
                    limit: self.limit,
                    txn: Some(self.id),
                    max: left,
                };
                self.late()?;
                let out = match fragment {
                    Some(f) => {
                        self.calls += 1;
                        self.t.call_where(op, f).await
                    }
                    None => self.call(op).await,
                };
                match out {
                    Err(Fault::Moved) => continue,
                    Err(f) => return Err(fault(f)),
                    Ok(TxnOut::Scanned(Scan::Rows(got, resume))) => {
                        rows.extend(got);
                        if let Some(k) = resume {
                            break Some(k);
                        }
                        match piece {
                            Some(p) if end.is_none_or(|e| p.as_slice() < e) => cur = p,
                            _ => break end.map(<[u8]>::to_vec),
                        }
                    }
                    Ok(TxnOut::Scanned(Scan::Locked(k, i))) => {
                        self.conflict(&k, &i, &mut wait).await?;
                        continue 'again;
                    }
                    Ok(TxnOut::Scanned(Scan::Uncertain(at))) => {
                        self.move_to(at).await?;
                        continue 'again;
                    }
                    Ok(_) => return Err(Error::Unavailable),
                }
            };
            self.reads.push((start.to_vec(), stop.clone()));
            let mut all: BTreeMap<Vec<u8>, Vec<u8>> = rows.into_iter().collect();
            for (k, v) in self
                .writes
                .range(start.to_vec()..)
                .take_while(|(k, _)| stop.as_deref().is_none_or(|e| k.as_slice() < e))
            {
                match v {
                    Some(v) => all.insert(k.clone(), v.clone()),
                    None => all.remove(k),
                };
            }
            let more = all.len() > max;
            let rows: Vec<Row> = all.into_iter().take(max).collect();
            // Where to go on: after the last row given, if some were left
            // out; where the read stopped, if before the span's end.
            let next = if more {
                rows.last().map(|(k, _)| crate::mvcc::successor(k))
            } else if stop.as_deref() != end {
                stop
            } else {
                None
            };
            return Ok((rows, next));
        }
    }

    /// [`Txn::scan_where`] over several pieces at once, each `[start,
    /// end)` within one range as the routing has it (§M22: a statement's
    /// ranges read together): each piece's rows, at most `max`, and where
    /// it goes on (`None`: read to its end) — every piece's command sent
    /// at once.  A piece whose range moved or was cut is read as
    /// [`Txn::scan_where`] reads it.  A lock waited on, or an uncertain
    /// read moving the transaction, and the round sent again.
    pub async fn scan_pieces(
        &mut self,
        pieces: &[(&[u8], &[u8])],
        max: usize,
        fragment: Option<&[u8]>,
    ) -> Result<Vec<(Vec<Row>, Option<Vec<u8>>)>, Error> {
        // Its own deletes may hide some: read that many more.
        let want: Vec<usize> = pieces
            .iter()
            .map(|(a, b)| {
                let mine = self
                    .writes
                    .range(a.to_vec()..)
                    .take_while(|(k, _)| k.as_slice() < *b)
                    .count();
                max.saturating_add(mine)
            })
            .collect();
        let mut wait = WAIT;
        let got = loop {
            let ops: Vec<TxnOp> = pieces
                .iter()
                .zip(&want)
                .map(|((a, b), &w)| TxnOp::Scan {
                    start: a.to_vec(),
                    end: Some(b.to_vec()),
                    ts: self.ts,
                    limit: self.limit,
                    txn: Some(self.id),
                    max: u32::try_from(w).unwrap_or(u32::MAX),
                })
                .collect();
            self.late()?;
            self.calls += ops.len() as u64;
            let outs = match fragment {
                Some(f) => self.t.call_all_where(ops, f).await,
                None => self.t.call_all(ops).await,
            };
            let mut got: Vec<Option<(Vec<Row>, Option<Vec<u8>>)>> = Vec::with_capacity(outs.len());
            let mut uncertain: Option<Hybrid> = None;
            let mut locked: Option<(Vec<u8>, Intent)> = None;
            for out in outs {
                match out {
                    // Read as one piece's scan below.
                    Err(Fault::Moved) => got.push(None),
                    Err(f) => return Err(fault(f)),
                    Ok(TxnOut::Scanned(Scan::Rows(rows, resume))) => got.push(Some((rows, resume))),
                    Ok(TxnOut::Scanned(Scan::Locked(k, i))) => {
                        if locked.is_none() {
                            locked = Some((k, i));
                        }
                        got.push(None);
                    }
                    Ok(TxnOut::Scanned(Scan::Uncertain(at))) => {
                        uncertain = uncertain.max(Some(at));
                        got.push(None);
                    }
                    Ok(_) => return Err(Error::Unavailable),
                }
            }
            if let Some(at) = uncertain {
                self.move_to(at).await?;
                continue;
            }
            if let Some((k, i)) = locked {
                self.conflict(&k, &i, &mut wait).await?;
                continue;
            }
            break got;
        };
        // The pieces read first, their reads recorded, then those to read
        // as one piece's scan: a timestamp that one moves refreshes the
        // others' reads too.
        let mut out: Vec<Option<(Vec<Row>, Option<Vec<u8>>)>> = Vec::with_capacity(pieces.len());
        for ((a, b), g) in pieces.iter().zip(got) {
            let Some((rows, resume)) = g else {
                out.push(None);
                continue;
            };
            // Where its read stopped: where the range would go on, or
            // the piece's end.
            let stop = resume.unwrap_or_else(|| b.to_vec());
            self.reads.push((a.to_vec(), Some(stop.clone())));
            let mut all: BTreeMap<Vec<u8>, Vec<u8>> = rows.into_iter().collect();
            for (k, v) in self
                .writes
                .range(a.to_vec()..)
                .take_while(|(k, _)| k.as_slice() < stop.as_slice())
            {
                match v {
                    Some(v) => all.insert(k.clone(), v.clone()),
                    None => all.remove(k),
                };
            }
            let more = all.len() > max;
            let rows: Vec<Row> = all.into_iter().take(max).collect();
            let next = if more {
                rows.last().map(|(k, _)| crate::mvcc::successor(k))
            } else if stop.as_slice() != *b {
                Some(stop)
            } else {
                None
            };
            out.push(Some((rows, next)));
        }
        let mut done = Vec::with_capacity(pieces.len());
        for ((a, b), o) in pieces.iter().zip(out) {
            done.push(match o {
                Some(o) => o,
                None => self.scan_where(a, Some(b), max, fragment).await?,
            });
        }
        Ok(done)
    }

    /// Key `k` set to `v` (`None`: deleted), as of its commit.
    pub fn put(&mut self, k: &[u8], v: Option<Vec<u8>>) {
        let before = self.writes.insert(k.to_vec(), v);
        if let Some(s) = self.savepoints.last_mut()
            && !s.contains_key(k)
        {
            s.insert(k.to_vec(), before);
        }
    }

    /// Sets a savepoint.  (Its writes are its own memory's until it
    /// commits: no range is asked.)
    pub fn savepoint(&mut self) {
        self.savepoints.push(BTreeMap::new());
    }

    /// Forgets the innermost savepoint, its writes kept.
    pub fn release_savepoint(&mut self) {
        if let Some(top) = self.savepoints.pop()
            && let Some(below) = self.savepoints.last_mut()
        {
            for (k, before) in top {
                below.entry(k).or_insert(before);
            }
        }
    }

    /// Takes back what was written since the innermost savepoint, which
    /// stays.  What was read stays read.
    pub fn rollback_to_savepoint(&mut self) {
        let Some(top) = self.savepoints.last_mut() else {
            return;
        };
        for (k, before) in std::mem::take(top) {
            match before {
                Some(v) => self.writes.insert(k, v),
                None => self.writes.remove(&k),
            };
        }
    }

    /// Another's intent `i` on `k` met: its record pushed — committed or
    /// aborted, the intent resolved; staging and younger than this one
    /// (or silent), recovered; still open, waited on a while.
    async fn conflict(&mut self, k: &[u8], i: &Intent, wait: &mut u64) -> Result<(), Error> {
        // Committed here, its finish on its way (a client's next
        // transaction on the keys of its last): waited for, not pushed.
        if self.t.finished(i.txn).await {
            return Ok(());
        }
        // Ended already — its finish's first round done, its intents not
        // yet resolved: looked at its range's leader, off the log (one
        // message, no round of consensus), and resolved without a push (gh
        // #36).
        let ended = self
            .t
            .watch(&i.anchor, i.txn, crate::mvcc::ANY_STATUS, 0)
            .await;
        if let Some(r) = ended {
            let outcome = match r.status {
                Status::Committed => Outcome::Commit(r.ts),
                _ => Outcome::Abort,
            };
            self.must(TxnOp::Resolve {
                key: k.to_vec(),
                txn: i.txn,
                outcome,
            })
            .await?;
            return Ok(());
        }
        // Waited on a while: its coordinator looked at — gone, its record
        // abandoned now (gh #41).
        let gone = *wait >= LOOK_AFTER && self.t.gone(i.txn).await;
        let op = TxnOp::Record {
            anchor: i.anchor.clone(),
            txn: i.txn,
            op: RecordOp::Push {
                pusher: self.id,
                pusher_ts: self.rank,
                now: self.t.now(),
                expiry: if gone { 0 } else { EXPIRY },
                since: i.ts,
            },
        };
        let rec = match self.must(op).await? {
            TxnOut::Record(r) => r,
            _ => return Err(Error::Unavailable),
        };
        let seen = crate::mvcc::status_of(rec.as_ref());
        let outcome = match rec {
            Some(Record {
                status: Status::Committed,
                ts,
                ..
            }) => Some(Outcome::Commit(ts)),
            Some(Record {
                status: Status::Aborted,
                ..
            }) => Some(Outcome::Abort),
            Some(r)
                if r.staging()
                    && (gone
                        || older(self.rank, self.id, r.rank, i.txn)
                        || self.t.now().micros() > r.heartbeat.micros().saturating_add(EXPIRY)) =>
            {
                self.late()?;
                self.recover(&i.anchor, i.txn, &r, true).await?
            }
            // Staging, younger, waited on a while: looked at, changing
            // nothing — every write there, it committed already (its
            // coordinator paused, cut off or gone before it said so: not
            // waited out to its expiry, gh #41).
            Some(r) if r.staging() && *wait >= LOOK_AFTER => {
                self.late()?;
                self.recover(&i.anchor, i.txn, &r, false).await?
            }
            // Pending or staging, older; or none yet (its record on its
            // way, a parallel commit's): waited on.
            _ => None,
        };
        let outcome = match outcome {
            Some(o) => o,
            // Waited on at its range's leader: woken as it ends (gh #36).
            None => {
                self.late()?;
                let ended = self.t.watch(&i.anchor, i.txn, seen, *wait).await;
                *wait = (*wait * 2).min(WAIT_MAX);
                match ended.map(|r| (r.status, r.ts)) {
                    Some((Status::Committed, ts)) => Outcome::Commit(ts),
                    Some((Status::Aborted, _)) => Outcome::Abort,
                    _ => return Ok(()),
                }
            }
        };
        self.must(TxnOp::Resolve {
            key: k.to_vec(),
            txn: i.txn,
            outcome,
        })
        .await?;
        Ok(())
    }

    /// Transaction `txn`'s staging record `r` beside `anchor` recovered
    /// (CockroachDB's parallel commits' recovery): each of its writes
    /// queried — all there at or below its timestamp, it committed; one
    /// not, that one prevented, and it aborted.  `None`: staged again
    /// since, or not reached.  (No deadline: its own recovery runs after
    /// its deadline too.)  Not `prevent`: a look only — every write
    /// there, committed; one not, `None` (nothing prevented: its
    /// coordinator may yet write it).
    async fn recover(
        &mut self,
        anchor: &[u8],
        txn: TxnId,
        r: &Record,
        prevent: bool,
    ) -> Result<Option<Outcome>, Error> {
        let Status::Staging(keys) = &r.status else {
            return Ok(None);
        };
        let ops: Vec<TxnOp> = keys
            .iter()
            .map(|k| TxnOp::Query {
                key: k.clone(),
                txn,
                ts: r.ts,
                by: self.id,
                prevent,
            })
            .collect();
        self.calls += ops.len() as u64;
        let mut commit = true;
        for o in self.t.call_all(ops).await {
            match o {
                Ok(TxnOut::Found(found)) => commit &= found,
                Ok(_) => return Err(Error::Unavailable),
                Err(f) => return Err(fault(f)),
            }
        }
        if !commit && !prevent {
            return Ok(None);
        }
        let op = TxnOp::Record {
            anchor: anchor.to_vec(),
            txn,
            op: RecordOp::Recover { ts: r.ts, commit },
        };
        let after = self.call(op).await.map_err(fault)?;
        Ok(match after {
            TxnOut::Record(Some(Record {
                status: Status::Committed,
                ts,
                ..
            })) => Some(Outcome::Commit(ts)),
            TxnOut::Record(Some(Record {
                status: Status::Aborted,
                ..
            })) => Some(Outcome::Abort),
            _ => None,
        })
    }

    /// Moved to `to`: every read refreshed there, or [`Error::Retry`].
    async fn move_to(&mut self, to: Hybrid) -> Result<(), Error> {
        if to <= self.ts {
            return Ok(());
        }
        if self.fixed {
            // (Nothing is uncertain to it: its range collected past it.)
            return Err(Error::TooOld);
        }
        // The keys read, all at once (one round, not one a key).
        let (from, txn) = (self.ts, self.id);
        let ops: Vec<TxnOp> = self
            .seen
            .keys()
            .map(|k| TxnOp::Refresh {
                start: k.clone(),
                end: None,
                from,
                to,
                txn,
            })
            .collect();
        if !ops.is_empty() {
            self.late()?;
            self.calls += ops.len() as u64;
            for out in self.t.call_all(ops).await {
                if !matches!(out.map_err(fault)?, TxnOut::Refreshed(true)) {
                    return Err(Error::Retry("a read changed after it"));
                }
            }
        }
        for (start, end) in self.reads.clone() {
            if !self.refresh(&start, end.as_deref(), to).await? {
                return Err(Error::Retry("a read changed after it"));
            }
        }
        self.ts = to;
        self.limit = self.limit.max(to);
        Ok(())
    }

    async fn refresh(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
        to: Hybrid,
    ) -> Result<bool, Error> {
        let (from, txn) = (self.ts, self.id);
        let mut cur = start.to_vec();
        loop {
            let piece = min_end(end, self.t.bound(&cur).as_deref());
            let op = TxnOp::Refresh {
                start: cur.clone(),
                end: Some(piece.clone()),
                from,
                to,
                txn,
            };
            self.late()?;
            match self.call(op).await {
                Err(Fault::Moved) => continue,
                Err(f) => return Err(fault(f)),
                Ok(TxnOut::Refreshed(true)) => {}
                Ok(_) => return Ok(false),
            }
            match piece {
                Some(p) if end.is_none_or(|e| p.as_slice() < e) => cur = p,
                _ => return Ok(true),
            }
        }
    }

    /// Committed: its timestamp, and what is left to do after the answer
    /// ([`Committed::finish`]).  When it returns, a transaction begun
    /// after sees it — the source is past its timestamp (commit wait;
    /// with hybrid clocks every timestamp's micros are at most the
    /// highest clock's, so a later reader's uncertainty limit is above
    /// it already).
    pub async fn commit(mut self) -> Result<Committed, Error> {
        if self.writes.is_empty() {
            return Ok(Committed::at(self.ts));
        }
        let writes: Vec<Put> = std::mem::take(&mut self.writes).into_iter().collect();
        let first = &writes[0].0;
        let last = &writes[writes.len() - 1].0;
        let one = self
            .t
            .bound(first)
            .is_none_or(|b| last.as_slice() < b.as_slice());
        if one && let Some(ts) = self.one_phase(&writes).await? {
            return Ok(Committed::at(ts));
        }
        self.parallel(writes).await
    }

    /// One command commits it, if its keys are on one range and it need
    /// not move (`None`: they are not, now; or it moved — committed in
    /// parallel then).
    async fn one_phase(&mut self, writes: &[Put]) -> Result<Option<Hybrid>, Error> {
        let mut wait = WAIT;
        loop {
            self.late()?;
            let op = TxnOp::OnePhase {
                txn: self.id,
                ts: self.ts,
                writes: writes.to_vec(),
                above: Hybrid::ZERO,
            };
            match self.call(op).await {
                Err(Fault::Moved) => return Ok(None),
                Err(f) => return Err(fault(f)),
                Ok(TxnOut::OnePhase(OnePhase::Done)) => {
                    self.commit_wait(self.ts).await?;
                    return Ok(Some(self.ts));
                }
                // Pushed: its reads refreshed, then committed in parallel —
                // tried again as one command, two transactions reading and
                // writing one key would push each other above their
                // refreshed reads without end (neither leaves an intent
                // in the other's way; found on real servers, §M21 T7).
                Ok(TxnOut::OnePhase(OnePhase::Pushed(p))) => {
                    self.move_to(p).await?;
                    return Ok(None);
                }
                Ok(TxnOut::OnePhase(OnePhase::TooOld(n))) => {
                    self.move_to(n.next()).await?;
                    return Ok(None);
                }
                Ok(TxnOut::OnePhase(OnePhase::Locked(k, i))) => {
                    self.conflict(&k, &i, &mut wait).await?;
                }
                Ok(_) => return Err(Error::Unavailable),
            }
        }
    }

    /// Committed in parallel (§M21 T6, CockroachDB's parallel commits):
    /// its record staged at its timestamp, listing its writes, and every
    /// intent written — all sent at once, one round.  Every intent there
    /// at or below the staged timestamp, it is committed (implicitly:
    /// the record says so only once marked after the answer, or by
    /// whoever recovers it).  An intent pushed higher moves it — its reads
    /// refreshed — and it stages again with what is left to write.
    async fn parallel(&mut self, writes: Vec<Put>) -> Result<Committed, Error> {
        let anchor = writes[0].0.clone();
        let keys: Vec<Vec<u8>> = writes.iter().map(|w| w.0.clone()).collect();
        let mut at = self.ts;
        // Each key's intent written: its timestamp; one refused as too
        // old: the timestamp to write it at.
        let mut written: BTreeMap<Vec<u8>, Hybrid> = BTreeMap::new();
        let mut above: BTreeMap<Vec<u8>, Hybrid> = BTreeMap::new();
        let mut wait = WAIT;
        let mut first = true;
        loop {
            if let Err(e) = self.late() {
                return self.give_up(&anchor, e).await;
            }
            let todo: Vec<&Put> = writes
                .iter()
                .filter(|(k, _)| !written.contains_key(k))
                .collect();
            // A test's fault: the coordinator dies with one write unsent.
            let die = first && todo.len() > 1 && self.t.die();
            first = false;
            let sent = &todo[..todo.len() - usize::from(die)];
            let mut ops = Vec::with_capacity(sent.len() + 1);
            ops.push(TxnOp::Record {
                anchor: anchor.clone(),
                txn: self.id,
                op: RecordOp::Stage {
                    ts: at,
                    rank: self.rank,
                    now: self.t.now(),
                    writes: keys.clone(),
                },
            });
            for (k, v) in sent {
                ops.push(TxnOp::Write {
                    key: k.clone(),
                    intent: Intent {
                        txn: self.id,
                        ts: above.get(k).copied().unwrap_or(self.ts),
                        anchor: anchor.clone(),
                        value: v.clone(),
                    },
                });
            }
            self.calls += ops.len() as u64;
            let outs = self.t.call_all(ops).await;
            if die {
                return Err(Error::Retry("its coordinator died (a test's fault)"));
            }
            let mut outs = outs.into_iter();
            match outs.next() {
                Some(Ok(TxnOut::Record(Some(r)))) => match r.status {
                    Status::Staging(_) if r.ts == at => {}
                    // Recovered by another as committed: every intent was
                    // there at its staged timestamp.
                    Status::Committed => return self.done(anchor, keys, r.ts).await,
                    Status::Aborted => {
                        if r.too_old() {
                            // Retried ever since: as a new one from now on.
                            self.rank = self.ts;
                        }
                        self.resolve_all(&keys, Outcome::Abort).await;
                        return Err(Error::Retry("aborted by an older transaction"));
                    }
                    _ => return self.give_up(&anchor, Error::Unavailable).await,
                },
                _ => return self.give_up(&anchor, Error::Ambiguous).await,
            }
            let mut locked = Vec::new();
            for ((k, _), o) in sent.iter().zip(outs) {
                match o {
                    Ok(TxnOut::Written(Written::Done(a))) => {
                        written.insert(k.clone(), a);
                    }
                    Ok(TxnOut::Written(Written::TooOld(n))) => {
                        let e = above.entry(k.clone()).or_insert(n.next());
                        *e = (*e).max(n.next());
                    }
                    Ok(TxnOut::Written(Written::Locked(i))) => locked.push((k.clone(), i)),
                    _ => return self.give_up(&anchor, Error::Ambiguous).await,
                }
            }
            // (A finish waited for resolved its other intents too.)
            let mut finished = Vec::new();
            for (k, i) in locked {
                if finished.contains(&i.txn) {
                    continue;
                }
                if self.t.finished(i.txn).await {
                    finished.push(i.txn);
                    continue;
                }
                if let Err(e) = self.conflict(&k, &i, &mut wait).await {
                    return self.give_up(&anchor, e).await;
                }
            }
            let high = written
                .values()
                .chain(above.values())
                .copied()
                .max()
                .unwrap_or(at);
            if written.len() == keys.len() && high <= at {
                return self.done(anchor, keys, at).await;
            }
            if high > at {
                if let Err(e) = self.move_to(high).await {
                    return self.give_up(&anchor, e).await;
                }
                at = high;
            }
        }
    }

    /// Returns once a transaction committed at `at` may be answered: the
    /// source past it (the oracle asked until it is); with hybrid clocks,
    /// this clock past it — a write pushed above a new lease's floor
    /// commits ahead of the clocks (gh #37), and a later reader, whose
    /// clock is within the bound of this one, must find it within its
    /// uncertainty (CockroachDB's commit wait for future timestamps).
    /// Committed already: bounded, failing only as [`Error::Ambiguous`].
    async fn commit_wait(&mut self, at: Hybrid) -> Result<(), Error> {
        // Committed already: not answered so before the source is past
        // it, and never answered "not committed" — its outcome unknown to
        // the client if the source cannot be reached (a client told 58030
        // retried a transaction that had committed: the Jepsen test on
        // CI's runners, gh #41).
        self.t.wait_past(at).await.map_err(|_| Error::Ambiguous)?;
        let offset = self.t.max_offset();
        if offset == 0 {
            return Ok(());
        }
        // (At most the floor's lead: the bound and a little.)
        for _ in 0..64 {
            let now = self.t.now().micros();
            if now > at.micros() {
                break;
            }
            self.t.sleep((at.micros() - now + 1).min(offset)).await;
        }
        Ok(())
    }

    /// Committed at `at` in parallel: once the source is past it.
    async fn done(
        &mut self,
        anchor: Vec<u8>,
        keys: Vec<Vec<u8>>,
        at: Hybrid,
    ) -> Result<Committed, Error> {
        self.commit_wait(at).await?;
        Ok(Committed {
            ts: at,
            rest: Some(Rest {
                txn: self.id,
                anchor,
                keys,
            }),
        })
    }

    /// Its parallel commit given up for `e`: its own record recovered —
    /// never committed after this (its unsent or late writes prevented),
    /// or committed already (every intent there) — or, unreachable,
    /// [`Error::Ambiguous`].  Not staged yet, its record is made aborted,
    /// so a stage on its way finds it so.
    async fn give_up(&mut self, anchor: &[u8], e: Error) -> Result<Committed, Error> {
        let op = TxnOp::Record {
            anchor: anchor.to_vec(),
            txn: self.id,
            op: RecordOp::Push {
                pusher: self.id,
                pusher_ts: Hybrid::ZERO,
                // (Past its rank, whatever this clock says: aborted.)
                now: self.t.now().max(Hybrid::at(self.rank.micros() + 1)),
                expiry: 0,
                since: self.rank,
            },
        };
        // Asked again while its range is unreachable (a leader being
        // elected, its answer lost): the push changes nothing the second
        // time.  Until its deadline, and a few times past it.
        let mut wait = WAIT;
        let mut tries = 0;
        let rec = loop {
            tries += 1;
            match self.call(op.clone()).await {
                Ok(TxnOut::Record(Some(r))) => break r,
                Err(Fault::Unavailable | Fault::Ambiguous | Fault::Moved)
                    if self.late().is_ok() || tries < GIVE_UP_TRIES =>
                {
                    self.t.sleep(wait).await;
                    wait = (wait * 2).min(WAIT_MAX);
                }
                _ => return Err(Error::Ambiguous),
            }
        };
        let keys = match &rec.status {
            Status::Staging(keys) => keys.clone(),
            _ => Vec::new(),
        };
        let outcome = match rec.status {
            Status::Committed => Outcome::Commit(rec.ts),
            Status::Aborted => Outcome::Abort,
            Status::Staging(_) => match self.recover(anchor, self.id, &rec, true).await {
                Ok(Some(o)) => o,
                _ => return Err(Error::Ambiguous),
            },
            Status::Pending => return Err(Error::Ambiguous),
        };
        match outcome {
            Outcome::Commit(ts) => self.done(anchor.to_vec(), keys, ts).await,
            Outcome::Abort => {
                self.resolve_all(&keys, Outcome::Abort).await;
                Err(e)
            }
        }
    }

    /// Its intents on `keys` resolved (best effort: whoever meets one left
    /// resolves it by the record).
    async fn resolve_all(&mut self, keys: &[Vec<u8>], outcome: Outcome) {
        let ops: Vec<TxnOp> = keys
            .iter()
            .map(|k| TxnOp::Resolve {
                key: k.clone(),
                txn: self.id,
                outcome,
            })
            .collect();
        self.calls += ops.len() as u64;
        let _ = self.t.call_all(ops).await;
    }
}

/// A record met by a look for what to collect ([`crate::mvcc::garbage`]).
#[derive(Debug, Clone)]
pub struct Old {
    /// Where it is.
    pub anchor: Vec<u8>,
    #[allow(missing_docs)]
    pub txn: TxnId,
    #[allow(missing_docs)]
    pub record: Record,
    /// Of a committed one's writes, those not known to be resolved.
    pub open: Vec<Vec<u8>>,
}

/// Which of the records `old`, all of transactions past the threshold
/// they were found with, may be removed (gh #64): an aborted one, and a
/// committed one none of whose intents is left — looked for, and resolved
/// where one is.  One still staging, its coordinator gone, is recovered
/// first: it goes with a later look.
pub async fn settle<T: Transport>(t: &T, old: Vec<Old>) -> Vec<(Vec<u8>, TxnId)> {
    let mut done = Vec::new();
    for o in old {
        match &o.record.status {
            Status::Pending => {}
            Status::Aborted => done.push((o.anchor, o.txn)),
            Status::Staging(_) => {
                let mut by = Txn::at(t, o.record.ts);
                let _ = by.recover(&o.anchor, o.txn, &o.record, true).await;
            }
            Status::Committed => {
                if resolved(t, &o).await {
                    done.push((o.anchor, o.txn));
                }
            }
        }
    }
    done
}

/// Committed transaction `o`'s intents resolved, each found or known gone.
async fn resolved<T: Transport>(t: &T, o: &Old) -> bool {
    for keys in o.open.chunks(SETTLE_AT_ONCE) {
        let ops = keys
            .iter()
            .map(|key| TxnOp::Query {
                key: key.clone(),
                txn: o.txn,
                ts: o.record.ts,
                by: 0,
                prevent: false,
            })
            .collect();
        let mut left = Vec::new();
        for (key, found) in keys.iter().zip(t.call_all(ops).await) {
            match found {
                Ok(TxnOut::Found(false)) => {}
                Ok(TxnOut::Found(true)) => left.push(TxnOp::Resolve {
                    key: key.clone(),
                    txn: o.txn,
                    outcome: Outcome::Commit(o.record.ts),
                }),
                _ => return false,
            }
        }
        for r in t.call_all(left).await {
            if !matches!(r, Ok(TxnOut::Resolved(_))) {
                return false;
            }
        }
    }
    true
}

/// What a committed parallel commit leaves to do.
#[derive(Debug)]
struct Rest {
    txn: TxnId,
    anchor: Vec<u8>,
    keys: Vec<Vec<u8>>,
}

/// A transaction committed.
#[derive(Debug)]
#[must_use = "finish it, unless its coordinator dies (others then recover it)"]
pub struct Committed {
    /// Its commit's timestamp.
    pub ts: Hybrid,
    rest: Option<Rest>,
}

impl Committed {
    fn at(ts: Hybrid) -> Self {
        Self { ts, rest: None }
    }

    /// The transaction's id, if [`finish`](Self::finish) has work left
    /// (a parallel commit's).
    pub fn unfinished(&self) -> Option<TxnId> {
        self.rest.as_ref().map(|r| r.txn)
    }

    /// What is left after the answer (a parallel commit's): its record
    /// marked committed, its intents resolved — at once.  Lost, whoever
    /// meets one of its intents recovers the record and resolves it.
    pub async fn finish<T: Transport>(self, t: &T) {
        let Some(r) = self.rest else { return };
        let op = TxnOp::Record {
            anchor: r.anchor,
            txn: r.txn,
            op: RecordOp::Recover {
                ts: self.ts,
                commit: true,
            },
        };
        // Resolved as its record says, never as committed where it is not
        // (gh #47 found a record aborted after the answer: its intents
        // resolved as committed would have made an aborted write seen).
        let outcome = match t.call(op).await {
            Ok(TxnOut::Record(Some(Record {
                status: Status::Committed,
                ts,
                ..
            }))) => Outcome::Commit(ts),
            Ok(TxnOut::Record(Some(Record {
                status: Status::Aborted,
                ..
            }))) => Outcome::Abort,
            _ => return,
        };
        let ops = r
            .keys
            .into_iter()
            .map(|key| TxnOp::Resolve {
                key,
                txn: r.txn,
                outcome,
            })
            .collect();
        let _ = t.call_all(ops).await;
    }
}

/// `f` run to its end on this thread (a host's: every transport call
/// blocks, so each poll makes progress).
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::yield_now();
    }
}
