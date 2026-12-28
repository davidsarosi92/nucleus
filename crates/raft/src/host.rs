// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A node run for real (PLAN.md §M20 C4b): a thread of its own drives a
//! [`Node`] as the simulator does — ticks of a real clock, frames from
//! other nodes, a round after each, its committed entries applied, its
//! heartbeats to the driver and the driver's turn — and serves clients'
//! commands, routed by the directory.  How frames reach other nodes is
//! the caller's ([`Outbox`]): a server's connections, or a test's
//! channels.
//!
//! **Clients' sessions.**  A range keeps one result per client and
//! ignores a command older than the client's last (`crate::kv`), so a
//! client has one command out at a time.  The host is many clients'
//! front: it runs its calls on [`LANES`] client ids of its own, each
//! with one command out — a call waits for a free lane — so the
//! sessions a range keeps stay as many as hosts × lanes.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nucleus_platform::FileSystem;

use crate::driver::{Control, Directory, Request};
use crate::kv::{Command, Op, Out};
use crate::multi::{GroupId, MultiNode};
use crate::mvcc::{RecordOp, TxnId, TxnOp, TxnOut};
use crate::node::{Engine, Event, Fallible, Leased, Node, Setup};
use crate::store::LogStore;
use crate::time::{Hybrid, Source};
use crate::wire::Frame;
use crate::{NodeId, Role};

/// Client ids a host runs calls on, each one command out at a time.
pub const LANES: u64 = 16;

/// How far behind its wall a leader closes a range read in the past
/// (PLAN.md §M25 G3): writes after are pushed above `now − CLOSE_LAG_US`
/// — only a transaction running longer meets it.  (CockroachDB's target
/// is 3 s.)
pub const CLOSE_LAG_US: u64 = 2_000_000;

/// How often a range read in the past is closed again.
const CLOSE_EVERY: Duration = Duration::from_millis(200);

/// How long a range is closed after a read in the past reached its
/// leader: a member serving such reads itself sends none; when its
/// floor falls behind, the next comes to the leader and starts it again.
const FOLLOWED_FOR: Duration = Duration::from_secs(60);

/// How far in the past a follower read reads (§M25 G4): its floor, a
/// closing every [`CLOSE_EVERY`] [`CLOSE_LAG_US`] behind, has passed it
/// on a member caught up.
pub const FOLLOWER_READ_LAG_US: u64 = 3_000_000;

/// Whether `op` reads at a timestamp a closed range's members may serve:
/// [`CLOSE_LAG_US`] or more behind `wall`.
fn reads_past(op: &TxnOp, wall: u64) -> bool {
    match op {
        TxnOp::Read { ts, limit, .. }
        | TxnOp::Reads { ts, limit, .. }
        | TxnOp::Scan { ts, limit, .. }
        | TxnOp::Scans { ts, limit, .. } => {
            ts.max(limit).micros().saturating_add(CLOSE_LAG_US) <= wall
        }
        _ => false,
    }
}

/// How a host reaches other nodes.
pub trait Outbox: Send + 'static {
    /// Frame `frame` (encoded) to node `to`, at `address` (empty: not
    /// known — the caller may drop it).  Best effort: Raft and the driver
    /// send again what is lost.
    fn send(&mut self, to: NodeId, address: &[u8], frame: Vec<u8>);

    /// Given, as the host starts, what to call when a node's address
    /// refuses a connection ([`Node::refused`], gh #49); an outbox that
    /// cannot tell keeps none.
    fn attach(&mut self, refused: Refusals) {
        let _ = refused;
    }
}

/// Told that node `n`'s address refused a connection (no process listens
/// there).
pub type Refusals = Arc<dyn Fn(NodeId) + Send + Sync>;

/// Ticks a node is not heard for before calls are not sent its way
/// (250 ms of 10 ms ticks; the server's forwards wait as long).
pub const SILENT_TICKS: u64 = 25;

/// How a host runs.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// A tick of its clock.
    pub tick: Duration,
    /// Its heartbeat to the driver, every this many ticks.
    pub heartbeat_ticks: u64,
    /// Addresses of nodes to ask while it knows no driver (`--join`).
    pub join: Vec<Vec<u8>>,
    /// A call's longest wait.
    pub call_timeout: Duration,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(10),
            heartbeat_ticks: 50,
            join: Vec::new(),
            call_timeout: Duration::from_secs(10),
        }
    }
}

/// A call's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Done: what it returned.
    Done(Out),
    /// Not served here, not taken effect: the range's leader, or a
    /// member, as known — ask there (`None`: nowhere known yet; ask again
    /// later).
    Elsewhere(Option<(NodeId, Vec<u8>)>),
    /// No answer in time: it may or may not have taken effect.
    Unknown,
    /// The node stopped.
    Stopped,
}

/// What a host is, for whoever asks (a catalog, a status).
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// The node's id.
    pub node: NodeId,
    /// Its cluster (0: not yet told).
    pub cluster: u64,
    /// The directory, as last told.
    pub directory: Option<Directory>,
    /// The groups it holds, with its role in each.
    pub groups: Vec<(GroupId, Role)>,
    /// Whether it runs the driver.
    pub driver: bool,
    /// Where it last found the driver, if not here.
    pub driver_hint: Option<NodeId>,
    /// The nodes it hears from, each with the ticks since it last did.
    pub silent: Vec<(NodeId, u64)>,
    /// The ranges it holds a member of, each with its leader as that
    /// member knows (gh #41).
    pub led: Vec<(nucleus_range::Descriptor, Option<NodeId>)>,
    /// Gone (decommissioned), every member let go.
    pub left: bool,
    /// Where its cluster's timestamps come from, once told.
    pub source: Option<Source>,
    /// Frames refused for a clock ahead beyond the bound, and by how much
    /// the last was (PLAN.md §M21 T1).
    pub clock_refused: (u64, u64),
    /// Why it stopped, if it did.
    pub failed: Option<String>,
    /// Snapshots its ranges' members made, since it started.
    pub snapshots: u64,
    /// Snapshots its ranges' members installed, since it started.
    pub installs: u64,
    /// Reads its members answered without leading their range, below its
    /// closed floor (§M25 G4), since it started.
    pub follower_reads: u64,
    /// The cluster's level, as the driver last told it (0: not yet;
    /// PLAN.md §M29 U5).
    pub level: u32,
    /// An upgrade under way, as it knows ([`Node::mixed`]).
    pub mixed: bool,
    /// The versions written over in each range it holds a member of, since
    /// it was loaded here (gh #61).
    pub over: std::collections::BTreeMap<GroupId, u64>,
}

