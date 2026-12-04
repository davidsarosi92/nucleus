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

mod codec;
mod core;
mod log;
pub mod sim;
mod store;

pub use crate::core::{Config, HardState, NotLeader, Raft, Ready, Role};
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
    /// member is known to hold).
    Heartbeat {
        #[allow(missing_docs)]
        commit: Index,
    },
    /// The leader's snapshot, for a member that needs entries it no longer
    /// holds; answered as an append taken up to its index.
    Snapshot {
        #[allow(missing_docs)]
        snapshot: Snapshot,
    },
    /// The member's last index.
    HeartbeatResp {
        #[allow(missing_docs)]
        last: Index,
    },
}
