// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL on a cluster (PLAN.md §M21 T7): the key-value interface the SQL
//! layer runs on ([`Kv`], [`KvTxn`]) over the cluster's ranges, each
//! transaction through the coordinator ([`nucleus_raft::txn`]) — reads at
//! its timestamp, writes kept until its commit, serializable — so a
//! server's sessions, catalog included, live in ranges spread over the
//! nodes.
//!
//! The SQL layer's keys go under `01` (the keys below are the cluster's
//! own: its system range — and the catalog's start at `00 01`).  A
//! command goes to the node leading its key's range: run here when this
//! node leads it, else forwarded ([`KvNode::call`]); a parallel
//! commit's commands go at once, each on a thread of its own.
//!
//! The catalog's cache (`nucleus_sql`'s, §M14.20 W8) holds on a cluster
//! too (§M22 Q0): every commit that writes a watched key ([`Kv::watch`]:
//! the catalog's) also writes the *catalog's epoch* ([`EPOCH`]) — a value
//! of its own — and a transaction holds a cache filled at a snapshot
//! whose epoch it reads the same.  The epoch read leaves its read mark,
//! so a later catalog change commits above this transaction: what it took
//! from the cache stays serializable, its writes too.  One read a
//! transaction instead of every catalog key a statement reads.

use std::collections::VecDeque;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nucleus_kv::{Error, Kv, KvIter, KvTxn, Result, Timestamp, TxnOptions};
use nucleus_platform::Platform;
use nucleus_platform::real::RealPlatform;
use nucleus_raft::mvcc::{Record, RecordOp, TxnId, TxnOp, TxnOut};
use nucleus_raft::time::{Hybrid, Source};
use nucleus_raft::txn::{self, Fault, Transport, Txn, block_on};
use nucleus_wire::kv::{Op as WireOp, Reply};

use crate::kvnode::KvNode;

/// The byte the SQL layer's keys go under.
const PREFIX: u8 = 0x01;

/// The catalog's epoch: changed by every commit writing a watched key
/// (outside the SQL layer's keys, under `02`).
pub const EPOCH: &[u8] = &[0x02, 0x00, b'c', b'a', b't'];

/// The turn at a schema change among the cluster's servers
/// ([`ClusterKv::schema_turn`]): those who wait for it, a [`TICKET`] each,
/// first come first served, the first holding it; or nothing.  A plain
/// key, outside the transactions' keys.
const SCHEMA_TURN: &[u8] = &[0x02, 0x00, b'd', b'd', b'l'];

/// A ticket's bytes in [`SCHEMA_TURN`]: its node's id, then random.
const TICKET: usize = 24;

/// A schema change's turn held this long by one holder is taken from it:
/// it died, or runs long (an index over a large table) — then the two
/// run at once, as without turns.
const SCHEMA_TURN_HELD: Duration = Duration::from_secs(5);

/// The longest a schema change waits for its turn; it then runs without.
const SCHEMA_TURN_WAIT: Duration = Duration::from_secs(30);

/// Snapshots whose epoch is remembered, for caches filled there.
const FILLS: usize = 64;

/// Rows a scan's first page asks for; each next page twice the last's
/// (a short scan stays cheap, a long one takes few rounds — CockroachDB's
/// growing batches), up to [`PAGE_MAX`] rows or about [`PAGE_BYTES`].
const PAGE: usize = 256;

/// The most rows a page asks for.
const PAGE_MAX: usize = 16_384;

/// About the most bytes a page carries: rows asked for by the last page's
/// size a row.
const PAGE_BYTES: usize = 1 << 20;

/// The most rows a range reads for a page with a fragment (§M22 Q1),
/// which grows four times a page: what crosses the network is what the
/// fragment keeps — a node cuts its answer at about [`PAGE_BYTES`]
/// ([`crate::kvnode`]) — so a page is bounded by its rounds, not its rows.
const PAGE_MAX_WHERE: usize = 1 << 18;

/// The most an oracle is asked again for a timestamp past a commit's.
const WAIT_PAST: u32 = 1_000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn prefixed(key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(key.len() + 1);
    k.push(PREFIX);
    k.extend_from_slice(key);
    k
}

fn error(e: txn::Error, key: &[u8]) -> Error {
    match e {
        txn::Error::Retry(_) => Error::Conflict { key: key.to_vec() },
        txn::Error::Ambiguous => Error::OutcomeUnknown,
        txn::Error::TooOld => Error::SnapshotTooOld,
        txn::Error::Unavailable => Error::Storage(
            "the cluster's ranges could not be reached in time (§M21): not committed".into(),
        ),
    }
}

