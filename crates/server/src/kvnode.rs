// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A server as a node of a cluster's ranges (PLAN.md §M20 C4b): its
//! ranges' Raft log and store under a directory of its own, a
//! [`Host`] driving them, Raft's frames to the other nodes over `ncp`
//! (a superuser's login, as §M17.5's members have), and the replicated
//! key-value store's calls served — run here when this node leads the
//! key's range, else forwarded to the node that may.
//!
//! The node's directory holds `node` (its id, in decimal), `raft` (the
//! log) and `store` (the ranges' keys).  `nucleus cluster init` makes
//! one a new cluster's first node ([`init`]); a server started with
//! `--join` makes itself an id and joins.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Options};
use nucleus_platform::SyncPolicy;
use nucleus_platform::real::RealFs;
use nucleus_raft::NodeId;
use nucleus_raft::driver::{Request, Timing};
use nucleus_raft::host::{self, Answer, Host, HostConfig, Outbox};
use nucleus_raft::kv::Op;
use nucleus_raft::mvcc::TxnOp;
use nucleus_wire::kv::{Op as WireOp, Reply};

/// The file holding the node's id.
pub const NODE_FILE: &str = "node";

/// Where a node keeps the other nodes' addresses, as its directory last
/// named them: asked, besides `--join`'s, when it knows no driver — after
/// a restart its directory is gone, and the nodes it joined by may be too
/// (CockroachDB keeps its gossip's addresses so).
pub const PEERS_FILE: &str = "peers";

/// The most times a call is forwarded from server to server.
pub const MAX_HOPS: u8 = 3;

/// A frame this large or larger goes on a peer's second connection (a
/// snapshot: so it does not hold back heartbeats — CockroachDB and TiKV
/// keep them apart too).
const BULK: usize = 256 << 10;

/// Frames waiting for a peer, at most — small ones, and large (more are
/// dropped: Raft sends again what is lost).
const QUEUED: (usize, usize) = (4096, 4);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How a node runs.
#[derive(Clone, Debug)]
pub struct KvConfig {
    /// Its directory.
    pub dir: PathBuf,
    /// Where other nodes and clients reach it: `host:port`.
    pub address: String,
    /// Its locality: `region=…,zone=…`.
    pub locality: String,
    /// Nodes to ask while no driver is known (`--join`).
    pub join: Vec<String>,
    /// The login on other nodes (its host and port set for each).
    pub peer: nucleus_client::Config,
    /// A tick of its clock.
    pub tick: Duration,
    /// Its heartbeat to the driver, every this many ticks.
    pub heartbeat_ticks: u64,
    /// The driver's timing, in ticks (when it runs here).
    pub timing: Timing,
    /// It holds the cluster's level (`--upgrade hold`, PLAN.md §M29 U5):
    /// no level above what the cluster is at is finalized while it is a
    /// node.
    pub hold: bool,
    /// The build it says it is, if not this one's: a release and the
    /// newest level it reads — for tests of clusters whose nodes run
    /// different releases (PLAN.md §M29 U5, U6), a release before the
    /// first played so.
    pub played: Option<(u64, u32)>,
    /// How long the versions of a key written over are kept (gh #61):
    /// how long a transaction may run, and how far back `AS OF` reads.
    /// Every node's the same: a range's leader collects it by its own.
    pub history: Duration,
}

/// How long a node keeps versions written over, unless told
/// ([`KvConfig::history`]; CockroachDB's 4 hours).
pub const HISTORY: Duration = Duration::from_secs(4 * 3600);

impl KvConfig {
    /// A node unheard for `d` taken for dead (its replicas replaced);
    /// suspect (never given a replica) after 5 s, or `d` if shorter.
    pub fn set_dead_after(&mut self, d: Duration) {
        let tick = self.tick.as_millis().max(1);
        self.timing.dead_after = ((d.as_millis() / tick) as u64).max(1);
        self.timing.suspect_after = ((5_000 / tick) as u64).min(self.timing.dead_after);
    }

    /// Defaults: 10 ms ticks, a heartbeat a half second, a node suspect
    /// after 5 s unheard and dead after 5 minutes (CockroachDB's).
    pub fn new(dir: PathBuf, address: String, peer: nucleus_client::Config) -> Self {
        Self {
            dir,
            address,
            locality: String::new(),
            join: Vec::new(),
            peer,
            tick: Duration::from_millis(10),
            heartbeat_ticks: 50,
            timing: Timing {
                suspect_after: 500,
                dead_after: 30_000,
                retry: 300,
            },
            hold: false,
            played: None,
            history: HISTORY,
        }
    }
}