/// Where frames for a host go in: cloneable, for a transport's threads.
#[derive(Clone)]
pub struct Inlet(Sender<Input>);

impl Inlet {
    /// A frame from another node, taken in.
    pub fn deliver(&self, frame: Vec<u8>) {
        let _ = self.0.send(Input::Frame(frame));
    }
}

impl std::fmt::Debug for Inlet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Inlet")
    }
}

/// The setup of a new cluster's first node `id`: the system range and
/// one range of the clients' keys (from `01`), it their one voter, a rule
/// of `replicas` voters for every key — nodes joining are given replicas
/// until there are as many; its transactions' timestamps from `source`.
pub fn first_node(
    id: NodeId,
    address: &[u8],
    locality: &[u8],
    replicas: u8,
    source: Source,
) -> Setup {
    use std::hash::BuildHasher;
    let ranges = vec![
        crate::driver::system_desc(),
        crate::range::Descriptor {
            id: crate::driver::SYSTEM + 1,
            start: vec![0x01],
            end: None,
            generation: 0,
            sticky: false,
            forced: false,
        },
    ];
    let cluster = std::collections::hash_map::RandomState::new().hash_one(id) | 1;
    Setup {
        config: crate::Config::new(id, &[id]),
        system_records: crate::driver::initial_records(cluster, &ranges, replicas, source),
        initial: ranges,
        ..joining_node(id, address, locality)
    }
}

/// The setup of node `id` joining a cluster: no ranges of its own until
/// the driver places some on it.
pub fn joining_node(id: NodeId, address: &[u8], locality: &[u8]) -> Setup {
    Setup {
        config: crate::Config::new(id, &[]),
        initial: Vec::new(),
        compact_every: 1_000,
        quiescence: true,
        keep_history: false,
        system_records: Vec::new(),
        timing: crate::driver::Timing::default(),
        address: address.to_vec(),
        locality: locality.to_vec(),
        shape: crate::node::Shape::DEFAULT,
        // (A log's sync averaging 100 ms: something is wrong with its
        // disk.)
        slow_sync: 100_000,
        build: crate::driver::NodeBuild {
            release: nucleus_storage::compat::this_release(),
            reads: nucleus_storage::compat::CLUSTER_LEVEL,
            knows: 0,
            hold: false,
        },
    }
}

enum Input {
    Frame(Vec<u8>),
    /// Its leaderships handed away; how many it still leads.
    Leave(Sender<usize>),
    Call(Op, Sender<Answer>),
    Ask(Request, Sender<bool>),
    Time(u32, Sender<Option<Hybrid>>),
    /// A node's address refused a connection.
    Refused(NodeId),
    Stop,
}

/// A node running on a thread of its own.
pub struct Host {
    tx: Sender<Input>,
    status: Arc<Mutex<Status>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("status", &self.status())
            .finish()
    }
}

/// A node's storage opened: its Raft log under `dir` on `fs`, its ranges
/// in `db`.
pub fn open_node(
    fs: Arc<dyn FileSystem>,
    dir: &Path,
    db: nucleus_kv::Database,
    setup: &Setup,
) -> Fallible<Node> {
    let store = LogStore::open(fs, dir, 64 << 20).map_err(crate::node::Fault::Log)?;
    let cfg = &setup.config;
    let groups = MultiNode::new(cfg.id, store, cfg.election_ticks, setup.quiescence);
    Node::open(groups, Engine::new(db), setup)
}

impl Host {
    /// `node` started on a thread of its own.
    pub fn start(node: Node, mut outbox: impl Outbox, config: HostConfig) -> Self {
        let (tx, rx) = mpsc::channel();
        let told = Mutex::new(tx.clone());
        outbox.attach(Arc::new(move |n| {
            let _ = told
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(Input::Refused(n));
        }));
        let status = Arc::new(Mutex::new(Status {
            node: node.id(),
            ..Status::default()
        }));
        let s = Arc::clone(&status);
        let thread = std::thread::Builder::new()
            .name(format!("raft node {:x}", node.id()))
            .spawn(move || {
                let clock = Clock::new(config.tick, Instant::now());
                let lanes = Lanes::new();
                let closer = (lanes.base + LANES.next_power_of_two(), 0);
                let mut run = Run {
                    node,
                    outbox: Box::new(outbox),
                    config,
                    status: s,
                    lanes,
                    ticks: 0,
                    join_at: 0,
                    times: BTreeMap::new(),
                    parked: Vec::new(),
                    asks: Vec::new(),
                    clock,
                    next_time: 0,
                    unreadable: (0, None),
                    followed: BTreeMap::new(),
                    closed_at: BTreeMap::new(),
                    closer,
                };
                run.run(&rx);
            })
            .expect("a thread");
        Self {
            tx,
            status,
            thread: Some(thread),
        }
    }

    /// A frame from another node, taken in.
    pub fn deliver(&self, frame: Vec<u8>) {
        let _ = self.tx.send(Input::Frame(frame));
    }

    /// Where frames for it go in.
    pub fn inlet(&self) -> Inlet {
        Inlet(self.tx.clone())
    }

