// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The simulator's transactions (PLAN.md §M21 T3–T5): clients running
//! list-append transactions — Jepsen's Elle workload — through the
//! coordinator ([`crate::txn`]) under the run's faults, and the checks
//! of what they saw.
//!
//! A client is an `async` task polled by the simulation: what it asks
//! (a command, a timestamp, a wait) is posted on its port, carried by
//! the simulation as the other clients' commands are (sessions, retries,
//! the routing), and the answer posted back before its next poll — so a
//! seed replays exactly.
//!
//! The checks, of the transactions committed (every one ends: the run
//! drains them):
//!
//! - **serializable**: replayed one by one in the order of their
//!   timestamps (ties ordered by what they read of each other), each
//!   reads what the replay holds — no lost append, none aborted seen,
//!   none twice, no read skewed;
//! - with the oracle, **strict**: one acknowledged before another began
//!   has the lower timestamp;
//! - with hybrid clocks, **no stale read**: one that appended to a key,
//!   acknowledged before another touching that key began, has no higher
//!   timestamp (one that only read the key may: the reads of both see
//!   what the appends before them made).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use nucleus_platform::{Rng, SplitMix64};

use super::{Cluster, EPOCH, Micros, RETRY, TICK};
use crate::NodeId;
use crate::kv::{Command, Op};
use crate::multi::GroupId;
use crate::mvcc::{TxnId, TxnOp, TxnOut};
use crate::time::{Hybrid, Source};
use crate::txn::{Error, Fault, Transport, Txn};

/// Attempts of one transaction before it is given up.
const ATTEMPTS: u32 = 30;

/// A micro-operation, as the history keeps it: an append of a value to a
/// key's list, a read of a key's list, or a scan of slots `[a, b)` —
/// every key there with its list.
///
/// A key is a slot and a generation (`slot << 32 | generation`): a key
/// takes [`APPENDS`] appends, then its slot's next generation takes its
/// place (Jepsen's `max-writes-per-key`: short lists keep each commit's
/// bytes small).  A generation's bytes follow its slot's
/// ([`key_bytes`]), so a slot's keys stay on the slot's range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mop {
    #[allow(missing_docs)]
    Append(u64, u64),
    #[allow(missing_docs)]
    Read(u64, Vec<u64>),
    #[allow(missing_docs)]
    Scan(u64, u64, Vec<(u64, Vec<u64>)>),
    /// A scan whose ranges ran a fragment ([`ODD`]): the keys of `[a, b)`
    /// whose lists are of odd length, as the reader checked them again.
    ScanWhere(u64, u64, Vec<(u64, Vec<u64>)>),
}

/// The simulator's fragment (§M22): a range keeps the rows whose lists
/// are of odd length, and cuts its answer after [`NARROWED`] of them, the
/// scan going on after the last — as a node narrows a page.
pub const ODD: &[u8] = b"odd";

/// The rows a range's narrowed answer holds at most.
const NARROWED: usize = 2;

/// Whether a list (as stored) is of odd length: [`ODD`]'s condition.
fn odd(l: &[u64]) -> bool {
    l.len() % 2 == 1
}

/// Appends a key takes before its slot moves to the next generation.
pub const APPENDS: u32 = 32;

/// Key `k`'s bytes: its slot's key, then its generation.
pub fn key_bytes(k: u64) -> Vec<u8> {
    let mut b = crate::range::key(k >> 32);
    b.extend_from_slice(&(k as u32).to_be_bytes());
    b
}

/// The key stored as `b`.
fn key_of(b: &[u8]) -> Option<u64> {
    let (slot, generation) = b.split_at_checked(9)?;
    let slot = crate::range::key_number(slot)?;
    Some(slot << 32 | u64::from(u32::from_be_bytes(generation.try_into().ok()?)))
}

/// Which generation each slot is at, shared by the clients.
#[derive(Debug)]
struct Keys {
    generation: Vec<u32>,
    appends: BTreeMap<u64, u32>,
}

impl Keys {
    fn key(&self, slot: u64) -> u64 {
        slot << 32 | u64::from(self.generation[slot as usize])
    }

    /// The key an append to `slot` goes to (its next generation's once
    /// it took [`APPENDS`]).
    fn append(&mut self, slot: u64) -> u64 {
        let k = self.key(slot);
        let n = self.appends.entry(k).or_default();
        *n += 1;
        if *n >= APPENDS {
            self.generation[slot as usize] += 1;
        }
        k
    }
}

/// What a transaction came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Committed at this timestamp.
    Committed(Hybrid),
    /// Given up: nothing of it took effect.
    Failed(String),
    /// Its commit's answer lost, and its record collected before its
    /// coordinator asked for it (gh #64): it may have taken effect.
    Unknown,
}

/// A transaction as its client saw it.
#[derive(Debug, Clone)]
pub struct Done {
    #[allow(missing_docs)]
    pub client: u64,
    /// When asked and when answered.
    pub call: Micros,
    #[allow(missing_docs)]
    pub ret: Micros,
    #[allow(missing_docs)]
    pub ended: Ended,
    /// Its last attempt's id.
    pub txn: TxnId,
    /// What it did (a failed one's appends only).
    pub mops: Vec<Mop>,
    /// Attempts it took.
    pub attempts: u32,
    /// Why its attempts before the last were aborted.
    pub retried: Vec<&'static str>,
    /// A read-only one at a time in the past (§M25 G4: `AS OF`), read
    /// where its ranges' members are, closed past it — or else their
    /// leaders: serializable at its timestamp, but stale by design.
    pub past: bool,
}

/// How far in the past a simulated client reads its past transactions
/// (§M25 G4), beyond the clocks' bound: the leaders close their ranges
/// [`CLOSE_LAG`] behind every [`CLOSE_EVERY`].
pub(super) const PAST_LAG: Micros = 60_000;

/// How far behind its wall a simulated leader closes its ranges.
pub(super) const CLOSE_LAG: Micros = 20_000;

/// How often a simulated leader closes its ranges.
pub(super) const CLOSE_EVERY: Micros = 5_000;

/// How often a simulated leader collects its ranges' old versions, and
/// how far behind its wall at most (gh #61).
pub(super) const COLLECT_EVERY: Micros = 20_000;
pub(super) const COLLECT_LAG: Micros = 150_000;

/// What a client asks of the simulation.
#[derive(Debug)]
enum Want {
    /// Commands at once, each on its own lane.
    Calls(Vec<TxnOp>),
    Time,
    /// A wait inside a transaction (a conflict's, a commit's): kept while
    /// draining too.
    Sleep(Micros),
    /// The pause between transactions: parked while draining.
    Pause(Micros),
}

/// The simulation's answer.
#[derive(Debug)]
enum Got {
    Outs(Vec<Result<TxnOut, Fault>>),
    Time(Hybrid),
    Woke,
}

/// Between a client's task and the simulation.
#[derive(Debug)]
struct Port {
    now: Micros,
    want: Option<Want>,
    got: Option<Got>,
    /// Where each range starts, as the routing has it.
    starts: Vec<Vec<u8>>,
    rng: SplitMix64,
    max_offset: u64,
    /// The highest timestamp it was given.
    highest: Hybrid,
    done: Vec<Done>,
    id: u64,
    /// One in this many parallel commits' coordinators dies (0: none).
    die: u64,
    /// It reads in the past at times (hybrid clocks: §M25 G4).
    past: bool,
}

/// A wait on the simulation's answer to `want`.
struct Ask {
    port: Rc<RefCell<Port>>,
    want: Option<Want>,
}