fn read_id(dir: &Path) -> io::Result<Option<NodeId>> {
    match std::fs::read_to_string(dir.join(NODE_FILE)) {
        Ok(s) => s
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| io::Error::other(format!("{}: not a node id", NODE_FILE))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_id(dir: &Path, id: NodeId) -> io::Result<()> {
    write_file(dir, NODE_FILE, &format!("{id}\n"))
}

/// `name` in `dir` replaced by `text` whole, durably.
fn write_file(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.new"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        io::Write::write_all(&mut f, text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(name))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// A new node id: random (FoundationDB's UIDs), never 0, its top bit
/// clear.
fn new_id() -> io::Result<NodeId> {
    let p = nucleus_platform::real::RealPlatform::new()?;
    loop {
        let id = nucleus_platform::Platform::rng(&p).next_u64() >> 1;
        if id != 0 {
            return Ok(id);
        }
    }
}

/// The node in `dir`, and its store (for [`crate::collect`]).
fn open(
    dir: &Path,
    setup: &nucleus_raft::node::Setup,
) -> io::Result<(nucleus_raft::node::Node, Database)> {
    // Checkpointed every 64 MiB of log, not 1 GiB as a database is: a
    // node's restart replays its store's log, and a replica back soon is
    // what the cluster needs (§M23 B5: a node killed after 340 MiB of
    // small writes took 2 GiB to replay them — recovery gathers the
    // writes, up to an eighth of the machine's memory — and its data file
    // grew to 400 MiB, the old versions the commits had collected
    // written again).  The ranges' Raft log is a log of its own.
    let opts = Options {
        checkpoint_wal_bytes: 64 << 20,
        ..Options::default()
    };
    let db = Database::open(dir.join("store"), opts)
        .map_err(|e| io::Error::other(format!("the ranges' store: {e}")))?;
    let fs = Arc::new(RealFs::new(SyncPolicy::default()));
    std::fs::create_dir_all(dir.join("raft"))?;
    let node = host::open_node(fs, &dir.join("raft"), db.clone(), setup)
        .map_err(|e| io::Error::other(format!("the ranges' log: {e:?}")))?;
    Ok((node, db))
}

/// Where a cluster's transactions' timestamps come from, as `cluster init
/// --timestamps` gives it (PLAN.md §M21 T1, D29): `oracle` (the driver's,
/// the default) or `hlc` (hybrid clocks), `hlc:<ms>` with a bound on
/// clock offset other than 500 ms.
pub fn timestamps_source(s: &str) -> Result<nucleus_raft::time::Source, String> {
    use nucleus_raft::time::Source;
    match s.split_once(':') {
        None if s == "oracle" => Ok(Source::Oracle),
        None if s == "hlc" => Ok(Source::Hlc {
            max_offset: Source::DEFAULT_MAX_OFFSET,
        }),
        Some(("hlc", ms)) => ms
            .parse::<u64>()
            .ok()
            .filter(|ms| (1..=60_000).contains(ms))
            .map(|ms| Source::Hlc {
                max_offset: ms * 1_000,
            })
            .ok_or(format!("--timestamps {s}: hlc:<ms>, 1 to 60000 ms")),
        _ => Err(format!("--timestamps {s}: oracle, hlc or hlc:<ms>")),
    }
}

/// Directory `dir` made a new cluster's first node, at `address`: the
/// system range and one range of every key, it their voter, `replicas`
/// voters wanted for each (it takes more as nodes join), its
/// transactions' timestamps from `source`.  Its id.
pub fn init(
    dir: &Path,
    address: &str,
    locality: &str,
    replicas: u8,
    source: nucleus_raft::time::Source,
) -> io::Result<NodeId> {
    if read_id(dir)?.is_some() {
        return Err(io::Error::other(format!(
            "{} is a node already",
            dir.display()
        )));
    }
    let id = new_id()?;
    let setup = host::first_node(
        id,
        address.as_bytes(),
        locality.as_bytes(),
        replicas,
        source,
    );
    let (mut node, _) = open(dir, &setup)?;
    // Its first ranges written through.
    while let Some(round) = node
        .persist()
        .map_err(|e| io::Error::other(format!("{e:?}")))?
    {
        node.take(&round)
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
    }
    drop(node);
    write_id(dir, id)?;
    Ok(id)
}

/// The addresses kept in `dir`'s [`PEERS_FILE`] (none if it is not
/// there).
fn read_peers(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(PEERS_FILE))
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The other nodes' addresses written to [`PEERS_FILE`] whenever the
/// directory names others, while the node runs.
/// Nodes silent past [`PROBE_AFTER`] ticks, pinged (gh #49): one that does
/// not answer in [`PROBE_WAIT`] — paused, hung, cut off, gone — is taken
/// for gone as a process, its followers standing after an election
/// timeout instead of its patience.  A node merely slow — its Raft loop
/// held by a sync, as on a disk whose syncs stall (gh #51) — answers a ping
/// from its connection's thread, and keeps its patience; so does one slow
/// to reach, within the wait.
fn probe_silent(node: &std::sync::Weak<KvNode>) {
    loop {
        let Some(n) = node.upgrade() else { return };
        let tick = n.tick;
        for (m, ticks) in n.host.silent() {
            if ticks >= PROBE_AFTER && !n.answers_within(m, PROBE_WAIT) {
                n.host.gone(m);
            }
        }
        drop(n);
        std::thread::sleep(tick * 5);
    }
}

/// Ticks a node is unheard before it is pinged (an election timeout: a
/// node hears each peer every tick).
const PROBE_AFTER: u64 = 10;

/// How long [`probe_silent`] waits for a ping's answer: long enough for a
/// node slow to reach — a connection and its handshake, each round trip
/// slowed — to answer (Jepsen's 200 ms each way: 200 ms of waiting took
/// such nodes for gone, and their pauses grew), short against the
/// patience of up to 3 s it cuts.
const PROBE_WAIT: Duration = Duration::from_secs(1);

fn keep_peers(node: &std::sync::Weak<KvNode>, dir: &Path) {
    let mut kept = read_peers(dir);
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(node) = node.upgrade() else { return };
        let s = node.status();
        drop(node);
        let Some(d) = s.directory else { continue };
        let mut peers: Vec<String> = d
            .nodes
            .iter()
            .filter(|(n, r)| *n != s.node && r.state != nucleus_raft::driver::NodeState::Gone)
            .map(|(_, r)| String::from_utf8_lossy(&r.address).into_owned())
            .filter(|a| !a.is_empty())
            .collect();
        peers.sort();
        if !peers.is_empty() && peers != kept {
            let mut text = peers.join("\n");
            text.push('\n');
            if write_file(dir, PEERS_FILE, &text).is_ok() {
                kept = peers;
            }
        }
    }
}

/// Whether clients may use `key`: the keys from `01` (those below are
/// the cluster's own: its system range).
pub fn client_key(key: &[u8]) -> bool {
    key.first().is_some_and(|&b| b >= 0x01)
}

/// A server's node of the cluster's ranges.
pub struct KvNode {
    host: Host,
    id: NodeId,
    peer: nucleus_client::Config,
    /// Connections for calls forwarded, by address: at most [`LIVE`]
    /// each, a call waiting for one free past that.
    pool: Mutex<BTreeMap<String, Peer>>,
    /// A connection given back or closed.
    freed: Condvar,
    /// Addresses a forward could not connect to lately, and when: not
    /// tried again for [`UNREACHED_FOR`] (a node just killed stays the
    /// leader its peers know until they elect another).
    unreached: Mutex<BTreeMap<String, Instant>>,
    /// Each node's answer to [`KvNode::answers`] lately, and when.
    answered: Mutex<BTreeMap<NodeId, (Instant, bool)>>,
    call_timeout: Duration,
    /// A tick of its clock.
    tick: Duration,
    /// Its collector's end ([`crate::collect`]), and its thread.
    stop: crate::Stop,
    collector: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for KvNode {
    fn drop(&mut self) {
        self.stop_collector();
    }
}

impl std::fmt::Debug for KvNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvNode").field("id", &self.id).finish()
    }
}

impl KvNode {
    /// The node in `config.dir` started: one made by [`init`], one that
    /// ran before, or — with `config.join` — a new one, joining.
    pub fn start(config: KvConfig) -> io::Result<Arc<Self>> {
        let id = match read_id(&config.dir)? {
            Some(id) => id,
            None if !config.join.is_empty() => {
                let id = new_id()?;
                write_id(&config.dir, id)?;
                id
            }
            None => {
                return Err(io::Error::other(format!(
                    "{} is no node: run `nucleus cluster init`, or start with --join",
                    config.dir.display()
                )));
            }
        };
        let mut setup =
            host::joining_node(id, config.address.as_bytes(), config.locality.as_bytes());
        setup.timing = config.timing;
        setup.build.hold = config.hold;
        if let Some((release, reads)) = config.played {
            (setup.build.release, setup.build.reads) = (release, reads);
        }
        let (node, db) = open(&config.dir, &setup)?;
        let call_timeout = Duration::from_secs(5);
        let mut join = config.join.clone();
        for a in read_peers(&config.dir) {
            if a != config.address && !join.contains(&a) {
                join.push(a);
            }
        }
        let host = Host::start(
            node,
            Peers::new(config.peer.clone()),
            HostConfig {
                tick: config.tick,
                heartbeat_ticks: config.heartbeat_ticks,
                join: join.iter().map(|a| a.as_bytes().to_vec()).collect(),
                call_timeout,
            },
        );
        let node = Arc::new(Self {
            host,
            id,
            peer: config.peer,
            pool: Mutex::new(BTreeMap::new()),
            freed: Condvar::new(),
            unreached: Mutex::new(BTreeMap::new()),
            answered: Mutex::new(BTreeMap::new()),
            call_timeout,
            tick: config.tick,
            stop: crate::Stop::new(),
            collector: Mutex::new(None),
        });
        let weak = Arc::downgrade(&node);
        let dir = config.dir.clone();
        std::thread::Builder::new()
            .name("nucleus-peers".into())
            .spawn(move || keep_peers(&weak, &dir))?;
        let weak = Arc::downgrade(&node);
        std::thread::Builder::new()
            .name("nucleus-probe".into())
            .spawn(move || probe_silent(&weak))?;
        let weak = Arc::downgrade(&node);
        let stop = node.stop.clone();
        let collector = std::thread::Builder::new()
            .name("nucleus-collect".into())
            .spawn(move || crate::collect::run(&weak, db, config.history, &stop))?;
        *lock(&node.collector) = Some(collector);
        Ok(node)
    }

    /// Its id.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// A frame of Raft's from another node.
    pub fn deliver(&self, frame: Vec<u8>) {
        self.host.deliver(frame);
    }

    /// What it is now.
    pub fn status(&self) -> host::Status {
        self.host.status()
    }

    /// Its ranges' leaderships handed to other nodes, for a stop (PLAN.md
    /// §M29 U5): within `within` at most.  How many it still leads.
    pub fn leave(&self, within: Duration) -> usize {
        self.host.leave(within)
    }

    /// Stopped: it runs Raft no more and its calls fail, while those who
    /// hold it (its front ends' threads) may still ask it.  For a process
    /// that runs nodes and goes on without them (tests).
    pub fn stop(&self) {
        self.stop.stop();
        self.host.stop_shared();
        self.stop_collector();
        // Its free connections to the others closed: each is a thread there.
        for peer in lock(&self.pool).values_mut() {
            peer.live = peer.live.saturating_sub(peer.idle.len());
            peer.idle.clear();
        }
    }

    /// Its collector's end waited for: it holds the node's store open.
    fn stop_collector(&self) {
        self.stop.stop();
        // (Dropped by the collector itself, the last to hold it.)
        if let Some(c) = lock(&self.collector).take()
            && c.thread().id() != std::thread::current().id()
        {
            let _ = c.join();
        }
    }

    /// Command `op` run by this node, if it leads its key's range.
    pub(crate) fn call_here(&self, op: Op) -> Answer {
        self.host.call(op)
    }

    /// A request to the driver, if it runs here: whether it was taken and
    /// written ([`Host::ask`](nucleus_raft::host::Host::ask)).
    pub fn ask(&self, r: Request) -> bool {
        self.host.ask(r)
    }

    /// Where the range holding `key` ends, as this node's directory says
    /// (`None`: the last range, or not known yet).
    pub fn range_end(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.host.range_end(key)
    }

    /// `count` timestamps from the cluster's source: the first (`None`:
    /// none in time).
    pub fn timestamps(&self, count: u32) -> Option<nucleus_raft::time::Hybrid> {
        self.host.timestamps(count)
    }

    /// Where the cluster's timestamps come from, once known.
    pub fn source(&self) -> Option<nucleus_raft::time::Source> {
        self.host.source()
    }

    /// Whether node `n` answers (gh #41): asked at most every
    /// [`ANSWERS_FOR`], its answer waited for [`PING_WAIT`] — killed,
    /// paused, cut off, it does not.  Not a node it knows the address of:
    /// taken to.
    pub fn answers(&self, n: NodeId) -> bool {
        self.answers_within(n, PING_WAIT)
    }

    /// Whether node `n` answers a ping within `wait` (as
    /// [`KvNode::answers`]).
    fn answers_within(&self, n: NodeId, wait: Duration) -> bool {
        if n == self.id {
            return true;
        }
        if let Some(&(at, yes)) = lock(&self.answered).get(&n)
            && at.elapsed() < ANSWERS_FOR
        {
            return yes;
        }
        let Some(address) = self.host.address_of(n) else {
            return true;
        };
        let address = String::from_utf8_lossy(&address).into_owned();
        let until = Instant::now() + wait;
        let waiting = || Instant::now() < until;
        let yes = self
            .forward(&address, &WireOp::Ping, 0, until, Some(&waiting))
            .is_ok();
        lock(&self.answered).insert(n, (Instant::now(), yes));
        yes
    }

    /// A key-value call served: run here if this node leads the key's
    /// range, else forwarded (`hops` taken so far) where it is led —
    /// asked again while no leader is known, for a while.
    pub fn call(&self, op: &WireOp, hops: u8) -> Reply {
        // A scan's fragment (§M22 Q1): run on its rows where the range
        // answers, before they are sent.
        let mut fragment = None;
        let raft = match op.clone() {
            WireOp::Get { key } => Op::Get { key },
            WireOp::Put { key, value } => Op::Put { key, value },
            WireOp::Delete { key } => Op::Delete { key },
            WireOp::Cas { key, from, to } => Op::Cas { key, from, to },
            WireOp::Txn { op } => match TxnOp::from_bytes(&op) {
                // (A leader's own, never another's to ask.)
                Some(TxnOp::Collect { .. }) | None => return Reply::Unavailable,
                Some(op) => Op::Txn(op),
            },
            WireOp::TxnWhere { op, fragment: f } => match TxnOp::from_bytes(&op) {
                Some(op @ TxnOp::Scan { .. }) => {
                    fragment = Some(f);
                    Op::Txn(op)
                }
                _ => return Reply::Unavailable,
            },
            WireOp::Ping => return Reply::Done(None),
        };
        // A transaction's command over a span: told so when the span is
        // no longer one range's here (the coordinator cuts it again).
        let span_end = match &raft {
            Op::Txn(t) => t.end(),
            _ => None,
        };
        let until = Instant::now() + 2 * self.call_timeout;
        let mut wait = Duration::from_millis(10);
        // A forward given up on a node fallen silent (gh #41): asked of
        // it again only on the same terms.
        let mut gave_up: Option<NodeId> = None;
        let again = raft.repeatable();
        loop {
            match self.host.call(raft.clone()) {
                Answer::Done(out) => {
                    return Reply::Done(match (&fragment, out) {
                        (Some(f), Some(out)) if nucleus_sql::fragment::aggregates(f) => {
                            Some(aggregated(f, out))
                        }
                        (Some(f), Some(out)) => Some(narrowed(f, out)),
                        (_, out) => out,
                    });
                }
                // (One that may run twice: asked again — its member here
                // no longer leads, gh #41.)
                Answer::Unknown if !again => return Reply::Unknown,
                Answer::Unknown => {}
                Answer::Stopped => return Reply::Unavailable,
                Answer::Elsewhere(Some((n, address)))
                    if n != self.id && !address.is_empty() && hops < MAX_HOPS =>
                {
                    let address = String::from_utf8_lossy(&address).into_owned();
                    // A call that may run twice is given up while it waits
                    // if the range's leader, as this node knows it, is
                    // another now (`n` cut off from what comes in: heard,
                    // but its answer never comes), or if `n` falls silent
                    // (a peer heard of late: alive when asked; or one given
                    // up on already).
                    let heard = |t: Option<u64>| t.is_some_and(|t| t < SILENT_TICKS);
                    let watch_silence = heard(self.host.silent_ticks(n)) || gave_up == Some(n);
                    let key = raft.keys().first().map(|k| k.to_vec()).unwrap_or_default();
                    let keep = || {
                        (!watch_silence
                            || self.host.silent_ticks(n).is_none_or(|t| t < SILENT_TICKS))
                            && self.host.leader_of(&key).is_none_or(|l| l == n)
                    };
                    let wait: Option<&dyn Fn() -> bool> = again.then_some(&keep as _);
                    // A node this one has not heard for a while (paused,
                    // cut off, gone) is not sent to — nothing sent, any
                    // call may be asked again — the range's leader looked
                    // for again in a moment (gh #41: a connection opened
                    // to a paused node waited out its pause in the
                    // handshake).
                    let fw = if self.host.silent_ticks(n).is_some_and(|t| t >= SILENT_TICKS) {
                        Err(Sent::GaveUp)
                    } else {
                        self.forward(&address, op, hops + 1, until, wait)
                    };
                    match fw {
                        Ok(Reply::Unavailable) | Err(Sent::No) => {}
                        // (One that may run twice: asked again.)
                        Ok(Reply::Unknown) | Err(Sent::Maybe) if again => {}
                        Err(Sent::GaveUp) => gave_up = Some(n),
                        Ok(r) => return r,
                        // Sent, its answer lost: it may have run.
                        Err(Sent::Maybe) => return Reply::Unknown,
                    }
                }
                // Forwarded as far as it may go and led elsewhere still:
                // given back at once, the first node routing it again as
                // it then knows (gh #41: held here, its caller waited up
                // to 10 s on a leader this node knew of late).
                Answer::Elsewhere(Some(_)) if hops >= MAX_HOPS => return Reply::Unavailable,
                Answer::Elsewhere(_) => {
                    if let (Some(end), Op::Txn(t)) = (span_end, &raft)
                        && !fits(self.host.range_end(t.key()).as_deref(), end)
                    {
                        return Reply::Moved;
                    }
                }
            }
            if Instant::now() + wait > until {
                return Reply::Unavailable;
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(200));
        }
    }

    /// `op`, a read at a past timestamp (PLAN.md §M25 G4), asked of the
    /// nearest member of its key's range first: this node's own if it
    /// holds one (its host answers below the range's closed floor, else
    /// sends it on), else the voter sharing most of this node's locality
    /// ([`Host::nearest_of`]) — which answers it, or sends it on to the
    /// leader; failing that, as [`call`](Self::call).
    pub fn call_near(&self, op: &WireOp) -> Reply {
        let key = match op {
            WireOp::Txn { op } | WireOp::TxnWhere { op, .. } => {
                TxnOp::from_bytes(op).map(|t| t.key().to_vec())
            }
            _ => None,
        };
        if let Some(key) = key
            && let Some((_, address)) = self.host.nearest_of(&key)
        {
            let address = String::from_utf8_lossy(&address).into_owned();
            let until = Instant::now() + 2 * self.call_timeout;
            if let Ok(r @ Reply::Done(_)) = self.forward(&address, op, 1, until, None) {
                return r;
            }
        }
        self.call(op, 0)
    }

    /// `op` asked of the node at `address`.
    /// A connection to it is a free one kept, else a new one while fewer
    /// than [`LIVE`] are open, else the first given back — waited for up to
    /// `until` — so a statement's many calls neither open a connection
    /// each (sockets, a thread at the other node, ports left in TIME_WAIT
    /// on close: CI's runners failed so) nor fail for want of one.
    fn forward(
        &self,
        address: &str,
        op: &WireOp,
        hops: u8,
        until: Instant,
        wait: Option<&dyn Fn() -> bool>,
    ) -> Result<Reply, Sent> {
        let pooled = {
            let mut pool = lock(&self.pool);
            loop {
                let peer = pool.entry(address.to_string()).or_default();
                if let Some(c) = peer.idle.pop() {
                    break Some(c);
                }
                // A ping past the limit too: its connections all taken by
                // calls waiting on a node whose Raft is held (a slow sync)
                // must not make it look gone (gh #49).
                if peer.live < LIVE || matches!(op, WireOp::Ping) {
                    peer.live += 1;
                    break None;
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Sent::No);
                }
                pool = match self.freed.wait_timeout(pool, left) {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                };
            }
        };
        // A connection closed: another may be opened in its place.
        let closed = || {
            let mut pool = lock(&self.pool);
            if let Some(peer) = pool.get_mut(address) {
                peer.live = peer.live.saturating_sub(1);
            }
            self.freed.notify_one();
        };
        let mut client = match pooled {
            Some(c) => c,
            None => {
                if lock(&self.unreached)
                    .get(address)
                    .is_some_and(|at| at.elapsed() < UNREACHED_FOR)
                {
                    closed();
                    return Err(Sent::No);
                }
                let Some((host, port)) = split_address(address) else {
                    closed();
                    return Err(Sent::No);
                };
                let config = nucleus_client::Config {
                    host,
                    port,
                    client_name: "nucleus node".into(),
                    // A node's peers answer at once or are gone (a port
                    // with no listener takes about 2 s to refuse on
                    // Windows: found by CI, a writer paused 5 s).
                    connect_timeout: FORWARD_CONNECT,
                    read_timeout: Some(4 * self.call_timeout),
                    // (A peer paused holds the handshake: gh #41.)
                    hello_timeout: Some(FORWARD_CONNECT),
                    ..self.peer.clone()
                };
                match nucleus_client::Client::connect(config) {
                    Ok(c) => {
                        lock(&self.unreached).remove(address);
                        c
                    }
                    Err(_) => {
                        lock(&self.unreached).insert(address.to_string(), Instant::now());
                        closed();
                        return Err(Sent::No);
                    }
                }
            }
        };
        let answer = match wait {
            Some(wait) => client.kv_while(op, hops, SILENT_POLL, wait),
            None => client.kv(op, hops),
        };
        match answer {
            Ok(r) => {
                // Kept for the next forward (looked at with the pool held,
                // so that `stop` leaves none).
                let mut pool = lock(&self.pool);
                let peer = pool.entry(address.to_string()).or_default();
                if self.stop.stopped() {
                    peer.live = peer.live.saturating_sub(1);
                } else {
                    peer.idle.push(client);
                }
                drop(pool);
                self.freed.notify_one();
                Ok(r)
            }
            // Given up waiting (its node fell silent): tried again (it may
            // run twice — `wait` is only for calls that may).
            Err(nucleus_client::Error::Io(e))
                if wait.is_some() && e.kind() == std::io::ErrorKind::TimedOut =>
            {
                closed();
                Err(Sent::GaveUp)
            }
            // (A Get run twice is harmless: tried again.)
            Err(_) if matches!(op, WireOp::Get { .. }) => {
                closed();
                Err(Sent::No)
            }
            Err(_) => {
                closed();
                Err(Sent::Maybe)
            }
        }
    }
}