    /// A client's command run: its answer (waits).
    pub fn call(&self, op: Op) -> Answer {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Input::Call(op, tx)).is_err() {
            return Answer::Stopped;
        }
        rx.recv().unwrap_or(Answer::Stopped)
    }

    /// A request to the driver: whether this node runs it and wrote it —
    /// answered once the write it queued is applied in the system range,
    /// `false` if the driver moved first or the call's time ran out (ask
    /// again, of the driver now; answered at once, a decommission was
    /// lost when the driver moved before writing it).
    pub fn ask(&self, r: Request) -> bool {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Input::Ask(r, tx)).is_err() {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    /// `count` timestamps for transactions (PLAN.md §M21 T1): the first,
    /// the rest following it; `None` if none came in the call's longest
    /// wait (no driver reached, or it holds no lease).
    pub fn timestamps(&self, count: u32) -> Option<Hybrid> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Input::Time(count, tx)).ok()?;
        rx.recv().ok().flatten()
    }

    /// Where the range holding `key` ends, as this node's directory says
    /// (`None`: the last range, or no directory yet) — a transaction's
    /// coordinator cuts its spans there (§M21 T7).
    pub fn range_end(&self, key: &[u8]) -> Option<Vec<u8>> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.directory.as_ref()?.range_of(key)?.desc.end.clone()
    }

    /// The voter of the range holding `key` nearest this node, with its
    /// address (PLAN.md §M25 G4): the one sharing the most of this node's
    /// outermost locality tiers, heard lately — `None` if this node holds
    /// a member of it (which answers or sends on itself), or none is
    /// nearer than its leader.
    pub fn nearest_of(&self, key: &[u8]) -> Option<(NodeId, Vec<u8>)> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if s.led.iter().any(|(d, _)| d.contains(key)) {
            return None;
        }
        let d = s.directory.as_ref()?;
        let r = d.range_of(key)?;
        let locality = |n: NodeId| {
            d.nodes
                .iter()
                .find(|(m, _)| *m == n)
                .map(|(_, rec)| &rec.locality[..])
        };
        let mine = locality(s.node)?;
        let near = |n: NodeId| locality(n).map_or(0, |l| crate::driver::shared(mine, l));
        let heard = |n: NodeId| {
            s.silent
                .iter()
                .find(|(m, _)| *m == n)
                .is_none_or(|&(_, t)| t < SILENT_TICKS)
        };
        let best = r
            .voters
            .iter()
            .copied()
            .filter(|&v| v != s.node && heard(v))
            .max_by_key(|&v| (near(v), Some(v) == r.leader))?;
        if r.leader.is_some_and(|l| near(l) >= near(best)) {
            return None;
        }
        Some((best, d.address(best)?.to_vec()))
    }

    /// The leader of the range holding `key`, as this node knows: its
    /// member's, if it holds one, else the directory's (`None`: not
    /// known).
    pub fn leader_of(&self, key: &[u8]) -> Option<NodeId> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, l)) = s.led.iter().find(|(d, _)| d.contains(key)) {
            return *l;
        }
        s.directory.as_ref()?.range_of(key)?.leader
    }

    /// Node `n`'s address, as the directory says.
    pub fn address_of(&self, n: NodeId) -> Option<Vec<u8>> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.directory.as_ref()?.address(n).map(<[u8]>::to_vec)
    }

    /// The nodes it hears from, each with the ticks since it last did.
    pub fn silent(&self) -> Vec<(NodeId, u64)> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.silent.clone()
    }

    /// Node `n` taken for gone as a process — its address refuses, or it
    /// does not answer at all (a ping, gh #49): waited on an election
    /// timeout, not on its patience ([`Node::refused`]).
    pub fn gone(&self, n: NodeId) {
        let _ = self.tx.send(Input::Refused(n));
    }

    /// Ticks since it last heard from node `n` (`None`: never heard of,
    /// not one it shares a range with).
    pub fn silent_ticks(&self, n: NodeId) -> Option<u64> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.silent.iter().find(|(m, _)| *m == n).map(|&(_, t)| t)
    }

    /// Where its cluster's timestamps come from, once told.
    pub fn source(&self) -> Option<Source> {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).source
    }

    /// What it is now.
    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Its ranges' leaderships handed to other voters, before it stops
    /// ([`Node::lead_away`], PLAN.md §M29 U5): asked until it leads none
    /// or `within` is up.  How many it still leads.
    pub fn leave(&self, within: Duration) -> usize {
        let end = Instant::now() + within;
        loop {
            let (tx, rx) = std::sync::mpsc::channel();
            if self.tx.send(Input::Leave(tx)).is_err() {
                return 0;
            }
            let led = rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or(usize::MAX);
            if led == 0 || Instant::now() >= end {
                return led;
            }
            std::thread::sleep(Duration::from_millis(50).min(end - Instant::now()));
        }
    }

    /// Stopped, its thread joined.
    pub fn stop(mut self) {
        self.halt();
    }

    /// Told to stop where others still hold it: its thread ends after its
    /// round (joined when it is dropped), and calls after that fail.
    pub fn stop_shared(&self) {
        let _ = self.tx.send(Input::Stop);
    }

    fn halt(&mut self) {
        let _ = self.tx.send(Input::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.halt();
    }
}

/// A call waiting: for a lane, or for its answer.
struct Waiting {
    op: Op,
    reply: Sender<Answer>,
    deadline: Instant,
    /// The index its command was proposed at, once it is.
    proposed: Option<crate::Index>,
}

/// The host's client ids, each one command out at a time.
struct Lanes {
    /// Its client ids' base: random, the top bit clear (a driver's are set).
    base: u64,
    /// Per lane: its last number, and the call out on it with its group.
    lanes: Vec<(u64, Option<(GroupId, Waiting)>)>,
    queue: VecDeque<Waiting>,
}

impl Lanes {
    fn new() -> Self {
        use std::hash::BuildHasher;
        let r = std::collections::hash_map::RandomState::new().hash_one(Instant::now());
        // Room for the lanes below, the top bit clear.
        let base = (r & (u64::MAX >> 1)) & !(LANES.next_power_of_two() - 1);
        Self {
            base,
            lanes: (0..LANES).map(|_| (0, None)).collect(),
            queue: VecDeque::new(),
        }
    }

    fn lane_of(&self, client: u64) -> Option<usize> {
        (client & !(LANES.next_power_of_two() - 1) == self.base)
            .then(|| (client - self.base) as usize)
            .filter(|&l| l < self.lanes.len())
    }
}

struct Run {
    node: Node,
    outbox: Box<dyn Outbox>,
    config: HostConfig,
    status: Arc<Mutex<Status>>,
    lanes: Lanes,
    ticks: u64,
    /// Which join address the next heartbeat with no driver known goes to.
    join_at: usize,
    /// Requests for timestamps out, by id.
    times: BTreeMap<u64, TimeAsk>,
    next_time: u64,
    /// Watches of transactions' records held until they change (gh #36).
    parked: Vec<Parked>,
    /// Requests to the driver taken, answered once written.
    asks: Vec<DriverAsk>,
    /// When the clock's next tick is due.
    clock: Clock,
    /// Frames that did not decode since the last said so, and when it
    /// was said (§M29 U3).
    unreadable: (u64, Option<Instant>),
    /// Ranges led here read in the past lately, closed until (§M25 G3).
    followed: BTreeMap<GroupId, Instant>,
    /// When each was last closed.
    closed_at: BTreeMap<GroupId, Instant>,
    /// The client id its closings go as, and its last number.
    closer: (u64, u64),
}

