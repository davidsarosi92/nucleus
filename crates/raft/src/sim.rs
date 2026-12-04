//! A deterministic simulator of Raft nodes (PLAN.md §M19, D27).
//!
//! Not threads scheduled by the OS but nodes as state machines driven by
//! one loop, every event at a simulated time — FoundationDB's and
//! TigerBeetle's way (their documentation): ticks of each node's clock
//! (each a little fast or slow), messages delivered after a random delay
//! (so out of order), lost, duplicated, cut one way or both, nodes paused
//! and crashed — restarted from what they persisted.  Everything random
//! derives from one seed, so a failure is replayed from its seed.
//!
//! The [`Checker`] watches every node after every event: one leader a
//! term (election safety), a new leader holding every committed entry
//! (leader completeness), every node's committed and applied entries one
//! sequence (state-machine safety), and every two logs agreeing up to
//! their last common entry (log matching).  [`Cluster::settle`] heals
//! every fault and requires the group to converge (liveness).
//!
//! Membership changes under the same faults: a voter replaced by a new
//! node — added as a learner, caught up, then swapped in by a joint
//! membership — and the removed node stopped once the change commits.

use std::collections::{BTreeMap, BTreeSet};

use std::path::Path;
use std::sync::Arc;

use nucleus_platform::sim::{CrashMode, SimFs};
use nucleus_platform::{Rng, SplitMix64};

use crate::codec::{Reader, Writer};
use crate::{
    Config, Entry, Index, Kind, Log, LogStore, Membership, Message, NodeId, Raft, Role, Term,
};

/// The group every simulated node runs (one a node until §M19 R5).
const GROUP: u64 = 1;

/// Where a node keeps its Raft log on its file system.
const DIR: &str = "/raft";

/// Microseconds of simulated time.
pub type Micros = u64;

/// How hostile the network is.
#[derive(Debug, Clone, Copy)]
pub struct Faults {
    /// A message lost, per million.
    pub loss_ppm: u32,
    /// A message delivered twice, per million.
    pub duplicate_ppm: u32,
    /// A message's delay, at least and at most.
    pub delay: (Micros, Micros),
}

impl Faults {
    /// A good network: 0.5 to 2 ms, nothing lost.
    pub const CALM: Self = Self {
        loss_ppm: 0,
        duplicate_ppm: 0,
        delay: (500, 2_000),
    };
}

/// The simulated network.
#[derive(Debug)]
pub struct Net {
    queue: BTreeMap<(Micros, u64), Message>,
    seq: u64,
    /// Links cut, from → to.
    cut: BTreeSet<(NodeId, NodeId)>,
    /// How hostile it is now.
    pub faults: Faults,
    rng: SplitMix64,
    /// Messages sent.
    pub sent: u64,
    /// Messages lost.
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
        lo + self.rng.below(hi - lo + 1)
    }

    /// `m` sent at `now`.
    pub fn send(&mut self, now: Micros, m: Message) {
        self.sent += 1;
        if self.cut.contains(&(m.from, m.to)) || self.rng.chance_ppm(self.faults.loss_ppm) {
            self.lost += 1;
            return;
        }
        if self.rng.chance_ppm(self.faults.duplicate_ppm) {
            let at = now + self.delay();
            self.seq += 1;
            self.queue.insert((at, self.seq), m.clone());
        }
        let at = now + self.delay();
        self.seq += 1;
        self.queue.insert((at, self.seq), m);
    }

    /// When the next message arrives.
    pub fn next_at(&self) -> Option<Micros> {
        self.queue.keys().next().map(|k| k.0)
    }

    /// The next message due by `now` (lost if its link was cut since).
    pub fn pop(&mut self, now: Micros) -> Option<Message> {
        loop {
            let (&k, _) = self.queue.iter().next()?;
            if k.0 > now {
                return None;
            }
            let m = self.queue.remove(&k).expect("just seen");
            if self.cut.contains(&(m.from, m.to)) {
                self.lost += 1;
                continue;
            }
            return Some(m);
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
    /// The member it runs.
    pub raft: Raft,
    /// Stopped: no ticks, messages to it lost (a process paused).
    pub paused: bool,
    /// Removed from the group and shut down for good.
    pub stopped: bool,
    next_tick: Micros,
    /// Its clock's tick, a little off the others'.
    period: Micros,
    /// Its disk: what was synced survives a crash.
    pub fs: SimFs,
    store: LogStore,
    /// Its state machine: every entry applied, in order (a snapshot holds
    /// them all).
    pub applied: Vec<Entry>,
    cfg: Config,
    /// A snapshot once this many entries were applied past the last.
    compact_every: u64,
    segment_limit: u64,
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
        B::Heartbeat { commit } => format!("hb c{commit}"),
        B::HeartbeatResp { .. } => "hb-ack".into(),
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

/// A node started from what its disk holds: (member, state machine,
/// store).  A crash scheduled on the disk may strike while it reads:
/// then again.
fn boot(fs: &SimFs, cfg: &Config, limit: u64) -> (Raft, Vec<Entry>, LogStore) {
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
        let g = store.groups().get(&GROUP).cloned().unwrap_or_default();
        let point = g.snapshot.as_ref().map_or((0, 0), |s| (s.index, s.term));
        let applied = g
            .snapshot
            .as_ref()
            .map_or_else(Vec::new, |s| decode_state(&s.data));
        let log = Log::restore(point, g.entries, g.hard.commit, point.0);
        let raft = Raft::new(cfg.clone(), g.hard, log, g.snapshot);
        return (raft, applied, store);
    }
}

/// The checks of Raft's properties (Raft §5.2–§5.4, Figure 3).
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
    /// Terms some node led.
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
}