/// The connections a node keeps open to each other node for forwards,
/// at most: each is a thread at the other node.
const LIVE: usize = 16;

/// A node's connections to another, for forwards.
#[derive(Default)]
struct Peer {
    /// Open and free.
    idle: Vec<nucleus_client::Client>,
    /// Open: free or in use.
    live: usize,
}

/// How long a forward waits to connect to another node.
const FORWARD_CONNECT: Duration = Duration::from_secs(1);

/// How long an address a forward could not connect to is not tried again.
const UNREACHED_FOR: Duration = Duration::from_millis(500);

/// About the most bytes an answer narrowed by a fragment carries: cut
/// there, the scan goes on after its last row.
const NARROWED_BYTES: usize = 1 << 20;

/// A scan's answer `out` with `fragment` run on its rows (§M22 Q1): the
/// rows the fragment keeps, as it gives them — the layer above's keys
/// under the cluster's prefix byte, which the fragment never sees — up to
/// about [`NARROWED_BYTES`], the scan to go on after the last row given.
fn narrowed(fragment: &[u8], out: Vec<u8>) -> Vec<u8> {
    use nucleus_raft::mvcc::{Scan, TxnOut};
    match TxnOut::decode(&out) {
        Some(TxnOut::Scanned(Scan::Rows(rows, mut resume))) => {
            let mut rows = nucleus_sql::fragment::run(fragment, rows);
            let mut bytes = 0;
            if let Some(cut) = rows.iter().position(|(k, v)| {
                bytes += k.len() + v.len();
                bytes > NARROWED_BYTES
            }) && cut + 1 < rows.len()
            {
                rows.truncate(cut + 1);
                resume = rows.last().map(|(k, _)| nucleus_raft::mvcc::successor(k));
            }
            TxnOut::Scanned(Scan::Rows(rows, resume)).encode()
        }
        _ => out,
    }
}

