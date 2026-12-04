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

use std::collections::{BTreeMap, BTreeSet};

use nucleus_platform::{Rng, SplitMix64};

use crate::{Config, Entry, HardState, Index, Kind, Log, Message, NodeId, Raft, Role, Term};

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
    next_tick: Micros,
    /// Its clock's tick, a little off the others'.
    period: Micros,
    /// What it persisted: survives a crash.
    hard: HardState,
    disk: Vec<Entry>,
    /// What its state machine applied since it last started.
    pub applied: Vec<Entry>,
    cfg: Config,
}

impl SimNode {
    fn persist(&mut self, hs: Option<HardState>, entries: &[Entry]) {
        if let Some(h) = hs {
            assert!(h.term >= self.hard.term, "a term went back");
            self.hard = h;
        }
        if let Some(first) = entries.first() {
            self.disk.truncate((first.index - 1) as usize);
            self.disk.extend_from_slice(entries);
        }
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
                for e in &self.committed {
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
}

/// A tick: 10 ms (elections after 100 to 200 ms).
pub const TICK: Micros = 10_000;

impl Cluster {
    /// `n` nodes (ids 1..=n) configured by `config`, from `seed`.
    pub fn new(seed: u64, n: u64, faults: Faults, config: impl Fn(Config) -> Config) -> Self {
        let rng = SplitMix64::new(seed ^ 0x5157_0000);
        let voters: Vec<NodeId> = (1..=n).collect();
        let mut nodes = BTreeMap::new();
        for &id in &voters {
            let mut cfg = Config::new(id, &voters);
            cfg.seed = seed.wrapping_mul(31).wrapping_add(id);
            let cfg = config(cfg);
            // Each clock within 5 % of true.
            let period = TICK - TICK / 20 + rng.below(TICK / 10 + 1);
            nodes.insert(
                id,
                SimNode {
                    raft: Raft::new(cfg.clone(), HardState::default(), Log::default()),
                    paused: false,
                    next_tick: rng.below(period),
                    period,
                    hard: HardState::default(),
                    disk: Vec::new(),
                    applied: Vec::new(),
                    cfg,
                },
            );
        }
        Self {
            nodes,
            net: Net::new(seed ^ 0x4E45_5400, faults),
            now: 0,
            check: Checker::default(),
            stats: Stats::default(),
            rng,
            client_target: None,
            next_command: 0,
            led: BTreeSet::new(),
        }
    }

    /// Hands out what node `id` has ready: persisted, sent, applied.
    fn drain(&mut self, id: NodeId) {
        loop {
            let node = self.nodes.get_mut(&id).expect("a node");
            if !node.raft.has_ready() {
                break;
            }
            let rd = node.raft.ready();
            node.persist(rd.hard_state, &rd.entries);
            for e in &rd.committed {
                node.applied.push(e.clone());
            }
            node.raft.advance(&rd);
            let now = self.now;
            for m in rd.messages {
                self.net.send(now, m);
            }
            // Checked once what it applied is known committed.
            self.check.observe(&self.nodes[&id].raft);
            for e in &rd.committed {
                self.check.applied(id, e);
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
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        let target = self
            .client_target
            .filter(|t| self.nodes.contains_key(t))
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
        let n = self.nodes.get_mut(&id).expect("a node");
        let log = Log::restore((0, 0), n.disk.clone(), n.hard.commit, 0);
        n.raft = Raft::new(n.cfg.clone(), n.hard, log);
        n.applied.clear();
        self.check.restarted(id);
        self.drain(id);
    }

    /// A random fault: a link cut one way or both, a node cut off, a
    /// partition, a node paused or resumed, a crash, or everything healed.
    pub fn fault(&mut self) {
        self.stats.faults += 1;
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        let pick = |r: &SplitMix64| ids[r.below(ids.len() as u64) as usize];
        match self.rng.below(8) {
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
                    n.paused = false;
                }
            }
            6 => {
                let a = pick(&self.rng);
                self.restart(a);
            }
            _ => self.net.heal(),
        }
    }

    /// A run of `millis` of faults and proposals, as `seed` drew them.
    pub fn chaos(&mut self, millis: u64, faults_per_second: u64, proposals_per_second: u64) {
        let end = self.now + millis * 1_000;
        let mut next_fault = self.now + self.exp(faults_per_second);
        let mut next_propose = self.now + self.exp(proposals_per_second);
        while self.now < end {
            let until = next_fault.min(next_propose).min(end);
            self.run_until(until);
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
            n.paused = false;
        }
        let start = self.now;
        let deadline = start + millis * 1_000;
        let mut proposed: Option<(Index, Term)> = None;
        while self.now < deadline {
            self.run_until(self.now + TICK);
            let leader = self
                .nodes
                .values()
                .find(|n| n.raft.role() == Role::Leader)
                .map(|n| n.raft.id());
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
            let done = self.nodes.values().all(|n| {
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
                )
            })
            .collect();
        panic!("no convergence in {millis} ms: {state:?}");
    }

    /// The commands every node applied, in order (they agree: checked).
    pub fn commands(&self) -> Vec<Vec<u8>> {
        self.check
            .committed()
            .iter()
            .filter_map(|e| match &e.kind {
                Kind::Command(c) => Some(c.clone()),
                Kind::Noop => None,
            })
            .collect()
    }
}
