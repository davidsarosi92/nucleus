// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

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
//! - **It evens the nodes out** (PLAN.md §M23 B2): replicas moved by
//!   count once every range is placed, leaderships handed over by count
//!   ([`Control::Lead`], Raft's leadership transfer), each when two nodes
//!   are uneven (by two and 5 %).
//!
//! - **It hands out timestamps** ([`Control::Time`]), when the cluster's
//!   come from its [`Oracle`] (PLAN.md §M21 T1, D29): below a ceiling the
//!   system range holds (`00 28 07`), raised ahead, and only when no later
//!   driver can have handed out any — while its node holds the system
//!   range's lease, or, without one, to requests that came before a round
//!   of heartbeats a majority answered (ReadIndex's argument, Raft thesis
//!   §6.4: no leader of a later term was elected before it).
//!
//! Nothing here does I/O or keeps a clock: fed heartbeats, ticks and its
//! node's wall clock, it hands out [`Action`]s.  [`crate::node::Node`] runs it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nucleus_kv::{KvTxn, Result};

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Op};
use crate::multi::GroupId;
use crate::range::{Admin, Change, Descriptor};
use crate::time::{Hybrid, Oracle, Source};
use crate::{Index, NodeId, Term};

/// The system range's group.
pub const SYSTEM: GroupId = 1;

/// Leaderships handed over at a turn, at most, to even the nodes' out.
const LEADS_AT_ONCE: usize = 8;

/// Whether a node holding `more` (replicas, leaderships) and one holding
/// `less` are uneven enough for one to be moved: by two or more (by one,
/// a move only swaps them) and by 5 % of the more (CockroachDB's band
/// around the mean), so a large cluster does not move for a little.
fn uneven(more: usize, less: usize) -> bool {
    more >= less + 2.max(more.div_ceil(20))
}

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
const RULE: u8 = 0x05;
const INTENT: u8 = 0x06;
const TIME: u8 = 0x07;
/// A range's start kept from automatic merges: the right range of a split
/// asked for (PLAN.md §M23 B3), by its id.
const KEPT: u8 = 0x08;
/// A rule's leaders' tiers (PLAN.md §M25 G2), by the rule's start — a
/// record of its own, which a node of an older release passes over.
const LEAD: u8 = 0x09;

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

/// The cluster's record's form: 2 its timestamps' source (§M21), 3 its
/// level and fence (§M29 U5).  Older ones are read.
const CLUSTER_RECORD_VERSION: u8 = 3;

/// A node's record's form: 2 its build (§M29 U5).  Older ones are read.
const NODE_RECORD_VERSION: u8 = 2;

/// The cluster's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterRecord {
    /// Its id: a node of another cluster is refused.
    pub id: u64,
    /// The next range's id.
    pub next_range: GroupId,
    /// Where its transactions' timestamps come from (PLAN.md D29).
    pub source: Source,
    /// The cluster's level (PLAN.md §M29 U5): the newest formats its
    /// nodes may write — what every gate is checked against.
    pub level: u32,
    /// The level being raised to: every active node says it heard it
    /// before the level is raised (CockroachDB's fence); `level` when
    /// none is.
    pub fence: u32,
}

impl ClusterRecord {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(CLUSTER_RECORD_VERSION);
        w.u64(self.id);
        w.u64(self.next_range);
        self.source.encode(&mut w);
        w.u32(self.level);
        w.u32(self.fence);
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        let version = r.u8()?;
        (1..=CLUSTER_RECORD_VERSION)
            .contains(&version)
            .then_some(())?;
        let id = r.u64()?;
        let next_range = r.u64()?;
        // (Before §M21: the oracle, the default.)
        let source = if version >= 2 {
            Source::decode(&mut r)?
        } else {
            Source::Oracle
        };
        // (Before §M29: level 1, the first release's formats.)
        let (level, fence) = if version >= 3 {
            (r.u32()?, r.u32()?)
        } else {
            (1, 1)
        };
        let c = Self {
            id,
            next_range,
            source,
            level,
            fence,
        };
        r.done().then_some(c)
    }
}

/// What a node's build reads and what it was told (PLAN.md §M29 U5):
/// in its heartbeats, kept in its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeBuild {
    /// Its release (`nucleus_storage::compat::pack`; 0: not said).
    pub release: u64,
    /// The newest level it reads.
    pub reads: u32,
    /// The newest fence it heard (0: none yet).
    pub knows: u32,
    /// It holds the cluster's level where it is (`--upgrade hold`).
    pub hold: bool,
}

impl Default for NodeBuild {
    /// A node of a release before builds were said: level 1.
    fn default() -> Self {
        Self {
            release: 0,
            reads: 1,
            knows: 1,
            hold: false,
        }
    }
}

impl NodeBuild {
    pub(crate) fn write(&self, w: &mut Writer) {
        w.u64(self.release);
        w.u32(self.reads);
        w.u32(self.knows);
        w.u8(u8::from(self.hold));
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            release: r.u64()?,
            reads: r.u32()?,
            knows: r.u32()?,
            hold: match r.u8()? {
                0 => false,
                1 => true,
                _ => return None,
            },
        })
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
    /// Its build, as it last said (§M29 U5).
    pub build: NodeBuild,
}

impl NodeRecord {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(NODE_RECORD_VERSION);
        w.bytes(&self.address);
        w.bytes(&self.locality);
        w.u8(match self.state {
            NodeState::Active => 0,
            NodeState::Decommissioning => 1,
            NodeState::Gone => 2,
        });
        self.build.write(&mut w);
        w.0
    }

    pub(crate) fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        let version = r.u8()?;
        (1..=NODE_RECORD_VERSION).contains(&version).then_some(())?;
        let n = Self {
            address: r.bytes()?.to_vec(),
            locality: r.bytes()?.to_vec(),
            state: match r.u8()? {
                0 => NodeState::Active,
                1 => NodeState::Decommissioning,
                2 => NodeState::Gone,
                _ => return None,
            },
            build: if version >= 2 {
                NodeBuild::read(&mut r)?
            } else {
                NodeBuild::default()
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
    /// `right`, of `generation`, being thawed: the merge given up (a
    /// member could not freeze).
    Thaw {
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
            Intent::Thaw {
                left,
                right,
                generation,
            } => {
                w.u8(4);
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
            4 => Intent::Thaw {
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

/// Where a span's replicas go: how many voters, on nodes whose locality
/// holds every tier of `require` (`region=eu`), spread as widely as the
/// nodes allow over their localities' tiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The span: from `start`…
    pub start: Vec<u8>,
    /// …to `end` (`None`: no end).
    pub end: Option<Vec<u8>>,
    /// Its ranges' voters.
    pub replicas: u8,
    /// Tiers every replica's node must stand in (`key=value` each).
    pub require: Vec<Vec<u8>>,
    /// Tiers its ranges' leaders should stand in (PLAN.md §M25 G2): a
    /// leader elsewhere hands over to a voter there (none: anywhere).
    pub lead: Vec<Vec<u8>>,
}

impl Rule {
    /// Every key's: `replicas` voters anywhere.
    pub fn everywhere(replicas: u8) -> Self {
        Self {
            start: Vec::new(),
            end: None,
            replicas,
            require: Vec::new(),
            lead: Vec::new(),
        }
    }

    /// Its records: the rule's, and its leaders' tiers' (removed when
    /// none).
    fn writes(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let lead = (!self.lead.is_empty()).then(|| {
            let mut w = Writer::default();
            w.u8(1);
            w.u32(u32::try_from(self.lead.len()).expect("few"));
            for t in &self.lead {
                w.bytes(t);
            }
            w.0
        });
        vec![(self.key(), Some(self.encode())), (self.lead_key(), lead)]
    }

    /// Its records removed.
    fn removals(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        vec![(self.key(), None), (self.lead_key(), None)]
    }

    fn lead_key(&self) -> Vec<u8> {
        let mut k = record(LEAD, None);
        k.extend_from_slice(&self.start);
        k
    }

    fn decode_lead(v: &[u8]) -> Option<Vec<Vec<u8>>> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let mut lead = Vec::new();
        for _ in 0..r.u32()? {
            lead.push(r.bytes()?.to_vec());
        }
        r.done().then_some(lead)
    }

    /// Whether a leader of `locality` stands where it wants its leaders.
    pub fn prefers(&self, locality: &[u8]) -> bool {
        let tiers = tiers(locality);
        self.lead.iter().all(|t| tiers.contains(&&t[..]))
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        match &self.end {
            Some(e) => {
                w.u8(1);
                w.bytes(e);
            }
            None => w.u8(0),
        }
        w.u8(self.replicas);
        w.u32(u32::try_from(self.require.len()).expect("few"));
        for t in &self.require {
            w.bytes(t);
        }
        w.0
    }

    fn decode(start: &[u8], v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let end = match r.u8()? {
            0 => None,
            1 => Some(r.bytes()?.to_vec()),
            _ => return None,
        };
        let replicas = r.u8()?;
        let mut require = Vec::new();
        for _ in 0..r.u32()? {
            require.push(r.bytes()?.to_vec());
        }
        r.done().then_some(Self {
            start: start.to_vec(),
            end,
            replicas,
            require,
            lead: Vec::new(),
        })
    }

    fn key(&self) -> Vec<u8> {
        let mut k = record(RULE, None);
        k.extend_from_slice(&self.start);
        k
    }

    /// Whether it covers `key`.
    fn covers(&self, key: &[u8]) -> bool {
        key >= &self.start[..] && self.end.as_ref().is_none_or(|e| key < &e[..])
    }

    /// Whether a node of `locality` may hold its replicas.
    fn admits(&self, locality: &[u8]) -> bool {
        let tiers = tiers(locality);
        self.require.iter().all(|t| tiers.contains(&&t[..]))
    }
}

/// A locality's tiers, outermost first (`region=eu,zone=a`).
fn tiers(locality: &[u8]) -> Vec<&[u8]> {
    locality
        .split(|&b| b == b',')
        .filter(|t| !t.is_empty())
        .collect()
}

/// How many of their outermost tiers two localities share.
pub(crate) fn shared(a: &[u8], b: &[u8]) -> usize {
    tiers(a)
        .iter()
        .zip(tiers(b).iter())
        .take_while(|(x, y)| x == y)
        .count()
}

/// What a range needs, as the driver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// Placed by its rule.
    Placed,
    /// To wait: not reported lately, a change under way, a learner
    /// catching up, nowhere to go.
    Wait,
    /// Its members to change to: voters, learners.
    Move(Vec<NodeId>, Vec<NodeId>),
}

/// The records a new cluster's system range starts with: the cluster
/// (its timestamps from `source`), its ranges, and one rule — `replicas`
/// voters for every key.
pub fn initial_records(
    cluster: u64,
    ranges: &[Descriptor],
    replicas: u8,
    source: Source,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let next_range = ranges.iter().map(|d| d.id).max().unwrap_or(SYSTEM) + 1;
    let mut v = vec![(
        record(CLUSTER, None),
        ClusterRecord {
            id: cluster,
            next_range,
            source,
            // The first node's build's: a new cluster at its level.
            level: nucleus_storage::compat::CLUSTER_LEVEL,
            fence: nucleus_storage::compat::CLUSTER_LEVEL,
        }
        .encode(),
    )];
    for d in ranges {
        v.push((record(RANGE, Some(d.id)), d.encode()));
    }
    let rule = Rule::everywhere(replicas);
    v.push((rule.key(), rule.encode()));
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
    /// Its learners caught up with the leader.
    pub caught_up: Vec<NodeId>,
    /// Where its members are known as of (their entry's index).
    pub members_at: Index,
    /// About how many bytes it holds, as last measured (PLAN.md §M23 B3).
    pub bytes: u64,
    /// Requests a second it served, as last measured.
    pub rate: u64,
    /// Where its leader would split it — past its size, or hot (`by_load`)
    /// — if anywhere.
    pub split_at: Option<Vec<u8>>,
    /// The split is for its load (its parts kept from merges a while).
    pub by_load: bool,
}

/// When the driver merges ranges back (PLAN.md §M23 B3; splits are its
/// ranges' leaders' to propose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Merging {
    /// Two neighbours each holding fewer bytes than this ...
    pub below_bytes: u64,
    /// ... and serving fewer requests a second than this together, are
    /// merged (`0` either: never).
    pub below_rate: u64,
    /// The parts of a split for load are kept from merges this many
    /// ticks.
    pub hold: u64,
}

impl Merging {
    /// No merges.
    pub const OFF: Self = Self {
        below_bytes: 0,
        below_rate: 0,
        hold: 0,
    };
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
    /// The version of the directory it holds (0: none).
    pub directory: u64,
    /// The nodes it has heard from since it started, each with the ticks
    /// since it last did (a packet of any kind).
    pub silent: Vec<(NodeId, u64)>,
    /// Ranges it holds a member of that knows no leader, or is no member
    /// as it knows — perhaps removed while it was away — each with where
    /// its members are known as of there.
    pub orphans: Vec<(GroupId, Index)>,
    /// Its log's syncs slow lately (PLAN.md §M23 B4): no leader, no new
    /// replica, while it is.
    pub slow: bool,
    /// Its build and the fence it heard (PLAN.md §M29 U5).
    pub build: NodeBuild,
}

/// Who is where: the nodes and the ranges with their voters, as the
/// driver last had them — what a server routes clients and messages by.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Directory {
    /// Its version: another means something changed (a new driver's
    /// differ from every one before).
    pub version: u64,
    /// The nodes.
    pub nodes: Vec<(NodeId, NodeRecord)>,
    /// The ranges.
    pub ranges: Vec<DirRange>,
}

