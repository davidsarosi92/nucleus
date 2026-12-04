//! The placement driver (PLAN.md §M20 C2, D28): the cluster's one
//! decider, the leader of the *system range*.
//!
//! What the cluster is — its id, its nodes, every split and merge of its
//! ranges in order, the ranges as they are, a change under way — is kept
//! as keys of the system range ([`SYSTEM`], keys `00 28 …`), replicated
//! by Raft like any range: no coordinator outside the cluster (TiKV's
//! placement driver runs an etcd of its own; Kafka's KRaft keeps its
//! metadata in a Raft log of the cluster's own, as here).  The node
//! leading the system range runs the [`Driver`]: once its member has
//! applied every entry of the leader's term, it loads the records, and
//! from then on decides — a new leader is a new driver, with nothing to
//! rebuild but what the nodes tell it.
//!
//! - **Nodes heartbeat it** ([`Heartbeat`]): alive, the ranges each
//!   leads (descriptor, members — TiKV's region heartbeats, carried by
//!   the store's), its members frozen for a merge.  A node unknown is
//!   registered (its id its own, random — FoundationDB names processes
//!   so — refused if the id is another's).  What it hears it keeps in
//!   memory only; a node is *suspect* after [`Timing::suspect_after`]
//!   ticks unheard and *dead* after [`Timing::dead_after`] (minutes in a
//!   server: a restart moves no data).
//! - **It answers with the routing's history** ([`Ack`]) since what the
//!   node holds: every split and merge, which a node asks before a
//!   snapshot replaces members ([`crate::node::Routing`]).  A node's copy
//!   may lag; a prefix of the history only refuses more.
//! - **It runs the changes** — a split, a merge with the keys in place —
//!   one at a time: the change written first (an *intent*, so a driver
//!   elected meanwhile carries it on), then its admin commands sent to
//!   the range's leader (again until a report shows it done), then the
//!   history and the ranges written, the intent removed — each write
//!   proposed to the system range and waited for until applied.
//!
//! Nothing here does I/O or keeps a clock: fed heartbeats and ticks, it
//! hands out [`Action`]s.  [`crate::node::Node`] runs it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nucleus_kv::{KvTxn, Result};

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Op};
use crate::multi::GroupId;
use crate::range::{Admin, Change, Descriptor};
use crate::{Index, NodeId, Term};

/// The system range's group.
pub const SYSTEM: GroupId = 1;

/// The system range's keys: `[00 28, 01)` (`00 27` is the ranges'
/// local keys, no range's; `01` on, the clients').
pub fn system_desc() -> Descriptor {
    Descriptor {
        id: SYSTEM,
        start: PREFIX.to_vec(),
        end: Some(vec![0x01]),
        generation: 0,
        sticky: false,
        forced: true,
    }
}

const PREFIX: [u8; 2] = [0x00, 0x28];
const CLUSTER: u8 = 0x01;
const NODE: u8 = 0x02;
const HISTORY: u8 = 0x03;
const RANGE: u8 = 0x04;
const INTENT: u8 = 0x06;

fn record(kind: u8, id: Option<u64>) -> Vec<u8> {
    let mut k = PREFIX.to_vec();
    k.push(kind);
    if let Some(id) = id {
        k.extend_from_slice(&id.to_be_bytes());
    }
    k
}

fn corrupt(what: &str) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(format!("the cluster's {what} record unreadable").into())
}

/// The cluster's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterRecord {
    /// Its id: a node of another cluster is refused.
    pub id: u64,
    /// The next range's id.
    pub next_range: GroupId,
}

impl ClusterRecord {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        w.u64(self.id);
        w.u64(self.next_range);
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let c = Self {
            id: r.u64()?,
            next_range: r.u64()?,
        };
        r.done().then_some(c)
    }
}

/// What a node is to the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeState {
    /// In service.
    Active,
    /// Its replicas being moved away, then it leaves.
    Decommissioning,
    /// Gone for good.
    Gone,
}

/// A node's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRecord {
    /// Where it is reached.
    pub address: Vec<u8>,
    /// Where it stands (`region=…,zone=…`).
    pub locality: Vec<u8>,
    /// What it is to the cluster.
    pub state: NodeState,
}

impl NodeRecord {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        w.bytes(&self.address);
        w.bytes(&self.locality);
        w.u8(match self.state {
            NodeState::Active => 0,
            NodeState::Decommissioning => 1,
            NodeState::Gone => 2,
        });
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let n = Self {
            address: r.bytes()?.to_vec(),
            locality: r.bytes()?.to_vec(),
            state: match r.u8()? {
                0 => NodeState::Active,
                1 => NodeState::Decommissioning,
                2 => NodeState::Gone,
                _ => return None,
            },
        };
        r.done().then_some(n)
    }
}

