// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Raft (PLAN.md §M19, D27): the protocol as a pure state machine, and a
//! deterministic simulator of nodes to test it.
//!
//! [`Raft`] does no I/O and keeps no clock: it is fed [`Message`]s
//! ([`Raft::step`]), ticks ([`Raft::tick`]) and commands
//! ([`Raft::propose`]), and hands out a [`Ready`] — the hard state and
//! entries to persist, the messages to send once they are, the committed
//! entries to apply — then is told what was done ([`Raft::advance`]).
//! etcd's raft library is the model (its documentation; written fresh).
//! The same code runs under [`sim`] and, from §M19 R5, in the server.
//!
//! The protocol is Raft's (Ongaro and Ousterhout, 2014) with the thesis's
//! additions (Ongaro, 2014): *pre-vote* — a member asks whether it could
//! win before it raises its term, so one cut off and back does not depose
//! a working leader — and *CheckQuorum* — a leader that hears no majority
//! for an election timeout steps down, and a member that heard a leader
//! within one ignores votes (the leader is still in its lease).
//!
//! Membership changes by *joint consensus* (the paper, §6; the thesis,
//! §4.3): a [`Membership`] entry takes effect when it is in a member's
//! log, committed or not; a change of voters passes through a joint
//! membership, in which every decision needs a majority of the old voters
//! and one of the new.  Learners take the log but do not vote.
//!
//! Reads without a write to the log (the thesis, §6.4): *ReadIndex* — a
//! leader notes its commit, confirms it still leads by a round of
//! heartbeats a majority answers, and the read is served once that index
//! is applied — and *lease reads*, served while a majority answered a
//! round within a lease shorter than the election timeout (by a margin
//! for clock drift), in which no other leader can be elected.  [`kv`] is
//! a key-value state machine with client sessions over it, and
//! [`linearizable`] checks what clients saw.
//!
//! Many groups on a node share its log, its packets and their idle time
//! ([`multi`]); each group is a range of keys, split and merged by
//! commands of its own log ([`range`]).

mod codec;
mod core;
pub mod driver;
pub mod host;
pub mod kv;
pub mod linearizable;
mod log;
pub mod multi;
pub mod mvcc;
pub mod node;
pub mod range;
pub mod sim;
mod store;
pub mod time;
pub mod txn;
pub mod wire;

pub use crate::core::{ChangeRefused, Config, HardState, NotLeader, Raft, ReadState, Ready, Role};
pub use crate::log::Log;
pub use crate::store::{GroupState, LogStore};

/// A member of a group.
pub type NodeId = u64;
/// A term: an election's number.
pub type Term = u64;
/// A position in the log (from 1).
pub type Index = u64;

/// An entry of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The term of the leader that appended it.
    pub term: Term,
    /// Its place in the log.
    pub index: Index,
    /// What it holds.
    pub kind: Kind,
}

/// A state machine's state at a point of the log: it stands for every
/// entry up to `index`, which a log may then drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The last entry it includes.
    pub index: Index,
    /// That entry's term.
    pub term: Term,
    /// The group's membership as of that entry.
    pub membership: Membership,
    /// The state, as the state machine writes it.
    pub data: std::sync::Arc<Vec<u8>>,
}

/// What an entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Nothing: a new leader's first entry, which commits its
    /// predecessors' (Raft §5.4.2).
    Noop,
    /// A command for the state machine.
    Command(Vec<u8>),
    /// The group's membership from this entry on.
    Membership(Membership),
}

/// Who is in a group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Membership {
    /// The voters (in a joint membership, the incoming ones).
    pub voters: Vec<NodeId>,
    /// In a joint membership, the outgoing voters; else empty.
    pub outgoing: Vec<NodeId>,
    /// Members that take the log and do not vote.
    pub learners: Vec<NodeId>,
}

impl Membership {
    /// Voters only.
    pub fn of(voters: &[NodeId]) -> Self {
        Self {
            voters: voters.to_vec(),
            ..Self::default()
        }
    }

    /// Joint: two sets of voters, each with its majority.
    pub fn is_joint(&self) -> bool {
        !self.outgoing.is_empty()
    }

    /// Whether `id` votes (in either set).
    pub fn votes(&self, id: NodeId) -> bool {
        self.voters.contains(&id) || self.outgoing.contains(&id)
    }

    /// Every member: voters of both sets and learners.
    pub fn members(&self) -> std::collections::BTreeSet<NodeId> {
        self.voters
            .iter()
            .chain(&self.outgoing)
            .chain(&self.learners)
            .copied()
            .collect()
    }

