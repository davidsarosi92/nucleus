// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Ranges as groups (PLAN.md §M19 R5b, R6): each range of keys is one
//! Raft group's state machine, and it splits and merges by commands of
//! its own log.
//!
//! A range is a [`Descriptor`] of §M18 — its keys `[start, end)`, its id
//! (the group's), a *generation* raised by every split and merge.  A
//! node's ranges share its one store (a [`nucleus_kv::Kv`]: the storage
//! engine), as §M18's do: a range's keys are the store's keys in its
//! span, and beside them, by range id, what the range's log made of it
//! (CockroachDB's range-ID-local keys): `00 27 <id> 01` the last entry
//! applied, `02` the descriptor and whether frozen, `03 <client>` a
//! client's session, `04` the range removed here for good (a
//! tombstone), `05` the members it started with.  An entry applies in
//! one transaction of the store with what it writes, so a crash leaves
//! the range at an entry's edge, and a node restarted goes on from the
//! last entry applied.
//!
//! A command for a key the range does not hold — it split or merged since
//! the client looked — is refused (*moved*), not applied: the client asks
//! again where the key is now.  So a key's history crosses splits and
//! merges unbroken.
//!
//! - **Split** (`Admin::Split`): the range keeps `[start, at)`; the new
//!   range's descriptor, members and a copy of the sessions are written
//!   in the same transaction, its keys left where they are.  Every member
//!   applies the split at the same index of the log, so each starts the
//!   new group from the same state, as a snapshot at a fixed index
//!   ([`INIT_INDEX`], [`INIT_TERM`]) with the same members — CockroachDB's
//!   split trigger and its initial log index (its documentation).  A
//!   member that never applied the split has nothing below that index:
//!   its leader sends it a snapshot.
//! - **Merge**, with the keys in place (CockroachDB's, its
//!   documentation): the two ranges' members on the same nodes, the
//!   right-hand range is *frozen* by a command of its own log
//!   (`Admin::Freeze`; it answers nothing more); once every member of it
//!   applied the freeze (CockroachDB's wait for application), the
//!   left-hand range takes it in by a command naming its frozen
//!   descriptor (`Admin::Merge`): on each node, the right-hand member's
//!   keys stay where they are, the left's now, its sessions join the
//!   left's, and it is removed for good.  The right-hand member a node
//!   holds is so kept until the left one there applied the merge
//!   ([`overlap`] and the routing's garbage collection spare it).
//!
//! Each admin command names the generation it expects, so a copy
//! committed twice (a retry) or late takes no effect.
//!
//! A node's ranges never share a key (no store shared by them may).  A
//! snapshot of a range may meet, on a node, another range's member over
//! keys it holds or will hold ([`overlap`]): a member of a range merged
//! away, which goes (as CockroachDB's replica GC queue removes a member
//! its range descriptors no longer name: the merge carried its state);
//! or a member of a live range lagging behind — whose log will take keys
//! in by a merge, or split off a range that will — and the snapshot is
//! refused until that member caught up.  What a lagging member will do is
//! what the ranges did since its generation: the routing's history of
//! splits and merges ([`Change`]).  (Neither containment nor generations
//! alone tell these cases apart: a range that took a neighbour in and
//! split again holds part of its keys only.)

use std::ops::Bound;

use nucleus_kv::{KvTxn, Result};
pub use nucleus_range::Descriptor;

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Op, Out, Value};
use crate::multi::GroupId;
use crate::mvcc::Mark;
use crate::time::Hybrid;
use crate::{Index, NodeId, Term};

/// A range's first index: its state starts as a snapshot here.
pub const INIT_INDEX: Index = 10;
/// The term of that snapshot.
pub const INIT_TERM: Term = 5;

/// The first byte of the clients' keys in the store (reserved keys start
/// with `00`).
const USER: u8 = 0x01;

/// Numbered client key `k` in the store (the simulator's keys).
pub fn key(k: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(9);
    b.push(USER);
    b.extend_from_slice(&k.to_be_bytes());
    b
}

/// The numbered client key stored as `b`.
pub fn key_number(b: &[u8]) -> Option<u64> {
    match b {
        [USER, rest @ ..] => Some(u64::from_be_bytes(rest.try_into().ok()?)),
        _ => None,
    }
}

/// Range `id` of numbered client keys `[start, end)`, of `generation`.
pub fn desc(id: GroupId, start: u64, end: Option<u64>, generation: u64) -> Descriptor {
    Descriptor {
        id,
        start: key(start),
        end: end.map(key),
        generation,
        sticky: false,
        forced: false,
    }
}

/// Whether `a` and `b` share keys.
pub fn overlaps(a: &Descriptor, b: &Descriptor) -> bool {
    let before =
        |a: &Descriptor, b: &Descriptor| a.end.as_deref().is_some_and(|e| e <= b.start.as_slice());
    let empty = |d: &Descriptor| d.end.as_deref().is_some_and(|e| e <= d.start.as_slice());
    !before(a, b) && !before(b, a) && !empty(a) && !empty(b)
}

/// The range-local keys: `00 27 <id u64> <kind>`.
pub const LOCAL: &[u8] = &[0x00, 0x27];
const APPLIED: u8 = 1;
const DESC: u8 = 2;
const SESSION: u8 = 3;
const TOMBSTONE: u8 = 4;
const VOTERS: u8 = 5;

pub(crate) fn local(id: GroupId, kind: u8) -> Vec<u8> {
    let mut k = Vec::with_capacity(11);
    k.extend_from_slice(LOCAL);
    k.extend_from_slice(&id.to_be_bytes());
    k.push(kind);
    k
}

fn session_key(id: GroupId, client: u64) -> Vec<u8> {
    let mut k = local(id, SESSION);
    k.extend_from_slice(&client.to_be_bytes());
    k
}

fn u64_of(v: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(v.try_into().ok()?))
}

fn corrupt(what: &str) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(format!("a range's {what} unreadable").into())
}

/// The keys of `[start, end)` in the store.
fn keys_in(t: &dyn KvTxn, start: &[u8], end: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
    let end = end.map_or(Bound::Unbounded, Bound::Excluded);
    t.scan(Bound::Included(start), end)?
        .map(|kv| kv.map(|(k, _)| k))
        .collect()
}

/// Every key of range `d`'s span deleted: its plain keys, and its keys'
/// versions, intents and records (§M21 T2, [`crate::mvcc`]).
fn clear(t: &mut dyn KvTxn, d: &Descriptor) -> Result<()> {
    for k in keys_in(t, &d.start, d.end.as_deref())? {
        t.delete(&k)?;
    }
    let (s, e) = crate::mvcc::span(&d.start, d.end.as_deref());
    for k in keys_in(t, &s, Some(&e))? {
        t.delete(&k)?;
    }
    Ok(())
}