impl Future for Ask {
    type Output = Got;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Got> {
        if let Some(w) = self.want.take() {
            self.port.borrow_mut().want = Some(w);
            return Poll::Pending;
        }
        match self.port.borrow_mut().got.take() {
            Some(g) => Poll::Ready(g),
            None => Poll::Pending,
        }
    }
}

#[derive(Debug, Clone)]
struct SimTransport(Rc<RefCell<Port>>);

impl SimTransport {
    fn ask(&self, want: Want) -> Ask {
        Ask {
            port: self.0.clone(),
            want: Some(want),
        }
    }

    fn below(&self, n: u64) -> u64 {
        self.0.borrow().rng.below(n)
    }
}

impl Transport for SimTransport {
    async fn call(&self, op: TxnOp) -> Result<TxnOut, Fault> {
        match self.ask(Want::Calls(vec![op])).await {
            Got::Outs(mut r) if r.len() == 1 => r.remove(0),
            _ => Err(Fault::Unavailable),
        }
    }

    // A range runs the simulator's fragment on its answer, as a node
    // narrows one (§M22): rows of [`ODD`] lists, cut after [`NARROWED`].
    async fn call_where(&self, op: TxnOp, fragment: &[u8]) -> Result<TxnOut, Fault> {
        use crate::mvcc::Scan;
        let out = self.call(op).await?;
        Ok(match out {
            TxnOut::Scanned(Scan::Rows(rows, resume)) if fragment == ODD => {
                let mut kept: Vec<_> = rows
                    .into_iter()
                    .filter(|(_, v)| odd(&list(Some(v))))
                    .collect();
                let resume = if kept.len() > NARROWED {
                    kept.truncate(NARROWED);
                    kept.last().map(|(k, _)| crate::mvcc::successor(k))
                } else {
                    resume
                };
                TxnOut::Scanned(Scan::Rows(kept, resume))
            }
            out => out,
        })
    }

    async fn call_all(&self, ops: Vec<TxnOp>) -> Vec<Result<TxnOut, Fault>> {
        let n = ops.len();
        if n == 0 {
            return Vec::new();
        }
        match self.ask(Want::Calls(ops)).await {
            Got::Outs(r) if r.len() == n => r,
            _ => vec![Err(Fault::Unavailable); n],
        }
    }

    fn die(&self) -> bool {
        let p = self.0.borrow();
        p.die > 0 && p.rng.below(p.die) == 0
    }

    async fn timestamp(&self) -> Result<Hybrid, Fault> {
        match self.ask(Want::Time).await {
            Got::Time(ts) => {
                let mut p = self.0.borrow_mut();
                p.highest = p.highest.max(ts);
                Ok(ts)
            }
            _ => Err(Fault::Unavailable),
        }
    }

    async fn wait_past(&self, ts: Hybrid) -> Result<(), Fault> {
        if self.0.borrow().max_offset > 0 {
            return Ok(());
        }
        // The oracle: asked until it hands out one at or past `ts` (it
        // follows the wall clock, so a few asks at most).
        for _ in 0..1_000 {
            if self.0.borrow().highest >= ts {
                return Ok(());
            }
            self.timestamp().await?;
        }
        Err(Fault::Unavailable)
    }

    async fn sleep(&self, micros: u64) {
        let until = self.0.borrow().now + micros;
        self.ask(Want::Sleep(until)).await;
    }

    fn now(&self) -> Hybrid {
        Hybrid::at(EPOCH + self.0.borrow().now)
    }

    fn bound(&self, key: &[u8]) -> Option<Vec<u8>> {
        let p = self.0.borrow();
        p.starts.iter().find(|s| s.as_slice() > key).cloned()
    }

    fn txn_id(&self) -> TxnId {
        let p = self.0.borrow();
        loop {
            let id = (u128::from(p.rng.next_u64()) << 64) | u128::from(p.rng.next_u64());
            if id != 0 {
                return id;
            }
        }
    }

    fn max_offset(&self) -> u64 {
        self.0.borrow().max_offset
    }
}

fn list(v: Option<&[u8]>) -> Vec<u64> {
    v.unwrap_or_default()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_be_bytes(*c))
        .collect()
}