/// A scan's answer `out` aggregated by `fragment` (§M22 Q2): the page's
/// groups, the scan going on after the last row they hold.
fn aggregated(fragment: &[u8], out: Vec<u8>) -> Vec<u8> {
    use nucleus_raft::mvcc::{Scan, TxnOut};
    match TxnOut::decode(&out) {
        Some(TxnOut::Scanned(Scan::Rows(rows, mut resume))) => {
            let (groups, held) = nucleus_sql::fragment::aggregate_page(fragment, &rows);
            if held < rows.len() {
                resume = held
                    .checked_sub(1)
                    .map(|i| nucleus_raft::mvcc::successor(&rows[i].0))
                    .or_else(|| rows.first().map(|(k, _)| k.clone()));
            }
            TxnOut::Scanned(Scan::Rows(groups, resume)).encode()
        }
        _ => out,
    }
}

/// Whether a span ending at `end` (`None`: the last key) fits a range
/// ending at `range` (`None`: the last).
fn fits(range: Option<&[u8]>, end: Option<&[u8]>) -> bool {
    match (range, end) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(r), Some(e)) => e <= r,
    }
}

/// This server's node, for `nc_catalog.nodes`, `nc_catalog.cluster_ranges` and
/// `nc_decommission()`.
static PUBLISHED: Mutex<Option<Arc<KvNode>>> = Mutex::new(None);