/// The longest a transaction waits for another's finish here
/// ([`Transport::finished`]).
const FINISH_WAIT: Duration = Duration::from_secs(1);

/// How a server's transactions reach the cluster: through its node.
pub struct NodeTransport {
    node: Arc<KvNode>,
    platform: RealPlatform,
    /// Transactions committed through it whose finish is running
    /// ([`Transport::finished`], gh #36), and its end's wake-up.
    finishing: Mutex<std::collections::HashSet<TxnId>>,
    finished: std::sync::Condvar,
    /// Its reads asked of the nearest member first (a snapshot's in the
    /// past, §M25 G4).
    near: bool,
}

impl std::fmt::Debug for NodeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeTransport")
            .field("node", &self.node.id())
            .finish()
    }
}

impl NodeTransport {
    /// Through `node`; its reads of the nearest member first, if `near`.
    pub(crate) fn new(node: Arc<KvNode>, near: bool) -> std::io::Result<Self> {
        Ok(Self {
            node,
            platform: RealPlatform::new()?,
            finishing: Mutex::default(),
            finished: std::sync::Condvar::new(),
            near,
        })
    }

    fn run(&self, op: &TxnOp) -> std::result::Result<TxnOut, Fault> {
        self.ask(op, &WireOp::Txn { op: op.to_bytes() })
    }

    /// `call` (op `op`) asked of the node.  A read whose answer was lost
    /// is asked again, a few times: it changes nothing but its read
    /// marks, which a second time leaves as they are — and a read-only
    /// statement failing with "outcome unknown" told its client nothing
    /// true (CI, a debug build: `40003` on a `SELECT`, once leaderships
    /// were spread and reads forwarded, §M23 B2).
    fn ask(&self, op: &TxnOp, call: &WireOp) -> std::result::Result<TxnOut, Fault> {
        let read = matches!(
            op,
            TxnOp::Read { .. } | TxnOp::Reads { .. } | TxnOp::Scan { .. } | TxnOp::Scans { .. }
        );
        let mut tries = 0;
        loop {
            let r = if self.near && read {
                self.node.call_near(call)
            } else {
                self.node.call(call, 0)
            };
            match reply(r) {
                Err(Fault::Ambiguous) if read && tries < READ_TRIES => tries += 1,
                r => return r,
            }
        }
    }
}

/// How many times a read whose answer was lost is asked again.
const READ_TRIES: u32 = 3;

/// The most calls a statement has under way at once: each a thread here
/// and a connection, with its thread, at the node it is forwarded to.
/// One a call, an insert of 1,200 rows made a thousand of each, and the
/// pool kept the connections (CI ran out of threads: "failed to spawn
/// thread").  CockroachDB's `DistSender` bounds its fan-out so too.
const AT_ONCE: usize = 32;