/// Every local key of range `id` deleted.
fn drop_local(t: &mut dyn KvTxn, id: GroupId) -> Result<()> {
    let start = local(id, 0);
    let end = local(id, u8::MAX);
    for k in keys_in(t, &start, Some(&end))? {
        t.delete(&k)?;
    }
    Ok(())
}

fn encode_session(seq: u64, out: &Out) -> Vec<u8> {
    let mut w = Writer::default();
    w.u64(seq);
    Command::encode_out(&mut w, out);
    w.0
}

fn decode_session(v: &[u8]) -> Option<(u64, Out)> {
    let mut r = Reader::new(v);
    let seq = r.u64()?;
    let out = Command::decode_out(&mut r)?;
    r.done().then_some((seq, out))
}

/// Client `client`'s session with range `id`: its last command applied,
/// and its result.
pub(crate) fn session(t: &dyn KvTxn, id: GroupId, client: u64) -> Result<Option<(u64, Out)>> {
    t.get(&session_key(id, client))?
        .map(|v| decode_session(&v).ok_or_else(|| corrupt("session")))
        .transpose()
}

fn set_session(t: &mut dyn KvTxn, id: GroupId, client: u64, seq: u64, out: &Out) -> Result<()> {
    t.put(&session_key(id, client), &encode_session(seq, out))
}

/// Range `id`'s sessions: (client, last command, its result).
fn sessions(t: &dyn KvTxn, id: GroupId) -> Result<Vec<(u64, u64, Out)>> {
    let start = local(id, SESSION);
    let end = local(id, SESSION + 1);
    let mut all = Vec::new();
    for kv in t.scan(Bound::Included(&start), Bound::Excluded(&end))? {
        let (k, v) = kv?;
        let client = u64_of(&k[start.len()..]).ok_or_else(|| corrupt("session"))?;
        let (seq, out) = decode_session(&v).ok_or_else(|| corrupt("session"))?;
        all.push((client, seq, out));
    }
    Ok(all)
}

/// The value of client key `k` in the store.
pub fn get(t: &dyn KvTxn, k: &[u8]) -> Result<Option<Value>> {
    t.get(k)
}

/// The form of a range's stored state: 2 may hold a threshold (gh #61),
/// written only from the cluster's level of
/// [`nucleus_storage::compat::COLLECT`] and only once there is one; form 1
/// is read.
pub const STATE_VERSION: u8 = 2;

/// A range's state machine on a node: its descriptor and whether frozen,
/// as its local keys hold them (its keys and sessions in the store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    /// Its keys.
    pub desc: Descriptor,
    /// Frozen for a merge: it answers nothing more.
    pub frozen: bool,
    /// Its scan floor (§M21 T2): the highest timestamp its keys were
    /// scanned at — a write at or below it is pushed above it.
    pub floor: Mark,
    /// The threshold it is collected up to (gh #61, [`crate::mvcc`]'s
    /// *Collection*): below it nothing is read or written any more.
    pub gone: Hybrid,
    /// The versions written over since it was loaded here.
    pub over: Tally,
}

/// A count kept in memory beside a range's state, no part of it: each
/// member's its own, and any two equal.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tally(pub u64);

impl PartialEq for Tally {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Tally {}

/// A range's command of its own (not a client's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admin {
    /// The keys from `at` on split off into group `right`, of members
    /// `voters`.
    Split {
        #[allow(missing_docs)]
        at: Vec<u8>,
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        voters: Vec<NodeId>,
        /// The generation it is for.
        generation: u64,
    },
    /// The range frozen for a merge into its left neighbour.
    Freeze {
        /// The generation it is for.
        generation: u64,
    },
    /// A freeze undone, the merge given up (a member found dead before
    /// every member applied the freeze): the range thawed, its generation
    /// past — so a freeze for it, sent before and arriving late, finds
    /// nothing to freeze.
    Unfreeze {
        /// The generation it is for.
        generation: u64,
    },
    /// The right neighbour taken in, its keys where they are.
    Merge {
        #[allow(missing_docs)]
        right: GroupId,
        /// Its descriptor, frozen.
        span: Descriptor,
        /// The generation it is for (the left range's).
        generation: u64,
    },
}

/// An admin command's encoding starts with this.
const MAGIC: u8 = 0xB8;

impl Admin {
    /// As an entry's command.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(MAGIC);
        match self {
            Admin::Split {
                at,
                right,
                voters,
                generation,
            } => {
                w.u8(1);
                w.bytes(at);
                w.u64(*right);
                w.u32(u32::try_from(voters.len()).expect("fewer"));
                for &v in voters {
                    w.u64(v);
                }
                w.u64(*generation);
            }
            Admin::Freeze { generation } => {
                w.u8(2);
                w.u64(*generation);
            }
            Admin::Unfreeze { generation } => {
                w.u8(4);
                w.u64(*generation);
            }
            Admin::Merge {
                right,
                span,
                generation,
            } => {
                w.u8(3);
                w.u64(*right);
                w.bytes(&span.encode());
                w.u64(*generation);
            }
        }
        w.0
    }

    /// From an entry's command; `None` if it is not one.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.u8()? != MAGIC {
            return None;
        }
        let a = match r.u8()? {
            1 => {
                let at = r.bytes()?.to_vec();
                let right = r.u64()?;
                let n = r.u32()?;
                let mut voters = Vec::new();
                for _ in 0..n {
                    voters.push(r.u64()?);
                }
                Admin::Split {
                    at,
                    right,
                    voters,
                    generation: r.u64()?,
                }
            }
            2 => Admin::Freeze {
                generation: r.u64()?,
            },
            4 => Admin::Unfreeze {
                generation: r.u64()?,
            },
            3 => Admin::Merge {
                right: r.u64()?,
                span: Descriptor::decode(r.bytes()?).ok()?,
                generation: r.u64()?,
            },
            _ => return None,
        };
        r.done().then_some(a)
    }
}

/// What applying a command did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Not the range's, or a copy too old or too late: nothing.
    None,
    /// A client's command applied (or applied before): its answer.
    Answer {
        #[allow(missing_docs)]
        client: u64,
        #[allow(missing_docs)]
        seq: u64,
        #[allow(missing_docs)]
        out: Out,
    },
    /// A client's command for a key not held here (or the range frozen):
    /// not applied, to be asked again where the key is.
    Moved {
        #[allow(missing_docs)]
        client: u64,
        #[allow(missing_docs)]
        seq: u64,
    },
    /// Split: the new group `right`, of members `voters`, its range
    /// `state` (written to the store with the split).
    Split {
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        voters: Vec<NodeId>,
        #[allow(missing_docs)]
        state: Box<Range>,
    },
    /// Frozen.
    Frozen,
    /// Group `right` merged in: its member here removed from the store,
    /// to be removed from the node.
    Merged {
        #[allow(missing_docs)]
        right: GroupId,
    },
}