/// A request to the driver taken here: answered once the driver of
/// `term` applied `count` of its writes ([`Driver::queued`]).
struct DriverAsk {
    term: crate::Term,
    count: u64,
    reply: Sender<bool>,
    deadline: Instant,
}

/// A watch of a transaction's record ([`RecordOp::Watch`]) held by the
/// range's leader here until the record's status is not `seen`, `until`
/// passes, or it stops leading the range.
struct Parked {
    g: GroupId,
    anchor: Vec<u8>,
    txn: TxnId,
    seen: u8,
    until: Instant,
    reply: Sender<Answer>,
}

/// A request for timestamps out.
struct TimeAsk {
    count: u32,
    reply: Sender<Option<Hybrid>>,
    deadline: Instant,
    /// The tick it was last sent at.
    sent: u64,
    /// The node it was last sent to (`None`: to none, no driver known).
    to: Option<NodeId>,
}

/// A request for timestamps unanswered goes again after this many ticks.
const TIME_RETRY_TICKS: u64 = 20;

/// At most this many inputs taken before a round (a bound on an answer's
/// wait behind others').
const BATCH: usize = 256;

/// What [`Run::due`] did.
enum Due {
    /// No tick due yet.
    Not,
    /// Ticked.
    Ticked,
    /// Ticked, and the node stops.
    Stop,
}

/// The wall clock, microseconds since the Unix epoch.
fn wall() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