/// `run` on each of `ops`, up to [`AT_ONCE`] at a time — on scoped
/// threads, this one among them, so it goes on with fewer (or none) when
/// the system has no thread to give — the outcomes in `ops`' order; a run
/// that panicked is [`Fault::Ambiguous`].
fn at_once<F>(ops: &[TxnOp], run: F) -> Vec<std::result::Result<TxnOut, Fault>>
where
    F: Fn(&TxnOp) -> std::result::Result<TxnOut, Fault> + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    if ops.len() <= 1 {
        return ops.iter().map(&run).collect();
    }
    let next = AtomicUsize::new(0);
    let outs: Vec<Mutex<Option<std::result::Result<TxnOut, Fault>>>> =
        ops.iter().map(|_| Mutex::new(None)).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(op) = ops.get(i) else { break };
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(op)))
                .unwrap_or(Err(Fault::Ambiguous));
            *lock(&outs[i]) = Some(out);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..ops.len().min(AT_ONCE) {
            if std::thread::Builder::new()
                .name("nucleus call".into())
                .spawn_scoped(s, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    outs.into_iter()
        .map(|o| {
            o.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or(Err(Fault::Ambiguous))
        })
        .collect()
}

impl Transport for NodeTransport {
    async fn call(&self, op: TxnOp) -> std::result::Result<TxnOut, Fault> {
        self.run(&op)
    }

    async fn finished(&self, txn: TxnId) -> bool {
        let g = lock(&self.finishing);
        if !g.contains(&txn) {
            return false;
        }
        // (Bounded: a finish is two rounds; one stuck past this is left
        // to the push and the record's recovery.)
        let _ = self
            .finished
            .wait_timeout_while(g, FINISH_WAIT, |f| f.contains(&txn))
            .unwrap_or_else(|e| e.into_inner());
        true
    }

    /// Asked of the record's range leader, which holds the answer until
    /// the record changes (gh #36); failed, the rest of `micros` slept.
    async fn watch(&self, anchor: &[u8], txn: TxnId, seen: u8, micros: u64) -> Option<Record> {
        let started = Instant::now();
        let op = TxnOp::Record {
            anchor: anchor.to_vec(),
            txn,
            op: RecordOp::Watch { seen, max: micros },
        };
        match self.run(&op) {
            Ok(TxnOut::Record(Some(r))) if r.ended() => Some(r),
            Ok(_) => None,
            Err(_) => {
                let left = Duration::from_micros(micros).saturating_sub(started.elapsed());
                std::thread::sleep(left);
                None
            }
        }
    }

    async fn call_where(&self, op: TxnOp, fragment: &[u8]) -> std::result::Result<TxnOut, Fault> {
        let call = WireOp::TxnWhere {
            op: op.to_bytes(),
            fragment: fragment.to_vec(),
        };
        self.ask(&op, &call)
    }

    async fn call_all_where(
        &self,
        ops: Vec<TxnOp>,
        fragment: &[u8],
    ) -> Vec<std::result::Result<TxnOut, Fault>> {
        let run = |op: &TxnOp| {
            let call = WireOp::TxnWhere {
                op: op.to_bytes(),
                fragment: fragment.to_vec(),
            };
            self.ask(op, &call)
        };
        at_once(&ops, run)
    }

    async fn call_all(&self, ops: Vec<TxnOp>) -> Vec<std::result::Result<TxnOut, Fault>> {
        at_once(&ops, |op| self.run(op))
    }

    async fn timestamp(&self) -> std::result::Result<Hybrid, Fault> {
        self.node.timestamps(1).ok_or(Fault::Unavailable)
    }

    async fn wait_past(&self, ts: Hybrid) -> std::result::Result<(), Fault> {
        if self.max_offset() > 0 {
            return Ok(());
        }
        for _ in 0..WAIT_PAST {
            if self.node.timestamps(1).ok_or(Fault::Unavailable)? > ts {
                return Ok(());
            }
        }
        Err(Fault::Unavailable)
    }

    async fn sleep(&self, micros: u64) {
        std::thread::sleep(Duration::from_micros(micros));
    }

    fn now(&self) -> Hybrid {
        let micros = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64);
        Hybrid::new(micros, 0)
    }

    fn bound(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.node.range_end(key)
    }

    /// Its node in the high half (whose answer [`Transport::gone`]
    /// asks), random below.
    fn txn_id(&self) -> TxnId {
        let mut b = [0u8; 8];
        self.platform.rng().fill_unpredictable(&mut b);
        (u128::from(self.node.id()) << 64) | u128::from(u64::from_be_bytes(b).max(1))
    }

    async fn gone(&self, txn: TxnId) -> bool {
        // (`as`: the high half.)
        let n = (txn >> 64) as u64;
        n != 0 && !self.node.answers(n)
    }

    fn max_offset(&self) -> u64 {
        match self.node.source() {
            Some(Source::Hlc { max_offset }) => max_offset,
            _ => 0,
        }
    }
}

/// A span of the SQL layer's keys as the cluster's: under its prefix.
fn span(start: Bound<&[u8]>, end: Bound<&[u8]>) -> (Vec<u8>, Vec<u8>) {
    let from = match start {
        Bound::Included(s) => prefixed(s),
        Bound::Excluded(s) => {
            let mut k = prefixed(s);
            k.push(0);
            k
        }
        Bound::Unbounded => vec![PREFIX],
    };
    let to = match end {
        Bound::Excluded(e) => prefixed(e),
        Bound::Included(e) => {
            let mut k = prefixed(e);
            k.push(0);
            k
        }
        Bound::Unbounded => vec![PREFIX + 1],
    };
    (from, to)
}

/// A node's answer to a transaction's command.
fn reply(r: Reply) -> std::result::Result<TxnOut, Fault> {
    match r {
        Reply::Done(Some(b)) => TxnOut::decode(&b).ok_or(Fault::Unavailable),
        Reply::Done(None) | Reply::Unavailable => Err(Fault::Unavailable),
        Reply::Unknown => Err(Fault::Ambiguous),
        Reply::Moved => Err(Fault::Moved),
    }
}

