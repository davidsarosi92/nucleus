//! Ranges as groups (PLAN.md §M19 R5b): each range of keys is one Raft
//! group's state machine, and it splits and merges by commands of its
//! own log.
//!
//! A range holds the keys in `[start, end)`, a *generation* raised by
//! every split and merge, and its store ([`Kv`]).  A command for a key
//! it does not hold — the range split or merged since the client looked
//! — is refused (*moved*), not applied: the client asks again where the
//! key is now.  So a key's history crosses splits and merges unbroken.
//!
//! - **Split** (`Admin::Split`): the range keeps `[start, at)`; the keys
//!   from `at` on, and a copy of the sessions, make the new range's
//!   state.  Every member applies the split at the same index of the
//!   log, so each starts the new group from the same state, as a
//!   snapshot at a fixed index ([`INIT_INDEX`], [`INIT_TERM`]) with the
//!   same members — CockroachDB's split trigger and its initial log
//!   index (its documentation).  A member that never applied the split
//!   has nothing below that index: its leader sends it a snapshot.
//! - **Merge**, in two steps (CockroachDB's subsume, its documentation):
//!   the right-hand range is *frozen* by a command of its own log
//!   (`Admin::Freeze`; it answers nothing more), then the left-hand range
//!   takes its keys and sessions in by a command carrying the frozen
//!   state (`Admin::Merge`) — so the right-hand members need not be
//!   caught up or colocated.  The right-hand group is then removed for
//!   good on each node (a tombstone, [`crate::LogStore::tombstone`]).
//!
//! Each admin command names the generation it expects, so a copy
//! committed twice (a retry) or late takes no effect.
//!
//! A node's ranges never share a key (as no store shared by them may).
//! A snapshot of a range may meet, on a node, another range's member
//! over keys it holds or will hold ([`overlap`]): a member of a range
//! merged away, which goes (as CockroachDB's replica GC queue removes a
//! member its range descriptors no longer name: the merge carried its
//! state); or a member of a live range lagging behind — whose log will
//! take keys in by a merge, or split off a range that will — and the
//! snapshot is refused until that member caught up.  What a lagging
//! member will do is what the ranges did since its generation: the
//! routing's history of splits and merges ([`Change`]).  (Neither
//! containment nor generations alone tell these cases apart: a range
//! that took a neighbour in and split again holds part of its keys
//! only.)

use crate::codec::{Reader, Writer};
use crate::kv::{Command, Key, Kv, Out};
use crate::multi::GroupId;
use crate::{Index, NodeId, Term};

/// A range's first index: its state starts as a snapshot here.
pub const INIT_INDEX: Index = 10;
/// The term of that snapshot.
pub const INIT_TERM: Term = 5;

/// A range's keys and generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Desc {
    /// Its first key.
    pub start: Key,
    /// Past its last key (`None`: no end).
    pub end: Option<Key>,
    /// Raised by every split and merge.
    pub generation: u64,
}

impl Desc {
    /// Whether it holds `key`.
    pub fn holds(&self, key: Key) -> bool {
        key >= self.start && self.end.is_none_or(|e| key < e)
    }

    /// Whether it and `other` share keys.
    pub fn overlaps(&self, other: &Desc) -> bool {
        let before = |a: &Desc, b: &Desc| a.end.is_some_and(|e| e <= b.start);
        !before(self, other) && !before(other, self) && !self.is_empty() && !other.is_empty()
    }

    /// Whether every key of `other` is its.
    pub fn contains(&self, other: &Desc) -> bool {
        other.start >= self.start
            && match (self.end, other.end) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(a), Some(b)) => b <= a,
            }
    }

    fn is_empty(&self) -> bool {
        self.end.is_some_and(|e| e <= self.start)
    }

    fn encode(&self, w: &mut Writer) {
        w.u64(self.start);
        match self.end {
            Some(e) => {
                w.u8(1);
                w.u64(e);
            }
            None => w.u8(0),
        }
        w.u64(self.generation);
    }

    fn decode(r: &mut Reader<'_>) -> Option<Self> {
        let start = r.u64()?;
        let end = match r.u8()? {
            0 => None,
            1 => Some(r.u64()?),
            _ => return None,
        };
        Some(Self {
            start,
            end,
            generation: r.u64()?,
        })
    }
}

/// A range's state machine.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Range {
    /// Its keys.
    pub desc: Desc,
    /// Frozen for a merge: it answers nothing more.
    pub frozen: bool,
    /// Its store.
    pub kv: Kv,
}