impl Range {
    /// The range of keys `desc`, not frozen.
    pub fn new(desc: Descriptor) -> Self {
        Self {
            desc,
            frozen: false,
            floor: Mark::default(),
            gone: Hybrid::ZERO,
            over: Tally::default(),
        }
    }

    /// Its id: its group's.
    pub fn id(&self) -> GroupId {
        self.desc.id
    }

    /// Whether it serves client key `k` now.
    pub fn serves(&self, k: &[u8]) -> bool {
        !self.frozen && self.desc.contains(k)
    }

    /// Its descriptor, whether frozen and its floor written.
    fn save(&self, t: &mut dyn KvTxn) -> Result<()> {
        let mut w = Writer::default();
        self.write_head(&mut w);
        w.0.extend_from_slice(&self.desc.encode());
        t.put(&local(self.id(), DESC), &w.0)
    }

    /// Whether frozen (bit 0), its floor, if it has one (bit 1; a range
    /// stored before §M21 has none), and its threshold, if it was ever
    /// collected (bit 2; [`STATE_VERSION`]).
    fn write_head(&self, w: &mut Writer) {
        let floored = self.floor != Mark::default();
        let collected = self.gone != Hybrid::ZERO;
        w.u8(u8::from(self.frozen) | (u8::from(floored) << 1) | (u8::from(collected) << 2));
        if floored {
            self.floor.write(w);
        }
        if collected {
            w.u64(self.gone.raw());
        }
    }

    fn read_head(r: &mut Reader<'_>) -> Option<(bool, Mark, Hybrid)> {
        let flags = r.u8()?;
        if flags > 7 {
            return None;
        }
        let floor = if flags & 2 != 0 {
            Mark::read(r)?
        } else {
            Mark::default()
        };
        let gone = if flags & 4 != 0 {
            Hybrid::from_raw(r.u64()?)
        } else {
            Hybrid::ZERO
        };
        Some((flags & 1 != 0, floor, gone))
    }

    fn decode_saved(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        let (frozen, floor, gone) = Self::read_head(&mut r)?;
        Some(Self {
            desc: Descriptor::decode(r.rest()).ok()?,
            frozen,
            floor,
            gone,
            over: Tally::default(),
        })
    }

    /// An entry's command applied, in transaction `t` (the caller
    /// records the entry as applied in it too, [`set_applied`]).
    pub fn apply(&mut self, t: &mut dyn KvTxn, bytes: &[u8]) -> Result<Effect> {
        let id = self.id();
        if let Some(c) = Command::decode(bytes) {
            if let Some((seq, out)) = session(t, id, c.client)? {
                if c.seq < seq {
                    return Ok(Effect::None);
                }
                if c.seq == seq {
                    return Ok(Effect::Answer {
                        client: c.client,
                        seq: c.seq,
                        out,
                    });
                }
            }
            let past = |end: Option<&[u8]>| match (end, self.desc.end.as_deref()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(e), Some(mine)) => e > mine,
            };
            if c.op.keys().iter().any(|k| !self.serves(k)) || c.op.end().is_some_and(past) {
                return Ok(Effect::Moved {
                    client: c.client,
                    seq: c.seq,
                });
            }
            let (floor, gone) = (self.floor, self.gone);
            let out = execute(t, self, &c.op)?;
            if self.floor != floor || self.gone != gone {
                self.save(t)?;
            }
            set_session(t, id, c.client, c.seq, &out)?;
            return Ok(Effect::Answer {
                client: c.client,
                seq: c.seq,
                out,
            });
        }
        // Neither: a command this build cannot read — a newer release's,
        // proposed before its gate opened, or damage.  Never skipped: the
        // others apply it, so skipping parts this member from them (the
        // silent divergence of a mixed-version cluster, PLAN.md §M29 U3).
        // The error stops the node with the entry unapplied; a release
        // that reads it goes on from there.
        let Some(a) = Admin::decode(bytes) else {
            return Err(unreadable(id, bytes));
        };
        let d = self.desc.clone();
        match a {
            Admin::Split {
                at,
                right,
                voters,
                generation,
            } if generation == d.generation
                && !self.frozen
                && at > d.start
                && d.end.as_ref().is_none_or(|e| at < *e) =>
            {
                let generation = d.generation + 1;
                let mut state = Range::new(Descriptor {
                    id: right,
                    start: at.clone(),
                    end: d.end.clone(),
                    generation,
                    sticky: false,
                    forced: false,
                });
                // Its keys were scanned as this range's were.
                state.floor = self.floor;
                state.gone = self.gone;
                self.desc.end = Some(at);
                self.desc.generation = generation;
                self.save(t)?;
                // The right range's state, its keys where they are —
                // unless held here already (from a snapshot); removed
                // here already (merged away, its state coming with the
                // merge this range's log holds), its keys are no range's
                // here: deleted (as CockroachDB's split trigger clears the
                // right-hand data of a replica destroyed before it).
                if is_destroyed(t, right)? {
                    clear(t, &state.desc)?;
                } else if load(t, right)?.is_none() {
                    create(t, &state, &voters, INIT_INDEX)?;
                    for (client, seq, out) in sessions(t, id)? {
                        set_session(t, right, client, seq, &out)?;
                    }
                }
                Ok(Effect::Split {
                    right,
                    voters,
                    state: Box::new(state),
                })
            }
            Admin::Freeze { generation } if generation == d.generation && !self.frozen => {
                self.frozen = true;
                self.save(t)?;
                Ok(Effect::Frozen)
            }
            Admin::Unfreeze { generation } if generation == d.generation => {
                self.frozen = false;
                self.desc.generation += 1;
                self.save(t)?;
                Ok(Effect::None)
            }
            Admin::Merge {
                right,
                span,
                generation,
            } if generation == d.generation
                && !self.frozen
                && d.end.as_ref() == Some(&span.start) =>
            {
                // The right range's member here, frozen as the merge
                // names it: every member applied the freeze before the
                // merge was proposed, and a node keeps it until this.
                let here = load(t, right)?;
                if here
                    .as_ref()
                    .is_none_or(|h| !h.range.frozen || h.range.desc != span)
                {
                    return Err(nucleus_kv::Error::Storage(
                        format!(
                            "range {id} merges range {right} as {span:?}, held here as {:?}",
                            here.map(|h| h.range)
                        )
                        .into(),
                    ));
                }
                self.desc.end = span.end.clone();
                self.desc.generation = d.generation.max(span.generation) + 1;
                // Its keys' scans kept: the higher floor (its marks came
                // with its keys); the higher threshold, too.
                if let Some(h) = &here {
                    self.floor.raise(h.range.floor.ts, h.range.floor.txn);
                    self.gone = self.gone.max(h.range.gone);
                }
                // Its sessions joined: each client's later command kept
                // (a client has one command out, so the later is the last
                // it was answered).
                for (client, seq, out) in sessions(t, right)? {
                    if session(t, id, client)?.is_none_or(|(s, _)| seq > s) {
                        set_session(t, id, client, seq, &out)?;
                    }
                }
                // Its member here gone, its keys the left's now.
                drop_local(t, right)?;
                t.put(&local(right, TOMBSTONE), &[])?;
                self.save(t)?;
                Ok(Effect::Merged { right })
            }
            _ => Ok(Effect::None),
        }
    }
}