    /// Whether those `yes` make a majority (of each set, if joint).
    pub fn quorum(&self, yes: impl Fn(NodeId) -> bool) -> bool {
        let majority = |set: &[NodeId]| {
            set.is_empty() || set.iter().filter(|&&v| yes(v)).count() > set.len() / 2
        };
        !self.voters.is_empty() && majority(&self.voters) && majority(&self.outgoing)
    }

    /// Whether those `no` leave no majority to be had (in some set).
    pub fn refused(&self, no: impl Fn(NodeId) -> bool) -> bool {
        let lost = |set: &[NodeId]| {
            !set.is_empty() && set.iter().filter(|&&v| no(v)).count() >= set.len() - set.len() / 2
        };
        lost(&self.voters) || lost(&self.outgoing)
    }

    /// The highest index a majority (of each set) holds, by `matched`.
    pub fn committed(&self, matched: impl Fn(NodeId) -> Index) -> Index {
        let of = |set: &[NodeId]| {
            if set.is_empty() {
                return Index::MAX;
            }
            let mut m: Vec<Index> = set.iter().map(|&v| matched(v)).collect();
            m.sort_unstable_by(|a, b| b.cmp(a));
            m[set.len() / 2]
        };
        if self.voters.is_empty() {
            return 0;
        }
        of(&self.voters).min(of(&self.outgoing))
    }
}

/// A message between members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The sender.
    pub from: NodeId,
    /// The member it is for.
    pub to: NodeId,
    /// The sender's term — for a pre-vote and a pre-vote granted, the term
    /// the sender would stand in.
    pub term: Term,
    /// What it says.
    pub body: Body,
}

/// A message's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Could I win an election at `term` (the message's)?  (The
    /// candidate's log ends at `last_index`, of `last_term`.)
    PreVote {
        #[allow(missing_docs)]
        last_index: Index,
        #[allow(missing_docs)]
        last_term: Term,
    },
    /// A pre-vote's answer.
    PreVoteResp {
        #[allow(missing_docs)]
        granted: bool,
    },
    /// Vote for me at the message's term (my log ends at `last_index`, of
    /// `last_term`).
    Vote {
        #[allow(missing_docs)]
        last_index: Index,
        #[allow(missing_docs)]
        last_term: Term,
    },
    /// A vote's answer.
    VoteResp {
        #[allow(missing_docs)]
        granted: bool,
    },
    /// The leader's `entries` after `prev_index` (of `prev_term`), and its
    /// commit.
    Append {
        #[allow(missing_docs)]
        prev_index: Index,
        #[allow(missing_docs)]
        prev_term: Term,
        #[allow(missing_docs)]
        entries: Vec<Entry>,
        #[allow(missing_docs)]
        commit: Index,
    },
    /// Taken: the log matches up to `index`.  Refused: no entry at
    /// `index` (the append's `prev_index`) of its term; `hint` where the
    /// logs may agree.
    AppendResp {
        #[allow(missing_docs)]
        index: Index,
        #[allow(missing_docs)]
        refused: bool,
        #[allow(missing_docs)]
        hint: Index,
    },
    /// The leader is there; commit up to `commit` (at most what this
    /// member is known to hold).  Answered with its `round`: a majority's
    /// answers to a round confirm the sender led when it was sent.
    Heartbeat {
        #[allow(missing_docs)]
        commit: Index,
        #[allow(missing_docs)]
        round: u64,
    },
    /// The leader's snapshot, for a member that needs entries it no longer
    /// holds; answered as an append taken up to its index.
    Snapshot {
        #[allow(missing_docs)]
        snapshot: Snapshot,
    },
    /// The member's last index, and the heartbeat's round.
    HeartbeatResp {
        #[allow(missing_docs)]
        last: Index,
        #[allow(missing_docs)]
        round: u64,
    },
    /// The leader hands its leadership over (the thesis, §3.10): stand
    /// now, past the election timer and the pre-vote — this member's log
    /// is the leader's.
    TimeoutNow,
    /// A vote asked on the leader's word ([`Body::TimeoutNow`]): given
    /// though its leader was heard within a lease, which the leader gave up
    /// before it asked (answered as a [`Body::Vote`]).
    TransferVote {
        #[allow(missing_docs)]
        last_index: Index,
        #[allow(missing_docs)]
        last_term: Term,
    },
}
