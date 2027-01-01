// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A deterministic simulator of Raft nodes (PLAN.md §M19, D27).
//!
//! Not threads scheduled by the OS but nodes as state machines driven by
//! one loop, every event at a simulated time — FoundationDB's and
//! TigerBeetle's way (their documentation): ticks of each node's clock
//! (each a little fast or slow), packets delivered after a random delay
//! (so out of order), lost, duplicated, cut one way or both, nodes paused
//! and crashed — restarted from what they persisted.  Everything random
//! derives from one seed, so a failure is replayed from its seed.
//!
//! Each node is a [`Node`] — what a server runs — on its own simulated
//! disk: a member of every group of the cluster (one, or many —
//! multi-raft), all persisted in one log with one sync a round, their
//! messages packed one packet a destination, idle groups quiesced (by
//! seed), their ranges in the node's store.
//!
//! A [`Checker`] a group watches every node after every event: one leader
//! a term (election safety), a new leader holding every committed entry
//! (leader completeness), every node's committed and applied entries one
//! sequence (state-machine safety), and every two logs agreeing up to
//! their last common entry (log matching).  [`Cluster::settle`] heals
//! every fault and requires every group to converge (liveness).
//!
//! Membership changes under the same faults: a voter replaced by a new
//! node in every group — added as a learner, caught up, then swapped in
//! by a joint membership — and the removed node stopped once every
//! group's change commits.
//!
//! Ranges split and merge under it all ([`crate::range`]): each group is
//! a range of keys, split and merged by commands of its log, one change
//! at a time, asked of the driver on the system range's leader
//! ([`crate::driver`]), which runs them and records them; nodes heartbeat
//! it over the same network and learn the routing's history from its
//! answers.  The clients route by the driver's descriptors, refused and
//! sent on when a key moved.  A node's ranges never overlapping is
//! checked after every event.
//!
//! Clients of a key-value store ([`crate::kv`]) run through it all, each
//! key in one range: each client a command at a time — puts,
//! compare-and-swaps, reads by ReadIndex, by lease or through the log, as
//! the seed says — sent where the client thinks the key's leader is, sent
//! again elsewhere when no answer comes.  Every call and answer is
//! recorded at its simulated time, and [`Cluster::check_linearizable`]
//! checks the history, key by key.  The promises reads rest on are
//! checked after every event: no leader holds its lease while a leader of
//! a later term exists; no read is confirmed if a leader of a later term
//! was elected before it was asked.

use std::collections::{BTreeMap, BTreeSet};

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Options};
use nucleus_platform::sim::{CrashMode, SimFs, SimPlatform};
use nucleus_platform::{Rng, SplitMix64};

use crate::driver::{Control, NodeState, Request, SYSTEM, Timing};
use crate::kv::{Command, Op};
use crate::linearizable::{Operation, Register, RegisterOp};
use crate::multi::{GroupId, MultiNode};
use crate::node::{Engine, Event, Fallible, Fault, Node, Routing, Setup, Shape};
use crate::range::{Descriptor, INIT_INDEX, Image, key, key_number};
use crate::time::{Hybrid, Source};
use crate::wire::Frame;
use crate::{Config, Entry, Index, Kind, LogStore, NodeId, Raft, Role, Term};

mod txn;
pub use txn::{Done, Ended, Mop, check as check_txn_history, edn as txn_edn};

/// A client's key in the simulator: a number (the store's key is
/// [`crate::range::key`] of it).
type Key = u64;
/// A client's value: a number (the store holds its bytes).
type Value = u64;
/// A command's result, as a number.
type Out = Option<Value>;

/// Value `v` as the store holds it.
fn value_bytes(v: Value) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

/// A result from the store's bytes.
fn number(out: crate::kv::Out) -> Out {
    out.map(|b| u64::from_be_bytes(b.as_slice().try_into().expect("a simulator's value")))
}

/// Where a node keeps its Raft log on its file system.
const DIR: &str = "/raft";
/// Where it keeps its store.
const ENGINE_DIR: &str = "/db";

/// A node's store on `fs`, beside its Raft log (PLAN.md §M19 R6):
/// small, so its checkpoints come often.
fn open_engine(fs: &SimFs, seed: u64) -> nucleus_kv::Result<Engine> {
    let platform = Arc::new(SimPlatform::with_fs(seed, fs.clone()));
    let opts = Options {
        cache_bytes: 1 << 20,
        checkpoint_wal_bytes: 64 << 10,
        wal_segment_bytes: 64 << 10,
        ..Options::default()
    };
    Database::open_on(platform, Path::new(ENGINE_DIR), opts).map(Engine::new)
}

/// Whether the store's error `e` is a fault the simulation caused — a
/// crash, an I/O error, or the store refusing to go on after one — and
/// not a bug: the node then crashes and starts again.
fn simulated(e: &nucleus_kv::Error) -> bool {
    let mut at: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = at {
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| nucleus_platform::sim::sim_fault(io).is_some())
            || err.to_string().contains("an earlier sync failed")
        {
            return true;
        }
        at = err.source();
    }
    false
}

/// `r`'s value, or — a fault the simulation caused — `None`; a bug
/// panics.
fn or_crash<T>(r: nucleus_kv::Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            assert!(simulated(&e), "the store failed: {e}");
            None
        }
    }
}

/// Microseconds of simulated time.
pub type Micros = u64;

/// How hostile the network is.
#[derive(Debug, Clone, Copy)]
pub struct Faults {
    /// A packet lost, per million.
    pub loss_ppm: u32,
    /// A packet delivered twice, per million.
    pub duplicate_ppm: u32,
    /// A packet's delay, at least and at most.
    pub delay: (Micros, Micros),
    /// A packet delayed far longer, per million (stuck in a queue,
    /// retransmitted): up to `long_delay`.
    pub long_delay_ppm: u32,
    /// The longest such delay.
    pub long_delay: Micros,
}

impl Faults {
    /// A good network: 0.5 to 2 ms, nothing lost.
    pub const CALM: Self = Self {
        loss_ppm: 0,
        duplicate_ppm: 0,
        delay: (500, 2_000),
        long_delay_ppm: 0,
        long_delay: 0,
    };
}

/// The simulated network between nodes.
#[derive(Debug)]
pub struct Net {
    /// Frames on their way, with their stamps.
    queue: BTreeMap<(Micros, u64), (Frame, u64)>,
    seq: u64,
    /// Links cut, from → to.
    cut: BTreeSet<(NodeId, NodeId)>,
    /// How hostile it is now.
    pub faults: Faults,
    rng: SplitMix64,
    /// Packets sent.
    pub sent: u64,
    /// Packets lost.
    pub lost: u64,
}

impl Net {
    /// A network as hostile as `faults`, its randomness from `seed`.
    pub fn new(seed: u64, faults: Faults) -> Self {
        Self {
            queue: BTreeMap::new(),
            seq: 0,
            cut: BTreeSet::new(),
            faults,
            rng: SplitMix64::new(seed),
            sent: 0,
            lost: 0,
        }
    }

    fn delay(&self) -> Micros {
        let (lo, hi) = self.faults.delay;
        if self.rng.chance_ppm(self.faults.long_delay_ppm) {
            return lo + self.rng.below(self.faults.long_delay.max(hi) - lo + 1);
        }
        lo + self.rng.below(hi - lo + 1)
    }

    /// `p` sent at `now`, stamped `stamp` by its sender's clock.
    pub fn send(&mut self, now: Micros, p: Frame, stamp: u64) {
        // As a server sends it: in bytes (every seed checks the encoding).
        let (p, stamp) = Frame::decode_at(&p.encode_at(stamp)).expect("a frame decodes as encoded");
        self.sent += 1;
        if self.cut.contains(&p.ends()) || self.rng.chance_ppm(self.faults.loss_ppm) {
            self.lost += 1;
            return;
        }
        if self.rng.chance_ppm(self.faults.duplicate_ppm) {
            let at = now + self.delay();
            self.seq += 1;
            self.queue.insert((at, self.seq), (p.clone(), stamp));
        }
        let at = now + self.delay();
        self.seq += 1;
        self.queue.insert((at, self.seq), (p, stamp));
    }

    /// When the next packet arrives.
    pub fn next_at(&self) -> Option<Micros> {
        self.queue.keys().next().map(|k| k.0)
    }

    /// The next packet due by `now`, with its stamp (lost if its link was
    /// cut since).
    pub fn pop(&mut self, now: Micros) -> Option<(Frame, u64)> {
        loop {
            let (&k, _) = self.queue.iter().next()?;
            if k.0 > now {
                return None;
            }
            let p = self.queue.remove(&k).expect("just seen");
            if self.cut.contains(&p.0.ends()) {
                self.lost += 1;
                continue;
            }
            return Some(p);
        }
    }

    /// The link from `a` to `b` cut.
    pub fn cut(&mut self, a: NodeId, b: NodeId) {
        self.cut.insert((a, b));
    }

    /// Every link mended.
    pub fn heal(&mut self) {
        self.cut.clear();
    }
}

/// A node as the simulator runs it.
#[derive(Debug)]
pub struct SimNode {
    /// The node: its groups, their ranges, its store.
    pub node: Node,
    /// Stopped: no ticks, packets to it lost (a process paused).
    pub paused: bool,
    /// Removed from the groups and shut down for good.
    pub stopped: bool,
    next_tick: Micros,
    /// Its ticks so far.
    ticks: u64,
    /// Its clock's tick, a little off the others'.
    period: Micros,
    /// Its wall clock's offset from true time, microseconds.
    wall_offset: i64,
    /// Its wall clock's drift, millionths.
    wall_drift: i64,
    /// The last timestamp it was given, since it last started (each
    /// node's rise).
    last_stamp: Hybrid,
    /// Its disk: what was synced survives a crash.
    pub fs: SimFs,
    setup: Setup,
    segment_limit: u64,
    /// Applies at its ticks, at most [`APPLY_PER_TICK`] entries each, not
    /// at once (as a state machine on a thread of its own lags).
    apply_lag: bool,
    /// How long each round's write and sync takes (its packets wait for
    /// it): a slow disk (§M23 B4).
    pub sync: Micros,
    /// Stopped as too old for the cluster's level (§M29 U5): started
    /// again by another build ([`Cluster::run_build`]).
    pub too_old: bool,
}

impl SimNode {
    /// Its member of group `g`.
    pub fn raft(&self, g: GroupId) -> &Raft {
        self.node.raft(g).expect("a group of the node")
    }
}

/// Whether a fault of a node's disk is one the simulation caused (a
/// crash, an I/O error): else a bug, and it panics.
fn crashed(f: Fault) {
    match f {
        Fault::Store(e) => assert!(simulated(&e), "the store failed: {e}"),
        // A round or a compaction whose write or sync failed: nothing of
        // it may be taken as durable.
        Fault::Log(_) => {}
    }
}

/// A message's body in brief, for traces.
fn short(b: &crate::Body) -> String {
    use crate::Body as B;
    match b {
        B::PreVote { .. } => "prevote".into(),
        B::PreVoteResp { granted } => format!("prevote={granted}"),
        B::Vote { .. } => "vote".into(),
        B::VoteResp { granted } => format!("vote={granted}"),
        B::Append {
            prev_index,
            entries,
            commit,
            ..
        } => format!("app@{prev_index}+{}c{commit}", entries.len()),
        B::AppendResp { index, refused, .. } => {
            format!("ack{}{index}", if *refused { "!" } else { "" })
        }
        B::Snapshot { snapshot } => format!("snap@{}", snapshot.index),
        B::Heartbeat { commit, round } => format!("hb c{commit} r{round}"),
        B::HeartbeatResp { round, .. } => format!("hb-ack r{round}"),
        B::TimeoutNow => "timeout-now".into(),
        B::TransferVote { .. } => "transfer-vote".into(),
    }
}

