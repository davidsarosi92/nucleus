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
//! Ranges split and merge under it all ([`crate::range`]): each group is
//! a range of keys, split and merged by commands of its log, one change
//! at a time, the clients routed by the ranges as the last change seen
//! left them, refused and sent on when a key moved.  A node's ranges
//! never overlapping is checked after every event.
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

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv as _, KvTxn, Options, TxnOptions};
use nucleus_platform::sim::{CrashMode, SimFs, SimPlatform};
use nucleus_platform::{Rng, SplitMix64};

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Key, Op, Out, Value};
use crate::linearizable::{Operation, Register, RegisterOp};
use crate::multi::{GroupId, MultiNode, Packet};
use crate::range::{
    Admin, Descriptor, Effect, INIT_INDEX, INIT_TERM, Image, Range, key, key_number,
};
use crate::{
    Body, Config, Entry, HardState, Index, Kind, Log, LogStore, Membership, NodeId, Raft, Role,
    Snapshot, Term,
};

/// Where a node keeps its Raft log on its file system.
const DIR: &str = "/raft";
/// Where it keeps its store.
const ENGINE_DIR: &str = "/db";

/// A node's store: the storage engine its ranges share, on its disk
/// beside its Raft log (PLAN.md §M19 R6).
pub struct Engine(Database);

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Engine")
    }
}