/// A split or merge in the history, encoded.
pub fn encode_change(c: &Change) -> Vec<u8> {
    let mut w = Writer::default();
    match c {
        Change::Split {
            left,
            right,
            generation,
        } => {
            w.u8(1);
            w.u64(*left);
            w.u64(*right);
            w.u64(*generation);
        }
        Change::Merge {
            left,
            right,
            span,
            generation,
        } => {
            w.u8(2);
            w.u64(*left);
            w.u64(*right);
            w.bytes(&span.encode());
            w.u64(*generation);
        }
    }
    w.0
}

/// A split or merge of the history, decoded.
pub fn decode_change(v: &[u8]) -> Option<Change> {
    let mut r = Reader::new(v);
    let c = match r.u8()? {
        1 => Change::Split {
            left: r.u64()?,
            right: r.u64()?,
            generation: r.u64()?,
        },
        2 => Change::Merge {
            left: r.u64()?,
            right: r.u64()?,
            span: Descriptor::decode(r.bytes()?).ok()?,
            generation: r.u64()?,
        },
        _ => return None,
    };
    r.done().then_some(c)
}

/// A change under way, as written before it is acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// `left`, of `generation`, split at `at` into `right`.
    Split {
        #[allow(missing_docs)]
        left: GroupId,
        #[allow(missing_docs)]
        at: Vec<u8>,
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        generation: u64,
    },
    /// `right`, of `generation`, being frozen to merge into `left`.
    Freeze {
        #[allow(missing_docs)]
        left: GroupId,
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        generation: u64,
    },
    /// `right`, frozen as `span`, being merged into `left` of
    /// `generation`.
    Absorb {
        #[allow(missing_docs)]
        left: GroupId,
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        span: Descriptor,
        #[allow(missing_docs)]
        generation: u64,
    },
}

impl Intent {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Intent::Split {
                left,
                at,
                right,
                generation,
            } => {
                w.u8(1);
                w.u64(*left);
                w.bytes(at);
                w.u64(*right);
                w.u64(*generation);
            }
            Intent::Freeze {
                left,
                right,
                generation,
            } => {
                w.u8(2);
                w.u64(*left);
                w.u64(*right);
                w.u64(*generation);
            }
            Intent::Absorb {
                left,
                right,
                span,
                generation,
            } => {
                w.u8(3);
                w.u64(*left);
                w.u64(*right);
                w.bytes(&span.encode());
                w.u64(*generation);
            }
        }
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        let i = match r.u8()? {
            1 => Intent::Split {
                left: r.u64()?,
                at: r.bytes()?.to_vec(),
                right: r.u64()?,
                generation: r.u64()?,
            },
            2 => Intent::Freeze {
                left: r.u64()?,
                right: r.u64()?,
                generation: r.u64()?,
            },
            3 => Intent::Absorb {
                left: r.u64()?,
                right: r.u64()?,
                span: Descriptor::decode(r.bytes()?).ok()?,
                generation: r.u64()?,
            },
            _ => return None,
        };
        r.done().then_some(i)
    }
}

/// The records a new cluster's system range starts with: the cluster,
/// and its ranges.
pub fn initial_records(cluster: u64, ranges: &[Descriptor]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let next_range = ranges.iter().map(|d| d.id).max().unwrap_or(SYSTEM) + 1;
    let mut v = vec![(
        record(CLUSTER, None),
        ClusterRecord {
            id: cluster,
            next_range,
        }
        .encode(),
    )];
    for d in ranges {
        v.push((record(RANGE, Some(d.id)), d.encode()));
    }
    v
}

/// A range as its leader reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The range.
    pub range: GroupId,
    /// The leader's term.
    pub term: Term,
    /// Its keys, as applied there.
    pub desc: Descriptor,
    /// Frozen for a merge.
    pub frozen: bool,
    /// Its voters (incoming, if joint).
    pub voters: Vec<NodeId>,
    /// Its learners.
    pub learners: Vec<NodeId>,
    /// A membership change under way (joint, or not yet committed).
    pub changing: bool,
}