/// The SQL layer's store on a cluster's ranges.
#[derive(Debug)]
pub struct ClusterKv {
    t: Arc<NodeTransport>,
    /// The transport of snapshots in the past: reads near (§M25 G4).
    near: Arc<NodeTransport>,
    watch: Arc<Watch>,
}

/// The watched keys, and the catalog's epoch at the snapshots caches were
/// filled at.
#[derive(Debug, Default)]
struct Watch {
    spans: Mutex<Vec<(Vec<u8>, Vec<u8>)>>,
    fills: Mutex<VecDeque<(Timestamp, Option<Vec<u8>>)>>,
}

impl Watch {
    fn covers(&self, key: &[u8]) -> bool {
        lock(&self.spans)
            .iter()
            .any(|(s, e)| s.as_slice() <= key && key < e.as_slice())
    }
}

impl ClusterKv {
    /// Over `node`'s cluster.
    pub fn new(node: Arc<KvNode>) -> std::io::Result<Self> {
        Ok(Self {
            t: Arc::new(NodeTransport::new(Arc::clone(&node), false)?),
            near: Arc::new(NodeTransport::new(node, true)?),
            watch: Arc::default(),
        })
    }
}

/// The cluster's turn at a schema change, given back when dropped (held,
/// or still waited for).
struct SchemaTurn {
    node: Arc<KvNode>,
    ticket: Vec<u8>,
}

impl SchemaTurn {
    /// The line as it is (`None`: not known — the range not reached).
    fn line(&self) -> Option<Vec<u8>> {
        let key = SCHEMA_TURN.to_vec();
        match self.node.call(&WireOp::Get { key }, 0) {
            Reply::Done(line) => Some(line.unwrap_or_default()),
            _ => None,
        }
    }

    /// The line `from` made `to`, unless it changed meanwhile (or no
    /// answer came: looked at again either way).
    fn set(&self, from: &[u8], to: &[u8]) {
        let held = |l: &[u8]| (!l.is_empty()).then(|| l.to_vec());
        let op = WireOp::Cas {
            key: SCHEMA_TURN.to_vec(),
            from: held(from),
            to: held(to),
        };
        let _ = self.node.call(&op, 0);
    }
}

/// `line` without `ticket`.
fn without(line: &[u8], ticket: &[u8]) -> Vec<u8> {
    line.chunks(TICKET)
        .filter(|t| *t != ticket)
        .flatten()
        .copied()
        .collect()
}

impl Drop for SchemaTurn {
    fn drop(&mut self) {
        // (Not reached in a few tries: left — a ticket no one takes out is
        // passed over after [`SCHEMA_TURN_HELD`].)
        for _ in 0..8 {
            let Some(line) = self.line() else { return };
            let left = without(&line, &self.ticket);
            if left == line {
                return;
            }
            self.set(&line, &left);
        }
    }
}

impl Kv for ClusterKv {
    fn begin(&self, opts: TxnOptions) -> Result<Box<dyn KvTxn>> {
        // A snapshot in the past (`AS OF`, §M25 G4): read-only at its
        // timestamp, read near — whole while its versions are kept
        // (gh #61: `KvConfig::history`), refused once they are not.
        if let Some(at) = opts.at {
            let ts = Hybrid::from_raw(u64::from(at));
            return Ok(Box::new(ClusterTxn {
                ts: at,
                txn: Mutex::new(Some(Txn::at(Arc::clone(&self.near), ts))),
                t: Arc::clone(&self.near),
                read_only: true,
                watch: Arc::clone(&self.watch),
                wrote_watched: false,
            }));
        }
        let txn = block_on(Txn::begin(Arc::clone(&self.t), None)).map_err(|e| error(e, &[]))?;
        Ok(Box::new(ClusterTxn {
            ts: Timestamp::from(txn.ts().raw()),
            txn: Mutex::new(Some(txn)),
            t: Arc::clone(&self.t),
            read_only: opts.read_only,
            watch: Arc::clone(&self.watch),
            wrote_watched: false,
        }))
    }