/// Makes this server's node seen in the catalogs.
pub fn publish(node: Option<Arc<KvNode>>) {
    nucleus_sql::sessions::set_node(node.as_ref().map(|n| n.id()));
    *lock(&PUBLISHED) = node;
}

/// This server's node, if published.
pub fn published() -> Option<Arc<KvNode>> {
    lock(&PUBLISHED).clone()
}

fn bigint(n: u64) -> nucleus_sql::Value {
    nucleus_sql::Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn text(b: &[u8]) -> nucleus_sql::Value {
    nucleus_sql::Value::Text(String::from_utf8_lossy(b).into_owned())
}

/// `nc_catalog.nodes`: the cluster's nodes of ranges, as this server's
/// node was last told (empty if it runs none) — each one's address,
/// locality and state, the voters it holds, whether it runs the driver,
/// how long since this node last heard from it, its release and the
/// newest level it reads, and the cluster's level (§M29 U5).
#[derive(Debug)]
pub struct NodesView;

impl nucleus_sql::ext::CatalogView for NodesView {
    fn schema(&self) -> &str {
        "nc_catalog"
    }

    fn name(&self) -> &str {
        "nodes"
    }

    fn columns(&self) -> Vec<(String, nucleus_sql::DataType)> {
        use nucleus_sql::DataType as T;
        [
            ("node_id", T::BigInt),
            ("address", T::Text),
            ("locality", T::Text),
            ("state", T::Text),
            ("self", T::Bool),
            ("driver", T::Bool),
            ("voters", T::BigInt),
            ("leaders", T::BigInt),
            ("silent_ms", T::BigInt),
            ("release", T::Text),
            ("reads_level", T::BigInt),
            ("cluster_level", T::BigInt),
            ("follower_reads", T::BigInt),
        ]
        .into_iter()
        .map(|(n, t)| (n.to_string(), t))
        .collect()
    }

    fn rows(
        &self,
        _cx: &nucleus_sql::ext::CallContext<'_>,
    ) -> nucleus_sql::Result<Vec<nucleus_sql::Row>> {
        use nucleus_raft::driver::NodeState;
        use nucleus_sql::Value as V;
        let Some(k) = published() else {
            return Ok(Vec::new());
        };
        let s = k.status();
        let Some(d) = &s.directory else {
            return Ok(Vec::new());
        };
        let driver = if s.driver {
            Some(s.node)
        } else {
            s.driver_hint
        };
        let tick = k.tick.as_millis() as u64;
        Ok(d.nodes
            .iter()
            .map(|&(n, ref r)| {
                let voters = d.ranges.iter().filter(|g| g.voters.contains(&n)).count();
                let leaders = d.ranges.iter().filter(|g| g.leader == Some(n)).count();
                let silent = s.silent.iter().find(|&&(m, _)| m == n);
                vec![
                    bigint(n),
                    text(&r.address),
                    text(&r.locality),
                    V::Text(
                        match r.state {
                            // (Told it is gone, its directory stale.)
                            _ if n == s.node && s.left => "gone",
                            NodeState::Active => "active",
                            NodeState::Decommissioning => "decommissioning",
                            NodeState::Gone => "gone",
                        }
                        .into(),
                    ),
                    V::Bool(n == s.node),
                    V::Bool(driver == Some(n)),
                    bigint(voters as u64),
                    bigint(leaders as u64),
                    if n == s.node {
                        bigint(0)
                    } else {
                        silent.map_or(V::Null, |&(_, t)| bigint(t.saturating_mul(tick)))
                    },
                    // Its build as it last said (§M29 U5; none: a node
                    // of a release before builds were said).
                    if r.build.release == 0 {
                        V::Null
                    } else {
                        V::Text(nucleus_storage::compat::unpack(r.build.release))
                    },
                    bigint(u64::from(r.build.reads)),
                    if s.level == 0 {
                        V::Null
                    } else {
                        bigint(u64::from(s.level))
                    },
                    // (This node's own only: another's not told.)
                    if n == s.node {
                        bigint(s.follower_reads)
                    } else {
                        V::Null
                    },
                ]
            })
            .collect())
    }
}

/// `nc_catalog.cluster_ranges`: the cluster's ranges, as this server's
/// node was last told — each one's keys (`start_key` to `end_key`, none:
/// the last), its voters, the node that leads it, and this node's role
/// in it (none: it holds no member).  (`nc_catalog.ranges`
/// is a database's own, §M18.)
#[derive(Debug)]
pub struct RangesView;

impl nucleus_sql::ext::CatalogView for RangesView {
    fn schema(&self) -> &str {
        "nc_catalog"
    }

    fn name(&self) -> &str {
        "cluster_ranges"
    }

    fn columns(&self) -> Vec<(String, nucleus_sql::DataType)> {
        use nucleus_sql::DataType as T;
        [
            ("range_id", T::BigInt),
            ("start_key", T::Bytea),
            ("end_key", T::Bytea),
            ("voters", T::Text),
            ("leader", T::BigInt),
            ("role", T::Text),
        ]
        .into_iter()
        .map(|(n, t)| (n.to_string(), t))
        .collect()
    }

    fn rows(
        &self,
        _cx: &nucleus_sql::ext::CallContext<'_>,
    ) -> nucleus_sql::Result<Vec<nucleus_sql::Row>> {
        use nucleus_sql::Value as V;
        let Some(k) = published() else {
            return Ok(Vec::new());
        };
        let s = k.status();
        let Some(d) = &s.directory else {
            return Ok(Vec::new());
        };
        Ok(d.ranges
            .iter()
            .map(|r| {
                let voters: Vec<String> = r.voters.iter().map(u64::to_string).collect();
                vec![
                    bigint(r.desc.id),
                    V::Bytea(r.desc.start.clone().into()),
                    r.desc
                        .end
                        .as_ref()
                        .map_or(V::Null, |e| V::Bytea(e.clone().into())),
                    V::Text(voters.join(",")),
                    r.leader.map_or(V::Null, bigint),
                    s.groups
                        .iter()
                        .find(|&&(g, _)| g == r.desc.id)
                        .map_or(V::Null, |&(_, role)| {
                            V::Text(format!("{role:?}").to_lowercase())
                        }),
                ]
            })
            .collect())
    }
}

/// `nc_decommission(node)`: every replica moved off the node, then it is
/// let go (gone for good: it may not come back).  Run on the server
/// whose node runs the driver — elsewhere refused, naming that server;
/// answered once the node's record is written (the driver moving first,
/// refused so too).
/// A superuser's.
pub struct Decommission;

impl nucleus_sql::ext::ScalarFunction for Decommission {
    fn name(&self) -> &str {
        "nc_decommission"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        1..=1
    }

    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        Ok(nucleus_sql::ext::Signature::new(
            vec![nucleus_sql::ext::Arg::Convert(
                nucleus_sql::DataType::BigInt,
            )],
            nucleus_sql::ext::Returns::Type(Some(nucleus_sql::DataType::Text)),
        ))
    }

    fn call(
        &self,
        _: &nucleus_sql::ext::CallContext<'_>,
        args: &[nucleus_sql::Value],
    ) -> nucleus_sql::Result<nucleus_sql::Value> {
        use nucleus_raft::driver::NodeState;
        nucleus_sql::ext::require_superuser("nc_decommission()")?;
        let n = match args.first() {
            Some(nucleus_sql::Value::Int(n)) if *n > 0 => *n as u64,
            Some(nucleus_sql::Value::Int(_)) => {
                return Err(nucleus_sql::Error::prerequisite("no such node"));
            }
            _ => return Ok(nucleus_sql::Value::Null),
        };
        let pre = nucleus_sql::Error::prerequisite;
        let Some(k) = published() else {
            return Err(pre("this server runs no node of the cluster's ranges"));
        };
        let s = k.status();
        let record = s
            .directory
            .as_ref()
            .and_then(|d| d.nodes.iter().find(|(m, _)| *m == n))
            .map(|(_, r)| r);
        match record.map(|r| r.state) {
            None => return Err(pre(&format!("node {n} is not in the cluster"))),
            Some(NodeState::Gone) => return Err(pre(&format!("node {n} is gone already"))),
            Some(NodeState::Decommissioning) => {
                return Ok(nucleus_sql::Value::Text("decommissioning".into()));
            }
            Some(NodeState::Active) => {}
        }
        if k.ask(Request::Decommission(n)) {
            return Ok(nucleus_sql::Value::Text("decommissioning".into()));
        }
        let at = s.driver_hint.and_then(|h| {
            let d = s.directory.as_ref()?;
            Some(format!(
                " — node {h}, at {}",
                String::from_utf8_lossy(d.address(h)?)
            ))
        });
        // (Not taken, or the driver moved before writing it: asked again
        // of the driver now, as the CLI does.)
        Err(pre(&format!(
            "this server's node does not run the driver (or no longer, the \
             change not written): ask the one that does{}",
            at.unwrap_or_default()
        )))
    }
}

