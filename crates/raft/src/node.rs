// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A node of ranges (PLAN.md §M20 C1): what a server runs, and what the
//! simulator drives.
//!
//! A [`Node`] holds a member of each of its ranges' groups (a
//! [`MultiNode`]: one log, one sync a round, packets a destination) and
//! the store they share (an [`Engine`]: the ranges' keys and, beside them,
//! what each range's log made of it — §M19 R6).  It is driven from
//! outside, by whoever owns the clock and the network:
//!
//! - [`tick`](Node::tick) at each tick of the caller's clock;
//! - [`admit`](Node::admit), then [`step`](Node::step), for a packet
//!   arrived (a member made for a group it does not hold, a snapshot let
//!   in only where it fits the node's other ranges);
//! - [`persist`](Node::persist) and [`take`](Node::take) for a round:
//!   persisted, then the packets to send, the snapshots installed, the
//!   committed entries queued;
//! - [`apply`](Node::apply) to apply them (at once, or later — a state
//!   machine may lag its log), answering the clients waiting on them, a
//!   split's new range started, a merged one removed, a snapshot taken
//!   when it is time;
//! - [`send_snapshots`](Node::send_snapshots) when a member needs one.
//!
//! What it tells its callers comes out as [`Event`]s: clients answered or
//! sent elsewhere, members removed.  Nothing here knows the simulator, the
//! network or the time: the server runs the same code the seeds check.
//!
//! An error is a fault of the disk: the node must stop (and may start
//! again from what it persisted — [`Node::open`] reconciles the log and
//! the store).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use nucleus_kv::{Database, Kv as _, KvTxn, TxnOptions};

use crate::codec::{Reader, Writer};
use crate::driver::{Ack, Control, Directory, Driver, Heartbeat, Report, SYSTEM, Timing};
use crate::kv::{Key, Out};
use crate::multi::{GroupId, MultiNode, Packet, Round};
use crate::range::{Change, Descriptor, Effect, INIT_INDEX, INIT_TERM, Image, Range};
use crate::time::{Hlc, Hybrid, Source};
use crate::{
    Body, Config, Entry, HardState, Index, Kind, Log, Membership, NodeId, Raft, Role, Snapshot,
};

/// A read context the driver's confirmations of its leadership carry
/// (for timestamps), apart from clients' reads.
const CONFIRM_CTX: u64 = 1 << 63;

/// A node's store: the storage engine its ranges share (PLAN.md §M19 R6).
pub struct Engine(Database);

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Engine")
    }
}

impl Engine {
    /// The store `db`.
    pub fn new(db: Database) -> Self {
        Self(db)
    }

    /// Its database.
    pub fn database(&self) -> &Database {
        &self.0
    }

    /// `f` run in a transaction of its own, committed (durably).
    pub fn write<T>(
        &self,
        f: impl FnOnce(&mut dyn KvTxn) -> nucleus_kv::Result<T>,
    ) -> nucleus_kv::Result<T> {
        let mut t = self.0.begin(TxnOptions::default())?;
        let v = f(t.as_mut())?;
        t.commit()?;
        Ok(v)
    }

    /// [`write`](Self::write) committed unsynced (gh #35): for what the
    /// Raft log holds durably already — lost by a crash, it is applied
    /// again from there ([`Node::open`]).
    pub fn write_unsynced<T>(
        &self,
        f: impl FnOnce(&mut dyn KvTxn) -> nucleus_kv::Result<T>,
    ) -> nucleus_kv::Result<T> {
        let mut t = self.0.begin(TxnOptions::default())?;
        let v = f(t.as_mut())?;
        t.commit_unsynced()?;
        Ok(v)
    }

    /// Every commit so far durable (one sync).
    pub fn sync(&self) -> nucleus_kv::Result<()> {
        self.0.sync_log()
    }

    /// `f` run on the latest snapshot, given it as a transaction that
    /// is never committed (a read that takes `&mut`).
    pub fn read_mut<T>(
        &self,
        f: impl FnOnce(&mut dyn KvTxn) -> nucleus_kv::Result<T>,
    ) -> nucleus_kv::Result<T> {
        let mut t = self.0.begin(TxnOptions::read_only())?;
        f(t.as_mut())
    }

    /// `f` run on the latest snapshot.
    pub fn read<T>(
        &self,
        f: impl FnOnce(&dyn KvTxn) -> nucleus_kv::Result<T>,
    ) -> nucleus_kv::Result<T> {
        let t = self.0.begin(TxnOptions::read_only())?;
        f(t.as_ref())
    }
}

/// A fault of the node's disk: it stops.
#[derive(Debug)]
pub enum Fault {
    /// The store failed.
    Store(nucleus_kv::Error),
    /// The Raft log failed.
    Log(std::io::Error),
}

impl From<nucleus_kv::Error> for Fault {
    fn from(e: nucleus_kv::Error) -> Self {
        Self::Store(e)
    }
}

impl From<std::io::Error> for Fault {
    fn from(e: std::io::Error) -> Self {
        Self::Log(e)
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "the store failed: {e}"),
            Self::Log(e) => write!(f, "the raft log failed: {e}"),
        }
    }
}

/// What a node's calls return: else the node must stop.
pub type Fallible<T> = std::result::Result<T, Fault>;

/// What the routing says of the ranges' past: what a node asks before a
/// snapshot replaces members, or a member of a range merged away goes
/// (CockroachDB's replica GC asks its meta ranges so).
#[derive(Debug, Default, Clone)]
pub struct Routing {
    /// Every split and merge done, in order.
    pub history: Vec<Change>,
    /// The ranges merged away.
    pub merged: BTreeSet<GroupId>,
}

/// What a node tells its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A client's `seq`-th command answered.
    Answer {
        /// The client.
        client: u64,
        /// Its command.
        seq: u64,
        /// What it returned.
        out: Out,
    },
    /// A client's `seq`-th command refused: its range does not hold the
    /// key (now) — to be asked again where the routing says.
    Moved {
        /// The client.
        client: u64,
        /// Its command.
        seq: u64,
    },
    /// Group's member removed here (merged away, replaced by a
    /// snapshot): the clients waiting on it here ask elsewhere.
    Gone(GroupId),
    /// Entries of a group applied, in order (only with
    /// [`Node::keep_history`], for the simulator's checks).
    Applied(GroupId, Vec<Entry>),
    /// Timestamps for request `id` ([`Node::ask_time`]): `count` of them,
    /// from `first` on.
    Timestamps {
        #[allow(missing_docs)]
        id: u64,
        #[allow(missing_docs)]
        first: Hybrid,
        #[allow(missing_docs)]
        count: u32,
    },
    /// A frame from node `from` refused: stamped by a clock ahead of this
    /// node's by more than the cluster's bound (PLAN.md §M21 T1) — one of
    /// the two clocks is wrong.
    ClockAhead {
        #[allow(missing_docs)]
        from: NodeId,
        /// By how many microseconds.
        by: u64,
    },
    /// This node's clock is off from most others' by more than 80 % of
    /// the cluster's bound (hybrid clocks, PLAN.md §M21 T5): it must stop
    /// — its timestamps could break the read uncertainty interval's
    /// promise (CockroachDB's node stops the same way).  Told once.
    ClockOff {
        /// The median offset of the others' clocks from this one's (µs;
        /// positive: they are ahead).
        offset: i64,
    },
    /// Refused by the driver: its build does not read the cluster's
    /// level (§M29 U5) — it stops, saying why.
    TooOld {
        #[allow(missing_docs)]
        why: String,
    },
}

/// The window over which a node keeps the highest offset each other
/// node's stamps showed (µs).
pub const OFFSET_WINDOW: u64 = 1_000_000;

/// How long a node's clock must look off before it stops (µs): a pause,
/// a burst of late frames, do not stop it.
pub const OFF_FOR: u64 = 3_000_000;

/// What a node counted, since its caller last took it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Counts {
    /// Snapshots taken.
    pub snapshots: u64,
    /// Snapshots installed.
    pub installs: u64,
    /// Log segments rewritten.
    pub rewrites: u64,
    /// Snapshots refused: they met a live range's member.
    pub snapshots_refused: u64,
    /// Members of ranges merged away removed.
    pub subsumed: u64,
    /// Members dropped, the driver finding their node no member.
    pub collected: u64,
    /// Transactional reads served by the lease, off the log (gh #37).
    pub lease_reads: u64,
    /// Transactional writes pushed above a lease read's mark here before
    /// they were proposed.
    pub lease_pushes: u64,
    /// Reads served by a member that does not lead its range, below the
    /// range's closed floor (§M25 G4).
    pub follower_reads: u64,
}

/// What [`Node::lease_txn`] made of a transactional command.
#[derive(Debug)]
pub enum Leased {
    /// Answered by the lease, off the log.
    Answered(crate::mvcc::TxnOut),
    /// To be proposed — as given, or a write's timestamp pushed above the
    /// reads served here.
    Propose(crate::mvcc::TxnOp),
    /// Not taken: a write this node cannot yet push above the reads its
    /// leases may have served (restarted, its marks lost, its clocks'
    /// bound not yet told; or its first copy still in the log) — to be
    /// asked again.
    Later,
}

/// The read marks of the reads a node served by its lease (gh #37:
/// CockroachDB's timestamp cache) — in memory alone: a write it is to
/// propose is pushed above them first; a lease taken over starts above
/// every read another node may have served ([`ReadCache::lease`]).
#[derive(Debug, Default)]
struct ReadCache {
    /// Each key read's mark.
    points: std::collections::HashMap<Vec<u8>, crate::mvcc::Mark>,
    /// Marks folded together when `points` grew past [`READ_MARKS`]: their
    /// highest, every key's.
    folded: crate::mvcc::Mark,
    /// Each range's scans' mark: the whole range's, as its stored floor.
    scans: BTreeMap<GroupId, crate::mvcc::Mark>,
    /// Each range's floor since its lease here began, with the term and
    /// the range's generation it began in.
    leases: BTreeMap<GroupId, (u64, u64, crate::mvcc::Mark)>,
}

/// Keys whose marks a node keeps apart, at most ([`ReadCache`]).
const READ_MARKS: usize = 1 << 16;

impl ReadCache {
    fn mark(&mut self, k: &[u8], ts: crate::time::Hybrid, txn: crate::mvcc::TxnId) {
        if let Some(m) = self.points.get_mut(k) {
            m.raise(ts, txn);
            return;
        }
        if self.points.len() >= READ_MARKS {
            for m in std::mem::take(&mut self.points).into_values() {
                // (Several transactions' marks: by none of them.)
                self.folded.raise(m.ts, 0);
            }
            self.folded.raise(ts, 0);
            return;
        }
        let mut m = crate::mvcc::Mark::default();
        m.raise(ts, txn);
        self.points.insert(k.to_vec(), m);
    }

    /// Where a write at `ts` by `txn` on `k` of range `g` must go, past
    /// every mark here (`lease`: the range's lease floor).
    fn push(
        &self,
        g: GroupId,
        k: &[u8],
        ts: crate::time::Hybrid,
        txn: crate::mvcc::TxnId,
        lease: crate::mvcc::Mark,
    ) -> crate::time::Hybrid {
        let point = self.points.get(k).copied().unwrap_or_default();
        let scan = self.scans.get(&g).copied().unwrap_or_default();
        [point, scan, self.folded, lease]
            .iter()
            .map(|m| m.push(ts, txn))
            .max()
            .unwrap_or(ts)
    }

    /// The highest floor here: every range's lease's and scans'.
    fn highest(&self) -> crate::mvcc::Mark {
        let mut m = crate::mvcc::Mark::default();
        for x in self
            .leases
            .values()
            .map(|l| l.2)
            .chain(self.scans.values().copied())
        {
            m.raise(x.ts, 0);
        }
        m
    }

    /// Range `g`'s lease floor: set when its lease here began in `term`
    /// at `generation` (a split or merge since, a lease taken anew) —
    /// `floor`, above any timestamp a read served by another node's lease
    /// before could have had.
    fn lease(
        &mut self,
        g: GroupId,
        term: u64,
        generation: u64,
        floor: impl FnOnce() -> crate::time::Hybrid,
    ) -> crate::mvcc::Mark {
        match self.leases.get(&g) {
            Some(&(t, gen_, m)) if t == term && gen_ == generation => m,
            _ => {
                let m = crate::mvcc::Mark {
                    ts: floor(),
                    txn: 0,
                };
                self.leases.insert(g, (term, generation, m));
                m
            }
        }
    }
}

/// A group's state machine on a node: its range.
#[derive(Debug, Default)]
pub struct App {
    /// Every entry of the group's log applied, in order — kept only with
    /// [`Node::keep_history`] (a snapshot then holds them all, for the
    /// simulator's checks).
    pub applied: Vec<Entry>,
    /// The last index applied.
    pub index: Index,
    /// The range they make (its keys in the node's store).
    pub range: Option<Range>,
    /// It holds its range's state: else a member created by a message,
    /// waiting for a snapshot (or its range's split).
    pub ready: bool,
    /// Entries committed and handed out, not yet applied.
    pub unapplied: VecDeque<Entry>,
    /// Reads confirmed, waiting for their index to be applied: (index,
    /// the read's context).
    pub reads: Vec<(Index, u64)>,
}

impl App {
    /// Range `range` as of index `index`.
    fn new(range: Range, index: Index) -> Self {
        Self {
            index,
            range: Some(range),
            ready: true,
            ..Self::default()
        }
    }

    /// Its range (it holds one: [`ready`](Self::ready)).
    pub fn range(&self) -> &Range {
        self.range.as_ref().expect("a range held")
    }
}