/// The ranges the cluster starts with: the system range, and `g0` of
/// the clients' keys (ids from 2), one key each from 0 — the first from
/// the clients' first key, the last to no end.
fn initial_descs(g0: u64) -> Vec<Descriptor> {
    let mut v = vec![crate::driver::system_desc()];
    for i in 0..g0 {
        v.push(Descriptor {
            id: i + 2,
            start: if i == 0 { vec![0x01] } else { key(i) },
            end: (i + 1 < g0).then(|| key(i + 1)),
            generation: 0,
            sticky: false,
            forced: false,
        });
    }
    v
}

/// A simulated node's syncs averaging past this are slow (30 ms: a
/// tenth of a server's, as the simulator's syncs a slow disk makes are
/// kept under its election timeout of 100–200 ms).
const SIM_SLOW_SYNC: u64 = 30_000;

/// The driver's timing in the simulator: suspect after half a second
/// unheard, dead after two (a node paused a while is found dead too).
const SIM_TIMING: Timing = Timing {
    suspect_after: 50,
    dead_after: 200,
    retry: 20,
};

/// A node's heartbeat to the driver, every this many of its ticks.
const HEARTBEAT_TICKS: u64 = 5;

/// A node started from what its disk holds — its Raft log and its store
/// (PLAN.md §M19 R6, [`Node::open`]).  A crash scheduled on the disk may
/// strike while it reads or writes: then again.
fn boot(fs: &SimFs, setup: &Setup, limit: u64, trace: bool) -> Node {
    loop {
        let store = match LogStore::open(Arc::new(fs.clone()), Path::new(DIR), limit) {
            Ok(s) => s,
            Err(e) => {
                assert!(
                    nucleus_platform::sim::sim_fault(&e).is_some(),
                    "the raft log unreadable: {e}"
                );
                fs.crash();
                continue;
            }
        };
        let cfg = &setup.config;
        let Some(db) = or_crash(open_engine(fs, cfg.seed)) else {
            fs.crash();
            continue;
        };
        let groups = MultiNode::new(cfg.id, store, cfg.election_ticks, setup.quiescence);
        match Node::open(groups, db, setup) {
            Ok(mut n) => {
                n.trace = trace;
                return n;
            }
            Err(f) => crashed(f),
        }
        fs.crash();
    }
}

/// The checks of Raft's properties (Raft §5.2–§5.4, Figure 3), for one
/// group.
#[derive(Debug, Default)]
pub struct Checker {
    /// The leader of each term.
    leaders: BTreeMap<Term, NodeId>,
    /// Every entry known committed, by index from 1.
    committed: Vec<Entry>,
    /// Each node's commit as last checked.
    seen_commit: BTreeMap<NodeId, Index>,
    was_leader: BTreeMap<NodeId, Term>,
    /// Events checked.
    pub events: u64,
    /// The index the group's log starts after (a range split off starts
    /// at [`INIT_INDEX`]).
    base: Index,
}

impl Checker {
    /// For a group whose log starts after `base`.
    pub fn with_base(base: Index) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    /// The entries known committed.
    pub fn committed(&self) -> &[Entry] {
        &self.committed
    }

    fn observe(&mut self, r: &Raft) {
        self.events += 1;
        let id = r.id();
        if r.role() == Role::Leader {
            if let Some(&other) = self.leaders.get(&r.term()) {
                assert_eq!(other, id, "two leaders in term {}", r.term());
            }
            self.leaders.insert(r.term(), id);
            if self.was_leader.get(&id) != Some(&r.term()) {
                self.was_leader.insert(id, r.term());
                // Leader completeness: it holds every committed entry.
                let held = r.log().snapshot_point();
                for e in self.committed.iter().filter(|e| e.index > held.0) {
                    assert_eq!(
                        r.log().entry(e.index),
                        Some(e),
                        "leader {id} of term {} lacks committed entry {}",
                        r.term(),
                        e.index
                    );
                }
            }
        }
        let commit = r.log().commit_index();
        let seen = self.seen_commit.get(&id).copied().unwrap_or(0);
        if commit > seen {
            let base = self.base;
            for i in seen.max(r.log().snapshot_point().0).max(base) + 1..=commit {
                let e = r.log().entry(i).expect("a committed entry is held");
                match self.committed.get((i - base - 1) as usize) {
                    Some(c) => assert_eq!(c, e, "node {id} committed another entry at {i}"),
                    None => {
                        assert_eq!(
                            i,
                            base + self.committed.len() as Index + 1,
                            "a gap in the committed entries"
                        );
                        self.committed.push(e.clone());
                    }
                }
            }
        }
        self.seen_commit.insert(id, commit.max(seen));
    }

    fn applied(&self, id: NodeId, e: &Entry) {
        assert_eq!(
            self.committed
                .get(e.index.wrapping_sub(self.base + 1) as usize),
            Some(e),
            "node {id} applied what is not committed at {}",
            e.index
        );
    }

    fn restarted(&mut self, id: NodeId) {
        // Its commit is relearned; what it applies is checked again.
        self.seen_commit.insert(id, 0);
        self.was_leader.remove(&id);
    }

    /// Log matching: two logs with an entry of the same index and term are
    /// the same up to it.
    fn logs_match(a: &Raft, b: &Raft) {
        let (la, lb) = (a.log(), b.log());
        let lo = la.snapshot_point().0.max(lb.snapshot_point().0) + 1;
        let hi = la.last_index().min(lb.last_index());
        let mut i = hi;
        while i >= lo && la.term(i) != lb.term(i) {
            i -= 1;
        }
        for j in lo..=i {
            assert_eq!(
                la.entry(j),
                lb.entry(j),
                "logs of {} and {} differ at {j} below a common entry at {i}",
                a.id(),
                b.id()
            );
        }
    }
}

/// What happened in a run.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    /// Commands a leader took.
    pub proposed: u64,
    /// Terms some node led, over the groups.
    pub elections: u64,
    /// Faults injected.
    pub faults: u64,
    /// Nodes crashed and restarted.
    pub crashes: u64,
    /// Snapshots taken (the log compacted).
    pub snapshots: u64,
    /// Snapshots a follower installed from its leader.
    pub installs: u64,
    /// Log segments rewritten.
    pub rewrites: u64,
    /// Voters replaced.
    pub replaced: u64,
    /// Clients' operations answered.
    pub ops: u64,
    /// Reads served by a leader's lease.
    pub lease_reads: u64,
    /// Reads asked by ReadIndex.
    pub index_reads: u64,
    /// Reads in the past answered by a member not leading its range, below
    /// its closed floor (§M25 G4).
    pub follower_reads: u64,
    /// Packets sent between nodes.
    pub packets: u64,
    /// Raft messages they carried.
    pub messages: u64,
    /// Rounds (each one sync of a node's log, if it had anything).
    pub rounds: u64,
    /// Leaderships handed over (begun).
    pub transfers: u64,
    /// Ranges split.
    pub splits: u64,
    /// Ranges merged.
    pub merges: u64,
    /// Clients' commands refused by a range not holding their key.
    pub moved: u64,
    /// Snapshots refused: they overlapped a range lagging behind a split.
    pub snapshots_refused: u64,
    /// Members of ranges merged away replaced by a snapshot.
    pub subsumed: u64,
    /// Members collected: their node no member any more (§M20).
    pub collected: u64,
    /// Simulated time from a split begun to its routing changed, summed.
    pub split_micros: u64,
    /// Simulated time from a merge begun (the freeze) to its routing
    /// changed, summed.
    pub merge_micros: u64,
    /// Requests for timestamps answered (PLAN.md §M21 T1).
    pub timestamps: u64,
    /// Transactional commands answered (§M21).
    pub txn_commands: u64,
    /// Late copies of transactions' commands taken by a leader (gh #90).
    pub txn_strays: u64,
    /// Collections of a range's old versions proposed (gh #61).
    pub collections: u64,
    /// Records of ended transactions settled and proposed for removal
    /// (gh #64).
    pub records: u64,
    /// Nodes stopped for a clock off (§M21 T5).
    pub clock_stops: u64,
    /// Nodes stopped as too old for the cluster's level (§M29 U5).
    pub too_old_stops: u64,
    /// Frames refused for a clock ahead beyond the bound.
    pub clock_refused: u64,
}

/// The simulated wall clocks' epoch: true time 0 is 2025-12-06.
const EPOCH: u64 = 1_765_000_000_000_000;

/// Requests for timestamps, and what they were given (PLAN.md §M21 T1).
#[derive(Debug, Default)]
struct Times {
    next: u64,
    /// Out: who asked, when first, how many.
    out: BTreeMap<u64, (NodeId, Micros, u32)>,
    /// Answered: when asked, when answered, the first, how many, by whom.
    done: Vec<(Micros, Micros, Hybrid, u32, NodeId)>,
    /// Nodes whose clocks are set beyond the bound.
    off: BTreeSet<NodeId>,
}

/// How a client's reads are served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// ReadIndex: a round of heartbeats confirms the leader.
    Index,
    /// The leader's lease (ReadIndex when it holds none).
    Lease,
    /// A command through the log.
    Log,
}

/// A client's command out.
#[derive(Debug)]
struct Pending {
    /// Its place in the history.
    op: usize,
    cmd: Command,
    /// Its key.
    key: Key,
    /// Its key's group.
    group: GroupId,
    /// The nodes it was sent to that may still answer (a node restarted
    /// forgot it).
    sent_to: Vec<NodeId>,
    /// When it is sent again if no answer came.
    retry_at: Micros,
    mode: ReadMode,
}

/// A client of the store.
#[derive(Debug)]
struct Client {
    id: u64,
    seq: u64,
    /// Where it thinks each group's leader is.
    target: BTreeMap<GroupId, NodeId>,
    pending: Option<Pending>,
    /// What it last saw each key hold (for its swaps).
    seen: BTreeMap<Key, Value>,
}

/// The clients, and what they saw.
#[derive(Debug, Default)]
struct Workload {
    clients: Vec<Client>,
    keys: u64,
    modes: Vec<ReadMode>,
    /// Every operation, with its key.
    history: Vec<(Key, Operation<RegisterOp, Out>)>,
    /// Reads asked by ReadIndex, by context: when, the group, and the
    /// leader's term.
    read_index_asked: BTreeMap<u64, (Micros, GroupId, Term)>,
    next_ctx: u64,
}

/// Entries a lagging state machine applies a tick.
const APPLY_PER_TICK: usize = 4;

/// A client sends its command again after this long without an answer.
const RETRY: Micros = 30 * TICK;

/// A node's replacement under way: a new node added, the old one
/// decommissioned or killed for good — the driver moves its replicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Replace {
    out: NodeId,
    new: NodeId,
    /// Killed (stopped at once, to be found dead), not decommissioned.
    kill: bool,
}