/// Whether a call forwarded may have run.
enum Sent {
    No,
    Maybe,
    /// Its node fell silent while it was waited on: it may have run (a
    /// call that may run twice only, [`Op::repeatable`]).
    GaveUp,
}

/// How long a node's answer to [`KvNode::answers`] stands.
const ANSWERS_FOR: Duration = Duration::from_millis(100);

/// How long [`KvNode::answers`] waits for a node's answer: a node
/// answers a ping at once, however busy (a thread a connection).
const PING_WAIT: Duration = Duration::from_millis(200);

/// A forward's node silent this many ticks (of 10 ms, as a server ticks;
/// its peers hear it every tick) is given up on (gh #41): a range it led
/// elects another in about one election timeout.
const SILENT_TICKS: u64 = nucleus_raft::host::SILENT_TICKS;

/// How often a forward waiting on its answer looks whether its node is
/// still heard.
const SILENT_POLL: Duration = Duration::from_millis(50);

fn split_address(a: &str) -> Option<(String, u16)> {
    let (h, p) = a.rsplit_once(':')?;
    Some((h.trim_matches(['[', ']']).to_string(), p.parse().ok()?))
}

/// Frames to the other nodes: a thread and a connection a peer (two: a
/// snapshot's frames on the second), frames dropped while one is down.
struct Peers {
    login: nucleus_client::Config,
    /// Per address (and bulk or not): its sender thread's queue, and the
    /// node there as last named (a frame to the driver names none).
    peers: BTreeMap<(Vec<u8>, bool), (SyncSender<Vec<u8>>, Arc<AtomicU64>)>,
    /// Told when a peer's address refuses a connection (gh #49).
    refused: Option<nucleus_raft::host::Refusals>,
}