/// A range's state and the entries applied to it (for the checks) as a
/// snapshot's data (the range first: [`snapshot_desc`] reads it alone).
fn encode_state(image: &Image, entries: &[Entry]) -> Vec<u8> {
    let mut w = Writer::default();
    image.encode(&mut w);
    w.u32(u32::try_from(entries.len()).expect("fewer"));
    for e in entries {
        w.entry(e);
    }
    w.0
}

/// A snapshot's data: the range's state and the entries applied to it.
pub fn decode_state(data: &[u8]) -> (Image, Vec<Entry>) {
    try_decode_state(data).expect("a snapshot admitted decodes")
}

/// [`decode_state`]; `None` where this build cannot read it.
fn try_decode_state(data: &[u8]) -> Option<(Image, Vec<Entry>)> {
    let mut r = Reader::new(data);
    let range = Image::decode(&mut r)?;
    let n = r.u32()?;
    let entries = (0..n).map(|_| r.entry()).collect::<Option<Vec<_>>>()?;
    r.done().then_some((range, entries))
}

/// The keys of the range a snapshot is of — checked whole first: one
/// this build cannot read (a newer release's, or damage) stops the node,
/// not let in and not skipped (PLAN.md §M29 U3).
fn snapshot_desc(g: GroupId, data: &[u8]) -> Fallible<Descriptor> {
    try_decode_state(data)
        .map(|(i, _)| i.range.desc)
        .ok_or_else(|| {
            Fault::Store(nucleus_kv::Error::Storage(
                format!(
                    "range {g}: a snapshot this build (nucleus {}) cannot read — {} bytes; \
                 sent by a newer release's node, or damaged: this node stops, and takes it \
                 under a release that reads it",
                    env!("CARGO_PKG_VERSION"),
                    data.len()
                )
                .into(),
            ))
        })
}

/// Group `g`'s member's setup on a node set up by `cfg`: no voters of
/// its own — every group starts from a snapshot, which names them.
fn group_config(cfg: &Config, g: GroupId) -> Config {
    let mut c = cfg.clone();
    c.seed = cfg.seed.wrapping_mul(7_919).wrapping_add(g);
    c.voters = Vec::new();
    // A range's snapshots made when sent: an old one may predate a merge
    // its member could not then apply.
    c.fresh_snapshots = true;
    c
}

/// Group `g`'s `entries` applied to its range `range` in one
/// transaction of the node's store, the last recorded as applied: what
/// they did.
///
/// Committed unsynced (gh #35): the entries are durable in the Raft log,
/// and a node restarted applies again those after the index its store
/// holds — or installs its log's snapshot, should the store's index be
/// below it ([`Node::open`]).  A batch that splits, freezes or merges a
/// range is synced at once: the groups it starts or ends are persisted in
/// the log's store, which must not run ahead of the ranges', and a merge
/// reads the right range as its freeze left it — a restart applies the
/// groups again one by one, the left one's merge maybe before the right
/// one's freeze (found by the simulator, seed 73).  CockroachDB applies
/// to Pebble unsynced, its Raft log the durable record.
fn apply_entries(
    db: &Engine,
    g: GroupId,
    range: &mut Range,
    entries: &[Entry],
) -> nucleus_kv::Result<Vec<Effect>> {
    let last = entries.last().expect("some").index;
    let effects = db.write_unsynced(|t| {
        let mut effects = Vec::new();
        for e in entries {
            if let Kind::Command(c) = &e.kind {
                effects.push(range.apply(t, c)?);
            }
        }
        crate::range::set_applied(t, g, last)?;
        Ok(effects)
    })?;
    if effects.iter().any(|e| {
        matches!(
            e,
            Effect::Split { .. } | Effect::Frozen | Effect::Merged { .. }
        )
    }) {
        db.sync()?;
    }
    Ok(effects)
}

/// How a node is set up.
#[derive(Debug, Clone)]
pub struct Setup {
    /// Its groups' configuration (its id; the voters the cluster started
    /// with, if it is one of them).
    pub config: Config,
    /// The ranges the cluster started with, created on a node of its
    /// first voters if held nowhere.
    pub initial: Vec<Descriptor>,
    /// A snapshot once this many entries were applied past the last.
    pub compact_every: u64,
    /// Idle groups quiesce.
    pub quiescence: bool,
    /// Every entry applied kept, and carried by snapshots (the
    /// simulator's checks; never in a server).
    pub keep_history: bool,
    /// The records the system range starts with
    /// ([`crate::driver::initial_records`]), on a node of the first
    /// voters.
    pub system_records: Vec<(Vec<u8>, Vec<u8>)>,
    /// How long the driver waits, if this node runs it.
    pub timing: Timing,
    /// Where the node is reached.
    pub address: Vec<u8>,
    /// Where it stands (`region=…,zone=…`).
    pub locality: Vec<u8>,
    /// How its ranges are sized.
    pub shape: Shape,
    /// Its log's syncs taking longer than this on average (µs; `0`:
    /// never) make it slow (PLAN.md §M23 B4).
    pub slow_sync: u64,
    /// Its build — its release, the newest level it reads — and whether
    /// it holds the cluster's level where it is (PLAN.md §M29 U5).
    pub build: crate::driver::NodeBuild,
}

/// Its log's syncs timed (PLAN.md §M23 B4), a window a heartbeat: slow
/// after [`SLOW_WINDOWS`] windows in a row averaging past the limit, well
/// again after [`WELL_WINDOWS`] at half of it or less (or with nothing to
/// sync) — quick to suspect, slow to trust again, as TiKV's slow score.
#[derive(Debug, Default)]
struct Syncs {
    limit: u64,
    sum: u64,
    n: u64,
    bad: u32,
    good: u32,
    slow: bool,
}

/// Windows (heartbeats) past the limit in a row that make a node slow.
const SLOW_WINDOWS: u32 = 3;

/// Windows under half the limit in a row that make it well again.
const WELL_WINDOWS: u32 = 10;

impl Syncs {
    /// The window ended: slow or well, as it says.
    fn window(&mut self) {
        let (sum, n) = (std::mem::take(&mut self.sum), std::mem::take(&mut self.n));
        if self.limit == 0 {
            self.slow = false;
            return;
        }
        let avg = sum.checked_div(n).unwrap_or(0);
        if avg > self.limit {
            self.good = 0;
            self.bad += 1;
            if self.bad >= SLOW_WINDOWS {
                self.slow = true;
            }
        } else if avg <= self.limit / 2 {
            self.bad = 0;
            self.good += 1;
            if self.good >= WELL_WINDOWS {
                self.slow = false;
            }
        } else {
            self.bad = 0;
        }
    }
}

/// How a cluster's ranges are sized (PLAN.md §M23 B3): a range's leader
/// measures its size and load every few heartbeats and reports where to
/// split it, past `sizes.split` or hot; the driver splits it, and merges
/// neighbours each below `sizes.merge` and half the load threshold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shape {
    /// Bytes past which a range splits, below which it merges.
    pub sizes: nucleus_range::Sizes,
    /// Requests a second past which it splits by load.
    pub load: nucleus_range::LoadRules,
    /// Measured every this many heartbeats (each costs a few pages read).
    pub check_every: u64,
    /// The parts of a split for load kept from merges this many ticks.
    pub hold: u64,
}

impl Shape {
    /// A server's: splits past 256 MiB (TiKV's region size) or 2,500
    /// requests a second (CockroachDB's load threshold), measured every
    /// 20 heartbeats (10 s, TiKV's split check); merges below 64 MiB and
    /// half the load; load splits' parts held 5 minutes (30,000 ticks of
    /// 10 ms).
    pub const DEFAULT: Self = Self {
        sizes: nucleus_range::Sizes::DEFAULT,
        load: nucleus_range::LoadRules::DEFAULT,
        check_every: 20,
        hold: 30_000,
    };

    /// Neither splits nor merges of its own.
    pub const OFF: Self = Self {
        sizes: nucleus_range::Sizes {
            split: u64::MAX,
            merge: 0,
            merged: 0,
        },
        load: nucleus_range::LoadRules::OFF,
        check_every: 20,
        hold: 0,
    };

    /// Whether it splits or merges at all.
    fn on(&self) -> bool {
        self.sizes.split < u64::MAX || self.sizes.merge > 0 || self.load.per_second > 0.0
    }

    /// The driver's part.
    fn merging(&self) -> crate::driver::Merging {
        crate::driver::Merging {
            below_bytes: self.sizes.merge,
            below_rate: if self.load.per_second > 0.0 {
                (self.load.per_second / 2.0) as u64
            } else {
                u64::MAX
            },
            hold: self.hold,
        }
    }
}

/// A range's size and load as its leader last measured them: bytes,
/// requests a second, where to split it and whether for load.
#[derive(Debug, Clone, Default)]
struct Measured {
    bytes: u64,
    rate: u64,
    split_at: Option<Vec<u8>>,
    by_load: bool,
}

/// A node: its groups, their ranges and the store they share.
#[derive(Debug)]
pub struct Node {
    groups: MultiNode,
    /// Its groups' state machines.
    pub apps: BTreeMap<GroupId, App>,
    /// Its store: its ranges' keys.
    pub db: Engine,
    cfg: Config,
    compact_every: u64,
    /// Each group's last snapshot's size, bytes (made here since start).
    snapshot_bytes: BTreeMap<GroupId, usize>,
    /// Per group, its last snapshot made here: its index and its range's
    /// generation then.
    snapshot_made: BTreeMap<GroupId, (Index, u64)>,
    /// Each node's clock's offset from this one's (µs; hybrid clocks
    /// only): the highest its frames' stamps showed in a window of
    /// [`OFFSET_WINDOW`], and when the window began (this node's wall).
    offsets: BTreeMap<NodeId, (i64, u64)>,
    /// Since when (its wall) its clock looks off, if it does.
    off_since: Option<u64>,
    /// Its clock found off ([`Event::ClockOff`]).
    clock_off: bool,
    /// Every entry applied kept ([`Setup::keep_history`]).
    pub keep_history: bool,
    /// Reads asked by clients, by context: the client, its command, the
    /// key.
    asked: BTreeMap<u64, (u64, u64, Key)>,
    /// What it has to tell its caller, in order.
    pub events: Vec<Event>,
    /// What it counted.
    pub counts: Counts,
    /// Its events printed (`NUCLEUS_SIM_TRACE`).
    pub trace: bool,
    /// The routing's history, as far as the driver told it.
    routing: Routing,
    /// The driver, while this node leads the system range.
    driver: Option<Driver>,
    /// The term of the last driver here and its commands' last number
    /// (the next one made in that term goes on from it).
    driver_seq: (crate::Term, u64),
    /// How its ranges are sized.
    shape: Shape,
    /// The load of each range it led, counted as it applies.
    loads: BTreeMap<GroupId, nucleus_range::Load>,
    /// Each range it leads as last measured.
    measured: BTreeMap<GroupId, Measured>,
    /// Heartbeats so far.
    heartbeats: u64,
    /// Its log's syncs timed.
    syncs: Syncs,
    /// Its wall clock's first reading and the instant then: the instant
    /// a wall reading stands for (a simulation's clock its own).
    clock0: Option<(u64, std::time::Instant)>,
    /// Where the driver was last heard of.
    driver_hint: Option<NodeId>,
    /// Heartbeats sent since the driver last answered (mod 8).
    unanswered: u8,
    /// The node timestamps were asked of — where the driver was last
    /// heard of — and that did not answer in time (gh #41): asked next
    /// elsewhere — of the system range's leader, or a node that says where
    /// the driver is — unless the driver is heard of elsewhere since.
    driver_silent: Option<NodeId>,
    /// Whose turn it is to be asked for timestamps when the driver is
    /// taken for silent ([`time_at`](Self::time_at)).
    time_turn: usize,
    /// Who is where, as the driver last told it.
    directory: Option<Directory>,
    /// Addresses heard of otherwise: from heartbeats, from hints.
    addresses: BTreeMap<NodeId, Vec<u8>>,
    /// Its ticks since it started.
    ticks: u64,
    /// The tick it last heard from each node.
    heard: BTreeMap<NodeId, u64>,
    /// Members the driver had it drop, at its next turn, with the index
    /// they knew their members as of then.
    to_collect: Vec<(GroupId, Index)>,
    timing: Timing,
    address: Vec<u8>,
    locality: Vec<u8>,
    /// Its cluster's id (0: not yet told).
    cluster: u64,
    /// Refused by the driver: of another cluster, or its id another's.
    pub refused: bool,
    /// Its build, with the fence it persisted (§M29 U5).
    build: crate::driver::NodeBuild,
    /// The cluster's level, as the driver last told it (0: not yet).
    cluster_level: u32,
    /// Refused because its build does not read the cluster's level: why.
    too_old: Option<String>,
    /// A write to its store failed where no fault could be returned (an
    /// ack's addresses): the next round returns it, and the node stops.
    store_fault: Option<nucleus_kv::Error>,
    /// Told by the driver it is gone (decommissioned): it lets every
    /// member go, takes no more messages, sends no more heartbeats.
    left: bool,
    /// Where its cluster's timestamps come from (`None`: not yet told).
    source: Option<Source>,
    /// Its hybrid logical clock: stamps every frame it sends, moves past
    /// every stamp it takes.
    hlc: Hlc,
    /// The marks of the reads served by its leases (gh #37).
    read_cache: ReadCache,
    /// Its wall clock, microseconds since the Unix epoch
    /// ([`Node::set_wall`]).
    wall: u64,
}

