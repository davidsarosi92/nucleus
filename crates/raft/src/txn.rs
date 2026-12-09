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
//! - **writes on several**: its record begun beside its first write's
//!   key (the anchor), an intent written on each key, the record ended
//!   committed — the commit point — and the intents resolved after.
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
//! aborts the younger's record and goes on; the younger waits.  A wait
//! is always on an older one, so waits form no cycle; a record silent
//! past [`EXPIRY`] is aborted by whoever meets it.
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
    TxnOut, Written,
};
use crate::time::Hybrid;

/// A record silent this long (µs) is taken for abandoned.
pub const EXPIRY: u64 = 2_000_000;
/// How often a committing transaction says it is alive (µs).
pub const HEARTBEAT: u64 = 500_000;
/// The first wait on an older transaction's intent (µs); doubled each
/// time, up to [`WAIT_MAX`].
pub const WAIT: u64 = 1_000;
#[allow(missing_docs)]
pub const WAIT_MAX: u64 = 100_000;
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
    /// A new transaction's id: random, never 0.
    fn txn_id(&self) -> TxnId;
    /// The bound on clock offset (µs): 0 for the oracle — no uncertainty.
    fn max_offset(&self) -> u64;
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
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Retry(why) => write!(f, "transaction aborted, to retry: {why}"),
            Error::Unavailable => f.write_str("transaction not committed: cluster unavailable"),
            Error::Ambiguous => f.write_str("transaction's commit unknown: its answer was lost"),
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

/// What a transaction read: a key (`end` `None`), or keys `[start, end)`
/// (`Some(None)`: to the last).
type Span = (Vec<u8>, Option<Option<Vec<u8>>>);

/// A transaction under way.
#[derive(Debug)]
pub struct Txn<'a, T: Transport> {
    t: &'a T,
    id: TxnId,
    /// Its rank: when its first attempt began.
    rank: Hybrid,
    /// It reads at this.
    ts: Hybrid,
    /// Versions up to this may have been written before it began.
    limit: Hybrid,
    /// Its clock's micros at begin, and the deadline's.
    deadline: u64,
    reads: Vec<Span>,
    writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Its commands' count (for the tests' and benchmarks' counts).
    pub calls: u64,
}

