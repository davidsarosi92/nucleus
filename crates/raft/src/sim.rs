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
//! Each node is a [`MultiNode`]: a member of every group of the cluster
//! (one, or many — multi-raft), all persisted in one log with one sync a
//! round, their messages packed one packet a destination, idle groups
//! quiesced (by seed).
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
//! Clients of a key-value store ([`crate::kv`]) run through it all, each
//! key in one group: each client a command at a time — puts,
//! compare-and-swaps, reads by ReadIndex, by lease or through the log, as
//! the seed says — sent where the client thinks the key's leader is, sent
//! again elsewhere when no answer comes.  Every call and answer is
//! recorded at its simulated time, and [`Cluster::check_linearizable`]
//! checks the history, key by key.  The promises reads rest on are
//! checked after every event: no leader holds its lease while a leader of
//! a later term exists; no read is confirmed if a leader of a later term
//! was elected before it was asked.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use std::path::Path;
use std::sync::Arc;

use nucleus_platform::sim::{CrashMode, SimFs};
use nucleus_platform::{Rng, SplitMix64};

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Key, Kv, Op, Out, Value};
use crate::linearizable::{Operation, Register, RegisterOp};
use crate::multi::{GroupId, MultiNode, Packet};
use crate::{Config, Entry, Index, Kind, Log, LogStore, Membership, NodeId, Raft, Role, Term};