fn bytes(l: &[u64]) -> Vec<u8> {
    l.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// What a transaction is to do: appends, reads, reads of several keys at
/// once (§M22 Q3), and scans of `[a, b)`.
#[derive(Debug, Clone)]
enum Plan {
    Append(u64, u64),
    Read(u64),
    Reads(Vec<u64>),
    Scan(u64, u64),
    /// A scan of `[a, b)` with the fragment: by [`Txn::scan_where`], or
    /// (`true`) a piece a slot read together ([`Txn::scan_pieces`], §M22).
    ScanWhere(u64, u64, bool),
    /// Several spans `[a, b)` read at once ([`Txn::scan_many`], §M22).
    Scans(Vec<(u64, u64)>),
}

/// `plan` run in `txn`: what it saw.
async fn run(txn: &mut Txn<&SimTransport>, plan: &[Plan]) -> Result<Vec<Mop>, Error> {
    let mut mops = Vec::new();
    for p in plan {
        match *p {
            Plan::Reads(ref ks) => {
                let keys: Vec<Vec<u8>> = ks.iter().map(|&k| key_bytes(k)).collect();
                let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                let got = txn.get_many(&refs).await?;
                for (&k, v) in ks.iter().zip(got) {
                    mops.push(Mop::Read(k, list(v.as_deref())));
                }
            }
            Plan::Append(k, x) => {
                let key = key_bytes(k);
                let mut l = list(txn.get(&key).await?.as_deref());
                l.push(x);
                txn.put(&key, Some(bytes(&l)));
                mops.push(Mop::Append(k, x));
            }
            Plan::Read(k) => {
                let l = list(txn.get(&key_bytes(k)).await?.as_deref());
                mops.push(Mop::Read(k, l));
            }
            Plan::Scans(ref spans) => {
                let bounds: Vec<(Vec<u8>, Vec<u8>)> = spans
                    .iter()
                    .map(|&(a, b)| (crate::range::key(a), crate::range::key(b)))
                    .collect();
                let refs: Vec<(&[u8], &[u8])> = bounds
                    .iter()
                    .map(|(a, b)| (a.as_slice(), b.as_slice()))
                    .collect();
                let got = txn.scan_many(&refs).await?;
                for (&(a, b), rows) in spans.iter().zip(got) {
                    let rows = rows
                        .iter()
                        .map(|(k, v)| (key_of(k).expect("a key of the workload's"), list(Some(v))))
                        .collect();
                    mops.push(Mop::Scan(a, b, rows));
                }
            }
            Plan::ScanWhere(a, b, true) => {
                // A piece a slot, read on together until each is through;
                // a few rows a page, so pieces go on.
                let ends: Vec<Vec<u8>> = (a..b).map(|s| crate::range::key(s + 1)).collect();
                let mut at: Vec<Option<Vec<u8>>> =
                    (a..b).map(|s| Some(crate::range::key(s))).collect();
                let mut found: Vec<Vec<(u64, Vec<u64>)>> = vec![Vec::new(); ends.len()];
                loop {
                    let live: Vec<usize> = (0..ends.len()).filter(|&i| at[i].is_some()).collect();
                    if live.is_empty() {
                        break;
                    }
                    let refs: Vec<(&[u8], &[u8])> = live
                        .iter()
                        .map(|&i| (at[i].as_deref().unwrap_or_default(), ends[i].as_slice()))
                        .collect();
                    let got = txn.scan_pieces(&refs, 3, Some(ODD)).await?;
                    for (&i, (rows, next)) in live.iter().zip(got) {
                        found[i].extend(
                            rows.iter()
                                .map(|(k, v)| {
                                    (key_of(k).expect("a key of the workload's"), list(Some(v)))
                                })
                                .filter(|(_, l)| odd(l)),
                        );
                        at[i] = next;
                    }
                }
                mops.push(Mop::ScanWhere(a, b, found.concat()));
            }
            Plan::ScanWhere(a, b, false) => {
                // Page by page, as the executor reads them, every row
                // checked again (its own writes come unnarrowed).
                let end = crate::range::key(b);
                let mut from = crate::range::key(a);
                let mut got = Vec::new();
                loop {
                    let (rows, next) = txn.scan_where(&from, Some(&end), 10_000, Some(ODD)).await?;
                    got.extend(
                        rows.iter()
                            .map(|(k, v)| {
                                (key_of(k).expect("a key of the workload's"), list(Some(v)))
                            })
                            .filter(|(_, l)| odd(l)),
                    );
                    match next {
                        Some(n) => from = n,
                        None => break,
                    }
                }
                mops.push(Mop::ScanWhere(a, b, got));
            }
            Plan::Scan(a, b) => {
                let (rows, _) = txn
                    .scan(&crate::range::key(a), Some(&crate::range::key(b)), 10_000)
                    .await?;
                let got: Vec<(u64, Vec<u64>)> = rows
                    .iter()
                    .map(|(k, v)| (key_of(k).expect("a key of the workload's"), list(Some(v))))
                    .collect();
                mops.push(Mop::Scan(a, b, got));
            }
        }
    }
    Ok(mops)
}

/// A client: transactions one after another, a pause between.
/// Records on their way out (gh #64): those the leaders' looks found, for
/// [`sweeper`] to settle, and those settled, for a leader to remove.
#[derive(Debug, Default)]
pub(super) struct Sweep {
    pub(super) found: Vec<crate::txn::Old>,
    pub(super) settled: Vec<(Vec<u8>, TxnId)>,
    /// How the transactions of the records found ended (committed: when),
    /// for the checks: none of them can be asked for once removed.
    pub(super) ended: BTreeMap<TxnId, Option<Hybrid>>,
}

/// Settles the records found, as a node's collector does, for all nodes.
async fn sweeper(t: SimTransport, sweep: Rc<RefCell<Sweep>>) {
    loop {
        let until = t.0.borrow().now + COLLECT_EVERY / 2;
        t.ask(Want::Pause(until)).await;
        let old = std::mem::take(&mut sweep.borrow_mut().found);
        if !old.is_empty() {
            let done = crate::txn::settle(&t, old).await;
            sweep.borrow_mut().settled.extend(done);
        }
    }
}

async fn client(t: SimTransport, shared: Rc<RefCell<Keys>>, keys: u64, gap: Micros) {
    let mut next = 0u64;
    loop {
        let until = t.0.borrow().now + 1 + t.below(2 * gap);
        t.ask(Want::Pause(until)).await;
        let id = t.0.borrow().id;
        let plan: Vec<Plan> = (0..1 + t.below(4))
            .map(|_| {
                let slot = t.below(keys);
                match t.below(10) {
                    0..5 => {
                        next += 1;
                        Plan::Append(shared.borrow_mut().append(slot), id * 1_000_000 + next)
                    }
                    5..7 => Plan::Read(shared.borrow().key(slot)),
                    7 => Plan::Reads(
                        (0..2 + t.below(3))
                            .map(|_| shared.borrow().key(t.below(keys)))
                            .collect(),
                    ),
                    8 => match t.below(2) {
                        0 => Plan::ScanWhere(
                            slot,
                            (slot + 1 + t.below(4)).min(keys + 1),
                            t.below(2) == 0,
                        ),
                        _ => Plan::Scans(
                            (0..1 + t.below(3))
                                .map(|_| {
                                    let a = t.below(keys);
                                    (a, (a + 1 + t.below(2)).min(keys + 1))
                                })
                                .collect(),
                        ),
                    },
                    _ => Plan::Scan(slot, (slot + 1 + t.below(4)).min(keys + 1)),
                }
            })
            .collect();
        // One in six, with hybrid clocks: its reads only, in the past
        // (§M25 G4).
        let past = t.0.borrow().past && t.below(6) == 0;
        let plan: Vec<Plan> = if past {
            plan.into_iter()
                .filter(|p| !matches!(p, Plan::Append(..)))
                .collect()
        } else {
            plan
        };
        let call = t.0.borrow().now;
        let mut rank = None;
        let mut attempts = 0;
        let mut retried = Vec::new();
        let mut rest = None;
        let mut txn_id = 0;
        let (ended, mops) = loop {
            attempts += 1;
            let begun = if past {
                let (now, off) = {
                    let p = t.0.borrow();
                    (p.now, p.max_offset)
                };
                let ts = Hybrid::at(EPOCH + now.saturating_sub(PAST_LAG + 2 * off));
                Ok(Txn::at(&t, ts))
            } else {
                Txn::begin(&t, rank).await
            };
            let mut txn = match begun {
                Ok(x) => x,
                Err(e) => break (Ended::Failed(e.to_string()), Vec::new()),
            };
            rank = Some(txn.rank());
            txn_id = txn.id();
            let r = run(&mut txn, &plan).await;
            let (r, mops) = match r {
                Ok(mops) => (txn.commit().await, mops),
                Err(e) => (Err(e), Vec::new()),
            };
            match r {
                Ok(c) => {
                    let ts = c.ts;
                    rest = Some(c);
                    break (Ended::Committed(ts), mops);
                }
                Err(Error::Retry(why)) if attempts < ATTEMPTS => retried.push(why),
                Err(Error::Ambiguous) => break (Ended::Unknown, mops),
                Err(e) => break (Ended::Failed(e.to_string()), Vec::new()),
            }
        };
        let mops = match ended {
            Ended::Committed(_) | Ended::Unknown => mops,
            Ended::Failed(_) => plan
                .iter()
                .filter_map(|p| match *p {
                    Plan::Append(k, x) => Some(Mop::Append(k, x)),
                    _ => None,
                })
                .collect(),
        };
        {
            let mut p = t.0.borrow_mut();
            let ret = p.now;
            p.done.push(Done {
                client: id,
                call,
                ret,
                ended,
                txn: txn_id,
                mops,
                attempts,
                retried,
                past,
            });
        }
        // After the answer: the commit's rest done — or not, its
        // coordinator dying (the record recovered by whoever meets it).
        if let Some(c) = rest
            && !t.die()
        {
            c.finish(&t).await;
        }
    }
}

/// Whether `op` reads [`PAST_LAG`]'s half or more behind `wall` (micros).
fn reads_past(op: &TxnOp, wall: Micros) -> bool {
    match op {
        TxnOp::Read { ts, limit, .. }
        | TxnOp::Reads { ts, limit, .. }
        | TxnOp::Scan { ts, limit, .. }
        | TxnOp::Scans { ts, limit, .. } => ts.max(limit).micros() + PAST_LAG / 2 <= wall,
        _ => false,
    }
}

/// A client's lane's client id: commands at once go on lanes of their
/// own — each its own session, its own numbering.
const LANE: u64 = 1 << 32;

/// A command out.
#[derive(Debug)]
struct Out {
    cmd: Command,
    /// Its key's group, as routed.
    group: GroupId,
    sent_to: Vec<NodeId>,
    /// A leader took it into its log: it may run, whoever refuses it after.
    taken: bool,
    retry_at: Micros,
}

/// A transactional client.
struct TxnClient {
    id: u64,
    /// Each lane's last command's number.
    seqs: Vec<u64>,
    target: BTreeMap<GroupId, NodeId>,
    port: Rc<RefCell<Port>>,
    task: Pin<Box<dyn Future<Output = ()>>>,
    /// Each lane's command out, and its result once in.
    outs: Vec<Option<Out>>,
    results: Vec<Option<Result<TxnOut, Fault>>>,
    /// It waits for a timestamp.
    need_time: bool,
    /// A request for a timestamp out: its id, the node asked, since when.
    ask: Option<(u64, NodeId, Micros)>,
    sleep: Option<Micros>,
    /// An answer waits to be taken.
    ready: bool,
}

impl std::fmt::Debug for TxnClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TxnClient")
            .field("id", &self.id)
            .field("outs", &self.outs)
            .field("ask", &self.ask)
            .field("sleep", &self.sleep)
            .finish()
    }
}