    /// Every commit that writes the catalog writes its epoch ([`EPOCH`])
    /// and read it: two at once never both commit, whatever else they
    /// write — a server held to its own turns still lost to the others',
    /// one statement 40 tries running (gh #62).  So the servers take
    /// turns, first come first served, by a value compared and set outside
    /// any transaction.
    fn schema_turn(&self, go_on: &mut dyn FnMut() -> bool) -> Option<Box<dyn std::any::Any>> {
        let mut ticket = vec![0u8; TICKET];
        self.random_bytes(&mut ticket);
        ticket[..8].copy_from_slice(&self.t.node.id().to_be_bytes());
        let turn = SchemaTurn {
            node: Arc::clone(&self.t.node),
            ticket,
        };
        let started = Instant::now();
        // The holder waited on, and since when it is seen.
        let mut holder: (Vec<u8>, Instant) = (Vec::new(), started);
        while started.elapsed() < SCHEMA_TURN_WAIT && go_on() {
            let line = turn.line()?;
            let first = line.chunks(TICKET).next().unwrap_or_default();
            if first == turn.ticket {
                return Some(Box::new(turn));
            }
            if !line.chunks(TICKET).any(|t| t == turn.ticket) {
                let mut joined = line.clone();
                joined.extend_from_slice(&turn.ticket);
                turn.set(&line, &joined);
                continue;
            }
            if first != holder.0 {
                holder = (first.to_vec(), Instant::now());
            } else if holder.1.elapsed() >= SCHEMA_TURN_HELD {
                turn.set(&line, &without(&line, first));
                continue;
            }
            let jitter = self.t.platform.rng().below(2);
            std::thread::sleep(Duration::from_millis(1 + jitter));
        }
        None
    }

    fn watch(&self, start: &[u8], end: &[u8]) {
        lock(&self.watch.spans).push((start.to_vec(), end.to_vec()));
    }

    /// The snapshot of `time` (§M25 G4): its hybrid timestamp — a
    /// cluster's of hybrid clocks only (an oracle's say nothing of the
    /// wall).  Not after now.
    fn snapshot_at(&self, time: SystemTime) -> Result<Timestamp> {
        if !matches!(
            self.t.node.status().source,
            Some(nucleus_raft::time::Source::Hlc { .. })
        ) {
            return Err(Error::Storage(
                "AS OF a time is served on a cluster of hybrid clocks (`nucleus cluster init \
                 --timestamps hlc`); this one takes its timestamps from an oracle"
                    .into(),
            ));
        }
        let micros = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        Ok(Timestamp::from(Hybrid::at(micros).raw()))
    }

    fn wall_clock(&self) -> SystemTime {
        self.t.platform.clock().wall()
    }

    fn elapsed(&self) -> Duration {
        self.t.platform.clock().now()
    }

    fn back_off(&self, attempt: u32) {
        let base = 1u64 << attempt.clamp(1, 10);
        let jitter = self.t.platform.rng().below(base);
        std::thread::sleep(Duration::from_millis(base + jitter));
    }

    fn random_bytes(&self, buf: &mut [u8]) {
        self.t.platform.rng().fill_unpredictable(buf);
    }
}

/// A transaction of the SQL layer's on the cluster.
struct ClusterTxn {
    /// Its timestamp when it began (the SQL layer's `read_ts`).
    ts: Timestamp,
    /// `None` once committed.
    txn: Mutex<Option<Txn<Arc<NodeTransport>>>>,
    t: Arc<NodeTransport>,
    read_only: bool,
    watch: Arc<Watch>,
    /// Whether it wrote a watched key (its commit changes the epoch).
    wrote_watched: bool,
}

impl ClusterTxn {
    /// The catalog's epoch as it reads it (`None`: never changed).
    fn epoch(&self) -> Result<Option<Vec<u8>>> {
        self.with(EPOCH, async |t| t.get(EPOCH).await)
    }

    /// `f` of what it holds itself, no range asked.
    fn held<R>(&self, f: impl FnOnce(&mut Txn<Arc<NodeTransport>>) -> R) -> Result<R> {
        lock(&self.txn)
            .as_mut()
            .map(f)
            .ok_or_else(|| Error::Storage("the transaction has ended".into()))
    }

    fn with<R>(
        &self,
        key: &[u8],
        f: impl AsyncFnOnce(&mut Txn<Arc<NodeTransport>>) -> std::result::Result<R, txn::Error>,
    ) -> Result<R> {
        let mut g = lock(&self.txn);
        let txn = g
            .as_mut()
            .ok_or_else(|| Error::Storage("the transaction has ended".into()))?;
        block_on(f(txn)).map_err(|e| error(e, key))
    }
}