/// A cluster of simulated nodes, each a member of every group.
#[derive(Debug)]
pub struct Cluster {
    /// Its nodes by id.
    pub nodes: BTreeMap<NodeId, SimNode>,
    /// The network between them.
    pub net: Net,
    /// The simulated time.
    pub now: Micros,
    /// The checks of each group, run after every event.
    pub checks: BTreeMap<GroupId, Checker>,
    /// What happened.
    pub stats: Stats,
    rng: SplitMix64,
    /// Where the proposer last heard each group's leader is.
    client_target: BTreeMap<GroupId, NodeId>,
    /// Each node's closings' last number and time (§M25 G3).
    closers: BTreeMap<NodeId, (u64, Micros)>,
    /// Leaders close their ranges: in [`chaos`](Self::chaos) (settling,
    /// the logs must come to rest).
    closing: bool,
    /// Its leaders collect their ranges' old versions (gh #61).
    pub collecting: bool,
    collected_at: BTreeMap<NodeId, Micros>,
    sweep: std::rc::Rc<std::cell::RefCell<txn::Sweep>>,
    next_command: u64,
    /// The terms some node led, by group, and when first seen leading.
    led: BTreeMap<(GroupId, Term), Micros>,
    /// Every event printed (`NUCLEUS_SIM_TRACE`).
    trace: bool,
    /// What a node added later is set up from.
    template: Config,
    disk: DiskSetup,
    seed: u64,
    next_id: NodeId,
    /// Each range's voters, by the rule.
    replicas: u8,
    replacing: Option<Replace>,
    /// Voters replaced a second, in [`chaos`](Self::chaos) (0: none).
    pub replacements_per_second: u64,
    /// The build a node added from now on runs: its release and the
    /// newest level it reads (§M29 U6; release 1 at first).
    pub new_build: (u64, u32),
    /// Clients' operations a second, in [`chaos`](Self::chaos).
    pub kv_ops_per_second: u64,
    workload: Workload,
    /// The groups live: the ranges'.
    groups: Vec<GroupId>,
    /// The ranges the cluster started with.
    initial: Vec<Descriptor>,
    /// The system range's first records.
    system_records: Vec<(Vec<u8>, Vec<u8>)>,
    /// Where each clients' range starts, as the driver last had it (what
    /// clients route by — a lookup of the meta records, in miniature).
    meta: BTreeMap<Vec<u8>, GroupId>,
    /// Every split and merge recorded, and the ranges merged away — the
    /// furthest any driver had it (what the checks go by).
    routing: Routing,
    /// When the last change was asked of the driver.
    change_started: Micros,
    /// Ranges split or merged a second, in [`chaos`](Self::chaos).
    pub range_changes_per_second: u64,
    /// Idle groups quiesce.
    pub quiescence: bool,
    /// How the ranges are sized (by default: never of their own).
    shape: Shape,
    /// The checks across nodes after every event (the lease's, log
    /// matching) — off only to measure what the nodes cost.
    pub checking: bool,
    /// Where the cluster's timestamps come from, as the seed says.
    pub source: Source,
    /// Requests for timestamps a second, in [`chaos`](Self::chaos).
    pub time_asks_per_second: u64,
    times: Times,
    /// The transactional clients (§M21).
    txns: txn::Work,
}

/// How the nodes' disks behave, by the seed.
#[derive(Debug, Clone, Copy)]
struct DiskSetup {
    compact_every: u64,
    segment_limit: u64,
    torn: bool,
    io_error_ppm: u32,
    apply_lag: bool,
}

/// A tick: 10 ms (elections after 100 to 200 ms).
pub const TICK: Micros = 10_000;

/// The bound on clock offset of a cluster with hybrid clocks: 250 ms.
pub const SIM_MAX_OFFSET: u64 = 250_000;

impl Cluster {
    /// `n` nodes (ids 1..=n) of one group configured by `config`, from
    /// `seed`.
    pub fn new(seed: u64, n: u64, faults: Faults, config: impl Fn(Config) -> Config) -> Self {
        Self::with_groups(seed, n, 1, faults, config)
    }

    /// `n` nodes (ids 1..=n), each a member of `groups` groups (ids
    /// 1..=groups), configured by `config`, from `seed`.
    pub fn with_groups(
        seed: u64,
        n: u64,
        groups: u64,
        faults: Faults,
        config: impl Fn(Config) -> Config,
    ) -> Self {
        Self::with_source(seed, n, groups, faults, None, config)
    }

    /// As [`with_groups`](Self::with_groups), its timestamps from `source`
    /// (`None`: as the seed says).
    pub fn with_source(
        seed: u64,
        n: u64,
        groups: u64,
        faults: Faults,
        source: Option<Source>,
        config: impl Fn(Config) -> Config,
    ) -> Self {
        let rng = SplitMix64::new(seed ^ 0x5157_0000);
        // Snapshots and segment rewrites often, as the seed says.
        let compact_every = [5, 20, 100, u64::MAX][rng.below(4) as usize];
        let segment_limit = [2_000, 20_000, 1 << 30][rng.below(3) as usize];
        let torn = rng.below(2) == 0;
        // Failed writes and syncs, now and then, as the seed says.
        let io_error_ppm = [0, 0, 1_000, 10_000][rng.below(4) as usize];
        // State machines applying at once, or a tick late.
        let apply_lag = rng.below(2) == 0;
        let voters: Vec<NodeId> = (1..=n).collect();
        let disk = DiskSetup {
            compact_every,
            segment_limit,
            torn,
            io_error_ppm,
            apply_lag,
        };
        let template = config(Config::new(0, &voters));
        // One to five clients on one to three keys, reading each way or
        // all three, as the seed says.
        let modes = [
            vec![ReadMode::Index],
            vec![ReadMode::Lease],
            vec![ReadMode::Log],
            vec![ReadMode::Index, ReadMode::Lease, ReadMode::Log],
        ][rng.below(4) as usize]
            .clone();
        let workload = Workload {
            clients: (1..=1 + rng.below(5))
                .map(|id| Client {
                    id,
                    seq: 0,
                    target: BTreeMap::new(),
                    pending: None,
                    seen: BTreeMap::new(),
                })
                .collect(),
            keys: 1 + rng.below(3),
            modes,
            ..Workload::default()
        };
        // Idle groups quiesced, or not.
        let quiescence = rng.below(2) == 0;
        let initial = initial_descs(groups);
        let replicas = u8::try_from(n).expect("few nodes");
        // Timestamps from the driver's oracle or from hybrid clocks, as
        // the seed says.
        let drawn = if rng.below(2) == 0 {
            Source::Oracle
        } else {
            Source::Hlc {
                max_offset: SIM_MAX_OFFSET,
            }
        };
        let source = source.unwrap_or(drawn);
        let system_records =
            crate::driver::initial_records(seed | 1 << 40, &initial, replicas, source);
        let groups: Vec<GroupId> = initial.iter().map(|d| d.id).collect();
        let meta = initial
            .iter()
            .filter(|d| d.id != SYSTEM)
            .map(|d| (d.start.clone(), d.id))
            .collect();
        let mut c = Self {
            nodes: BTreeMap::new(),
            net: Net::new(seed ^ 0x4E45_5400, faults),
            now: 0,
            checks: groups
                .iter()
                .map(|&g| (g, Checker::with_base(INIT_INDEX)))
                .collect(),
            stats: Stats::default(),
            rng,
            client_target: BTreeMap::new(),
            closers: BTreeMap::new(),
            closing: false,
            collecting: false,
            collected_at: BTreeMap::new(),
            sweep: std::rc::Rc::default(),
            next_command: 0,
            led: BTreeMap::new(),
            trace: std::env::var_os("NUCLEUS_SIM_TRACE").is_some(),
            template,
            disk,
            seed,
            next_id: n + 1,
            replicas,
            replacing: None,
            replacements_per_second: 0,
            new_build: (1, nucleus_storage::compat::CLUSTER_LEVEL),
            kv_ops_per_second: 0,
            workload,
            groups,
            initial,
            system_records,
            meta,
            routing: Routing::default(),
            change_started: 0,
            range_changes_per_second: 0,
            quiescence,
            shape: Shape::OFF,
            checking: true,
            source,
            time_asks_per_second: 0,
            times: Times::default(),
            txns: txn::Work::default(),
        };
        // (The load samples' random numbers this run's own.)
        nucleus_range::reseed_thread(seed);
        for &id in &voters {
            c.add_node(id, &voters);
        }
        c
    }

    /// The ranges sized so from now.
    pub fn set_shape(&mut self, shape: Shape) {
        self.shape = shape;
        for n in self.nodes.values_mut() {
            n.node.set_shape(shape);
            n.setup.shape = shape;
        }
    }

    /// Idle groups quiesce (or not, from now).
    pub fn set_quiescence(&mut self, on: bool) {
        self.quiescence = on;
        for n in self.nodes.values_mut() {
            n.node.set_quiescence(on);
            n.setup.quiescence = on;
        }
    }

    /// A node started at `locality`, joining by its heartbeat: its id.
    pub fn join(&mut self, locality: &str) -> NodeId {
        let id = self.next_id;
        self.next_id += 1;
        self.add_node(id, &[]);
        let n = self.nodes.get_mut(&id).expect("just added");
        n.setup.locality = locality.as_bytes().to_vec();
        n.node.set_locality(locality.as_bytes());
        id
    }

    /// A request to the driver, if one runs: whether it was taken.
    pub fn ask(&mut self, r: Request) -> bool {
        let Some(d) = self.driver_node() else {
            return false;
        };
        let n = self.nodes.get_mut(&d).expect("a node");
        n.node.driver_mut().expect("a driver").request(r);
        true
    }

    /// Node `n`'s state, as the driver has it.
    pub fn node_state(&self, n: NodeId) -> Option<NodeState> {
        let d = self.driver_node()?;
        let driver = self.nodes[&d].node.driver()?;
        driver.nodes().get(&n).map(|r| r.state)
    }

    /// The members of group `g` as its leader has them.
    pub fn membership(&self, g: GroupId) -> Option<crate::Membership> {
        self.leader(g)
            .map(|l| self.nodes[&l].raft(g).membership().clone())
    }

    /// Disks failing writes and syncs at this rate (millionths), from
    /// now — none for a calm run.
    pub fn set_io_errors(&mut self, ppm: u32) {
        self.disk.io_error_ppm = ppm;
        for n in self.nodes.values() {
            let mut f = n.fs.faults();
            f.write_error_ppm = ppm;
            f.sync_error_ppm = ppm;
            n.fs.set_faults(f);
        }
    }

    /// The groups.
    pub fn groups(&self) -> &[GroupId] {
        &self.groups
    }

    /// Node `id` started on a new disk, knowing `voters` as the groups'
    /// start (none for a node joining later).
    fn add_node(&mut self, id: NodeId, voters: &[NodeId]) {
        let mut cfg = self.template.clone();
        cfg.id = id;
        cfg.voters = voters.to_vec();
        cfg.seed = self.seed.wrapping_mul(31).wrapping_add(id);
        // Each clock within 5 % of true.
        let period = TICK - TICK / 20 + self.rng.below(TICK / 10 + 1);
        // Wall clocks: hybrid clocks' within a quarter of the bound and
        // 50 millionths of drift (every two within half the bound for
        // minutes); with the oracle, anywhere within 10 s — it assumes
        // nothing of them.
        let spread = match self.source {
            Source::Hlc { max_offset } => max_offset / 4,
            Source::Oracle => 10_000_000,
        };
        let wall_offset = self.rng.below(2 * spread + 1) as i64 - spread as i64;
        let wall_drift = self.rng.below(101) as i64 - 50;
        let fs = SimFs::new(self.seed.wrapping_mul(131).wrapping_add(id));
        let mut f = fs.faults();
        f.crash_mode = if self.disk.torn {
            CrashMode::Torn
        } else {
            CrashMode::DropUnsynced
        };
        f.write_error_ppm = self.disk.io_error_ppm;
        f.sync_error_ppm = self.disk.io_error_ppm;
        fs.set_faults(f);
        let setup = Setup {
            config: cfg,
            initial: self.initial.clone(),
            compact_every: self.disk.compact_every,
            quiescence: self.quiescence,
            keep_history: true,
            system_records: self.system_records.clone(),
            timing: SIM_TIMING,
            address: id.to_be_bytes().to_vec(),
            locality: format!("region=r{},zone=z{}", self.rng.below(2), self.rng.below(3))
                .into_bytes(),
            shape: self.shape,
            slow_sync: SIM_SLOW_SYNC,
            build: crate::driver::NodeBuild {
                release: self.new_build.0,
                reads: self.new_build.1,
                knows: 0,
                hold: false,
            },
        };
        let node = boot(&fs, &setup, self.disk.segment_limit, self.trace);
        self.nodes.insert(
            id,
            SimNode {
                node,
                paused: false,
                stopped: false,
                next_tick: self.now + self.rng.below(period),
                ticks: 0,
                period,
                wall_offset,
                wall_drift,
                last_stamp: Hybrid::ZERO,
                fs,
                setup,
                segment_limit: self.disk.segment_limit,
                apply_lag: self.disk.apply_lag,
                sync: 0,
                too_old: false,
            },
        );
    }

