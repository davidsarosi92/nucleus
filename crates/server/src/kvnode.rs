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
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Options};
use nucleus_platform::SyncPolicy;
use nucleus_platform::real::RealFs;
use nucleus_raft::NodeId;
use nucleus_raft::driver::{Request, Timing};
use nucleus_raft::host::{self, Answer, Host, HostConfig, Outbox};
use nucleus_raft::kv::Op;
use nucleus_wire::kv::{Op as WireOp, Reply};

/// The file holding the node's id.
pub const NODE_FILE: &str = "node";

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
}

impl KvConfig {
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
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{NODE_FILE}.new"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        io::Write::write_all(&mut f, format!("{id}\n").as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(NODE_FILE))?;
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

fn open(dir: &Path, setup: &nucleus_raft::node::Setup) -> io::Result<nucleus_raft::node::Node> {
    let db = Database::open(dir.join("store"), Options::default())
        .map_err(|e| io::Error::other(format!("the ranges' store: {e}")))?;
    let fs = Arc::new(RealFs::new(SyncPolicy::default()));
    std::fs::create_dir_all(dir.join("raft"))?;
    host::open_node(fs, &dir.join("raft"), db, setup)
        .map_err(|e| io::Error::other(format!("the ranges' log: {e:?}")))
}

/// Directory `dir` made a new cluster's first node, at `address`: the
/// system range and one range of every key, it their voter, `replicas`
/// voters wanted for each (it takes more as nodes join).  Its id.
pub fn init(dir: &Path, address: &str, locality: &str, replicas: u8) -> io::Result<NodeId> {
    if read_id(dir)?.is_some() {
        return Err(io::Error::other(format!(
            "{} is a node already",
            dir.display()
        )));
    }
    let id = new_id()?;
    let setup = host::first_node(id, address.as_bytes(), locality.as_bytes(), replicas);
    let mut node = open(dir, &setup)?;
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
    /// Connections for calls forwarded, by address.
    pool: Mutex<BTreeMap<String, Vec<nucleus_client::Client>>>,
    call_timeout: Duration,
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
        let node = open(&config.dir, &setup)?;
        let call_timeout = Duration::from_secs(5);
        let host = Host::start(
            node,
            Peers::new(config.peer.clone()),
            HostConfig {
                tick: config.tick,
                heartbeat_ticks: config.heartbeat_ticks,
                join: config.join.iter().map(|a| a.as_bytes().to_vec()).collect(),
                call_timeout,
            },
        );
        Ok(Arc::new(Self {
            host,
            id,
            peer: config.peer,
            pool: Mutex::new(BTreeMap::new()),
            call_timeout,
        }))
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

    /// A request to the driver, if it runs here: whether it was taken.
    pub fn ask(&self, r: Request) -> bool {
        self.host.ask(r)
    }

    /// A key-value call served: run here if this node leads the key's
    /// range, else forwarded (`hops` taken so far) where it is led —
    /// asked again while no leader is known, for a while.
    pub fn call(&self, op: &WireOp, hops: u8) -> Reply {
        let raft = match op.clone() {
            WireOp::Get { key } => Op::Get { key },
            WireOp::Put { key, value } => Op::Put { key, value },
            WireOp::Delete { key } => Op::Delete { key },
            WireOp::Cas { key, from, to } => Op::Cas { key, from, to },
        };
        let until = Instant::now() + 2 * self.call_timeout;
        let mut wait = Duration::from_millis(10);
        loop {
            match self.host.call(raft.clone()) {
                Answer::Done(out) => return Reply::Done(out),
                Answer::Unknown => return Reply::Unknown,
                Answer::Stopped => return Reply::Unavailable,
                Answer::Elsewhere(Some((n, address)))
                    if n != self.id && !address.is_empty() && hops < MAX_HOPS =>
                {
                    let address = String::from_utf8_lossy(&address).into_owned();
                    match self.forward(&address, op, hops + 1) {
                        Ok(Reply::Unavailable) | Err(Sent::No) => {}
                        Ok(r) => return r,
                        // Sent, its answer lost: it may have run.
                        Err(Sent::Maybe) => return Reply::Unknown,
                    }
                }
                Answer::Elsewhere(_) => {}
            }
            if Instant::now() + wait > until {
                return Reply::Unavailable;
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(200));
        }
    }

    /// `op` asked of the node at `address`.
    fn forward(&self, address: &str, op: &WireOp, hops: u8) -> Result<Reply, Sent> {
        let pooled = lock(&self.pool).get_mut(address).and_then(Vec::pop);
        let mut client = match pooled {
            Some(c) => c,
            None => {
                let (host, port) = split_address(address).ok_or(Sent::No)?;
                let config = nucleus_client::Config {
                    host,
                    port,
                    client_name: "nucleus node".into(),
                    read_timeout: Some(4 * self.call_timeout),
                    ..self.peer.clone()
                };
                nucleus_client::Client::connect(config).map_err(|_| Sent::No)?
            }
        };
        match client.kv(op, hops) {
            Ok(r) => {
                lock(&self.pool)
                    .entry(address.to_string())
                    .or_default()
                    .push(client);
                Ok(r)
            }
            // (A Get run twice is harmless: tried again.)
            Err(_) if matches!(op, WireOp::Get { .. }) => Err(Sent::No),
            Err(_) => Err(Sent::Maybe),
        }
    }
}

/// Whether a call forwarded may have run.
enum Sent {
    No,
    Maybe,
}

fn split_address(a: &str) -> Option<(String, u16)> {
    let (h, p) = a.rsplit_once(':')?;
    Some((h.trim_matches(['[', ']']).to_string(), p.parse().ok()?))
}

/// Frames to the other nodes: a thread and a connection a peer (two: a
/// snapshot's frames on the second), frames dropped while one is down.
struct Peers {
    login: nucleus_client::Config,
    peers: BTreeMap<(Vec<u8>, bool), SyncSender<Vec<u8>>>,
}

impl Peers {
    fn new(login: nucleus_client::Config) -> Self {
        Self {
            login,
            peers: BTreeMap::new(),
        }
    }

    fn peer(&self, address: &[u8], bulk: bool) -> Option<SyncSender<Vec<u8>>> {
        let (host, port) = split_address(std::str::from_utf8(address).ok()?)?;
        let (tx, rx) = mpsc::sync_channel(if bulk { QUEUED.1 } else { QUEUED.0 });
        let config = nucleus_client::Config {
            host,
            port,
            client_name: "nucleus node".into(),
            connect_timeout: Duration::from_secs(1),
            ..self.login.clone()
        };
        std::thread::Builder::new()
            .name("raft peer".into())
            .spawn(move || send_to(&config, &rx))
            .ok()?;
        Some(tx)
    }
}

/// Frames from `rx` written to the node `config` names, connecting when
/// needed; those that fail are dropped.
fn send_to(config: &nucleus_client::Config, rx: &Receiver<Vec<u8>>) {
    let mut client: Option<nucleus_client::Client> = None;
    let mut down_until: Option<Instant> = None;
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
                Ok(c) => client = Some(c),
                Err(_) => {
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
    fn send(&mut self, _to: NodeId, address: &[u8], frame: Vec<u8>) {
        if address.is_empty() {
            return;
        }
        let key = (address.to_vec(), frame.len() >= BULK);
        if !self.peers.contains_key(&key) {
            let Some(tx) = self.peer(address, key.1) else {
                return;
            };
            self.peers.insert(key.clone(), tx);
        }
        match self.peers[&key].try_send(frame) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                self.peers.remove(&key);
            }
        }
    }
}