impl Peers {
    fn new(login: nucleus_client::Config) -> Self {
        Self {
            login,
            peers: BTreeMap::new(),
            refused: None,
        }
    }

    fn peer(&self, to: Arc<AtomicU64>, address: &[u8], bulk: bool) -> Option<SyncSender<Vec<u8>>> {
        let (host, port) = split_address(std::str::from_utf8(address).ok()?)?;
        let (tx, rx) = mpsc::sync_channel(if bulk { QUEUED.1 } else { QUEUED.0 });
        let config = nucleus_client::Config {
            host,
            port,
            client_name: "nucleus node".into(),
            connect_timeout: Duration::from_secs(1),
            ..self.login.clone()
        };
        let refused = self.refused.clone();
        std::thread::Builder::new()
            .name("raft peer".into())
            .spawn(move || send_to(&config, &rx, &to, refused.as_ref()))
            .ok()?;
        Some(tx)
    }
}

/// Frames from `rx` written to node `to` at the address `config` names,
/// connecting when needed; those that fail are dropped.  A connection
/// refused — no process listens there — is told (`refused`, gh #49), as
/// is one reset or closed before its handshake (a proxy's backend gone).
fn send_to(
    config: &nucleus_client::Config,
    rx: &Receiver<Vec<u8>>,
    to: &AtomicU64,
    refused: Option<&nucleus_raft::host::Refusals>,
) {
    let mut client: Option<nucleus_client::Client> = None;
    let mut down_until: Option<Instant> = None;
    let mut told = false;
    while let Ok(first) = rx.recv() {
        let mut frames = vec![first];
        while frames.len() < 256 {
            match rx.try_recv() {
                Ok(f) => frames.push(f),
                Err(_) => break,
            }
        }
        if down_until.is_some_and(|t| Instant::now() < t) {
            continue;
        }
        if client.is_none() {
            match nucleus_client::Client::connect(config.clone()) {
                Ok(c) => {
                    client = Some(c);
                    told = false;
                }
                Err(e) => {
                    // There, and it does not let this node in: that does
                    // not pass by itself.  Said once.
                    if !told && !matches!(&e, nucleus_client::Error::Io(_)) {
                        told = true;
                        crate::log!(
                            "nucleus: node at {}:{} does not take this one's connection (user {}): \
                             {e}; every node needs the same --replica-user and \
                             NUCLEUS_REPLICA_PASSWORD, or --user and NUCLEUS_PASSWORD",
                            config.host,
                            config.port,
                            config.user
                        );
                    }
                    // Refused — or, through a proxy or load balancer
                    // whose backend refused, the connection accepted and
                    // then reset or closed before the handshake: no
                    // nucleus there either (Jepsen's proxies, gh #49).
                    if let (nucleus_client::Error::Io(e), Some(tell)) = (&e, refused)
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::UnexpectedEof
                        )
                    {
                        let n = to.load(Ordering::Relaxed);
                        if n != 0 {
                            tell(n);
                        }
                    }
                    // Not there: frames dropped for a while.
                    down_until = Some(Instant::now() + Duration::from_millis(200));
                    continue;
                }
            }
        }
        down_until = None;
        if let Some(c) = client.as_mut()
            && c.raft_frames(&frames).is_err()
        {
            client = None;
        }
    }
}

impl Outbox for Peers {
    fn attach(&mut self, refused: nucleus_raft::host::Refusals) {
        self.refused = Some(refused);
    }