    /// Node `id`'s disk syncing in `micros` from now (its rounds' packets
    /// leave that much later): slow, or well again (PLAN.md §M23 B4).
    pub fn set_sync(&mut self, id: NodeId, micros: Micros) {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.sync = micros;
        }
    }

    /// Every node judging its syncs slow past `micros` on average from
    /// now (`0`: never — a node then never sheds its leaderships).
    pub fn set_slow_sync(&mut self, micros: Micros) {
        for n in self.nodes.values_mut() {
            n.node.set_slow_sync(micros);
        }
    }

    /// The nodes still in service (not removed).
    fn live(&self) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter(|(_, n)| !n.stopped)
            .map(|(&id, _)| id)
            .collect()
    }

    /// What node `id` counted and has to tell, taken: its clients
    /// answered or sent elsewhere, its applied entries checked.
    fn events(&mut self, id: NodeId) {
        let n = self.nodes.get_mut(&id).expect("a node");
        let c = n.node.take_counts();
        self.stats.snapshots += c.snapshots;
        self.stats.installs += c.installs;
        self.stats.rewrites += c.rewrites;
        self.stats.snapshots_refused += c.snapshots_refused;
        self.stats.subsumed += c.subsumed;
        self.stats.collected += c.collected;
        for e in n.node.take_events() {
            match e {
                Event::Answer { client, seq, out } => match self.txn_client(client) {
                    Some(i) => self.txn_answer(i, client, id, seq, out),
                    None => self.answer(id, client, seq, out),
                },
                Event::Moved { client, seq } => match self.txn_client(client) {
                    Some(i) => self.txn_moved(i, client, id, seq),
                    None => self.moved(id, client, seq),
                },
                Event::Gone(g) => self.gone_here(id, g),
                Event::Applied(g, entries) => {
                    let check = &self.checks[&g];
                    for e in &entries {
                        check.applied(id, e);
                    }
                }
                Event::Timestamps {
                    id: ask,
                    first,
                    count,
                } => self.timestamps(id, ask, first, count),
                // (Counted where the frame was refused.)
                Event::ClockAhead { .. } => {}
                Event::ClockOff { .. } => self.clock_off(id),
                Event::TooOld { .. } => self.stop_too_old(id),
            }
        }
    }

    /// Node `id`'s call's outcome: its events taken; a fault crashes it
    /// and it starts again.  Whether it is still up.
    fn outcome<T>(&mut self, id: NodeId, r: Fallible<T>) -> Option<T> {
        self.events(id);
        match r {
            Ok(v) => Some(v),
            Err(f) => {
                crashed(f);
                self.restart(id);
                None
            }
        }
    }

    /// Hands out what node `id` has ready, round by round: persisted,
    /// sent, applied.
    fn drain(&mut self, id: NodeId) {
        loop {
            let n = self.nodes.get_mut(&id).expect("a node");
            let r = n.node.persist();
            // An error: nothing of this round may be taken as durable —
            // no packet goes, the node stops, and starts again.
            let Some(round) = self.outcome(id, r) else {
                return;
            };
            let Some(round) = round else { break };
            self.stats.rounds += 1;
            let n = self.nodes.get_mut(&id).expect("a node");
            let sync = n.sync;
            n.node.note_sync(sync);
            if self.trace {
                for (g, rd) in &round.groups {
                    let r = n.raft(*g);
                    let l = r.log();
                    eprintln!(
                        "{:>9} n{id} g{g} {:?} t{} last {} commit {} snap {}: persist {:?} hs {:?} {} entries {:?}",
                        self.now,
                        r.role(),
                        r.term(),
                        l.last_index(),
                        l.commit_index(),
                        l.snapshot_point().0,
                        rd.snapshot.as_ref().map(|s| s.index),
                        rd.hard_state,
                        rd.entries.len(),
                        rd.entries.first().map(|e| (e.index, e.term)),
                    );
                }
                for p in &round.packets {
                    eprintln!(
                        "{:>9} n{id} → n{}: {:?} quiet {:?}",
                        self.now,
                        p.to,
                        p.msgs
                            .iter()
                            .map(|(g, m)| format!("g{g}:{}", short(&m.body)))
                            .collect::<Vec<_>>(),
                        p.quiet.iter().map(|q| q.group).collect::<Vec<_>>()
                    );
                }
            }
            let taken = n.node.take(&round);
            let Some(removed) = self.outcome(id, taken) else {
                return;
            };
            // ReadIndex's promise: the leader still led after the read was
            // asked — no leader of a later term elected before it.
            for (g, rd) in &round.groups {
                if !self.nodes[&id].node.apps.contains_key(g) {
                    continue;
                }
                for r in &rd.reads {
                    if let Some((asked, rg, term)) = self.workload.read_index_asked.remove(&r.ctx)
                        && let Some((&(_, later), at)) = self
                            .led
                            .range((rg, term + 1)..(rg + 1, 0))
                            .find(|(_, at)| **at < asked)
                    {
                        panic!(
                            "node {id} confirmed a read of group {rg} asked at {asked} in term {term}, \
                             but term {later}'s leader was elected at {at}"
                        );
                    }
                }
            }
            for o in removed {
                self.gone_here(id, o);
            }
            // (Sent once synced.)
            let now = self.now + sync;
            let groups: Vec<(GroupId, bool)> = round
                .groups
                .iter()
                .map(|(g, rd)| (*g, rd.snapshot.is_some()))
                .collect();
            for p in round.packets {
                self.stats.packets += 1;
                self.stats.messages += p.msgs.len() as u64;
                let stamp = self.nodes.get_mut(&id).expect("a node").node.stamp();
                self.net.send(now, Frame::Raft(p), stamp);
            }
            for &(g, installed) in &groups {
                let n = &self.nodes[&id];
                let Some(r) = n.node.raft(g) else {
                    continue;
                };
                let check = self
                    .checks
                    .entry(g)
                    .or_insert_with(|| Checker::with_base(INIT_INDEX));
                check.observe(r);
                if installed {
                    for e in &n.node.apps[&g].applied {
                        check.applied(id, e);
                    }
                }
                if r.role() == Role::Leader && !self.led.contains_key(&(g, r.term())) {
                    self.led.insert((g, r.term()), self.now);
                    self.stats.elections += 1;
                }
            }
            if !self.nodes[&id].apply_lag {
                for &(g, _) in &groups {
                    if !self.apply(id, g, usize::MAX) {
                        return;
                    }
                }
            }
            // A member needs a snapshot: one made now, of the range as it
            // is, and sent.
            for &(g, _) in &groups {
                let r = self
                    .nodes
                    .get_mut(&id)
                    .expect("a node")
                    .node
                    .send_snapshots(g);
                if self.outcome(id, r).is_none() {
                    return;
                }
            }
        }
    }

    /// Node `id`'s committed entries of group `g` applied to its store —
    /// up to `most` — its clients answered, its reads due served, a
    /// snapshot taken if it is time.  Whether the node is still up.
    fn apply(&mut self, id: NodeId, g: GroupId, most: usize) -> bool {
        let r = self.nodes.get_mut(&id).expect("a node").node.apply(g, most);
        self.outcome(id, r).is_some()
    }

    /// Group `g`'s member on node `id` removed: the clients waiting on it
    /// there are told the range is not here (CockroachDB answers so), and
    /// ask again where the routing says.
    fn gone_here(&mut self, id: NodeId, g: GroupId) {
        let waiting: Vec<(u64, u64)> = self
            .workload
            .clients
            .iter()
            .filter_map(|c| c.pending.as_ref().map(|p| (c.id, p)))
            .filter(|(_, p)| p.group == g && p.sent_to.contains(&id))
            .map(|(c, p)| (c, p.cmd.seq))
            .collect();
        for (client, seq) in waiting {
            self.moved(id, client, seq);
        }
    }

    /// A leader holding its lease while a leader of a later term of its
    /// group exists: the lease's promise broken (checked after every
    /// event; a node paused, or behind on its ticks after a pause, is not
    /// looked at — it serves nothing until it caught up).
    fn check_leases(&self) {
        if !self.checking {
            return;
        }
        let mut top: BTreeMap<GroupId, Term> = BTreeMap::new();
        for n in self.nodes.values() {
            for (g, r) in n.node.rafts() {
                if r.role() == Role::Leader {
                    let t = top.entry(g).or_insert(0);
                    *t = (*t).max(r.term());
                }
            }
        }
        for n in self.nodes.values() {
            if n.paused || n.next_tick + n.period <= self.now {
                continue;
            }
            for (g, r) in n.node.rafts() {
                if n.node.is_quiet(g) {
                    // Its lease clock is caught up when it wakes, before
                    // it serves anything.
                    continue;
                }
                let t = top.get(&g).copied().unwrap_or(0);
                assert!(
                    !(r.holds_lease() && r.term() < t),
                    "node {} holds a lease of group {g} in term {} while a leader of term {t} exists",
                    r.id(),
                    r.term()
                );
            }
        }
    }

    /// A node's ranges overlapping: two of its members holding the same
    /// key, as no store shared by a node's ranges may (checked after every
    /// event; members of ranges merged away are garbage, not looked at).
    fn check_ranges(&self) {
        if !self.checking {
            return;
        }
        for (id, n) in &self.nodes {
            let mut held: Vec<(&Descriptor, GroupId)> = n
                .node
                .apps
                .iter()
                .filter(|(g, a)| a.ready && !self.routing.merged.contains(g))
                .map(|(&g, a)| (&a.range().desc, g))
                .collect();
            held.sort_unstable_by(|a, b| a.0.start.cmp(&b.0.start));
            for w in held.windows(2) {
                assert!(
                    !crate::range::overlaps(w[0].0, w[1].0),
                    "node {id}: group {}'s {:?} overlaps group {}'s {:?}",
                    w[0].1,
                    w[0].0,
                    w[1].1,
                    w[1].0
                );
            }
        }
    }

    /// Node `id`'s ranges it leads closed every [`txn::CLOSE_EVERY`],
    /// [`txn::CLOSE_LAG`] behind its wall, as a host closes a range read
    /// in the past (§M25 G3) — here every range, while transactions run:
    /// an empty scan by no transaction, raising the range's floor on its
    /// every member.
    fn close_ranges(&mut self, id: NodeId) {
        let now = self.now;
        let (seq, last) = self.closers.entry(id).or_insert((0, 0));
        if now < *last + txn::CLOSE_EVERY {
            return;
        }
        *last = now;
        let n = self.nodes.get_mut(&id).expect("a node");
        let wall = n.node.wall();
        if wall <= txn::CLOSE_LAG {
            return;
        }
        let at = Hybrid::at(wall - txn::CLOSE_LAG);
        let led: Vec<(GroupId, Vec<u8>)> = n
            .node
            .apps
            .iter()
            .filter(|&(&g, a)| {
                g != crate::driver::SYSTEM
                    && a.ready
                    && !a.range().frozen
                    && a.range().floor.ts < at
                    && n.node.raft(g).is_some_and(|r| r.role() == Role::Leader)
            })
            .map(|(&g, a)| (g, a.range().desc.start.clone()))
            .collect();
        for (g, start) in led {
            *seq += 1;
            let cmd = Command {
                client: (1 << 62) | (0xFFFF_0000 + id),
                seq: *seq,
                op: Op::Txn(crate::mvcc::TxnOp::Scan {
                    start: start.clone(),
                    end: Some(start),
                    ts: at,
                    limit: at,
                    txn: None,
                    max: 1,
                }),
            };
            let _ = n.node.raft_mut(g).expect("a group").propose(cmd.encode());
        }
        self.drain(id);
    }

    /// Node `id`'s ranges it leads collected (gh #61) every
    /// [`txn::COLLECT_EVERY`], up to a threshold drawn from nothing to
    /// [`txn::COLLECT_LAG`] behind its wall — far closer than a server's,
    /// so transactions running and reads in the past meet it all the
    /// time —, a few keys and entries a command, as a node's collector
    /// proposes them.  With the oracle, behind the latest timestamp it
    /// gave a client: the walls say nothing of its.
    fn collect_ranges(&mut self, id: NodeId) {
        let now = self.now;
        let last = self.collected_at.entry(id).or_insert(0);
        if now < *last + txn::COLLECT_EVERY {
            return;
        }
        *last = now;
        let lag = self.rng.below(txn::COLLECT_LAG + 1);
        let given = self.highest_given();
        let n = self.nodes.get_mut(&id).expect("a node");
        let latest = match self.source {
            Source::Oracle => given.micros(),
            Source::Hlc { .. } => n.node.wall(),
        };
        if latest <= lag {
            return;
        }
        let at = Hybrid::at(latest - lag);
        let led: Vec<(GroupId, crate::range::Descriptor)> = n
            .node
            .apps
            .iter()
            .filter(|&(&g, a)| {
                g != crate::driver::SYSTEM
                    && a.ready
                    && !a.range().frozen
                    && n.node.raft(g).is_some_and(|r| r.role() == Role::Leader)
            })
            .map(|(&g, a)| (g, a.range().desc.clone()))
            .collect();
        for (g, d) in led {
            let found = n
                .node
                .db
                .read(|t| crate::mvcc::garbage(t, &d.start, d.end.as_deref(), at, 4, 64));
            // (A store's fault: met by the node's own next write.)
            let Ok(found) = found else { continue };
            // Records: settled ones removed, those found given to be, with
            // what this member's store shows of their writes.
            let mut sweep = self.sweep.borrow_mut();
            let records: Vec<_> = sweep.settled.extract_if(.., |r| d.contains(&r.0)).collect();
            if sweep.found.len() < 16 {
                let here: Vec<crate::range::Range> = n
                    .node
                    .apps
                    .values()
                    .filter(|a| a.ready)
                    .map(|a| a.range().clone())
                    .collect();
                for (anchor, txn, record) in found.records {
                    match record.status {
                        crate::mvcc::Status::Committed => {
                            sweep.ended.insert(txn, Some(record.ts));
                        }
                        crate::mvcc::Status::Aborted => {
                            sweep.ended.insert(txn, None);
                        }
                        _ => {}
                    }
                    let open = n.node.db.read(|t| {
                        crate::range::unresolved(t, &here, &record.writes, txn, record.ts)
                    });
                    let Ok(open) = open else { continue };
                    sweep.found.push(crate::txn::Old {
                        anchor,
                        txn,
                        record,
                        open,
                    });
                }
            }
            if found.keys.is_empty() && records.is_empty() {
                continue;
            }
            self.stats.records += records.len() as u64;
            let (seq, _) = self.closers.entry(id).or_insert((0, 0));
            *seq += 1;
            let cmd = Command {
                client: (1 << 62) | (0xFFFF_0000 + id),
                seq: *seq,
                op: Op::Txn(crate::mvcc::TxnOp::Collect {
                    start: d.start,
                    threshold: at,
                    keys: found.keys,
                    most: 3,
                    records,
                }),
            };
            if n.node
                .raft_mut(g)
                .expect("a group")
                .propose(cmd.encode())
                .is_ok()
            {
                self.stats.collections += 1;
            }
        }
        self.drain(id);
    }

    /// Runs one event (the earliest due: a packet, then a tick); whether
    /// there was one by `until`.
    pub fn step(&mut self, until: Micros) -> bool {
        let tick = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.paused)
            .map(|(&id, n)| (n.next_tick, id))
            .min();
        let msg = self.net.next_at();
        let next = match (tick, msg) {
            (Some((t, _)), Some(m)) => t.min(m),
            (Some((t, _)), None) => t,
            (None, Some(m)) => m,
            (None, None) => {
                // Every node paused, nothing on the way: time passes.
                self.now = self.now.max(until);
                return false;
            }
        };
        if next > until {
            self.now = until;
            return false;
        }
        // A node resumed after a pause catches up its ticks now (time
        // does not go back).
        self.now = self.now.max(next);
        if msg == Some(next) {
            // (None: it was lost, its link cut since it was sent.)
            let Some((p, stamp)) = self.net.pop(next) else {
                return true;
            };
            let (from, to) = p.ends();
            if self.nodes.get(&to).is_some_and(|n| !n.paused) {
                self.set_wall(to);
                let n = self.nodes.get_mut(&to).expect("a node");
                if !n.node.observe(from, stamp) {
                    self.stats.clock_refused += 1;
                    self.events(to);
                    return true;
                }
                // Its clock past every stamp it took (hybrid clocks: with
                // the oracle, one far ahead is not followed).
                assert!(
                    stamp == 0
                        || self.source == Source::Oracle
                        || n.node.hlc().last().raw() > stamp,
                    "n{to}'s clock not past n{from}'s stamp"
                );
                match p {
                    Frame::Raft(p) => {
                        let n = self.nodes.get_mut(&to).expect("a node");
                        let admitted = n.node.admit(p);
                        if let Some(p) = self.outcome(to, admitted) {
                            let n = self.nodes.get_mut(&to).expect("a node");
                            n.node.step(p);
                            self.drain(to);
                        }
                    }
                    Frame::Control { from, msg, .. } => {
                        let n = self.nodes.get_mut(&to).expect("a node");
                        let replies = n.node.control(from, msg);
                        for (r, m) in replies {
                            self.send_control(to, r, m);
                        }
                        self.drain(to);
                    }
                }
                self.check_leases();
                self.check_ranges();
            }
        } else if let Some((_, id)) = tick {
            self.set_wall(id);
            let n = self.nodes.get_mut(&id).expect("a node");
            n.next_tick += n.period;
            n.node.tick();
            self.drain(id);
            if self.closing && self.txn_clients() > 0 && matches!(self.source, Source::Hlc { .. }) {
                self.close_ranges(id);
            }
            if self.closing && self.collecting && self.txn_clients() > 0 {
                self.collect_ranges(id);
            }
            if self.nodes[&id].apply_lag {
                let lagging: Vec<GroupId> = self.nodes[&id]
                    .node
                    .apps
                    .iter()
                    // (Reads confirmed at an index applied already are
                    // served too: with nothing more to apply they waited
                    // forever — found by §M29 U5's timing.)
                    .filter(|(_, a)| !a.unapplied.is_empty() || !a.reads.is_empty())
                    .map(|(&g, _)| g)
                    .collect();
                for g in lagging {
                    if !self.apply(id, g, APPLY_PER_TICK) {
                        break;
                    }
                }
            }
            self.control_tick(id);
            self.check_leases();
            self.check_ranges();
        }
        true
    }

    /// Runs every event up to `until`.
    pub fn run_until(&mut self, until: Micros) {
        while self.step(until) {}
        self.check_logs();
    }

    /// Log matching over every pair of nodes, in every group.
    pub fn check_logs(&self) {
        if !self.checking {
            return;
        }
        for &g in &self.groups {
            let members: Vec<&Raft> = self.nodes.values().filter_map(|n| n.node.raft(g)).collect();
            for (i, a) in members.iter().enumerate() {
                for b in &members[i + 1..] {
                    Checker::logs_match(a, b);
                }
            }
        }
    }

    /// A command proposed to a group at random, where the proposer thinks
    /// its leader is (else at a node at random, following a node's hint):
    /// whether a leader took it.
    pub fn propose(&mut self) -> bool {
        let g = self.groups[self.rng.below(self.groups.len() as u64) as usize];
        self.propose_to(g)
    }

    /// A command proposed to group `g`: whether a leader took it.
    pub fn propose_to(&mut self, g: GroupId) -> bool {
        let ids = self.live();
        let target = self
            .client_target
            .get(&g)
            .copied()
            .filter(|t| ids.contains(t))
            .unwrap_or_else(|| ids[self.rng.below(ids.len() as u64) as usize]);
        self.next_command += 1;
        // A command a range reads (an unreadable one stops the node,
        // §M29 U3): a read through the log, of the simulator's own client.
        let command = crate::kv::Command {
            client: 1 << 62,
            seq: self.next_command,
            op: crate::kv::Op::Get {
                key: b"\xffsim-probe".to_vec(),
            },
        }
        .encode();
        let n = self.nodes.get_mut(&target).expect("a node");
        if n.paused || !n.node.has(g) {
            self.client_target.remove(&g);
            return false;
        }
        match n.node.raft_mut(g).expect("a group").propose(command) {
            Ok(_) => {
                self.stats.proposed += 1;
                self.drain(target);
                true
            }
            Err(e) => {
                match e.leader {
                    Some(l) => self.client_target.insert(g, l),
                    None => self.client_target.remove(&g),
                };
                false
            }
        }
    }

    /// Node `id` crashed and started again from what it persisted.
    pub fn restart(&mut self, id: NodeId) {
        self.stats.crashes += 1;
        if self.trace {
            eprintln!("{:>9} n{id} CRASH", self.now);
        }
        let n = self.nodes.get_mut(&id).expect("a node");
        n.fs.crash();
        n.node = boot(&n.fs, &n.setup, n.segment_limit, self.trace);
        n.last_stamp = Hybrid::ZERO;
        if self.checking
            && let Err(e) = self.check_store(id)
        {
            panic!("after a restart: {e}");
        }
        // Its clients' connections are gone.
        for c in &mut self.workload.clients {
            if let Some(p) = &mut c.pending {
                p.sent_to.retain(|&s| s != id);
            }
        }
        for (g, check) in &mut self.checks {
            check.restarted(id);
            // What it applied again at once: committed as far as its
            // persisted commit says (a leader's, its round cut short,
            // known to no one else yet).
            if let Some(r) = self.nodes[&id].node.raft(*g) {
                check.observe(r);
            }
            if let Some(app) = self.nodes[&id].node.apps.get(g) {
                for e in &app.applied {
                    check.applied(id, e);
                }
            }
        }
        self.drain(id);
    }

    /// A random fault: a link cut one way or both, a node cut off, a
    /// partition, a node paused or resumed, a crash, or everything healed.
    pub fn fault(&mut self) {
        self.stats.faults += 1;
        let ids = self.live();
        let pick = |r: &SplitMix64| ids[r.below(ids.len() as u64) as usize];
        match self.rng.below(11) {
            0 => {
                let (a, b) = (pick(&self.rng), pick(&self.rng));
                self.net.cut(a, b);
            }
            1 => {
                let (a, b) = (pick(&self.rng), pick(&self.rng));
                self.net.cut(a, b);
                self.net.cut(b, a);
            }
            2 => {
                let a = pick(&self.rng);
                for &b in &ids {
                    self.net.cut(a, b);
                    self.net.cut(b, a);
                }
            }
            3 => {
                // Two sides at random.
                let side: BTreeMap<NodeId, bool> =
                    ids.iter().map(|&i| (i, self.rng.below(2) == 0)).collect();
                for &a in &ids {
                    for &b in &ids {
                        if side[&a] != side[&b] {
                            self.net.cut(a, b);
                        }
                    }
                }
            }
            4 => {
                let a = pick(&self.rng);
                self.nodes.get_mut(&a).expect("a node").paused = true;
            }
            5 => {
                for n in self.nodes.values_mut() {
                    n.paused = n.stopped;
                }
            }
            6 => {
                let a = pick(&self.rng);
                self.restart(a);
            }
            7 => {
                // A crash at one of the disk's next operations, whatever
                // it is then.
                let a = pick(&self.rng);
                let at = 1 + self.rng.below(20);
                self.nodes[&a].fs.crash_after_ops(at);
            }
            8 => {
                // A leadership handed over (PLAN.md §M23 B1): a range the
                // node leads, to one of its voters, at random.
                let a = pick(&self.rng);
                let node = &mut self.nodes.get_mut(&a).expect("a node").node;
                let led: Vec<(GroupId, Vec<NodeId>)> = node
                    .rafts()
                    .filter(|(_, r)| r.role() == crate::core::Role::Leader)
                    .map(|(g, r)| (g, r.membership().voters.clone()))
                    .collect();
                if !led.is_empty() {
                    let (g, voters) = &led[self.rng.below(led.len() as u64) as usize];
                    let to = voters[self.rng.below(voters.len() as u64) as usize];
                    if let Some(r) = node.raft_mut(*g)
                        && r.transfer_leadership(to)
                    {
                        self.stats.transfers += 1;
                    }
                }
            }
            9 => {
                // A disk turning slow (PLAN.md §M23 B4) — one node's at a
                // time, a gray failure: its syncs, and so its packets, late
                // by 40 or 80 ms, through the settle too — under the
                // election timeout: a node a quorum needs (the outgoing
                // side of a joint membership, say) syncing slower than
                // that elects no one, in any Raft (etcd's tuning guide asks
                // for a timeout well past a sync and a round trip).  Or
                // every disk well again.  Only
                // with pre-vote: without it a node that cannot keep up
                // raises its term at each timeout and deposes leader after
                // leader (the disruption pre-vote is for, Ongaro's thesis
                // §9.6; servers run with it).
                if !self.template.pre_vote {
                    self.net.heal();
                    return;
                }
                let a = pick(&self.rng);
                let sync = [0, 40_000, 80_000][self.rng.below(3) as usize];
                for id in self.nodes.keys().copied().collect::<Vec<_>>() {
                    self.set_sync(id, if id == a { sync } else { 0 });
                }
            }
            _ => self.net.heal(),
        }
    }

    /// A run of `millis` of faults and proposals, as `seed` drew them.
    pub fn chaos(&mut self, millis: u64, faults_per_second: u64, proposals_per_second: u64) {
        self.closing = true;
        let end = self.now + millis * 1_000;
        let mut next_fault = self.now + self.exp(faults_per_second);
        let mut next_propose = self.now + self.exp(proposals_per_second);
        let mut next_replace = self.now + self.exp(self.replacements_per_second);
        let mut next_op = self.now + self.exp(self.kv_ops_per_second);
        let mut next_change = self.now + self.exp(self.range_changes_per_second);
        let mut next_time = self.now + self.exp(self.time_asks_per_second);
        let mut next_drive = self.now;
        let mut next_retry = self.now;
        let txns = self.txn_clients() > 0;
        let mut next_txn = self.now;
        while self.now < end {
            let until = next_time
                .min(if txns { next_txn } else { end })
                .min(next_fault)
                .min(next_propose)
                .min(next_replace)
                .min(next_op)
                .min(next_change)
                .min(next_drive)
                .min(next_retry)
                .min(end);
            self.run_until(until);
            if txns && self.now >= next_txn {
                self.txn_tick();
                next_txn = self.now + TICK / 10;
            }
            if self.now >= next_drive {
                self.reconfigure();
                next_drive = self.now + 5 * TICK;
            }
            if self.now >= next_change {
                self.start_change();
                next_change = self.now + self.exp(self.range_changes_per_second);
            }
            if self.now >= next_retry {
                self.retry_ops();
                self.retry_times();
                self.observe();
                next_retry = self.now + TICK;
            }
            if self.now >= next_time {
                self.ask_time();
                next_time = self.now + self.exp(self.time_asks_per_second);
            }
            if self.now >= next_op {
                self.kv_op();
                next_op = self.now + self.exp(self.kv_ops_per_second);
            }
            if self.now >= next_replace {
                self.start_replacement();
                next_replace = self.now + self.exp(self.replacements_per_second);
            }
            if self.now >= next_propose {
                self.propose();
                next_propose = self.now + self.exp(proposals_per_second);
            }
            if self.now >= next_fault {
                self.fault();
                next_fault = self.now + self.exp(faults_per_second);
            }
        }
    }

    /// A random interval for `per_second` events a second (uniform up to
    /// twice the mean: enough spread, no float).
    fn exp(&self, per_second: u64) -> Micros {
        if per_second == 0 {
            return Micros::MAX / 4;
        }
        1 + self.rng.below(2_000_000 / per_second)
    }

    /// Every fault healed, a calm network: every group must elect a
    /// leader, commit a new command and bring every node to it within
    /// `millis`.  The simulated time it took.
    pub fn settle(&mut self, millis: u64) -> Micros {
        self.closing = false;
        self.net.heal();
        self.net.faults = Faults::CALM;
        for n in self.nodes.values_mut() {
            n.paused = n.stopped;
        }
        let start = self.now;
        let deadline = start + millis * 1_000;
        let mut proposed: BTreeMap<GroupId, (Index, Term)> = BTreeMap::new();
        let mut done: BTreeSet<GroupId> = BTreeSet::new();
        let mut settled_groups = self.groups.clone();
        while self.now < deadline {
            self.run_until(self.now + TICK);
            self.reconfigure();
            self.observe();
            if self.replacing.is_some() || !self.driver_idle() {
                continue;
            }
            // The ranges split or merged meanwhile (the driver sizes
            // them, §M23 B3): every group looked at afresh.
            if self.groups != settled_groups {
                settled_groups.clone_from(&self.groups);
                done.clear();
                proposed.clear();
            }
            for g in self.groups.clone() {
                if done.contains(&g) {
                    continue;
                }
                let Some(l) = self.leader(g) else { continue };
                // Proposed to a leader since deposed, its entry replaced:
                // proposed again.
                if let Some(&(i, t)) = proposed.get(&g)
                    && self.nodes[&l].raft(g).log().term(i) != Some(t)
                {
                    proposed.remove(&g);
                }
                let Some(&(want, _)) = proposed.get(&g) else {
                    self.client_target.insert(g, l);
                    if self.propose_to(g) {
                        let log = self.nodes[&l].raft(g).log();
                        proposed.insert(g, (log.last_index(), log.last_term()));
                    }
                    continue;
                };
                let last = self.nodes[&l].raft(g).log().last_index();
                // Over its members: every node of its membership in
                // service.
                let m = self.nodes[&l].raft(g).membership().clone();
                let member = |id: &NodeId| {
                    m.voters.contains(id) || m.outgoing.contains(id) || m.learners.contains(id)
                };
                let converged = self
                    .nodes
                    .iter()
                    .filter(|(id, n)| !n.stopped && member(id))
                    .map(|(_, n)| n)
                    .all(|n| {
                        let (Some(r), Some(app)) = (n.node.raft(g), n.node.apps.get(&g)) else {
                            return false;
                        };
                        let log = r.log();
                        log.commit_index() >= want
                            && log.last_index() == last
                            && log.applied_index() == log.commit_index()
                            && app.unapplied.is_empty()
                    });
                if converged {
                    done.insert(g);
                }
            }
            if done.len() == self.groups.len() {
                self.check_logs();
                return self.now - start;
            }
        }
        let state: Vec<_> = self
            .groups
            .iter()
            .filter(|g| !done.contains(g))
            .take(3)
            .map(|&g| {
                let nodes: Vec<_> = self
                    .nodes
                    .values()
                    .filter_map(|n| {
                        let r = n.node.raft(g)?;
                        Some((
                            r.id(),
                            r.role(),
                            r.term(),
                            r.log().last_index(),
                            r.log().commit_index(),
                            n.node.is_quiet(g),
                            n.stopped,
                        ))
                    })
                    .collect();
                (g, nodes)
            })
            .collect();
        let driver = self.driver_node().map(|id| {
            (
                id,
                self.nodes[&id]
                    .node
                    .driver()
                    .and_then(|d| d.intent().cloned()),
            )
        });
        panic!(
            "no convergence in {millis} ms: {} groups not converged, e.g. {state:?}, replacing {:?}, the driver and its change {driver:?}",
            self.groups.len() - done.len(),
            self.replacing,
        );
    }

    /// The leader of group `g` of the highest term among the nodes in
    /// service.
    pub fn leader(&self, g: GroupId) -> Option<NodeId> {
        self.nodes
            .values()
            .filter(|n| !n.stopped)
            .filter_map(|n| n.node.raft(g))
            .filter(|r| r.role() == Role::Leader)
            .max_by_key(|r| r.term())
            .map(|r| r.id())
    }

    /// A node's replacement begun, if none is under way and the driver
    /// runs, settled: a new node started (it joins by its heartbeat), and
    /// a node in service decommissioned — or, with three voters or more,
    /// killed for good, to be found dead.
    pub fn start_replacement(&mut self) {
        if self.replacing.is_some() || !self.driver_idle() {
            return;
        }
        let live = self.live();
        let out = live[self.rng.below(live.len() as u64) as usize];
        let new = self.next_id;
        self.next_id += 1;
        self.add_node(new, &[]);
        let kill = self.replicas >= 3 && self.rng.below(2) == 0;
        if self.trace {
            let how = if kill { "killed" } else { "decommissioned" };
            eprintln!("{:>9} n{out} {how}, n{new} added", self.now);
        }
        if kill {
            let n = self.nodes.get_mut(&out).expect("a node");
            n.stopped = true;
            n.paused = true;
        }
        self.replacing = Some(Replace { out, new, kill });
        self.reconfigure();
    }

    /// The replacement under way followed: a decommission asked of the
    /// driver (again, if a driver since lost it); done once the node holds
    /// no replica and every range is placed by its rule — a node
    /// decommissioned then recorded gone, told so, every member let go,
    /// and stopped.
    fn reconfigure(&mut self) {
        let Some(r) = self.replacing else { return };
        let Some(d) = self.driver_node() else { return };
        let n = self.nodes.get_mut(&d).expect("a node");
        let driver = n.node.driver_mut().expect("a driver");
        if !r.kill {
            match driver.nodes().get(&r.out).map(|n| n.state) {
                Some(NodeState::Gone) => {}
                Some(NodeState::Decommissioning) => return,
                Some(NodeState::Active) | None => {
                    driver.request(Request::Decommission(r.out));
                    return;
                }
            }
        }
        if driver.holds(r.out) || !driver.placed() {
            return;
        }
        let n = self.nodes.get_mut(&r.out).expect("a node");
        if !r.kill && !n.node.left() {
            return;
        }
        n.stopped = true;
        n.paused = true;
        self.replacing = None;
        self.stats.replaced += 1;
        if self.trace {
            eprintln!("{:>9} n{} replaced by n{}", self.now, r.out, r.new);
        }
    }

    /// The group holding `key`, as the clients' routing says.
    fn group_of(&self, key: Key) -> GroupId {
        *self
            .meta
            .range(..=crate::range::key(key))
            .next_back()
            .expect("a range from the first key")
            .1
    }

    /// The node running the driver of the highest term, if any.
    fn driver_node(&self) -> Option<NodeId> {
        self.nodes
            .iter()
            .filter(|(_, n)| !n.stopped)
            .filter_map(|(&id, n)| n.node.driver().map(|d| (d.term(), id)))
            .max()
            .map(|(_, id)| id)
    }

    /// Whether a driver runs, nothing under way, the replicas and the
    /// leaderships even (as even as the localities let them be).
    pub fn driver_idle(&self) -> bool {
        self.driver_node().is_some_and(|id| {
            self.nodes[&id]
                .node
                .driver()
                .is_some_and(|d| d.is_idle() && d.balanced() && d.leaders_even())
        })
    }

    /// What the driver records, taken: the routing the checks go by, the
    /// clients' routing, the groups live; the splits and merges done
    /// counted.
    fn observe(&mut self) {
        let Some(id) = self.driver_node() else { return };
        let d = self.nodes[&id].node.driver().expect("a driver");
        let held = self.routing.history.len();
        if d.history().len() > held {
            for c in &d.history()[held..] {
                match c {
                    crate::range::Change::Split { .. } => {
                        self.stats.splits += 1;
                        self.stats.split_micros += self.now - self.change_started;
                    }
                    crate::range::Change::Merge { .. } => {
                        self.stats.merges += 1;
                        self.stats.merge_micros += self.now - self.change_started;
                    }
                }
                if self.trace {
                    eprintln!("{:>9} recorded {c:?}", self.now);
                }
            }
            self.routing.history = d.history().to_vec();
            self.routing.merged = d.merged();
        }
        self.meta = d
            .ranges()
            .values()
            .filter(|r| r.id != SYSTEM)
            .map(|r| (r.start.clone(), r.id))
            .collect();
        self.groups = d.ranges().keys().copied().collect();
    }

    /// A control message sent.
    fn send_control(&mut self, from: NodeId, to: NodeId, msg: Control) {
        let stamp = self.nodes.get_mut(&from).map_or(0, |n| n.node.stamp());
        self.net
            .send(self.now, Frame::Control { from, to, msg }, stamp);
    }

    /// Node `id`'s wall clock set `offset` microseconds off true time.
    /// Beyond the bound, the node's own timestamps are left out of
    /// [`check_timestamps`](Self::check_timestamps): every other node
    /// refuses its frames, so they reach no one.
    pub fn set_wall_offset(&mut self, id: NodeId, offset: i64) {
        let n = self.nodes.get_mut(&id).expect("a node");
        n.wall_offset = offset;
        n.wall_drift = 0;
        if let Source::Hlc { max_offset } = self.source
            && offset.unsigned_abs() > max_offset / 2
        {
            self.times.off.insert(id);
        }
    }

    /// Node `id`'s wall clock now, microseconds since the Unix epoch.
    fn wall(&self, id: NodeId) -> u64 {
        let n = &self.nodes[&id];
        let t = self.now as i64;
        (EPOCH as i64 + t + n.wall_offset + t / 1_000_000 * n.wall_drift) as u64
    }

    /// Node `id` found its clock off (§M21 T5): it stops, as a server
    /// does.
    fn clock_off(&mut self, id: NodeId) {
        let n = self.nodes.get_mut(&id).expect("a node");
        n.stopped = true;
        n.paused = true;
        self.stats.clock_stops += 1;
        if self.trace {
            eprintln!("{:>9} n{id} stops: its clock is off", self.now);
        }
    }

    /// Node `id` refused as too old for the cluster's level (§M29 U5): it
    /// stops, as a server does, until another build runs it.
    fn stop_too_old(&mut self, id: NodeId) {
        let n = self.nodes.get_mut(&id).expect("a node");
        n.stopped = true;
        n.paused = true;
        n.too_old = true;
        self.stats.too_old_stops += 1;
        if self.trace {
            eprintln!("{:>9} n{id} stops: too old for the cluster", self.now);
        }
    }

    /// Node `id` stopped and started again running another build (PLAN.md
    /// §M29 U6): `release`, and the newest level it reads — an upgrade,
    /// or a rollback, node by node.  One stopped as too old starts again.
    pub fn run_build(&mut self, id: NodeId, release: u64, reads: u32) {
        let n = self.nodes.get_mut(&id).expect("a node");
        n.setup.build.release = release;
        n.setup.build.reads = reads;
        if n.too_old {
            (n.too_old, n.stopped, n.paused) = (false, false, false);
        }
        if self.trace {
            eprintln!(
                "{:>9} n{id} runs release {release} (reads level {reads})",
                self.now
            );
        }
        self.restart(id);
    }

    /// The newest level node `id`'s build reads.
    pub fn reads(&self, id: NodeId) -> u32 {
        self.nodes[&id].setup.build.reads
    }

    /// The cluster's level as node `id` was last told it (0: not yet).
    pub fn level(&self, id: NodeId) -> u32 {
        self.nodes[&id].node.cluster_level()
    }

    /// Node `id` told its wall clock.
    fn set_wall(&mut self, id: NodeId) {
        let w = self.wall(id);
        self.nodes.get_mut(&id).expect("a node").node.set_wall(w);
    }

    /// Node `id`'s tick, for the driver: its heartbeat now and then, the
    /// driver's turn if it runs it.
    fn control_tick(&mut self, id: NodeId) {
        let live = self.live();
        let n = self.nodes.get_mut(&id).expect("a node");
        n.ticks += 1;
        if n.ticks.is_multiple_of(HEARTBEAT_TICKS)
            && let Some((to, msg)) = n.node.heartbeat()
        {
            // No driver known: a node at random asked.
            let to = to.unwrap_or_else(|| live[self.rng.below(live.len() as u64) as usize]);
            if to != id {
                self.send_control(id, to, msg);
            }
        }
        let n = self.nodes.get_mut(&id).expect("a node");
        let r = n.node.drive();
        if let Some(out) = self.outcome(id, r) {
            for (to, msg) in out {
                self.send_control(id, to, msg);
            }
            self.drain(id);
        }
    }

    /// A request for timestamps, from a live node at random (PLAN.md
    /// §M21 T1).
    pub fn ask_time(&mut self) {
        let live: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.stopped && !n.paused)
            .map(|(&id, _)| id)
            .collect();
        if live.is_empty() {
            return;
        }
        let id = live[self.rng.below(live.len() as u64) as usize];
        let count = [1, 1, 4, 100][self.rng.below(4) as usize];
        self.times.next += 1;
        let ask = self.times.next;
        self.times.out.insert(ask, (id, self.now, count));
        self.send_time(id, ask, count);
    }

    fn send_time(&mut self, id: NodeId, ask: u64, count: u32) {
        self.set_wall(id);
        let n = self.nodes.get_mut(&id).expect("a node");
        let r = n.node.ask_time(ask, count);
        self.events(id);
        if let Some((Some(to), msg)) = r {
            self.send_control(id, to, msg);
        }
        self.drain(id);
    }

    /// Requests for timestamps unanswered a while asked again, by the
    /// node that asked (if it is up).
    fn retry_times(&mut self) {
        let again: Vec<(u64, NodeId, u32)> = self
            .times
            .out
            .iter()
            .filter(|(_, (id, at, _))| {
                self.now >= at + RETRY
                    && self.nodes.get(id).is_some_and(|n| !n.stopped && !n.paused)
            })
            .map(|(&ask, &(id, _, count))| (ask, id, count))
            .collect();
        for (ask, id, count) in again {
            if self.now.is_multiple_of(3 * TICK) || self.rng.below(10) == 0 {
                self.send_time(id, ask, count);
            }
        }
    }

    /// Timestamps for request `ask` came to node `id`: kept for the
    /// checks; each node's rise checked at once.
    fn timestamps(&mut self, id: NodeId, ask: u64, first: Hybrid, count: u32) {
        let Some((asker, at, want)) = self.times.out.remove(&ask) else {
            // (Answered before: a request sent again, answered twice.)
            return;
        };
        assert_eq!(asker, id, "timestamps for n{asker}'s request came to n{id}");
        assert_eq!(count, want.max(1), "timestamps: as many as asked");
        let n = self.nodes.get_mut(&id).expect("a node");
        if let Source::Hlc { .. } = self.source {
            assert!(
                first > n.last_stamp,
                "n{id}'s clock went back: {first} after {}",
                n.last_stamp
            );
            n.last_stamp = first.plus(u64::from(count) - 1);
        }
        self.stats.timestamps += 1;
        self.times.done.push((at, self.now, first, count, id));
        self.txn_time(ask, first);
    }

    /// Every timestamp handed out checked (PLAN.md §M21 T1).
    ///
    /// - From the oracle: no two requests given the same timestamp, and
    ///   a request asked after another was answered given only higher
    ///   ones — the oracle's order is real time's, through driver
    ///   failovers, partitions and crashes.
    /// - From hybrid clocks: a request asked after another was answered
    ///   given timestamps no more than the bound on clock offset below
    ///   it — what the read uncertainty interval rests on.
    pub fn check_timestamps(&self) -> Result<(), String> {
        let mut done = self.times.done.clone();
        done.retain(|d| !self.times.off.contains(&d.4));
        // By when they were answered; then each request against the
        // highest answered before it was asked.
        done.sort_by_key(|d| d.1);
        let mut by_ask = done.clone();
        by_ask.sort_by_key(|d| d.0);
        let mut i = 0;
        let mut highest: Option<(Hybrid, Micros, NodeId)> = None;
        for &(asked, answered, first, _, id) in &by_ask {
            while i < done.len() && done[i].1 < asked {
                let (_, ans, f, c, n) = done[i];
                let last = f.plus(u64::from(c) - 1);
                if highest.is_none_or(|h| last > h.0) {
                    highest = Some((last, ans, n));
                }
                i += 1;
            }
            let Some((h, at, by)) = highest else { continue };
            let ok = match self.source {
                Source::Oracle => first > h,
                Source::Hlc { max_offset } => first.micros() + max_offset >= h.micros(),
            };
            if !ok {
                return Err(format!(
                    "timestamps out of real time's order ({:?}): n{id} asked at {asked} and was given {first} \
                     (answered at {answered}), but n{by} had been given {h} at {at}",
                    self.source
                ));
            }
        }
        if self.source == Source::Oracle {
            let mut spans: Vec<(Hybrid, u32)> = done.iter().map(|d| (d.2, d.3)).collect();
            spans.sort();
            for w in spans.windows(2) {
                if w[0].0.plus(u64::from(w[0].1)) > w[1].0 {
                    return Err(format!(
                        "the oracle handed out a timestamp twice: {} ×{} and {} ×{}",
                        w[0].0, w[0].1, w[1].0, w[1].1
                    ));
                }
            }
        }
        Ok(())
    }

    /// Requests for timestamps answered, and still out.
    pub fn time_asks(&self) -> (usize, usize) {
        (self.times.done.len(), self.times.out.len())
    }

    /// Every live node asks for timestamps, and must be answered within
    /// `millis` (after [`settle`](Self::settle): every node told where
    /// timestamps come from, a driver holding its lease).
    pub fn check_time_live(&mut self, millis: u64) -> Result<(), String> {
        let deadline = self.now + millis * 1_000;
        let live: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.stopped && !n.paused)
            .map(|(&id, _)| id)
            .collect();
        let mut asks = Vec::new();
        for id in live {
            self.times.next += 1;
            let ask = self.times.next;
            self.times.out.insert(ask, (id, self.now, 1));
            asks.push(ask);
            self.send_time(id, ask, 1);
        }
        while self.now < deadline {
            if asks.iter().all(|a| !self.times.out.contains_key(a)) {
                return Ok(());
            }
            self.run_until(self.now + TICK);
            self.reconfigure();
            self.observe();
            self.retry_times();
        }
        let left: Vec<_> = asks
            .iter()
            .filter_map(|a| self.times.out.get(a))
            .map(|o| o.0)
            .collect();
        Err(format!(
            "no timestamps within {millis} ms for nodes {left:?}"
        ))
    }

    /// A split or a merge asked of the driver, if it runs, nothing is
    /// under way and no replacement: a range split at a key at random (at
    /// most one past the clients' keys), or two neighbours merged.
    pub fn start_change(&mut self) {
        if self.replacing.is_some() || !self.driver_idle() {
            return;
        }
        let Some(d) = self.driver_node() else { return };
        let ranges: Vec<(Vec<u8>, GroupId)> =
            self.meta.iter().map(|(k, &g)| (k.clone(), g)).collect();
        let request = if ranges.len() < 2 || self.rng.below(2) == 0 {
            let i = self.rng.below(ranges.len() as u64) as usize;
            let (start, left) = ranges[i].clone();
            let end = ranges.get(i + 1).map(|r| r.0.clone());
            let from = key_number(&start).unwrap_or(0);
            let at = from
                + 1
                + self
                    .rng
                    .below(self.workload.keys.saturating_sub(from).max(1));
            if end.is_some_and(|e| key(at) >= e) {
                return;
            }
            if self.trace {
                eprintln!("{:>9} split g{left} at {at}", self.now);
            }
            Request::Split {
                range: left,
                at: key(at),
            }
        } else {
            let i = self.rng.below(ranges.len() as u64 - 1) as usize;
            if self.trace {
                eprintln!(
                    "{:>9} merge g{} into g{}",
                    self.now,
                    ranges[i + 1].1,
                    ranges[i].1
                );
            }
            Request::Merge { left: ranges[i].1 }
        };
        let n = self.nodes.get_mut(&d).expect("a node");
        n.node.driver_mut().expect("a driver").request(request);
        self.change_started = self.now;
    }

    /// An idle client, if any, calls its next operation: a put, a swap
    /// from what it last saw the key hold, or a read.
    pub fn kv_op(&mut self) {
        let idle: Vec<usize> = (0..self.workload.clients.len())
            .filter(|&i| self.workload.clients[i].pending.is_none())
            .collect();
        if idle.is_empty() {
            return;
        }
        let i = idle[self.rng.below(idle.len() as u64) as usize];
        let key = self.rng.below(self.workload.keys);
        let group = self.group_of(key);
        let roll = self.rng.below(10);
        let w = &mut self.workload;
        let mode = w.modes[self.rng.below(w.modes.len() as u64) as usize];
        let c = &mut w.clients[i];
        c.seq += 1;
        // Unique: a value read names the write it came from.
        let value = c.id * 1_000_000 + c.seq;
        let k = crate::range::key(key);
        let (op, reg) = match c.seen.get(&key) {
            _ if roll < 4 => (
                Op::Put {
                    key: k,
                    value: value_bytes(value),
                },
                RegisterOp::Write(value),
            ),
            Some(&from) if roll < 6 => (
                Op::Cas {
                    key: k,
                    from: Some(value_bytes(from)),
                    to: Some(value_bytes(value)),
                },
                RegisterOp::Cas(from, value),
            ),
            Some(_) if roll == 6 => (Op::Delete { key: k }, RegisterOp::Delete),
            _ => (Op::Get { key: k }, RegisterOp::Read),
        };
        let cmd = Command {
            client: c.id,
            seq: c.seq,
            op,
        };
        w.history.push((
            key,
            Operation {
                call: self.now,
                ret: None,
                op: reg,
            },
        ));
        c.pending = Some(Pending {
            op: w.history.len() - 1,
            cmd,
            key,
            group,
            sent_to: Vec::new(),
            retry_at: 0,
            mode,
        });
        self.send_op(i);
    }

    /// Clients that waited too long send their command again.
    fn retry_ops(&mut self) {
        for i in 0..self.workload.clients.len() {
            let due = self.workload.clients[i]
                .pending
                .as_ref()
                .is_some_and(|p| p.retry_at <= self.now);
            if due {
                self.send_op(i);
            }
        }
    }

    /// Client `i`'s command sent where it thinks its group's leader is
    /// (else to a node at random): a read asked by ReadIndex or served by
    /// the lease, or a command proposed.  A node that does not lead names
    /// the one it heard of, tried at the next tick.
    fn send_op(&mut self, i: usize) {
        let ids = self.live();
        let Some(key) = self.workload.clients[i].pending.as_ref().map(|p| p.key) else {
            return;
        };
        let g = self.group_of(key);
        let c = &mut self.workload.clients[i];
        let Some(p) = c.pending.as_mut() else { return };
        p.group = g;
        let target = c
            .target
            .get(&g)
            .copied()
            .filter(|t| ids.contains(t))
            .unwrap_or_else(|| ids[self.rng.below(ids.len() as u64) as usize]);
        p.retry_at = self.now + RETRY;
        let (cmd, mode) = (p.cmd.clone(), p.mode);
        let n = self.nodes.get_mut(&target).expect("a node");
        if n.paused {
            // Lost: it answers nothing until the client tries again.
            c.target.remove(&g);
            return;
        }
        if !n.node.has(g) {
            // Not here (yet: the split not applied there): it says so, and
            // the client tries elsewhere at the next tick.
            c.target.remove(&g);
            p.retry_at = self.now + TICK;
            return;
        }
        p.sent_to.push(target);
        let refused = match &cmd.op {
            Op::Get { key } if mode != ReadMode::Log => {
                let ctx = self.workload.next_ctx;
                self.workload.next_ctx += 1;
                n.node.ask_read(ctx, c.id, cmd.seq, key.clone());
                let lease = if mode == ReadMode::Lease {
                    n.node.lease_read(g, ctx)
                } else {
                    Ok(false)
                };
                if !matches!(lease, Ok(false)) {
                    self.stats.lease_reads += 1;
                    // (A crash meanwhile: the read is lost with it.)
                    let _ = self.outcome(target, lease);
                    None
                } else {
                    self.stats.index_reads += 1;
                    let raft = n.node.raft_mut(g).expect("a group");
                    self.workload
                        .read_index_asked
                        .insert(ctx, (self.now, g, raft.term()));
                    raft.read_index(ctx).err()
                }
            }
            _ => n
                .node
                .raft_mut(g)
                .expect("a group")
                .propose(cmd.encode())
                .err(),
        };
        let c = &mut self.workload.clients[i];
        match refused {
            Some(e) => {
                match e.leader {
                    Some(l) => c.target.insert(g, l),
                    None => c.target.remove(&g),
                };
                if let Some(p) = c.pending.as_mut() {
                    p.sent_to.retain(|&s| s != target);
                    p.retry_at = self.now + TICK;
                }
            }
            None => self.drain(target),
        }
    }

    /// Node `id` answers a client's `seq`-th command with `out`: taken if
    /// the client still waits for it there.
    fn answer(&mut self, id: NodeId, client: u64, seq: u64, out: crate::kv::Out) {
        let w = &mut self.workload;
        let Some(c) = w.clients.iter_mut().find(|c| c.id == client) else {
            return;
        };
        let Some(p) = &c.pending else { return };
        if p.cmd.seq != seq || !p.sent_to.contains(&id) {
            return;
        }
        w.history[p.op].1.ret = Some((self.now, number(out.clone())));
        let key = p.key;
        let held = match &p.cmd.op {
            Op::Put { value, .. } => Some(value.clone()),
            Op::Cas { from, to, .. } if out == *from => to.clone(),
            Op::Cas { .. } | Op::Get { .. } | Op::Delete { .. } | Op::Batch { .. } | Op::Txn(_) => {
                out
            }
        };
        match number(held) {
            Some(v) => c.seen.insert(key, v),
            None => c.seen.remove(&key),
        };
        c.target.insert(p.group, id);
        c.pending = None;
        self.stats.ops += 1;
    }

    /// Node `id` refuses a client's `seq`-th command: its range does not
    /// hold the key (now) — asked again where the routing says, at the
    /// next tick.
    fn moved(&mut self, id: NodeId, client: u64, seq: u64) {
        let Some(c) = self.workload.clients.iter_mut().find(|c| c.id == client) else {
            return;
        };
        let Some(p) = c.pending.as_mut() else { return };
        if p.cmd.seq != seq || !p.sent_to.contains(&id) {
            return;
        }
        p.sent_to.retain(|&s| s != id);
        p.retry_at = self.now + TICK;
        c.target.remove(&p.group);
        self.stats.moved += 1;
    }

    /// Whether node `id`'s store agrees with its ranges: every range it
    /// holds is a member's of the node, as that member's state machine
    /// has it (descriptor, frozen or not, the last entry applied), and
    /// every member holding a range holds it there; and every key of the
    /// store lies in one of its ranges (none left behind by a range
    /// removed, nor shared).
    pub fn check_store(&self, id: NodeId) -> Result<(), String> {
        let n = &self.nodes[&id];
        let held = n
            .node
            .db
            .read(|t| {
                let mut held = Vec::new();
                for g in crate::range::stored(t)? {
                    held.push(crate::range::load(t, g)?.expect("listed"));
                }
                let keys = t
                    .scan(
                        std::ops::Bound::Included(&[0x01][..]),
                        std::ops::Bound::Unbounded,
                    )?
                    .map(|kv| kv.map(|(k, _)| k))
                    .collect::<nucleus_kv::Result<Vec<_>>>()?;
                // Versions, intents, marks and records: of a key in a
                // range too (§M21).
                let mut keys = keys;
                for (k, _) in crate::mvcc::entries(t, b"", None)? {
                    keys.push(crate::mvcc::key_of(&k).expect("an entry's key"));
                }
                Ok((held, keys))
            })
            .map_err(|e| format!("node {id}: the store unreadable: {e}"));
        let (held, keys) = held?;
        for s in &held {
            let g = s.range.id();
            match n.node.apps.get(&g) {
                Some(a) if a.ready && *a.range() == s.range && a.index == s.applied => {}
                a => {
                    return Err(format!(
                        "node {id}: the store holds range {g} as {:?} applied to {}, its member {:?}",
                        s.range,
                        s.applied,
                        a.map(|a| (a.range.clone(), a.index))
                    ));
                }
            }
        }
        for (g, _) in n.node.apps.iter().filter(|(_, a)| a.ready) {
            if !held.iter().any(|s| s.range.id() == *g) {
                return Err(format!("node {id}: group {g}'s range not in the store"));
            }
        }
        let mut spans: Vec<&Descriptor> = held.iter().map(|s| &s.range.desc).collect();
        spans.sort_unstable_by(|a, b| a.start.cmp(&b.start));
        for w in spans.windows(2) {
            if crate::range::overlaps(w[0], w[1])
                && ![w[0].id, w[1].id]
                    .iter()
                    .any(|g| self.routing.merged.contains(g))
            {
                return Err(format!(
                    "node {id}: the store's ranges {:?} and {:?} overlap",
                    w[0], w[1]
                ));
            }
        }
        for k in keys {
            if !spans.iter().any(|d| d.contains(&k)) {
                return Err(format!(
                    "node {id}: key {k:?} in the store, in none of its ranges"
                ));
            }
        }
        Ok(())
    }

    /// Every node's store checked ([`check_store`](Self::check_store)),
    /// and the members of a range that applied as far hold the same:
    /// keys, sessions, descriptor (the state machine's safety, on the
    /// store).
    pub fn check_stores(&self) -> Result<(), String> {
        let mut seen: BTreeMap<(GroupId, Index), (NodeId, Image)> = BTreeMap::new();
        for (&id, n) in self.nodes.iter().filter(|(_, n)| !n.stopped) {
            self.check_store(id)?;
            for (&g, a) in n.node.apps.iter().filter(|(_, a)| a.ready) {
                let image = n
                    .node
                    .db
                    .read(|t| Image::read(t, g))
                    .map_err(|e| format!("node {id}: the store unreadable: {e}"))?
                    .expect("held");
                match seen.get(&(g, a.index)) {
                    Some((other, theirs)) if *theirs != image => {
                        return Err(format!(
                            "group {g} at index {}: node {id} holds {image:?}, node {other} {theirs:?}",
                            a.index
                        ));
                    }
                    Some(_) => {}
                    None => {
                        seen.insert((g, a.index), (id, image));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether what the clients saw is linearizable, key by key (a
    /// register each): else the key, and its history.
    pub fn check_linearizable(&self) -> Result<(), String> {
        let mut by_key: BTreeMap<Key, Vec<Operation<RegisterOp, Out>>> = BTreeMap::new();
        for (key, op) in &self.workload.history {
            by_key.entry(*key).or_default().push(op.clone());
        }
        for (key, ops) in by_key {
            if let Err(prefix) = crate::linearizable::check(&Register(None), &ops) {
                let mut report = format!(
                    "key {key} not linearizable; {} operations, the longest linearizable prefix {:?}; history:\n",
                    ops.len(),
                    prefix
                );
                for (i, o) in ops.iter().enumerate() {
                    report.push_str(&format!(
                        "  {i}: {:?} called {} returned {:?}\n",
                        o.op, o.call, o.ret
                    ));
                }
                return Err(report);
            }
        }
        Ok(())
    }

    /// The clients' keys: 0 up to `n` (the seed draws one to three).
    pub fn set_keys(&mut self, n: u64) {
        self.workload.keys = n.max(1);
    }

    /// How long each answered operation took, from call to answer.
    pub fn latencies(&self) -> Vec<Micros> {
        self.workload
            .history
            .iter()
            .filter_map(|(_, o)| o.ret.map(|(at, _)| at - o.call))
            .collect()
    }

    /// The clients' operations called, and answered.
    pub fn kv_ops(&self) -> (usize, usize) {
        let h = &self.workload.history;
        (h.len(), h.iter().filter(|(_, o)| o.ret.is_some()).count())
    }

    /// The commands committed, every group's, in group order (each
    /// group's nodes agree: checked).
    pub fn commands(&self) -> Vec<Vec<u8>> {
        self.checks
            .values()
            .flat_map(|c| c.committed())
            .filter_map(|e| match &e.kind {
                Kind::Command(c) => Some(c.clone()),
                Kind::Noop | Kind::Membership(_) => None,
            })
            .collect()
    }

    /// The groups quiesced on the nodes in service, summed.
    pub fn quiet_groups(&self) -> usize {
        self.nodes
            .values()
            .filter(|n| !n.stopped)
            .map(|n| n.node.quiet_groups())
            .sum()
    }
}