/// A node to the driver, every few ticks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heartbeat {
    /// The node.
    pub node: NodeId,
    /// The cluster it belongs to (0: not yet known).
    pub cluster: u64,
    /// Where it is reached, where it stands.
    pub address: Vec<u8>,
    /// Its locality.
    pub locality: Vec<u8>,
    /// How much of the history it holds.
    pub history_len: u64,
    /// The ranges it leads.
    pub led: Vec<Report>,
    /// Its members frozen for a merge: (range, generation).
    pub frozen: Vec<(GroupId, u64)>,
}

/// The driver's answer to a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    /// The cluster's id.
    pub cluster: u64,
    /// Where the history sent starts.
    pub history_from: u64,
    /// The history from there.
    pub history: Vec<Change>,
    /// The node is refused: of another cluster, or its id another's.
    pub refused: bool,
}

/// A message between a node and the driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Node → driver.
    Heartbeat(Heartbeat),
    /// Driver → node.
    Ack(Ack),
    /// Driver → a range's leader: propose this admin command.
    Admin {
        /// The range.
        range: GroupId,
        /// The command ([`Admin::encode`]).
        command: Vec<u8>,
    },
    /// A node not running the driver → the sender: try there.
    NotDriver {
        /// The system range's leader, as it knows.
        hint: Option<NodeId>,
    },
}

/// What the driver has a node do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Propose this command to the system range (the driver's node leads
    /// it); hand the index back by [`Driver::proposed`].
    Write(Vec<u8>),
    /// Send a message.
    Send(NodeId, Control),
}

/// A change asked of the driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Split `range` at `at`.
    Split {
        #[allow(missing_docs)]
        range: GroupId,
        #[allow(missing_docs)]
        at: Vec<u8>,
    },
    /// Merge `left` with its right neighbour.
    Merge {
        #[allow(missing_docs)]
        left: GroupId,
    },
}

/// How long the driver waits, in ticks of its node's clock.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A node unheard this long is suspect.
    pub suspect_after: u64,
    /// A node unheard this long is dead (its replicas to be replaced).
    pub dead_after: u64,
    /// An admin command not seen done is sent again after this long.
    pub retry: u64,
}

impl Default for Timing {
    /// A server's: ticks of 10 ms — suspect after 10 s, dead after 5
    /// minutes (CockroachDB's default).
    fn default() -> Self {
        Self {
            suspect_after: 1_000,
            dead_after: 30_000,
            retry: 20,
        }
    }
}

/// A node's liveness as the driver sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Heard lately.
    Live,
    /// Unheard a while.
    Suspect,
    /// Unheard too long.
    Dead,
}

/// The driver: what the system range holds, and what it heard since it
/// started.
#[derive(Debug)]
pub struct Driver {
    node: NodeId,
    term: Term,
    timing: Timing,
    cluster: ClusterRecord,
    nodes: BTreeMap<NodeId, NodeRecord>,
    history: Vec<Change>,
    ranges: BTreeMap<GroupId, Descriptor>,
    intent: Option<Intent>,
    /// When each node was last heard (its tick).
    heard: BTreeMap<NodeId, u64>,
    /// Each range's latest report (the highest term's).
    reports: BTreeMap<GroupId, Report>,
    /// The node each report came from: the range's leader then.
    reporter: BTreeMap<GroupId, NodeId>,
    /// Members frozen, by range: node → generation.
    frozen: BTreeMap<GroupId, BTreeMap<NodeId, u64>>,
    now: u64,
    /// A write proposed and not yet applied: its index.
    waiting: Option<Index>,
    /// A write to propose once nothing is waiting.
    pending: VecDeque<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
    /// When the change's admin command goes again.
    retry_at: u64,
    requests: VecDeque<Request>,
    /// Its writes' client id and number (a client a driver's term).
    seq: u64,
}