    fn send(&mut self, to: NodeId, address: &[u8], frame: Vec<u8>) {
        if address.is_empty() {
            return;
        }
        let key = (address.to_vec(), frame.len() >= BULK);
        if !self.peers.contains_key(&key) {
            let node = Arc::new(AtomicU64::new(0));
            let Some(tx) = self.peer(Arc::clone(&node), address, key.1) else {
                return;
            };
            self.peers.insert(key.clone(), (tx, node));
        }
        let (tx, node) = &self.peers[&key];
        if to != 0 {
            node.store(to, Ordering::Relaxed);
        }
        match tx.try_send(frame) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                self.peers.remove(&key);
            }
        }
    }
}

/// `nc_place(table, replicas, require, lead)` (PLAN.md §M25 G1): where a
/// table's ranges go — `replicas` voters (1 to 7), on nodes whose
/// locality holds every tier of `require` (`'region=eu'`; several
/// comma-separated; `''` anywhere), led where `lead` says (`''`
/// anywhere).  A NULL table: every table's (the whole SQL keyspace; a
/// table's own rule stays over it).  The cluster splits its ranges at the
/// table's edges and moves its replicas and leaders so.  Run on the
/// server whose node runs the driver, as `nc_decommission()`.  A
/// superuser's.
pub struct Place;

/// Tiers from their text: `key=value`, comma-separated.
fn tiers_of(what: &str, s: Option<&nucleus_sql::Value>) -> nucleus_sql::Result<Vec<Vec<u8>>> {
    let text = match s {
        Some(nucleus_sql::Value::Text(t)) => t.as_str(),
        _ => "",
    };
    let mut out = Vec::new();
    for t in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        match t.split_once('=') {
            Some((k, v)) if !k.is_empty() && !v.is_empty() && !v.contains('=') => {
                out.push(t.as_bytes().to_vec());
            }
            _ => {
                return Err(nucleus_sql::Error::invalid_parameter(format!(
                    "{what} tier {t:?}: a locality's tier is key=value (region=eu)"
                )));
            }
        }
    }
    Ok(out)
}

impl nucleus_sql::ext::ScalarFunction for Place {
    fn name(&self) -> &str {
        "nc_place"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        4..=4
    }

    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        use nucleus_sql::DataType as T;
        use nucleus_sql::ext::Arg::Convert;
        Ok(nucleus_sql::ext::Signature::new(
            vec![
                Convert(T::Text),
                Convert(T::BigInt),
                Convert(T::Text),
                Convert(T::Text),
            ],
            nucleus_sql::ext::Returns::Type(Some(T::Text)),
        ))
    }

    fn strict(&self) -> bool {
        false
    }

    fn volatility(&self) -> nucleus_sql::ext::Volatility {
        nucleus_sql::ext::Volatility::Volatile
    }

    fn call(
        &self,
        _: &nucleus_sql::ext::CallContext<'_>,
        args: &[nucleus_sql::Value],
    ) -> nucleus_sql::Result<nucleus_sql::Value> {
        use nucleus_sql::Value as V;
        nucleus_sql::ext::require_superuser("nc_place()")?;
        let bad = nucleus_sql::Error::invalid_parameter;
        let replicas = match args.get(1) {
            Some(V::Int(n)) if (1..=7).contains(n) => *n as u8,
            _ => return Err(bad("nc_place(): replicas is 1 to 7")),
        };
        let require = tiers_of("require", args.get(2))?;
        let lead = tiers_of("lead", args.get(3))?;
        let pre = nucleus_sql::Error::prerequisite;
        let Some(k) = published() else {
            return Err(pre("this server runs no node of the cluster's ranges"));
        };
        let (start, end) = match args.first() {
            Some(V::Text(name)) => {
                // (The cluster's catalog, whichever port this session is
                // on: a table of the server's own store is not the
                // cluster's.)
                let kv = crate::clusterkv::ClusterKv::new(Arc::clone(&k))
                    .map_err(|e| nucleus_sql::Error::internal(e.to_string()))?;
                let txn = nucleus_kv::Kv::begin(&kv, nucleus_kv::TxnOptions::read_only())?;
                let t = nucleus_sql::catalog::get_table(&*txn, name)?.ok_or_else(|| {
                    nucleus_sql::Error::undefined_table(format!(
                        "relation \"{name}\" does not exist"
                    ))
                })?;
                let p = t.data_prefix();
                let mut start = vec![0x01];
                start.extend_from_slice(&p);
                let mut end = vec![0x01];
                end.extend_from_slice(&nucleus_kv::prefix_end(&p).expect("a table's prefix"));
                (start, Some(end))
            }
            _ => (vec![0x01], None),
        };
        let rule = nucleus_raft::driver::Rule {
            start,
            end,
            replicas,
            require,
            lead,
        };
        if k.ask(Request::Rule(rule)) {
            return Ok(V::Text("placed".into()));
        }
        let s = k.status();
        let at = s.driver_hint.and_then(|h| {
            let d = s.directory.as_ref()?;
            Some(format!(
                " — node {h}, at {}",
                String::from_utf8_lossy(d.address(h)?)
            ))
        });
        Err(pre(&format!(
            "this server's node does not run the driver: ask the one that does{}",
            at.unwrap_or_default()
        )))
    }
}

/// `follower_read_timestamp()` (PLAN.md §M25 G4, CockroachDB's name): a
/// time far enough in the past that a range read there lately is closed
/// past it on its members — `FROM t AS OF SYSTEM TIME
/// follower_read_timestamp()` read by the nearest member of each range,
/// not its leader.  Now (the clock's) less
/// [`host::FOLLOWER_READ_LAG_US`].
pub struct FollowerReadTimestamp;

impl nucleus_sql::ext::ScalarFunction for FollowerReadTimestamp {
    fn name(&self) -> &str {
        "follower_read_timestamp"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        0..=0
    }

    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        Ok(nucleus_sql::ext::Signature::new(
            Vec::new(),
            nucleus_sql::ext::Returns::Type(Some(nucleus_sql::DataType::TimestampTz)),
        ))
    }

    fn volatility(&self) -> nucleus_sql::ext::Volatility {
        nucleus_sql::ext::Volatility::Volatile
    }

    fn call(
        &self,
        cx: &nucleus_sql::ext::CallContext<'_>,
        _: &[nucleus_sql::Value],
    ) -> nucleus_sql::Result<nucleus_sql::Value> {
        let lag = i64::try_from(host::FOLLOWER_READ_LAG_US).expect("small");
        Ok(nucleus_sql::Value::TimestampTz(cx.clock()? - lag))
    }
}