impl Node {
    /// The node of `groups` (its log just read) and `db`, as `setup`
    /// says, started from what the two hold — the store first wherever
    /// they change together, so a crash between leaves the store ahead:
    /// - a group the store removed and the log not yet: removed;
    /// - a snapshot the log persisted and the store has not installed:
    ///   installed now;
    /// - a range the store holds and the log does not (a split applied,
    ///   its group's start not yet persisted): started;
    /// - a node the cluster started with: the ranges it started with,
    ///   new if held nowhere;
    /// - every range's entries its log committed past what the store
    ///   applied: applied at once (a node's ranges never go back to
    ///   before a split or a merge they applied).
    pub fn open(groups: MultiNode, db: Engine, setup: &Setup) -> Fallible<Self> {
        let mut n = Self {
            groups,
            apps: BTreeMap::new(),
            db,
            cfg: setup.config.clone(),
            compact_every: setup.compact_every,
            snapshot_bytes: BTreeMap::new(),
            snapshot_made: BTreeMap::new(),
            offsets: BTreeMap::new(),
            off_since: None,
            clock_off: false,
            keep_history: setup.keep_history,
            asked: BTreeMap::new(),
            events: Vec::new(),
            counts: Counts::default(),
            trace: false,
            routing: Routing::default(),
            driver: None,
            driver_seq: (0, 0),
            shape: setup.shape,
            loads: BTreeMap::new(),
            measured: BTreeMap::new(),
            heartbeats: 0,
            syncs: Syncs {
                limit: setup.slow_sync,
                ..Syncs::default()
            },
            clock0: None,
            driver_hint: None,
            unanswered: 0,
            driver_silent: None,
            time_turn: 0,
            directory: None,
            addresses: BTreeMap::new(),
            ticks: 0,
            heard: BTreeMap::new(),
            to_collect: Vec::new(),
            timing: setup.timing,
            address: setup.address.clone(),
            locality: setup.locality.clone(),
            cluster: 0,
            refused: false,
            build: setup.build,
            cluster_level: 0,
            too_old: None,
            store_fault: None,
            left: false,
            source: None,
            hlc: Hlc::new(Source::DEFAULT_MAX_OFFSET),
            read_cache: ReadCache::default(),
            wall: 0,
        };
        n.recover(&setup.initial, &setup.system_records)?;
        n.addresses =
            n.db.read(|t| t.get(&addresses_key()))?
                .and_then(|v| decode_addresses(&v))
                .unwrap_or_default();
        Ok(n)
    }