/// A range in the [`Directory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRange {
    /// Its keys.
    pub desc: Descriptor,
    /// Its voters, as last reported (none: not yet).
    pub voters: Vec<NodeId>,
    /// The node that reported them, its leader then.
    pub leader: Option<NodeId>,
}

impl Directory {
    /// Node `n`'s address.
    pub fn address(&self, n: NodeId) -> Option<&[u8]> {
        self.nodes
            .iter()
            .find(|(id, _)| *id == n)
            .map(|(_, r)| &r.address[..])
    }

    /// The range holding `key`, and its voters.
    pub fn range_of(&self, key: &[u8]) -> Option<&DirRange> {
        self.ranges.iter().find(|r| r.desc.contains(key))
    }
}

/// The driver's answer to a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    /// The cluster's id.
    pub cluster: u64,
    /// Where its timestamps come from.
    pub source: Source,
    /// Where the history sent starts.
    pub history_from: u64,
    /// The history from there.
    pub history: Vec<Change>,
    /// The node is refused: of another cluster, or its id another's, or
    /// gone.
    pub refused: bool,
    /// The node is gone (decommissioned): no range holds it, none will.
    pub gone: bool,
    /// The directory, if the node's is not the driver's.
    pub directory: Option<Directory>,
    /// Its members to drop: the ranges' leaders reported it no member,
    /// as of the index it knew its members as of (none learned since).
    pub collect: Vec<(GroupId, Index)>,
    /// The cluster's level and the fence being raised to (§M29 U5): a
    /// node says the fence it heard; it is refused if it does
    /// not read the level.
    pub level: u32,
    #[allow(missing_docs)]
    pub fence: u32,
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
    /// Driver → a range's leader: change its members from `from` (voters,
    /// learners; ignored if they are not those, committed) to these.
    Membership {
        /// The range.
        range: GroupId,
        /// The members it is for.
        from: (Vec<NodeId>, Vec<NodeId>),
        #[allow(missing_docs)]
        voters: Vec<NodeId>,
        #[allow(missing_docs)]
        learners: Vec<NodeId>,
    },
    /// Node → driver: `count` timestamps, for its request `id` (PLAN.md
    /// §M21 T1).
    Time {
        #[allow(missing_docs)]
        id: u64,
        #[allow(missing_docs)]
        count: u32,
    },
    /// Driver → node: request `id`'s timestamps, `count` from `first` on
    /// (each unique, above every one handed out before it was asked).
    Timestamps {
        #[allow(missing_docs)]
        id: u64,
        #[allow(missing_docs)]
        first: Hybrid,
        #[allow(missing_docs)]
        count: u32,
    },
    /// Driver → a range's leader: hand its leadership to voter `to`
    /// (PLAN.md §M23 B1; ignored if it does not lead or `to` is not a
    /// voter of a settled membership).
    Lead {
        /// The range.
        range: GroupId,
        /// The voter to lead it.
        to: NodeId,
    },
    /// A node not running the driver → the sender: try there.
    NotDriver {
        /// The system range's leader, as it knows, and its address (empty:
        /// not known).
        hint: Option<(NodeId, Vec<u8>)>,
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
    /// Merge `left` with its right neighbour (dropped unless both have
    /// the same voters, nothing changing: the keys merge in place).
    Merge {
        #[allow(missing_docs)]
        left: GroupId,
    },
    /// Move every replica off node `n`, then let it go.
    Decommission(NodeId),
    /// Place the span's replicas so (the rules it overlaps cut back).
    Rule(Rule),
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
    /// The rules, by start, not overlapping.
    rules: BTreeMap<Vec<u8>, Rule>,
    intent: Option<Intent>,
    /// When each range was last reported (its tick).
    reported: BTreeMap<GroupId, u64>,
    /// When a membership change was last sent for each range.
    moved: BTreeMap<GroupId, u64>,
    /// A replica being moved to even the nodes' loads out: the range, the
    /// node taking it, and when it was sent (one at a time).
    rebalancing: Option<(GroupId, NodeId, u64)>,
    /// Leaderships being handed over to even the nodes' out: range →
    /// (from, to, when sent) — counted as done until reported or given up.
    leading: BTreeMap<GroupId, (NodeId, NodeId, u64)>,
    /// When ranges are merged back.
    merging: Merging,
    /// Splits it asked of itself (range, at), whether for load.
    auto: BTreeMap<(GroupId, Vec<u8>), bool>,
    /// Ranges whose start no automatic merge removes ([`KEPT`]).
    kept: BTreeSet<GroupId>,
    /// Ranges made by a split for load: kept from merges until (tick).
    held: BTreeMap<GroupId, u64>,
    /// Nodes whose syncs are slow, as they said (PLAN.md §M23 B4).
    slow: BTreeSet<NodeId>,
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
    /// The writes of `pending` queued so far, and applied so far (in the
    /// order queued): a change asked is in once the second reaches what
    /// the first was when it was asked ([`Driver::written`]).
    queued: u64,
    applied_writes: u64,
    /// The cluster's level as the nodes are told it: raised once the
    /// record raising it is applied (the record's in memory is raised as
    /// it is queued, so every write of it after carries it).
    told_level: u32,
    /// The level being raised to, and the write count that makes it so.
    raising: Option<(u64, u32)>,
    /// The write waiting is one of `pending`'s.
    waiting_pending: bool,
    /// When the change's admin command goes again.
    retry_at: u64,
    requests: VecDeque<Request>,
    /// Its writes' client id and number (a client a driver's term).
    seq: u64,
    /// Changes to the directory so far.
    changes: u64,
    /// Each node's measures of the others' silence, and when it sent them.
    silence: BTreeMap<NodeId, (u64, Vec<(NodeId, u64)>)>,
    /// The timestamp oracle, if the cluster's timestamps come from it.
    oracle: Option<Oracle>,
    /// The ceiling the write waiting persists, if it is one.
    ceiling_write: Option<Hybrid>,
    /// Requests for timestamps not answered yet: from, id, count, and the
    /// confirmation of its leadership that covers it (one asked after it
    /// came).
    time_asked: VecDeque<(NodeId, u64, u32, u64)>,
    /// Confirmations of its leadership asked so far (rounds of
    /// heartbeats), and the highest confirmed.
    confirms: u64,
    confirmed: u64,
    /// The confirmation out, and when (its tick) it was asked.
    confirming: Option<(u64, u64)>,
    /// Its node's wall clock, microseconds since the Unix epoch.
    wall: u64,
    /// Its node holds the system range's lease.
    leased: bool,
}