/// A voter's replacement under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Replace {
    out: NodeId,
    new: NodeId,
    /// The new node added as a learner and caught up: now swapped in.
    swapping: bool,
}

/// A group of simulated nodes.
#[derive(Debug)]
pub struct Cluster {
    /// Its nodes by id.
    pub nodes: BTreeMap<NodeId, SimNode>,
    /// The network between them.
    pub net: Net,
    /// The simulated time.
    pub now: Micros,
    /// The checks, run after every event.
    pub check: Checker,
    /// What happened.
    pub stats: Stats,
    rng: SplitMix64,
    /// The node the client last heard leads.
    client_target: Option<NodeId>,
    next_command: u64,
    /// The terms some node led.
    led: BTreeSet<Term>,
    /// Every event printed (`NUCLEUS_SIM_TRACE`).
    trace: bool,
    /// What a node added later is set up from.
    template: Config,
    disk: DiskSetup,
    seed: u64,
    next_id: NodeId,
    /// The group's voters as the last finished change left them.
    voters: Vec<NodeId>,
    replacing: Option<Replace>,
    /// Voters replaced a second, in [`chaos`](Self::chaos) (0: none).
    pub replacements_per_second: u64,
}

/// How the nodes' disks behave, by the seed.
#[derive(Debug, Clone, Copy)]
struct DiskSetup {
    compact_every: u64,
    segment_limit: u64,
    torn: bool,
    io_error_ppm: u32,
}

/// A tick: 10 ms (elections after 100 to 200 ms).
pub const TICK: Micros = 10_000;

impl Cluster {
    /// `n` nodes (ids 1..=n) configured by `config`, from `seed`.
    pub fn new(seed: u64, n: u64, faults: Faults, config: impl Fn(Config) -> Config) -> Self {
        let rng = SplitMix64::new(seed ^ 0x5157_0000);
        // Snapshots and segment rewrites often, as the seed says.
        let compact_every = [5, 20, 100, u64::MAX][rng.below(4) as usize];
        let segment_limit = [2_000, 20_000, 1 << 30][rng.below(3) as usize];
        let torn = rng.below(2) == 0;
        // Failed writes and syncs, now and then, as the seed says.
        let io_error_ppm = [0, 0, 1_000, 10_000][rng.below(4) as usize];
        let voters: Vec<NodeId> = (1..=n).collect();
        let disk = DiskSetup {
            compact_every,
            segment_limit,
            torn,
            io_error_ppm,
        };
        let template = config(Config::new(0, &voters));
        let mut c = Self {
            nodes: BTreeMap::new(),
            net: Net::new(seed ^ 0x4E45_5400, faults),
            now: 0,
            check: Checker::default(),
            stats: Stats::default(),
            rng,
            client_target: None,
            next_command: 0,
            led: BTreeSet::new(),
            trace: std::env::var_os("NUCLEUS_SIM_TRACE").is_some(),
            template,
            disk,
            seed,
            next_id: n + 1,
            voters: voters.clone(),
            replacing: None,
            replacements_per_second: 0,
        };
        for &id in &voters {
            c.add_node(id, &voters);
        }
        c
    }