impl<'a, T: Transport> Txn<'a, T> {
    /// Begun: a timestamp taken.  `rank`: an earlier attempt's (a retry
    /// keeps its age).
    pub async fn begin(t: &'a T, rank: Option<Hybrid>) -> Result<Self, Error> {
        let start = t.now().micros();
        let ts = t.timestamp().await.map_err(fault)?;
        let off = t.max_offset();
        let limit = if off == 0 {
            ts
        } else {
            Hybrid::new(ts.micros() + off + 1, 0)
        };
        Ok(Self {
            t,
            id: t.txn_id(),
            rank: rank.unwrap_or(ts),
            ts,
            limit,
            deadline: start + DEADLINE,
            reads: Vec::new(),
            writes: BTreeMap::new(),
            calls: 0,
        })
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
        Txn::begin(self.t, Some(self.rank)).await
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
        if let Some(v) = self.writes.get(k) {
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
                    self.reads.push((k.to_vec(), None));
                    return Ok(v);
                }
                TxnOut::Read(Read::Uncertain(at)) => self.move_to(at).await?,
                TxnOut::Read(Read::Locked(i)) => self.conflict(k, &i, &mut wait).await?,
                _ => return Err(Error::Unavailable),
            }
        }
    }

    /// Keys `[start, end)` (`end` `None`: to the last) with their values,
    /// at most `max`, in order — its own writes among them.
    pub async fn scan(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
        max: usize,
    ) -> Result<Vec<Row>, Error> {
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
                match self.call(op).await {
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
            self.reads.push((start.to_vec(), Some(stop.clone())));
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
            return Ok(all.into_iter().take(max).collect());
        }
    }

    /// Key `k` set to `v` (`None`: deleted), as of its commit.
    pub fn put(&mut self, k: &[u8], v: Option<Vec<u8>>) {
        self.writes.insert(k.to_vec(), v);
    }

    /// Another's intent `i` on `k` met: its record pushed — committed or
    /// aborted, the intent resolved; still open (older than this one),
    /// waited on a while.
    async fn conflict(&mut self, k: &[u8], i: &Intent, wait: &mut u64) -> Result<(), Error> {
        let op = TxnOp::Record {
            anchor: i.anchor.clone(),
            txn: i.txn,
            op: RecordOp::Push {
                pusher: self.id,
                pusher_ts: self.rank,
                now: self.t.now(),
                expiry: EXPIRY,
            },
        };
        let rec = match self.must(op).await? {
            TxnOut::Record(r) => r,
            _ => return Err(Error::Unavailable),
        };
        let outcome = match rec {
            Some(Record {
                status: Status::Committed,
                ts,
                ..
            }) => Outcome::Commit(ts),
            Some(Record {
                status: Status::Pending | Status::Staging(_),
                ..
            }) => {
                self.late()?;
                self.t.sleep(*wait).await;
                *wait = (*wait * 2).min(WAIT_MAX);
                return Ok(());
            }
            _ => Outcome::Abort,
        };
        self.must(TxnOp::Resolve {
            key: k.to_vec(),
            txn: i.txn,
            outcome,
        })
        .await?;
        Ok(())
    }

    /// Moved to `to`: every read refreshed there, or [`Error::Retry`].
    async fn move_to(&mut self, to: Hybrid) -> Result<(), Error> {
        if to <= self.ts {
            return Ok(());
        }
        for (start, end) in self.reads.clone() {
            if !self
                .refresh(&start, end.as_ref().map(|e| e.as_deref()), to)
                .await?
            {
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
        end: Option<Option<&[u8]>>,
        to: Hybrid,
    ) -> Result<bool, Error> {
        let (from, txn) = (self.ts, self.id);
        let Some(end) = end else {
            let op = TxnOp::Refresh {
                start: start.to_vec(),
                end: None,
                from,
                to,
                txn,
            };
            return Ok(matches!(self.must(op).await?, TxnOut::Refreshed(true)));
        };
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

    /// Committed: its timestamp.  When it returns, a transaction begun
    /// after sees it — the source is past its timestamp (commit wait;
    /// with hybrid clocks every timestamp's micros are at most the
    /// highest clock's, so a later reader's uncertainty limit is above
    /// it already).
    pub async fn commit(mut self) -> Result<Hybrid, Error> {
        if self.writes.is_empty() {
            return Ok(self.ts);
        }
        let writes: Vec<Put> = std::mem::take(&mut self.writes).into_iter().collect();
        let first = &writes[0].0;
        let last = &writes[writes.len() - 1].0;
        let one = self
            .t
            .bound(first)
            .is_none_or(|b| last.as_slice() < b.as_slice());
        if one && let Some(ts) = self.one_phase(&writes).await? {
            return Ok(ts);
        }
        self.two_phase(writes).await
    }

    /// One command commits it, if its keys are on one range (`None`:
    /// they are not, now).
    async fn one_phase(&mut self, writes: &[Put]) -> Result<Option<Hybrid>, Error> {
        let mut wait = WAIT;
        loop {
            self.late()?;
            let op = TxnOp::OnePhase {
                txn: self.id,
                ts: self.ts,
                writes: writes.to_vec(),
            };
            match self.call(op).await {
                Err(Fault::Moved) => return Ok(None),
                Err(f) => return Err(fault(f)),
                Ok(TxnOut::OnePhase(OnePhase::Done)) => {
                    self.t.wait_past(self.ts).await.map_err(fault)?;
                    return Ok(Some(self.ts));
                }
                Ok(TxnOut::OnePhase(OnePhase::Pushed(p))) => self.move_to(p).await?,
                Ok(TxnOut::OnePhase(OnePhase::TooOld(n))) => self.move_to(n.next()).await?,
                Ok(TxnOut::OnePhase(OnePhase::Locked(k, i))) => {
                    self.conflict(&k, &i, &mut wait).await?;
                }
                Ok(_) => return Err(Error::Unavailable),
            }
        }
    }

    async fn record(&mut self, anchor: &[u8], op: RecordOp) -> Result<Option<Record>, Error> {
        let op = TxnOp::Record {
            anchor: anchor.to_vec(),
            txn: self.id,
            op,
        };
        match self.must(op).await? {
            TxnOut::Record(r) => Ok(r),
            _ => Err(Error::Unavailable),
        }
    }

    /// Two phases: record, intents, refresh, commit point, resolution.
    async fn two_phase(&mut self, writes: Vec<Put>) -> Result<Hybrid, Error> {
        let anchor = writes[0].0.clone();
        let now = self.t.now();
        let begun = self
            .record(&anchor, RecordOp::Begin { ts: self.rank, now })
            .await?;
        if begun.is_none_or(|r| r.status != Status::Pending) {
            return Err(Error::Retry("aborted by an older transaction"));
        }
        let mut beat = now.micros();
        let mut written: Vec<Vec<u8>> = Vec::with_capacity(writes.len());
        let mut at = self.ts;
        let r = self
            .write_intents(&anchor, &writes, &mut written, &mut at, &mut beat)
            .await;
        let r = match r {
            Ok(()) => self.move_to(at).await,
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            self.abort(&anchor, &written).await;
            return Err(e);
        }
        let ended = self
            .record(
                &anchor,
                RecordOp::End {
                    outcome: Outcome::Commit(at),
                },
            )
            .await;
        match ended {
            Ok(Some(r)) if r.status == Status::Committed => {}
            Ok(_) => {
                self.abort(&anchor, &written).await;
                return Err(Error::Retry("aborted by an older transaction"));
            }
            // Unavailable: not sent — its record stays open until
            // whoever meets an intent finds it silent and aborts it.
            // Ambiguous: it may have been applied.
            Err(e) => return Err(e),
        }
        self.t.wait_past(at).await.map_err(fault)?;
        for k in written {
            // (Lost: whoever meets the intent resolves it.)
            let _ = self
                .call(TxnOp::Resolve {
                    key: k,
                    txn: self.id,
                    outcome: Outcome::Commit(at),
                })
                .await;
        }
        Ok(at)
    }

    async fn write_intents(
        &mut self,
        anchor: &[u8],
        writes: &[Put],
        written: &mut Vec<Vec<u8>>,
        at: &mut Hybrid,
        beat: &mut u64,
    ) -> Result<(), Error> {
        let mut wts = self.ts;
        for (k, v) in writes {
            let mut wait = WAIT;
            loop {
                let now = self.t.now();
                if now.micros() >= *beat + HEARTBEAT {
                    *beat = now.micros();
                    let r = self.record(anchor, RecordOp::Heartbeat { now }).await?;
                    if r.is_none_or(|r| r.status != Status::Pending) {
                        return Err(Error::Retry("aborted by an older transaction"));
                    }
                }
                let op = TxnOp::Write {
                    key: k.clone(),
                    intent: Intent {
                        txn: self.id,
                        ts: wts,
                        anchor: anchor.to_vec(),
                        value: v.clone(),
                    },
                };
                match self.must(op).await? {
                    TxnOut::Written(Written::Done(a)) => {
                        *at = (*at).max(a);
                        written.push(k.clone());
                        break;
                    }
                    TxnOut::Written(Written::TooOld(n)) => wts = wts.max(n.next()),
                    TxnOut::Written(Written::Locked(i)) => {
                        self.conflict(k, &i, &mut wait).await?;
                    }
                    _ => return Err(Error::Unavailable),
                }
            }
        }
        Ok(())
    }

    /// Aborted: its record, then its intents (best effort: whoever meets
    /// one left resolves it by the record).
    async fn abort(&mut self, anchor: &[u8], written: &[Vec<u8>]) {
        let end = TxnOp::Record {
            anchor: anchor.to_vec(),
            txn: self.id,
            op: RecordOp::End {
                outcome: Outcome::Abort,
            },
        };
        if self.call(end).await.is_err() {
            return;
        }
        for k in written {
            let _ = self
                .call(TxnOp::Resolve {
                    key: k.clone(),
                    txn: self.id,
                    outcome: Outcome::Abort,
                })
                .await;
        }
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