/// A scan's rows, a page at a time: the span cut where its ranges end, as
/// the routing has it, and several ranges' pieces read at once — one
/// piece's first, twice as many each round after (a scan stopped early
/// reads little more than it gives), all of them at once for an
/// aggregate — their rows given in key order (§M22).
struct Pages<'a> {
    txn: &'a ClusterTxn,
    /// The pieces not read through, in key order.
    pieces: VecDeque<Piece>,
    /// Where the span not yet cut into pieces starts (`None`: all cut).
    uncut: Option<Vec<u8>>,
    end: Vec<u8>,
    /// Rows each piece's next page asks for.
    page: usize,
    /// Pieces read at once in the next round.
    width: usize,
    /// The scan's fragment, run by each range on its rows (§M22 Q1).
    fragment: Option<Vec<u8>>,
    /// Whether the fragment aggregates (§M22 Q2): then this transaction
    /// must not have written in the span, which a range does not see.
    aggregated: bool,
}

/// A piece of a scan's span within one range: where it goes on (`None`:
/// read through), where it ends, and its rows read and not yet given.
struct Piece {
    next: Option<Vec<u8>>,
    end: Vec<u8>,
    rows: VecDeque<(Vec<u8>, Vec<u8>)>,
}

/// The most pieces a scan reads at once (each its page's rows held).
const WIDTH_MAX: usize = 16;

impl<'a> Pages<'a> {
    fn new(
        txn: &'a ClusterTxn,
        from: Vec<u8>,
        to: Vec<u8>,
        page: usize,
        fragment: Option<Vec<u8>>,
        aggregated: bool,
    ) -> Self {
        Self {
            txn,
            pieces: VecDeque::new(),
            uncut: (from < to).then_some(from),
            end: to,
            page,
            width: if aggregated { WIDTH_MAX } else { 1 },
            fragment,
            aggregated,
        }
    }

    /// The next round: pieces cut up to its width, each of those with no
    /// rows left read on, at once.
    fn round(&mut self) -> Result<()> {
        while self.pieces.len() < self.width
            && let Some(at) = self.uncut.take()
        {
            let end = match self.txn.t.bound(&at) {
                Some(b) if b > at && b < self.end => b,
                _ => self.end.clone(),
            };
            if end < self.end {
                self.uncut = Some(end.clone());
            }
            self.pieces.push_back(Piece {
                next: Some(at),
                end,
                rows: VecDeque::new(),
            });
        }
        let read: Vec<usize> = (0..self.pieces.len().min(self.width))
            .filter(|&i| self.pieces[i].rows.is_empty() && self.pieces[i].next.is_some())
            .collect();
        let spans: Vec<(Vec<u8>, Vec<u8>)> = read
            .iter()
            .map(|&i| {
                let p = &self.pieces[i];
                (p.next.clone().unwrap_or_default(), p.end.clone())
            })
            .collect();
        let Some(first) = spans.first().map(|s| s.0.clone()) else {
            return Ok(());
        };
        let (page, aggregated) = (self.page, self.aggregated);
        let fragment = self.fragment.as_deref();
        let got = self.txn.with(&first, async |t| {
            if aggregated && spans.iter().any(|(a, b)| t.writes_in(a, Some(b))) {
                return Ok(None);
            }
            let refs: Vec<(&[u8], &[u8])> = spans
                .iter()
                .map(|(a, b)| (a.as_slice(), b.as_slice()))
                .collect();
            t.scan_pieces(&refs, page, fragment).await.map(Some)
        })?;
        let Some(got) = got else {
            return Err(Error::Storage(
                "an aggregated scan's span written during it".into(),
            ));
        };
        // The page after: from the largest answer's bytes.
        let (mut bytes, mut count) = (0, 0);
        for (&i, (rows, next)) in read.iter().zip(got) {
            let b: usize = rows.iter().map(|(k, v)| k.len() + v.len()).sum();
            if b >= bytes {
                (bytes, count) = (b, rows.len());
            }
            let p = &mut self.pieces[i];
            p.rows.extend(rows);
            p.next = next;
        }
        self.page = if self.aggregated {
            // A page's answer is its groups: as large as the ranges read
            // at once.
            PAGE_MAX_WHERE
        } else if self.fragment.is_some() {
            // Bytes kept for the rows read: what fits.
            let fit = PAGE_BYTES.saturating_mul(page) / bytes.max(1);
            (page * 4).min(fit).clamp(PAGE, PAGE_MAX_WHERE)
        } else {
            let fit = PAGE_BYTES / (bytes / count.max(1)).max(1);
            (page * 2).min(fit).clamp(PAGE, PAGE_MAX)
        };
        self.width = (self.width * 2).min(WIDTH_MAX);
        Ok(())
    }
}