/// The transactional clients and their history.
#[derive(Debug, Default)]
pub(super) struct Work {
    clients: Vec<TxnClient>,
    /// Timestamp requests out: the client's index.
    asks: BTreeMap<u64, usize>,
    /// Every transaction ended.
    history: Vec<Done>,
    /// No new transaction begins (the run drains).
    pub(super) draining: bool,
    /// One in this many parallel commits' coordinators dies (0: none).
    die: u64,
    /// One in this many commands that may run twice does, late (0: none).
    stray: u64,
    /// The copies on their way, and when each arrives.
    strays: Vec<(Micros, TxnOp)>,
    /// The last copy's number.
    stray_seq: u64,
    /// One-phase commits whose outcome their coordinators were not told
    /// ([`Cluster::cut`]), and their timestamps.
    lost: BTreeMap<TxnId, Hybrid>,
}

/// The client the late copies come from: a node's forward of its own,
/// numbered anew.
const STRAYS: u64 = 999;

impl Cluster {
    /// `clients` clients running transactions on keys `0..keys`, a pause
    /// of about `gap` between each one's (PLAN.md §M21).
    pub fn start_txns(&mut self, clients: u64, keys: u64, gap: Micros) {
        let max_offset = match self.source {
            Source::Oracle => 0,
            Source::Hlc { max_offset } => max_offset,
        };
        let shared = Rc::new(RefCell::new(Keys {
            generation: vec![0; keys as usize + 1],
            appends: BTreeMap::new(),
        }));
        // (One more for the collection: its records' settling.)
        for i in 0..clients + u64::from(self.collecting) {
            let id = 1_000 + i;
            let port = Rc::new(RefCell::new(Port {
                now: self.now,
                want: None,
                got: None,
                starts: Vec::new(),
                rng: SplitMix64::new(self.seed ^ (id << 32) ^ 0x7478),
                max_offset,
                highest: Hybrid::ZERO,
                done: Vec::new(),
                id,
                die: self.txns.die,
                past: matches!(self.source, Source::Hlc { .. }),
            }));
            let t = SimTransport(port.clone());
            let task: Pin<Box<dyn Future<Output = ()>>> = if i < clients {
                Box::pin(client(t, shared.clone(), keys, gap))
            } else {
                Box::pin(sweeper(t, self.sweep.clone()))
            };
            self.txns.clients.push(TxnClient {
                id,
                seqs: Vec::new(),
                target: BTreeMap::new(),
                port,
                task,
                outs: Vec::new(),
                results: Vec::new(),
                need_time: false,
                ask: None,
                sleep: None,
                ready: true,
            });
        }
    }

    /// One in `n` of the clients started after this dies in its parallel
    /// commits (§M21 T6): half with a write unsent (its record recovered
    /// as aborted by whoever meets an intent), half after its answer,
    /// not finishing (recovered as committed).  0: none.
    pub fn txn_coordinators_die(&mut self, n: u64) {
        self.txns.die = n;
    }

    /// The latest timestamp a client was given.
    pub(super) fn highest_given(&self) -> Hybrid {
        self.txns
            .clients
            .iter()
            .map(|c| c.port.borrow().highest)
            .max()
            .unwrap_or(Hybrid::ZERO)
    }

    /// How many clients run transactions.
    pub fn txn_clients(&self) -> usize {
        self.txns.clients.len()
    }

    /// The transactions ended so far.
    pub fn txn_history(&self) -> &[Done] {
        &self.txns.history
    }

    /// Whether client `client`'s command is a transactional client's (its
    /// answer then taken here).
    pub(super) fn txn_client(&self, client: u64) -> Option<usize> {
        self.txns.clients.iter().position(|c| c.id == client % LANE)
    }

    /// One in `n` of the commands that may run twice ([`Op::repeatable`])
    /// runs again up to some seconds later, under another number: a
    /// forward given up on and asked elsewhere, which its node sent on all
    /// the same once it heard the others again (gh #90).  0: none.
    pub fn txn_strays(&mut self, n: u64) {
        self.txns.stray = n;
    }