/// The error of a command range `id` cannot read: what stops the node.
fn unreadable(id: u64, bytes: &[u8]) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(
        format!(
            "range {id}: a command this build (nucleus {}) cannot read — {} bytes, \
             starting {:02x?}; written by a newer release, or damaged: not skipped \
             (the other members apply it) — this node stops, and goes on from it \
             under a release that reads it",
            env!("CARGO_PKG_VERSION"),
            bytes.len(),
            &bytes[..bytes.len().min(4)]
        )
        .into(),
    )
}

/// A client's operation run on the store: its result.
fn execute(t: &mut dyn KvTxn, range: &mut Range, op: &Op) -> Result<Out> {
    Ok(match op {
        Op::Put { key, value } => {
            t.put(key, value)?;
            None
        }
        Op::Cas { key, from, to } => {
            let was = t.get(key)?;
            if was == *from {
                match to {
                    Some(v) => t.put(key, v)?,
                    None => t.delete(key)?,
                }
            }
            was
        }
        Op::Delete { key } => {
            let was = t.get(key)?;
            if was.is_some() {
                t.delete(key)?;
            }
            was
        }
        Op::Get { key } => t.get(key)?,
        Op::Txn(op) => Some(
            crate::mvcc::apply(t, &mut range.floor, &mut range.gone, &mut range.over.0, op)?
                .encode(),
        ),
        Op::Batch { writes } => {
            for (k, v) in writes {
                match v {
                    Some(v) => t.put(k, v)?,
                    None => t.delete(k)?,
                }
            }
            None
        }
    })
}

/// Range `range` written as new, of members `voters`, as of entry
/// `index` (a range the cluster starts with, or split off).
pub fn create(t: &mut dyn KvTxn, range: &Range, voters: &[NodeId], index: Index) -> Result<()> {
    range.save(t)?;
    let mut v = Vec::with_capacity(voters.len() * 8);
    for &n in voters {
        v.extend_from_slice(&n.to_be_bytes());
    }
    t.put(&local(range.id(), VOTERS), &v)?;
    set_applied(t, range.id(), index)
}

/// Range `id`'s entries applied up to `index`.
pub fn set_applied(t: &mut dyn KvTxn, id: GroupId, index: Index) -> Result<()> {
    t.put(&local(id, APPLIED), &index.to_be_bytes())
}

/// What the store holds of a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    #[allow(missing_docs)]
    pub range: Range,
    /// The last entry applied.
    pub applied: Index,
    /// The members it started with.
    pub voters: Vec<NodeId>,
}

/// What the store holds of range `id`; `None`: nothing.
pub fn load(t: &dyn KvTxn, id: GroupId) -> Result<Option<Stored>> {
    let Some(d) = t.get(&local(id, DESC))? else {
        return Ok(None);
    };
    let range = Range::decode_saved(&d).ok_or_else(|| corrupt("descriptor"))?;
    let applied = t
        .get(&local(id, APPLIED))?
        .and_then(|v| u64_of(&v))
        .ok_or_else(|| corrupt("applied index"))?;
    let voters = t
        .get(&local(id, VOTERS))?
        .unwrap_or_default()
        .chunks(8)
        .map(|c| u64_of(c).ok_or_else(|| corrupt("members")))
        .collect::<Result<_>>()?;
    Ok(Some(Stored {
        range,
        applied,
        voters,
    }))
}

/// The ranges the store holds.
pub fn stored(t: &dyn KvTxn) -> Result<Vec<GroupId>> {
    let end = [0x00, 0x28];
    let mut ids = Vec::new();
    for kv in t.scan(Bound::Included(LOCAL), Bound::Excluded(&end))? {
        let (k, _) = kv?;
        if k.len() == LOCAL.len() + 9 && k[k.len() - 1] == DESC {
            ids.push(u64_of(&k[LOCAL.len()..LOCAL.len() + 8]).ok_or_else(|| corrupt("key"))?);
        }
    }
    Ok(ids)
}

/// Of committed transaction `txn`'s writes `keys`, those this store does
/// not show to be resolved: a range of `here` that serves the key and is
/// collected up to `ts`, the commit's, or later applied every intent of
/// it — one that came after its threshold it refused — so one not there
/// is resolved.  (Of another range nothing is known.)
pub fn unresolved(
    t: &dyn KvTxn,
    here: &[Range],
    keys: &[Vec<u8>],
    txn: crate::mvcc::TxnId,
    ts: Hybrid,
) -> Result<Vec<Vec<u8>>> {
    let mut open = Vec::new();
    for k in keys {
        let told = here.iter().any(|r| r.gone >= ts && r.serves(k));
        if !told || crate::mvcc::intent(t, k)?.is_some_and(|i| i.txn == txn) {
            open.push(k.clone());
        }
    }
    Ok(open)
}

/// Whether range `id` was removed here for good.
pub fn is_destroyed(t: &dyn KvTxn, id: GroupId) -> Result<bool> {
    Ok(t.get(&local(id, TOMBSTONE))?.is_some())
}

/// Range `id`'s member dropped here, its id not refused (its node no
/// longer a member: collected): its local keys deleted, and its keys
/// unless `keep_keys` (another range here holds some of them).
pub fn forget(t: &mut dyn KvTxn, id: GroupId, keep_keys: bool) -> Result<()> {
    if !keep_keys && let Some(s) = load(t, id)? {
        clear(t, &s.range.desc)?;
    }
    drop_local(t, id)
}

/// Range `id`'s member removed here for good: its keys deleted (if it
/// holds any: a range merged away gave them to its left neighbour
/// already), its local keys too, its id refused from now on.
pub fn destroy(t: &mut dyn KvTxn, id: GroupId) -> Result<()> {
    if let Some(s) = load(t, id)? {
        clear(t, &s.range.desc)?;
    }
    drop_local(t, id)?;
    t.put(&local(id, TOMBSTONE), &[])
}

/// A range's state: what a snapshot of it carries (and a merge, of the
/// range it takes in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    #[allow(missing_docs)]
    pub range: Range,
    /// The members it started with.
    pub voters: Vec<NodeId>,
    /// Its keys and values, in order: its plain keys, then its keys'
    /// versions, intents and records ([`crate::mvcc`]), as stored.
    pub pairs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Its sessions: (client, last command, its result).
    pub sessions: Vec<(u64, u64, Out)>,
}