impl Engine {
    /// The store on `fs`: small, so its checkpoints come often.
    fn open(fs: &SimFs, seed: u64) -> nucleus_kv::Result<Self> {
        let platform = Arc::new(SimPlatform::with_fs(seed, fs.clone()));
        let opts = Options {
            cache_bytes: 1 << 20,
            checkpoint_wal_bytes: 64 << 10,
            wal_segment_bytes: 64 << 10,
            ..Options::default()
        };
        Database::open_on(platform, Path::new(ENGINE_DIR), opts).map(Self)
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

    /// `f` run on the latest snapshot.
    pub fn read<T>(
        &self,
        f: impl FnOnce(&dyn KvTxn) -> nucleus_kv::Result<T>,
    ) -> nucleus_kv::Result<T> {
        let t = self.0.begin(TxnOptions::read_only())?;
        f(t.as_ref())
    }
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

/// A group's state machine on a node: its range.
#[derive(Debug, Default)]
pub struct App {
    /// Every entry of the group's log applied, in order (a snapshot holds
    /// them all, for the checks).
    pub applied: Vec<Entry>,
    /// The last index applied.
    pub index: Index,
    /// The range they make (its keys in the node's store).
    pub range: Option<Range>,
    /// It holds its range's state: else a member created by a message,
    /// waiting for a snapshot (or its range's split).
    pub ready: bool,
    /// Entries committed and handed out, not yet applied.
    unapplied: VecDeque<Entry>,
    /// Reads confirmed, waiting for their index to be applied: (index,
    /// the read's context).
    reads: Vec<(Index, u64)>,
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

    /// The last entry applied.
    fn applied_index(&self) -> Index {
        self.index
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
    /// Its store, on that disk: its ranges' keys.
    pub db: Engine,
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

fn decode_state(data: &[u8]) -> (Image, Vec<Entry>) {
    let mut r = Reader::new(data);
    let range = Image::decode(&mut r).expect("a snapshot's range");
    let n = r.u32().expect("a snapshot");
    let entries = (0..n)
        .map(|_| r.entry().expect("a snapshot's entry"))
        .collect();
    (range, entries)
}

/// The keys of the range a snapshot is of.
fn snapshot_desc(data: &[u8]) -> Descriptor {
    Image::decode(&mut Reader::new(data))
        .expect("a snapshot's range")
        .range
        .desc
}

/// The ranges the cluster starts with, `g0` of them: one key each from
/// 0, the last to no end.
fn initial_desc(g: GroupId, g0: u64) -> Descriptor {
    crate::range::desc(g, g - 1, (g < g0).then_some(g), 0)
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
fn apply_entries(
    db: &Engine,
    g: GroupId,
    range: &mut Range,
    entries: &[Entry],
) -> nucleus_kv::Result<Vec<Effect>> {
    let last = entries.last().expect("some").index;
    db.write(|t| {
        let mut effects = Vec::new();
        for e in entries {
            if let Kind::Command(c) = &e.kind {
                effects.push(range.apply(t, c)?);
            }
        }
        crate::range::set_applied(t, g, last)?;
        Ok(effects)
    })
}

/// A node started from what its disk holds — its Raft log and its store
/// (PLAN.md §M19 R6).  A crash scheduled on the disk may strike while it
/// reads or writes: then again.
fn boot(
    fs: &SimFs,
    cfg: &Config,
    g0: u64,
    limit: u64,
    quiescence: bool,
) -> (MultiNode, BTreeMap<GroupId, App>, Engine) {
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
        let Some(db) = or_crash(Engine::open(fs, cfg.seed)) else {
            fs.crash();
            continue;
        };
        let mut node = MultiNode::new(cfg.id, store, cfg.election_ticks, quiescence);
        if let Some(apps) = recover(&mut node, &db, cfg, g0) {
            return (node, apps, db);
        }
        fs.crash();
    }
}

/// The groups of node `node`, its log just read, and their state
/// machines from its store `db` — the store first wherever the two
/// change together, so a crash between leaves the store ahead:
/// - a group the store removed and the log not yet: removed;
/// - a snapshot the log persisted and the store has not installed:
///   installed now;
/// - a range the store holds and the log does not (a split applied, its
///   group's start not yet persisted): started;
/// - a node the cluster started with: the `g0` ranges it started with,
///   new if held nowhere;
/// - every range's entries its log committed past what the store
///   applied: applied at once (a node's ranges never go back to before
///   a split or a merge they applied).
///
/// `None`: the disk crashed.
fn recover(
    node: &mut MultiNode,
    db: &Engine,
    cfg: &Config,
    g0: u64,
) -> Option<BTreeMap<GroupId, App>> {
    use crate::range::{create, destroy, is_destroyed, load, stored};
    let states = node.store().groups().clone();
    let mut apps = BTreeMap::new();
    let mut unstarted = Vec::new();
    for (g, st) in states {
        if or_crash(db.read(|t| is_destroyed(t, g)))? {
            node.destroy(g);
            continue;
        }
        let point = st.snapshot.as_ref().map_or((0, 0), |s| (s.index, s.term));
        let held = or_crash(db.read(|t| load(t, g)))?;
        let mut app = App::default();
        match (&st.snapshot, held) {
            (Some(snap), Some(h)) if h.applied >= snap.index => {
                app = App {
                    applied: decode_state(&snap.data).1,
                    ..App::new(h.range, snap.index)
                };
                app.applied.extend(
                    st.entries
                        .iter()
                        .filter(|e| e.index > snap.index && e.index <= h.applied)
                        .cloned(),
                );
                app.index = h.applied;
            }
            // A snapshot persisted, not yet installed in the store.
            (Some(snap), _) => {
                let (image, applied) = decode_state(&snap.data);
                or_crash(db.write(|t| image.install(t, snap.index)))?;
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
        node.add(g, Raft::new(group_config(cfg, g), hard, log, st.snapshot));
        apps.insert(g, app);
    }
    for g in or_crash(db.read(stored))? {
        if node.is_tombstoned(g) {
            or_crash(db.write(|t| destroy(t, g)))?;
        } else if !node.has(g) || unstarted.contains(&g) {
            start_range(node, &mut apps, cfg, db, g)?;
        }
    }
    // A node the cluster started with: the ranges it started with, as a
    // snapshot each at [`INIT_INDEX`] (CockroachDB bootstraps its first
    // ranges so too) — new, if held nowhere.
    if !cfg.voters.is_empty() {
        for g in 1..=g0 {
            if !node.has(g) && !node.is_tombstoned(g) {
                let range = Range::new(initial_desc(g, g0));
                or_crash(db.write(|t| create(t, &range, &cfg.voters, INIT_INDEX)))?;
                start_range(node, &mut apps, cfg, db, g)?;
            }
        }
    }
    let ids: Vec<GroupId> = apps.keys().copied().collect();
    for g in ids {
        // (Merged away by a group applied before.)
        let (Some(r), Some(app)) = (node.raft(g), apps.get_mut(&g)) else {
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
        let effects = or_crash(apply_entries(db, g, &mut range, &entries))?;
        app.range = Some(range);
        app.index = last.index;
        app.applied.extend(entries);
        for effect in effects {
            match effect {
                Effect::Split { right, .. } => start_range(node, &mut apps, cfg, db, right)?,
                Effect::Merged { right } => {
                    if !node.is_tombstoned(right) {
                        node.destroy(right);
                    }
                    apps.remove(&right);
                }
                _ => {}
            }
        }
    }
    Some(apps)
}

/// Group `right`'s member started from its range as the node's store
/// holds it — a split applied, or the cluster started, wrote it there —
/// as a snapshot at [`INIT_INDEX`] of the members it started with,
/// unless it holds the range already (from a snapshot, or from before a
/// restart) or the group was removed for good.  A member created by a
/// message before keeps its term and vote.  `None`: the disk crashed.
fn start_range(
    node: &mut MultiNode,
    apps: &mut BTreeMap<GroupId, App>,
    cfg: &Config,
    db: &Engine,
    right: GroupId,
) -> Option<()> {
    if node.is_tombstoned(right) || apps.get(&right).is_some_and(|a| a.ready) {
        return Some(());
    }
    let Some(image) = or_crash(db.read(|t| Image::read(t, right)))? else {
        return Some(());
    };
    let old = node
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
    let mut raft = Raft::new(group_config(cfg, right), hard, log, Some(snap.clone()));
    if old.term < INIT_TERM {
        // It never answered a leader of the range: no promise to keep.
        raft.promised_none();
    }
    node.remove(right);
    node.init(right, raft, &snap, hard);
    apps.insert(right, App::new(image.range, INIT_INDEX));
    Some(())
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
    /// Packets sent between nodes.
    pub packets: u64,
    /// Raft messages they carried.
    pub messages: u64,
    /// Rounds (each one sync of a node's log, if it had anything).
    pub rounds: u64,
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
    /// Simulated time from a split begun to its routing changed, summed.
    pub split_micros: u64,
    /// Simulated time from a merge begun (the freeze) to its routing
    /// changed, summed.
    pub merge_micros: u64,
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

/// A range's split or merge under way (one at a time, none while a voter
/// is replaced).
#[derive(Debug, Clone)]
enum Change {
    /// `left` split at `at` into `right`.
    Split {
        left: GroupId,
        at: Key,
        right: GroupId,
        generation: u64,
    },
    /// `right` being frozen, to merge into `left`.
    Freeze {
        left: GroupId,
        right: GroupId,
        generation: u64,
    },
    /// `right`, frozen as `span`, being merged into `left`.
    Absorb {
        left: GroupId,
        right: GroupId,
        span: Descriptor,
        generation: u64,
    },
}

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
    /// The groups live: the ranges'.
    groups: Vec<GroupId>,
    /// The groups the cluster started with (1..=g0).
    g0: u64,
    /// Where each range starts: its group and generation, as the last
    /// split or merge seen applied left them (what clients route by —
    /// CockroachDB's meta ranges, in miniature).
    meta: BTreeMap<Key, (GroupId, u64)>,
    next_group: GroupId,
    /// Every split and merge done, in order (what a node asks of the
    /// routing before a snapshot replaces members).
    history: Vec<crate::range::Change>,
    /// The ranges merged away.
    merged: BTreeSet<GroupId>,
    change: Option<Change>,
    /// When the change under way is proposed again.
    change_retry: Micros,
    /// When it began.
    change_started: Micros,
    /// Ranges split or merged a second, in [`chaos`](Self::chaos).
    pub range_changes_per_second: u64,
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
        let g0 = groups;
        let groups: Vec<GroupId> = (1..=groups).collect();
        let meta = groups.iter().map(|&g| (g - 1, (g, 0))).collect();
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
            g0,
            meta,
            next_group: g0 + 1,
            history: Vec::new(),
            merged: BTreeSet::new(),
            change: None,
            change_retry: 0,
            change_started: 0,
            range_changes_per_second: 0,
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
        let (node, apps, db) = boot(&fs, &cfg, self.g0, self.disk.segment_limit, self.quiescence);
        self.nodes.insert(
            id,
            SimNode {
                node,
                apps,
                db,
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
            let mut crashed = false;
            let mut removed = Vec::new();
            for (g, rd) in &round.groups {
                if let Some(s) = &rd.snapshot {
                    // Installed in the store once the log persisted it,
                    // with the members of ranges merged away it replaces
                    // (CockroachDB subsumes them so, applying a snapshot).
                    let (image, applied) = decode_state(&s.data);
                    let local: Vec<(GroupId, Descriptor)> = n
                        .apps
                        .iter()
                        .filter(|(o, a)| *o != g && a.ready)
                        .map(|(&o, a)| (o, a.range().desc.clone()))
                        .collect();
                    let gone = crate::range::overlap(*g, &image.range.desc, &local, &self.history)
                        .expect("a snapshot let in meets no live range");
                    let installed = n.db.write(|t| {
                        for &o in &gone {
                            crate::range::destroy(t, o)?;
                        }
                        image.install(t, s.index)
                    });
                    if or_crash(installed).is_none() {
                        crashed = true;
                        break;
                    }
                    for o in gone {
                        n.node.destroy(o);
                        n.apps.remove(&o);
                        self.stats.subsumed += 1;
                        removed.push(o);
                    }
                    let app = n.apps.get_mut(g).expect("an app a group");
                    let reads = std::mem::take(&mut app.reads);
                    *app = App {
                        applied,
                        reads,
                        ..App::new(image.range, s.index)
                    };
                    self.stats.installs += 1;
                }
                // (Gone: replaced by a snapshot installed this round.)
                let Some(app) = n.apps.get_mut(g) else {
                    continue;
                };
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
            if crashed {
                self.restart(id);
                return;
            }
            for o in removed {
                self.gone_here(id, o);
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
                let Some(r) = n.node.raft(g) else {
                    continue;
                };
                let check = self
                    .checks
                    .entry(g)
                    .or_insert_with(|| Checker::with_base(INIT_INDEX));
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
            // A member needs a snapshot: one made now, of the range as it
            // is, and sent.
            for &(g, _) in &groups {
                if self.nodes[&id]
                    .node
                    .raft(g)
                    .is_some_and(|r| r.needs_snapshot())
                {
                    if !self.compact_now(id, g, true) {
                        return;
                    }
                    let n = self.nodes.get_mut(&id).expect("a node");
                    if let Some(r) = n.node.raft_mut(g) {
                        r.send_snapshots();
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
        // (Removed already: merged away by an entry of this round.)
        let Some(app) = n.apps.get_mut(&g) else {
            return true;
        };
        let take = most.min(app.unapplied.len());
        let entries: Vec<Entry> = app.unapplied.drain(..take).collect();
        if entries.is_empty() {
            return self.serve_reads(id, g);
        }
        assert!(app.ready, "node {id} applies group {g} without its state");
        let mut range = app.range().clone();
        let Some(effects) = or_crash(apply_entries(&n.db, g, &mut range, &entries)) else {
            self.restart(id);
            return false;
        };
        app.range = Some(range);
        app.index = entries.last().expect("some").index;
        app.applied.extend(entries.iter().cloned());
        let check = &self.checks[&g];
        for e in &entries {
            check.applied(id, e);
        }
        for effect in effects {
            match effect {
                Effect::Answer { client, seq, out } => self.answer(id, client, seq, out),
                Effect::Moved { client, seq } => self.moved(id, client, seq),
                Effect::Split { right, .. } => {
                    if !self.split_here(id, right) {
                        return false;
                    }
                    // The left range's leader stands for the right one at
                    // once.
                    let n = self.nodes.get_mut(&id).expect("a node");
                    if n.node.raft(g).is_some_and(|r| r.role() == Role::Leader)
                        && let Some(r) = n.node.raft_mut(right)
                    {
                        r.campaign_now();
                    }
                }
                Effect::Merged { right } => {
                    let n = self.nodes.get_mut(&id).expect("a node");
                    if !n.node.is_tombstoned(right) {
                        n.node.destroy(right);
                    }
                    n.apps.remove(&right);
                    self.gone_here(id, right);
                }
                Effect::Frozen | Effect::None => {}
            }
        }
        self.serve_reads(id, g) && self.compact(id, g)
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

    /// Node `id` applied a split: group `right`'s member started.
    /// Whether the node is still up.
    fn split_here(&mut self, id: NodeId, right: GroupId) -> bool {
        let n = self.nodes.get_mut(&id).expect("a node");
        if start_range(&mut n.node, &mut n.apps, &n.cfg, &n.db, right).is_none() {
            self.restart(id);
            return false;
        }
        true
    }

    /// A packet to node `id` let in: a member made for a group it does not
    /// have (unless removed for good, or merged away — the message
    /// dropped, a member of it removed); a range's snapshot over another
    /// range's member replaces it if that range was merged away, or is
    /// dropped if that range is live ([`crate::range::overlap`]) — the
    /// routing says which (CockroachDB's replica GC queue asks its meta
    /// ranges).  A member removed goes from the store first (its keys,
    /// unless a merge gave them away).  `None`: the node crashed meanwhile.
    fn admit(&mut self, id: NodeId, mut p: Packet) -> Option<Packet> {
        let (merged, history) = (&self.merged, &self.history);
        let n = self.nodes.get_mut(&id).expect("a node");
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
                    matches!(c, crate::range::Change::Merge { left, right, generation, .. }
                    if *right == g
                        && n.node.has(*left)
                        && n.apps.get(left).is_none_or(|a| {
                            !a.ready || a.range().desc.generation < *generation
                        }))
                });
                if !awaited && !n.node.is_tombstoned(g) {
                    or_crash(n.db.write(|t| crate::range::destroy(t, g)))?;
                    n.node.destroy(g);
                    n.apps.remove(&g);
                    self.stats.subsumed += 1;
                    removed.push(g);
                }
                continue;
            }
            if !n.node.has(g) {
                if n.node.is_tombstoned(g) {
                    continue;
                }
                let mut raft = Raft::new(
                    group_config(&n.cfg, g),
                    HardState::default(),
                    Log::restore((0, 0), Vec::new(), 0, 0),
                    None,
                );
                // New: it answered no leader of the group.
                raft.promised_none();
                n.node.add(g, raft);
                n.apps.insert(g, App::default());
            }
            if let Body::Snapshot { snapshot } = &m.body {
                let desc = snapshot_desc(&snapshot.data);
                let local: Vec<(GroupId, Descriptor)> = n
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
                                "{:>9} n{id} g{g} snapshot {desc:?} refused: {local:?}",
                                self.now
                            );
                        }
                        self.stats.snapshots_refused += 1;
                        continue;
                    }
                }
            }
            msgs.push((g, m));
        }
        p.msgs = msgs;
        for g in removed {
            self.gone_here(id, g);
        }
        Some(p)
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
                .apps
                .iter()
                .filter(|(g, a)| a.ready && !self.merged.contains(g))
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
            if self.nodes.get(&to).is_some_and(|n| !n.paused) {
                match self.admit(to, p) {
                    Some(p) => {
                        let n = self.nodes.get_mut(&to).expect("a node");
                        n.node.step(p);
                        self.drain(to);
                    }
                    None => self.restart(to),
                }
                self.check_leases();
                self.check_ranges();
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
        let command = self.next_command.to_be_bytes().to_vec();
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
        let quiescence = self.quiescence;
        let n = self.nodes.get_mut(&id).expect("a node");
        n.fs.crash();
        let (node, apps, db) = boot(&n.fs, &n.cfg, self.g0, n.segment_limit, quiescence);
        n.node = node;
        n.apps = apps;
        n.db = db;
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
            if let Some(app) = self.nodes[&id].apps.get(g) {
                for e in &app.applied {
                    check.applied(id, e);
                }
            }
        }
        self.drain(id);
    }

    /// A snapshot of node `id`'s state machine of group `g` once enough
    /// was applied past the last: persisted, then the log compacted.
    /// Whether the node is still up (a crash may strike while it writes).
    fn compact(&mut self, id: NodeId, g: GroupId) -> bool {
        self.compact_now(id, g, false)
    }

    /// A snapshot of node `id`'s state machine of group `g`, if anything
    /// was applied past the last and `now` or enough was.  Whether the
    /// node is still up.
    fn compact_now(&mut self, id: NodeId, g: GroupId, now: bool) -> bool {
        let n = self.nodes.get_mut(&id).expect("a node");
        let (Some(r), Some(app)) = (n.node.raft(g), n.apps.get(&g)) else {
            return true;
        };
        let held = r.log().snapshot_point().0;
        let index = app.applied_index();
        let due = if now { 1 } else { n.compact_every };
        if !app.ready || index.saturating_sub(held) < due {
            return true;
        }
        // The range as the store holds it now: what was applied.
        let Some(image) = or_crash(n.db.read(|t| Image::read(t, g))) else {
            self.restart(id);
            return false;
        };
        let image = image.expect("a range held");
        let snap = r.snapshot(index, Arc::new(encode_state(&image, &app.applied)));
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
        let mut next_change = self.now + self.exp(self.range_changes_per_second);
        let mut next_drive = self.now;
        let mut next_retry = self.now;
        while self.now < end {
            let until = next_fault
                .min(next_propose)
                .min(next_replace)
                .min(next_op)
                .min(next_change)
                .min(next_drive)
                .min(next_retry)
                .min(end);
            self.run_until(until);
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
                self.drive_ranges();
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
            self.drive_ranges();
            if self.replacing.is_some() || self.change.is_some() {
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
                    let (Some(r), Some(app)) = (n.node.raft(g), n.apps.get(&g)) else {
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
        panic!(
            "no convergence in {millis} ms: {} groups not converged, e.g. {state:?}, replacing {:?}, changing {:?}",
            self.groups.len() - done.len(),
            self.replacing,
            self.change.as_ref().map(|c| match c {
                Change::Split { left, right, .. } => ("split", *left, *right),
                Change::Freeze { left, right, .. } => ("freeze", *left, *right),
                Change::Absorb { left, right, .. } => ("absorb", *left, *right),
            })
        );
    }

    /// The leader of group `g` of the highest term among the nodes in
    /// service.
    fn leader(&self, g: GroupId) -> Option<NodeId> {
        self.nodes
            .values()
            .filter(|n| !n.stopped)
            .filter_map(|n| n.node.raft(g))
            .filter(|r| r.role() == Role::Leader)
            .max_by_key(|r| r.term())
            .map(|r| r.id())
    }

    /// A voter's replacement begun, if none is under way: a new node,
    /// joining every group as a learner.
    pub fn start_replacement(&mut self) {
        if self.replacing.is_some() || self.change.is_some() {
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

    /// The group holding `key`, as the clients' routing says.
    fn group_of(&self, key: Key) -> GroupId {
        self.meta
            .range(..=key)
            .next_back()
            .expect("a range from 0")
            .1
            .0
    }

    /// The generation of group `g`'s range the furthest member applied
    /// (0: none holds it).
    fn applied_generation(&self, g: GroupId) -> u64 {
        self.nodes
            .values()
            .filter_map(|n| n.apps.get(&g).filter(|a| a.ready))
            .map(|a| a.range().desc.generation)
            .max()
            .unwrap_or(0)
    }

    /// A split or a merge begun, if none and no replacement is under way:
    /// a range split at a key at random (at most one past the clients'
    /// keys), or two neighbours merged.
    pub fn start_change(&mut self) {
        if self.change.is_some() || self.replacing.is_some() {
            return;
        }
        let ranges: Vec<(Key, GroupId, u64)> = self
            .meta
            .iter()
            .map(|(&k, &(g, generation))| (k, g, generation))
            .collect();
        if ranges.len() < 2 || self.rng.below(2) == 0 {
            let i = self.rng.below(ranges.len() as u64) as usize;
            let (start, left, generation) = ranges[i];
            let end = ranges.get(i + 1).map(|r| r.0);
            let at = start
                + 1
                + self
                    .rng
                    .below(self.workload.keys.saturating_sub(start).max(1));
            if end.is_some_and(|e| at >= e) {
                return;
            }
            let right = self.next_group;
            self.next_group += 1;
            if self.trace {
                eprintln!("{:>9} split g{left} at {at} into g{right}", self.now);
            }
            self.change = Some(Change::Split {
                left,
                at,
                right,
                generation,
            });
        } else {
            let i = self.rng.below(ranges.len() as u64 - 1) as usize;
            let (left, right) = (ranges[i].1, ranges[i + 1].1);
            if self.trace {
                eprintln!("{:>9} merge g{right} into g{left}", self.now);
            }
            self.change = Some(Change::Freeze {
                left,
                right,
                generation: ranges[i + 1].2,
            });
        }
        self.change_retry = self.now;
        self.change_started = self.now;
        // Proposed at once, not at the next drive.
        self.drive_ranges();
    }

    /// The split or merge under way moved on: done once a member applied
    /// it (the routing updated), else its command proposed to the range's
    /// leader (again, after a while: a copy too many takes no effect).
    fn drive_ranges(&mut self) {
        let Some(change) = self.change.clone() else {
            return;
        };
        let (g, admin) = match change {
            Change::Split {
                left,
                at,
                right,
                generation,
            } => {
                if self.applied_generation(left) > generation {
                    let start = self.meta.iter().find(|(_, v)| v.0 == left).map(|(&k, _)| k);
                    self.meta
                        .insert(start.expect("routed"), (left, generation + 1));
                    self.meta.insert(at, (right, generation + 1));
                    self.groups.push(right);
                    self.history.push(crate::range::Change::Split {
                        left,
                        right,
                        generation: generation + 1,
                    });
                    self.change = None;
                    self.stats.splits += 1;
                    self.stats.split_micros += self.now - self.change_started;
                    return;
                }
                let split = Admin::Split {
                    at: key(at),
                    right,
                    voters: self.voters.clone(),
                    generation,
                };
                (left, split)
            }
            Change::Freeze {
                left,
                right,
                generation,
            } => {
                let frozen = |n: &SimNode| {
                    n.apps.get(&right).is_some_and(|a| {
                        a.ready && a.range().frozen && a.range().desc.generation == generation
                    })
                };
                // Every member applied the freeze — the keys at rest on
                // each (CockroachDB waits so before it merges): the merge
                // proposed.
                if self
                    .voters
                    .iter()
                    .all(|v| self.nodes.get(v).is_some_and(frozen))
                {
                    let span = self
                        .nodes
                        .values()
                        .find(|n| frozen(n))
                        .map(|n| n.apps[&right].range().desc.clone())
                        .expect("frozen");
                    let lgen = self.meta.values().find(|v| v.0 == left).expect("routed").1;
                    self.change = Some(Change::Absorb {
                        left,
                        right,
                        span,
                        generation: lgen,
                    });
                    self.change_retry = self.now;
                    return;
                }
                if self.nodes.values().any(frozen) {
                    // Committed: the others catching up.
                    return;
                }
                (right, Admin::Freeze { generation })
            }
            Change::Absorb {
                left,
                right,
                span,
                generation,
            } => {
                if self.applied_generation(left) > generation {
                    let start = self.meta.iter().find(|(_, v)| v.0 == left).map(|(&k, _)| k);
                    let span = &span;
                    self.meta
                        .remove(&key_number(&span.start).expect("a client key"));
                    self.meta.insert(
                        start.expect("routed"),
                        (left, generation.max(span.generation) + 1),
                    );
                    self.groups.retain(|&x| x != right);
                    self.merged.insert(right);
                    self.history.push(crate::range::Change::Merge {
                        left,
                        right,
                        span: span.clone(),
                        generation: generation.max(span.generation) + 1,
                    });
                    self.change = None;
                    self.stats.merges += 1;
                    self.stats.merge_micros += self.now - self.change_started;
                    return;
                }
                let merge = Admin::Merge {
                    right,
                    span,
                    generation,
                };
                (left, merge)
            }
        };
        if self.now < self.change_retry {
            return;
        }
        let Some(l) = self.leader(g) else { return };
        let n = self.nodes.get_mut(&l).expect("a node");
        if n.node
            .raft_mut(g)
            .expect("its leader")
            .propose(admin.encode())
            .is_ok()
        {
            self.change_retry = self.now + 20 * TICK;
            self.drain(l);
        }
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
        let Some(key) = self.workload.clients[i]
            .pending
            .as_ref()
            .map(|p| p.cmd.op.key())
        else {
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
        let (cmd, mode) = (p.cmd, p.mode);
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
                    // (A crash meanwhile: the read is lost with it.)
                    let _ = self.serve_reads(target, g);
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

    /// Node `id`'s confirmed reads of group `g` whose index it applied,
    /// answered from its store.  Whether the node is still up.
    fn serve_reads(&mut self, id: NodeId, g: GroupId) -> bool {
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
            let client = self.workload.clients[i].id;
            let n = &self.nodes[&id];
            if n.apps[&g].range().serves(key) {
                let Some(value) = or_crash(n.db.read(|t| crate::range::get(t, key))) else {
                    self.restart(id);
                    return false;
                };
                self.answer(id, client, seq, value);
            } else {
                self.moved(id, client, seq);
            }
        }
        true
    }

    /// Whether node `id`'s store agrees with its ranges: every range it
    /// holds is a member's of the node, as that member's state machine
    /// has it (descriptor, frozen or not, the last entry applied), and
    /// every member holding a range holds it there; and every key of the
    /// store lies in one of its ranges (none left behind by a range
    /// removed, nor shared).
    pub fn check_store(&self, id: NodeId) -> Result<(), String> {
        let n = &self.nodes[&id];
        let held =
            n.db.read(|t| {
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
                Ok((held, keys))
            })
            .map_err(|e| format!("node {id}: the store unreadable: {e}"));
        let (held, keys) = held?;
        for s in &held {
            let g = s.range.id();
            match n.apps.get(&g) {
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
        for (g, _) in n.apps.iter().filter(|(_, a)| a.ready) {
            if !held.iter().any(|s| s.range.id() == *g) {
                return Err(format!("node {id}: group {g}'s range not in the store"));
            }
        }
        let mut spans: Vec<&Descriptor> = held.iter().map(|s| &s.range.desc).collect();
        spans.sort_unstable_by(|a, b| a.start.cmp(&b.start));
        for w in spans.windows(2) {
            if crate::range::overlaps(w[0], w[1])
                && ![w[0].id, w[1].id].iter().any(|g| self.merged.contains(g))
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
            for (&g, a) in n.apps.iter().filter(|(_, a)| a.ready) {
                let image =
                    n.db.read(|t| Image::read(t, g))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A split applied where a message made the new group's member before:
    /// it keeps the term and vote it persisted (else it could vote twice
    /// in a term); a member of a term before the range's start votes
    /// afresh; a member holding the range already is not touched.
    #[test]
    fn a_split_keeps_the_new_members_vote() {
        for (term, vote, want) in [(7, Some(2), (7, Some(2))), (3, Some(2), (INIT_TERM, None))] {
            let fs = SimFs::new(1);
            let store =
                LogStore::open(Arc::new(fs.clone()), Path::new(DIR), 1 << 20).expect("opens");
            let db = Engine::open(&fs, 1).expect("opens");
            let cfg = Config::new(1, &[1, 2, 3]);
            let mut node = MultiNode::new(1, store, cfg.election_ticks, false);
            let mut apps = BTreeMap::new();
            let hard = HardState {
                term,
                vote,
                commit: 0,
            };
            let log = Log::restore((0, 0), Vec::new(), 0, 0);
            node.add(9, Raft::new(group_config(&cfg, 9), hard, log, None));
            apps.insert(9, App::default());
            // The split wrote the range to the store.
            let state = Range::new(crate::range::desc(9, 5, None, 1));
            db.write(|t| crate::range::create(t, &state, &[1, 2, 3], INIT_INDEX))
                .expect("written");
            start_range(&mut node, &mut apps, &cfg, &db, 9).expect("up");
            let h = node.raft(9).expect("made").hard_state();
            assert_eq!((h.term, h.vote), want);
            assert!(apps[&9].ready);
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
            apps.get_mut(&9).expect("held").index = 42;
            start_range(&mut node, &mut apps, &cfg, &db, 9).expect("up");
            assert_eq!(apps[&9].index, 42);
        }
    }
}