impl Run {
    fn run(&mut self, rx: &Receiver<Input>) {
        self.clock = Clock::new(self.config.tick, Instant::now());
        loop {
            match self.due() {
                Due::Stop => break,
                Due::Ticked => continue,
                Due::Not => {}
            }
            let now = Instant::now();
            if !self.parked.is_empty() {
                self.watched(None, now);
            }
            let until = self
                .parked
                .iter()
                .map(|p| p.until)
                .fold(self.clock.next_tick, Instant::min);
            match rx.recv_timeout(until.saturating_duration_since(now)) {
                Ok(Input::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(input) => {
                    // Stopped while it waited (the wait is where a pause
                    // finds it): the time that passed counted before the
                    // input is served — a lease read among it (gh #47).
                    if matches!(self.due(), Due::Stop) {
                        break;
                    }
                    // What is waiting taken with it, then one round for all
                    // (group commit: one write of the log, one message a
                    // peer, for every call that came meanwhile — §M21 T8
                    // found three calls at once taking three rounds).
                    let mut go = self.take(input);
                    let mut more = 1;
                    while go && more < BATCH {
                        match rx.try_recv() {
                            Ok(input) => go = self.take(input),
                            Err(_) => break,
                        }
                        more += 1;
                    }
                    if !go
                        || !self.drain()
                        || self.node.clock_off()
                        || self.node.too_old().is_some()
                    {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        // Everyone waiting told.
        for (_, out) in &mut self.lanes.lanes {
            if let Some((_, w)) = out.take() {
                let _ = w.reply.send(Answer::Stopped);
            }
        }
        for w in self.lanes.queue.drain(..) {
            let _ = w.reply.send(Answer::Stopped);
        }
        for p in self.parked.drain(..) {
            let _ = p.reply.send(Answer::Stopped);
        }
    }

    /// The clock's tick, if one is due ([`Clock::due`]), the leases'
    /// clocks moved first by the ticks they missed (gh #47).
    fn due(&mut self) -> Due {
        let Some(missed) = self.clock.due(Instant::now()) else {
            return Due::Not;
        };
        if missed > 0 {
            self.node.lease_ticks(missed);
        }
        if !self.tick() || self.node.clock_off() || self.node.too_old().is_some() {
            Due::Stop
        } else {
            Due::Ticked
        }
    }

    /// The leases' clocks moved by the ticks of real time they did not
    /// count ([`Clock::lease`]), before anything is served.
    fn lease_clock(&mut self) {
        let behind = self.clock.lease(Instant::now());
        if behind > 0 {
            self.node.lease_ticks(behind);
        }
    }

    /// The watches parked on group `g` (`None`: on any) looked at: each
    /// whose record's status changed, whose time is up, or whose range
    /// this node no longer leads, answered with the record as it is here
    /// (gh #36).
    fn watched(&mut self, g: Option<GroupId>, now: Instant) {
        let mut i = 0;
        while i < self.parked.len() {
            let p = &self.parked[i];
            if g.is_some_and(|g| g != p.g) {
                i += 1;
                continue;
            }
            let read = self.node.record(&p.anchor, p.txn);
            let Some(rec) = self.fail(read) else {
                let p = self.parked.swap_remove(i);
                let _ = p.reply.send(Answer::Unknown);
                continue;
            };
            let p = &self.parked[i];
            let leads = self
                .node
                .raft(p.g)
                .is_some_and(|r| r.role() == Role::Leader);
            if crate::mvcc::status_of(rec.as_ref()) != p.seen || p.until <= now || !leads {
                let p = self.parked.swap_remove(i);
                let _ = p
                    .reply
                    .send(Answer::Done(Some(TxnOut::Record(rec).encode())));
            } else {
                i += 1;
            }
        }
    }

    /// A fault of its disk: the node stops (a server restarts it).
    fn fail<T>(&mut self, r: Fallible<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(f) => {
                self.status.lock().unwrap_or_else(|e| e.into_inner()).failed =
                    Some(format!("{f:?}"));
                None
            }
        }
    }

    /// One input taken (its round runs after: [`Run::drain`]); `false`:
    /// stop.
    fn take(&mut self, input: Input) -> bool {
        self.lease_clock();
        self.node.set_wall(wall());
        match input {
            Input::Frame(bytes) => match Frame::decode_at(&bytes) {
                // Stamped by a clock too far ahead: refused.
                Some((f, stamp)) if !self.node.observe(f.ends().0, stamp) => {}
                Some((Frame::Raft(p), _)) if p.to == self.node.id() => {
                    let admitted = self.node.admit(p);
                    let Some(p) = self.fail(admitted) else {
                        return false;
                    };
                    self.node.step(p);
                }
                Some((Frame::Control { from, to, msg }, _)) if to == self.node.id() || to == 0 => {
                    let replies = self.node.control(from, msg);
                    for (r, m) in replies {
                        self.send_control(r, m);
                    }
                }
                Some(_) => {}
                // Not a frame this build reads — a newer release's, or
                // damage: dropped, as Raft takes a lost message, but said
                // (at most every 10 s): a peer whose every frame is
                // dropped looks cut off (PLAN.md §M29 U3).
                None => {
                    self.unreadable.0 += 1;
                    let now = Instant::now();
                    if self
                        .unreadable
                        .1
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
                    {
                        nucleus_platform::log!(
                            "nucleus-raft: node {}: {} frame(s) this build (nucleus {}) cannot \
                             read dropped — from a newer release's node? ({} bytes, starting {:02x?})",
                            self.node.id(),
                            self.unreadable.0,
                            env!("CARGO_PKG_VERSION"),
                            bytes.len(),
                            &bytes[..bytes.len().min(4)]
                        );
                        self.unreadable = (0, Some(now));
                    }
                }
            },
            Input::Call(op, reply) => {
                let w = Waiting {
                    op,
                    reply,
                    deadline: Instant::now() + self.config.call_timeout,
                    proposed: None,
                };
                self.lanes.queue.push_back(w);
                self.dispatch();
            }
            Input::Ask(r, reply) => match self.node.driver_mut() {
                Some(d) => {
                    d.request(r);
                    let (term, count) = d.queued();
                    if d.written() >= count {
                        let _ = reply.send(true);
                    } else {
                        self.asks.push(DriverAsk {
                            term,
                            count,
                            reply,
                            deadline: Instant::now() + self.config.call_timeout,
                        });
                    }
                }
                None => {
                    let _ = reply.send(false);
                }
            },
            Input::Time(count, reply) => {
                self.next_time += 1;
                let id = self.next_time;
                self.times.insert(
                    id,
                    TimeAsk {
                        count,
                        reply,
                        deadline: Instant::now() + self.config.call_timeout,
                        sent: self.ticks,
                        to: None,
                    },
                );
                self.ask_time(id, count);
            }
            Input::Leave(reply) => {
                let _ = reply.send(self.node.lead_away());
            }
            Input::Refused(n) => self.node.refused(n),
            Input::Stop => return false,
        }
        true
    }

    /// Request `id` for timestamps sent (or answered here).
    fn ask_time(&mut self, id: u64, count: u32) {
        // (No other node known: the heartbeat finds one; asked again then.)
        let mut at = None;
        if let Some((Some(to), msg)) = self.node.ask_time(id, count) {
            self.send_control(to, msg);
            at = Some(to);
        }
        if let Some(t) = self.times.get_mut(&id) {
            t.to = at;
        }
    }

    fn send_control(&mut self, to: NodeId, msg: Control) {
        let address = self.node.address_of(to).unwrap_or_default();
        let frame = Frame::Control {
            from: self.node.id(),
            to,
            msg,
        };
        let stamp = self.node.stamp();
        self.outbox.send(to, &address, frame.encode_at(stamp));
    }

    fn tick(&mut self) -> bool {
        self.ticks += 1;
        self.node.set_wall(wall());
        self.node.tick();
        if !self.drain() {
            return false;
        }
        if self.ticks.is_multiple_of(self.config.heartbeat_ticks)
            && let Some((to, msg)) = self.node.heartbeat()
        {
            match to {
                Some(to) => self.send_control(to, msg),
                // No driver known: a node asked in turn — one it joined
                // by, or one the directory names (it answers with where
                // the driver is; the first node joined by none, and the
                // driver may have moved off it).
                None => {
                    let me = self.node.id();
                    let mut asked: Vec<Vec<u8>> = self.config.join.clone();
                    if let Some(d) = self.node.directory() {
                        asked.extend(
                            d.nodes
                                .iter()
                                .filter(|(n, _)| *n != me)
                                .map(|(_, r)| r.address.clone())
                                .filter(|a| !a.is_empty()),
                        );
                    }
                    if !asked.is_empty() {
                        let address = asked[self.join_at % asked.len()].clone();
                        self.join_at += 1;
                        let frame = Frame::Control {
                            from: me,
                            to: 0,
                            msg,
                        };
                        let stamp = self.node.stamp();
                        self.outbox.send(0, &address, frame.encode_at(stamp));
                    }
                }
            }
        }
        let driven = self.node.drive();
        let Some(out) = self.fail(driven) else {
            return false;
        };
        for (to, msg) in out {
            self.send_control(to, msg);
        }
        // Calls out of time: answered so.  One that may run twice, its
        // member here no longer leading, at once (gh #41: a leader paused
        // and deposed held them to their deadline, 5 s; the caller asks
        // again where the range is led now).
        let now = Instant::now();
        for (_, out) in &mut self.lanes.lanes {
            let late = out.as_ref().is_some_and(|(g, w)| {
                w.deadline <= now
                    || (w.op.repeatable()
                        && self.node.raft(*g).is_none_or(|r| r.role() != Role::Leader))
            });
            if late && let Some((_, w)) = out.take() {
                let _ = w.reply.send(Answer::Unknown);
            }
        }
        // Requests to the driver: answered once written; not, if the
        // driver moved (or it took too long).
        let driver = self.node.driver().map(|d| (d.queued().0, d.written()));
        self.asks.retain(|a| {
            let answer = match driver {
                Some((term, written)) if term == a.term => (written >= a.count)
                    .then_some(true)
                    .or((a.deadline <= now).then_some(false)),
                _ => Some(false),
            };
            if let Some(yes) = answer {
                let _ = a.reply.send(yes);
            }
            answer.is_none()
        });
        // Requests for timestamps: out of time answered so, the others
        // unanswered a while sent again.
        self.times.retain(|_, t| {
            let live = t.deadline > now;
            if !live {
                let _ = t.reply.send(None);
            }
            live
        });
        let mut asked = Vec::new();
        let again: Vec<(u64, u32)> = self
            .times
            .iter_mut()
            .filter(|(_, t)| self.ticks >= t.sent + TIME_RETRY_TICKS)
            .map(|(&id, t)| {
                t.sent = self.ticks;
                asked.extend(t.to);
                (id, t.count)
            })
            .collect();
        // Unanswered in time: the driver, if it was asked, taken for
        // silent, and another asked (gh #41).
        if !again.is_empty() {
            self.node.time_unanswered(&asked);
        }
        for (id, count) in again {
            self.ask_time(id, count);
        }
        self.close_followed();
        self.dispatch();
        if !self.drain() {
            return false;
        }
        self.publish();
        true
    }

    /// The ranges read in the past lately that this node leads closed
    /// (PLAN.md §M25 G3): every [`CLOSE_EVERY`], an empty scan at `wall −
    /// CLOSE_LAG_US` by no transaction proposed — a command every build
    /// applies, raising the range's floor on every member, so each serves
    /// reads below it ([`Node::closed_read`]).  Hybrid clocks only: an
    /// oracle's timestamps say nothing of the wall.
    fn close_followed(&mut self) {
        if self.followed.is_empty() {
            return;
        }
        let now = Instant::now();
        self.followed.retain(|_, until| *until > now);
        let closed_at = &mut self.closed_at;
        let followed = &self.followed;
        closed_at.retain(|g, _| followed.contains_key(g));
        let wall = self.node.wall();
        if !matches!(self.node.source(), Some(Source::Hlc { .. })) || wall <= CLOSE_LAG_US {
            return;
        }
        let at = Hybrid::at(wall - CLOSE_LAG_US);
        let due: Vec<GroupId> = self
            .followed
            .keys()
            .copied()
            .filter(|g| {
                self.closed_at
                    .get(g)
                    .is_none_or(|&t| now >= t + CLOSE_EVERY)
            })
            .collect();
        for g in due {
            let Some(app) = self.node.apps.get(&g).filter(|a| a.ready) else {
                continue;
            };
            let range = app.range();
            if range.frozen || range.floor.ts >= at {
                continue;
            }
            let start = range.desc.start.clone();
            let Some(raft) = self.node.raft_mut(g) else {
                continue;
            };
            if raft.role() != Role::Leader {
                continue;
            }
            self.closer.1 += 1;
            let cmd = Command {
                client: self.closer.0,
                seq: self.closer.1,
                op: Op::Txn(TxnOp::Scan {
                    start: start.clone(),
                    end: Some(start),
                    ts: at,
                    limit: at,
                    txn: None,
                    max: 1,
                }),
            };
            if raft.propose(cmd.encode()).is_ok() {
                self.closed_at.insert(g, now);
            }
        }
    }

    /// Calls waiting started on the lanes free.
    fn dispatch(&mut self) {
        if !self.lanes.queue.is_empty() {
            self.lease_clock();
        }
        while !self.lanes.queue.is_empty() {
            let Some(lane) = self.lanes.lanes.iter().position(|(_, o)| o.is_none()) else {
                return;
            };
            let w = self.lanes.queue.pop_front().expect("one");
            let Some(&key) = w.op.keys().first() else {
                let _ = w.reply.send(Answer::Done(None));
                continue;
            };
            // The range here holding the key, if it leads it.
            let local = self
                .node
                .apps
                .iter()
                .find(|(_, a)| a.ready && a.range().desc.contains(key))
                .map(|(&g, _)| g);
            let Some(g) = local else {
                let elsewhere = self.elsewhere_for(key);
                let _ = w.reply.send(Answer::Elsewhere(elsewhere));
                continue;
            };
            let leads = self.node.raft_mut(g).expect("held").role() == Role::Leader;
            if let Op::Txn(t) = &w.op {
                if !leads {
                    // Below the range's closed floor: answered here, as
                    // the leader would (§M25 G4).
                    let read = self.node.closed_read(g, t);
                    match self.fail(read) {
                        Some(Some(out)) => {
                            let _ = w.reply.send(Answer::Done(Some(out.encode())));
                            continue;
                        }
                        Some(None) => {}
                        None => {
                            let _ = w.reply.send(Answer::Unknown);
                            continue;
                        }
                    }
                } else if reads_past(t, self.node.wall()) {
                    // Read in the past: closed a while, so its members
                    // serve such reads (§M25 G3).
                    self.followed.insert(g, Instant::now() + FOLLOWED_FOR);
                }
            }
            let raft = self.node.raft_mut(g).expect("held");
            if raft.role() != Role::Leader {
                let leader = raft.leader();
                let hint = leader.map(|l| (l, self.node.address_of(l).unwrap_or_default()));
                let _ = w
                    .reply
                    .send(Answer::Elsewhere(hint.or_else(|| self.elsewhere_for(key))));
                continue;
            }
            // A watch of a record: answered at once if it changed, else
            // parked here until it does (gh #36).
            if let Op::Txn(TxnOp::Record {
                anchor,
                txn,
                op: RecordOp::Watch { seen, max },
            }) = &w.op
            {
                let p = Parked {
                    g,
                    anchor: anchor.clone(),
                    txn: *txn,
                    seen: *seen,
                    until: Instant::now()
                        + Duration::from_micros(*max).min(self.config.call_timeout),
                    reply: w.reply,
                };
                let read = self.node.record(&p.anchor, p.txn);
                match self.fail(read) {
                    Some(rec) if crate::mvcc::status_of(rec.as_ref()) != p.seen => {
                        let _ = p
                            .reply
                            .send(Answer::Done(Some(TxnOut::Record(rec).encode())));
                    }
                    Some(_) => self.parked.push(p),
                    None => {
                        let _ = p.reply.send(Answer::Unknown);
                    }
                }
                continue;
            }
            // A transactional read answered by the lease, a write pushed
            // above the reads it served (gh #37).
            let mut op = w.op.clone();
            if let Op::Txn(t) = &w.op {
                let leased = self.node.lease_txn(g, t.clone());
                match self.fail(leased) {
                    Some(Leased::Answered(out)) => {
                        let _ = w.reply.send(Answer::Done(Some(out.encode())));
                        continue;
                    }
                    Some(Leased::Propose(t)) => op = Op::Txn(t),
                    // (Restarted, its clocks' bound not yet told: asked
                    // again later.)
                    Some(Leased::Later) => {
                        let _ = w.reply.send(Answer::Elsewhere(None));
                        continue;
                    }
                    // (The store failed: the node stops at its round.)
                    None => {
                        let _ = w.reply.send(Answer::Unknown);
                        continue;
                    }
                }
            }
            let raft = self.node.raft_mut(g).expect("held");
            let (seq, _) = &mut self.lanes.lanes[lane];
            *seq += 1;
            let cmd = Command {
                client: self.lanes.base + lane as u64,
                seq: *seq,
                op,
            };
            match raft.propose(cmd.encode()) {
                Ok(index) => {
                    let mut w = w;
                    w.proposed = Some(index);
                    self.lanes.lanes[lane].1 = Some((g, w));
                }
                Err(e) => {
                    let hint = e
                        .leader
                        .map(|l| (l, self.node.address_of(l).unwrap_or_default()));
                    let _ = w.reply.send(Answer::Elsewhere(hint));
                }
            }
        }
    }

    /// Where a key's range is, as the directory says: its leader, else
    /// one of its voters.
    fn elsewhere_for(&self, key: &[u8]) -> Option<(NodeId, Vec<u8>)> {
        let d = self.node.directory()?;
        let r = d.range_of(key)?;
        let me = self.node.id();
        // A node not heard for a while is passed over: the directory's
        // leader may be one killed or paused seconds ago (it is told
        // late); a voter heard, in turn, answers or names the leader it
        // follows now (gh #41; CockroachDB's DistSender tries a range's
        // next replica so).
        let silent = self.node.silent();
        let live = |n: &NodeId| {
            *n != me
                && silent
                    .iter()
                    .find(|(m, _)| m == n)
                    .is_none_or(|&(_, t)| t < SILENT_TICKS)
        };
        let voters: Vec<NodeId> = r.voters.iter().copied().filter(live).collect();
        let v = r
            .leader
            .filter(live)
            .or_else(|| (!voters.is_empty()).then(|| voters[(self.ticks as usize) % voters.len()]));
        let v = v.or_else(|| {
            r.leader
                .filter(|&l| l != me)
                .or_else(|| r.voters.iter().copied().find(|&v| v != me))
        })?;
        Some((v, d.address(v)?.to_vec()))
    }

    /// Rounds until nothing is left: persisted, sent, applied; answers
    /// given.  False if the node stopped.
    fn drain(&mut self) -> bool {
        loop {
            let began = std::time::Instant::now();
            let r = self.node.persist();
            let Some(round) = self.fail(r) else {
                return false;
            };
            let Some(round) = round else { break };
            let took = began.elapsed().as_micros();
            self.node.note_sync(u64::try_from(took).unwrap_or(u64::MAX));
            let taken = self.node.take(&round);
            let Some(removed) = self.fail(taken) else {
                return false;
            };
            for g in removed {
                self.gone(g);
            }
            let groups: Vec<GroupId> = round.groups.iter().map(|(g, _)| *g).collect();
            for p in round.packets {
                let address = self.node.address_of(p.to).unwrap_or_default();
                let to = p.to;
                let stamp = self.node.stamp();
                self.outbox
                    .send(to, &address, Frame::Raft(p).encode_at(stamp));
            }
            for g in groups {
                let r = self.node.apply(g, usize::MAX);
                if self.fail(r).is_none() {
                    return false;
                }
                if !self.parked.is_empty() {
                    self.watched(Some(g), Instant::now());
                }
                let r = self.node.send_snapshots(g);
                if self.fail(r).is_none() {
                    return false;
                }
            }
            self.events();
        }
        // What came of no round — a timestamp handed out, a driver's
        // answer — told now, not at the next tick (found measuring §M21
        // T8: every timestamp waited for one, 10 ms).
        self.events();
        true
    }

    /// Calls on group `g`'s member here, removed: their outcome not
    /// known — a command proposed here may yet commit on the others, so
    /// running it again could apply it twice.
    fn gone(&mut self, g: GroupId) {
        for (_, out) in &mut self.lanes.lanes {
            if out.as_ref().is_some_and(|(og, _)| *og == g)
                && let Some((_, w)) = out.take()
            {
                let _ = w.reply.send(Answer::Unknown);
            }
        }
    }

    fn events(&mut self) {
        let counts = self.node.take_counts();
        if counts.snapshots > 0 || counts.installs > 0 || counts.follower_reads > 0 {
            let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
            s.snapshots += counts.snapshots;
            s.installs += counts.installs;
            s.follower_reads += counts.follower_reads;
        }
        for e in self.node.take_events() {
            match e {
                Event::Answer { client, seq, out } => {
                    self.answer(client, seq, Answer::Done(out));
                }
                Event::Moved { client, seq } => {
                    self.answer(client, seq, Answer::Elsewhere(None));
                }
                Event::Gone(g) => self.gone(g),
                Event::Applied(..) => {}
                Event::Timestamps { id, first, .. } => {
                    if let Some(t) = self.times.remove(&id) {
                        let _ = t.reply.send(Some(first));
                    }
                }
                Event::ClockAhead { by, .. } => {
                    let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    s.clock_refused = (s.clock_refused.0 + 1, by);
                }
                Event::TooOld { why } => {
                    // It stops (below), as for a clock off.
                    self.status.lock().unwrap_or_else(|e| e.into_inner()).failed =
                        Some(format!("refused by the cluster: {why}"));
                }
                Event::ClockOff { offset } => {
                    // It stops (below): its clock must be put right first.
                    self.status.lock().unwrap_or_else(|e| e.into_inner()).failed = Some(format!(
                        "this node's clock is off from the others' by {offset} µs, more than the cluster's bound allows (§M21): stopped"
                    ));
                }
            }
        }
        self.settle();
    }

    /// The calls whose group applied past the index their command was
    /// proposed at and that were not answered (gh #51): the command was
    /// taken in without its answer — by a snapshot — and its session
    /// says what it returned, or the entry there is another's (a leader
    /// deposed before it committed) and the command was not applied and
    /// never will be: asked again where the range is led now, not
    /// answered "unknown" at its deadline — a replica moved off a node,
    /// or its leadership, made a `cluster kv put` fail so on CI.
    fn settle(&mut self) {
        for lane in 0..self.lanes.lanes.len() {
            let Some((g, w)) = &self.lanes.lanes[lane].1 else {
                continue;
            };
            let (g, Some(at)) = (*g, w.proposed) else {
                continue;
            };
            if self.node.applied_index(g).is_none_or(|i| i < at) {
                continue;
            }
            let client = self.lanes.base + lane as u64;
            let seq = self.lanes.lanes[lane].0;
            let answer = match self.node.applied_session(g, client) {
                Ok(Some((_, Some((last, out))))) if last == seq => Answer::Done(out),
                Ok(Some((_, Some((last, _))))) if last > seq => continue,
                Ok(Some(_)) => Answer::Elsewhere(None),
                Ok(None) | Err(_) => continue,
            };
            if let Some((_, w)) = self.lanes.lanes[lane].1.take() {
                let _ = w.reply.send(answer);
            }
        }
    }

    fn answer(&mut self, client: u64, seq: u64, a: Answer) {
        let Some(lane) = self.lanes.lane_of(client) else {
            return;
        };
        let (last, out) = &mut self.lanes.lanes[lane];
        if *last == seq
            && let Some((_, w)) = out.take()
        {
            let _ = w.reply.send(a);
        }
    }

    fn publish(&mut self) {
        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.cluster = self.node.cluster();
        s.directory = self.node.directory().cloned();
        s.groups = self.node.rafts().map(|(g, r)| (g, r.role())).collect();
        s.driver = self.node.driver().is_some();
        s.driver_hint = self.node.driver_hint();
        s.silent = self.node.silent();
        s.led = self
            .node
            .rafts()
            .filter_map(|(g, r)| {
                let app = self.node.apps.get(&g).filter(|a| a.ready)?;
                Some((app.range().desc.clone(), r.leader()))
            })
            .collect();
        s.over = self
            .node
            .apps
            .iter()
            .filter(|(_, a)| a.ready)
            .map(|(&g, a)| (g, a.range().over.0))
            .collect();
        s.left = self.node.left();
        s.level = self.node.cluster_level();
        s.mixed = self.node.mixed();
        s.source = self.node.source();
    }
}

/// A host's clock: when its timers tick next, and how far its leases'
/// clocks counted.
#[derive(Debug, Clone, Copy)]
struct Clock {
    tick: Duration,
    /// When the timers' next tick is due.
    next_tick: Instant,
    /// The time the leases' clocks counted up to: a tick each, run or
    /// moved by.
    lease_at: Instant,
}

impl Clock {
    fn new(tick: Duration, now: Instant) -> Self {
        Self {
            tick,
            next_tick: now + tick,
            lease_at: now,
        }
    }

    /// At `now`, whether a tick is due — far behind, a pause, one tick,
    /// not a burst of timers — and the ticks of real time the leases'
    /// clocks must be moved by first (a lease must not outlive the time
    /// that passed: a leader paused through another's election would
    /// serve reads from what it held, gh #47), the tick's own aside.
    fn due(&mut self, now: Instant) -> Option<u64> {
        if now < self.next_tick {
            return None;
        }
        let tick = self.tick;
        self.next_tick = if now - self.next_tick >= tick {
            now + tick
        } else {
            self.next_tick + tick
        };
        let missed =
            whole_ticks(now.saturating_duration_since(self.lease_at), tick).saturating_sub(1);
        self.lease_at += tick * u32::try_from(missed + 1).unwrap_or(u32::MAX);
        Some(missed)
    }

    /// At `now`, the whole ticks of real time the leases' clocks did not
    /// count, taken as counted: a batch of input (up to [`BATCH`] frames
    /// and calls — a snapshot installed among them) or a round's log
    /// write may outlast a lease's margin over an election (30 ms of
    /// 100), and a lease read served then from the ticks of its start
    /// would be served past the lease.  The timers' ticks are left to
    /// [`due`](Self::due): taken here, a node busy without a pause never
    /// ticked — no heartbeat, no driver's turn (gh #51: followers stood
    /// for election every second, a decommission never ended).
    fn lease(&mut self, now: Instant) -> u64 {
        let behind = whole_ticks(now.saturating_duration_since(self.lease_at), self.tick);
        self.lease_at += self.tick * u32::try_from(behind).unwrap_or(u32::MAX);
        behind
    }
}

/// The whole ticks of `tick` in `d`.
fn whole_ticks(d: Duration, tick: Duration) -> u64 {
    u64::try_from(d.as_nanos() / tick.as_nanos().max(1)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The leases' clock moved before each batch takes no tick from the
    /// timers (gh #51): batches crossing every tick's time, the timers
    /// tick each, and the leases' clocks count the time that passed
    /// once — neither behind it nor more than a tick ahead.
    #[test]
    fn the_leases_clock_takes_no_tick_from_the_timers() {
        let tick = Duration::from_millis(10);
        let t0 = Instant::now();
        let mut c = Clock::new(tick, t0);
        let (mut ticks, mut counted) = (0u64, 0u64);
        for i in 1..=100u32 {
            // A batch begun just past the tick's time: the leases first.
            counted += c.lease(t0 + tick * i + Duration::from_millis(1));
            // Back at the loop's top, later in the same tick.
            if let Some(missed) = c.due(t0 + tick * i + Duration::from_millis(3)) {
                ticks += 1;
                counted += missed + 1;
            }
            assert!(counted <= u64::from(i) + 1, "{counted} counted by tick {i}");
            assert!(counted >= u64::from(i), "{counted} counted by tick {i}");
        }
        assert_eq!(ticks, 100);
    }

    /// A pause: one tick of the timers, the leases' clocks moved by all.
    #[test]
    fn a_pause_is_one_tick_and_counted_whole() {
        let tick = Duration::from_millis(10);
        let t0 = Instant::now();
        let mut c = Clock::new(tick, t0);
        let missed = c.due(t0 + Duration::from_millis(505)).expect("due");
        assert_eq!(missed + 1, 50);
        assert_eq!(c.due(t0 + Duration::from_millis(507)), None);
        assert_eq!(c.lease(t0 + Duration::from_millis(507)), 0);
        assert_eq!(c.due(t0 + Duration::from_millis(516)), Some(0));
    }
}