    /// The late copies due, each run by its range's leader now.
    fn send_strays(&mut self) {
        let now = self.now;
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.txns.strays)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        self.txns.strays = wait;
        for (_, op) in due {
            let (g, _) = self.txn_group(op.key());
            let leads = |n: &super::SimNode| {
                n.node
                    .raft(g)
                    .is_some_and(|r| r.role() == crate::Role::Leader)
            };
            let Some(id) = self
                .live()
                .into_iter()
                .find(|id| self.nodes.get(id).is_some_and(|n| !n.paused && leads(n)))
            else {
                continue;
            };
            let t = now as i64;
            let n = self.nodes.get_mut(&id).expect("a node");
            n.node
                .set_wall((EPOCH as i64 + t + n.wall_offset + t / 1_000_000 * n.wall_drift) as u64);
            let Ok(crate::node::Leased::Propose(op)) = n.node.lease_txn(g, op) else {
                continue;
            };
            self.txns.stray_seq += 1;
            let cmd = Command {
                client: STRAYS,
                seq: self.txns.stray_seq,
                op: Op::Txn(op),
            };
            let taken = n.node.raft_mut(g).expect("a group").propose(cmd.encode());
            if taken.is_ok() {
                self.stats.txn_strays += 1;
                self.drain(id);
            }
        }
    }

    /// The clients' turn: answers due delivered, the tasks polled, what
    /// they ask sent.
    pub(super) fn txn_tick(&mut self) {
        self.send_strays();
        let starts: Vec<Vec<u8>> = self.meta.keys().skip(1).cloned().collect();
        for i in 0..self.txns.clients.len() {
            let now = self.now;
            let c = &mut self.txns.clients[i];
            if c.sleep.is_some_and(|u| u <= now) {
                c.sleep = None;
                c.port.borrow_mut().got = Some(Got::Woke);
                c.ready = true;
            }
            // A command unanswered: sent again.
            // (An answer taken at once may end the batch: its lanes gone.)
            for lane in 0..c.outs.len() {
                let c = &self.txns.clients[i];
                if c.outs
                    .get(lane)
                    .and_then(Option::as_ref)
                    .is_some_and(|o| o.retry_at <= now)
                {
                    self.send_txn(i, lane);
                }
            }
            // A timestamp request to a node down: asked of another.
            let c = &mut self.txns.clients[i];
            if let Some((ask, node, at)) = c.ask
                && now >= at + 3 * RETRY
                && self.nodes.get(&node).is_none_or(|n| n.stopped || n.paused)
            {
                c.ask = None;
                self.txns.asks.remove(&ask);
                self.times.out.remove(&ask);
            }
            let c = &self.txns.clients[i];
            if c.need_time && c.ask.is_none() {
                self.ask_txn_time(i);
            }
            let c = &mut self.txns.clients[i];
            if !c.ready {
                continue;
            }
            c.ready = false;
            {
                let mut p = c.port.borrow_mut();
                p.now = now;
                p.starts.clone_from(&starts);
            }
            let mut cx = Context::from_waker(Waker::noop());
            let _ = c.task.as_mut().poll(&mut cx);
            let done: Vec<Done> = std::mem::take(&mut c.port.borrow_mut().done);
            self.txns.history.extend(done);
            let want = c.port.borrow_mut().want.take();
            match want {
                None => {}
                Some(Want::Sleep(until)) => c.sleep = Some(until),
                Some(Want::Pause(until)) => {
                    if self.txns.draining {
                        // Between transactions while draining: parked.
                        c.sleep = Some(Micros::MAX);
                    } else {
                        c.sleep = Some(until);
                    }
                }
                Some(Want::Time) => {
                    c.need_time = true;
                    self.ask_txn_time(i);
                }
                Some(Want::Calls(ops)) => {
                    let n = ops.len();
                    if c.seqs.len() < n {
                        c.seqs.resize(n, 0);
                    }
                    c.outs = Vec::with_capacity(n);
                    c.results = vec![None; n];
                    for (lane, op) in ops.into_iter().enumerate() {
                        let op = Op::Txn(op);
                        if self.txns.stray > 0
                            && !self.txns.draining
                            && op.repeatable()
                            && self.rng.below(self.txns.stray) == 0
                            && let Op::Txn(t) = &op
                        {
                            // (Half while the first may still be in the log.)
                            let within = [20_000, 5_000_000][self.rng.below(2) as usize];
                            let at = now + self.rng.below(within);
                            self.txns.strays.push((at, t.clone()));
                        }
                        c.seqs[lane] += 1;
                        c.outs.push(Some(Out {
                            cmd: Command {
                                client: c.id + lane as u64 * LANE,
                                seq: c.seqs[lane],
                                op,
                            },
                            group: 0,
                            sent_to: Vec::new(),
                            taken: false,
                            retry_at: 0,
                        }));
                    }
                    // (An answer taken at once may end the batch.)
                    for lane in 0..n {
                        self.send_txn(i, lane);
                    }
                }
            }
        }
    }

    /// Client `i` asks a live node at random for a timestamp.
    fn ask_txn_time(&mut self, i: usize) {
        let live: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.stopped && !n.paused)
            .map(|(&id, _)| id)
            .collect();
        if live.is_empty() {
            // (Asked again at its next turn.)
            return;
        }
        let node = live[self.rng.below(live.len() as u64) as usize];
        self.times.next += 1;
        let ask = self.times.next;
        self.times.out.insert(ask, (node, self.now, 1));
        self.txns.asks.insert(ask, i);
        self.txns.clients[i].ask = Some((ask, node, self.now));
        self.send_time(node, ask, 1);
    }

    /// Timestamps for request `ask` came: a client's, taken.
    pub(super) fn txn_time(&mut self, ask: u64, first: Hybrid) {
        let Some(i) = self.txns.asks.remove(&ask) else {
            return;
        };
        let c = &mut self.txns.clients[i];
        if c.ask.is_some_and(|a| a.0 == ask) {
            c.ask = None;
            c.need_time = false;
            c.port.borrow_mut().got = Some(Got::Time(first));
            c.ready = true;
        }
    }

    /// The group holding `key`, by the routing.
    fn txn_group(&self, key: &[u8]) -> (GroupId, Option<Vec<u8>>) {
        let g = *self
            .meta
            .range(..=key.to_vec())
            .next_back()
            .expect("a range from the first key")
            .1;
        let end = self
            .meta
            .range((
                std::ops::Bound::Excluded(key.to_vec()),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .map(|(k, _)| k.clone());
        (g, end)
    }

    /// Whether client `i`'s command fits one range by the routing (a
    /// span's end, a one-phase commit's keys).
    fn txn_fits(&self, op: &TxnOp) -> bool {
        let (g, end) = self.txn_group(op.key());
        if !op.keys().iter().all(|k| self.txn_group(k).0 == g) {
            return false;
        }
        match (op.end(), end.as_deref()) {
            (None, _) | (Some(_), None) => true,
            (Some(None), Some(_)) => false,
            (Some(Some(x)), Some(e)) => x <= e,
        }
    }

    /// Client `i`'s lane `lane`'s result in: once every lane's is, its
    /// task woken with them.
    fn txn_result(&mut self, i: usize, lane: usize, r: Result<TxnOut, Fault>) {
        let c = &mut self.txns.clients[i];
        c.outs[lane] = None;
        c.results[lane] = Some(r);
        if c.results.iter().all(Option::is_some) {
            let all = c.results.drain(..).map(|r| r.expect("in")).collect();
            c.outs.clear();
            c.port.borrow_mut().got = Some(Got::Outs(all));
            c.ready = true;
        }
    }

    /// What client `i` is told of its lane `lane`'s command, its keys no
    /// longer one range's: to send it anew, in pieces — but a one-phase
    /// commit that a node took and did not answer may have run before the
    /// range was cut: its outcome is not known, as a server answers.
    fn cut(&mut self, i: usize, lane: usize) -> Fault {
        let out = self.txns.clients[i].outs[lane].as_ref();
        if let Some(Op::Txn(TxnOp::OnePhase { txn, ts, .. })) =
            out.filter(|o| o.taken).map(|o| &o.cmd.op)
        {
            self.txns.lost.insert(*txn, *ts);
            return Fault::Ambiguous;
        }
        Fault::Moved
    }

    /// Client `i`'s lane `lane`'s command sent where it thinks its
    /// range's leader is.
    fn send_txn(&mut self, i: usize, lane: usize) {
        let ids = self.live();
        let Some(op) = self.txns.clients[i]
            .outs
            .get(lane)
            .and_then(Option::as_ref)
            .map(|o| match &o.cmd.op {
                Op::Txn(op) => op.clone(),
                _ => unreachable!("a transactional command"),
            })
        else {
            return;
        };
        if !self.txn_fits(&op) {
            let f = self.cut(i, lane);
            self.txn_result(i, lane, Err(f));
            return;
        }
        let (g, _) = self.txn_group(op.key());
        let c = &mut self.txns.clients[i];
        let o = c.outs[lane].as_mut().expect("out");
        o.group = g;
        o.retry_at = self.now + RETRY;
        if ids.is_empty() {
            return;
        }
        // A read in the past, sent the first time: to any node (§M25 G4).
        let first = o.sent_to.is_empty();
        let past = first && reads_past(&op, EPOCH + self.now);
        let target = c
            .target
            .get(&g)
            .copied()
            .filter(|t| ids.contains(t) && !past)
            .unwrap_or_else(|| ids[self.rng.below(ids.len() as u64) as usize]);
        let cmd = o.cmd.clone();
        let n = self.nodes.get_mut(&target).expect("a node");
        if n.paused {
            c.target.remove(&g);
            return;
        }
        if !n.node.has(g) {
            c.target.remove(&g);
            o.retry_at = self.now + TICK;
            return;
        }
        o.sent_to.push(target);
        // Below the range's floor here: answered by its member, leading it
        // or not, as a host does (§M25 G4).
        let t = self.now as i64;
        n.node.set_wall(
            (crate::sim::EPOCH as i64 + t + n.wall_offset + t / 1_000_000 * n.wall_drift) as u64,
        );
        let leads = n
            .node
            .raft(g)
            .is_some_and(|r| r.role() == crate::Role::Leader);
        if !leads {
            match n.node.closed_read(g, &op) {
                Ok(Some(out)) => {
                    self.stats.follower_reads += 1;
                    let (client, seq) = (cmd.client, cmd.seq);
                    self.txn_answer(i, client, target, seq, Some(out.encode()));
                    return;
                }
                Ok(None) => {}
                // (The store failed: as a crash, the node's round finds it.)
                Err(_) => return,
            }
        }
        // A read answered by the lease, a write pushed above the reads it
        // served (gh #37) — as a host does before it proposes, its wall
        // told first.
        let t = self.now as i64;
        n.node.set_wall(
            (crate::sim::EPOCH as i64 + t + n.wall_offset + t / 1_000_000 * n.wall_drift) as u64,
        );
        let mut cmd = cmd;
        let leased = match &cmd.op {
            Op::Txn(t) => n.node.lease_txn(g, t.clone()),
            _ => unreachable!("a transactional command"),
        };
        match leased {
            Ok(crate::node::Leased::Answered(out)) => {
                let (client, seq) = (cmd.client, cmd.seq);
                self.txn_answer(i, client, target, seq, Some(out.encode()));
                return;
            }
            Ok(crate::node::Leased::Propose(t)) => cmd.op = Op::Txn(t),
            // Not yet: sent again in a tick.
            Ok(crate::node::Leased::Later) => {
                let c = &mut self.txns.clients[i];
                if let Some(o) = c.outs[lane].as_mut() {
                    o.sent_to.retain(|&s| s != target);
                    o.retry_at = self.now + TICK;
                }
                return;
            }
            // (The store failed: as a crash, the node's round finds it.)
            Err(_) => return,
        }
        let refused = n
            .node
            .raft_mut(g)
            .expect("a group")
            .propose(cmd.encode())
            .err();
        let c = &mut self.txns.clients[i];
        // (Sent to a member at random, refused there: to the leader next.)
        if past
            && refused.is_some()
            && let Some(o) = c.outs[lane].as_mut()
        {
            o.sent_to.clear();
        }
        match refused {
            Some(e) => {
                match e.leader {
                    Some(l) => c.target.insert(g, l),
                    None => c.target.remove(&g),
                };
                if let Some(o) = c.outs[lane].as_mut() {
                    o.sent_to.retain(|&s| s != target);
                    o.retry_at = self.now + TICK;
                }
            }
            None => {
                if let Some(o) = c.outs[lane].as_mut() {
                    o.taken = true;
                }
                self.drain(target);
            }
        }
    }

    /// Node `id` answers client `i`'s `seq`-th command.
    pub(super) fn txn_answer(
        &mut self,
        i: usize,
        client: u64,
        id: NodeId,
        seq: u64,
        out: crate::kv::Out,
    ) {
        let lane = (client / LANE) as usize;
        let c = &mut self.txns.clients[i];
        let Some(Some(o)) = c.outs.get(lane) else {
            return;
        };
        if o.cmd.seq != seq || !o.sent_to.contains(&id) {
            return;
        }
        let got = out
            .as_deref()
            .and_then(TxnOut::decode)
            .ok_or(Fault::Unavailable);
        assert!(got.is_ok(), "a transactional command's result unreadable");
        c.target.insert(o.group, id);
        self.txn_result(i, lane, got);
        self.stats.txn_commands += 1;
    }

    /// Node `id` refuses client `i`'s `seq`-th command: not its range's
    /// (now) — a span or keys no longer of one range, told so; else sent
    /// again where the routing says.
    pub(super) fn txn_moved(&mut self, i: usize, client: u64, id: NodeId, seq: u64) {
        let lane = (client / LANE) as usize;
        let fits = match self.txns.clients[i]
            .outs
            .get(lane)
            .and_then(Option::as_ref)
            .map(|o| &o.cmd.op)
        {
            Some(Op::Txn(op)) => self.txn_fits(op),
            _ => return,
        };
        let c = &mut self.txns.clients[i];
        let Some(o) = c.outs[lane].as_mut() else {
            return;
        };
        if o.cmd.seq != seq || !o.sent_to.contains(&id) {
            return;
        }
        o.sent_to.retain(|&s| s != id);
        o.retry_at = self.now + TICK;
        c.target.remove(&o.group);
        if !fits {
            let f = self.cut(i, lane);
            self.txn_result(i, lane, Err(f));
        }
    }

    /// No transaction begins any more; those under way run to their end
    /// within `millis` (faults healed first by the caller) — else the
    /// clients still busy, as an error.
    pub fn drain_txns(&mut self, millis: u64) -> Result<(), String> {
        self.txns.draining = true;
        let deadline = self.now + millis * 1_000;
        loop {
            let busy: Vec<&TxnClient> = self
                .txns
                .clients
                .iter()
                .filter(|c| {
                    c.outs.iter().any(Option::is_some)
                        || c.need_time
                        || c.sleep.is_some_and(|s| s != Micros::MAX)
                        || c.ready
                })
                .collect();
            if busy.is_empty() {
                return Ok(());
            }
            if self.now >= deadline {
                return Err(format!("transactions not ended in {millis} ms: {busy:?}"));
            }
            self.run_until(self.now + TICK / 10);
            self.retry_times();
            self.observe();
            self.txn_tick();
        }
    }

    /// The transactions' history checked (see the module's notes): a
    /// summary, or what is wrong.
    pub fn check_txns(&self) -> Result<String, String> {
        let past = self
            .txns
            .history
            .iter()
            .filter(|d| d.past && matches!(d.ended, Ended::Committed(_)))
            .count();
        // One whose coordinator was told nothing, its record collected
        // (gh #64): how it ended the collection saw.  (Nowhere seen: it
        // never committed — else what it wrote is found by the replay as
        // nobody's.)
        let ended = &self.sweep.borrow().ended;
        // One whose one-phase commit's answer was lost: committed if what
        // it appended was read (nowhere read, nothing tells them apart).
        let read: BTreeSet<u64> = self
            .txns
            .history
            .iter()
            .filter(|d| matches!(d.ended, Ended::Committed(_)))
            .flat_map(|d| d.mops.iter())
            .flat_map(|m| match m {
                Mop::Append(..) => Vec::new(),
                Mop::Read(_, l) => l.clone(),
                Mop::Scan(_, _, got) | Mop::ScanWhere(_, _, got) => {
                    got.iter().flat_map(|(_, l)| l.iter().copied()).collect()
                }
            })
            .collect();
        let mut unknown = 0;
        let history: Vec<Done> = self
            .txns
            .history
            .iter()
            .cloned()
            .map(|mut d| {
                if d.ended == Ended::Unknown
                    && let Some(ts) = self.txns.lost.get(&d.txn)
                {
                    unknown += 1;
                    let seen = d
                        .mops
                        .iter()
                        .any(|m| matches!(m, Mop::Append(_, x) if read.contains(x)));
                    d.ended = if seen {
                        Ended::Committed(*ts)
                    } else {
                        Ended::Failed("its answer lost, its appends nowhere read".into())
                    };
                }
                if d.ended == Ended::Unknown && self.collecting {
                    unknown += 1;
                    d.ended = match ended.get(&d.txn) {
                        Some(Some(ts)) => Ended::Committed(*ts),
                        _ => Ended::Failed("its record collected".into()),
                    };
                }
                d
            })
            .collect();
        check(&history, self.source).map(|s| {
            format!(
                "{s}; {unknown} not told how they ended; {past} in the past, {} of their reads by members not leading",
                self.stats.follower_reads
            )
        })
    }
}

/// The history in Jepsen's EDN for Elle's list-append checker
/// (`elle-cli --model list-append`): each transaction's invocation at
/// its call and its completion at its answer, in time's order
/// (invocations first at one instant: no real-time order claimed there);
/// committed `:ok`, given up `:fail`, unknown `:info`.  A scan is
/// written as reads: of each key it found, and — empty — of every key of
/// the history within its bounds it did not.
pub fn edn(history: &[Done]) -> String {
    let known: BTreeSet<u64> = history
        .iter()
        .flat_map(|d| d.mops.iter())
        .flat_map(|m| match m {
            Mop::Append(k, _) | Mop::Read(k, _) => vec![*k],
            Mop::Scan(_, _, got) | Mop::ScanWhere(_, _, got) => {
                got.iter().map(|(k, _)| *k).collect()
            }
        })
        .collect();
    let list = |l: &[u64]| {
        let l: Vec<String> = l.iter().map(u64::to_string).collect();
        format!("[{}]", l.join(" "))
    };
    let value = |mops: &[Mop], reads: bool| {
        let mut v = Vec::new();
        for m in mops {
            match m {
                Mop::Append(k, x) => v.push(format!("[:append {k} {x}]")),
                Mop::Read(k, l) if reads => v.push(format!("[:r {k} {}]", list(l))),
                Mop::Read(k, _) => v.push(format!("[:r {k} nil]")),
                // What a narrowed scan passed over it says nothing of.
                Mop::ScanWhere(_, _, got) => {
                    for (k, l) in got {
                        if reads {
                            v.push(format!("[:r {k} {}]", list(l)));
                        } else {
                            v.push(format!("[:r {k} nil]"));
                        }
                    }
                }
                Mop::Scan(a, b, got) => {
                    let found: BTreeMap<u64, &Vec<u64>> =
                        got.iter().map(|(k, l)| (*k, l)).collect();
                    for &k in known.range(a << 32..b << 32) {
                        match (reads, found.get(&k)) {
                            (true, Some(l)) => v.push(format!("[:r {k} {}]", list(l))),
                            (true, None) => v.push(format!("[:r {k} []]")),
                            (false, _) => v.push(format!("[:r {k} nil]")),
                        }
                    }
                }
            }
        }
        format!("[{}]", v.join(" "))
    };
    // A client's process after an unknown outcome is a new one (Jepsen's
    // rule: a process whose operation is `:info` may still be running it).
    let mut order: Vec<&Done> = history.iter().collect();
    order.sort_by_key(|d| (d.client, d.call));
    let mut processes = Vec::with_capacity(order.len());
    let (mut last, mut process) = (None, 0u64);
    for d in &order {
        if last != Some(d.client) {
            process = d.client << 20;
            last = Some(d.client);
        }
        processes.push(process);
        if d.ended == Ended::Unknown {
            process += 1;
        }
    }
    // (time, completion?, process, line)
    let mut events: Vec<(u64, bool, u64, String)> = Vec::new();
    for (d, &process) in order.iter().zip(&processes) {
        events.push((
            d.call,
            false,
            process,
            format!(
                ":type :invoke, :f :txn, :value {}, :process {process}",
                value(&d.mops, false)
            ),
        ));
        let (ty, reads) = match d.ended {
            Ended::Committed(_) => ("ok", true),
            Ended::Failed(_) => ("fail", false),
            Ended::Unknown => ("info", false),
        };
        events.push((
            d.ret,
            true,
            process,
            format!(
                ":type :{ty}, :f :txn, :value {}, :process {process}",
                value(&d.mops, reads)
            ),
        ));
    }
    events.sort_by_key(|e| (e.0, e.1, e.2));
    let mut out = String::new();
    for (index, (time, _, _, body)) in events.iter().enumerate() {
        let _ = writeln!(out, "{{{body}, :time {}, :index {index}}}", time * 1_000);
    }
    out
}

/// The checks of a history (the module's notes).
pub fn check(history: &[Done], source: Source) -> Result<String, String> {
    let mut committed: Vec<(Hybrid, &Done)> = Vec::new();
    let (mut failed, mut unknown) = (0, 0);
    for d in history {
        match d.ended {
            Ended::Committed(ts) => committed.push((ts, d)),
            Ended::Failed(_) => failed += 1,
            Ended::Unknown => unknown += 1,
        }
    }
    if unknown > 0 {
        return Err(format!(
            "{unknown} transactions of unknown outcome: the simulation answers every command"
        ));
    }
    // Who appended each value (values are unique).
    let mut appender: BTreeMap<u64, usize> = BTreeMap::new();
    for (i, (_, d)) in committed.iter().enumerate() {
        for m in &d.mops {
            if let Mop::Append(_, x) = m
                && appender.insert(*x, i).is_some()
            {
                return Err(format!("value {x} appended twice"));
            }
        }
    }
    let writes = |d: &Done| d.mops.iter().any(|m| matches!(m, Mop::Append(..)));
    // The order: by timestamp; within a tie, a writer before what read
    // its appends, writers before readers.
    let mut order: Vec<usize> = (0..committed.len()).collect();
    order.sort_by_key(|&i| (committed[i].0, !writes(committed[i].1)));
    // Replayed — a tie's transactions in the order found from what they
    // read of each other's appends, or, that not replaying (a filtered
    // scan leaves a row out: who came first unseen), in any other order
    // that does (a few at most share a timestamp).
    let mut state: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut at = 0;
    while at < order.len() {
        let ts = committed[order[at]].0;
        let mut end = at;
        while end < order.len() && committed[order[end]].0 == ts {
            end += 1;
        }
        let group: Vec<usize> = order[at..end].to_vec();
        at = end;
        if group.len() == 1 {
            replay_one(&committed, &appender, group[0], &mut state)?;
            continue;
        }
        let first = tie_order(&committed, &appender, &group)?;
        let run = |o: &[usize], state: &BTreeMap<u64, Vec<u64>>| {
            let mut s = state.clone();
            for &i in o {
                replay_one(&committed, &appender, i, &mut s)?;
            }
            Ok::<_, String>(s)
        };
        match run(&first, &state) {
            Ok(s) => state = s,
            Err(e) => {
                let mut found = None;
                if group.len() <= 6 {
                    let mut o = group.clone();
                    permutations(&mut o, 0, &mut |o| {
                        if found.is_none()
                            && let Ok(s) = run(o, &state)
                        {
                            found = Some(s);
                        }
                    });
                }
                state = found.ok_or(e)?;
            }
        }
    }
    // Real time.
    match source {
        Source::Oracle => {
            // One answered before another was asked: the lower timestamp.
            let mut by_ret: Vec<(Micros, Hybrid, usize)> = committed
                .iter()
                .enumerate()
                .map(|(i, (ts, d))| (d.ret, *ts, i))
                .collect();
            by_ret.sort();
            let mut by_call: Vec<(Micros, usize)> = committed
                .iter()
                .enumerate()
                .map(|(i, (_, d))| (d.call, i))
                .collect();
            by_call.sort();
            let (mut j, mut high): (usize, Option<(Hybrid, usize)>) = (0, None);
            for (call, i) in by_call {
                while j < by_ret.len() && by_ret[j].0 < call {
                    if high.is_none_or(|h| by_ret[j].1 > h.0) {
                        high = Some((by_ret[j].1, by_ret[j].2));
                    }
                    j += 1;
                }
                if let Some((h, a)) = high
                    && committed[i].0 <= h
                {
                    return Err(format!(
                        "not strict: client {}'s transaction answered at {} with {h}, then client {}'s asked at {call} given {} ({:?})",
                        committed[a].1.client,
                        committed[a].1.ret,
                        committed[i].1.client,
                        committed[i].0,
                        committed[i].1.mops,
                    ));
                }
            }
        }
        Source::Hlc { .. } => {
            // Per key: one appending to it, answered before another
            // touching it was asked, not above it.
            let mut by_key: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
            for (i, (_, d)) in committed.iter().enumerate() {
                let keys: BTreeSet<u64> = d
                    .mops
                    .iter()
                    .flat_map(|m| match m {
                        Mop::Append(k, _) | Mop::Read(k, _) => vec![*k],
                        Mop::Scan(_, _, got) | Mop::ScanWhere(_, _, got) => {
                            got.iter().map(|(k, _)| *k).collect()
                        }
                    })
                    .collect();
                for k in keys {
                    by_key.entry(k).or_default().push(i);
                }
            }
            for (k, ts) in by_key {
                for &b in &ts {
                    for &a in &ts {
                        let (ta, da) = committed[a];
                        let (tb, db) = committed[b];
                        let appends = da
                            .mops
                            .iter()
                            .any(|m| matches!(m, Mop::Append(x, _) if *x == k));
                        if appends && da.ret < db.call && ta > tb && !db.past {
                            return Err(format!(
                                "a stale read of key {k}: client {}'s transaction answered at {} with {ta}, client {}'s asked at {} read at {tb}",
                                da.client, da.ret, db.client, db.call
                            ));
                        }
                    }
                }
            }
        }
    }
    let mut why: BTreeMap<&str, usize> = BTreeMap::new();
    for d in history {
        for w in &d.retried {
            *why.entry(w).or_default() += 1;
        }
        if let Ended::Failed(e) = &d.ended {
            *why.entry(e.as_str()).or_default() += 1;
        }
    }
    Ok(format!(
        "{} committed, {failed} given up; retried or given up: {why:?}",
        committed.len()
    ))
}

/// Transaction `i` replayed on `state`: its reads as the state then holds
/// them (its own appends seen), its appends then added.
fn replay_one(
    committed: &[(Hybrid, &Done)],
    appender: &BTreeMap<u64, usize>,
    i: usize,
    state: &mut BTreeMap<u64, Vec<u64>>,
) -> Result<(), String> {
    let (ts, d) = committed[i];
    let mut mine: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for m in &d.mops {
        match m {
            Mop::Append(k, x) => mine
                .entry(*k)
                .or_insert_with(|| state.get(k).cloned().unwrap_or_default())
                .push(*x),
            Mop::Read(k, got) => {
                let want = mine
                    .get(k)
                    .or_else(|| state.get(k))
                    .cloned()
                    .unwrap_or_default();
                if *got != want {
                    return Err(unlike(
                        committed,
                        appender,
                        ts,
                        d,
                        &format!("key {k:#x}"),
                        got,
                        &want,
                    ));
                }
            }
            Mop::Scan(a, b, got) | Mop::ScanWhere(a, b, got) => {
                let mut want: BTreeMap<u64, Vec<u64>> = state
                    .range(a << 32..b << 32)
                    .map(|(k, l)| (*k, l.clone()))
                    .collect();
                for (k, l) in mine.range(a << 32..b << 32) {
                    want.insert(*k, l.clone());
                }
                let narrowed = matches!(m, Mop::ScanWhere(..));
                let want: Vec<(u64, Vec<u64>)> = want
                    .into_iter()
                    .filter(|(_, l)| !narrowed || odd(l))
                    .collect();
                if *got != want {
                    let flat = |v: &[(u64, Vec<u64>)]| -> Vec<u64> {
                        v.iter().flat_map(|(_, l)| l.iter().copied()).collect()
                    };
                    return Err(format!(
                        "{}\n  scanned: {got:?}\n  replayed: {want:?}",
                        unlike(
                            committed,
                            appender,
                            ts,
                            d,
                            &format!("slots [{a}, {b})"),
                            &flat(got),
                            &flat(&want)
                        )
                    ));
                }
            }
        }
    }
    state.extend(mine);
    Ok(())
}

/// `f` called with every order of `o[k..]` (`o[..k]` kept).
fn permutations(o: &mut [usize], k: usize, f: &mut dyn FnMut(&[usize])) {
    if k == o.len() {
        f(o);
        return;
    }
    for j in k..o.len() {
        o.swap(k, j);
        permutations(o, k + 1, f);
        o.swap(k, j);
    }
}

/// What is wrong with a read that is not what the replay holds: the
/// transaction, and the last appenders of what it or the replay has.
fn unlike(
    committed: &[(Hybrid, &Done)],
    appender: &BTreeMap<u64, usize>,
    ts: Hybrid,
    d: &Done,
    what: &str,
    got: &[u64],
    want: &[u64],
) -> String {
    let mut s = format!(
        "not serializable: client {}'s transaction at {ts} (asked at {}, answered at {}) read {what} as {got:?}; replayed in timestamp order it holds {want:?}\n  its operations: {:?}\n  the last appenders:",
        d.client, d.call, d.ret, d.mops
    );
    for x in got.iter().chain(want).rev().take(4) {
        if let Some(&j) = appender.get(x) {
            let (t, o) = committed[j];
            let _ = write!(
                s,
                "\n    {x}: client {} at {t} ({}–{}) {:?}",
                o.client, o.call, o.ret, o.mops
            );
        } else {
            let _ = write!(s, "\n    {x}: appended by none committed");
        }
    }
    s
}

/// Transactions of one timestamp ordered: one before another that read
/// its appends; else as they come.
fn tie_order(
    committed: &[(Hybrid, &Done)],
    appender: &BTreeMap<u64, usize>,
    group: &[usize],
) -> Result<Vec<usize>, String> {
    let set: BTreeSet<usize> = group.iter().copied().collect();
    let mut before: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for &b in group {
        for m in &committed[b].1.mops {
            let seen: Vec<&Vec<u64>> = match m {
                Mop::Read(_, l) => vec![l],
                Mop::Scan(_, _, got) | Mop::ScanWhere(_, _, got) => {
                    got.iter().map(|(_, l)| l).collect()
                }
                Mop::Append(..) => Vec::new(),
            };
            for l in seen {
                for x in l {
                    if let Some(&a) = appender.get(x)
                        && a != b
                        && set.contains(&a)
                    {
                        before.entry(b).or_default().insert(a);
                    }
                }
            }
        }
    }
    let mut out = Vec::with_capacity(group.len());
    let mut left: Vec<usize> = group.to_vec();
    while !left.is_empty() {
        let Some(p) = left.iter().position(|b| {
            before
                .get(b)
                .is_none_or(|s| s.iter().all(|a| out.contains(a)))
        }) else {
            return Err(format!(
                "not serializable: transactions of one timestamp {} read each other's appends",
                committed[group[0]].0
            ));
        };
        out.push(left.remove(p));
    }
    Ok(out)
}