impl Driver {
    /// The driver of node `node`, leading the system range in `term`,
    /// from the records of `t` (the system range's, applied through the
    /// term's first entry).
    pub fn load(t: &dyn KvTxn, node: NodeId, term: Term, timing: Timing) -> Result<Self> {
        let cluster = t
            .get(&record(CLUSTER, None))?
            .ok_or_else(|| corrupt("cluster"))?;
        let cluster = ClusterRecord::decode(&cluster).ok_or_else(|| corrupt("cluster"))?;
        let scan = |kind: u8| -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
            let start = record(kind, None);
            let end = record(kind + 1, None);
            t.scan(
                std::ops::Bound::Included(&start[..]),
                std::ops::Bound::Excluded(&end[..]),
            )?
            .collect()
        };
        let id_of = |k: &[u8]| -> Result<u64> {
            Ok(u64::from_be_bytes(
                k[PREFIX.len() + 1..]
                    .try_into()
                    .map_err(|_| corrupt("key"))?,
            ))
        };
        let mut nodes = BTreeMap::new();
        for (k, v) in scan(NODE)? {
            nodes.insert(
                id_of(&k)?,
                NodeRecord::decode(&v).ok_or_else(|| corrupt("node"))?,
            );
        }
        let mut history = Vec::new();
        for (_, v) in scan(HISTORY)? {
            history.push(decode_change(&v).ok_or_else(|| corrupt("history"))?);
        }
        let mut ranges = BTreeMap::new();
        for (k, v) in scan(RANGE)? {
            ranges.insert(
                id_of(&k)?,
                Descriptor::decode(&v).map_err(|_| corrupt("range"))?,
            );
        }
        let intent = t
            .get(&record(INTENT, None))?
            .map(|v| Intent::decode(&v).ok_or_else(|| corrupt("intent")))
            .transpose()?;
        Ok(Self {
            node,
            term,
            timing,
            cluster,
            nodes,
            history,
            ranges,
            intent,
            heard: BTreeMap::new(),
            reports: BTreeMap::new(),
            reporter: BTreeMap::new(),
            frozen: BTreeMap::new(),
            now: 0,
            waiting: None,
            pending: VecDeque::new(),
            retry_at: 0,
            requests: VecDeque::new(),
            seq: 0,
        })
    }

    /// The term of the system range it leads in.
    pub fn term(&self) -> Term {
        self.term
    }

    /// The cluster's id.
    pub fn cluster(&self) -> u64 {
        self.cluster.id
    }

    /// The ranges, as recorded.
    pub fn ranges(&self) -> &BTreeMap<GroupId, Descriptor> {
        &self.ranges
    }

    /// Every split and merge, as recorded.
    pub fn history(&self) -> &[Change] {
        &self.history
    }

    /// The nodes, as recorded.
    pub fn nodes(&self) -> &BTreeMap<NodeId, NodeRecord> {
        &self.nodes
    }

    /// The change under way.
    pub fn intent(&self) -> Option<&Intent> {
        self.intent.as_ref()
    }

    /// Nothing under way, asked or to be written.
    pub fn is_idle(&self) -> bool {
        self.intent.is_none()
            && self.requests.is_empty()
            && self.waiting.is_none()
            && self.pending.is_empty()
    }

    /// Node `n`'s liveness: from its start, a driver counts every node
    /// as just heard (it may have been elected a moment ago).
    pub fn liveness(&self, n: NodeId) -> Liveness {
        let since = self.now - self.heard.get(&n).copied().unwrap_or(0);
        if since >= self.timing.dead_after {
            Liveness::Dead
        } else if since >= self.timing.suspect_after {
            Liveness::Suspect
        } else {
            Liveness::Live
        }
    }

    /// The leader of range `g`, as reported.
    pub fn leader_of(&self, g: GroupId) -> Option<NodeId> {
        self.reporter.get(&g).copied()
    }

    /// A change asked: run when the ones before are done.
    pub fn request(&mut self, r: Request) {
        self.requests.push_back(r);
    }

    /// A heartbeat taken in: the node registered if new (refused if of
    /// another cluster, or its id another node's), its reports kept.
    pub fn heartbeat(&mut self, hb: Heartbeat) -> Ack {
        let refused = (hb.cluster != 0 && hb.cluster != self.cluster.id)
            || self
                .nodes
                .get(&hb.node)
                .is_some_and(|n| n.address != hb.address || n.state == NodeState::Gone);
        if refused {
            return Ack {
                cluster: self.cluster.id,
                history_from: 0,
                history: Vec::new(),
                refused,
            };
        }
        if !self.nodes.contains_key(&hb.node) {
            let rec = NodeRecord {
                address: hb.address.clone(),
                locality: hb.locality.clone(),
                state: NodeState::Active,
            };
            self.pending
                .push_back(vec![(record(NODE, Some(hb.node)), Some(rec.encode()))]);
            self.nodes.insert(hb.node, rec);
        }
        self.heard.insert(hb.node, self.now);
        for r in hb.led {
            let newer = self.reports.get(&r.range).is_none_or(|o| {
                r.term > o.term || (r.term == o.term && r.desc.generation >= o.desc.generation)
            });
            if newer {
                self.reporter.insert(r.range, hb.node);
                self.reports.insert(r.range, r);
            }
        }
        for f in self.frozen.values_mut() {
            f.remove(&hb.node);
        }
        for (g, generation) in hb.frozen {
            self.frozen
                .entry(g)
                .or_default()
                .insert(hb.node, generation);
        }
        let from = hb.history_len.min(self.history.len() as u64);
        Ack {
            cluster: self.cluster.id,
            history_from: from,
            history: self.history[from as usize..].to_vec(),
            refused: false,
        }
    }

    /// Its write proposed at `index`: nothing more is written, nor any
    /// change acted on, until it is applied.
    pub fn proposed(&mut self, index: Index) {
        self.waiting = Some(index);
    }

    /// A tick of its node's clock, the system range applied through
    /// `applied` there: what to do now.
    pub fn tick(&mut self, applied: Index) -> Vec<Action> {
        self.now += 1;
        if self.waiting.is_some_and(|i| applied >= i) {
            self.waiting = None;
        }
        if self.waiting.is_some() {
            return Vec::new();
        }
        if let Some(writes) = self.pending.pop_front() {
            return vec![self.write(writes)];
        }
        let mut out = Vec::new();
        if self.intent.is_none() {
            self.begin(&mut out);
        } else {
            self.drive(&mut out);
        }
        out
    }

    /// A write of `writes` to the system range, as the driver's command.
    fn write(&mut self, writes: Vec<(Vec<u8>, Option<Vec<u8>>)>) -> Action {
        self.seq += 1;
        Action::Write(
            Command {
                // A client a driver's term: its numbers start afresh.
                client: (1 << 63) | (self.term << 16) | (self.node & 0xffff),
                seq: self.seq,
                op: Op::Batch { writes },
            }
            .encode(),
        )
    }

    /// The next change asked begun: its intent written (a split's new
    /// range numbered with it).
    fn begin(&mut self, out: &mut Vec<Action>) {
        while let Some(r) = self.requests.pop_front() {
            let intent = match r {
                Request::Split { range, at } => {
                    let Some(d) = self.ranges.get(&range) else {
                        continue;
                    };
                    if range == SYSTEM || at <= d.start || d.end.as_ref().is_some_and(|e| at >= *e)
                    {
                        continue;
                    }
                    let right = self.cluster.next_range;
                    self.cluster.next_range += 1;
                    Intent::Split {
                        left: range,
                        at,
                        right,
                        generation: d.generation,
                    }
                }
                Request::Merge { left } => {
                    let Some(l) = self.ranges.get(&left) else {
                        continue;
                    };
                    let Some(r) = self
                        .ranges
                        .values()
                        .find(|d| l.end.as_ref() == Some(&d.start))
                    else {
                        continue;
                    };
                    if left == SYSTEM || r.id == SYSTEM {
                        continue;
                    }
                    Intent::Freeze {
                        left,
                        right: r.id,
                        generation: r.generation,
                    }
                }
            };
            out.push(self.write(vec![
                (record(INTENT, None), Some(intent.encode())),
                (record(CLUSTER, None), Some(self.cluster.encode())),
            ]));
            self.intent = Some(intent);
            self.retry_at = 0;
            return;
        }
    }

    /// The change under way moved on.
    fn drive(&mut self, out: &mut Vec<Action>) {
        let Some(intent) = self.intent.clone() else {
            return;
        };
        let applied_past = |g: GroupId, generation: u64| {
            self.reports
                .get(&g)
                .is_some_and(|r| r.desc.generation > generation)
        };
        let (range, admin) = match &intent {
            Intent::Split {
                left,
                at,
                right,
                generation,
            } => {
                if applied_past(*left, *generation) {
                    let mut l = self.ranges[left].clone();
                    let r = Descriptor {
                        id: *right,
                        start: at.clone(),
                        end: l.end.clone(),
                        generation: generation + 1,
                        sticky: false,
                        forced: false,
                    };
                    l.end = Some(at.clone());
                    l.generation = generation + 1;
                    let change = Change::Split {
                        left: *left,
                        right: *right,
                        generation: generation + 1,
                    };
                    self.finish(change, vec![l, r], None, out);
                    return;
                }
                let Some(report) = self.reports.get(left) else {
                    return;
                };
                (
                    *left,
                    Admin::Split {
                        at: at.clone(),
                        right: *right,
                        voters: report.voters.clone(),
                        generation: *generation,
                    },
                )
            }
            Intent::Freeze {
                left,
                right,
                generation,
            } => {
                let Some(report) = self.reports.get(right) else {
                    return;
                };
                let frozen = self.frozen.get(right);
                let all = !report.changing
                    && report
                        .voters
                        .iter()
                        .all(|v| frozen.is_some_and(|f| f.get(v) == Some(generation)));
                if all && report.frozen && report.desc.generation == *generation {
                    // Every member applied the freeze — the keys at rest
                    // on each (CockroachDB waits so before it merges).
                    let span = report.desc.clone();
                    let lgen = self.ranges[left].generation;
                    let next = Intent::Absorb {
                        left: *left,
                        right: *right,
                        span,
                        generation: lgen,
                    };
                    out.push(self.write(vec![(record(INTENT, None), Some(next.encode()))]));
                    self.intent = Some(next);
                    self.retry_at = 0;
                    return;
                }
                if report.frozen {
                    // Committed: the others catching up.
                    return;
                }
                (
                    *right,
                    Admin::Freeze {
                        generation: *generation,
                    },
                )
            }
            Intent::Absorb {
                left,
                right,
                span,
                generation,
            } => {
                if applied_past(*left, *generation) {
                    let mut l = self.ranges[left].clone();
                    let g = (*generation).max(span.generation) + 1;
                    l.end = span.end.clone();
                    l.generation = g;
                    let change = Change::Merge {
                        left: *left,
                        right: *right,
                        span: span.clone(),
                        generation: g,
                    };
                    self.finish(change, vec![l], Some(*right), out);
                    return;
                }
                (
                    *left,
                    Admin::Merge {
                        right: *right,
                        span: span.clone(),
                        generation: *generation,
                    },
                )
            }
        };
        if self.now < self.retry_at {
            return;
        }
        let Some(&to) = self.reporter.get(&range) else {
            return;
        };
        self.retry_at = self.now + self.timing.retry;
        out.push(Action::Send(
            to,
            Control::Admin {
                range,
                command: admin.encode(),
            },
        ));
    }

    /// A change done: recorded in the history, the ranges written as it
    /// left them (`gone` removed), the intent removed.
    fn finish(
        &mut self,
        change: Change,
        ranges: Vec<Descriptor>,
        gone: Option<GroupId>,
        out: &mut Vec<Action>,
    ) {
        let mut writes = vec![
            (
                record(HISTORY, Some(self.history.len() as u64)),
                Some(encode_change(&change)),
            ),
            (record(INTENT, None), None),
        ];
        for d in ranges {
            writes.push((record(RANGE, Some(d.id)), Some(d.encode())));
            self.ranges.insert(d.id, d);
        }
        if let Some(g) = gone {
            writes.push((record(RANGE, Some(g)), None));
            self.ranges.remove(&g);
            self.reports.remove(&g);
            self.reporter.remove(&g);
            self.frozen.remove(&g);
        }
        self.history.push(change);
        self.intent = None;
        out.push(self.write(writes));
    }

    /// The ranges merged away, as recorded.
    pub fn merged(&self) -> BTreeSet<GroupId> {
        self.history
            .iter()
            .filter_map(|c| match c {
                Change::Merge { right, .. } => Some(*right),
                Change::Split { .. } => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_kv::{Database, Kv as _, Options, TxnOptions};

    fn desc(id: GroupId, start: &[u8], end: Option<&[u8]>) -> Descriptor {
        Descriptor {
            id,
            start: start.to_vec(),
            end: end.map(<[u8]>::to_vec),
            generation: 0,
            sticky: false,
            forced: false,
        }
    }

    /// A store holding a new cluster's records: the system range and two
    /// clients' ranges.
    fn store() -> Database {
        let db = Database::open_in_memory(Options::in_memory()).unwrap();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let ranges = [
            system_desc(),
            desc(2, &[1], Some(&[5])),
            desc(3, &[5], None),
        ];
        for (k, v) in initial_records(77, &ranges) {
            t.put(&k, &v).unwrap();
        }
        t.commit().unwrap();
        db
    }

    fn load(db: &Database) -> Driver {
        let t = db.begin(TxnOptions::read_only()).unwrap();
        Driver::load(
            t.as_ref(),
            1,
            9,
            Timing {
                suspect_after: 10,
                dead_after: 50,
                retry: 5,
            },
        )
        .unwrap()
    }

    /// A write the driver asked for, applied to the store as the system
    /// range would.
    fn apply(db: &Database, a: &Action) {
        let Action::Write(cmd) = a else {
            panic!("not a write: {a:?}")
        };
        let Some(Command {
            op: Op::Batch { writes },
            ..
        }) = Command::decode(cmd)
        else {
            panic!("not a batch")
        };
        let mut t = db.begin(TxnOptions::default()).unwrap();
        for (k, v) in writes {
            match v {
                Some(v) => t.put(&k, &v).unwrap(),
                None => t.delete(&k).unwrap(),
            }
        }
        t.commit().unwrap();
    }

    fn heartbeat(node: NodeId, led: Vec<Report>, frozen: Vec<(GroupId, u64)>) -> Heartbeat {
        Heartbeat {
            node,
            cluster: 0,
            address: node.to_be_bytes().to_vec(),
            locality: Vec::new(),
            history_len: 0,
            led,
            frozen,
        }
    }

    fn report(d: &Descriptor, frozen: bool) -> Report {
        Report {
            range: d.id,
            term: 3,
            desc: d.clone(),
            frozen,
            voters: vec![1, 2, 3],
            learners: Vec::new(),
            changing: false,
        }
    }

    /// Its one write, done: proposed at `index`, applied there.
    fn written(d: &mut Driver, db: &Database, out: &[Action], index: Index) {
        assert_eq!(out.len(), 1, "{out:?}");
        apply(db, &out[0]);
        d.proposed(index);
        assert!(d.tick(index - 1).is_empty(), "nothing before it applies");
    }

    #[test]
    fn records_round_trip() {
        let c = ClusterRecord {
            id: 5,
            next_range: 9,
        };
        assert_eq!(ClusterRecord::decode(&c.encode()), Some(c));
        let n = NodeRecord {
            address: b"10.0.0.1:20035".to_vec(),
            locality: b"region=eu".to_vec(),
            state: NodeState::Decommissioning,
        };
        assert_eq!(NodeRecord::decode(&n.encode()), Some(n));
        for c in [
            Change::Split {
                left: 2,
                right: 4,
                generation: 1,
            },
            Change::Merge {
                left: 2,
                right: 4,
                span: desc(4, &[3], None),
                generation: 3,
            },
        ] {
            assert_eq!(decode_change(&encode_change(&c)), Some(c));
        }
        for i in [
            Intent::Split {
                left: 2,
                at: vec![3],
                right: 4,
                generation: 0,
            },
            Intent::Freeze {
                left: 2,
                right: 3,
                generation: 1,
            },
            Intent::Absorb {
                left: 2,
                right: 3,
                span: desc(3, &[5], None),
                generation: 1,
            },
        ] {
            assert_eq!(Intent::decode(&i.encode()), Some(i));
        }
    }

    /// A node unknown is registered; one of another cluster, or naming
    /// another's id, is refused.  A node unheard turns suspect, then dead.
    #[test]
    fn nodes_join_and_fall_silent() {
        let db = store();
        let mut d = load(&db);
        assert_eq!(d.cluster(), 77);
        let ack = d.heartbeat(heartbeat(4, Vec::new(), Vec::new()));
        assert!(!ack.refused);
        assert_eq!(ack.cluster, 77);
        let out = d.tick(0);
        written(&mut d, &db, &out, 1);
        assert_eq!(load(&db).nodes()[&4].state, NodeState::Active);
        let mut other = heartbeat(4, Vec::new(), Vec::new());
        other.address = b"elsewhere".to_vec();
        assert!(d.heartbeat(other).refused, "its id another node's");
        let mut stranger = heartbeat(5, Vec::new(), Vec::new());
        stranger.cluster = 78;
        assert!(d.heartbeat(stranger).refused, "of another cluster");
        assert_eq!(d.liveness(4), Liveness::Live);
        for _ in 0..10 {
            d.tick(1);
        }
        assert_eq!(d.liveness(4), Liveness::Suspect);
        d.heartbeat(heartbeat(4, Vec::new(), Vec::new()));
        assert_eq!(d.liveness(4), Liveness::Live);
        for _ in 0..50 {
            d.tick(1);
        }
        assert_eq!(d.liveness(4), Liveness::Dead);
    }

    /// A split: its intent written first, the command sent to the
    /// range's leader (again after a while), and once reported applied,
    /// the history and the ranges written, the intent removed.  A driver
    /// loaded meanwhile carries it on.
    #[test]
    fn a_split_runs_through_its_intent() {
        let db = store();
        let mut d = load(&db);
        let left = desc(2, &[1], Some(&[5]));
        d.heartbeat(heartbeat(2, vec![report(&left, false)], Vec::new()));
        let out = d.tick(0);
        written(&mut d, &db, &out, 1); // node 2 registered
        d.request(Request::Split {
            range: 2,
            at: vec![3],
        });
        let out = d.tick(1);
        written(&mut d, &db, &out, 2);
        let intent = Intent::Split {
            left: 2,
            at: vec![3],
            right: 4,
            generation: 0,
        };
        assert_eq!(d.intent(), Some(&intent));
        // A driver elected now finds it.
        assert_eq!(load(&db).intent(), Some(&intent));
        let admin = Control::Admin {
            range: 2,
            command: Admin::Split {
                at: vec![3],
                right: 4,
                voters: vec![1, 2, 3],
                generation: 0,
            }
            .encode(),
        };
        assert_eq!(d.tick(2), vec![Action::Send(2, admin.clone())]);
        for _ in 0..4 {
            assert!(d.tick(2).is_empty(), "not again before the retry");
        }
        assert_eq!(d.tick(2), vec![Action::Send(2, admin)]);
        // Reported applied.
        let mut l = left.clone();
        l.end = Some(vec![3]);
        l.generation = 1;
        d.heartbeat(heartbeat(2, vec![report(&l, false)], Vec::new()));
        let out = d.tick(2);
        written(&mut d, &db, &out, 3);
        assert!(!d.is_idle(), "its last write not yet applied");
        assert!(d.tick(3).is_empty());
        assert!(d.is_idle());
        let after = load(&db);
        assert_eq!(after.intent(), None);
        assert_eq!(after.history(), d.history());
        assert_eq!(
            after.history(),
            &[Change::Split {
                left: 2,
                right: 4,
                generation: 1
            }]
        );
        assert_eq!(after.ranges()[&2], l);
        assert_eq!(after.ranges()[&4].start, vec![3]);
        assert_eq!(after.ranges()[&4].end, Some(vec![5]));
        // A heartbeat is answered with the history it lacks.
        let mut hb = heartbeat(3, Vec::new(), Vec::new());
        hb.history_len = 0;
        assert_eq!(d.heartbeat(hb.clone()).history.len(), 1);
        hb.history_len = 1;
        assert!(d.heartbeat(hb).history.is_empty());
    }

    /// A merge: the right range frozen, the merge proposed only once every
    /// voter reported its member frozen, then recorded.  The system range
    /// never merges.
    #[test]
    fn a_merge_waits_for_every_member_frozen() {
        let db = store();
        let mut d = load(&db);
        let (left, right) = (desc(2, &[1], Some(&[5])), desc(3, &[5], None));
        for n in [1, 2, 3] {
            d.heartbeat(heartbeat(n, Vec::new(), Vec::new()));
        }
        let mut index = 0;
        for _ in 0..3 {
            index += 1;
            let out = d.tick(index - 1);
            written(&mut d, &db, &out, index);
        }
        assert!(d.tick(index).is_empty());
        assert!(d.is_idle());
        d.request(Request::Merge { left: SYSTEM });
        assert!(d.tick(index).is_empty(), "the system range never merges");
        d.request(Request::Merge { left: 2 });
        index += 1;
        let out = d.tick(index - 1);
        written(&mut d, &db, &out, index);
        d.heartbeat(heartbeat(
            1,
            vec![report(&left, false), report(&right, false)],
            Vec::new(),
        ));
        let out = d.tick(index);
        assert!(matches!(
            &out[..],
            [Action::Send(1, Control::Admin { range: 3, .. })]
        ));
        // Frozen on its leader and one member: not yet.
        d.heartbeat(heartbeat(
            1,
            vec![report(&left, false), report(&right, true)],
            vec![(3, 0)],
        ));
        d.heartbeat(heartbeat(2, Vec::new(), vec![(3, 0)]));
        for _ in 0..10 {
            assert!(
                !d.tick(index).iter().any(|a| matches!(
                    a,
                    Action::Write(_) | Action::Send(_, Control::Admin { range: 2, .. })
                )),
                "merged before every member froze"
            );
        }
        d.heartbeat(heartbeat(3, Vec::new(), vec![(3, 0)]));
        index += 1;
        let out = d.tick(index - 1);
        written(&mut d, &db, &out, index);
        assert!(matches!(d.intent(), Some(Intent::Absorb { .. })));
        let out = d.tick(index);
        assert!(matches!(
            &out[..],
            [Action::Send(1, Control::Admin { range: 2, .. })]
        ));
        let mut l = left.clone();
        l.end = None;
        l.generation = 1;
        d.heartbeat(heartbeat(1, vec![report(&l, false)], Vec::new()));
        index += 1;
        let out = d.tick(index - 1);
        written(&mut d, &db, &out, index);
        let after = load(&db);
        assert!(!after.ranges().contains_key(&3));
        assert_eq!(after.ranges()[&2], l);
        assert_eq!(after.merged(), BTreeSet::from([3]));
    }
}