    fn recover(&mut self, initial: &[Descriptor], records: &[(Vec<u8>, Vec<u8>)]) -> Fallible<()> {
        use crate::range::{create, destroy, is_destroyed, load, stored};
        let states = self.groups.store().groups().clone();
        let mut unstarted = Vec::new();
        for (g, st) in states {
            if self.db.read(|t| is_destroyed(t, g))? {
                self.groups.destroy(g);
                continue;
            }
            let point = st.snapshot.as_ref().map_or((0, 0), |s| (s.index, s.term));
            let held = self.db.read(|t| load(t, g))?;
            let mut app = App::default();
            match (&st.snapshot, held) {
                (Some(snap), Some(h)) if h.applied >= snap.index => {
                    app = App::new(h.range, snap.index);
                    if self.keep_history {
                        app.applied = decode_state(&snap.data).1;
                        app.applied.extend(
                            st.entries
                                .iter()
                                .filter(|e| e.index > snap.index && e.index <= h.applied)
                                .cloned(),
                        );
                    }
                    app.index = h.applied;
                }
                // A snapshot persisted, not yet installed in the store.
                (Some(snap), _) => {
                    let (image, applied) = decode_state(&snap.data);
                    self.db.write(|t| image.install(t, snap.index))?;
                    app = App {
                        applied,
                        ..App::new(image.range, snap.index)
                    };
                }
                // A member made by a message, the range's split applied in
                // the store since: started below, keeping its term and vote.
                (None, Some(_)) => unstarted.push(g),
                (None, None) => {}
            }
            let commit = st.hard.commit.max(app.index);
            let hard = HardState { commit, ..st.hard };
            let applied = if app.ready { commit } else { point.0 };
            let log = Log::restore(point, st.entries, commit, applied);
            self.groups.add(
                g,
                Raft::new(group_config(&self.cfg, g), hard, log, st.snapshot),
            );
            self.apps.insert(g, app);
        }
        for g in self.db.read(stored)? {
            if self.groups.is_tombstoned(g) {
                self.db.write(|t| destroy(t, g))?;
            } else if !self.groups.has(g) && self.groups.forgotten(g).is_some() {
                // Forgotten, the crash before its keys went: they go now
                // (those no other range here holds).
                let desc = self.db.read(|t| load(t, g))?.map(|s| s.range.desc);
                let others = self.db.read(stored)?;
                let mut shared = false;
                for o in others.into_iter().filter(|&o| o != g) {
                    if let (Some(d), Some(od)) = (&desc, self.db.read(|t| load(t, o))?) {
                        shared |= crate::range::overlaps(d, &od.range.desc);
                    }
                }
                self.db.write(|t| crate::range::forget(t, g, shared))?;
            } else if !self.groups.has(g) || unstarted.contains(&g) {
                self.start_range(g)?;
            }
        }
        // A node the cluster started with: the ranges it started with, as a
        // snapshot each at [`INIT_INDEX`] (CockroachDB bootstraps its first
        // ranges so too) — new, if held nowhere.
        if !self.cfg.voters.is_empty() {
            for d in initial {
                let g = d.id;
                // (Not one removed here since: merged away, or forgotten.)
                if !self.groups.has(g)
                    && !self.groups.is_tombstoned(g)
                    && self.groups.forgotten(g).is_none()
                {
                    let range = Range::new(d.clone());
                    let voters = self.cfg.voters.clone();
                    self.db.write(|t| {
                        create(t, &range, &voters, INIT_INDEX)?;
                        if g == SYSTEM {
                            for (k, v) in records {
                                t.put(k, v)?;
                            }
                        }
                        Ok(())
                    })?;
                    self.start_range(g)?;
                }
            }
        }
        // Members made again where they were forgotten, not yet given the
        // range by a snapshot: no vote from them.
        let waiting: Vec<GroupId> = self
            .apps
            .iter()
            .filter(|(g, a)| !a.ready && self.groups.forgotten(**g).is_some())
            .map(|(&g, _)| g)
            .collect();
        for g in waiting {
            if let Some(r) = self.groups.raft_mut(g) {
                r.abstain(true);
            }
        }
        let ids: Vec<GroupId> = self.apps.keys().copied().collect();
        for g in ids {
            // (Merged away by a group applied before.)
            let (Some(r), Some(app)) = (self.groups.raft(g), self.apps.get_mut(&g)) else {
                continue;
            };
            if !app.ready {
                continue;
            }
            let entries = r
                .log()
                .slice(app.index + 1, r.log().applied_index())
                .to_vec();
            let Some(last) = entries.last() else { continue };
            let mut range = app.range().clone();
            let effects = apply_entries(&self.db, g, &mut range, &entries)?;
            app.range = Some(range);
            app.index = last.index;
            if self.keep_history {
                app.applied.extend(entries);
            }
            for effect in effects {
                match effect {
                    Effect::Split { right, .. } => self.start_range(right)?,
                    Effect::Merged { right } => {
                        if !self.groups.is_tombstoned(right) {
                            self.groups.destroy(right);
                        }
                        self.apps.remove(&right);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Group `right`'s member started from its range as the node's store
    /// holds it — a split applied, or the cluster started, wrote it there
    /// — as a snapshot at [`INIT_INDEX`] of the members it started with,
    /// unless it holds the range already (from a snapshot, or from before
    /// a restart) or the group was removed for good.  A member created by
    /// a message before keeps its term and vote.
    fn start_range(&mut self, right: GroupId) -> Fallible<()> {
        if self.groups.is_tombstoned(right) || self.apps.get(&right).is_some_and(|a| a.ready) {
            return Ok(());
        }
        let Some(image) = self.db.read(|t| Image::read(t, right))? else {
            return Ok(());
        };
        let old = self
            .groups
            .raft(right)
            .map_or_else(HardState::default, |r| r.hard_state());
        let snap = Snapshot {
            index: INIT_INDEX,
            term: INIT_TERM,
            membership: Membership::of(&image.voters),
            data: Arc::new(encode_state(&image, &[])),
        };
        let hard = HardState {
            term: old.term.max(INIT_TERM),
            vote: if old.term >= INIT_TERM {
                old.vote
            } else {
                None
            },
            commit: INIT_INDEX,
        };
        let log = Log::restore((INIT_INDEX, INIT_TERM), Vec::new(), INIT_INDEX, INIT_INDEX);
        let mut raft = Raft::new(
            group_config(&self.cfg, right),
            hard,
            log,
            Some(snap.clone()),
        );
        if old.term < INIT_TERM {
            // It never answered a leader of the range: no promise to keep.
            raft.promised_none();
        }
        self.groups.remove(right);
        self.groups.init(right, raft, &snap, hard);
        self.apps.insert(right, App::new(image.range, INIT_INDEX));
        Ok(())
    }

    /// Its id.
    pub fn id(&self) -> NodeId {
        self.groups.id()
    }

    /// Its groups.
    pub fn groups(&self) -> &MultiNode {
        &self.groups
    }

    /// Its member of group `g`.
    pub fn raft(&self, g: GroupId) -> Option<&Raft> {
        self.groups.raft(g)
    }

    /// Its member of group `g`, to drive (a proposal, a read, a change).
    pub fn raft_mut(&mut self, g: GroupId) -> Option<&mut Raft> {
        self.groups.raft_mut(g)
    }

    /// Whether it holds a member of group `g`.
    pub fn has(&self, g: GroupId) -> bool {
        self.groups.has(g)
    }

    /// Whether group `g` was removed here for good.
    pub fn is_tombstoned(&self, g: GroupId) -> bool {
        self.groups.is_tombstoned(g)
    }

    /// Its members.
    pub fn rafts(&self) -> impl Iterator<Item = (GroupId, &Raft)> {
        self.groups.rafts()
    }

    /// Whether group `g` is quiesced here.
    pub fn is_quiet(&self, g: GroupId) -> bool {
        self.groups.is_quiet(g)
    }

    /// Its groups quiesced.
    pub fn quiet_groups(&self) -> usize {
        self.groups.quiet_groups()
    }

    /// Idle groups quiesce (or not, from now).
    pub fn set_quiescence(&mut self, on: bool) {
        self.groups.set_quiescence(on);
    }

    /// A tick of its clock.
    pub fn tick(&mut self) {
        self.ticks += 1;
        self.groups.tick();
    }

    /// `n` ticks of real time its clock did not count (a pause): its
    /// leases' clocks moved by them ([`MultiNode::lease_ticks`]).
    pub fn lease_ticks(&mut self, n: u64) {
        self.groups.lease_ticks(n);
    }

    /// A packet, [admitted](Self::admit), stepped.
    pub fn step(&mut self, p: Packet) {
        if self.left {
            return;
        }
        self.heard.insert(p.from, self.ticks);
        self.groups.step(p);
    }

    /// Whether a round has something to do.
    pub fn has_ready(&self) -> bool {
        self.groups.has_ready()
    }

    /// What the counters say, taken (zero after).
    pub fn take_counts(&mut self) -> Counts {
        std::mem::take(&mut self.counts)
    }

    /// The events since the last call, taken.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// A round persisted: every group's ready written with one sync.
    /// `None`: nothing to do.  An error: nothing of it may be taken as
    /// durable — no packet goes, the node stops.
    pub fn persist(&mut self) -> Fallible<Option<Round>> {
        if let Some(e) = self.store_fault.take() {
            return Err(Fault::Store(e));
        }
        if !self.groups.has_ready() {
            return Ok(None);
        }
        let before = self.groups.store().rewrites();
        let round = self.groups.round();
        self.counts.rewrites += self.groups.store().rewrites() - before;
        Ok(Some(round?))
    }

    /// A round persisted taken in: its snapshots installed in the store —
    /// with the members of ranges merged away each replaces (CockroachDB
    /// subsumes them so, applying a snapshot), as the routing's history
    /// says — its committed entries queued to apply, its confirmed reads
    /// to serve.  The groups removed, whose waiting clients the caller
    /// sends elsewhere.  Its packets are the caller's to send.
    pub fn take(&mut self, round: &Round) -> Fallible<Vec<GroupId>> {
        let led: Vec<GroupId> = round.groups.iter().map(|(g, _)| *g).collect();
        self.note_leases(&led);
        let mut removed = Vec::new();
        for (g, rd) in &round.groups {
            if let Some(s) = &rd.snapshot {
                let (image, applied) = decode_state(&s.data);
                let local: Vec<(GroupId, Descriptor)> = self
                    .apps
                    .iter()
                    .filter(|(o, a)| *o != g && a.ready)
                    .map(|(&o, a)| (o, a.range().desc.clone()))
                    .collect();
                let gone =
                    crate::range::overlap(*g, &image.range.desc, &local, &self.routing.history)
                        .expect("a snapshot let in meets no live range");
                self.db.write(|t| {
                    for &o in &gone {
                        crate::range::destroy(t, o)?;
                    }
                    image.install(t, s.index)
                })?;
                for o in gone {
                    self.groups.destroy(o);
                    self.apps.remove(&o);
                    self.counts.subsumed += 1;
                    removed.push(o);
                }
                let app = self.apps.get_mut(g).expect("an app a group");
                let reads = std::mem::take(&mut app.reads);
                *app = App {
                    applied: if self.keep_history {
                        applied
                    } else {
                        Vec::new()
                    },
                    reads,
                    ..App::new(image.range, s.index)
                };
                self.counts.installs += 1;
                if let Some(r) = self.groups.raft_mut(*g) {
                    r.abstain(false);
                }
            }
            // (Gone: replaced by a snapshot installed this round.)
            let Some(app) = self.apps.get_mut(g) else {
                continue;
            };
            app.unapplied.extend(rd.committed.iter().cloned());
            for r in &rd.reads {
                if *g == SYSTEM && r.ctx & CONFIRM_CTX != 0 {
                    // The driver's leadership confirmed, for timestamps.
                    if let Some(d) = self.driver.as_mut() {
                        d.confirmed(r.ctx & !CONFIRM_CTX);
                    }
                } else {
                    app.reads.push((r.index, r.ctx));
                }
            }
        }
        Ok(removed)
    }

    /// Group `g`'s committed entries applied to the store — up to `most`
    /// — the clients waiting on them answered, its reads due served, a
    /// snapshot taken if it is time.
    pub fn apply(&mut self, g: GroupId, most: usize) -> Fallible<()> {
        // (Removed already: merged away by an entry of this round.)
        let Some(app) = self.apps.get_mut(&g) else {
            return Ok(());
        };
        let take = most.min(app.unapplied.len());
        let entries: Vec<Entry> = app.unapplied.drain(..take).collect();
        if entries.is_empty() {
            return self.serve_reads(g);
        }
        let id = self.groups.id();
        assert!(app.ready, "node {id} applies group {g} without its state");
        let mut range = app.range().clone();
        if self
            .groups
            .raft(g)
            .is_some_and(|r| r.role() == Role::Leader)
        {
            let load = self.loads.entry(g).or_default();
            for e in &entries {
                let Kind::Command(bytes) = &e.kind else {
                    continue;
                };
                if !load.sampling() {
                    load.count_one();
                } else if let Some(c) = crate::kv::Command::decode(bytes)
                    && let Some(&k) = c.op.keys().first()
                {
                    load.note(k, c.op.end());
                }
            }
        }
        let effects = apply_entries(&self.db, g, &mut range, &entries)?;
        app.range = Some(range);
        app.index = entries.last().expect("some").index;
        if self.keep_history {
            app.applied.extend(entries.iter().cloned());
            self.events.push(Event::Applied(g, entries));
        }
        for effect in effects {
            match effect {
                Effect::Answer { client, seq, out } => {
                    self.events.push(Event::Answer { client, seq, out });
                }
                Effect::Moved { client, seq } => self.events.push(Event::Moved { client, seq }),
                Effect::Split { right, .. } => {
                    self.start_range(right)?;
                    // The left range's leader stands for the right one at
                    // once.
                    if self
                        .groups
                        .raft(g)
                        .is_some_and(|r| r.role() == Role::Leader)
                        && let Some(r) = self.groups.raft_mut(right)
                    {
                        r.campaign_now();
                    }
                }
                Effect::Merged { right } => {
                    self.loads.remove(&right);
                    self.measured.remove(&right);
                    if !self.groups.is_tombstoned(right) {
                        self.groups.destroy(right);
                    }
                    self.apps.remove(&right);
                    self.events.push(Event::Gone(right));
                }
                Effect::Frozen | Effect::None => {}
            }
        }
        // (A split or merge: the range's lease floor anew.)
        self.note_leases(&[g]);
        self.serve_reads(g)?;
        self.compact(g, false)
    }

    /// Transaction `txn`'s record beside `anchor`, as applied here (gh
    /// #36: a watch's look — an ended record stays so, a status seen
    /// here was the record's).
    pub fn record(
        &self,
        anchor: &[u8],
        txn: crate::mvcc::TxnId,
    ) -> Fallible<Option<crate::mvcc::Record>> {
        Ok(self.db.read(|t| crate::mvcc::record(t, anchor, txn))?)
    }

    /// A transactional command for group `g`, looked at before it is
    /// proposed (gh #37): a read-only one answered at once by the lease —
    /// this node leading `g`, holding its lease and having applied its
    /// whole log (nothing in flight a read could miss), with hybrid
    /// clocks — its marks kept here, in memory; a write pushed above
    /// those marks and above the lease's floor (a one-phase commit told
    /// it is pushed; an intent's timestamp raised, as its apply would
    /// raise it for a stored mark — unless the log answers it without
    /// writing it, [`raises`](Self::raises)).  Anything else proposed as it is.
    /// The log's apply still pushes writes above the stored marks.
    pub fn lease_txn(&mut self, g: GroupId, op: crate::mvcc::TxnOp) -> Fallible<Leased> {
        use crate::mvcc::TxnOp;
        use crate::time::Hybrid;
        let write = matches!(op, TxnOp::Write { .. } | TxnOp::OnePhase { .. });
        // (Its source or its wall not yet told — restarted: a read goes by
        // the log; a write waits, the floor above what its leases served
        // before not known.)
        let max_offset = match self.source {
            Some(Source::Hlc { max_offset }) if self.wall > 0 => max_offset,
            Some(Source::Oracle) => return Ok(Leased::Propose(op)),
            _ if write => return Ok(Leased::Later),
            _ => return Ok(Leased::Propose(op)),
        };
        // Served here: this node leading `g`, its range applied, holding
        // the keys.  (Else a read goes by the log, whose apply tells the
        // coordinator if the keys moved; a write is pushed above every
        // floor here — its keys may come to `g` before it applies, a
        // merge's or a split's entry ahead of it in the log.)
        let applied = self.apps.get(&g).filter(|a| a.ready).and_then(|app| {
            let range = app.range();
            let past = |end: Option<&[u8]>| match (end, range.desc.end.as_deref()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(e), Some(mine)) => e > mine,
            };
            (!range.frozen
                && op.keys().iter().all(|k| range.serves(k))
                && !op.end().is_some_and(past))
            .then_some(app.index)
        });
        let (served, settled) = match (applied, self.groups.raft_mut(g)) {
            (Some(applied), Some(r)) if r.role() == Role::Leader => (
                true,
                r.lease_read().is_some_and(|at| applied >= at) && applied == r.log().last_index(),
            ),
            _ => (false, false),
        };
        let lease = if served {
            self.note_lease(g, max_offset)
        } else {
            self.read_cache.highest()
        };
        let read = matches!(
            op,
            TxnOp::Read { .. }
                | TxnOp::Reads { .. }
                | TxnOp::Scan { .. }
                | TxnOp::Scans { .. }
                | TxnOp::Refresh { .. }
        );
        if read && !served {
            return Ok(Leased::Propose(op));
        }
        if read {
            // (A read above its wall — a transaction pushed ahead of the
            // clocks — goes by the log: the next lease's floor, set from
            // the walls, would not cover its mark.)
            let at = match &op {
                TxnOp::Read { ts, .. }
                | TxnOp::Reads { ts, .. }
                | TxnOp::Scan { ts, .. }
                | TxnOp::Scans { ts, .. } => *ts,
                TxnOp::Refresh { to, .. } => *to,
                _ => Hybrid::ZERO,
            };
            if !settled || at.micros() >= self.wall {
                return Ok(Leased::Propose(op));
            }
            let mut floor = self.read_cache.scans.get(&g).copied().unwrap_or_default();
            // (Served here: the range is.)
            let gone = self.apps.get(&g).map_or(Hybrid::ZERO, |a| a.range().gone);
            let mut marks = Vec::new();
            let out = self.db.read_mut(|t| {
                crate::mvcc::evaluate_read(t, &mut floor, gone, &op, &mut |k, ts, txn| {
                    marks.push((k.to_vec(), ts, txn));
                })
            })?;
            let Some(out) = out else {
                return Ok(Leased::Propose(op));
            };
            for (k, ts, txn) in marks {
                self.read_cache.mark(&k, ts, txn);
            }
            self.read_cache.scans.insert(g, floor);
            self.counts.lease_reads += 1;
            return Ok(Leased::Answered(out));
        }
        Ok(match op {
            TxnOp::Write { key, mut intent } => {
                let at = self.read_cache.push(g, &key, intent.ts, intent.txn, lease);
                if at > intent.ts {
                    match self.raises(g, served, &key, &intent)? {
                        Some(true) => {
                            intent.ts = at;
                            self.counts.lease_pushes += 1;
                        }
                        Some(false) => {}
                        None => return Ok(Leased::Later),
                    }
                }
                Leased::Propose(TxnOp::Write { key, intent })
            }
            // Proposed even when pushed — not answered here: a copy of the
            // command sent before may be in the log, and may commit (the
            // simulator's clients send a command again, under one
            // number); the log answers both one way.
            TxnOp::OnePhase {
                txn,
                ts,
                writes,
                above,
            } => {
                let at = writes
                    .iter()
                    .map(|(k, _)| self.read_cache.push(g, k, ts, txn, lease))
                    .fold(above, Hybrid::max);
                if at > ts && at > above {
                    self.counts.lease_pushes += 1;
                }
                Leased::Propose(TxnOp::OnePhase {
                    txn,
                    ts,
                    writes,
                    above: at.max(above),
                })
            }
            op => Leased::Propose(op),
        })
    }

    /// Whether the write of `intent` on `key` may be proposed above its
    /// own timestamp: not one the log answers without writing it — a copy
    /// of a write that ran before (a forward given up on and asked
    /// elsewhere, come late), whose intent stands, or whose transaction
    /// ended and left its version there.  Raised, such a copy passed for a
    /// new write: an ended transaction's value came back above those
    /// committed since (gh #90), or an intent its commit counts on moved
    /// (as gh #47).  Exact, for the entry goes right after the log as it
    /// is here: what is applied is looked at, and nothing of the
    /// transaction's on the key may be in between — then `None`, asked
    /// again in a moment; as where the range does not serve the key here
    /// (`served` not) while entries are left to apply.  (Not led here:
    /// refused by the group, whatever its timestamp.)
    fn raises(
        &self,
        g: GroupId,
        served: bool,
        key: &[u8],
        intent: &crate::mvcc::Intent,
    ) -> Fallible<Option<bool>> {
        use crate::kv::{Command, Op};
        use crate::mvcc::TxnOp;
        let (Some(r), Some(app)) = (self.groups.raft(g), self.apps.get(&g)) else {
            return Ok(Some(false));
        };
        if r.role() != Role::Leader {
            return Ok(Some(false));
        }
        let (applied, last) = (app.index, r.log().last_index());
        if !served {
            // (All applied, the log answers that the key moved.)
            return Ok((app.ready && applied >= last).then_some(false));
        }
        // Its own, or the commit that ended it.
        let own = |e: &Entry| {
            let Kind::Command(c) = &e.kind else {
                return false;
            };
            match Command::decode(c).map(|c| c.op) {
                Some(Op::Txn(TxnOp::Write { key: k, intent: i })) => {
                    i.txn == intent.txn && k == key
                }
                Some(Op::Txn(TxnOp::Resolve { key: k, txn, .. })) => txn == intent.txn && k == key,
                Some(Op::Txn(TxnOp::OnePhase { txn, .. })) => txn == intent.txn,
                _ => false,
            }
        };
        if r.log().slice(applied + 1, last).iter().any(own) {
            return Ok(None);
        }
        let gone = app.range().gone;
        let answered = self
            .db
            .read(|t| crate::mvcc::answered(t, key, intent, gone))?;
        Ok(Some(!answered))
    }

    /// Read `op` answered by this node's member of `g`, leading it or not
    /// (PLAN.md §M25 G4): a read at a timestamp at or below the range's
    /// floor as applied here — every write the log applies after the
    /// floor rose lands above it (pushed on every member alike), and every
    /// one before is applied — answered as the leader would: no read mark
    /// needed, none can come below it.  An intent at or below the read's
    /// timestamp is answered as such (the reader resolves it, as from the
    /// leader).  `None`: not one — not a read, its timestamp (or its
    /// uncertainty's limit) above the floor, its keys not here.
    pub fn closed_read(
        &mut self,
        g: GroupId,
        op: &crate::mvcc::TxnOp,
    ) -> Fallible<Option<crate::mvcc::TxnOut>> {
        use crate::mvcc::TxnOp;
        let at = match op {
            TxnOp::Read { ts, limit, .. }
            | TxnOp::Reads { ts, limit, .. }
            | TxnOp::Scan { ts, limit, .. }
            | TxnOp::Scans { ts, limit, .. } => (*ts).max(*limit),
            _ => return Ok(None),
        };
        let Some(app) = self.apps.get(&g).filter(|a| a.ready) else {
            return Ok(None);
        };
        let range = app.range();
        let (floor, gone) = (range.floor, range.gone);
        // (A write by the floor's own transaction may land at its
        // timestamp: below it only, then.)
        let closed = at < floor.ts || (at == floor.ts && floor.txn == 0);
        let past = |end: Option<&[u8]>| match (end, range.desc.end.as_deref()) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(e), Some(mine)) => e > mine,
        };
        if !closed
            || range.frozen
            || !op.keys().iter().all(|k| range.serves(k))
            || op.end().is_some_and(past)
        {
            return Ok(None);
        }
        let mut scratch = floor;
        let out = self.db.read_mut(|t| {
            crate::mvcc::evaluate_read(t, &mut scratch, gone, op, &mut |_, _, _| {})
        })?;
        if out.is_some() {
            self.counts.follower_reads += 1;
        }
        Ok(out)
    }

    /// The micros of the wall clock as last told (0: not yet).
    pub fn wall(&self) -> u64 {
        self.wall
    }

    /// Group `g`'s lease floor here (gh #37), set as its lease began —
    /// this node leading it in a new term, or its range split or merged
    /// since: above every timestamp a read another node's lease served
    /// before could have had.  Such a timestamp's micros are at most some
    /// node's clock then, within `max_offset` of this one's (and the
    /// wall is read at every input: a millisecond more).  The floor is
    /// ahead of the clocks, so a write pushed to it commits ahead of them:
    /// its coordinator waits for its clock to pass it before it answers
    /// (`Txn`'s commit wait).
    fn note_lease(&mut self, g: GroupId, max_offset: u64) -> crate::mvcc::Mark {
        let (Some(r), Some(app)) = (self.groups.raft(g), self.apps.get(&g)) else {
            return crate::mvcc::Mark::default();
        };
        let (term, generation) = (
            r.term(),
            app.range.as_ref().map_or(0, |r| r.desc.generation),
        );
        let top = self.wall.max(self.hlc.last().micros());
        self.read_cache.lease(g, term, generation, || {
            crate::time::Hybrid::at(top.saturating_add(max_offset + 1_000))
        })
    }

    /// Every group this node leads given its lease floor now if its lease
    /// is new — at its election's round, not its first write's (a floor
    /// taken late would push that write far ahead).
    fn note_leases(&mut self, groups: &[GroupId]) {
        let Some(Source::Hlc { max_offset }) = self.source else {
            return;
        };
        // (Restarted, its wall not yet told: set at its first command.)
        if self.wall == 0 {
            return;
        }
        for &g in groups {
            if self
                .groups
                .raft(g)
                .is_some_and(|r| r.role() == Role::Leader)
                && self.apps.get(&g).is_some_and(|a| a.ready)
            {
                self.note_lease(g, max_offset);
            }
        }
    }

    /// A client's read of `key` (its `seq`-th command) asked as context
    /// `ctx`: answered once confirmed and applied (by ReadIndex or the
    /// lease).
    pub fn ask_read(&mut self, ctx: u64, client: u64, seq: u64, key: Key) {
        self.asked.insert(ctx, (client, seq, key));
    }

    /// Read `ctx` of group `g` by the lease, if its member holds one —
    /// served at once if applied.  Whether it held one.
    pub fn lease_read(&mut self, g: GroupId, ctx: u64) -> Fallible<bool> {
        // (Through `raft_mut`: a quiesced group wakes, its lease clock
        // caught up first — else a lease run out looks held.)
        let Some(index) = self.groups.raft_mut(g).and_then(|r| r.lease_read()) else {
            return Ok(false);
        };
        self.apps
            .get_mut(&g)
            .expect("an app a group")
            .reads
            .push((index, ctx));
        self.serve_reads(g)?;
        Ok(true)
    }

    /// Group `g`'s confirmed reads whose index it applied, answered from
    /// its store.
    fn serve_reads(&mut self, g: GroupId) -> Fallible<()> {
        let app = self.apps.get_mut(&g).expect("an app a group");
        let applied = app.index;
        let (due, wait): (Vec<_>, Vec<_>) = app.reads.drain(..).partition(|&(i, _)| i <= applied);
        app.reads = wait;
        for (_, ctx) in due {
            let Some((client, seq, key)) = self.asked.remove(&ctx) else {
                continue;
            };
            if self.apps[&g].range().serves(&key) {
                if let Some(load) = self.loads.get(&g) {
                    load.note(&key, None);
                }
                let out = self.db.read(|t| crate::range::get(t, &key))?;
                self.events.push(Event::Answer { client, seq, out });
            } else {
                self.events.push(Event::Moved { client, seq });
            }
        }
        Ok(())
    }

    /// A snapshot of group `g`'s state machine, if anything was applied
    /// past the last and `now` or enough was: persisted, then the log
    /// compacted.
    pub fn compact(&mut self, g: GroupId, now: bool) -> Fallible<()> {
        let (Some(r), Some(app)) = (self.groups.raft(g), self.apps.get(&g)) else {
            return Ok(());
        };
        let held = r.log().snapshot_point().0;
        let index = app.index;
        let due = if now { 1 } else { self.compact_every };
        if !app.ready || index.saturating_sub(held) < due {
            return Ok(());
        }
        // Not past a member still catching up by entries, while the log
        // is under four times its due: compacted past, it needed a
        // snapshot (gh #51: two members behind, each compaction while
        // they caught up cost them another).  CockroachDB's log
        // truncation spares followers recently active so, within a size.
        if !now
            && r.catching_up_from().is_some_and(|m| m < index)
            && index.saturating_sub(held) < 4 * due
        {
            return Ok(());
        }
        // Not before the log since the last snapshot holds a quarter of
        // that snapshot's bytes: snapshots written stay within four times
        // the log's bytes however large the state grows (by entries
        // alone, a large state written every few entries costs the
        // square of the log — found by §M21's transactions in the
        // simulator).
        if !now {
            let last = self.snapshot_bytes.get(&g).copied().unwrap_or(0);
            let logged: usize = r
                .log()
                .slice(held + 1, index)
                .iter()
                .map(|e| match &e.kind {
                    crate::Kind::Command(c) => c.len() + 16,
                    _ => 16,
                })
                .sum();
            if logged < last / 4 {
                return Ok(());
            }
        }
        // The range as the store holds it now: what was applied.
        let image = self.db.read(|t| Image::read(t, g))?.expect("a range held");
        let snap = r.snapshot(index, Arc::new(encode_state(&image, &app.applied)));
        self.snapshot_bytes.insert(g, snap.data.len());
        self.snapshot_made
            .insert(g, (snap.index, image.range.desc.generation));
        let before = self.groups.store().rewrites();
        let done = self.groups.compact(g, snap);
        self.counts.rewrites += self.groups.store().rewrites() - before;
        done?;
        self.counts.snapshots += 1;
        Ok(())
    }

    /// Group `g`'s members that need a snapshot sent one: the last made
    /// here, if the range neither split nor merged since (its generation
    /// the same), else one made now of the range as it is (an old one may
    /// name keys that moved since, or predate a merge its member could not
    /// then apply).  Made anew for each, two members behind took turns:
    /// each snapshot compacted the log past what the other then held, and
    /// it needed one too — a thousand snapshots a minute, neither caught
    /// up, a decommission waiting on them never ended (gh #51).
    pub fn send_snapshots(&mut self, g: GroupId) -> Fallible<()> {
        if !self.groups.raft(g).is_some_and(|r| r.needs_snapshot()) {
            return Ok(());
        }
        let current = match (
            self.groups.raft(g),
            self.apps.get(&g),
            self.snapshot_made.get(&g),
        ) {
            (Some(r), Some(app), Some(&(at, generation))) => {
                app.ready
                    && r.log().snapshot_point().0 == at
                    && app.range().desc.generation == generation
            }
            _ => false,
        };
        if !current {
            self.compact(g, true)?;
        }
        if let Some(r) = self.groups.raft_mut(g) {
            r.send_snapshots();
        }
        Ok(())
    }

    /// A packet let in: a member made for a group it does not have
    /// (unless removed for good, or merged away — the message dropped, a
    /// member of it removed); a range's snapshot over another range's
    /// member replaces it if that range was merged away, or is dropped if
    /// that range is live ([`crate::range::overlap`]) — the routing says
    /// which (CockroachDB's replica GC queue asks its meta ranges).  A
    /// member removed goes from the store first (its keys, unless a merge
    /// gave them away).
    pub fn admit(&mut self, mut p: Packet) -> Fallible<Packet> {
        if self.left {
            p.msgs.clear();
            return Ok(p);
        }
        let routing = std::mem::take(&mut self.routing);
        let r = self.admit_with(p, &routing);
        self.routing = routing;
        r
    }

    fn admit_with(&mut self, mut p: Packet, routing: &Routing) -> Fallible<Packet> {
        let (merged, history) = (&routing.merged, &routing.history);
        let mut msgs = Vec::with_capacity(p.msgs.len());
        // Snapshots let in from this packet: installed together, so each
        // is checked against the others too.
        let mut admitted: Vec<(GroupId, Descriptor)> = Vec::new();
        let mut removed = Vec::new();
        for (g, m) in p.msgs {
            if merged.contains(&g) {
                // A member of a range merged away: removed — unless the
                // range it merged into has a member here that has yet to
                // apply the merge, which takes its keys in where they are
                // (CockroachDB's replica GC spares it so too).
                let awaited = history.iter().any(|c| {
                    matches!(c, Change::Merge { left, right, generation, .. }
                    if *right == g
                        && self.groups.has(*left)
                        && self.apps.get(left).is_none_or(|a| {
                            !a.ready || a.range().desc.generation < *generation
                        }))
                });
                if !awaited && !self.groups.is_tombstoned(g) {
                    self.db.write(|t| crate::range::destroy(t, g))?;
                    self.groups.destroy(g);
                    self.apps.remove(&g);
                    self.counts.subsumed += 1;
                    removed.push(g);
                }
                continue;
            }
            if !self.groups.has(g) {
                if self.groups.is_tombstoned(g) {
                    continue;
                }
                // (Forgotten here before: its term and vote kept, and no
                // vote given until a snapshot gives it the range again.)
                let forgotten = self.groups.forgotten(g);
                let mut raft = Raft::new(
                    group_config(&self.cfg, g),
                    forgotten.unwrap_or_default(),
                    Log::restore((0, 0), Vec::new(), 0, 0),
                    None,
                );
                raft.abstain(forgotten.is_some());
                // New: it answered no leader of the group.
                raft.promised_none();
                self.groups.add(g, raft);
                self.apps.insert(g, App::default());
            }
            if let Body::Snapshot { snapshot } = &m.body {
                let desc = snapshot_desc(g, &snapshot.data)?;
                let local: Vec<(GroupId, Descriptor)> = self
                    .apps
                    .iter()
                    .filter(|(o, a)| **o != g && a.ready)
                    .map(|(&o, a)| (o, a.range().desc.clone()))
                    .chain(admitted.iter().filter(|(o, _)| *o != g).cloned())
                    .collect();
                // (The members it replaces go when it is installed, if it
                // is: its member may hold what it carries already.)
                match crate::range::overlap(g, &desc, &local, history) {
                    Some(_) => admitted.push((g, desc)),
                    None => {
                        if self.trace {
                            eprintln!(
                                "          n{} g{g} snapshot {desc:?} refused: {local:?}",
                                self.groups.id()
                            );
                        }
                        self.counts.snapshots_refused += 1;
                        continue;
                    }
                }
            }
            msgs.push((g, m));
        }
        p.msgs = msgs;
        self.events.extend(removed.into_iter().map(Event::Gone));
        Ok(p)
    }

    /// Where it stands, from now (told the driver by its heartbeats; a
    /// node's locality is kept as it first registered).
    pub fn set_locality(&mut self, locality: &[u8]) {
        self.locality = locality.to_vec();
    }

    /// Node `n`'s address refused a connection ([`MultiNode::refused`]).
    pub fn refused(&mut self, n: NodeId) {
        self.groups.refused(n);
    }

    /// The nodes it has heard from since it started, each with the ticks
    /// since it last did.
    pub fn silent(&self) -> Vec<(NodeId, u64)> {
        self.heard
            .iter()
            .filter(|&(&n, _)| n != self.id())
            .map(|(&n, &at)| (n, self.ticks - at))
            .collect()
    }

    /// Its cluster's id (0: not yet told).
    pub fn cluster(&self) -> u64 {
        self.cluster
    }

    /// Who is where, as the driver last told it.
    pub fn directory(&self) -> Option<&Directory> {
        self.directory.as_ref()
    }

    /// Node `n`'s address, as the directory says or as heard otherwise.
    pub fn address_of(&self, n: NodeId) -> Option<Vec<u8>> {
        if n == self.id() {
            return Some(self.address.clone());
        }
        self.directory
            .as_ref()
            .and_then(|d| d.address(n))
            .map(<[u8]>::to_vec)
            .or_else(|| self.addresses.get(&n).cloned())
    }

    /// Where the driver may be: its node, if known.
    pub fn driver_hint(&self) -> Option<NodeId> {
        self.driver_hint
    }

    /// The routing's history, as far as the driver told it.
    pub fn routing(&self) -> &Routing {
        &self.routing
    }

    /// The driver, if this node runs it.
    pub fn driver(&self) -> Option<&Driver> {
        self.driver.as_ref()
    }

    /// The driver, to ask a change of.
    pub fn driver_mut(&mut self) -> Option<&mut Driver> {
        self.driver.as_mut()
    }

    /// Where its heartbeat goes: where the driver was last heard of,
    /// else the system range's leader as its member knows; after a few
    /// heartbeats unanswered, the leader only, then nowhere it knows (its
    /// member may be one removed, its leader long gone).
    fn driver_at(&self) -> Option<NodeId> {
        let leader = self.groups.raft(SYSTEM).and_then(Raft::leader);
        match self.unanswered {
            0..=2 => self.driver_hint.or(leader),
            3..=4 => leader,
            _ => None,
        }
        // (Itself, no longer: it does not know.)
        .filter(|&n| n != self.id())
    }

    /// Timestamps asked of the driver not answered in time (gh #41): the
    /// driver taken for silent — paused, cut off, its node killed — so
    /// the next ask goes elsewhere ([`time_at`](Self::time_at)) rather
    /// than waiting out the heartbeats that would show it (three, 1.5 s
    /// on a server).  Only if one of the unanswered was sent to it
    /// (`asked`: where they were): a driver just heard of, not asked yet,
    /// is asked next, not passed over (found by Jepsen's kills: each time
    /// a heartbeat found the driver, the requests out — sent before that —
    /// had it taken for silent, and no login got its timestamp).  (Its own
    /// driver is asked here, as ever.)
    pub fn time_unanswered(&mut self, asked: &[NodeId]) {
        if self.driver.is_none() && self.driver_silent.is_none() {
            self.driver_silent = self.driver_at().filter(|d| asked.contains(d));
        }
    }

    /// Where timestamps are asked: [`driver_at`](Self::driver_at); the
    /// driver taken for silent, the driver heard of since if another
    /// (gh #41: the new one was passed over, as the hint had moved to
    /// it, and the old one asked on — cut off from what comes in, it
    /// never answered), else the system range's leader if another, else
    /// another node it knows — which answers where the driver is (its
    /// answer, [`Control::NotDriver`], ends the silence: asked there
    /// next, even the same).  No driver known at all: the others in turn
    /// too, not the next heartbeat waited for.
    fn time_at(&mut self) -> Option<NodeId> {
        let silent = self.driver_silent;
        if let Some(d) = self.driver_at()
            && Some(d) != silent
        {
            return Some(d);
        }
        let me = self.id();
        if let Some(l) = self.groups.raft(SYSTEM).and_then(Raft::leader)
            && l != me
            && Some(l) != silent
        {
            return Some(l);
        }
        // Every other node heard lately in turn, the one taken for silent
        // among them: it may be the driver still, slow to answer as it
        // starts (gh #41: passed over for good, the asks went to a node
        // cut off instead).  A node not heard (killed, paused) is not
        // asked while another is.
        let heard = |n: NodeId| {
            self.heard
                .get(&n)
                .is_some_and(|&at| self.ticks - at < crate::host::SILENT_TICKS)
        };
        let mut others: Vec<NodeId> = self
            .addresses
            .keys()
            .copied()
            .filter(|&n| n != me && heard(n))
            .collect();
        if others.is_empty() {
            others = self
                .addresses
                .keys()
                .copied()
                .filter(|&n| n != me)
                .collect();
        }
        if others.is_empty() {
            return self.driver_at();
        }
        self.time_turn = self.time_turn.wrapping_add(1);
        Some(others[self.time_turn % others.len()])
    }

    /// Its heartbeat to the driver ([`Heartbeat`]): alive, the ranges it
    /// leads, its members frozen.  `None` for the driver's own node (taken
    /// in at once); the destination `None` if it knows no driver (the
    /// caller sends it to a node it knows).
    pub fn heartbeat(&mut self) -> Option<(Option<NodeId>, Control)> {
        self.heartbeats += 1;
        self.syncs.window();
        if self.shape.on()
            && self
                .heartbeats
                .is_multiple_of(self.shape.check_every.max(1))
        {
            let leading: Vec<(GroupId, Descriptor)> = self
                .groups
                .rafts()
                .filter(|(_, r)| r.role() == Role::Leader)
                .filter_map(|(g, _)| {
                    let app = self.apps.get(&g).filter(|a| a.ready)?;
                    Some((g, app.range().desc.clone()))
                })
                .collect();
            self.measured
                .retain(|g, _| leading.iter().any(|(l, _)| l == g));
            for (g, d) in leading {
                // (Unmeasured this time, if the store would not say.)
                if let Ok(m) = self.measure_range(g, &d) {
                    self.measured.insert(g, m);
                }
            }
        }
        let mut led = Vec::new();
        let mut frozen = Vec::new();
        for (g, r) in self.groups.rafts() {
            let Some(app) = self.apps.get(&g).filter(|a| a.ready) else {
                continue;
            };
            let range = app.range();
            if range.frozen {
                frozen.push((g, range.desc.generation));
            }
            if r.role() == Role::Leader {
                let m = r.membership();
                led.push(Report {
                    range: g,
                    term: r.term(),
                    desc: range.desc.clone(),
                    frozen: range.frozen,
                    voters: m.voters.clone(),
                    learners: m.learners.clone(),
                    changing: !m.outgoing.is_empty() || !r.membership_committed(),
                    caught_up: m
                        .learners
                        .iter()
                        .copied()
                        .filter(|&l| r.caught_up(l))
                        .collect(),
                    members_at: r.membership_index(),
                    bytes: self.measured.get(&g).map_or(0, |m| m.bytes),
                    rate: self.measured.get(&g).map_or(0, |m| m.rate),
                    split_at: self.measured.get(&g).and_then(|m| m.split_at.clone()),
                    by_load: self.measured.get(&g).is_some_and(|m| m.by_load),
                });
            }
        }
        self.unanswered = (self.unanswered + 1) % 8;
        let hb = Heartbeat {
            node: self.id(),
            cluster: self.cluster,
            address: self.address.clone(),
            locality: self.locality.clone(),
            history_len: self.routing.history.len() as u64,
            led,
            frozen,
            directory: self.directory.as_ref().map_or(0, |d| d.version),
            silent: self.silent(),
            orphans: self
                .groups
                .rafts()
                .filter(|(_, r)| self.orphaned(r))
                .map(|(g, r)| (g, r.membership_index()))
                .collect(),
            slow: self.syncs.slow,
            build: self.build,
        };
        if let Some(d) = self.driver.as_mut() {
            let ack = d.heartbeat(hb);
            let id = self.id();
            self.take_ack(id, ack);
            return None;
        }
        Some((self.driver_at(), Control::Heartbeat(hb)))
    }

    /// Whether a member is perhaps no member any more: it heard no leader
    /// for two election timeouts.  (One that hears a leader is that
    /// leader's follower, which keeps what it acknowledged; one that does
    /// not acknowledged nothing in its term, or its leader is gone.)
    fn orphaned(&self, r: &Raft) -> bool {
        r.role() != Role::Leader && r.since_leader() >= 2 * self.cfg.election_ticks
    }

    /// Members the driver had it drop, dropped — unless one leads now, or
    /// is gone already: its state and its keys (those no other range here
    /// holds), its id not refused (the node may be a member again).
    fn collect(&mut self) -> Fallible<()> {
        for (g, at) in std::mem::take(&mut self.to_collect) {
            let Some(r) = self.groups.raft(g) else {
                continue;
            };
            // (Made a member since, perhaps: it learned of newer members,
            // or hears a leader again.)
            if !self.orphaned(r) || r.membership_index() > at {
                continue;
            }
            self.let_go(g)?;
        }
        if self.left {
            let all: Vec<GroupId> = self.groups.rafts().map(|(g, _)| g).collect();
            for g in all {
                self.let_go(g)?;
            }
        }
        Ok(())
    }

    /// Whether it was told it is gone (decommissioned) — and holds no
    /// member any more.
    pub fn left(&self) -> bool {
        self.left && self.groups.rafts().next().is_none()
    }

    /// Its member of `g` forgotten (not refused: it may be a member
    /// again).
    fn let_go(&mut self, g: GroupId) -> Fallible<()> {
        let desc = self
            .apps
            .get(&g)
            .filter(|a| a.ready)
            .map(|a| a.range().desc.clone());
        let shared = desc.as_ref().is_some_and(|d| {
            self.apps
                .iter()
                .any(|(&o, a)| o != g && a.ready && crate::range::overlaps(&a.range().desc, d))
        });
        // The log's record first, durable: a crash before the keys
        // go leaves keys open finishes forgetting; the other way round,
        // the log's snapshot would bring the range back.
        self.groups.forget(g);
        self.groups.store().sync().map_err(Fault::Log)?;
        self.db.write(|t| crate::range::forget(t, g, shared))?;
        self.apps.remove(&g);
        self.counts.collected += 1;
        self.events.push(Event::Gone(g));
        Ok(())
    }

    /// Group `g`'s index applied here, and client `client`'s session with
    /// its range — its last command applied and what it returned — when
    /// the group's range is here (the host's look at a command it
    /// proposed and was not answered for, gh #51: applied past it, the
    /// command is in the session if it was taken in — by a snapshot, say
    /// — and else was not, and will not be).
    pub fn applied_session(
        &self,
        g: GroupId,
        client: u64,
    ) -> Fallible<Option<(Index, Option<(u64, crate::kv::Out)>)>> {
        let Some(app) = self.apps.get(&g).filter(|a| a.ready) else {
            return Ok(None);
        };
        let index = app.index;
        let session = self.db.read(|t| crate::range::session(t, g, client))?;
        Ok(Some((index, session)))
    }

    /// Group `g`'s index applied here (`None`: no range of it here).
    pub fn applied_index(&self, g: GroupId) -> Option<Index> {
        self.apps.get(&g).filter(|a| a.ready).map(|a| a.index)
    }

    /// The driver's answer taken in: the history it did not hold.
    fn take_ack(&mut self, from: NodeId, ack: Ack) {
        self.driver_hint = Some(from);
        self.unanswered = 0;
        self.driver_silent = None;
        if ack.refused && self.build.reads < ack.level {
            // Too old for the cluster (§M29 U5): it stops, saying why.
            if self.too_old.is_none() {
                let why = format!(
                    "this node's build (nucleus {}) reads levels up to {}; the cluster is at \
                     level {}: run its release, or a later one",
                    nucleus_storage::compat::unpack(self.build.release),
                    self.build.reads,
                    ack.level
                );
                self.too_old = Some(why.clone());
                self.events.push(Event::TooOld { why });
            }
            self.refused = true;
            return;
        }
        if ack.refused {
            self.refused = true;
            // No range holds it, none will (it is never placed again):
            // what it holds is no one's, and taking messages it would
            // make members again.
            self.left |= ack.gone;
            return;
        }
        self.cluster = ack.cluster;
        self.source = Some(ack.source);
        self.cluster_level = ack.level;
        // The fence heard, said in its heartbeats (§M29 U5).  Kept in
        // memory alone: the cluster's level and fence are the system
        // range's, and a node restarted hears the fence again at its next
        // ack — a raise waits a heartbeat for it, no more.  (Written to
        // its store, a write failed there poisons the store unseen until
        // the node's next round: found by the simulator.)
        self.build.knows = self.build.knows.max(ack.fence);
        if let Source::Hlc { max_offset } = ack.source {
            self.hlc.set_max_offset(max_offset);
        }
        self.to_collect.extend(ack.collect);
        if let Some(d) = ack.directory {
            // The nodes' addresses kept, for a restart: until the driver
            // answers it again — seconds — a node knows a range's leader
            // by its votes but not where it is, and every call it is
            // asked waits (gh #51: a call held so 2.5 s ran after its
            // caller had given up).
            let known: BTreeMap<NodeId, Vec<u8>> = d
                .nodes
                .iter()
                .filter(|(_, r)| !r.address.is_empty())
                .map(|(n, r)| (*n, r.address.clone()))
                .collect();
            if known.iter().any(|(n, a)| self.addresses.get(n) != Some(a)) {
                self.addresses.extend(known);
                let v = encode_addresses(&self.addresses);
                // (A hint only — but a write failed leaves the store
                // refusing everything after: the node stops at its next
                // round, not at whatever of its store it touches next,
                // maybe long after — found by the simulator, §M29 U5.)
                if let Err(e) = self.db.write_unsynced(|t| t.put(&addresses_key(), &v)) {
                    self.store_fault = Some(e);
                }
            }
            self.directory = Some(d);
        }
        let held = self.routing.history.len() as u64;
        if ack.history_from <= held {
            let skip = (held - ack.history_from) as usize;
            for c in ack.history.into_iter().skip(skip) {
                if let Change::Merge { right, .. } = &c {
                    self.routing.merged.insert(*right);
                }
                self.routing.history.push(c);
            }
        }
    }

    /// Its wall clock now, microseconds since the Unix epoch: set by the
    /// caller before each turn (the node keeps no clock).
    pub fn set_wall(&mut self, micros: u64) {
        self.wall = micros;
        self.clock0
            .get_or_insert((micros, std::time::Instant::now()));
    }

    /// A round's write and sync took `micros` (its caller timed it).
    pub fn note_sync(&mut self, micros: u64) {
        self.syncs.sum = self.syncs.sum.saturating_add(micros);
        self.syncs.n += 1;
    }

    /// Whether its syncs are slow lately (PLAN.md §M23 B4).
    pub fn is_slow(&self) -> bool {
        self.syncs.slow
    }

    /// Its syncs slow past `micros` on average from now (`0`: never).
    pub fn set_slow_sync(&mut self, micros: u64) {
        self.syncs.limit = micros;
    }

    /// Its ranges sized so from now.
    pub fn set_shape(&mut self, shape: Shape) {
        self.shape = shape;
        if let Some(d) = self.driver.as_mut() {
            d.set_merging(shape.merging());
        }
    }

    /// The instant its wall clock's reading stands for.
    fn instant(&mut self) -> std::time::Instant {
        let wall = self.wall;
        let (w0, i0) = *self.clock0.get_or_insert((wall, std::time::Instant::now()));
        i0 + std::time::Duration::from_micros(wall.saturating_sub(w0))
    }

    /// Range `g`'s size and load measured, with where to split it, if
    /// anywhere (PLAN.md §M23 B3): past its size, about its middle by
    /// bytes (the store's estimate, its versions' keys first); hot, where
    /// its load's sample says (the middle cut, if several).
    fn measure_range(&mut self, g: GroupId, desc: &Descriptor) -> Fallible<Measured> {
        let now = self.instant();
        let shape = self.shape;
        let load = self.loads.entry(g).or_default();
        let verdict = load.pass(now, &shape.load, &desc.start);
        let rate = load.rate() as u64;
        let end = desc.end.as_deref();
        let inside = |k: &Vec<u8>| *k > desc.start && end.is_none_or(|e| k.as_slice() < e);
        let (bytes, by_size) = self.db.read(|t| {
            let (s, e) = crate::mvcc::span(&desc.start, end);
            let versions = t.approx_bytes(&s, Some(&e))?.unwrap_or(0);
            let bytes = versions + t.approx_bytes(&desc.start, end)?.unwrap_or(0);
            if bytes <= shape.sizes.split {
                return Ok((bytes, None));
            }
            let mut at = t
                .split_points_fine(&s, Some(&e), 2)?
                .first()
                .and_then(|k| crate::mvcc::key_of(k))
                .filter(inside);
            if at.is_none() {
                at = t
                    .split_points_fine(&desc.start, end, 2)?
                    .into_iter()
                    .find(&inside);
            }
            Ok((bytes, at))
        })?;
        let (split_at, by_load) = match (by_size, verdict) {
            (Some(at), _) => (Some(at), false),
            (None, nucleus_range::Verdict::Split(cuts)) => {
                (cuts.get(cuts.len() / 2).cloned().filter(inside), true)
            }
            (None, _) => (None, false),
        };
        Ok(Measured {
            bytes,
            rate,
            split_at,
            by_load,
        })
    }

    /// Where its cluster's timestamps come from, once the driver told it.
    pub fn source(&self) -> Option<Source> {
        self.source
    }

    /// Its hybrid logical clock.
    pub fn hlc(&self) -> &Hlc {
        &self.hlc
    }

    /// A stamp for a frame it sends now ([`crate::wire::Frame::encode_at`]).
    pub fn stamp(&mut self) -> u64 {
        self.hlc.now(self.wall).raw()
    }

    /// A frame from node `from` stamped `stamp` arrived: its clock moved
    /// past it.  `false`: refused — the clock that stamped it is ahead of
    /// this node's by more than the cluster's bound ([`Event::ClockAhead`]);
    /// the frame is to be dropped.  (Only when the cluster's timestamps are
    /// hybrid: else a clock far ahead is not followed, and nothing refused.)
    pub fn observe(&mut self, from: NodeId, stamp: u64) -> bool {
        if stamp == 0 {
            return true;
        }
        if let Some(Source::Hlc { max_offset }) = self.source {
            self.measure(from, Hybrid::from_raw(stamp), max_offset);
        }
        match self.hlc.update(Hybrid::from_raw(stamp), self.wall) {
            Ok(_) => true,
            Err(e) if matches!(self.source, Some(Source::Hlc { .. })) => {
                self.events.push(Event::ClockAhead { from, by: e.by });
                false
            }
            Err(_) => true,
        }
    }

    /// Node `from`'s clock as its frame's stamp shows it.  A stamp is
    /// its sender's hybrid clock — never behind its wall clock — less the
    /// frame's delay, so the highest offset of a window is the truest.
    /// Most others off from this one's by more than 80 % of the bound,
    /// all the while for [`OFF_FOR`] — this one is the odd one —
    /// [`Event::ClockOff`] (CockroachDB's rule, measured here from the
    /// frames' stamps rather than pings).
    fn measure(&mut self, from: NodeId, stamp: Hybrid, max_offset: u64) {
        if from == self.id() || self.clock_off {
            return;
        }
        let wall = self.wall;
        let off = stamp.micros() as i64 - wall as i64;
        let e = self.offsets.entry(from).or_insert((off, wall));
        if wall.saturating_sub(e.1) > OFFSET_WINDOW {
            *e = (off, wall);
        } else {
            e.0 = e.0.max(off);
        }
        let bound = (max_offset as i64) * 4 / 5;
        let n = self.offsets.len();
        let ahead = self.offsets.values().filter(|o| o.0 > bound).count();
        let behind = self.offsets.values().filter(|o| o.0 < -bound).count();
        // Two others at least: with one, which clock is wrong is not
        // known (the receivers' refusal still cuts a clock ahead off).
        if n < 2 || (2 * ahead <= n && 2 * behind <= n) {
            self.off_since = None;
            return;
        }
        let since = *self.off_since.get_or_insert(wall);
        if wall.saturating_sub(since) >= OFF_FOR {
            let mut v: Vec<i64> = self.offsets.values().map(|o| o.0).collect();
            v.sort_unstable();
            self.clock_off = true;
            self.events.push(Event::ClockOff { offset: v[n / 2] });
        }
    }

    /// Whether its clock was found off ([`Event::ClockOff`]).
    pub fn clock_off(&self) -> bool {
        self.clock_off
    }

    /// Its ranges' leaderships handed to other voters, before it stops
    /// (PLAN.md §M29 U5: a node stopped for an upgrade leaves no range
    /// without a leader for an election timeout — CockroachDB drains a
    /// node so): each to a voter that keeps up, else to any other.  How
    /// many it still leads (asked again until none, or the caller's
    /// time is up).
    pub fn lead_away(&mut self) -> usize {
        let me = self.id();
        let led: Vec<GroupId> = self
            .groups
            .rafts()
            .filter(|(_, r)| r.role() == Role::Leader)
            .map(|(g, _)| g)
            .collect();
        for &g in &led {
            if let Some(r) = self.groups.raft_mut(g)
                && r.transferring_to().is_none()
            {
                let others: Vec<NodeId> = r
                    .membership()
                    .voters
                    .iter()
                    .copied()
                    .filter(|&v| v != me)
                    .collect();
                if let Some(to) = others
                    .iter()
                    .copied()
                    .find(|&v| r.caught_up(v))
                    .or_else(|| others.first().copied())
                {
                    let _ = r.transfer_leadership(to);
                }
            }
        }
        led.len()
    }

    /// Why it was refused as too old for the cluster ([`Event::TooOld`]).
    pub fn too_old(&self) -> Option<&str> {
        self.too_old.as_deref()
    }

    /// The cluster's level as the driver last told it (0: not yet) —
    /// what a gate's writer checks (§M29 U5).
    pub fn cluster_level(&self) -> u32 {
        self.cluster_level
    }

    /// Whether an upgrade is under way, as this node knows (§M29 U5): its
    /// directory's nodes (not gone) run different releases, or the level
    /// is being raised.  Schema changes wait meanwhile.
    pub fn mixed(&self) -> bool {
        let mut releases = self.directory.iter().flat_map(|d| {
            d.nodes
                .iter()
                .filter(|(_, r)| r.state != crate::driver::NodeState::Gone)
                .map(|(_, r)| r.build.release)
                // (0: not said yet.)
                .filter(|&r| r != 0)
        });
        let first = releases.next();
        releases.any(|r| Some(r) != first) || self.build.knows > self.cluster_level.max(1)
    }

    /// The driver's view, if this node runs it: the cluster's level and
    /// fence, and whether its nodes run mixed releases.
    pub fn driver_level(&self) -> Option<(u32, u32, bool)> {
        self.driver.as_ref().map(|d| {
            let (l, f) = d.level();
            (l, f, d.mixed())
        })
    }

    /// `count` timestamps (at least one) asked, for request `id`; they
    /// come as [`Event::Timestamps`].  Hybrid: from its own clock, at
    /// once.  From the oracle: the request to send (to the driver, or —
    /// `None` — to a node the caller knows), unless this node runs it;
    /// asked again if no answer comes.  Nothing while it does not know
    /// where they come from.
    pub fn ask_time(&mut self, id: u64, count: u32) -> Option<(Option<NodeId>, Control)> {
        match self.source? {
            Source::Hlc { .. } => {
                let first = self.hlc.take(u64::from(count), self.wall);
                self.events.push(Event::Timestamps {
                    id,
                    first,
                    count: count.max(1),
                });
                None
            }
            Source::Oracle => {
                if self.driver.is_some() {
                    let me = self.id();
                    for (_, c) in self.control(me, Control::Time { id, count }) {
                        self.control(me, c);
                    }
                    return None;
                }
                Some((self.time_at(), Control::Time { id, count }))
            }
        }
    }

    /// The driver told its node's wall clock and whether its node holds
    /// the system range's lease — looked at only when it has timestamps to
    /// hand out (`asked`: a request just came), so an idle system range
    /// stays quiet.
    fn clock_driver(&mut self, asked: bool) {
        let Some(d) = self.driver.as_ref() else {
            return;
        };
        let leased = (asked || d.time_waiting())
            // (Through `raft_mut`: a quiesced group's lease clock caught
            // up.)
            && self
                .groups
                .raft_mut(SYSTEM)
                .and_then(|r| r.lease_read())
                .is_some();
        let wall = self.wall;
        if let Some(d) = self.driver.as_mut() {
            d.clock(wall, leased);
        }
    }

    /// A control message from node `from` taken in: what to send back.
    /// (An admin command proposed here wants a round after.)
    pub fn control(&mut self, from: NodeId, msg: Control) -> Vec<(NodeId, Control)> {
        if from != 0 {
            self.heard.insert(from, self.ticks);
        }
        match msg {
            Control::Heartbeat(hb) => {
                self.addresses.insert(hb.node, hb.address.clone());
                match self.driver.as_mut() {
                    Some(d) => vec![(from, Control::Ack(d.heartbeat(hb)))],
                    None => {
                        let hint = self.groups.raft(SYSTEM).and_then(Raft::leader);
                        let hint = hint.map(|h| (h, self.address_of(h).unwrap_or_default()));
                        vec![(from, Control::NotDriver { hint })]
                    }
                }
            }
            Control::Ack(ack) => {
                self.take_ack(from, ack);
                Vec::new()
            }
            Control::Admin { range, command } => {
                if let Some(r) = self.groups.raft_mut(range)
                    && r.role() == Role::Leader
                {
                    // (Refused or lost: the driver sends it again.)
                    let _ = r.propose(command);
                }
                Vec::new()
            }
            Control::Lead { range, to } => {
                if let Some(r) = self.groups.raft_mut(range)
                    && r.role() == Role::Leader
                    && r.transferring_to().is_none()
                {
                    // (Refused or not done: the driver asks again.)
                    let _ = r.transfer_leadership(to);
                }
                Vec::new()
            }
            Control::Membership {
                range,
                from,
                voters,
                learners,
            } => {
                if let Some(r) = self.groups.raft_mut(range)
                    && r.role() == Role::Leader
                    && r.membership_committed()
                {
                    let m = r.membership();
                    // (For the members it was decided on, or stale.)
                    if m.outgoing.is_empty() && (&m.voters, &m.learners) == (&from.0, &from.1) {
                        let _ = r.change_membership(&voters, &learners);
                    }
                }
                Vec::new()
            }
            Control::Time { id, count } => {
                self.clock_driver(true);
                match self.driver.as_mut() {
                    Some(d) => d
                        .time(from, id, count)
                        .map(|c| (from, c))
                        .into_iter()
                        .collect(),
                    None => {
                        let hint = self.groups.raft(SYSTEM).and_then(Raft::leader);
                        let hint = hint.map(|h| (h, self.address_of(h).unwrap_or_default()));
                        vec![(from, Control::NotDriver { hint })]
                    }
                }
            }
            Control::Timestamps { id, first, count } => {
                // (The driver, answering.)
                self.driver_hint = Some(from);
                self.unanswered = 0;
                self.driver_silent = None;
                self.events.push(Event::Timestamps { id, first, count });
                Vec::new()
            }
            Control::NotDriver { hint } => {
                if let Some((h, address)) = &hint
                    && !address.is_empty()
                {
                    self.addresses.insert(*h, address.clone());
                }
                match hint {
                    Some((h, _)) => {
                        self.driver_hint = Some(h);
                        self.driver_silent = None;
                    }
                    // It is not the driver and knows none (a node without
                    // a member of the system range): that says something
                    // of itself only — what another told stands.
                    None => {
                        if self.driver_hint == Some(from) {
                            self.driver_hint = None;
                        }
                        if self.driver_silent == Some(from) {
                            self.driver_silent = None;
                        }
                    }
                }
                Vec::new()
            }
        }
    }

    /// The driver's turn, at a tick: started once this node leads the
    /// system range and applied every entry of its term so far, stopped
    /// once it does not; its writes proposed here.  What to send.  (Its
    /// writes want a round after.)
    pub fn drive(&mut self) -> Fallible<Vec<(NodeId, Control)>> {
        self.collect()?;
        let lead = self
            .groups
            .raft(SYSTEM)
            .filter(|r| r.role() == Role::Leader)
            .map(|r| {
                let commit = r.log().commit_index();
                (r.term(), commit, r.log().term(commit) == Some(r.term()))
            });
        let Some((term, commit, own)) = lead else {
            self.driver = None;
            return Ok(Vec::new());
        };
        let applied = self.apps.get(&SYSTEM).filter(|a| a.ready).map(|a| a.index);
        if self.driver.as_ref().is_none_or(|d| d.term() != term) {
            self.driver = None;
            // Its term's entry committed and everything applied: the
            // records hold all that a driver before it wrote.
            if !own || applied.is_none_or(|a| a < commit) {
                return Ok(Vec::new());
            }
            let (id, timing) = (self.id(), self.timing);
            let mut d = self.db.read(|t| Driver::load(t, id, term, timing))?;
            if self.driver_seq.0 == term {
                d.continue_after(self.driver_seq.1);
            }
            d.set_merging(self.shape.merging());
            self.driver = Some(d);
        }
        let applied = applied.unwrap_or(0);
        self.clock_driver(false);
        let actions = self.driver.as_mut().expect("just made").tick(applied);
        if let Some(d) = self.driver.as_ref() {
            self.driver_seq = (d.term(), d.seq());
        }
        if let Some(k) = self.driver.as_mut().and_then(Driver::wants_confirmation)
            && let Some(r) = self.groups.raft_mut(SYSTEM)
        {
            // (Not the leader: no longer the driver, at its next turn.)
            let _ = r.read_index(CONFIRM_CTX | k);
        }
        let mut out = Vec::new();
        for a in actions {
            match a {
                crate::driver::Action::Write(cmd) => {
                    match self.groups.raft_mut(SYSTEM).map(|r| r.propose(cmd)) {
                        Some(Ok(index)) => {
                            if let Some(d) = self.driver.as_mut() {
                                d.proposed(index);
                            }
                        }
                        // No longer the leader (or handing its leadership
                        // over): no longer the driver.
                        _ => {
                            if let Some(d) = self.driver.as_ref() {
                                self.driver_seq = (d.term(), d.seq());
                            }
                            self.driver = None;
                            break;
                        }
                    }
                }
                crate::driver::Action::Send(to, msg) => {
                    if to == self.id() {
                        let id = self.id();
                        out.extend(self.control(id, msg));
                    } else {
                        out.push((to, msg));
                    }
                }
            }
        }
        Ok(out)
    }
}

/// The key the nodes' addresses are kept under, beside the ranges' local
/// keys (no range is numbered 0).
fn addresses_key() -> Vec<u8> {
    crate::range::local(0, 0x10)
}

fn encode_addresses(a: &BTreeMap<NodeId, Vec<u8>>) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(u32::try_from(a.len()).unwrap_or(u32::MAX));
    for (n, address) in a {
        w.u64(*n);
        w.bytes(address);
    }
    w.0
}

fn decode_addresses(v: &[u8]) -> Option<BTreeMap<NodeId, Vec<u8>>> {
    let mut r = Reader::new(v);
    let mut a = BTreeMap::new();
    for _ in 0..r.u32()? {
        let n = r.u64()?;
        a.insert(n, r.bytes()?.to_vec());
    }
    r.done().then_some(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LogStore;
    use nucleus_platform::sim::{SimFs, SimPlatform};
    use std::path::Path;

    /// A snapshot this build cannot read — more than it knows, cut
    /// short, or none of it — stops the node, naming the range; one it
    /// reads is let in (PLAN.md §M29 U3).
    #[test]
    fn an_unreadable_snapshot_stops_the_node() {
        let image = Image {
            range: Range::new(crate::range::desc(4, 0, None, 1)),
            voters: vec![1, 2, 3],
            pairs: vec![(b"k".to_vec(), b"v".to_vec())],
            sessions: Vec::new(),
        };
        let data = encode_state(&image, &[]);
        assert_eq!(snapshot_desc(4, &data).ok(), Some(image.range.desc.clone()));
        let mut longer = data.clone();
        longer.push(1);
        for bad in [longer, data[..data.len() - 1].to_vec(), Vec::new()] {
            let e = snapshot_desc(4, &bad).unwrap_err().to_string();
            assert!(e.contains("range 4") && e.contains("cannot read"), "{e}");
        }
    }

    /// A node says the fence it heard, and the level; refused by a
    /// cluster at a level above what its build reads, it stops, saying
    /// why (PLAN.md §M29 U5).
    #[test]
    fn a_node_says_the_fence_and_one_too_old_stops() {
        let fs = SimFs::new(1);
        let store =
            LogStore::open(Arc::new(fs.clone()), Path::new("/raft"), 1 << 20).expect("opens");
        let platform = Arc::new(SimPlatform::with_fs(1, fs.clone()));
        let db = Database::open_on(platform, Path::new("/db"), nucleus_kv::Options::default())
            .expect("opens");
        let mut cfg = Config::new(1, &[]);
        let groups = MultiNode::new(1, store, cfg.election_ticks, false);
        cfg.voters = Vec::new();
        let setup = Setup {
            config: cfg,
            initial: Vec::new(),
            compact_every: u64::MAX,
            quiescence: false,
            keep_history: false,
            system_records: Vec::new(),
            timing: Timing::default(),
            address: Vec::new(),
            locality: Vec::new(),
            shape: Shape::OFF,
            slow_sync: 0,
            build: crate::driver::NodeBuild {
                release: 1 << 21,
                reads: 2,
                knows: 0,
                hold: false,
            },
        };
        let mut n = Node::open(groups, Engine::new(db), &setup).expect("opens");
        let ack = |level: u32, fence: u32, refused: bool| Ack {
            cluster: 9,
            source: Source::Oracle,
            history_from: 0,
            history: Vec::new(),
            refused,
            gone: false,
            directory: None,
            collect: Vec::new(),
            level,
            fence,
        };
        n.take_ack(5, ack(1, 2, false));
        assert_eq!((n.build.knows, n.cluster_level()), (2, 1));
        n.take_ack(5, ack(1, 1, false));
        assert_eq!(n.build.knows, 2, "a fence heard is not taken back");
        assert!(n.too_old().is_none());
        n.take_ack(5, ack(3, 3, true));
        let why = n.too_old().expect("too old").to_owned();
        assert!(
            why.contains("reads levels up to 2") && why.contains("level 3"),
            "{why}"
        );
        assert!(
            n.events
                .iter()
                .any(|e| matches!(e, Event::TooOld { why: w } if *w == why))
        );
    }

    /// A write is raised above the reads its leader served the first time
    /// alone: a copy of it goes at its own timestamp, where the log
    /// refuses it or finds it standing — and waits while the first is in
    /// the log, not applied (gh #90).
    #[test]
    fn a_writes_late_copy_is_not_raised() {
        use crate::kv::{Command, Op};
        use crate::mvcc::{Intent, Outcome, TxnOp};
        let fs = SimFs::new(1);
        let store =
            LogStore::open(Arc::new(fs.clone()), Path::new("/raft"), 1 << 20).expect("opens");
        let platform = Arc::new(SimPlatform::with_fs(1, fs.clone()));
        let db = Database::open_on(platform, Path::new("/db"), nucleus_kv::Options::default())
            .expect("opens");
        let cfg = Config::new(1, &[1]);
        let groups = MultiNode::new(1, store, cfg.election_ticks, false);
        let setup = Setup {
            config: cfg,
            initial: vec![crate::range::desc(4, 0, None, 1)],
            compact_every: u64::MAX,
            quiescence: false,
            keep_history: false,
            system_records: Vec::new(),
            timing: Timing::default(),
            address: Vec::new(),
            locality: Vec::new(),
            shape: Shape::OFF,
            slow_sync: 0,
            build: crate::driver::NodeBuild::default(),
        };
        let mut n = Node::open(groups, Engine::new(db), &setup).expect("opens");
        n.source = Some(Source::Hlc {
            max_offset: 250_000,
        });
        n.set_wall(1_000_000_000);
        let settle = |n: &mut Node| {
            while let Some(round) = n.persist().expect("a round") {
                n.take(&round).expect("taken");
                n.apply(4, usize::MAX).expect("applied");
            }
        };
        for _ in 0..30 {
            n.tick();
            settle(&mut n);
        }
        assert_eq!(n.raft(4).expect("held").role(), Role::Leader);
        let key = crate::range::key(1);
        let own = Hybrid::at(5);
        let write = TxnOp::Write {
            key: key.clone(),
            intent: Intent {
                txn: 7,
                ts: own,
                anchor: key.clone(),
                value: Some(b"v".to_vec()),
            },
        };
        // Where the leader proposes the write (`None`: not now).
        let goes = |n: &mut Node| match n.lease_txn(4, write.clone()).expect("looked at") {
            Leased::Propose(TxnOp::Write { intent, .. }) => Some(intent.ts),
            Leased::Later => None,
            l => panic!("{l:?}"),
        };
        let mut seq = 0;
        let mut propose = |n: &mut Node, op: TxnOp| {
            seq += 1;
            let c = Command {
                client: 1,
                seq,
                op: Op::Txn(op),
            };
            n.raft_mut(4)
                .expect("held")
                .propose(c.encode())
                .expect("leads");
        };
        // New: above its lease's floor.
        assert!(goes(&mut n) > Some(own));
        // Its first copy in the log: not before that is applied.
        propose(&mut n, write.clone());
        assert_eq!(goes(&mut n), None);
        settle(&mut n);
        // Standing: left where it stands.
        assert_eq!(goes(&mut n), Some(own));
        // Its transaction ended, in the log and then applied.
        propose(
            &mut n,
            TxnOp::Resolve {
                key: key.clone(),
                txn: 7,
                outcome: Outcome::Commit(own),
            },
        );
        assert_eq!(goes(&mut n), None);
        settle(&mut n);
        assert_eq!(goes(&mut n), Some(own));
    }

    /// A node without a member of the system range goes on asking the
    /// driver it heard of for timestamps: not passed over before it was
    /// asked, not forgotten because another node knows none; one asked in
    /// vain is, and with none known the others are asked in turn (found
    /// by Jepsen's kills: a node got no timestamps, its logins no answer,
    /// for minutes after another was killed).
    #[test]
    fn a_driver_heard_of_is_asked_for_timestamps() {
        let fs = SimFs::new(1);
        let store =
            LogStore::open(Arc::new(fs.clone()), Path::new("/raft"), 1 << 20).expect("opens");
        let platform = Arc::new(SimPlatform::with_fs(1, fs.clone()));
        let db = Database::open_on(platform, Path::new("/db"), nucleus_kv::Options::default())
            .expect("opens");
        let mut cfg = Config::new(1, &[]);
        let groups = MultiNode::new(1, store, cfg.election_ticks, false);
        cfg.voters = Vec::new();
        let setup = Setup {
            config: cfg,
            initial: Vec::new(),
            compact_every: u64::MAX,
            quiescence: false,
            keep_history: false,
            system_records: Vec::new(),
            timing: Timing::default(),
            address: Vec::new(),
            locality: Vec::new(),
            shape: Shape::OFF,
            slow_sync: 0,
            build: crate::driver::NodeBuild::default(),
        };
        let mut n = Node::open(groups, Engine::new(db), &setup).expect("opens");
        n.source = Some(Source::Oracle);
        for other in 2..=4 {
            n.addresses.insert(other, b"there".to_vec());
            n.heard.insert(other, n.ticks);
        }
        let to = |n: &mut Node| n.ask_time(1, 1).and_then(|(to, _)| to);
        let not = |h: Option<NodeId>| Control::NotDriver {
            hint: h.map(|h| (h, b"there".to_vec())),
        };

        // None known: every other in turn.
        let mut turn: Vec<_> = (0..3).map(|_| to(&mut n)).collect();
        turn.sort_unstable();
        assert_eq!(turn, [Some(2), Some(3), Some(4)]);

        // Heard of while requests to others are out: asked next.
        n.control(3, not(Some(2)));
        n.time_unanswered(&[3, 4]);
        assert_eq!(to(&mut n), Some(2));
        // One that knows none says nothing of it.
        n.control(3, not(None));
        assert_eq!(to(&mut n), Some(2));

        // Asked in vain: another, until one says where it is.
        n.time_unanswered(&[2]);
        n.control(3, not(None));
        let turn: Vec<_> = (0..3).map(|_| to(&mut n)).collect();
        assert!(
            turn.contains(&Some(3)) && turn.contains(&Some(4)),
            "{turn:?}"
        );
        n.control(3, not(Some(4)));
        assert_eq!(to(&mut n), Some(4));

        // It says itself that it is not, and knows none: no longer known.
        n.control(4, not(None));
        assert_eq!(n.driver_hint(), None);
        // The driver's answer: known, whatever its heartbeats came to.
        n.unanswered = 6;
        let first = Hybrid::at(1);
        n.control(
            3,
            Control::Timestamps {
                id: 1,
                first,
                count: 1,
            },
        );
        assert_eq!(to(&mut n), Some(3));
    }

    /// A split applied where a message made the new group's member before:
    /// it keeps the term and vote it persisted (else it could vote twice
    /// in a term); a member of a term before the range's start votes
    /// afresh; a member holding the range already is not touched.
    #[test]
    fn a_split_keeps_the_new_members_vote() {
        for (term, vote, want) in [(7, Some(2), (7, Some(2))), (3, Some(2), (INIT_TERM, None))] {
            let fs = SimFs::new(1);
            let store =
                LogStore::open(Arc::new(fs.clone()), Path::new("/raft"), 1 << 20).expect("opens");
            let platform = Arc::new(SimPlatform::with_fs(1, fs.clone()));
            let db = Database::open_on(platform, Path::new("/db"), nucleus_kv::Options::default())
                .expect("opens");
            let mut cfg = Config::new(1, &[1, 2, 3]);
            let groups = MultiNode::new(1, store, cfg.election_ticks, false);
            // (Not one of the first voters: no ranges of its own.)
            cfg.voters = Vec::new();
            let setup = Setup {
                config: cfg.clone(),
                initial: Vec::new(),
                compact_every: u64::MAX,
                quiescence: false,
                keep_history: false,
                system_records: Vec::new(),
                timing: Timing::default(),
                address: Vec::new(),
                locality: Vec::new(),
                shape: Shape::OFF,
                slow_sync: 0,
                build: crate::driver::NodeBuild::default(),
            };
            let mut node = Node::open(groups, Engine::new(db), &setup).expect("opens");
            let hard = HardState {
                term,
                vote,
                commit: 0,
            };
            let log = Log::restore((0, 0), Vec::new(), 0, 0);
            node.groups
                .add(9, Raft::new(group_config(&cfg, 9), hard, log, None));
            node.apps.insert(9, App::default());
            // The split wrote the range to the store.
            let state = Range::new(crate::range::desc(9, 5, None, 1));
            node.db
                .write(|t| crate::range::create(t, &state, &[1, 2, 3], INIT_INDEX))
                .expect("written");
            node.start_range(9).expect("up");
            let h = node.raft(9).expect("made").hard_state();
            assert_eq!((h.term, h.vote), want);
            assert!(node.apps[&9].ready);
            // A member that answered a leader of the range keeps its
            // promise (no vote for another within an election timeout);
            // one that never did votes at once.
            let r = node.raft_mut(9).expect("made");
            r.step(crate::Message {
                from: 3,
                to: 1,
                term: 8,
                body: Body::Vote {
                    last_index: INIT_INDEX,
                    last_term: INIT_TERM,
                },
            });
            let granted = r
                .ready()
                .messages
                .iter()
                .any(|m| m.body == Body::VoteResp { granted: true });
            assert_eq!(granted, term < INIT_TERM, "term {term}");
            // Again (a restart's replay): the range it holds stays.
            node.apps.get_mut(&9).expect("held").index = 42;
            node.start_range(9).expect("up");
            assert_eq!(node.apps[&9].index, 42);
        }
    }
}