/// A range's command of its own (not a client's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admin {
    /// The keys from `at` on split off into group `right`, of members
    /// `voters`.
    Split {
        #[allow(missing_docs)]
        at: Key,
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
    /// The right neighbour's frozen state taken in.
    Merge {
        #[allow(missing_docs)]
        right: GroupId,
        /// Its state, frozen.
        state: Box<Range>,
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
                w.u64(*at);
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
            Admin::Merge {
                right,
                state,
                generation,
            } => {
                w.u8(3);
                w.u64(*right);
                state.encode(&mut w);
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
                let at = r.u64()?;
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
            3 => Admin::Merge {
                right: r.u64()?,
                state: Box::new(Range::decode(&mut r)?),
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
    /// Split: the new group `right`, of members `voters`, starts from
    /// `state`.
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
    /// Group `right` merged in: to be removed.
    Merged {
        #[allow(missing_docs)]
        right: GroupId,
    },
}

impl Range {
    /// The range of keys `desc`, empty.
    pub fn new(desc: Desc) -> Self {
        Self {
            desc,
            ..Self::default()
        }
    }

    /// Whether it serves `key` now.
    pub fn serves(&self, key: Key) -> bool {
        !self.frozen && self.desc.holds(key)
    }

    /// An entry's command applied.
    pub fn apply(&mut self, bytes: &[u8]) -> Effect {
        if let Some(c) = Command::decode(bytes) {
            return match self.kv.seen(&c) {
                Some(Some(out)) => Effect::Answer {
                    client: c.client,
                    seq: c.seq,
                    out,
                },
                Some(None) => Effect::None,
                None if self.serves(c.op.key()) => match self.kv.apply(&c) {
                    Some(out) => Effect::Answer {
                        client: c.client,
                        seq: c.seq,
                        out,
                    },
                    None => Effect::None,
                },
                None => Effect::Moved {
                    client: c.client,
                    seq: c.seq,
                },
            };
        }
        let Some(a) = Admin::decode(bytes) else {
            return Effect::None;
        };
        let d = self.desc;
        match a {
            Admin::Split {
                at,
                right,
                voters,
                generation,
            } if generation == d.generation
                && !self.frozen
                && at > d.start
                && d.end.is_none_or(|e| at < e) =>
            {
                let generation = d.generation + 1;
                let state = Range {
                    desc: Desc {
                        start: at,
                        end: d.end,
                        generation,
                    },
                    frozen: false,
                    kv: self.kv.split_off(at),
                };
                self.desc.end = Some(at);
                self.desc.generation = generation;
                Effect::Split {
                    right,
                    voters,
                    state: Box::new(state),
                }
            }
            Admin::Freeze { generation } if generation == d.generation && !self.frozen => {
                self.frozen = true;
                Effect::Frozen
            }
            Admin::Merge {
                right,
                state,
                generation,
            } if generation == d.generation
                && !self.frozen
                && state.frozen
                && d.end == Some(state.desc.start) =>
            {
                self.desc.end = state.desc.end;
                self.desc.generation = d.generation.max(state.desc.generation) + 1;
                self.kv.absorb(state.kv);
                Effect::Merged { right }
            }
            _ => Effect::None,
        }
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        self.desc.encode(w);
        w.u8(u8::from(self.frozen));
        self.kv.encode(w);
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Option<Self> {
        let desc = Desc::decode(r)?;
        let frozen = match r.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        Some(Self {
            desc,
            frozen,
            kv: Kv::decode(r)?,
        })
    }
}

/// A split or a merge done, as the routing remembers it, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        span: Desc,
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
fn future(g: GroupId, d: &Desc, history: &[Change]) -> Vec<Desc> {
    let mut spans = vec![*d];
    let mut lineage = std::collections::BTreeSet::from([g]);
    // Its own changes count from its generation on; those of the ranges
    // it splits off, from their start.
    let ahead = |left: GroupId, generation: u64| left != g || generation > d.generation;
    for c in history {
        match *c {
            Change::Split {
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
            } if lineage.contains(&left) && ahead(left, generation) => spans.push(span),
            _ => {}
        }
    }
    spans
}

/// What a snapshot of range `g` as `desc` may do on a node whose other
/// ranges' members (initialized ones: `local`) it meets, as the ranges'
/// `history` says — each side over the keys it holds or will take in once
/// its log catches up (the snapshot may be older than a merge too): the
/// members it replaces — of ranges merged away — or `None` if it meets a
/// live one (refused until the two agree).
pub fn overlap(
    g: GroupId,
    desc: &Desc,
    local: &[(GroupId, Desc)],
    history: &[Change],
) -> Option<Vec<GroupId>> {
    let mine = future(g, desc, history);
    let mut gone = Vec::new();
    for &(o, d) in local {
        let theirs = future(o, &d, history);
        if !mine.iter().any(|a| theirs.iter().any(|b| a.overlaps(b))) {
            continue;
        }
        if merged_away(o, history) {
            gone.push(o);
        } else {
            return None;
        }
    }
    Some(gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::Op;

    fn put(client: u64, seq: u64, key: Key, value: u64) -> Vec<u8> {
        Command {
            client,
            seq,
            op: Op::Put { key, value },
        }
        .encode()
    }

    fn answer(client: u64, seq: u64) -> Effect {
        Effect::Answer {
            client,
            seq,
            out: None,
        }
    }

    #[test]
    fn a_split_and_a_merge_keep_every_key_and_answer() {
        let mut l = Range::new(Desc::default());
        assert_eq!(l.apply(&put(1, 1, 3, 30)), answer(1, 1));
        assert_eq!(l.apply(&put(1, 2, 8, 80)), answer(1, 2));
        let split = Admin::Split {
            at: 5,
            right: 2,
            voters: vec![1, 2, 3],
            generation: 0,
        };
        let Effect::Split { state, .. } = l.apply(&split.encode()) else {
            panic!("split");
        };
        let mut r = *state;
        // Applied once: a copy is too old.
        assert_eq!(l.apply(&split.encode()), Effect::None);
        assert_eq!(
            l.desc,
            Desc {
                start: 0,
                end: Some(5),
                generation: 1
            }
        );
        assert_eq!(
            r.desc,
            Desc {
                start: 5,
                end: None,
                generation: 1
            }
        );
        assert_eq!((l.kv.get(3), l.kv.get(8)), (Some(30), None));
        assert_eq!((r.kv.get(3), r.kv.get(8)), (None, Some(80)));
        // A retry of a command applied before the split is answered on
        // either side; a new command for the other side's key moves.
        assert_eq!(r.apply(&put(1, 2, 8, 80)), answer(1, 2));
        assert_eq!(
            l.apply(&put(1, 3, 9, 90)),
            Effect::Moved { client: 1, seq: 3 }
        );
        assert_eq!(r.apply(&put(1, 3, 9, 90)), answer(1, 3));
        // Frozen: nothing more applied there.
        let freeze = Admin::Freeze { generation: 1 };
        assert_eq!(r.apply(&freeze.encode()), Effect::Frozen);
        assert_eq!(
            r.apply(&put(2, 1, 9, 1)),
            Effect::Moved { client: 2, seq: 1 }
        );
        let merge = Admin::Merge {
            right: 2,
            state: Box::new(r.clone()),
            generation: 1,
        };
        assert_eq!(Admin::decode(&merge.encode()), Some(merge.clone()));
        assert_eq!(l.apply(&merge.encode()), Effect::Merged { right: 2 });
        assert_eq!(l.apply(&merge.encode()), Effect::None);
        assert_eq!(
            l.desc,
            Desc {
                start: 0,
                end: None,
                generation: 2
            }
        );
        assert_eq!(
            (l.kv.get(3), l.kv.get(8), l.kv.get(9)),
            (Some(30), Some(80), Some(90))
        );
        // A copy of the merge, late, after the range split again at the
        // same key: it names an older generation, and does nothing (else
        // it would take the frozen keys in again, over the new range's).
        let mut again = l.clone();
        let resplit = Admin::Split {
            at: 5,
            right: 3,
            voters: vec![1, 2, 3],
            generation: 2,
        };
        assert!(matches!(
            again.apply(&resplit.encode()),
            Effect::Split { .. }
        ));
        assert_eq!(again.desc.end, Some(5));
        assert_eq!(again.apply(&merge.encode()), Effect::None);
        // The sessions merged: client 1's last is 3.
        assert_eq!(l.apply(&put(1, 3, 9, 90)), answer(1, 3));
        assert_eq!(l.apply(&put(1, 2, 9, 1)), Effect::None);
    }

    #[test]
    fn a_snapshot_replaces_ranges_merged_away_and_waits_for_a_split() {
        let d = |start, end, generation| Desc {
            start,
            end,
            generation,
        };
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
}