    /// Node `id` started on a new disk, knowing `voters` as the group's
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
        let (raft, applied, store) = boot(&fs, &cfg, self.disk.segment_limit);
        self.nodes.insert(
            id,
            SimNode {
                raft,
                paused: false,
                stopped: false,
                next_tick: self.now + self.rng.below(period),
                period,
                fs,
                store,
                applied,
                cfg,
                compact_every: self.disk.compact_every,
                segment_limit: self.disk.segment_limit,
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

    /// Hands out what node `id` has ready: persisted, sent, applied.
    fn drain(&mut self, id: NodeId) {
        loop {
            let node = self.nodes.get_mut(&id).expect("a node");
            if !node.raft.has_ready() {
                break;
            }
            let rd = node.raft.ready();
            if self.trace {
                let l = node.raft.log();
                eprintln!(
                    "{:>9} n{id} {:?} t{} last {} commit {} snap {}: persist {:?} hs {:?} {} entries {:?}, send {:?}",
                    self.now,
                    node.raft.role(),
                    node.raft.term(),
                    l.last_index(),
                    l.commit_index(),
                    l.snapshot_point().0,
                    rd.snapshot.as_ref().map(|s| s.index),
                    rd.hard_state,
                    rd.entries.len(),
                    rd.entries.first().map(|e| (e.index, e.term)),
                    rd.messages
                        .iter()
                        .map(|m| (m.to, &m.body))
                        .map(|(t, b)| format!("{t}:{}", short(b)))
                        .collect::<Vec<_>>()
                );
            }
            let node = self.nodes.get_mut(&id).expect("a node");
            node.store
                .save(GROUP, rd.snapshot.as_ref(), rd.hard_state, &rd.entries);
            let before = node.store.rewrites();
            let synced = node.store.sync();
            self.stats.rewrites += node.store.rewrites() - before;
            if synced.is_err() {
                // Nothing of this ready may be taken as durable: no
                // message goes, the node stops — and starts again.
                self.restart(id);
                return;
            }
            if let Some(s) = &rd.snapshot {
                node.applied = decode_state(&s.data);
                self.stats.installs += 1;
            }
            node.applied.extend(rd.committed.iter().cloned());
            node.raft.advance(&rd);
            let now = self.now;
            for m in rd.messages {
                self.net.send(now, m);
            }
            // Checked once what it applied is known committed.
            self.check.observe(&self.nodes[&id].raft);
            if rd.snapshot.is_some() {
                for e in &self.nodes[&id].applied {
                    self.check.applied(id, e);
                }
            } else {
                for e in &rd.committed {
                    self.check.applied(id, e);
                }
            }
            if !self.compact(id) {
                return;
            }
        }
        let node = &self.nodes[&id];
        self.check.observe(&node.raft);
        if node.raft.role() == Role::Leader && self.led.insert(node.raft.term()) {
            self.stats.elections += 1;
        }
    }

    /// Runs one event (the earliest due: a message, then a tick); whether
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
        self.now = next;
        if msg == Some(next) {
            // (None: it was lost, its link cut since it was sent.)
            let Some(m) = self.net.pop(next) else {
                return true;
            };
            let to = m.to;
            if let Some(n) = self.nodes.get_mut(&to)
                && !n.paused
            {
                n.raft.step(m);
                self.drain(to);
            }
        } else if let Some((_, id)) = tick {
            let n = self.nodes.get_mut(&id).expect("a node");
            n.next_tick += n.period;
            n.raft.tick();
            self.drain(id);
        }
        true
    }

    /// Runs every event up to `until`.
    pub fn run_until(&mut self, until: Micros) {
        while self.step(until) {}
        self.check_logs();
    }

    /// Log matching over every pair of nodes.
    pub fn check_logs(&self) {
        let ids: Vec<_> = self.nodes.keys().copied().collect();
        for (i, a) in ids.iter().enumerate() {
            for b in &ids[i + 1..] {
                Checker::logs_match(&self.nodes[a].raft, &self.nodes[b].raft);
            }
        }
    }

    /// A command proposed where the client thinks the leader is (else at
    /// random, following a node's hint): whether a leader took it.
    pub fn propose(&mut self) -> bool {
        let ids = self.live();
        let target = self
            .client_target
            .filter(|t| ids.contains(t))
            .unwrap_or_else(|| ids[self.rng.below(ids.len() as u64) as usize]);
        self.next_command += 1;
        let command = self.next_command.to_be_bytes().to_vec();
        let node = self.nodes.get_mut(&target).expect("a node");
        if node.paused {
            self.client_target = None;
            return false;
        }
        match node.raft.propose(command) {
            Ok(_) => {
                self.stats.proposed += 1;
                self.drain(target);
                true
            }
            Err(e) => {
                self.client_target = e.leader;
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
        let (raft, applied, store) = boot(&n.fs, &n.cfg, n.segment_limit);
        n.raft = raft;
        n.applied = applied;
        n.store = store;
        self.check.restarted(id);
        for e in &self.nodes[&id].applied {
            self.check.applied(id, e);
        }
        self.drain(id);
    }

    /// A snapshot of node `id`'s state machine once enough was applied
    /// past the last: persisted, then the log compacted.  Whether the node
    /// is still up (a crash may strike while it writes).
    fn compact(&mut self, id: NodeId) -> bool {
        let n = self.nodes.get_mut(&id).expect("a node");
        let log = n.raft.log();
        let (index, held) = (log.applied_index(), log.snapshot_point().0);
        if index.saturating_sub(held) < n.compact_every {
            return true;
        }
        let upto: Vec<Entry> = n
            .applied
            .iter()
            .take_while(|e| e.index <= index)
            .cloned()
            .collect();
        assert_eq!(
            upto.last().map(|e| e.index),
            Some(index),
            "the state machine is the log's"
        );
        let snap = n.raft.snapshot(index, Arc::new(encode_state(&upto)));
        n.store.save(GROUP, Some(&snap), None, &[]);
        let before = n.store.rewrites();
        let synced = n.store.sync();
        self.stats.rewrites += n.store.rewrites() - before;
        if synced.is_err() {
            self.restart(id);
            return false;
        }
        n.raft.compact(snap);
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
        let mut next_drive = self.now;
        while self.now < end {
            let until = next_fault
                .min(next_propose)
                .min(next_replace)
                .min(next_drive)
                .min(end);
            self.run_until(until);
            if self.now >= next_drive {
                self.reconfigure();
                next_drive = self.now + 5 * TICK;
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

    /// Every fault healed, a calm network: the group must elect a leader,
    /// commit a new command and bring every node to it within `millis`.
    /// The simulated time it took.
    pub fn settle(&mut self, millis: u64) -> Micros {
        self.net.heal();
        self.net.faults = Faults::CALM;
        for n in self.nodes.values_mut() {
            n.paused = n.stopped;
        }
        let start = self.now;
        let deadline = start + millis * 1_000;
        let mut proposed: Option<(Index, Term)> = None;
        while self.now < deadline {
            self.run_until(self.now + TICK);
            self.reconfigure();
            if self.replacing.is_some() {
                continue;
            }
            let leader = self.leader();
            let Some(l) = leader else { continue };
            // Proposed to a leader since deposed, its entry replaced:
            // proposed again.
            if let Some((i, t)) = proposed
                && self.nodes[&l].raft.log().term(i) != Some(t)
            {
                proposed = None;
            }
            let Some((want, _)) = proposed else {
                self.client_target = Some(l);
                if self.propose() {
                    let log = self.nodes[&l].raft.log();
                    proposed = Some((log.last_index(), log.last_term()));
                }
                continue;
            };
            let last = self.nodes[&l].raft.log().last_index();
            let done = self.nodes.values().filter(|n| !n.stopped).all(|n| {
                n.raft.log().commit_index() >= want
                    && n.raft.log().last_index() == last
                    && n.raft.log().applied_index() == n.raft.log().commit_index()
            });
            if done {
                self.check_logs();
                return self.now - start;
            }
        }
        let state: Vec<_> = self
            .nodes
            .values()
            .map(|n| {
                (
                    n.raft.id(),
                    n.raft.role(),
                    n.raft.term(),
                    n.raft.log().last_index(),
                    n.raft.log().commit_index(),
                    n.stopped,
                )
            })
            .collect();
        panic!(
            "no convergence in {millis} ms: {state:?}, replacing {:?}",
            self.replacing
        );
    }

    /// The leader of the highest term among the nodes in service.
    fn leader(&self) -> Option<NodeId> {
        self.nodes
            .values()
            .filter(|n| !n.stopped && n.raft.role() == Role::Leader)
            .max_by_key(|n| n.raft.term())
            .map(|n| n.raft.id())
    }

    /// A voter's replacement begun, if none is under way: a new node,
    /// joining as a learner.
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

    /// The replacement under way moved on, by the leader: the membership
    /// it needs next proposed, or, once committed, the next stage begun —
    /// and at the end the node replaced stopped.
    fn reconfigure(&mut self) {
        let Some(r) = self.replacing else { return };
        let Some(l) = self.leader() else { return };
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
        let raft = &self.nodes[&l].raft;
        if raft.membership() == &target {
            if !raft.membership_committed() {
                return;
            }
            if !r.swapping {
                if raft.caught_up(r.new) {
                    self.replacing = Some(Replace {
                        swapping: true,
                        ..r
                    });
                }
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
            return;
        }
        let n = self.nodes.get_mut(&l).expect("a node");
        if n.raft
            .change_membership(&target.voters, &target.learners)
            .is_ok()
        {
            self.drain(l);
        }
    }

    /// The commands every node applied, in order (they agree: checked).
    pub fn commands(&self) -> Vec<Vec<u8>> {
        self.check
            .committed()
            .iter()
            .filter_map(|e| match &e.kind {
                Kind::Command(c) => Some(c.clone()),
                Kind::Noop | Kind::Membership(_) => None,
            })
            .collect()
    }
}