/// Requests for timestamps kept waiting at most (the oldest dropped: its
/// node asks again).
const TIME_ASKED_MAX: usize = 4096;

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
        let mut rules = BTreeMap::new();
        for (k, v) in scan(RULE)? {
            let start = &k[PREFIX.len() + 1..];
            rules.insert(
                start.to_vec(),
                Rule::decode(start, &v).ok_or_else(|| corrupt("rule"))?,
            );
        }
        for (k, v) in scan(LEAD)? {
            let start = &k[PREFIX.len() + 1..];
            if let Some(r) = rules.get_mut(start) {
                r.lead = Rule::decode_lead(&v).ok_or_else(|| corrupt("rule's leaders"))?;
            }
        }
        let mut kept = BTreeSet::new();
        for (k, _) in scan(KEPT)? {
            kept.insert(id_of(&k)?);
        }
        let intent = t
            .get(&record(INTENT, None))?
            .map(|v| Intent::decode(&v).ok_or_else(|| corrupt("intent")))
            .transpose()?;
        let ceiling = t
            .get(&record(TIME, None))?
            .map(|v| Oracle::decode_ceiling(&v).ok_or_else(|| corrupt("time")))
            .transpose()?
            .unwrap_or(Hybrid::ZERO);
        let oracle =
            (cluster.source == Source::Oracle).then(|| Oracle::start(ceiling, Oracle::WINDOW));
        let cluster_level = cluster.level;
        Ok(Self {
            node,
            term,
            timing,
            cluster,
            nodes,
            history,
            ranges,
            rules,
            intent,
            reported: BTreeMap::new(),
            moved: BTreeMap::new(),
            rebalancing: None,
            leading: BTreeMap::new(),
            merging: Merging::OFF,
            auto: BTreeMap::new(),
            kept,
            held: BTreeMap::new(),
            slow: BTreeSet::new(),
            heard: BTreeMap::new(),
            reports: BTreeMap::new(),
            reporter: BTreeMap::new(),
            frozen: BTreeMap::new(),
            now: 0,
            waiting: None,
            pending: VecDeque::new(),
            queued: 0,
            applied_writes: 0,
            told_level: cluster_level,
            raising: None,
            waiting_pending: false,
            retry_at: 0,
            requests: VecDeque::new(),
            seq: 0,
            changes: 0,
            silence: BTreeMap::new(),
            oracle,
            ceiling_write: None,
            time_asked: VecDeque::new(),
            confirms: 0,
            confirmed: 0,
            confirming: None,
            wall: 0,
            leased: false,
        })
    }

    /// Its node's wall clock (microseconds since the Unix epoch), and
    /// whether its node holds the system range's lease: set before each
    /// turn and each request for timestamps.
    pub fn clock(&mut self, wall: u64, leased: bool) {
        self.wall = wall;
        self.leased = leased;
    }

    /// Where the cluster's timestamps come from.
    pub fn source(&self) -> Source {
        self.cluster.source
    }

    /// The oracle, if the cluster's timestamps come from it.
    pub fn oracle(&self) -> Option<&Oracle> {
        self.oracle.as_ref()
    }

    /// `count` timestamps asked by node `from` for its request `id`: the
    /// answer now, or later from [`Driver::tick`] (while its node holds no
    /// lease, or the ceiling is being raised).  Nothing if the cluster's
    /// timestamps do not come from the oracle.
    pub fn time(&mut self, from: NodeId, id: u64, count: u32) -> Option<Control> {
        self.oracle.as_ref()?;
        if self.time_asked.is_empty()
            && self.leased
            && let Some(c) = self.grant(id, count)
        {
            return Some(c);
        }
        if self.time_asked.len() >= TIME_ASKED_MAX {
            self.time_asked.pop_front();
        }
        self.time_asked
            .push_back((from, id, count, self.confirms + 1));
        None
    }

    /// Requests for timestamps wait.
    pub fn time_waiting(&self) -> bool {
        !self.time_asked.is_empty()
    }

    /// A confirmation of its leadership to ask its node for (a round of
    /// heartbeats, [`crate::Raft::read_index`]): requests wait for one,
    /// none is out (or the last was asked long ago — lost).
    pub fn wants_confirmation(&mut self) -> Option<u64> {
        let needed = self
            .time_asked
            .iter()
            .any(|&(.., covered_by)| covered_by > self.confirmed);
        if self.leased || !needed {
            return None;
        }
        if self
            .confirming
            .is_some_and(|(_, at)| self.now < at + self.timing.retry)
        {
            return None;
        }
        self.confirms += 1;
        self.confirming = Some((self.confirms, self.now));
        Some(self.confirms)
    }

    /// Confirmation `k` came: a majority answered a round of heartbeats
    /// sent after it was asked.
    pub fn confirmed(&mut self, k: u64) {
        self.confirmed = self.confirmed.max(k);
        if self.confirming.is_some_and(|(c, _)| c <= k) {
            self.confirming = None;
        }
    }

    fn grant(&mut self, id: u64, count: u32) -> Option<Control> {
        let first = self.oracle.as_mut()?.grant(u64::from(count), self.wall)?;
        Some(Control::Timestamps {
            id,
            first,
            count: count.max(1),
        })
    }

    /// The requests waiting answered, in order, as far as they can be.
    fn serve_time(&mut self, out: &mut Vec<Action>) {
        while let Some(&(from, id, count, covered_by)) = self.time_asked.front() {
            if !self.leased && covered_by > self.confirmed {
                break;
            }
            let Some(c) = self.grant(id, count) else {
                break;
            };
            self.time_asked.pop_front();
            out.push(Action::Send(from, c));
        }
    }

    /// The term of the system range it leads in.
    pub fn term(&self) -> Term {
        self.term
    }

    /// The last of its commands' numbers.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Its commands numbered after `seq`: a driver made again in the term
    /// of one before it on this node (that one's proposal refused, its
    /// leadership being handed over) is the same client to the system
    /// range, whose numbers it must go on from — else its writes are taken
    /// for that one's, already applied, and dropped (found by the
    /// simulator: a timestamp ceiling never written, §M23 B1).
    pub fn continue_after(&mut self, seq: u64) {
        self.seq = self.seq.max(seq);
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

    /// Node `n`'s liveness.  A driver just elected has heard no one: a
    /// node it has not heard is suspect — neither a place for a replica
    /// nor yet dead — until it has been unheard as long as one dead.
    ///
    /// Silence is measured by every node too — ticks since it last had a
    /// packet from each node it hears from — and sent in its heartbeats:
    /// a driver just elected knows how long a node has been silent from
    /// those measures (else it could not find one dead until `dead_after`
    /// of its own, and drivers following each other faster than that
    /// would never), and a node any of them heard lately is not dead.
    pub fn liveness(&self, n: NodeId) -> Liveness {
        let own = self.heard.get(&n).map(|&at| self.now - at);
        if own.is_some_and(|s| s < self.timing.suspect_after) {
            return Liveness::Live;
        }
        // The least silence measured: by this driver, and by the nodes
        // heard from lately (theirs aged since they said).
        let measured = self
            .silence
            .iter()
            .filter(|&(&r, &(at, _))| r != n && self.now - at < self.timing.suspect_after)
            .filter_map(|(_, (at, silent))| {
                silent
                    .iter()
                    .find(|(m, _)| *m == n)
                    .map(|(_, s)| s + (self.now - at))
            })
            .chain(own)
            .min();
        // None measured: silent at least since this driver started.
        let silence = measured.unwrap_or(self.now);
        if silence >= self.timing.dead_after {
            Liveness::Dead
        } else {
            Liveness::Suspect
        }
    }

    /// The leader of range `g`, as reported.
    pub fn leader_of(&self, g: GroupId) -> Option<NodeId> {
        self.reporter.get(&g).copied()
    }

    /// A change asked: run when the ones before are done (a
    /// decommission or a rule written at once).
    pub fn request(&mut self, r: Request) {
        match r {
            Request::Decommission(n) => {
                let Some(rec) = self.nodes.get_mut(&n) else {
                    return;
                };
                if rec.state == NodeState::Active {
                    self.changes += 1;
                    rec.state = NodeState::Decommissioning;
                    let v = rec.encode();
                    self.queue(vec![(record(NODE, Some(n)), Some(v))]);
                }
            }
            Request::Rule(rule) => {
                // The rules it overlaps cut back to what it leaves.
                let mut writes = Vec::new();
                let overlapping: Vec<Rule> = self
                    .rules
                    .values()
                    .filter(|o| {
                        o.end.as_ref().is_none_or(|e| *e > rule.start)
                            && rule.end.as_ref().is_none_or(|e| o.start < *e)
                    })
                    .cloned()
                    .collect();
                for o in overlapping {
                    self.rules.remove(&o.start);
                    writes.extend(o.removals());
                    if o.start < rule.start {
                        let mut left = o.clone();
                        left.end = Some(rule.start.clone());
                        writes.extend(left.writes());
                        self.rules.insert(left.start.clone(), left);
                    }
                    if let Some(end) = &rule.end
                        && o.end.as_ref().is_none_or(|e| e > end)
                    {
                        let mut right = o.clone();
                        right.start = end.clone();
                        writes.extend(right.writes());
                        self.rules.insert(right.start.clone(), right);
                    }
                }
                // (A key removed and written again in one batch: the
                // last write wins.)
                writes.extend(rule.writes());
                self.rules.insert(rule.start.clone(), rule);
                self.queue(writes);
            }
            r => self.requests.push_back(r),
        }
    }

    /// The rules, by start.
    pub fn rules(&self) -> &BTreeMap<Vec<u8>, Rule> {
        &self.rules
    }

    /// A heartbeat taken in: the node registered if new (refused if of
    /// another cluster, or its id another node's), its reports kept.
    pub fn heartbeat(&mut self, hb: Heartbeat) -> Ack {
        let (node, orphans) = (hb.node, hb.orphans.clone());
        let gone = hb.cluster == self.cluster.id
            && self
                .nodes
                .get(&hb.node)
                .is_some_and(|n| n.state == NodeState::Gone);
        // A node whose build does not read the cluster's level — what
        // the others may write — is refused, joining or back (§M29 U5:
        // Kafka's and CockroachDB's fencing of an old binary).
        let too_old = hb.build.reads < self.cluster.level.max(self.told_level);
        let refused = gone
            || too_old
            || (hb.cluster != 0 && hb.cluster != self.cluster.id)
            || self
                .nodes
                .get(&hb.node)
                .is_some_and(|n| n.address != hb.address);
        if refused {
            return Ack {
                cluster: self.cluster.id,
                source: self.cluster.source,
                history_from: 0,
                history: Vec::new(),
                refused,
                gone,
                directory: None,
                collect: Vec::new(),
                level: self.cluster.level.max(self.told_level),
                fence: self.cluster.fence,
            };
        }
        match self.nodes.get_mut(&hb.node) {
            None => {
                let rec = NodeRecord {
                    address: hb.address.clone(),
                    locality: hb.locality.clone(),
                    state: NodeState::Active,
                    build: hb.build,
                };
                self.queue(vec![(record(NODE, Some(hb.node)), Some(rec.encode()))]);
                self.nodes.insert(hb.node, rec);
                self.changes += 1;
            }
            // Its build or the fence it holds changed: kept (what holds
            // the level back is read from the records).
            Some(n) if n.build != hb.build && n.state != NodeState::Gone => {
                n.build = hb.build;
                let v = n.encode();
                self.queue(vec![(record(NODE, Some(hb.node)), Some(v))]);
                self.changes += 1;
            }
            Some(_) => {}
        }
        self.heard.insert(hb.node, self.now);
        if hb.slow {
            if self.slow.insert(hb.node) {
                self.changes += 1;
            }
        } else {
            self.slow.remove(&hb.node);
        }
        self.silence.insert(hb.node, (self.now, hb.silent));
        for r in hb.led {
            let newer = self.reports.get(&r.range).is_none_or(|o| {
                r.term > o.term || (r.term == o.term && r.desc.generation >= o.desc.generation)
            });
            if newer {
                let old = self.reports.get(&r.range);
                if old.is_none_or(|o| o.voters != r.voters)
                    || self.reporter.get(&r.range) != Some(&hb.node)
                {
                    self.changes += 1;
                }
                // Its members changed, or a learner caught up: the change
                // sent is done (or another was), the next one not held
                // back for the retry's wait.
                if old.is_some_and(|o| {
                    (&o.voters, &o.learners, o.changing, &o.caught_up)
                        != (&r.voters, &r.learners, r.changing, &r.caught_up)
                }) {
                    self.moved.remove(&r.range);
                }
                self.reporter.insert(r.range, hb.node);
                self.reported.insert(r.range, self.now);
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
        let collect: Vec<(GroupId, Index)> = orphans
            .into_iter()
            .filter(|&(g, at)| self.collectable(node, g, at))
            .collect();
        let from = hb.history_len.min(self.history.len() as u64);
        Ack {
            cluster: self.cluster.id,
            source: self.cluster.source,
            history_from: from,
            history: self.history[from as usize..].to_vec(),
            refused: false,
            gone: false,
            directory: (hb.directory != self.version()).then(|| self.directory()),
            collect,
            level: self.told_level,
            fence: self.cluster.fence,
        }
    }

    /// The directory's version: its term's, and the changes since.
    fn version(&self) -> u64 {
        (self.term << 32) | (self.changes & 0xffff_ffff)
    }

    /// Who is where, now.
    pub fn directory(&self) -> Directory {
        Directory {
            version: self.version(),
            nodes: self.nodes.iter().map(|(&n, r)| (n, r.clone())).collect(),
            ranges: self
                .ranges
                .values()
                .map(|d| DirRange {
                    desc: d.clone(),
                    voters: self
                        .reports
                        .get(&d.id)
                        .map(|r| r.voters.clone())
                        .unwrap_or_default(),
                    leader: self.reporter.get(&d.id).copied(),
                })
                .collect(),
        }
    }

    /// A write queued, after those before it.
    fn queue(&mut self, writes: Vec<(Vec<u8>, Option<Vec<u8>>)>) {
        self.queued += 1;
        self.pending.push_back(writes);
    }

    /// Where the writes queued so far stand: this driver's term, and how
    /// many it queued — a change asked now ([`request`](Self::request))
    /// is written once [`written`](Self::written) reaches that count
    /// under the same term (a decommission answered before then was lost
    /// when the driver moved: its node's record never written, gh #46's
    /// CI run).
    pub fn queued(&self) -> (Term, u64) {
        (self.term, self.queued)
    }

    /// How many of the writes queued are applied in the system range.
    pub fn written(&self) -> u64 {
        self.applied_writes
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
        let mut out = Vec::new();
        self.place(&mut out);
        if self.waiting.is_some_and(|i| applied >= i) {
            self.waiting = None;
            if std::mem::take(&mut self.waiting_pending) {
                self.applied_writes += 1;
            }
            if let (Some(c), Some(o)) = (self.ceiling_write.take(), self.oracle.as_mut()) {
                o.raised(c);
            }
        }
        self.serve_time(&mut out);
        if self.waiting.is_some() {
            return out;
        }
        // A ceiling first: requests may be waiting on it.
        if let Some(c) = self.oracle.as_mut().and_then(|o| o.due(self.wall)) {
            self.ceiling_write = Some(c);
            out.push(self.write(vec![(record(TIME, None), Some(Oracle::encode_ceiling(c)))]));
            return out;
        }
        self.retire();
        self.finalize();
        if let Some(writes) = self.pending.pop_front() {
            self.waiting_pending = true;
            out.push(self.write(writes));
            return out;
        }
        if self.intent.is_none() {
            // Mixed releases (§M29 U5): no split or merge of its own
            // until the upgrade is done (TiDB's and Cassandra's rule).
            if self.requests.is_empty() && !self.mixed() {
                self.reshape();
            }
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

    /// The ranges whose start no automatic merge removes (the right
    /// ranges of splits asked for).
    pub fn kept(&self) -> &BTreeSet<GroupId> {
        &self.kept
    }

    /// When ranges are merged back (by default never).
    pub fn set_merging(&mut self, m: Merging) {
        self.merging = m;
    }

    /// A split or a merge it asks of itself (PLAN.md §M23 B3), if one is
    /// due: a range whose leader reported where to split it — past its
    /// size, or hot — split there; else two neighbours small and cold,
    /// on the same voters, merged — unless the right one's start was
    /// split for by request ([`KEPT`]) or either is a part of a split for
    /// load still held.  (TiKV's split checker and PD's merges,
    /// CockroachDB's split and merge queues.)
    fn reshape(&mut self) {
        let now = self.now;
        self.held.retain(|_, &mut until| until > now);
        let fresh = |g: GroupId| {
            self.reported
                .get(&g)
                .is_some_and(|&at| now - at < self.timing.suspect_after)
        };
        let split = self.reports.values().find_map(|r| {
            let at = r.split_at.clone()?;
            (r.range != SYSTEM && !r.frozen && fresh(r.range) && self.ranges.contains_key(&r.range))
                .then_some((r.range, at, r.by_load))
        });
        if let Some((range, at, by_load)) = split {
            self.auto.insert((range, at.clone()), by_load);
            self.requests.push_back(Request::Split { range, at });
            return;
        }
        // A rule's edge inside a range (PLAN.md §M25 G1): split there, so
        // each range is one rule's (and kept: asked for, not by size).
        if self.requests.is_empty()
            && let Some((range, at)) = self.rule_edge()
        {
            self.requests.push_back(Request::Split { range, at });
            return;
        }
        let m = self.merging;
        if m.below_bytes == 0 || m.below_rate == 0 {
            return;
        }
        let small = |g: GroupId| {
            fresh(g)
                && !self.held.contains_key(&g)
                && self
                    .reports
                    .get(&g)
                    .is_some_and(|r| !r.frozen && r.split_at.is_none() && r.bytes < m.below_bytes)
        };
        let rate = |g: GroupId| self.reports.get(&g).map_or(u64::MAX, |r| r.rate);
        let merge = self.ranges.values().find_map(|l| {
            let r = self
                .ranges
                .values()
                .find(|d| l.end.as_ref() == Some(&d.start))?;
            (l.id != SYSTEM
                && r.id != SYSTEM
                && !self.kept.contains(&r.id)
                && small(l.id)
                && small(r.id)
                && rate(l.id).saturating_add(rate(r.id)) < m.below_rate
                && self.colocated(l.id, r.id))
            .then_some(l.id)
        });
        if let Some(left) = merge {
            self.requests.push_back(Request::Merge { left });
        }
    }

    /// A range a rule's edge falls inside, and the edge (none of the
    /// system range's).
    fn rule_edge(&self) -> Option<(GroupId, Vec<u8>)> {
        let edges = self
            .rules
            .values()
            .flat_map(|r| std::iter::once(r.start.clone()).chain(r.end.clone()));
        for at in edges {
            let inside = self
                .ranges
                .values()
                .find(|d| d.id != SYSTEM && d.start < at && d.end.as_ref().is_none_or(|e| at < *e));
            if let Some(d) = inside {
                return Some((d.id, at));
            }
        }
        None
    }

    /// The next change asked begun: its intent written (a split's new
    /// range numbered with it).
    fn begin(&mut self, out: &mut Vec<Action>) {
        while let Some(r) = self.requests.pop_front() {
            let intent = match r {
                // (Done when asked, never queued.)
                Request::Decommission(_) | Request::Rule(_) => continue,
                Request::Split { range, at } => {
                    let Some(d) = self.ranges.get(&range) else {
                        continue;
                    };
                    // (Its members steady: a split's right range takes
                    // the voters as reported.)
                    let steady = self
                        .reports
                        .get(&range)
                        .is_some_and(|r| !r.changing && r.learners.is_empty());
                    if range == SYSTEM
                        || !steady
                        || at <= d.start
                        || d.end.as_ref().is_some_and(|e| at >= *e)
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
                    if left == SYSTEM || r.id == SYSTEM || !self.colocated(left, r.id) {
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
                    let mut extra = Vec::new();
                    match self.auto.remove(&(*left, at.clone())) {
                        // Asked for (or by a driver before): kept.
                        None => {
                            extra.push((record(KEPT, Some(*right)), Some(Vec::new())));
                            self.kept.insert(*right);
                        }
                        Some(true) => {
                            let until = self.now + self.merging.hold;
                            self.held.insert(*left, until);
                            self.held.insert(*right, until);
                        }
                        Some(false) => {}
                    }
                    self.finish_with(change, vec![l, r], None, extra, out);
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
                // A member that cannot freeze — its node dead or leaving
                // — would hold the merge, and the range frozen, forever:
                // given up (CockroachDB's merge aborts so).
                let rule = self.rule_of(*right);
                if report.voters.iter().any(|&v| !self.fit(v, &rule)) {
                    let next = Intent::Thaw {
                        left: *left,
                        right: *right,
                        generation: *generation,
                    };
                    out.push(self.write(vec![(record(INTENT, None), Some(next.encode()))]));
                    self.intent = Some(next);
                    self.retry_at = 0;
                    return;
                }
                let frozen = self.frozen.get(right);
                let all = !report.changing
                    && report
                        .voters
                        .iter()
                        .all(|v| frozen.is_some_and(|f| f.get(v) == Some(generation)));
                if all
                    && report.frozen
                    && report.desc.generation == *generation
                    && self.colocated(*left, *right)
                {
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
            Intent::Thaw {
                right, generation, ..
            } => {
                if applied_past(*right, *generation) {
                    // Thawed: its generation past.
                    let mut d = self.ranges[right].clone();
                    d.generation = generation + 1;
                    let writes = vec![
                        (record(INTENT, None), None),
                        (record(RANGE, Some(*right)), Some(d.encode())),
                    ];
                    self.ranges.insert(*right, d);
                    self.intent = None;
                    self.changes += 1;
                    out.push(self.write(writes));
                    return;
                }
                (
                    *right,
                    Admin::Unfreeze {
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
        self.finish_with(change, ranges, gone, Vec::new(), out);
    }

    /// [`finish`](Self::finish), `extra` written with it.
    fn finish_with(
        &mut self,
        change: Change,
        ranges: Vec<Descriptor>,
        gone: Option<GroupId>,
        extra: Vec<(Vec<u8>, Option<Vec<u8>>)>,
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
        writes.extend(extra);
        if let Some(g) = gone {
            writes.push((record(RANGE, Some(g)), None));
            if self.kept.remove(&g) {
                writes.push((record(KEPT, Some(g)), None));
            }
            self.held.remove(&g);
            self.ranges.remove(&g);
            self.reports.remove(&g);
            self.reporter.remove(&g);
            self.reported.remove(&g);
            self.moved.remove(&g);
            self.frozen.remove(&g);
        }
        self.history.push(change);
        self.intent = None;
        self.changes += 1;
        out.push(self.write(writes));
    }

    /// Whether ranges `a` and `b` have the same voters, as reported,
    /// nothing changing on either: a merge takes the keys in place.
    fn colocated(&self, a: GroupId, b: GroupId) -> bool {
        let steady = |g: GroupId| {
            self.reports
                .get(&g)
                .filter(|r| !r.changing && r.learners.is_empty())
                .map(|r| {
                    let mut v = r.voters.clone();
                    v.sort_unstable();
                    v
                })
        };
        steady(a).is_some_and(|v| Some(v) == steady(b))
    }

    /// The rule of range `g`: the one covering its start (none: one
    /// voter, anywhere).
    pub fn rule_of(&self, g: GroupId) -> Rule {
        self.ranges
            .get(&g)
            .and_then(|d| {
                self.rules
                    .range(..=d.start.clone())
                    .next_back()
                    .map(|(_, r)| r)
                    .filter(|r| r.covers(&d.start))
            })
            .cloned()
            .unwrap_or_else(|| Rule::everywhere(1))
    }

    /// Whether node `n` may keep or take a replica under `rule`: active,
    /// not dead, where the rule wants it.
    fn fit(&self, n: NodeId, rule: &Rule) -> bool {
        self.nodes.get(&n).is_some_and(|r| {
            r.state == NodeState::Active
                && self.liveness(n) != Liveness::Dead
                && rule.admits(&r.locality)
        })
    }

    /// How badly node `n` fits: the worst first (dead, then leaving, then
    /// misplaced).
    fn misfit(&self, n: NodeId) -> u8 {
        match self.nodes.get(&n) {
            None => 4,
            Some(_) if self.liveness(n) == Liveness::Dead => 3,
            Some(r) if r.state != NodeState::Active => 2,
            Some(_) => 1,
        }
    }

    /// The replicas each node holds, as reported.
    fn replica_counts(&self) -> BTreeMap<NodeId, usize> {
        let mut load = BTreeMap::new();
        for r in self.reports.values() {
            for n in r.voters.iter().chain(&r.learners) {
                *load.entry(*n).or_default() += 1;
            }
        }
        load
    }

    /// How much node `n`'s locality shares with `others`' (lower: more
    /// diverse).
    fn crowding(&self, n: NodeId, others: &[NodeId]) -> usize {
        let loc = |n: NodeId| self.nodes.get(&n).map_or(&[][..], |r| &r.locality[..]);
        others
            .iter()
            .filter(|&&o| o != n)
            .map(|&o| shared(loc(n), loc(o)))
            .sum()
    }

    /// Where a new replica of a range goes, beside `keep`, not on
    /// `members`: a node that fits, live (not suspect), not slow unless
    /// no other is, the most diverse from `keep`, then the least loaded
    /// (CockroachDB's allocator ranks so: constraints, diversity, then
    /// range counts).
    fn target(
        &self,
        rule: &Rule,
        keep: &[NodeId],
        members: &[NodeId],
        load: &BTreeMap<NodeId, usize>,
    ) -> Option<NodeId> {
        self.nodes
            .keys()
            .copied()
            .filter(|n| {
                !members.contains(n) && self.fit(*n, rule) && self.liveness(*n) == Liveness::Live
            })
            .min_by_key(|&n| {
                let release = |n: NodeId| self.nodes.get(&n).map_or(0, |r| r.build.release);
                (
                    // While releases are mixed, a node older than one of
                    // the range's last (§M29 U5, Elasticsearch's rule: a
                    // newer node's copy not sent to an older one) — a
                    // replica there rather than none: before the level
                    // is raised, every node reads what the others write.
                    keep.iter().any(|&k| release(k) > release(n)),
                    // A slow node last (§M23 B4): a replica there rather
                    // than none.
                    self.slow.contains(&n),
                    self.crowding(n, keep),
                    load.get(&n).copied().unwrap_or(0),
                    n,
                )
            })
    }

    /// What range `g` needs, from its latest report.
    pub fn placement(&self, g: GroupId) -> Placement {
        let fresh = self
            .reported
            .get(&g)
            .is_some_and(|&at| self.now - at < self.timing.suspect_after);
        let Some(r) = self.reports.get(&g).filter(|_| fresh) else {
            // Not heard of lately: unknown.
            return Placement::Wait;
        };
        if r.changing {
            return Placement::Wait;
        }
        let rule = self.rule_of(g);
        let want = usize::from(rule.replicas.max(1));
        let voters = &r.voters;
        // The worst-placed voter, if one is to go.
        let bad = voters
            .iter()
            .copied()
            .filter(|&v| !self.fit(v, &rule))
            .max_by_key(|&v| (self.misfit(v), v));
        if let Some(&l) = r.learners.first() {
            if !self.fit(l, &rule) {
                return Placement::Move(voters.clone(), Vec::new());
            }
            if !r.caught_up.contains(&l) {
                return Placement::Wait;
            }
            let mut v = voters.clone();
            if let Some(b) = bad {
                v.retain(|&x| x != b);
            } else if voters.len() >= want
                && self.lead_home(&rule, voters).is_none()
                && rule.prefers(self.locality(l))
            {
                // Where its rule wants its leader, which no voter is
                // (§M25 G2): in the place of the most crowded voter.
                let w = self.most_crowded(voters);
                v.retain(|&x| x != w);
            } else if voters.len() >= want {
                // Not wanted any more — unless a voter may yet be found
                // dead (a driver just elected, a node silent a while):
                // the learner is its replacement, caught up.
                if voters.iter().any(|&v| self.liveness(v) != Liveness::Live) {
                    return Placement::Wait;
                }
                let load = self.replica_counts();
                match self
                    .spread_by(voters, l)
                    .or_else(|| self.relieved_by(voters, l, &load))
                {
                    // In the place of the voter it spreads the range wider
                    // than, or of one more loaded than it.
                    Some(w) => v.retain(|&x| x != w),
                    None => return Placement::Move(voters.clone(), Vec::new()),
                }
            }
            v.push(l);
            v.sort_unstable();
            return Placement::Move(v, Vec::new());
        }
        let load = self.replica_counts();
        if bad.is_some() || voters.len() < want {
            let keep: Vec<NodeId> = voters.iter().copied().filter(|&v| Some(v) != bad).collect();
            return match self.target(&rule, &keep, voters, &load) {
                Some(t) => Placement::Move(voters.clone(), vec![t]),
                // Nowhere to go: a misplaced voter one too many removed.
                None if voters.len() > want => Placement::Move(keep, Vec::new()),
                // Nowhere to go: under-replicated until a node fits.
                None => Placement::Wait,
            };
        }
        // No voter where its rule wants its leader (§M25 G2): a learner
        // there, to take a voter's place.
        if self.lead_home(&rule, voters).is_none()
            && let Some(t) = self
                .nodes
                .keys()
                .copied()
                .filter(|&n| {
                    !voters.contains(&n)
                        && self.fit(n, &rule)
                        && self.liveness(n) == Liveness::Live
                        && !self.slow.contains(&n)
                        && rule.prefers(self.locality(n))
                })
                .min_by_key(|&n| (load.get(&n).copied().unwrap_or(0), n))
        {
            return Placement::Move(voters.clone(), vec![t]);
        }
        // (The one voter where its leader is wanted stays.)
        let home = self
            .lead_home(&rule, voters)
            .filter(|_| !rule.lead.is_empty());
        if voters.len() > want {
            // The most crowded, then the most loaded, goes.
            let out = voters
                .iter()
                .copied()
                .filter(|&v| {
                    Some(v) != home
                        || voters
                            .iter()
                            .filter(|&&x| rule.prefers(self.locality(x)))
                            .count()
                            > 1
                })
                .max_by_key(|&v| {
                    (
                        self.crowding(v, voters),
                        load.get(&v).copied().unwrap_or(0),
                        v,
                    )
                })
                .expect("voters");
            let v = voters.iter().copied().filter(|&x| x != out).collect();
            return Placement::Move(v, Vec::new());
        }
        // Spread: a node that would share less of its locality with the
        // others than the most crowded voter does, added to take its
        // place (CockroachDB's allocator rebalances for diversity so).
        // Each swap lowers the localities the voters share, so swaps end.
        let worst = self.most_crowded(voters);
        let keep: Vec<NodeId> = voters.iter().copied().filter(|&v| v != worst).collect();
        let sole_home = home == Some(worst)
            && voters
                .iter()
                .filter(|&&x| rule.prefers(self.locality(x)))
                .count()
                == 1;
        if !sole_home
            && let Some(t) = self.target(&rule, &keep, voters, &load)
            && !self.slow.contains(&t)
            && self.crowding(t, &keep) < self.crowding(worst, &keep)
        {
            return Placement::Move(voters.clone(), vec![t]);
        }
        Placement::Placed
    }

    /// The ranges a split or merge is under way on.
    fn busy(&self) -> Vec<GroupId> {
        match &self.intent {
            Some(
                Intent::Split { left, right, .. }
                | Intent::Freeze { left, right, .. }
                | Intent::Thaw { left, right, .. }
                | Intent::Absorb { left, right, .. },
            ) => vec![*left, *right],
            None => Vec::new(),
        }
    }

    /// Whether node `n`'s member of range `g`, knowing its members as of
    /// index `at`, is to be collected: the range's leader reported lately
    /// that `n` is no member, as of `at` or later (a report older than the
    /// change that made it one says nothing) — no change of its members
    /// under way, none sent lately, no split or merge on it.  (A member
    /// that lost its log could not be a leader's follower again: the
    /// leader never sends below what it acknowledged.)  (A member that missed its own removal never learns of it
    /// otherwise; one that lagged still thinks itself a voter and stands
    /// for election.  To be a voter again a node is a learner first, and
    /// that shows in the reports first: no voter is ever collected.)
    fn collectable(&self, n: NodeId, g: GroupId, at: Index) -> bool {
        let fresh = self
            .reported
            .get(&g)
            .is_some_and(|&at| self.now - at < self.timing.suspect_after);
        let Some(r) = self.reports.get(&g).filter(|_| fresh) else {
            return false;
        };
        self.ranges.contains_key(&g)
            && !self.busy().contains(&g)
            && !r.changing
            && r.members_at >= at
            && self.reporter.get(&g) != Some(&n)
            && !r.voters.contains(&n)
            && !r.learners.contains(&n)
            && self
                .moved
                .get(&g)
                .is_none_or(|&at| self.now >= at + self.timing.retry)
    }

    /// The voter sharing the most of its locality with the others.
    /// Node `n`'s locality (none known: empty).
    fn locality(&self, n: NodeId) -> &[u8] {
        self.nodes.get(&n).map_or(&[][..], |r| &r.locality[..])
    }

    /// A voter where `rule` wants its leaders (any, when it names none).
    fn lead_home(&self, rule: &Rule, voters: &[NodeId]) -> Option<NodeId> {
        voters
            .iter()
            .copied()
            .find(|&v| rule.prefers(self.locality(v)))
    }

    fn most_crowded(&self, voters: &[NodeId]) -> NodeId {
        voters
            .iter()
            .copied()
            .max_by_key(|&v| (self.crowding(v, voters), v))
            .expect("voters")
    }

    /// The voter a learner `l` would spread the range wider than, if one:
    /// the most crowded, if `l` shares less with the rest than it does.
    fn spread_by(&self, voters: &[NodeId], l: NodeId) -> Option<NodeId> {
        let worst = self.most_crowded(voters);
        let keep: Vec<NodeId> = voters.iter().copied().filter(|&v| v != worst).collect();
        (self.crowding(l, &keep) < self.crowding(worst, &keep)).then_some(worst)
    }

    /// The voter a caught-up learner `l` would take the place of to even
    /// the nodes' loads out (`load` counting `l`'s replica): the most
    /// loaded, if more loaded than `l` and the range no less spread.
    fn relieved_by(
        &self,
        voters: &[NodeId],
        l: NodeId,
        load: &BTreeMap<NodeId, usize>,
    ) -> Option<NodeId> {
        let n = |x: NodeId| load.get(&x).copied().unwrap_or(0);
        voters
            .iter()
            .copied()
            .filter(|&v| {
                let keep: Vec<NodeId> = voters.iter().copied().filter(|&x| x != v).collect();
                n(v) > n(l) && self.crowding(l, &keep) <= self.crowding(v, &keep)
            })
            .max_by_key(|&v| (n(v), v))
    }

    /// A replica to move to even the nodes' loads out (PLAN.md §M23 B2),
    /// for a range placed by its rule: from its most loaded voter to the
    /// least loaded node that fits, is live and spreads the range no less
    /// — if the two are [`uneven`].  The gain and the move.
    fn rebalance(&self, g: GroupId, load: &BTreeMap<NodeId, usize>) -> Option<(usize, NodeId)> {
        let r = self.reports.get(&g)?;
        let rule = self.rule_of(g);
        let n = |x: NodeId| load.get(&x).copied().unwrap_or(0);
        let mut best = None;
        for &v in &r.voters {
            let keep: Vec<NodeId> = r.voters.iter().copied().filter(|&x| x != v).collect();
            let Some(t) = self.target(&rule, &keep, &r.voters, load) else {
                continue;
            };
            if uneven(n(v), n(t))
                && !self.slow.contains(&t)
                && self.crowding(t, &keep) <= self.crowding(v, &keep)
                && best.is_none_or(|(gain, _)| n(v) - n(t) > gain)
            {
                best = Some((n(v) - n(t), t));
            }
        }
        best
    }

    /// Whether every range is placed by its rule and no replica is to
    /// move to even the nodes' loads out (none moving).
    pub fn balanced(&self) -> bool {
        if !self.placed()
            || self
                .reports
                .values()
                .any(|r| r.changing || !r.learners.is_empty())
        {
            return false;
        }
        let load = self.replica_counts();
        self.ranges
            .keys()
            .all(|&g| self.rebalance(g, &load).is_none())
    }

    /// Whether every range is reported lately and placed by its rule.
    pub fn placed(&self) -> bool {
        self.ranges
            .keys()
            .all(|&g| self.placement(g) == Placement::Placed)
    }

    /// Whether node `n` holds a replica, as the reports say — or might:
    /// a range not reported lately, or one whose membership is changing
    /// (joint, or not yet committed: it may yet go back to the members
    /// before, as when a leader's uncommitted change is lost with it).
    pub fn holds(&self, n: NodeId) -> bool {
        self.ranges.keys().any(|g| {
            let fresh = self
                .reported
                .get(g)
                .is_some_and(|&at| self.now - at < self.timing.suspect_after);
            !fresh
                || self
                    .reports
                    .get(g)
                    .is_some_and(|r| r.changing || r.voters.contains(&n) || r.learners.contains(&n))
        })
    }

    /// Membership changes sent where ranges need them (each range's again
    /// after a while, none of a range a split or merge is under way on —
    /// operators carried out by the ranges' leaders, as TiKV's PD has
    /// them).
    fn place(&mut self, out: &mut Vec<Action>) {
        let busy = self.busy();
        let ranges: Vec<GroupId> = self.ranges.keys().copied().collect();
        for g in ranges {
            if busy.contains(&g)
                || self
                    .moved
                    .get(&g)
                    .is_some_and(|&at| self.now < at + self.timing.retry)
            {
                continue;
            }
            let Placement::Move(voters, learners) = self.placement(g) else {
                continue;
            };
            let (Some(r), Some(&to)) = (self.reports.get(&g), self.reporter.get(&g)) else {
                continue;
            };
            out.push(Action::Send(
                to,
                Control::Membership {
                    range: g,
                    from: (r.voters.clone(), r.learners.clone()),
                    voters,
                    learners,
                },
            ));
            self.moved.insert(g, self.now);
        }
        // Evening out waits for the changes asked and under way.
        if self.intent.is_some()
            || !self.requests.is_empty()
            || !self.pending.is_empty()
            || self.waiting.is_some()
        {
            return;
        }
        // Mixed releases: no replica moved to even the load out (a
        // newer node's snapshot to an older one, Elasticsearch's rule) —
        // a range short of its replicas is still placed, above.
        if out.is_empty() && !self.mixed() {
            self.even_replicas(out);
        }
        self.even_leaders(out);
    }

    /// The active nodes (in service, or leaving): those the cluster's
    /// level waits for — one not heard from lately too (a dead node not
    /// decommissioned holds the level back, CockroachDB's rule).
    fn active_builds(&self) -> impl Iterator<Item = &NodeBuild> {
        self.nodes
            .values()
            .filter(|n| n.state != NodeState::Gone)
            .map(|n| &n.build)
    }

    /// Whether the nodes run different releases, or a level is being
    /// raised (§M29 U5).
    pub fn mixed(&self) -> bool {
        // (Release 0: not said yet — a node not heard since its record
        // was written.)
        let mut releases = self.active_builds().map(|b| b.release).filter(|&r| r != 0);
        let first = releases.next();
        releases.any(|r| Some(r) != first) || self.cluster.fence > self.told_level
    }

    /// The cluster's level as told to the nodes, and the fence.
    pub fn level(&self) -> (u32, u32) {
        (self.told_level, self.cluster.fence)
    }

    /// Finalization (§M29 U5, CockroachDB's cluster version): once every
    /// active node reads a higher level and none holds it, that level is
    /// the fence — each node says it heard it —; once each has, it
    /// is the cluster's level, told to the nodes when the record raising
    /// it is applied.
    fn finalize(&mut self) {
        if let Some((count, level)) = self.raising
            && self.applied_writes >= count
        {
            self.told_level = level;
            self.raising = None;
            self.changes += 1;
        }
        if self.raising.is_some() || self.nodes.is_empty() {
            return;
        }
        let reads = self.active_builds().map(|b| b.reads).min().unwrap_or(0);
        let held = self.active_builds().any(|b| b.hold);
        if self.cluster.fence == self.cluster.level && reads > self.cluster.level && !held {
            self.cluster.fence = reads;
            self.queue(vec![(record(CLUSTER, None), Some(self.cluster.encode()))]);
            return;
        }
        let fence = self.cluster.fence;
        if fence > self.cluster.level && self.active_builds().all(|b| b.knows >= fence) {
            self.cluster.level = fence;
            self.queue(vec![(record(CLUSTER, None), Some(self.cluster.encode()))]);
            self.raising = Some((self.queued, fence));
        }
    }

    /// One replica moved to even the nodes' loads out, once every range is
    /// placed by its rule and no other change is under way (CockroachDB's
    /// allocator and TiKV's PD balance replica counts so, a move at a
    /// time; PLAN.md §M23 B2).
    fn even_replicas(&mut self, out: &mut Vec<Action>) {
        if let Some((g, t, at)) = self.rebalancing {
            let done = self
                .reports
                .get(&g)
                .is_some_and(|r| r.voters.contains(&t) && r.learners.is_empty() && !r.changing);
            if !done && self.now < at + self.timing.suspect_after {
                return;
            }
            self.rebalancing = None;
        }
        if self
            .reports
            .values()
            .any(|r| r.changing || !r.learners.is_empty())
            || !self.placed()
        {
            return;
        }
        let load = self.replica_counts();
        let best = self
            .ranges
            .keys()
            .filter_map(|&g| self.rebalance(g, &load).map(|(gain, t)| (gain, g, t)))
            .max_by_key(|&(gain, g, _)| (gain, std::cmp::Reverse(g)));
        let Some((_, g, t)) = best else {
            return;
        };
        let (Some(r), Some(&to)) = (self.reports.get(&g), self.reporter.get(&g)) else {
            return;
        };
        out.push(Action::Send(
            to,
            Control::Membership {
                range: g,
                from: (r.voters.clone(), r.learners.clone()),
                voters: r.voters.clone(),
                learners: vec![t],
            },
        ));
        self.moved.insert(g, self.now);
        self.rebalancing = Some((g, t, self.now));
    }

    /// The ranges each node leads, as reported — those being handed over
    /// counted as done.
    pub fn leader_counts(&self) -> BTreeMap<NodeId, usize> {
        let mut led: BTreeMap<NodeId, usize> = BTreeMap::new();
        for (g, &n) in &self.reporter {
            let n = self.leading.get(g).map_or(n, |&(_, to, _)| to);
            *led.entry(n).or_default() += 1;
        }
        led
    }

    /// The nodes slow lately, as they said.
    pub fn slow(&self) -> &BTreeSet<NodeId> {
        &self.slow
    }

    /// Leaderships handed over to even the nodes' out (PLAN.md §M23 B2):
    /// a range led by a node [`uneven`] with one of its other voters —
    /// live, where its rule wants it — is led by that voter
    /// instead (the most led node's first; a few at a time, each counted
    /// as done until reported, or given up after a while).  The system
    /// range stays: its leader runs the driver.
    fn even_leaders(&mut self, out: &mut Vec<Action>) {
        let (now, wait) = (self.now, self.timing.suspect_after);
        let reporter = &self.reporter;
        self.leading
            .retain(|g, &mut (_, to, at)| reporter.get(g) != Some(&to) && now < at + wait);
        let mut led = self.leader_counts();
        for _ in 0..LEADS_AT_ONCE {
            let Some((g, from, to)) = self.lead_move(&led) else {
                break;
            };
            out.push(Action::Send(from, Control::Lead { range: g, to }));
            self.leading.insert(g, (from, to, now));
            *led.entry(from).or_default() -= 1;
            *led.entry(to).or_default() += 1;
        }
    }

    /// The leadership to hand over next, the nodes leading `led` ranges:
    /// the range, from, to — off a slow node first (to its least-led
    /// voter that is not slow), else of the biggest gap, if [`uneven`].
    fn lead_move(&self, led: &BTreeMap<NodeId, usize>) -> Option<(GroupId, NodeId, NodeId)> {
        let n = |x: NodeId| led.get(&x).copied().unwrap_or(0);
        let mut best: Option<(usize, GroupId, NodeId, NodeId)> = None;
        for (&g, &from) in &self.reporter {
            // (The system range's leader runs the driver: it moves only
            // off a slow node.)
            let shed = self.slow.contains(&from);
            if (g == SYSTEM && !shed) || self.leading.contains_key(&g) {
                continue;
            }
            let fresh = self
                .reported
                .get(&g)
                .is_some_and(|&at| self.now - at < self.timing.suspect_after);
            let Some(r) = self.reports.get(&g).filter(|r| fresh && !r.changing) else {
                continue;
            };
            let rule = self.rule_of(g);
            let loc = |v: NodeId| self.nodes.get(&v).map_or(&[][..], |r| &r.locality[..]);
            // A leader where its rule does not want it (§M25 G2): handed
            // to a voter where it does; else leaderships go only among
            // those.
            let misplaced = !rule.prefers(loc(from));
            let to = r
                .voters
                .iter()
                .copied()
                .filter(|&v| {
                    v != from
                        && self.fit(v, &rule)
                        && self.liveness(v) == Liveness::Live
                        && !self.slow.contains(&v)
                        && rule.prefers(loc(v))
                })
                .min_by_key(|&v| (n(v), v));
            let Some(to) = to else {
                continue;
            };
            // Off a slow node before all (the gap counted as the most),
            // then to where its rule wants it.
            let gain = if shed {
                usize::MAX
            } else if misplaced {
                usize::MAX - 1
            } else if uneven(n(from), n(to)) {
                n(from) - n(to)
            } else {
                continue;
            };
            if best.is_none_or(|(g0, ..)| gain > g0) {
                best = Some((gain, g, from, to));
            }
        }
        best.map(|(_, g, from, to)| (g, from, to))
    }

    /// Whether the leaderships are even: none being handed over, none to
    /// hand over.
    pub fn leaders_even(&self) -> bool {
        let wait = self.timing.suspect_after;
        self.leading
            .iter()
            .all(|(g, &(_, to, at))| self.reporter.get(g) == Some(&to) || self.now >= at + wait)
            && self.lead_move(&self.leader_counts()).is_none()
    }

    /// Nodes decommissioned whose replicas are all gone: recorded gone.
    fn retire(&mut self) {
        let leaving: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|(_, r)| r.state == NodeState::Decommissioning)
            .map(|(&n, _)| n)
            .collect();
        for n in leaving {
            if self.holds(n) {
                continue;
            }
            self.changes += 1;
            let rec = self.nodes.get_mut(&n).expect("a node");
            rec.state = NodeState::Gone;
            let v = rec.encode();
            self.queue(vec![(record(NODE, Some(n)), Some(v))]);
        }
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
        for (k, v) in initial_records(77, &ranges, 3, Source::Oracle) {
            t.put(&k, &v).unwrap();
        }
        t.commit().unwrap();
        db
    }

    /// A new cluster's level, and the one after it.
    const L: u32 = nucleus_storage::compat::CLUSTER_LEVEL;
    const M: u32 = L + 1;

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
            directory: 0,
            silent: Vec::new(),
            orphans: Vec::new(),
            slow: false,
            build: NodeBuild {
                release: 1,
                reads: L,
                ..NodeBuild::default()
            },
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
            caught_up: Vec::new(),
            members_at: 0,
            bytes: 0,
            rate: 0,
            split_at: None,
            by_load: false,
        }
    }

    /// Its one write, done: proposed at `index`, applied there.
    fn written(d: &mut Driver, db: &Database, out: &[Action], index: Index) {
        assert_eq!(out.len(), 1, "{out:?}");
        apply(db, &out[0]);
        d.proposed(index);
        assert!(d.tick(index - 1).is_empty(), "nothing before it applies");
    }

    /// The cluster's level (PLAN.md §M29 U5): raised to a fence once
    /// every active node reads it and none holds it, then to the level
    /// once every one has said it heard the fence — told to the nodes when
    /// the record is applied; a node that does not read it refused; a
    /// node held back, or one not heard from that said less, holds it.
    #[test]
    fn the_level_is_fenced_then_raised() {
        let db = store();
        let mut d = load(&db);
        let hb = |n: NodeId, release: u64, reads: u32, knows: u32, hold: bool| Heartbeat {
            build: NodeBuild {
                release,
                reads,
                knows,
                hold,
            },
            ..heartbeat(n, Vec::new(), Vec::new())
        };
        let mut at = 1;
        let mut run = |d: &mut Driver| {
            for _ in 0..20 {
                let out = d.tick(at);
                if let Some(w) = out.iter().find(|a| matches!(a, Action::Write(_))) {
                    apply(&db, w);
                    at += 1;
                    d.proposed(at);
                }
            }
        };
        for n in 1..=3 {
            d.heartbeat(hb(n, 7, L, L, false));
        }
        run(&mut d);
        assert_eq!(d.level(), (L, L), "every node reads the first level only");
        // Two upgraded, one not: mixed, nothing raised.
        d.heartbeat(hb(1, 8, M, L, false));
        d.heartbeat(hb(2, 8, M, L, false));
        run(&mut d);
        assert_eq!(d.level(), (L, L));
        assert!(d.mixed());
        // All three, one holding: nothing raised.
        d.heartbeat(hb(3, 8, M, L, true));
        run(&mut d);
        assert_eq!(d.level(), (L, L));
        // None holding: the fence, told in the acks; the level waits for
        // each node to persist it.
        d.heartbeat(hb(3, 8, M, L, false));
        run(&mut d);
        assert_eq!(d.level(), (L, M));
        let ack = d.heartbeat(hb(1, 8, M, M, false));
        assert_eq!((ack.level, ack.fence), (L, M));
        d.heartbeat(hb(2, 8, M, M, false));
        run(&mut d);
        assert_eq!(d.level(), (L, M), "node 3 has not persisted it");
        d.heartbeat(hb(3, 8, M, M, false));
        run(&mut d);
        assert_eq!(d.level(), (M, M));
        assert!(!d.mixed());
        // A node that reads less is refused, told the level; a driver
        // after this one loads it.
        let ack = d.heartbeat(hb(4, 7, L, 0, false));
        assert!(ack.refused && !ack.gone && ack.level == M, "{ack:?}");
        assert_eq!(load(&db).level(), (M, M));
    }

    /// Timestamps from the oracle: a ceiling persisted before the first,
    /// then handed out at once while its node holds the lease; without
    /// one, only to requests a confirmation asked after them covers; a
    /// driver after it starting above all it gave.
    #[test]
    fn the_driver_hands_out_timestamps_under_its_ceiling() {
        let db = store();
        let mut d = load(&db);
        let wall = 1_765_000_000_000_000;
        d.clock(wall, true);
        assert_eq!(d.time(2, 1, 3), None, "no ceiling yet: queued");
        let out = d.tick(0);
        assert_eq!(out.len(), 1, "the ceiling written: {out:?}");
        apply(&db, &out[0]);
        d.proposed(1);
        let out = d.tick(1);
        let Action::Send(
            2,
            Control::Timestamps {
                id: 1,
                first,
                count: 3,
            },
        ) = out[0]
        else {
            panic!("answered once the ceiling holds: {out:?}")
        };
        assert!(first >= Hybrid::at(wall));
        // Leased: at once.
        let Some(Control::Timestamps { first: f2, .. }) = d.time(3, 2, 1) else {
            panic!("at once")
        };
        assert_eq!(f2, first.plus(3));
        // No lease: a confirmation asked, the request answered once it
        // comes.
        d.clock(wall, false);
        assert_eq!(d.time(3, 3, 1), None);
        let k = d.wants_confirmation().expect("a confirmation");
        assert_eq!(d.wants_confirmation(), None, "one out");
        assert!(d.tick(1).is_empty(), "not before it is confirmed");
        d.confirmed(k);
        let out = d.tick(1);
        let Action::Send(
            3,
            Control::Timestamps {
                id: 3, first: f3, ..
            },
        ) = out[0]
        else {
            panic!("answered once confirmed: {out:?}")
        };
        assert!(f3 > f2);
        // A request after the confirmation waits for the next one.
        assert_eq!(d.time(3, 4, 1), None);
        assert!(d.tick(1).is_empty());
        assert!(d.wants_confirmation().is_some());
        // The next driver starts at the ceiling — everything under it may
        // have been given — so it raises it before its first, and gives
        // above all this one gave, its wall clock behind or not.
        let mut next = load(&db);
        assert_eq!(
            next.oracle().map(Oracle::ceiling),
            d.oracle().map(Oracle::ceiling)
        );
        next.clock(wall - 5_000_000, true);
        assert_eq!(next.time(2, 1, 1), None);
        let out = next.tick(1);
        apply(&db, &out[0]);
        next.proposed(2);
        let out = next.tick(2);
        let Action::Send(2, Control::Timestamps { first: f4, .. }) = out[0] else {
            panic!("answered once raised: {out:?}")
        };
        assert!(f4 > f3, "{f4} after {f3}");
    }

    #[test]
    fn records_round_trip() {
        for source in [Source::Oracle, Source::Hlc { max_offset: 7 }] {
            let c = ClusterRecord {
                id: 5,
                next_range: 9,
                source,
                level: 3,
                fence: 4,
            };
            assert_eq!(ClusterRecord::decode(&c.encode()), Some(c));
        }
        // A record from before §M29: level 1.
        let mut w = Writer::default();
        w.u8(2);
        w.u64(5);
        w.u64(9);
        Source::Oracle.encode(&mut w);
        assert_eq!(
            ClusterRecord::decode(&w.0).map(|c| (c.level, c.fence)),
            Some((1, 1))
        );
        // A record from before §M21: the oracle.
        let mut w = Writer::default();
        w.u8(1);
        w.u64(5);
        w.u64(9);
        assert_eq!(
            ClusterRecord::decode(&w.0).map(|c| c.source),
            Some(Source::Oracle)
        );
        let n = NodeRecord {
            address: b"10.0.0.1:20035".to_vec(),
            locality: b"region=eu".to_vec(),
            state: NodeState::Decommissioning,
            build: NodeBuild {
                release: 77,
                reads: 3,
                knows: 2,
                hold: true,
            },
        };
        assert_eq!(NodeRecord::decode(&n.encode()), Some(n.clone()));
        // A record from before §M29: level 1, its release not said.
        let mut w = Writer::default();
        w.u8(1);
        w.bytes(&n.address);
        w.bytes(&n.locality);
        w.u8(1);
        assert_eq!(
            NodeRecord::decode(&w.0).map(|r| r.build),
            Some(NodeBuild::default())
        );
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
            Intent::Thaw {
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
        let mut rule = Rule::everywhere(5);
        rule.start = vec![3];
        rule.end = Some(vec![4]);
        rule.require = vec![b"region=eu".to_vec(), b"zone=a".to_vec()];
        assert_eq!(Rule::decode(&rule.start, &rule.encode()), Some(rule));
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
        // The directory: sent while the node's is not the driver's.
        let dir = ack.directory.expect("a new node gets the directory");
        assert_eq!(dir.address(4), Some(&b"\0\0\0\0\0\0\0\x04"[..]));
        assert_eq!(dir.range_of(&[2]).map(|r| r.desc.id), Some(2));
        assert_eq!(
            dir.range_of(&[0x00, 0x28, 1]).map(|r| r.desc.id),
            Some(SYSTEM)
        );
        let mut hb = heartbeat(4, Vec::new(), Vec::new());
        hb.directory = dir.version;
        assert_eq!(d.heartbeat(hb.clone()).directory, None, "up to date");
        d.request(Request::Decommission(4));
        assert!(
            d.heartbeat(hb).directory.is_some(),
            "a node's state changed"
        );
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
        // Asked for: kept from automatic merges.
        assert_eq!(after.kept(), &BTreeSet::from([4]));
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
        // (Merged only with the same voters, reported.)
        d.request(Request::Merge { left: 2 });
        assert!(d.tick(index).is_empty(), "not reported: not merged");
        d.heartbeat(heartbeat(
            1,
            vec![report(&left, false), report(&right, false)],
            Vec::new(),
        ));
        d.request(Request::Merge { left: 2 });
        index += 1;
        let out = d.tick(index - 1);
        written(&mut d, &db, &out, index);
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

    /// A driver with nodes `n` at the localities given, heard, and range 2
    /// reported with `voters` and `learners` (caught up: `caught_up`).
    fn placing(
        nodes: &[(NodeId, &str)],
        voters: &[NodeId],
        learners: &[NodeId],
        caught_up: &[NodeId],
    ) -> Driver {
        let db = store();
        let mut d = load(&db);
        for &(n, loc) in nodes {
            let mut hb = heartbeat(n, Vec::new(), Vec::new());
            hb.locality = loc.as_bytes().to_vec();
            d.heartbeat(hb);
        }
        let mut r = report(&desc(2, &[1], Some(&[5])), false);
        r.voters = voters.to_vec();
        r.learners = learners.to_vec();
        r.caught_up = caught_up.to_vec();
        d.heartbeat(heartbeat(voters[0], vec![r], Vec::new()));
        d
    }

    fn keep_alive(d: &mut Driver, nodes: &[NodeId], ticks: u64) {
        for _ in 0..ticks {
            for &n in nodes {
                let mut hb = heartbeat(n, Vec::new(), Vec::new());
                hb.locality = d.nodes()[&n].locality.clone();
                d.heartbeat(hb);
            }
            d.tick(0);
        }
    }

    /// A driver just elected has not heard a node: it is suspect — dead
    /// if the nodes it hears measured it silent that long, not if one of
    /// them heard it lately.
    #[test]
    fn silence_is_measured_by_every_node() {
        let at = [(1, "zone=a"), (2, "zone=b"), (4, "zone=d")];
        let mut d = placing(&at, &[1, 2, 3], &[], &[]);
        assert_eq!(d.liveness(3), Liveness::Suspect);
        let says = |n: NodeId, silent: Vec<(NodeId, u64)>| Heartbeat {
            silent,
            ..heartbeat(n, Vec::new(), Vec::new())
        };
        d.heartbeat(says(1, vec![(3, 100_000), (2, 0)]));
        assert_eq!(d.liveness(3), Liveness::Dead, "as node 1 measured");
        d.heartbeat(says(2, vec![(3, 1)]));
        assert_eq!(d.liveness(3), Liveness::Suspect, "node 2 heard it");
        // Those of nodes not heard lately are not taken.
        keep_alive(&mut d, &[1, 4], 25);
        d.heartbeat(says(1, vec![(3, 100_000)]));
        assert_eq!(d.liveness(3), Liveness::Dead, "node 2's measure stale");
    }

    /// A member a node holds of a range whose leader reported it no
    /// member — as of the index the node knew its members as of, or
    /// later — is collected; not one of a member, nor while a change is
    /// under way, nor by a report older than what the node knew.
    #[test]
    fn members_missing_their_removal_are_collected() {
        let at = [(1, "zone=a"), (2, "zone=b"), (3, "zone=c"), (4, "zone=d")];
        let mut d = placing(&at, &[1, 2, 3], &[], &[]);
        let mut r = report(&desc(2, &[1], Some(&[5])), false);
        r.members_at = 7;
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        let orphan = |n: NodeId, at: Index| Heartbeat {
            orphans: vec![(2, at)],
            ..heartbeat(n, Vec::new(), Vec::new())
        };
        assert_eq!(d.heartbeat(orphan(4, 5)).collect, vec![(2, 5)]);
        assert_eq!(d.heartbeat(orphan(4, 7)).collect, vec![(2, 7)]);
        assert!(d.heartbeat(orphan(4, 8)).collect.is_empty(), "knew later");
        assert!(d.heartbeat(orphan(3, 5)).collect.is_empty(), "a member");
        r.learners = vec![4];
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert!(d.heartbeat(orphan(4, 5)).collect.is_empty(), "a learner");
        r.learners = Vec::new();
        r.changing = true;
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert!(d.heartbeat(orphan(4, 5)).collect.is_empty(), "changing");
        // Unknown ranges (merged away, never reported): not.
        let o = Heartbeat {
            orphans: vec![(9, 0)],
            ..heartbeat(4, Vec::new(), Vec::new())
        };
        assert!(d.heartbeat(o).collect.is_empty());
    }

    /// Voters crowded in one locality while a node elsewhere would spread
    /// the range wider: one is swapped for it, a learner first.
    #[test]
    fn crowded_voters_are_spread() {
        let at = [
            (1, "region=eu,zone=a"),
            (2, "region=eu,zone=a"),
            (3, "region=eu,zone=b"),
            (4, "region=us,zone=a"),
        ];
        let d = placing(&at, &[1, 2, 3], &[], &[]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 3], vec![4]));
        // Caught up: in the place of the most crowded.
        let d = placing(&at, &[1, 2, 3], &[4], &[4]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 3, 4], vec![]));
        // Spread already: placed.
        let d = placing(&at, &[1, 3, 4], &[], &[]);
        assert_eq!(d.placement(2), Placement::Placed);
    }

    /// A range whose leader reports where to split it is split there, of
    /// the driver's own accord — not kept from merges (§M23 B3).
    #[test]
    fn a_range_reported_too_big_is_split() {
        let db = store();
        let mut d = load(&db);
        let left = desc(2, &[1], Some(&[5]));
        let mut r = report(&left, false);
        (r.bytes, r.split_at) = (1 << 30, Some(vec![3]));
        d.heartbeat(heartbeat(2, vec![r], Vec::new()));
        let out = d.tick(0);
        written(&mut d, &db, &out, 1); // node 2 registered
        let out = d.tick(1);
        written(&mut d, &db, &out, 2);
        assert!(
            matches!(d.intent(), Some(Intent::Split { left: 2, at, right: 4, .. }) if at == &[3]),
            "{:?}",
            d.intent()
        );
        let mut l = left.clone();
        l.end = Some(vec![3]);
        l.generation = 1;
        d.heartbeat(heartbeat(2, vec![report(&l, false)], Vec::new()));
        let out = d.tick(2);
        let out: Vec<Action> = out
            .into_iter()
            .filter(|a| matches!(a, Action::Write(_)))
            .collect();
        written(&mut d, &db, &out, 3);
        assert!(d.tick(3).iter().all(|a| !matches!(a, Action::Write(_))));
        let after = load(&db);
        assert_eq!(after.ranges()[&4].start, vec![3]);
        assert!(after.kept().is_empty(), "its own: not kept");
    }

    /// Two neighbours small and cold (together) on the same voters are
    /// merged — unless the right one's start was asked for, or merges are
    /// off.
    #[test]
    fn small_cold_neighbours_are_merged() {
        let merging = Merging {
            below_bytes: 1000,
            below_rate: 10,
            hold: 100,
        };
        let freeze = |d: &Driver| {
            matches!(
                d.intent(),
                Some(Intent::Freeze {
                    left: 2,
                    right: 3,
                    ..
                })
            )
        };
        for (on, kept, rate, merged) in [
            (true, false, 1, true),
            (true, false, 5, false),
            (true, true, 1, false),
            (false, false, 1, false),
        ] {
            let db = store();
            if kept {
                let mut t = db.begin(TxnOptions::default()).unwrap();
                t.put(&record(KEPT, Some(3)), &[]).unwrap();
                t.commit().unwrap();
            }
            let mut d = load(&db);
            if on {
                d.set_merging(merging);
            }
            let ranges = [desc(2, &[1], Some(&[5])), desc(3, &[5], None)];
            let reports = ranges
                .iter()
                .map(|x| {
                    let mut r = report(x, false);
                    (r.bytes, r.rate) = (10, rate);
                    r
                })
                .collect();
            d.heartbeat(heartbeat(1, reports, Vec::new()));
            for n in 2..=3 {
                d.heartbeat(heartbeat(n, Vec::new(), Vec::new()));
            }
            let mut at = 1;
            for _ in 0..10 {
                let out = d.tick(at);
                if let Some(w) = out.iter().find(|a| matches!(a, Action::Write(_))) {
                    apply(&db, w);
                    at += 1;
                    d.proposed(at);
                }
                if freeze(&d) {
                    break;
                }
            }
            assert_eq!(freeze(&d), merged, "on {on}, kept {kept}, rate {rate}");
        }
    }

    /// Every range reported by `leaders[i]` (range i + 1) with `voters`,
    /// nodes 1–4 in zones of their own heard.
    fn reported_by(leaders: [NodeId; 3], voters: &[NodeId]) -> Driver {
        reported_by_under(leaders, voters, None)
    }

    /// [`reported_by`] with `rule` asked first.
    fn reported_by_under(leaders: [NodeId; 3], voters: &[NodeId], rule: Option<Rule>) -> Driver {
        let db = store();
        let mut d = load(&db);
        if let Some(r) = rule {
            d.request(Request::Rule(r));
        }
        let ranges = [
            system_desc(),
            desc(2, &[1], Some(&[5])),
            desc(3, &[5], None),
        ];
        for n in 1..=4 {
            let mut hb = heartbeat(n, Vec::new(), Vec::new());
            hb.locality = format!("zone={n}").into_bytes();
            d.heartbeat(hb);
        }
        for (r, &by) in ranges.iter().zip(&leaders) {
            let mut r = report(r, false);
            r.voters = voters.to_vec();
            let mut hb = heartbeat(by, vec![r], Vec::new());
            hb.locality = format!("zone={by}").into_bytes();
            d.heartbeat(hb);
        }
        // Its records of the nodes written.
        let mut at = 1;
        for _ in 0..20 {
            let out = d.tick(at);
            let Some(w) = out.iter().find(|a| matches!(a, Action::Write(_))) else {
                break;
            };
            apply(&db, w);
            at += 1;
            d.proposed(at);
        }
        d
    }

    fn sends(out: &[Action]) -> Vec<(NodeId, Control)> {
        out.iter()
            .filter_map(|a| match a {
                Action::Send(to, c) => Some((*to, c.clone())),
                Action::Write(_) => None,
            })
            .collect()
    }

    /// Replicas even out (§M23 B2): nodes 1–3 hold every range, node 4
    /// none — a replica moves to node 4, a learner first, then in the
    /// place of the most loaded voter; one move at a time.
    #[test]
    fn replicas_even_out() {
        let mut d = reported_by([1, 1, 1], &[1, 2, 3]);
        assert!(d.placed());
        let out = sends(&d.tick(0));
        let moves: Vec<_> = out
            .iter()
            .filter(|(_, c)| matches!(c, Control::Membership { .. }))
            .collect();
        assert_eq!(
            moves,
            [&(
                1,
                Control::Membership {
                    range: 1,
                    from: (vec![1, 2, 3], vec![]),
                    voters: vec![1, 2, 3],
                    learners: vec![4],
                }
            )],
            "one range, the lowest of the best"
        );
        let again = sends(&d.tick(0));
        assert!(
            !again
                .iter()
                .any(|(_, c)| matches!(c, Control::Membership { .. })),
            "one at a time: {again:?}"
        );
        // Caught up: in the place of the most loaded voter (the highest
        // of those equal).
        let mut d = reported_by([1, 1, 1], &[1, 2, 3]);
        let mut r = report(&desc(2, &[1], Some(&[5])), false);
        (r.learners, r.caught_up) = (vec![4], vec![4]);
        d.heartbeat(heartbeat(1, vec![r], Vec::new()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![]));
        // A learner as loaded as the voters (one range only): not wanted.
        let d = placing(
            &[(1, "zone=a"), (2, "zone=b"), (3, "zone=c"), (4, "zone=d")],
            &[1, 2, 3],
            &[4],
            &[4],
        );
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 3], vec![]));
        // Loads one apart: placed, no move.
        let mut d = reported_by([1, 1, 1], &[1, 2, 3]);
        let mut r = report(&desc(3, &[5], None), false);
        r.voters = vec![2, 3, 4];
        d.heartbeat(heartbeat(2, vec![r.clone()], Vec::new()));
        let mut r = report(&desc(2, &[1], Some(&[5])), false);
        r.voters = vec![1, 3, 4];
        d.heartbeat(heartbeat(1, vec![r], Vec::new()));
        let out = sends(&d.tick(0));
        assert!(
            !out.iter()
                .any(|(_, c)| matches!(c, Control::Membership { .. })),
            "{out:?}"
        );
    }

    /// A node that says its syncs are slow (§M23 B4) takes a new replica
    /// only where no other node may, and leads nothing: its leaderships go
    /// to its ranges' other voters at once, even the system range's.
    #[test]
    fn a_slow_node_takes_nothing_and_leads_nothing() {
        let at = [(1, "zone=a"), (2, "zone=b"), (3, "zone=c"), (4, "zone=d")];
        let d = placing(&at, &[1, 2], &[], &[]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![3]));
        let mut d = placing(&at, &[1, 2], &[], &[]);
        d.heartbeat(Heartbeat {
            slow: true,
            locality: b"zone=c".to_vec(),
            ..heartbeat(3, Vec::new(), Vec::new())
        });
        assert_eq!(d.slow(), &BTreeSet::from([3]));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![4]));
        // Nowhere else: there rather than nowhere.
        let mut d = placing(&at[..3], &[1, 2], &[], &[]);
        d.heartbeat(Heartbeat {
            slow: true,
            locality: b"zone=c".to_vec(),
            ..heartbeat(3, Vec::new(), Vec::new())
        });
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![3]));
        // Node 1 slow, leading every range: each handed over.
        let mut d = reported_by([1, 2, 3], &[1, 2, 3]);
        d.heartbeat(Heartbeat {
            slow: true,
            locality: b"zone=1".to_vec(),
            ..heartbeat(1, Vec::new(), Vec::new())
        });
        let leads: Vec<_> = sends(&d.tick(0))
            .into_iter()
            .filter(|(_, c)| matches!(c, Control::Lead { .. }))
            .collect();
        assert_eq!(leads, [(1, Control::Lead { range: 1, to: 2 })]);
        assert!(!d.leaders_even());
        // Well again: nothing more.
        d.heartbeat(Heartbeat {
            locality: b"zone=1".to_vec(),
            ..heartbeat(1, Vec::new(), Vec::new())
        });
        assert!(d.slow().is_empty());
    }

    /// Leaderships even out (§M23 B2): node 1 leads every range — the
    /// others' handed to their least-led voters at once, counted done
    /// until reported; the system range's stays with the driver.
    #[test]
    fn leaders_even_out() {
        let mut d = reported_by([1, 1, 1], &[1, 2, 3]);
        let leads: Vec<_> = sends(&d.tick(0))
            .into_iter()
            .filter(|(_, c)| matches!(c, Control::Lead { .. }))
            .collect();
        assert_eq!(
            leads,
            [
                (1, Control::Lead { range: 2, to: 2 }),
                (1, Control::Lead { range: 3, to: 3 })
            ]
        );
        assert_eq!(d.leader_counts(), BTreeMap::from([(1, 1), (2, 1), (3, 1)]));
        assert!(
            !sends(&d.tick(0))
                .iter()
                .any(|(_, c)| matches!(c, Control::Lead { .. })),
            "not sent again"
        );
        assert!(!uneven(3, 2) && uneven(3, 1) && !uneven(60, 58) && uneven(60, 57));
        // Led one apart: nothing.
        let mut d = reported_by([1, 2, 3], &[1, 2, 3]);
        assert!(
            !sends(&d.tick(0))
                .iter()
                .any(|(_, c)| matches!(c, Control::Lead { .. }))
        );
    }

    /// A rule's leaders' tiers (§M25 G2): a range led elsewhere is handed
    /// to its voter there, before any evening; evening then keeps to
    /// those voters.  A rule's edge inside a range asks it split there
    /// (§M25 G1).
    #[test]
    fn leaders_go_where_their_rule_wants_them() {
        let mut rule = Rule::everywhere(3);
        rule.lead = vec![b"zone=3".to_vec()];
        let mut d = reported_by_under([1, 2, 3], &[1, 2, 3], Some(rule));
        let leads: Vec<_> = sends(&d.tick(30))
            .into_iter()
            .filter(|(_, c)| matches!(c, Control::Lead { .. }))
            .collect();
        // Range 2 to node 3; range 3 is there; the system range stays
        // with the driver.
        assert_eq!(leads, [(2, Control::Lead { range: 2, to: 3 })]);
        assert_eq!(d.leader_counts().get(&3), Some(&2));
        // Node 3 leading both is not uneven against nodes it may not go to.
        assert!(d.lead_move(&d.leader_counts()).is_none());
        // A rule over [3, 4): range 2 (from 1 to 5) split at 3 first.
        let mut part = Rule::everywhere(3);
        part.start = vec![3];
        part.end = Some(vec![4]);
        d.request(Request::Rule(part));
        assert_eq!(d.rule_edge(), Some((2, vec![3])));

        // No voter where the leaders are wanted: a learner there, swapped
        // in for the most crowded voter once caught up, and kept.
        let at = [(1, "zone=a"), (2, "zone=a"), (3, "zone=b"), (4, "zone=c")];
        let mut lead = Rule::everywhere(3);
        lead.lead = vec![b"zone=c".to_vec()];
        let mut d = placing(&at, &[1, 2, 3], &[], &[]);
        d.request(Request::Rule(lead.clone()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 3], vec![4]));
        let mut d = placing(&at, &[1, 2, 3], &[4], &[4]);
        d.request(Request::Rule(lead.clone()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 3, 4], vec![]));
        let mut d = placing(&at, &[1, 3, 4], &[], &[]);
        d.request(Request::Rule(lead));
        assert_eq!(d.placement(2), Placement::Placed);
    }

    /// A new replica goes where it adds diversity — another region over
    /// another zone of the same — then where fewest replicas are; nodes
    /// a rule excludes are never chosen.
    #[test]
    fn targets_are_diverse_then_unloaded() {
        let at = [
            (1, "region=eu,zone=a"),
            (2, "region=eu,zone=b"),
            (3, "region=eu,zone=a"),
            (4, "region=us,zone=a"),
            (5, "region=eu,zone=c"),
        ];
        // One voter short: the us node first.
        let d = placing(&at, &[1, 2], &[], &[]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![4]));
        // The us node excluded by a rule: zone c, not a again.
        let mut d = placing(&at, &[1, 2], &[], &[]);
        let mut rule = Rule::everywhere(3);
        rule.require = vec![b"region=eu".to_vec()];
        d.request(Request::Rule(rule));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![5]));
        // A learner caught up promoted; one not, waited for.
        let d = placing(&at, &[1, 2], &[4], &[4]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![]));
        let d = placing(&at, &[1, 2], &[4], &[]);
        assert_eq!(d.placement(2), Placement::Wait);
        // Placed: nothing.
        let d = placing(&at, &[1, 2, 4], &[], &[]);
        assert_eq!(d.placement(2), Placement::Placed);
        // Too many: the most crowded goes (1 and 3 share a zone).
        let d = placing(&at, &[1, 2, 3, 4], &[], &[]);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![]));
        // Releases mixed (§M29 U5): the range's nodes upgraded, the us
        // node not — the new replica on an upgraded node, though less
        // diverse; on the older one if no other fits.
        let mut d = placing(&at, &[1, 2], &[], &[]);
        for (n, loc) in [(1, at[0].1), (2, at[1].1), (5, at[4].1)] {
            let mut hb = heartbeat(n, Vec::new(), Vec::new());
            hb.locality = loc.as_bytes().to_vec();
            hb.build.release = 2;
            d.heartbeat(hb);
        }
        assert!(d.mixed());
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![5]));
        let mut d = placing(&at[..2], &[1, 2], &[], &[]);
        for (n, loc) in [(1, at[0].1), (2, at[1].1)] {
            let mut hb = heartbeat(n, Vec::new(), Vec::new());
            hb.locality = loc.as_bytes().to_vec();
            hb.build.release = 2;
            d.heartbeat(hb);
        }
        let mut hb = heartbeat(4, Vec::new(), Vec::new());
        hb.locality = at[3].1.as_bytes().to_vec();
        d.heartbeat(hb);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2], vec![4]));
    }

    /// A voter's node dead is replaced — a learner added elsewhere, then
    /// swapped in for it; a node decommissioned the same, and once it
    /// holds nothing it is recorded gone.  A learner on a node that may
    /// not hold the range is dropped.
    #[test]
    fn dead_and_leaving_nodes_are_replaced() {
        let at = [(1, "zone=a"), (2, "zone=b"), (3, "zone=c"), (4, "zone=d")];
        let mut d = placing(&at, &[1, 2, 3], &[], &[]);
        assert_eq!(d.placement(2), Placement::Placed);
        // Node 3 silent: suspect, nothing moves; dead, replaced.
        keep_alive(&mut d, &[1, 2, 4], 20);
        assert_eq!(d.liveness(3), Liveness::Suspect);
        // (Reports go stale too: report again.)
        let mut r = report(&desc(2, &[1], Some(&[5])), false);
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert_eq!(d.placement(2), Placement::Placed);
        keep_alive(&mut d, &[1, 2, 4], 40);
        assert_eq!(d.liveness(3), Liveness::Dead);
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 3], vec![4]));
        r.learners = vec![4];
        r.caught_up = vec![4];
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![]));
        // The membership change sent to the range's leader.
        let out = d.tick(0);
        assert!(
            out.iter().any(|a| matches!(a, Action::Send(1, Control::Membership { range: 2, voters, .. }) if voters == &vec![1, 2, 4])),
            "{out:?}"
        );
        // Node 2 decommissioned with no node to take its replica (node 3
        // dead): it waits.
        r.voters = vec![1, 2, 4];
        r.learners = Vec::new();
        r.caught_up = Vec::new();
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        d.request(Request::Decommission(2));
        assert_eq!(d.nodes()[&2].state, NodeState::Decommissioning);
        assert_eq!(d.placement(2), Placement::Wait, "nowhere to go");
        assert!(d.holds(2));
        // A fifth node joins: the replica goes there.
        let mut hb = heartbeat(5, Vec::new(), Vec::new());
        hb.locality = b"zone=e".to_vec();
        d.heartbeat(hb);
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![5]));
        // A learner on a node leaving is dropped.
        r.learners = vec![2];
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 2, 4], vec![]));
        r.learners = vec![5];
        r.caught_up = vec![5];
        d.heartbeat(heartbeat(1, vec![r.clone()], Vec::new()));
        assert_eq!(d.placement(2), Placement::Move(vec![1, 4, 5], vec![]));
        r.voters = vec![1, 4, 5];
        r.learners = Vec::new();
        // Every range reported without it (the system range and range 3
        // too): recorded gone.
        let mut sys = report(&system_desc(), false);
        sys.voters = vec![1, 4, 5];
        let mut three = report(&desc(3, &[5], None), false);
        three.voters = vec![1, 4, 5];
        d.heartbeat(heartbeat(1, vec![r, sys, three], Vec::new()));
        assert!(!d.holds(2));
        let out = d.tick(0);
        assert!(out.iter().any(|a| matches!(a, Action::Write(_))), "{out:?}");
        assert_eq!(d.nodes()[&2].state, NodeState::Gone);
        // Its heartbeats refused, it told it is gone; another cluster's
        // node refused, not told so.
        let mut hb = heartbeat(2, Vec::new(), Vec::new());
        hb.cluster = d.cluster();
        let ack = d.heartbeat(hb.clone());
        assert!(ack.refused && ack.gone);
        hb.cluster = d.cluster() ^ 1;
        let ack = d.heartbeat(hb);
        assert!(ack.refused && !ack.gone);
    }

    /// A rule over part of another cuts it back: the keys around keep
    /// theirs.
    #[test]
    fn rules_cut_back_the_ones_they_overlap() {
        let db = store();
        let mut d = load(&db);
        let rule = Rule {
            start: vec![3],
            end: Some(vec![4]),
            replicas: 5,
            require: vec![b"region=eu".to_vec()],
            lead: vec![b"region=eu".to_vec(), b"zone=a".to_vec()],
        };
        d.request(Request::Rule(rule.clone()));
        let out = d.tick(0);
        written(&mut d, &db, &out, 1);
        let starts: Vec<(Vec<u8>, Option<Vec<u8>>, u8)> = load(&db)
            .rules()
            .values()
            .map(|r| (r.start.clone(), r.end.clone(), r.replicas))
            .collect();
        assert_eq!(
            starts,
            vec![
                (vec![], Some(vec![3]), 3),
                (vec![3], Some(vec![4]), 5),
                (vec![4], None, 3),
            ]
        );
        // Its leaders' tiers too (a record of their own).
        assert_eq!(load(&db).rules()[&vec![3]], rule);
        // Range 2 starts at 1: the first rule's.
        assert_eq!(d.rule_of(2).replicas, 3);
    }

    /// A merge whose member dies before every member froze is given up:
    /// the right range thawed (its generation past, so a freeze arriving
    /// late finds nothing), the intent removed, the ranges as they were.
    #[test]
    fn a_merge_is_given_up_when_a_member_dies() {
        let db = store();
        let mut d = load(&db);
        let (left, right) = (desc(2, &[1], Some(&[5])), desc(3, &[5], None));
        let mut index = 0;
        for n in [1, 2, 3] {
            d.heartbeat(heartbeat(n, Vec::new(), Vec::new()));
            index += 1;
            let out = d.tick(index - 1);
            written(&mut d, &db, &out, index);
        }
        let reports = |r: &Descriptor, frozen| vec![report(&left, false), report(r, frozen)];
        d.heartbeat(heartbeat(1, reports(&right, false), Vec::new()));
        d.request(Request::Merge { left: 2 });
        index += 1;
        let out = d.tick(index - 1);
        written(&mut d, &db, &out, index);
        assert!(matches!(d.intent(), Some(Intent::Freeze { .. })));
        // Frozen on nodes 1 and 2; node 3 falls silent until dead.
        let out = (0..60)
            .map(|_| {
                for n in [1, 2] {
                    d.heartbeat(heartbeat(n, reports(&right, true), vec![(3, 0)]));
                }
                d.tick(index)
            })
            .find(|out| out.iter().any(|a| matches!(a, Action::Write(_))))
            .expect("given up");
        assert_eq!(d.liveness(3), Liveness::Dead);
        index += 1;
        written(&mut d, &db, &out, index);
        assert!(matches!(d.intent(), Some(Intent::Thaw { .. })));
        assert_eq!(load(&db).intent(), d.intent(), "recorded");
        let out = d.tick(index);
        let unfreeze = Admin::Unfreeze { generation: 0 }.encode();
        assert!(
            out.iter().any(|a| matches!(a, Action::Send(_, Control::Admin { range: 3, command }) if *command == unfreeze)),
            "{out:?}"
        );
        // Thawed: its generation past.
        let mut thawed = right.clone();
        thawed.generation = 1;
        d.heartbeat(heartbeat(1, reports(&thawed, false), Vec::new()));
        let out = d.tick(index);
        index += 1;
        written(&mut d, &db, &out, index);
        let after = load(&db);
        assert_eq!(after.intent(), None);
        assert!(after.history().is_empty());
        assert_eq!(after.ranges()[&3], thawed);
        assert_eq!(after.ranges()[&2], left);
    }
}