impl Iterator for Pages<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.pieces.front_mut() {
                Some(p) => {
                    if let Some((k, v)) = p.rows.pop_front() {
                        return Some(Ok((k[1..].to_vec(), v)));
                    }
                    if p.next.is_none() {
                        self.pieces.pop_front();
                        continue;
                    }
                }
                None if self.uncut.is_none() => return None,
                None => {}
            }
            if let Err(e) = self.round() {
                self.pieces.clear();
                self.uncut = None;
                return Some(Err(e));
            }
        }
    }
}

impl KvTxn for ClusterTxn {
    fn read_ts(&self) -> Timestamp {
        self.ts
    }

    fn sql_objects(&self) -> Result<()> {
        use nucleus_storage::compat;
        let level = self.t.node.status().level;
        // (0: the driver has not told it yet, as it has not told an upgrade.)
        if level == 0 || compat::open(level, &compat::CLUSTER_SQL_OBJECTS) {
            return Ok(());
        }
        Err(Error::Storage(format!(
            "the cluster is at level {level}: this needs level {}, reached once every node runs \
             nucleus 0.5.0 or later and none holds the upgrade (nc_catalog.nodes)",
            compat::CLUSTER_SQL_OBJECTS.level
        ).into()))
    }

    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        Some(self)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let k = prefixed(key);
        self.with(key, async |t| t.get(&k).await)
    }

    // A range's keys in one command, every range's at once (§M22 Q3).
    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        let ks: Vec<Vec<u8>> = keys.iter().map(|k| prefixed(k)).collect();
        let refs: Vec<&[u8]> = ks.iter().map(Vec::as_slice).collect();
        let first = keys.first().copied().unwrap_or_default();
        *out = self.with(first, async |t| t.get_many(&refs).await)?;
        Ok(())
    }

    // A range's spans in one command, every range's at once (§M22).
    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        let ks: Vec<(Vec<u8>, Vec<u8>)> = spans
            .iter()
            .map(|(a, b)| (prefixed(a), prefixed(b)))
            .collect();
        let refs: Vec<(&[u8], &[u8])> = ks
            .iter()
            .map(|(a, b)| (a.as_slice(), b.as_slice()))
            .collect();
        let first = spans.first().map_or(&[][..], |s| s.0);
        let got = self.with(first, async |t| t.scan_many(&refs).await)?;
        *out = got
            .into_iter()
            .map(|rows| {
                rows.into_iter()
                    .map(|(k, v)| (k[1..].to_vec(), v))
                    .collect()
            })
            .collect();
        Ok(())
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let (from, to) = span(start, end);
        Ok(Box::new(Pages::new(self, from, to, PAGE, None, false)))
    }

    fn scan_aggregated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        fragment: &[u8],
    ) -> Result<Option<KvIter<'a>>> {
        let (from, to) = span(start, end);
        if from < to && self.with(&from, async |t| Ok(t.writes_in(&from, Some(&to))))? {
            return Ok(None);
        }
        Ok(Some(Box::new(Pages::new(
            self,
            from,
            to,
            PAGE_MAX_WHERE,
            Some(fragment.to_vec()),
            true,
        ))))
    }

    fn takes_fragments(&self) -> bool {
        true
    }

    // (Every read is serializable here: `validated` already.)
    fn scan_chunks_where<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        _validated: bool,
        fragment: &[u8],
    ) -> Result<Option<Box<dyn nucleus_kv::KvChunks + 'a>>> {
        let (from, to) = span(start, end);
        Ok(Some(nucleus_kv::chunks_of(Box::new(Pages::new(
            self,
            from,
            to,
            PAGE,
            Some(fragment.to_vec()),
            false,
        )))))
    }

    // (Every read is serializable here: validated already.)
    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }

    // (The row was read, so it is validated.)
    fn premise(&self, _key: &[u8]) -> Result<bool> {
        Ok(true)
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        self.scan(start, end)
    }

    fn savepoint(&mut self) -> Result<()> {
        self.held(Txn::savepoint)
    }

    fn release_savepoint(&mut self) {
        let _ = self.held(Txn::release_savepoint);
    }

    fn rollback_to_savepoint(&mut self) -> Result<()> {
        self.held(Txn::rollback_to_savepoint)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let mut g = lock(&self.txn);
        let txn = g
            .as_mut()
            .ok_or_else(|| Error::Storage("the transaction has ended".into()))?;
        txn.put(&prefixed(key), Some(value.to_vec()));
        self.wrote_watched |= self.watch.covers(key);
        Ok(())
    }

    // The keys looked at in one read, every range's at once (an insert's
    // rows a round each otherwise: past its deadline on a slow host).
    fn put_new_many(&mut self, pairs: &[(&[u8], &[u8])]) -> Result<Option<usize>> {
        if pairs.len() < 2 {
            return match pairs.first() {
                Some((k, v)) => Ok((!self.put_new(k, v)?).then_some(0)),
                None => Ok(None),
            };
        }
        let keys: Vec<&[u8]> = pairs.iter().map(|(k, _)| *k).collect();
        let mut held = Vec::new();
        self.get_many(&keys, &mut held)?;
        let mut stored: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
        for (i, ((k, v), h)) in pairs.iter().zip(held).enumerate() {
            if h.is_some() || !stored.insert(*k) {
                return Ok(Some(i));
            }
            self.put(k, v)?;
        }
        Ok(None)
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let mut g = lock(&self.txn);
        let txn = g
            .as_mut()
            .ok_or_else(|| Error::Storage("the transaction has ended".into()))?;
        txn.put(&prefixed(key), None);
        self.wrote_watched |= self.watch.covers(key);
        Ok(())
    }

    fn watched_as_at(&self, at: Timestamp) -> bool {
        if self.wrote_watched {
            return false;
        }
        let Ok(now) = self.epoch() else {
            return false;
        };
        let mut fills = lock(&self.watch.fills);
        if at == self.ts {
            // A cache filled here: its epoch remembered.
            if !fills.iter().any(|(t, _)| *t == at) {
                if fills.len() == FILLS {
                    fills.pop_front();
                }
                fills.push_back((at, now));
            }
            return true;
        }
        fills.iter().any(|(t, e)| *t == at && *e == now)
    }

    fn replace(&mut self, next: Box<dyn KvTxn>) -> Result<Box<dyn KvTxn>> {
        let next = next
            .into_any()
            .and_then(|t| t.downcast::<ClusterTxn>().ok())
            .ok_or_else(|| Error::Storage("a transaction of another store".into()))?;
        Ok(Box::new(std::mem::replace(self, *next)))
    }

    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        Some(self)
    }

    fn commit(self: Box<Self>) -> Result<Timestamp> {
        let mut txn = lock(&self.txn)
            .take()
            .ok_or_else(|| Error::Storage("the transaction has ended".into()))?;
        if self.wrote_watched {
            // A schema change waits while the cluster is upgraded (PLAN.md
            // §M29 U5, TiDB's and Cassandra's rule): nodes of two
            // releases would read a catalog one of them wrote.  (Nothing
            // was written: the writes are kept here until the commit.)
            if self.t.node.status().mixed {
                return Err(Error::Storage(
                    "a schema change waits until the cluster's upgrade is done: its nodes \
                     run different releases, or its level is being raised"
                        .into(),
                ));
            }
            // A value no other commit writes: its id.
            txn.put(EPOCH, Some(txn.id().to_be_bytes().to_vec()));
        }
        let done = block_on(txn.commit()).map_err(|e| error(e, &[]))?;
        let ts = Timestamp::from(done.ts.raw());
        // The rest after the answer, on a thread of its own (lost, whoever
        // meets one of its intents finishes it) — known meanwhile, so that
        // this node's next transactions meeting its intents resolve them
        // at once (gh #36).
        let t = Arc::clone(&self.t);
        let id = done.unfinished();
        if let Some(id) = id {
            lock(&t.finishing).insert(id);
        }
        let end = move |t: &NodeTransport| {
            if let Some(id) = id {
                lock(&t.finishing).remove(&id);
                t.finished.notify_all();
            }
        };
        let spawned = std::thread::Builder::new()
            .name("commit finish".into())
            .spawn(move || {
                block_on(done.finish(&t));
                end(&t);
            });
        if spawned.is_err() {
            end(&self.t);
        }
        Ok(ts)
    }

    fn rollback(self: Box<Self>) {
        // Its writes were kept here: nothing was written.
    }
}