/// Where a node keeps its Raft log on its file system.
const DIR: &str = "/raft";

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
    queue: BTreeMap<(Micros, u64), Packet>,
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

    /// `p` sent at `now`.
    pub fn send(&mut self, now: Micros, p: Packet) {
        self.sent += 1;
        if self.cut.contains(&(p.from, p.to)) || self.rng.chance_ppm(self.faults.loss_ppm) {
            self.lost += 1;
            return;
        }
        if self.rng.chance_ppm(self.faults.duplicate_ppm) {
            let at = now + self.delay();
            self.seq += 1;
            self.queue.insert((at, self.seq), p.clone());
        }
        let at = now + self.delay();
        self.seq += 1;
        self.queue.insert((at, self.seq), p);
    }

    /// When the next packet arrives.
    pub fn next_at(&self) -> Option<Micros> {
        self.queue.keys().next().map(|k| k.0)
    }

    /// The next packet due by `now` (lost if its link was cut since).
    pub fn pop(&mut self, now: Micros) -> Option<Packet> {
        loop {
            let (&k, _) = self.queue.iter().next()?;
            if k.0 > now {
                return None;
            }
            let p = self.queue.remove(&k).expect("just seen");
            if self.cut.contains(&(p.from, p.to)) {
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

/// A group's state machine on a node.
#[derive(Debug, Default)]
pub struct App {
    /// Every entry applied, in order (a snapshot holds them all).
    pub applied: Vec<Entry>,
    /// The key-value store they make.
    pub kv: Kv,
    /// Entries committed and handed out, not yet applied.
    unapplied: VecDeque<Entry>,
    /// Reads confirmed, waiting for their index to be applied: (index,
    /// the read's context).
    reads: Vec<(Index, u64)>,
}

impl App {
    fn of(applied: Vec<Entry>) -> Self {
        let kv = kv_of(&applied);
        Self {
            applied,
            kv,
            ..Self::default()
        }
    }

    /// The last entry applied.
    fn applied_index(&self) -> Index {
        self.applied.last().map_or(0, |e| e.index)
    }
}

/// A node as the simulator runs it.
#[derive(Debug)]
pub struct SimNode {
    /// Its groups.
    pub node: MultiNode,
    /// Its groups' state machines.
    pub apps: BTreeMap<GroupId, App>,
    /// Stopped: no ticks, packets to it lost (a process paused).
    pub paused: bool,
    /// Removed from the groups and shut down for good.
    pub stopped: bool,
    next_tick: Micros,
    /// Its clock's tick, a little off the others'.
    period: Micros,
    /// Its disk: what was synced survives a crash.
    pub fs: SimFs,
    cfg: Config,
    /// A snapshot once this many entries were applied past the last.
    compact_every: u64,
    segment_limit: u64,
    /// Applies at its ticks, at most [`APPLY_PER_TICK`] entries each, not
    /// at once (as a state machine on a thread of its own lags).
    apply_lag: bool,
}

impl SimNode {
    /// Its member of group `g`.
    pub fn raft(&self, g: GroupId) -> &Raft {
        self.node.raft(g).expect("a group of the node")
    }
}

/// The store as `entries` leave it.
fn kv_of(entries: &[Entry]) -> Kv {
    let mut kv = Kv::default();
    for e in entries {
        if let Kind::Command(c) = &e.kind
            && let Some(c) = Command::decode(c)
        {
            kv.apply(&c);
        }
    }
    kv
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
    }
}

/// A state machine's entries as a snapshot's data.
fn encode_state(entries: &[Entry]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(u32::try_from(entries.len()).expect("fewer"));
    for e in entries {
        w.entry(e);
    }
    w.0
}

fn decode_state(data: &[u8]) -> Vec<Entry> {
    let mut r = Reader::new(data);
    let n = r.u32().expect("a snapshot");
    (0..n)
        .map(|_| r.entry().expect("a snapshot's entry"))
        .collect()
}

/// Group `g`'s member's setup on a node set up by `cfg`.
fn group_config(cfg: &Config, g: GroupId) -> Config {
    let mut c = cfg.clone();
    c.seed = cfg.seed.wrapping_mul(7_919).wrapping_add(g);
    c
}

/// A node started from what its disk holds: its groups (`groups`, each
/// from its persisted state or new) and their state machines.  A crash
/// scheduled on the disk may strike while it reads: then again.
fn boot(
    fs: &SimFs,
    cfg: &Config,
    groups: &[GroupId],
    limit: u64,
    quiescence: bool,
) -> (MultiNode, BTreeMap<GroupId, App>) {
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
        let states = store.groups().clone();
        let mut node = MultiNode::new(cfg.id, store, cfg.election_ticks, quiescence);
        let mut apps = BTreeMap::new();
        for &g in groups {
            let st = states.get(&g).cloned().unwrap_or_default();
            let point = st.snapshot.as_ref().map_or((0, 0), |s| (s.index, s.term));
            let applied = st
                .snapshot
                .as_ref()
                .map_or_else(Vec::new, |s| decode_state(&s.data));
            let log = Log::restore(point, st.entries, st.hard.commit, point.0);
            node.add(
                g,
                Raft::new(group_config(cfg, g), st.hard, log, st.snapshot),
            );
            apps.insert(g, App::of(applied));
        }
        return (node, apps);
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
}

impl Checker {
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
            for i in seen.max(r.log().snapshot_point().0) + 1..=commit {
                let e = r.log().entry(i).expect("a committed entry is held");
                match self.committed.get((i - 1) as usize) {
                    Some(c) => assert_eq!(c, e, "node {id} committed another entry at {i}"),
                    None => {
                        assert_eq!(
                            i,
                            self.committed.len() as Index + 1,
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
            self.committed.get((e.index - 1) as usize),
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
    /// Packets sent between nodes.
    pub packets: u64,
    /// Raft messages they carried.
    pub messages: u64,
    /// Rounds (each one sync of a node's log, if it had anything).
    pub rounds: u64,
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
    /// Reads asked, by context: the client's index and its command.
    asked: BTreeMap<u64, (usize, u64, Key)>,
    /// Reads asked by ReadIndex, by context: when, the group, and the
    /// leader's term.
    read_index_asked: BTreeMap<u64, (Micros, GroupId, Term)>,
    next_ctx: u64,
}

/// Entries a lagging state machine applies a tick.
const APPLY_PER_TICK: usize = 4;

/// A client sends its command again after this long without an answer.
const RETRY: Micros = 30 * TICK;

/// A voter's replacement under way, in every group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Replace {
    out: NodeId,
    new: NodeId,
    /// The new node added as a learner and caught up everywhere: now
    /// swapped in.
    swapping: bool,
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
    /// The groups' voters as the last finished change left them.
    voters: Vec<NodeId>,
    replacing: Option<Replace>,
    /// Voters replaced a second, in [`chaos`](Self::chaos) (0: none).
    pub replacements_per_second: u64,
    /// Clients' operations a second, in [`chaos`](Self::chaos).
    pub kv_ops_per_second: u64,
    workload: Workload,
    groups: Vec<GroupId>,
    /// Idle groups quiesce.
    pub quiescence: bool,
    /// The checks across nodes after every event (the lease's, log
    /// matching) — off only to measure what the nodes cost.
    pub checking: bool,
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
        let groups: Vec<GroupId> = (1..=groups).collect();
        let mut c = Self {
            nodes: BTreeMap::new(),
            net: Net::new(seed ^ 0x4E45_5400, faults),
            now: 0,
            checks: groups.iter().map(|&g| (g, Checker::default())).collect(),
            stats: Stats::default(),
            rng,
            client_target: BTreeMap::new(),
            next_command: 0,
            led: BTreeMap::new(),
            trace: std::env::var_os("NUCLEUS_SIM_TRACE").is_some(),
            template,
            disk,
            seed,
            next_id: n + 1,
            voters: voters.clone(),
            replacing: None,
            replacements_per_second: 0,
            kv_ops_per_second: 0,
            workload,
            groups,
            quiescence,
            checking: true,
        };
        for &id in &voters {
            c.add_node(id, &voters);
        }
        c
    }

    /// Idle groups quiesce (or not, from now).
    pub fn set_quiescence(&mut self, on: bool) {
        self.quiescence = on;
        for n in self.nodes.values_mut() {
            n.node.set_quiescence(on);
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
        let (node, apps) = boot(
            &fs,
            &cfg,
            &self.groups,
            self.disk.segment_limit,
            self.quiescence,
        );
        self.nodes.insert(
            id,
            SimNode {
                node,
                apps,
                paused: false,
                stopped: false,
                next_tick: self.now + self.rng.below(period),
                period,
                fs,
                cfg,
                compact_every: self.disk.compact_every,
                segment_limit: self.disk.segment_limit,
                apply_lag: self.disk.apply_lag,
            },
        );
    }

    /// The nodes still in service (not removed).
    fn live(&self) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter(|(_, n)| !n.stopped)
            .map(|(&id, _)| id)
            .collect()
    }

    /// Hands out what node `id` has ready, round by round: persisted,
    /// sent, applied.
    fn drain(&mut self, id: NodeId) {
        loop {
            let n = self.nodes.get_mut(&id).expect("a node");
            if !n.node.has_ready() {
                break;
            }
            let before = n.node.store().rewrites();
            let Ok(round) = n.node.round() else {
                // Nothing of this round may be taken as durable: no
                // packet goes, the node stops — and starts again.
                self.restart(id);
                return;
            };
            self.stats.rewrites += n.node.store().rewrites() - before;
            self.stats.rounds += 1;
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
            for (g, rd) in &round.groups {
                let app = n.apps.get_mut(g).expect("an app a group");
                if let Some(s) = &rd.snapshot {
                    app.applied = decode_state(&s.data);
                    app.kv = kv_of(&app.applied);
                    app.unapplied.clear();
                    self.stats.installs += 1;
                }
                app.unapplied.extend(rd.committed.iter().cloned());
                app.reads.extend(rd.reads.iter().map(|r| (r.index, r.ctx)));
                // ReadIndex's promise: the leader still led after the
                // read was asked — no leader of a later term elected
                // before it.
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
            let now = self.now;
            for p in round.packets {
                self.stats.packets += 1;
                self.stats.messages += p.msgs.len() as u64;
                self.net.send(now, p);
            }
            let groups: Vec<(GroupId, bool)> = round
                .groups
                .iter()
                .map(|(g, rd)| (*g, rd.snapshot.is_some()))
                .collect();
            for &(g, installed) in &groups {
                let n = &self.nodes[&id];
                let r = n.raft(g);
                let check = self.checks.get_mut(&g).expect("a checker a group");
                check.observe(r);
                if installed {
                    for e in &n.apps[&g].applied {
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
        }
    }

    /// Node `id`'s committed entries of group `g` applied to its store —
    /// up to `most` — its clients answered, its reads due served, a
    /// snapshot taken if it is time.  Whether the node is still up.
    fn apply(&mut self, id: NodeId, g: GroupId, most: usize) -> bool {
        let n = self.nodes.get_mut(&id).expect("a node");
        let app = n.apps.get_mut(&g).expect("an app a group");
        let take = most.min(app.unapplied.len());
        let entries: Vec<Entry> = app.unapplied.drain(..take).collect();
        let mut answers = Vec::new();
        for e in &entries {
            if let Kind::Command(c) = &e.kind
                && let Some(c) = Command::decode(c)
                && let Some(out) = app.kv.apply(&c)
            {
                answers.push((c.client, c.seq, out));
            }
        }
        app.applied.extend(entries.iter().cloned());
        let check = &self.checks[&g];
        for e in &entries {
            check.applied(id, e);
        }
        for (client, seq, out) in answers {
            self.answer(id, client, seq, out);
        }
        self.serve_reads(id, g);
        self.compact(id, g)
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
            let Some(p) = self.net.pop(next) else {
                return true;
            };
            let to = p.to;
            if let Some(n) = self.nodes.get_mut(&to)
                && !n.paused
            {
                n.node.step(p);
                self.drain(to);
                self.check_leases();
            }
        } else if let Some((_, id)) = tick {
            let n = self.nodes.get_mut(&id).expect("a node");
            n.next_tick += n.period;
            n.node.tick();
            self.drain(id);
            if self.nodes[&id].apply_lag {
                let lagging: Vec<GroupId> = self.nodes[&id]
                    .apps
                    .iter()
                    .filter(|(_, a)| !a.unapplied.is_empty())
                    .map(|(&g, _)| g)
                    .collect();
                for g in lagging {
                    if !self.apply(id, g, APPLY_PER_TICK) {
                        break;
                    }
                }
            }
            self.check_leases();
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
        let ids: Vec<_> = self.nodes.keys().copied().collect();
        for &g in &self.groups {
            for (i, a) in ids.iter().enumerate() {
                for b in &ids[i + 1..] {
                    Checker::logs_match(self.nodes[a].raft(g), self.nodes[b].raft(g));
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
        let command = self.next_command.to_be_bytes().to_vec();
        let n = self.nodes.get_mut(&target).expect("a node");
        if n.paused {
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
        let quiescence = self.quiescence;
        let n = self.nodes.get_mut(&id).expect("a node");
        n.fs.crash();
        let (node, apps) = boot(&n.fs, &n.cfg, &self.groups, n.segment_limit, quiescence);
        n.node = node;
        n.apps = apps;
        // Its clients' connections are gone.
        for c in &mut self.workload.clients {
            if let Some(p) = &mut c.pending {
                p.sent_to.retain(|&s| s != id);
            }
        }
        for (g, check) in &mut self.checks {
            check.restarted(id);
            for e in &self.nodes[&id].apps[g].applied {
                check.applied(id, e);
            }
        }
        self.drain(id);
    }

    /// A snapshot of node `id`'s state machine of group `g` once enough
    /// was applied past the last: persisted, then the log compacted.
    /// Whether the node is still up (a crash may strike while it writes).
    fn compact(&mut self, id: NodeId, g: GroupId) -> bool {
        let n = self.nodes.get_mut(&id).expect("a node");
        let held = n.raft(g).log().snapshot_point().0;
        let app = &n.apps[&g];
        let index = app.applied_index();
        if index.saturating_sub(held) < n.compact_every {
            return true;
        }
        let snap = n
            .raft(g)
            .snapshot(index, Arc::new(encode_state(&app.applied)));
        let before = n.node.store().rewrites();
        let done = n.node.compact(g, snap);
        self.stats.rewrites += n.node.store().rewrites() - before;
        if done.is_err() {
            self.restart(id);
            return false;
        }
        self.stats.snapshots += 1;
        true
    }

    /// A random fault: a link cut one way or both, a node cut off, a
    /// partition, a node paused or resumed, a crash, or everything healed.
    pub fn fault(&mut self) {
        self.stats.faults += 1;
        let ids = self.live();
        let pick = |r: &SplitMix64| ids[r.below(ids.len() as u64) as usize];
        match self.rng.below(9) {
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
            _ => self.net.heal(),
        }
    }

    /// A run of `millis` of faults and proposals, as `seed` drew them.
    pub fn chaos(&mut self, millis: u64, faults_per_second: u64, proposals_per_second: u64) {
        let end = self.now + millis * 1_000;
        let mut next_fault = self.now + self.exp(faults_per_second);
        let mut next_propose = self.now + self.exp(proposals_per_second);
        let mut next_replace = self.now + self.exp(self.replacements_per_second);
        let mut next_op = self.now + self.exp(self.kv_ops_per_second);
        let mut next_drive = self.now;
        let mut next_retry = self.now;
        while self.now < end {
            let until = next_fault
                .min(next_propose)
                .min(next_replace)
                .min(next_op)
                .min(next_drive)
                .min(next_retry)
                .min(end);
            self.run_until(until);
            if self.now >= next_drive {
                self.reconfigure();
                next_drive = self.now + 5 * TICK;
            }
            if self.now >= next_retry {
                self.retry_ops();
                next_retry = self.now + TICK;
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
        self.net.heal();
        self.net.faults = Faults::CALM;
        for n in self.nodes.values_mut() {
            n.paused = n.stopped;
        }
        let start = self.now;
        let deadline = start + millis * 1_000;
        let mut proposed: BTreeMap<GroupId, (Index, Term)> = BTreeMap::new();
        let mut done: BTreeSet<GroupId> = BTreeSet::new();
        while self.now < deadline {
            self.run_until(self.now + TICK);
            self.reconfigure();
            if self.replacing.is_some() {
                continue;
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
                let converged = self.nodes.values().filter(|n| !n.stopped).all(|n| {
                    let log = n.raft(g).log();
                    log.commit_index() >= want
                        && log.last_index() == last
                        && log.applied_index() == log.commit_index()
                        && n.apps[&g].unapplied.is_empty()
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
                    .map(|n| {
                        let r = n.raft(g);
                        (
                            r.id(),
                            r.role(),
                            r.term(),
                            r.log().last_index(),
                            r.log().commit_index(),
                            n.node.is_quiet(g),
                            n.stopped,
                        )
                    })
                    .collect();
                (g, nodes)
            })
            .collect();
        panic!(
            "no convergence in {millis} ms: {} groups not converged, e.g. {state:?}, replacing {:?}",
            self.groups.len() - done.len(),
            self.replacing
        );
    }

    /// The leader of group `g` of the highest term among the nodes in
    /// service.
    fn leader(&self, g: GroupId) -> Option<NodeId> {
        self.nodes
            .values()
            .filter(|n| !n.stopped && n.raft(g).role() == Role::Leader)
            .max_by_key(|n| n.raft(g).term())
            .map(|n| n.raft(g).id())
    }

    /// A voter's replacement begun, if none is under way: a new node,
    /// joining every group as a learner.
    pub fn start_replacement(&mut self) {
        if self.replacing.is_some() {
            return;
        }
        let out = self.voters[self.rng.below(self.voters.len() as u64) as usize];
        let new = self.next_id;
        self.next_id += 1;
        self.add_node(new, &[]);
        if self.trace {
            eprintln!("{:>9} replacing n{out} by n{new}", self.now);
        }
        self.replacing = Some(Replace {
            out,
            new,
            swapping: false,
        });
    }

    /// The replacement under way moved on, by each group's leader: the
    /// membership a group needs next proposed; once every group's is
    /// committed, the next stage begun — and at the end the node replaced
    /// stopped.
    fn reconfigure(&mut self) {
        let Some(r) = self.replacing else { return };
        let mut voters: Vec<NodeId> = self.voters.clone();
        let learners = if r.swapping {
            voters.retain(|&v| v != r.out);
            voters.push(r.new);
            voters.sort_unstable();
            Vec::new()
        } else {
            vec![r.new]
        };
        let target = Membership {
            voters,
            outgoing: Vec::new(),
            learners,
        };
        let mut ready = true;
        for g in self.groups.clone() {
            let Some(l) = self.leader(g) else {
                ready = false;
                continue;
            };
            let raft = self.nodes[&l].raft(g);
            if raft.membership() == &target {
                if !raft.membership_committed() || (!r.swapping && !raft.caught_up(r.new)) {
                    ready = false;
                }
                continue;
            }
            ready = false;
            let n = self.nodes.get_mut(&l).expect("a node");
            if n.node
                .raft_mut(g)
                .expect("a group")
                .change_membership(&target.voters, &target.learners)
                .is_ok()
            {
                self.drain(l);
            }
        }
        if !ready {
            return;
        }
        if !r.swapping {
            self.replacing = Some(Replace {
                swapping: true,
                ..r
            });
            return;
        }
        let n = self.nodes.get_mut(&r.out).expect("a node");
        n.stopped = true;
        n.paused = true;
        self.voters = target.voters;
        self.replacing = None;
        self.stats.replaced += 1;
        if self.trace {
            eprintln!("{:>9} n{} replaced by n{}", self.now, r.out, r.new);
        }
    }

    /// The group holding `key`.
    fn group_of(&self, key: Key) -> GroupId {
        self.groups[(key % self.groups.len() as u64) as usize]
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
        let (op, reg) = match c.seen.get(&key) {
            _ if roll < 4 => (Op::Put { key, value }, RegisterOp::Write(value)),
            Some(&from) if roll < 6 => (
                Op::Cas {
                    key,
                    from,
                    to: value,
                },
                RegisterOp::Cas(from, value),
            ),
            _ => (Op::Get { key }, RegisterOp::Read),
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
        let c = &mut self.workload.clients[i];
        let Some(p) = c.pending.as_mut() else { return };
        let g = p.group;
        let target = c
            .target
            .get(&g)
            .copied()
            .filter(|t| ids.contains(t))
            .unwrap_or_else(|| ids[self.rng.below(ids.len() as u64) as usize]);
        p.retry_at = self.now + RETRY;
        let (cmd, mode) = (p.cmd, p.mode);
        let n = self.nodes.get_mut(&target).expect("a node");
        if n.paused {
            // Lost: it answers nothing until the client tries again.
            c.target.remove(&g);
            return;
        }
        p.sent_to.push(target);
        let raft = n.node.raft_mut(g).expect("a group");
        let refused = match cmd.op {
            Op::Get { key } if mode != ReadMode::Log => {
                let ctx = self.workload.next_ctx;
                self.workload.next_ctx += 1;
                self.workload.asked.insert(ctx, (i, cmd.seq, key));
                let lease = if mode == ReadMode::Lease {
                    raft.lease_read()
                } else {
                    None
                };
                if let Some(index) = lease {
                    self.stats.lease_reads += 1;
                    n.apps
                        .get_mut(&g)
                        .expect("an app a group")
                        .reads
                        .push((index, ctx));
                    self.serve_reads(target, g);
                    None
                } else {
                    self.stats.index_reads += 1;
                    self.workload
                        .read_index_asked
                        .insert(ctx, (self.now, g, raft.term()));
                    raft.read_index(ctx).err()
                }
            }
            _ => raft.propose(cmd.encode()).err(),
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
    fn answer(&mut self, id: NodeId, client: u64, seq: u64, out: Out) {
        let w = &mut self.workload;
        let Some(c) = w.clients.iter_mut().find(|c| c.id == client) else {
            return;
        };
        let Some(p) = &c.pending else { return };
        if p.cmd.seq != seq || !p.sent_to.contains(&id) {
            return;
        }
        w.history[p.op].1.ret = Some((self.now, out));
        let key = p.cmd.op.key();
        let held = match p.cmd.op {
            Op::Put { value, .. } => Some(value),
            Op::Cas { from, to, .. } if out == Some(from) => Some(to),
            Op::Cas { .. } | Op::Get { .. } => out,
        };
        match held {
            Some(v) => c.seen.insert(key, v),
            None => c.seen.remove(&key),
        };
        c.target.insert(p.group, id);
        c.pending = None;
        self.stats.ops += 1;
    }

    /// Node `id`'s confirmed reads of group `g` whose index it applied,
    /// answered from its store.
    fn serve_reads(&mut self, id: NodeId, g: GroupId) {
        let app = self
            .nodes
            .get_mut(&id)
            .expect("a node")
            .apps
            .get_mut(&g)
            .expect("an app a group");
        let applied = app.applied_index();
        let (due, wait): (Vec<_>, Vec<_>) = app.reads.drain(..).partition(|&(i, _)| i <= applied);
        app.reads = wait;
        for (_, ctx) in due {
            let Some((i, seq, key)) = self.workload.asked.remove(&ctx) else {
                continue;
            };
            let value = self.nodes[&id].apps[&g].kv.get(key);
            let client = self.workload.clients[i].id;
            self.answer(id, client, seq, value);
        }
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