impl Image {
    /// Range `id`'s state as the store holds it, read in `t` (its
    /// applied index, [`load`], the same read's); `None`: nothing.
    pub fn read(t: &dyn KvTxn, id: GroupId) -> Result<Option<Self>> {
        let Some(s) = load(t, id)? else {
            return Ok(None);
        };
        let d = &s.range.desc;
        let end = d.end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = t
            .scan(Bound::Included(&d.start), end)?
            .collect::<Result<_>>()?;
        pairs.extend(crate::mvcc::entries(t, &d.start, d.end.as_deref())?);
        Ok(Some(Self {
            sessions: sessions(t, id)?,
            range: s.range,
            voters: s.voters,
            pairs,
        }))
    }

    /// Installed as range `id`'s state as of entry `index`: the keys its
    /// member here held, and those of its span, replaced.
    pub fn install(&self, t: &mut dyn KvTxn, index: Index) -> Result<()> {
        let id = self.range.id();
        if let Some(old) = load(t, id)? {
            clear(t, &old.range.desc)?;
        }
        clear(t, &self.range.desc)?;
        drop_local(t, id)?;
        create(t, &self.range, &self.voters, index)?;
        for (k, v) in &self.pairs {
            t.put(k, v)?;
        }
        for (client, seq, out) in &self.sessions {
            set_session(t, id, *client, *seq, out)?;
        }
        Ok(())
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        self.range.write_head(w);
        w.bytes(&self.range.desc.encode());
        w.u32(u32::try_from(self.voters.len()).expect("fewer"));
        for &v in &self.voters {
            w.u64(v);
        }
        w.u32(u32::try_from(self.pairs.len()).expect("fewer"));
        for (k, v) in &self.pairs {
            w.bytes(k);
            w.bytes(v);
        }
        w.u32(u32::try_from(self.sessions.len()).expect("fewer"));
        for (client, seq, out) in &self.sessions {
            w.u64(*client);
            w.bytes(&encode_session(*seq, out));
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Option<Self> {
        let (frozen, floor, gone) = Range::read_head(r)?;
        let desc = Descriptor::decode(r.bytes()?).ok()?;
        let voters = (0..r.u32()?).map(|_| r.u64()).collect::<Option<_>>()?;
        let pairs = (0..r.u32()?)
            .map(|_| Some((r.bytes()?.to_vec(), r.bytes()?.to_vec())))
            .collect::<Option<_>>()?;
        let sessions = (0..r.u32()?)
            .map(|_| {
                let client = r.u64()?;
                let (seq, out) = decode_session(r.bytes()?)?;
                Some((client, seq, out))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            range: Range {
                desc,
                frozen,
                floor,
                gone,
                over: Tally::default(),
            },
            voters,
            pairs,
            sessions,
        })
    }
}

/// A split or a merge done, as the routing remembers it, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// `left` split, `right` made of its keys from some on.
    Split {
        #[allow(missing_docs)]
        left: GroupId,
        #[allow(missing_docs)]
        right: GroupId,
        /// `left`'s generation from then on.
        generation: u64,
    },
    /// `right`, of keys `span`, merged into `left`.
    Merge {
        #[allow(missing_docs)]
        left: GroupId,
        #[allow(missing_docs)]
        right: GroupId,
        #[allow(missing_docs)]
        span: Descriptor,
        /// `left`'s generation from then on.
        generation: u64,
    },
}

/// Whether range `g` was merged away, by `history`.
pub fn merged_away(g: GroupId, history: &[Change]) -> bool {
    history
        .iter()
        .any(|c| matches!(c, Change::Merge { right, .. } if *right == g))
}

/// The keys a member of range `g` as `d` holds, and those it will take
/// in once its log catches up — itself, or a range it splits off, by a
/// merge — as `history` says happened since its generation.
fn future<'a>(g: GroupId, d: &'a Descriptor, history: &'a [Change]) -> Vec<&'a Descriptor> {
    let mut spans = vec![d];
    let mut lineage = std::collections::BTreeSet::from([g]);
    // Its own changes count from its generation on; those of the ranges
    // it splits off, from their start.
    let ahead = |left: GroupId, generation: u64| left != g || generation > d.generation;
    for c in history {
        match c {
            &Change::Split {
                left,
                right,
                generation,
            } if lineage.contains(&left) && ahead(left, generation) => {
                lineage.insert(right);
            }
            Change::Merge {
                left,
                span,
                generation,
                ..
            } if lineage.contains(left) && ahead(*left, *generation) => spans.push(span),
            _ => {}
        }
    }
    spans
}

/// What a snapshot of range `g` as `desc` may do on a node whose other
/// ranges' members (initialized ones: `local`) it meets: the members it
/// replaces — of ranges merged away, over keys it holds (a member merged
/// away sharing none is kept: a merge in this range's log, or another's
/// here, may yet take its keys in where they are) — or `None` if it meets
/// a live one, each side over the keys it holds or will take in once its
/// log catches up, as the ranges' `history` says (the snapshot may be
/// older than a merge too): refused until the two agree.
pub fn overlap(
    g: GroupId,
    desc: &Descriptor,
    local: &[(GroupId, Descriptor)],
    history: &[Change],
) -> Option<Vec<GroupId>> {
    let mine = future(g, desc, history);
    let mut gone = Vec::new();
    for (o, d) in local {
        if merged_away(*o, history) {
            if overlaps(desc, d) {
                gone.push(*o);
            }
            continue;
        }
        let theirs = future(*o, d, history);
        if mine.iter().any(|a| theirs.iter().any(|b| overlaps(a, b))) {
            return None;
        }
    }
    Some(gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_kv::{Database, Kv as _, Options, TxnOptions};

    fn engine() -> Database {
        Database::open_in_memory(Options::in_memory()).unwrap()
    }

    /// `bytes` applied to `r` in a transaction of its own.
    fn run(db: &Database, r: &mut Range, bytes: &[u8]) -> Effect {
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let e = r.apply(t.as_mut(), bytes).unwrap();
        t.commit().unwrap();
        e
    }

    fn read(db: &Database, k: u64) -> Option<u64> {
        get(db.begin(TxnOptions::read_only()).unwrap().as_ref(), &key(k))
            .unwrap()
            .map(|v| u64_of(&v).unwrap())
    }

    fn v(n: u64) -> Vec<u8> {
        n.to_be_bytes().to_vec()
    }

    fn cmd(client: u64, seq: u64, op: Op) -> Vec<u8> {
        Command { client, seq, op }.encode()
    }

    fn put(client: u64, seq: u64, k: u64, value: u64) -> Vec<u8> {
        cmd(
            client,
            seq,
            Op::Put {
                key: key(k),
                value: v(value),
            },
        )
    }

    fn answer(client: u64, seq: u64) -> Effect {
        Effect::Answer {
            client,
            seq,
            out: None,
        }
    }

    #[test]
    fn a_command_retried_takes_effect_once() {
        let db = engine();
        let mut r = Range::new(desc(1, 0, None, 0));
        let cas = cmd(
            7,
            2,
            Op::Cas {
                key: key(1),
                from: Some(v(10)),
                to: Some(v(11)),
            },
        );
        let swapped = Effect::Answer {
            client: 7,
            seq: 2,
            out: Some(v(10)),
        };
        assert_eq!(run(&db, &mut r, &put(7, 1, 1, 10)), answer(7, 1));
        assert_eq!(run(&db, &mut r, &cas), swapped);
        // Another client's write between: the retry of 2 is answered as
        // before and does not swap again.
        assert_eq!(run(&db, &mut r, &put(8, 1, 1, 10)), answer(8, 1));
        assert_eq!(run(&db, &mut r, &cas), swapped);
        assert_eq!(read(&db, 1), Some(10));
        // An older command arriving late is not applied.
        assert_eq!(run(&db, &mut r, &put(7, 1, 1, 99)), Effect::None);
        // One this build cannot read — a newer release's kind of command,
        // a known kind with more than it knows, or neither magic — is an
        // error, never skipped (§M29 U3).
        let mut longer = put(7, 2, 1, 5);
        longer.push(0);
        for bytes in [vec![MAGIC, 99, 0, 0], longer, vec![0x42; 9], Vec::new()] {
            let mut t = db.begin(TxnOptions::default()).unwrap();
            let e = r.apply(t.as_mut(), &bytes).unwrap_err().to_string();
            assert!(
                e.contains("cannot read") && e.contains("not skipped"),
                "{e}"
            );
        }
        assert_eq!(read(&db, 1), Some(10));
        assert_eq!(read(&db, 1), Some(10));
        let c = Command {
            client: 7,
            seq: 3,
            op: Op::Get { key: key(1) },
        };
        assert_eq!(Command::decode(&c.encode()), Some(c.clone()));
        assert_eq!(Command::decode(&5u64.to_be_bytes()), None);
    }

    /// A transaction's intents, versions and record on a range: each
    /// side of a split carries its own in a snapshot, and a key the range
    /// does not serve is refused (PLAN.md §M21 T2).
    #[test]
    fn transactional_keys_split_with_their_ranges() {
        use crate::mvcc::{Intent, Outcome, RecordOp, TxnOp, TxnOut, Written};
        use crate::time::Hybrid;
        let db = engine();
        let mut l = Range::new(desc(1, 0, None, 0));
        let mut t = db.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &l, &[1], INIT_INDEX).unwrap();
        t.commit().unwrap();
        let mut seq = 0;
        let mut txn = |db: &Database, r: &mut Range, op: TxnOp| {
            seq += 1;
            match run(db, r, &cmd(1, seq, Op::Txn(op))) {
                Effect::Answer { out, .. } => Some(TxnOut::decode(&out.unwrap()).unwrap()),
                _ => None,
            }
        };
        let intent = |k: u64| Intent {
            txn: 7,
            ts: Hybrid::at(10),
            anchor: key(3),
            value: Some(v(k)),
        };
        let begin = TxnOp::Record {
            anchor: key(3),
            txn: 7,
            op: RecordOp::Begin {
                ts: Hybrid::at(10),
                now: Hybrid::at(10),
            },
        };
        assert!(txn(&db, &mut l, begin).is_some());
        // A scan at 9 raises the floor: both sides keep it.
        let scan = |end: Option<u64>| TxnOp::Scan {
            start: key(0),
            end: end.map(key),
            ts: Hybrid::at(9),
            limit: Hybrid::at(9),
            txn: None,
            max: 100,
        };
        assert!(txn(&db, &mut l, scan(None)).is_some());
        assert_eq!(l.floor.ts, Hybrid::at(9));
        for k in [3, 8] {
            let w = TxnOp::Write {
                key: key(k),
                intent: intent(k),
            };
            assert_eq!(
                txn(&db, &mut l, w),
                Some(TxnOut::Written(Written::Done(Hybrid::at(10))))
            );
        }
        let resolve = |k: u64| TxnOp::Resolve {
            key: key(k),
            txn: 7,
            outcome: Outcome::Commit(Hybrid::at(11)),
        };
        assert_eq!(txn(&db, &mut l, resolve(8)), Some(TxnOut::Resolved(true)));
        let split = Admin::Split {
            at: key(5),
            right: 2,
            voters: vec![1],
            generation: 0,
        };
        let Effect::Split { state, .. } = run(&db, &mut l, &split.encode()) else {
            panic!("split");
        };
        let mut r = *state;
        let t = db.begin(TxnOptions::read_only()).unwrap();
        let left = Image::read(t.as_ref(), 1).unwrap().unwrap();
        let right = Image::read(t.as_ref(), 2).unwrap().unwrap();
        let keys = |i: &Image| -> Vec<Vec<u8>> {
            i.pairs
                .iter()
                .filter_map(|(k, _)| crate::mvcc::key_of(k))
                .collect()
        };
        // Left: key 3's intent and the record beside it; right: key 8's
        // version.
        assert_eq!(keys(&left), vec![key(3), key(3)]);
        assert_eq!(keys(&right), vec![key(8)]);
        assert_eq!(r.floor.ts, Hybrid::at(9));
        assert_eq!(right.range.floor.ts, Hybrid::at(9));
        let mut w = Writer::default();
        right.encode(&mut w);
        assert_eq!(Image::decode(&mut Reader::new(&w.0)), Some(right));
        drop(t);
        // A span past the left's end is refused there.
        assert_eq!(txn(&db, &mut l, scan(None)), None);
        assert_eq!(txn(&db, &mut l, scan(Some(6))), None);
        assert!(txn(&db, &mut l, scan(Some(5))).is_some());
        // Key 3 is the left's now: refused on the right.
        assert_eq!(txn(&db, &mut r, resolve(3)), None);
        assert_eq!(txn(&db, &mut l, resolve(3)), Some(TxnOut::Resolved(true)));
    }

    #[test]
    fn a_split_and_a_merge_keep_every_key_and_answer() {
        let db = engine();
        let mut l = Range::new(desc(1, 0, None, 0));
        let mut t = db.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &l, &[1, 2, 3], INIT_INDEX).unwrap();
        t.commit().unwrap();
        assert_eq!(run(&db, &mut l, &put(1, 1, 3, 30)), answer(1, 1));
        assert_eq!(run(&db, &mut l, &put(1, 2, 8, 80)), answer(1, 2));
        let split = Admin::Split {
            at: key(5),
            right: 2,
            voters: vec![1, 2, 3],
            generation: 0,
        };
        assert_eq!(Admin::decode(&split.encode()), Some(split.clone()));
        let Effect::Split { state, .. } = run(&db, &mut l, &split.encode()) else {
            panic!("split");
        };
        let mut r = *state;
        // Applied once: a copy is too old.
        assert_eq!(run(&db, &mut l, &split.encode()), Effect::None);
        assert_eq!(l.desc, desc(1, 0, Some(5), 1));
        assert_eq!(r.desc, desc(2, 5, None, 1));
        // What the store holds of each: the right one as of its first
        // index, of the split's members.
        let t = db.begin(TxnOptions::read_only()).unwrap();
        assert_eq!(load(t.as_ref(), 1).unwrap().unwrap().range, l);
        let right = load(t.as_ref(), 2).unwrap().unwrap();
        assert_eq!(
            (right.range, right.applied, right.voters),
            (r.clone(), INIT_INDEX, vec![1, 2, 3])
        );
        assert_eq!(stored(t.as_ref()).unwrap(), vec![1, 2]);
        let image = Image::read(t.as_ref(), 2).unwrap().unwrap();
        assert_eq!(image.pairs, vec![(key(8), 80u64.to_be_bytes().to_vec())]);
        drop(t);
        // A retry of a command applied before the split is answered on
        // either side; a new command for the other side's key moves.
        assert_eq!(run(&db, &mut r, &put(1, 2, 8, 80)), answer(1, 2));
        assert_eq!(
            run(&db, &mut l, &put(1, 3, 9, 90)),
            Effect::Moved { client: 1, seq: 3 }
        );
        assert_eq!(run(&db, &mut r, &put(1, 3, 9, 90)), answer(1, 3));
        // Frozen: nothing more applied there.
        let freeze = Admin::Freeze { generation: 1 };
        assert_eq!(run(&db, &mut r, &freeze.encode()), Effect::Frozen);
        assert_eq!(
            run(&db, &mut r, &put(2, 1, 9, 1)),
            Effect::Moved { client: 2, seq: 1 }
        );
        let frozen = Range {
            frozen: true,
            ..Range::new(r.desc.clone())
        };
        assert_eq!(r, frozen);
        let merge = Admin::Merge {
            right: 2,
            span: r.desc.clone(),
            generation: 1,
        };
        assert_eq!(Admin::decode(&merge.encode()), Some(merge.clone()));
        let unfreeze = Admin::Unfreeze { generation: 4 };
        assert_eq!(Admin::decode(&unfreeze.encode()), Some(unfreeze));
        // A store whose right range is not frozen as the merge names it
        // (not held, or not frozen): the merge cannot take place there —
        // never so, as every member applied the freeze first.
        let other = engine();
        let mut l2 = Range::new(desc(1, 0, Some(5), 1));
        let mut t = other.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &l2, &[1, 2, 3], 20).unwrap();
        t.commit().unwrap();
        let mut t = other.begin(TxnOptions::default()).unwrap();
        assert!(l2.apply(t.as_mut(), &merge.encode()).is_err());
        create(t.as_mut(), &Range::new(desc(2, 5, None, 1)), &[1, 2, 3], 20).unwrap();
        assert!(l2.apply(t.as_mut(), &merge.encode()).is_err());
        drop(t);
        assert_eq!(
            run(&db, &mut l, &merge.encode()),
            Effect::Merged { right: 2 }
        );
        assert_eq!(run(&db, &mut l, &merge.encode()), Effect::None);
        assert_eq!(l.desc, desc(1, 0, None, 2));
        assert_eq!(
            (read(&db, 3), read(&db, 8), read(&db, 9)),
            (Some(30), Some(80), Some(90))
        );
        // The right range gone from the store, for good.
        let t = db.begin(TxnOptions::read_only()).unwrap();
        assert_eq!(load(t.as_ref(), 2).unwrap(), None);
        assert!(is_destroyed(t.as_ref(), 2).unwrap());
        assert_eq!(stored(t.as_ref()).unwrap(), vec![1]);
        drop(t);
        // A copy of the merge, late, after the range split again at the
        // same key: it names an older generation, and does nothing (else
        // it would take the frozen keys in again, over the new range's).
        let resplit = Admin::Split {
            at: key(5),
            right: 3,
            voters: vec![1, 2, 3],
            generation: 2,
        };
        let mut again = l.clone();
        let saved = l.clone();
        assert!(matches!(
            run(&db, &mut again, &resplit.encode()),
            Effect::Split { .. }
        ));
        assert_eq!(again.desc.end, Some(key(5)));
        assert_eq!(run(&db, &mut again, &merge.encode()), Effect::None);
        // The sessions merged: client 1's last is 3.
        let mut l = saved;
        assert_eq!(run(&db, &mut l, &put(1, 3, 9, 90)), answer(1, 3));
        assert_eq!(run(&db, &mut l, &put(1, 2, 9, 1)), Effect::None);
        // A split applied late, its right range removed here already (by
        // the merge to come): the right's keys deleted, no range made.
        let late = engine();
        let mut l = Range::new(desc(1, 0, None, 0));
        let mut t = late.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &l, &[1, 2, 3], INIT_INDEX).unwrap();
        destroy(t.as_mut(), 2).unwrap();
        t.commit().unwrap();
        run(&late, &mut l, &put(1, 1, 8, 80));
        assert!(matches!(
            run(&late, &mut l, &split.encode()),
            Effect::Split { .. }
        ));
        let t = late.begin(TxnOptions::read_only()).unwrap();
        assert_eq!(
            (
                get(t.as_ref(), &key(8)).unwrap(),
                load(t.as_ref(), 2).unwrap()
            ),
            (None, None)
        );
    }

    #[test]
    fn a_snapshot_replaces_what_its_member_held_and_destroy_clears() {
        let db = engine();
        let mut r = Range::new(desc(1, 0, Some(10), 0));
        let mut t = db.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &r, &[1], INIT_INDEX).unwrap();
        t.commit().unwrap();
        for (seq, k) in [(1, 2), (2, 7)] {
            run(&db, &mut r, &put(1, seq, k, k * 10));
        }
        // A snapshot of the range after a split at 5 elsewhere: its keys
        // from 5 on are no longer this range's, nor any here.
        let image = Image {
            range: Range::new(desc(1, 0, Some(5), 1)),
            voters: vec![1, 2],
            pairs: vec![(key(3), 33u64.to_be_bytes().to_vec())],
            sessions: vec![(1, 9, Some(v(4)))],
        };
        let mut w = Writer::default();
        image.encode(&mut w);
        assert_eq!(Image::decode(&mut Reader::new(&w.0)), Some(image.clone()));
        let mut t = db.begin(TxnOptions::default()).unwrap();
        image.install(t.as_mut(), 40).unwrap();
        t.commit().unwrap();
        assert_eq!(
            (read(&db, 2), read(&db, 3), read(&db, 7)),
            (None, Some(33), None)
        );
        let t = db.begin(TxnOptions::read_only()).unwrap();
        let s = load(t.as_ref(), 1).unwrap().unwrap();
        assert_eq!((s.applied, s.voters), (40, vec![1, 2]));
        assert_eq!(Image::read(t.as_ref(), 1).unwrap(), Some(image));
        drop(t);
        let mut t = db.begin(TxnOptions::default()).unwrap();
        destroy(t.as_mut(), 1).unwrap();
        t.commit().unwrap();
        let t = db.begin(TxnOptions::read_only()).unwrap();
        assert_eq!(read(&db, 3), None);
        assert_eq!(load(t.as_ref(), 1).unwrap(), None);
        assert!(is_destroyed(t.as_ref(), 1).unwrap());
        assert_eq!(stored(t.as_ref()).unwrap(), Vec::<GroupId>::new());
    }

    #[test]
    fn a_snapshot_replaces_ranges_merged_away_and_waits_for_a_split() {
        let d = |start, end, generation| desc(0, start, end, generation);
        // Range 2 ([5, ∞) then) merged into range 1, which took
        // generation 3; then range 1 split at 6 into range 4.
        let mut history = vec![Change::Merge {
            left: 1,
            right: 2,
            span: d(5, None, 1),
            generation: 3,
        }];
        // The left range's snapshot, merged since: the right one's
        // member goes — also when the left range split again since and
        // holds part of its keys only.
        assert_eq!(
            overlap(
                0,
                &d(0, None, 3),
                &[(2, d(5, None, 1)), (3, d(9, Some(9), 0))],
                &history
            ),
            Some(vec![2])
        );
        assert_eq!(
            overlap(0, &d(0, Some(7), 5), &[(2, d(5, None, 1))], &history),
            Some(vec![2])
        );
        // The left range's snapshot from before the merge: the right
        // one's member kept, its keys for the merge to take in.
        assert_eq!(
            overlap(1, &d(0, Some(5), 1), &[(2, d(5, None, 1))], &history),
            Some(vec![])
        );
        // The right range's snapshot on a node whose left range has not
        // applied the split: refused.
        assert_eq!(
            overlap(0, &d(5, None, 1), &[(1, d(0, None, 0))], &history),
            None
        );
        // An old snapshot of the left range, before the split, on a node
        // holding the right range: refused.
        assert_eq!(
            overlap(0, &d(0, None, 0), &[(3, d(5, None, 1))], &history),
            None
        );
        assert_eq!(
            overlap(0, &d(0, Some(5), 1), &[(3, d(5, None, 1))], &history),
            Some(vec![])
        );
        // Range 4's snapshot on a node whose range 1 has yet to apply the
        // merge (holding [0, 5) still, generation 1) is refused — range 1
        // will take [5, ∞) in; not once it did.
        history.push(Change::Split {
            left: 1,
            right: 4,
            generation: 4,
        });
        assert_eq!(
            overlap(0, &d(6, None, 4), &[(1, d(0, Some(5), 1))], &history),
            None
        );
        assert_eq!(
            overlap(0, &d(6, None, 4), &[(1, d(0, Some(6), 4))], &history),
            Some(vec![])
        );
        // Range 1, lagging before a split at 1 into range 5, which then
        // took range 6 ([8, ∞)) in: range 5 will hold [8, ∞), so a
        // snapshot over it is refused.
        let history = [
            Change::Split {
                left: 1,
                right: 5,
                generation: 1,
            },
            Change::Merge {
                left: 5,
                right: 6,
                span: d(8, None, 0),
                generation: 2,
            },
        ];
        assert_eq!(
            overlap(0, &d(9, None, 3), &[(1, d(0, Some(8), 0))], &history),
            None
        );
        assert_eq!(
            overlap(0, &d(9, None, 3), &[(1, d(0, Some(1), 1))], &history),
            Some(vec![])
        );
        // The snapshot older than a merge: range 4 as [3, 4) before it
        // took range 6 ([4, ∞)) in and split range 7 off at 4 again — on
        // a node holding range 7, refused (range 4 will take [4, ∞) in);
        // range 4 as it is now, let in.
        let history = [
            Change::Merge {
                left: 4,
                right: 6,
                span: d(4, None, 5),
                generation: 6,
            },
            Change::Split {
                left: 4,
                right: 7,
                generation: 7,
            },
        ];
        assert_eq!(
            overlap(4, &d(3, Some(4), 5), &[(7, d(4, None, 7))], &history),
            None
        );
        assert_eq!(
            overlap(4, &d(3, Some(4), 7), &[(7, d(4, None, 7))], &history),
            Some(vec![])
        );
    }

    #[test]
    fn a_threshold_is_stored_split_merged_and_sent() {
        let db = engine();
        let mut l = Range::new(desc(1, 0, None, 0));
        let mut t = db.begin(TxnOptions::default()).unwrap();
        create(t.as_mut(), &l, &[1], INIT_INDEX).unwrap();
        t.commit().unwrap();
        let collect = |k: u64, at| {
            Op::Txn(crate::mvcc::TxnOp::Collect {
                start: key(k),
                threshold: Hybrid::at(at),
                keys: Vec::new(),
                most: 1,
                records: vec![],
            })
        };
        run(&db, &mut l, &cmd(9, 1, collect(0, 10)));
        assert_eq!(l.gone, Hybrid::at(10));
        let held = |id| {
            let t = db.begin(TxnOptions::read_only()).unwrap();
            load(t.as_ref(), id).unwrap().unwrap().range
        };
        assert_eq!(held(1), l);
        let split = Admin::Split {
            at: key(5),
            right: 2,
            voters: vec![1],
            generation: 0,
        };
        let Effect::Split { state, .. } = run(&db, &mut l, &split.encode()) else {
            panic!("split");
        };
        let mut r = *state;
        assert_eq!(r.gone, Hybrid::at(10));
        run(&db, &mut r, &cmd(9, 2, collect(5, 20)));
        // A snapshot's image carries it.
        let t = db.begin(TxnOptions::read_only()).unwrap();
        let image = Image::read(t.as_ref(), 2).unwrap().unwrap();
        drop(t);
        let mut w = Writer::default();
        image.encode(&mut w);
        let back = Image::decode(&mut Reader::new(&w.0)).unwrap();
        assert_eq!(back.range.gone, Hybrid::at(20));
        // Merged: the higher.
        let g = r.desc.generation;
        run(&db, &mut r, &Admin::Freeze { generation: g }.encode());
        let merge = Admin::Merge {
            right: 2,
            span: r.desc.clone(),
            generation: l.desc.generation,
        };
        run(&db, &mut l, &merge.encode());
        assert_eq!((l.gone, held(1).gone), (Hybrid::at(20), Hybrid::at(20)));
    }
}
