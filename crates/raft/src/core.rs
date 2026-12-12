// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The protocol: one member of one group.

use std::collections::BTreeMap;

use nucleus_platform::{Rng, SplitMix64};

use crate::log::Log;
use crate::{Body, Entry, Index, Kind, Membership, Message, NodeId, Snapshot, Term};

/// Heartbeat rounds a follower may fall behind what was sent it before
/// the leader takes its appends as lost and probes again.
const STALLS: u32 = 3;

/// How a member is set up.
#[derive(Debug, Clone)]
pub struct Config {
    /// This member.
    pub id: NodeId,
    /// The group's voters when it began (a member that joins later: none
    /// — it learns the membership from its leader's log).
    pub voters: Vec<NodeId>,
    /// Ticks without hearing a leader before a member stands, at least
    /// (each member waits a random time between this and twice it).
    pub election_ticks: u32,
    /// Ticks between a leader's heartbeats.
    pub heartbeat_ticks: u32,
    /// Ask before standing (Raft thesis §9.6).
    pub pre_vote: bool,
    /// Step down without a majority; ignore votes while a leader is heard
    /// (thesis §6.2, §4.2.3).
    pub check_quorum: bool,
    /// Seeds the member's random election timeouts.
    pub seed: u64,
    /// The most entries one append carries.
    pub max_append: u64,
    /// How far, in per cent, two members' ticks may differ in length: a
    /// lease is cut short by it.
    pub clock_drift_percent: u32,
    /// A leader sends a member only snapshots its caller made for it
    /// ([`Raft::send_snapshots`]), not the last one kept: a state machine
    /// whose log may hold what an old snapshot cannot be caught up by (a
    /// range's merge, its keys taken in where they are) — CockroachDB
    /// makes a range's snapshot when it sends it.
    pub fresh_snapshots: bool,
}

impl Config {
    /// A member `id` of `voters`, with the defaults: elections after 10
    /// to 20 ticks, heartbeats every tick, pre-vote and CheckQuorum on,
    /// ticks within 10 % of each other.
    pub fn new(id: NodeId, voters: &[NodeId]) -> Self {
        Self {
            id,
            voters: voters.to_vec(),
            election_ticks: 10,
            heartbeat_ticks: 1,
            pre_vote: true,
            check_quorum: true,
            seed: id,
            max_append: 64,
            clock_drift_percent: 10,
            fresh_snapshots: false,
        }
    }

    /// A leader's lease, in its ticks from when a round of heartbeats was
    /// sent.  A member that answered it votes for no one else for an
    /// election timeout of its own ticks from when it heard the round —
    /// at least `election_ticks - 1` whole ticks (the first may come at
    /// once); in the leader's ticks, with every tick up to the drift
    /// longer or shorter, that is at least this.
    pub fn lease_ticks(&self) -> u32 {
        let d = self.clock_drift_percent.min(99);
        (self.election_ticks - 1) * (100 - d) / (100 + d)
    }
}

/// A read confirmed: served once the state machine applied `index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadState {
    /// What the caller gave [`Raft::read_index`].
    pub ctx: u64,
    /// The commit when the read was asked (or, if the leader had none of
    /// its term committed yet, when it had).
    pub index: Index,
}

/// A read asked of the leader, waiting.
#[derive(Debug, Clone, Copy)]
struct PendingRead {
    ctx: u64,
    /// The first round of heartbeats sent after it was asked.
    round: u64,
    /// Its index, once known.
    index: Option<Index>,
}

/// What a member must keep across a crash: its term, its vote in it, and
/// how far it knows the log committed (the last only to apply sooner).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HardState {
    /// The term it is in.
    pub term: Term,
    /// Whom it voted for in that term.
    pub vote: Option<NodeId>,
    /// How far it knows the log committed.
    pub commit: Index,
}

/// A member's part in its group now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Following a leader, or waiting for one.
    Follower,
    /// Asking whether it could win (no term raised yet).
    PreCandidate,
    /// Standing in an election.
    Candidate,
    /// Leading its term.
    Leader,
}

/// A proposal made to a member that does not lead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotLeader {
    /// The leader it last heard of.
    pub leader: Option<NodeId>,
}

/// A membership change refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeRefused {
    /// Only the leader changes the membership.
    NotLeader(NotLeader),
    /// The last change is not committed yet, or the group is joint.
    Pending,
    /// No voters, or a learner among the voters (old or new).
    Invalid,
}

/// What a member asks of its caller, in this order: persist `snapshot`
/// (and install it in the state machine: it replaces the state, and the
/// log up to it), `entries` (`entries[0]` and after replace what is
/// persisted from its index) and `hard_state` — the entries first, or
/// all at once: a hard state's commit must never be durable over a log
/// that lacks what it commits — then send `messages`, then
/// apply `committed`; then [`Raft::advance`].  A vote, an
/// acknowledgment, a leader's own count of an entry: none is given before
/// what it rests on is durable.
#[derive(Debug, Default)]
pub struct Ready {
    /// A snapshot from the leader to persist and install.
    pub snapshot: Option<Snapshot>,
    /// The hard state to persist, if it changed.
    pub hard_state: Option<HardState>,
    /// Entries to persist.
    pub entries: Vec<Entry>,
    /// Messages to send once they are.
    pub messages: Vec<Message>,
    /// Committed entries to apply.
    pub committed: Vec<Entry>,
    /// Reads confirmed, each to serve once its index is applied.
    pub reads: Vec<ReadState>,
    /// What it holds must be synced before its messages go: entries, a
    /// snapshot, a new term or vote.  A commit index alone need not be
    /// (etcd's `MustSync`): lost in a crash, it is learned again, and
    /// what was applied is found in the store (§M21 T8: a sync after every
    /// acknowledgement doubled a round's).
    pub must_sync: bool,
}

impl Ready {
    /// Nothing to do.
    pub fn is_empty(&self) -> bool {
        self.snapshot.is_none()
            && self.hard_state.is_none()
            && self.entries.is_empty()
            && self.messages.is_empty()
            && self.committed.is_empty()
            && self.reads.is_empty()
    }
}

/// A leader's view of one follower.
#[derive(Debug, Clone)]
struct Progress {
    /// Known to hold the leader's log up to here.
    matched: Index,
    /// The next index to send.
    next: Index,
    /// Probing: one append at a time until one is taken (after a refusal
    /// or at the start); else appends are sent ahead (`next` optimistic).
    probe: bool,
    /// A probe is out; the next waits for its answer or a heartbeat.
    probe_sent: bool,
    /// Heard from since the last quorum check.
    active: bool,
    /// Heartbeat answers in a row showing it short of what was sent.
    stalls: u32,
    /// The latest round of heartbeats it answered.
    acked: u64,
    /// Its catching up, in rounds (the thesis, §4.2.1): the last index
    /// when the round began, and the tick.
    round: (Index, u64),
    /// Its last round took less than an election timeout.
    caught: bool,
}

/// One member of a Raft group.
#[derive(Debug)]
pub struct Raft {
    cfg: Config,
    term: Term,
    vote: Option<NodeId>,
    role: Role,
    leader: Option<NodeId>,
    log: Log,
    votes: BTreeMap<NodeId, bool>,
    progress: BTreeMap<NodeId, Progress>,
    /// Ticks since a leader was heard (follower), since the election
    /// started (candidate), since the last quorum check (leader).
    elapsed: u32,
    /// This round's random election timeout.
    timeout: u32,
    /// Ticks the nodes it waits on were heard apart lately, as its caller
    /// measured ([`Raft::set_patience`]): an election timeout stretched
    /// to it.
    patience: u32,
    heartbeat_elapsed: u32,
    rng: SplitMix64,
    msgs: Vec<Message>,
    /// The hard state as last handed out.
    saved: HardState,
    /// The latest snapshot: the log holds the entries after it.
    snapshot: Option<Snapshot>,
    /// A snapshot from the leader not yet handed out to install.
    installing: Option<Snapshot>,
    /// The membership in effect: the log's last (committed or not).
    membership: Membership,
    /// Where it comes from: its entry (0: the snapshot, or the start).
    membership_at: (Index, Term),
    /// Ticks since a leader was last heard, or since this member started
    /// (it may have answered a leader just before a crash): within an
    /// election timeout, it votes for no one (a leader's lease rests on it).
    since_leader: u32,
    /// It votes for no one: a member made again where it was forgotten,
    /// its log lost — counted a voter still by members that lag, it would
    /// vote as if it never held what it helped commit.
    abstain: bool,
    /// Ticks since it started.
    ticks: u64,
    /// The last round of heartbeats sent (a leader's).
    round: u64,
    /// When the recent rounds were sent, in ticks (a leader's lease).
    rounds_sent: std::collections::VecDeque<(u64, u64)>,
    /// Reads were asked: a round goes at the next `ready`.
    round_wanted: bool,
    /// Reads asked, in order, waiting for a majority to answer their round.
    reads: std::collections::VecDeque<PendingRead>,
    /// Reads confirmed, not yet handed out.
    reads_ready: Vec<ReadState>,
    /// A leadership being handed over (the thesis, §3.10): to whom, the
    /// ticks since it began, and whether `TimeoutNow` went.  No proposal
    /// is taken meanwhile; given up after an election timeout.
    transfer: Option<Transfer>,
    /// A leadership handed over in this term: no lease read is served in
    /// it again (the member it went to was elected past the promises its
    /// voters made this one).
    lease_given_up: bool,
}

/// A leadership being handed over.
#[derive(Debug, Clone, Copy)]
struct Transfer {
    to: NodeId,
    elapsed: u32,
    sent: bool,
}

impl Raft {
    /// A member as `hard`, `log` and the `snapshot` the log follows
    /// restore it (a new one: all empty).
    pub fn new(cfg: Config, hard: HardState, log: Log, snapshot: Option<Snapshot>) -> Self {
        assert_eq!(
            snapshot.as_ref().map_or((0, 0), |s| (s.index, s.term)),
            log.snapshot_point(),
            "the log follows its snapshot"
        );
        assert!(cfg.election_ticks > cfg.heartbeat_ticks && cfg.heartbeat_ticks > 0);
        let mut log = log;
        log.commit = log.commit.max(hard.commit.min(log.last_index()));
        let rng = SplitMix64::new(cfg.seed);
        let mut r = Self {
            term: hard.term,
            vote: hard.vote,
            role: Role::Follower,
            leader: None,
            log,
            votes: BTreeMap::new(),
            progress: BTreeMap::new(),
            elapsed: 0,
            timeout: 0,
            patience: 0,
            heartbeat_elapsed: 0,
            rng,
            msgs: Vec::new(),
            saved: hard,
            snapshot,
            installing: None,
            membership: Membership::default(),
            membership_at: (0, 0),
            since_leader: 0,
            abstain: false,
            ticks: 0,
            round: 0,
            rounds_sent: std::collections::VecDeque::new(),
            round_wanted: false,
            reads: std::collections::VecDeque::new(),
            reads_ready: Vec::new(),
            transfer: None,
            lease_given_up: false,
            cfg,
        };
        r.refresh_membership(true);
        r.reset_timeout();
        r
    }

    /// The membership as of `index`: its last entry at or before it, else
    /// the snapshot's, else the start's; and that entry's place.
    fn membership_as_of(&self, index: Index) -> (Membership, (Index, Term)) {
        let held = self.log.snapshot_point().0;
        let mut i = index.min(self.log.last_index());
        while i > held {
            let e = self.log.entry(i).expect("held");
            if let Kind::Membership(m) = &e.kind {
                return (m.clone(), (e.index, e.term));
            }
            i -= 1;
        }
        let m = match &self.snapshot {
            Some(s) => s.membership.clone(),
            None => Membership::of(&self.cfg.voters),
        };
        (m, (0, 0))
    }

    /// Ticks since it last heard a leader (or since it started).
    pub fn since_leader(&self) -> u32 {
        self.since_leader
    }

    /// Where its membership is known as of: its entry, or the snapshot's
    /// index if it came with the snapshot.
    pub fn membership_index(&self) -> Index {
        match self.membership_at.0 {
            0 => self.log.snapshot_point().0,
            at => at,
        }
    }

    /// The membership again from the log: always if `rescan`, else if
    /// its entry was replaced, or newer ones follow `from`.
    fn refresh_membership(&mut self, rescan: bool) {
        let (at, term) = self.membership_at;
        let replaced = at > self.log.snapshot_point().0 && self.log.term(at) != Some(term);
        if !(rescan || replaced) {
            return;
        }
        let (m, place) = self.membership_as_of(self.log.last_index());
        self.membership_at = place;
        if m != self.membership {
            self.membership = m;
            if self.role == Role::Leader {
                self.track_members();
            }
        }
    }

    /// A leader's progress for every member now, no other.
    fn track_members(&mut self) {
        let members = self.membership.members();
        let id = self.cfg.id;
        self.progress.retain(|p, _| *p == id || members.contains(p));
        let next = self.log.last_index() + 1;
        let ticks = self.ticks;
        for m in members {
            self.progress.entry(m).or_insert(Progress {
                matched: 0,
                next,
                probe: true,
                probe_sent: false,
                active: true,
                stalls: 0,
                acked: 0,
                round: (next - 1, ticks),
                caught: false,
            });
        }
    }

    /// Whether this member may stand: a voter of the membership in
    /// effect, or of the one before while that is not committed here — a
    /// leader removed may lose its lease before its last change commits,
    /// and is still needed to commit it (the thesis, §4.2.2).
    fn promotable(&self) -> bool {
        let id = self.cfg.id;
        self.membership.votes(id)
            || (!self.membership_committed()
                && self.membership_as_of(self.membership_at.0 - 1).0.votes(id))
    }

    /// The membership in effect.
    pub fn membership(&self) -> &Membership {
        &self.membership
    }

    /// Whether the membership in effect is committed (here).
    pub fn membership_committed(&self) -> bool {
        self.membership_at.0 <= self.log.commit
    }

    /// A leader's: whether member `id` keeps up — it holds the log up to
    /// the commit, or it caught up with the leader's log as it was a
    /// round ago in less than an election timeout, and the round since is
    /// not older (the thesis's rounds, §4.2.1: under steady writes a
    /// member is always a few entries behind the commit).
    pub fn caught_up(&self, id: NodeId) -> bool {
        let timeout = u64::from(self.cfg.election_ticks);
        self.role == Role::Leader
            && self.progress.get(&id).is_some_and(|p| {
                p.matched >= self.log.commit || (p.caught && self.ticks - p.round.1 <= timeout)
            })
    }

    /// The snapshot of the state machine at `index` (applied here), its
    /// state `data`: for the caller to persist, then to [`compact`](Self::compact).
    pub fn snapshot(&self, index: Index, data: std::sync::Arc<Vec<u8>>) -> Snapshot {
        assert!(
            index <= self.log.applied_index(),
            "a snapshot past what was applied"
        );
        Snapshot {
            index,
            term: self.log.term(index).expect("held"),
            membership: self.membership_as_of(index).0,
            data,
        }
    }

    /// This member.
    pub fn id(&self) -> NodeId {
        self.cfg.id
    }

    /// Its term.
    pub fn term(&self) -> Term {
        self.term
    }

    /// Its part in the group now.
    pub fn role(&self) -> Role {
        self.role
    }

    /// The leader this member last heard of in its term.
    pub fn leader(&self) -> Option<NodeId> {
        self.leader
    }

    /// Its log.
    pub fn log(&self) -> &Log {
        &self.log
    }

    /// What it must keep across a crash, as it stands now.
    pub fn hard_state(&self) -> HardState {
        HardState {
            term: self.term,
            vote: self.vote,
            commit: self.log.commit,
        }
    }

    fn reset_timeout(&mut self) {
        let e = self.cfg.election_ticks;
        self.timeout = e + self.rng.below(u64::from(e)) as u32;
        self.elapsed = 0;
    }

    /// Whether a leader was heard within an election timeout (or this
    /// member started within one): it may still hold its lease, so votes
    /// are ignored (CheckQuorum's other half).  A leader holds its own.
    /// Counted from when a leader was last heard, not reset by a term
    /// raised meanwhile: a promise made to the leader stands.
    fn in_lease(&self) -> bool {
        self.cfg.check_quorum
            && (self.role == Role::Leader || self.since_leader < self.election_timeout())
    }

    /// The election timeout, at least: stretched to the patience its
    /// caller set.
    fn election_timeout(&self) -> u32 {
        self.cfg.election_ticks.max(self.patience)
    }

    /// The nodes it waits on — a follower its leader's, a leader its
    /// voters' — heard `ticks` apart lately (gh #51): it stands, and as
    /// a leader steps down for want of a quorum, only after so long at
    /// least, and votes for no one for so long after hearing its leader.
    /// A leader whose log's sync stalls a second sends no heartbeat in
    /// it: a timeout of 100 ms then had its followers elect another
    /// every second, and its range answer nothing.  As the phi accrual
    /// failure detector (Hayashibara et al., 2004) judges a node by the
    /// gaps it was heard with; a vote held back longer only makes a
    /// lease safer.
    pub fn set_patience(&mut self, ticks: u32) {
        self.patience = ticks;
    }

    fn send(&mut self, to: NodeId, term: Term, body: Body) {
        self.msgs.push(Message {
            from: self.cfg.id,
            to,
            term,
            body,
        });
    }

    /// Every other member.
    fn peers(&self) -> Vec<NodeId> {
        let id = self.cfg.id;
        self.membership
            .members()
            .into_iter()
            .filter(|&v| v != id)
            .collect()
    }

    /// Every other voter.
    fn voters(&self) -> Vec<NodeId> {
        let id = self.cfg.id;
        self.membership
            .members()
            .into_iter()
            .filter(|&v| v != id && self.membership.votes(v))
            .collect()
    }

    fn become_follower(&mut self, term: Term, leader: Option<NodeId>) {
        if term > self.term {
            self.term = term;
            self.vote = None;
            self.lease_given_up = false;
        }
        self.transfer = None;
        self.role = Role::Follower;
        self.leader = leader;
        self.progress.clear();
        self.votes.clear();
        // Reads not confirmed are dropped (their callers retry elsewhere);
        // confirmed ones stand.
        self.reads.clear();
        self.rounds_sent.clear();
        self.reset_timeout();
    }

    /// One tick of the caller's clock.  Its ticks must count the time
    /// that passed — after a pause, every tick missed — for a lease to
    /// hold.
    pub fn tick(&mut self) {
        self.elapsed = self.elapsed.saturating_add(1);
        self.since_leader = self.since_leader.saturating_add(1);
        self.ticks += 1;
        match self.role {
            Role::Leader => {
                if let Some(t) = &mut self.transfer {
                    t.elapsed += 1;
                    // Not elected within an election timeout: given up,
                    // and this member leads on (its lease stays given up).
                    if t.elapsed >= self.cfg.election_ticks {
                        self.transfer = None;
                    }
                }
                self.heartbeat_elapsed += 1;
                if self.heartbeat_elapsed >= self.cfg.heartbeat_ticks {
                    self.heartbeat_elapsed = 0;
                    self.broadcast_heartbeat();
                }
                if self.elapsed >= self.election_timeout() {
                    self.elapsed = 0;
                    if self.cfg.check_quorum && !self.quorum_active() {
                        self.become_follower(self.term, None);
                    }
                }
            }
            _ => {
                // A learner, a member removed or not yet added never
                // stands (and keeps counting: the lease it heard ends).
                // (Patience past an election timeout added to the random
                // one: members waiting on the same node still spread.)
                let stretch = self.patience.saturating_sub(self.cfg.election_ticks);
                if self.elapsed >= self.timeout.saturating_add(stretch) && self.promotable() {
                    self.campaign(self.cfg.pre_vote);
                }
            }
        }
    }

    /// A member of a group just begun (a range split off) that never
    /// heard a leader of it: it promised no leader a lease, and may vote
    /// at once — else every new group waits an election timeout for its
    /// first leader.
    pub fn promised_none(&mut self) {
        self.since_leader = self.cfg.election_ticks;
    }

    /// Votes for no one while `on` (a member made again where it was
    /// forgotten, until a snapshot gives it the range again).
    pub fn abstain(&mut self, on: bool) {
        self.abstain = on;
    }

    /// Stands for election now, if it may stand and does not lead: the
    /// member of a range split off on the node leading the range it came
    /// from (CockroachDB campaigns so, its documentation), so the new
    /// range has a leader at once.
    pub fn campaign_now(&mut self) {
        if self.role != Role::Leader && self.promotable() {
            self.campaign(self.cfg.pre_vote);
        }
    }

    /// Whether a majority was heard since the last check (resetting it).
    fn quorum_active(&mut self) -> bool {
        let id = self.cfg.id;
        let active: std::collections::BTreeSet<NodeId> = self
            .progress
            .iter()
            .filter(|(p, pr)| **p == id || pr.active)
            .map(|(p, _)| *p)
            .collect();
        for pr in self.progress.values_mut() {
            pr.active = false;
        }
        self.membership.quorum(|v| active.contains(&v))
    }

    fn campaign(&mut self, pre: bool) {
        self.stand(pre, false);
    }

    /// Stands for election: a pre-vote first (`pre`), or at once; on the
    /// leader's word (`transfer`: its voters' promises to it given up).
    fn stand(&mut self, pre: bool, transfer: bool) {
        let (term, body) = if pre {
            self.role = Role::PreCandidate;
            self.leader = None;
            (
                self.term + 1,
                Body::PreVote {
                    last_index: self.log.last_index(),
                    last_term: self.log.last_term(),
                },
            )
        } else {
            self.term += 1;
            self.vote = Some(self.cfg.id);
            self.role = Role::Candidate;
            self.leader = None;
            self.lease_given_up = false;
            self.transfer = None;
            let (last_index, last_term) = (self.log.last_index(), self.log.last_term());
            (
                self.term,
                if transfer {
                    Body::TransferVote {
                        last_index,
                        last_term,
                    }
                } else {
                    Body::Vote {
                        last_index,
                        last_term,
                    }
                },
            )
        };
        self.reset_timeout();
        self.votes.clear();
        self.votes.insert(self.cfg.id, true);
        if self.tally() {
            return;
        }
        for p in self.voters() {
            self.send(p, term, body.clone());
        }
    }

    /// Counts the votes: won (and acted on), lost (a follower again), or
    /// still open.  Whether it decided.
    fn tally(&mut self) -> bool {
        let votes = &self.votes;
        if self.membership.quorum(|v| votes.get(&v) == Some(&true)) {
            if self.role == Role::PreCandidate {
                self.campaign(false);
            } else {
                self.become_leader();
            }
            true
        } else if self.membership.refused(|v| votes.get(&v) == Some(&false)) {
            self.become_follower(self.term, None);
            true
        } else {
            false
        }
    }

    fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader = Some(self.cfg.id);
        self.transfer = None;
        self.elapsed = 0;
        self.heartbeat_elapsed = 0;
        let next = self.log.last_index() + 1;
        self.progress.clear();
        self.rounds_sent.clear();
        self.track_members();
        // Its own entries count once persisted (`advance`).
        let own = self.log.stable_index();
        if let Some(pr) = self.progress.get_mut(&self.cfg.id) {
            pr.matched = own;
        }
        self.log.push(Entry {
            term: self.term,
            index: next,
            kind: Kind::Noop,
        });
        self.broadcast_append();
    }

    /// A command for the state machine, appended if this member leads:
    /// its index.
    pub fn propose(&mut self, command: Vec<u8>) -> Result<Index, NotLeader> {
        if self.role != Role::Leader {
            return Err(NotLeader {
                leader: self.leader,
            });
        }
        // Handing over: the command waits for the next leader (the
        // thesis, §3.10 — taken, it could keep the target behind).
        if let Some(t) = self.transfer {
            return Err(NotLeader { leader: Some(t.to) });
        }
        Ok(self.append(Kind::Command(command)))
    }

    /// Hands this member's leadership to voter `to` (the thesis, §3.10):
    /// its lease given up for the rest of the term, no proposal taken,
    /// `to` brought up to the log's end and then told to stand at once
    /// ([`Body::TimeoutNow`]).  Given up after an election timeout.
    /// Whether it began (not: not the leader, `to` itself, not a voter of
    /// a settled membership).
    pub fn transfer_leadership(&mut self, to: NodeId) -> bool {
        if self.role != Role::Leader
            || to == self.cfg.id
            || self.membership.is_joint()
            || !self.membership_committed()
            || !self.membership.voters.contains(&to)
            || !self.progress.contains_key(&to)
        {
            return false;
        }
        self.lease_given_up = true;
        self.transfer = Some(Transfer {
            to,
            elapsed: 0,
            sent: false,
        });
        self.maybe_send_timeout_now();
        if self.transfer.is_some_and(|t| !t.sent) {
            self.send_append(to);
        }
        true
    }

    /// The member a leadership is being handed to, if one.
    pub fn transferring_to(&self) -> Option<NodeId> {
        self.transfer.map(|t| t.to)
    }

    /// `TimeoutNow` sent once the target holds the whole log.
    fn maybe_send_timeout_now(&mut self) {
        let Some(t) = self.transfer.filter(|t| !t.sent) else {
            return;
        };
        let last = self.log.last_index();
        if self
            .progress
            .get(&t.to)
            .is_some_and(|pr| pr.matched >= last)
        {
            self.send(t.to, self.term, Body::TimeoutNow);
            if let Some(t) = &mut self.transfer {
                t.sent = true;
            }
        }
    }

    /// A linearizable read asked, if this member leads (ReadIndex, the
    /// thesis §6.4): confirmed in a later [`Ready::reads`] under `ctx`
    /// once a majority answered a round of heartbeats sent after it, with
    /// the commit as it was — or, before the leader committed an entry of
    /// its term (it may not know the latest commit yet), as it is then.
    /// Not confirmed if this member stops leading first: the caller asks
    /// again, elsewhere.
    pub fn read_index(&mut self, ctx: u64) -> Result<(), NotLeader> {
        if self.role != Role::Leader {
            return Err(NotLeader {
                leader: self.leader,
            });
        }
        let index = self.own_term_committed().then_some(self.log.commit);
        self.reads.push_back(PendingRead {
            ctx,
            round: self.round + 1,
            index,
        });
        self.round_wanted = true;
        Ok(())
    }

    /// A read served by the leader's lease, without a round of messages:
    /// the commit to serve it at, if this member leads, has an entry of
    /// its term committed and holds its lease — a majority answered a
    /// round of heartbeats sent less than [`Config::lease_ticks`] ago, so
    /// no other member can have been elected since.  `None`: ask
    /// [`read_index`](Self::read_index).  Only with CheckQuorum (every
    /// member's), on ticks that count the time that passed.  (A mutable
    /// borrow, though it changes nothing: a member of a
    /// [`MultiNode`](crate::multi::MultiNode) is reached so only through
    /// `raft_mut`, which wakes a quiesced group and catches its lease
    /// clock up first — through `raft`, a lease run out looks held.)
    pub fn lease_read(&mut self) -> Option<Index> {
        (self.holds_lease() && self.own_term_committed()).then_some(self.log.commit)
    }

    /// Whether this member leads and holds its lease: a majority answered
    /// a round of heartbeats sent less than [`Config::lease_ticks`] ago
    /// (with CheckQuorum) — no other member can have been elected since.
    pub fn holds_lease(&self) -> bool {
        if self.role != Role::Leader || !self.cfg.check_quorum || self.lease_given_up {
            return false;
        }
        let acked = self.round_acked();
        let lease = u64::from(self.cfg.lease_ticks());
        self.rounds_sent
            .iter()
            .find(|&&(r, _)| r == acked)
            .is_some_and(|&(_, at)| self.ticks < at + lease)
    }

    /// Whether this member leads a group with nothing to do — every
    /// member holds its whole log, all of it committed, applied and
    /// persisted, no read or message waiting, no membership change under
    /// way — so it may stop its heartbeats (quiesce) until something
    /// happens.
    pub fn is_idle(&self) -> bool {
        let last = self.log.last_index();
        let id = self.cfg.id;
        self.role == Role::Leader
            && self.transfer.is_none()
            && self.msgs.is_empty()
            && !self.round_wanted
            && self.reads.is_empty()
            && self.reads_ready.is_empty()
            && self.installing.is_none()
            && self.log.commit == last
            && self.log.applied == last
            && self.log.stable_index() == last
            && self.hard_state() == self.saved
            && self.membership_committed()
            && !self.membership.is_joint()
            && self
                .progress
                .iter()
                .all(|(p, pr)| *p == id || pr.matched == last)
    }

    /// `n` ticks that passed while the group was quiesced: only the
    /// clock leases are measured by runs on.  Its timers stand — a
    /// quiesced follower keeps its promise, a quiesced leader its
    /// CheckQuorum window — and no heartbeat went.
    pub fn quiet_ticks(&mut self, n: u64) {
        self.ticks += n;
    }

    /// Whether this follower may quiesce on its leader's notice that the
    /// group is idle at `commit` in `term`: it follows `leader` in that
    /// term and its log ends at `commit` with an entry of that term — so
    /// its log is the leader's (whose last entry is of its term: its
    /// no-op at least), and `commit` is committed here too.
    pub fn quiesce(&mut self, leader: NodeId, term: Term, commit: Index) -> bool {
        let ok = self.role == Role::Follower
            && self.term == term
            && self.leader == Some(leader)
            && self.log.last_index() == commit
            && self.log.last_term() == term;
        if ok && commit > self.log.commit {
            self.log.commit = commit;
        }
        ok
    }

    /// Whether the commit is of this member's term (a leader's commit is
    /// then the group's).
    fn own_term_committed(&self) -> bool {
        self.log.term(self.log.commit) == Some(self.term)
    }

    /// The latest round of heartbeats a majority answered (this member
    /// answers its own at once).
    fn round_acked(&self) -> u64 {
        let id = self.cfg.id;
        let (progress, round) = (&self.progress, self.round);
        self.membership.committed(|v| {
            if v == id {
                round
            } else {
                progress.get(&v).map_or(0, |p| p.acked)
            }
        })
    }

    /// Reads whose round a majority answered, with their index, handed
    /// out (in order).
    fn confirm_reads(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let acked = self.round_acked();
        while let Some(&r) = self.reads.front() {
            let Some(index) = r.index.filter(|_| r.round <= acked) else {
                break;
            };
            self.reads.pop_front();
            self.reads_ready.push(ReadState { ctx: r.ctx, index });
        }
    }

    /// The leader's entry appended and sent: its index.
    fn append(&mut self, kind: Kind) -> Index {
        let index = self.log.last_index() + 1;
        let membership = matches!(kind, Kind::Membership(_));
        self.log.push(Entry {
            term: self.term,
            index,
            kind,
        });
        if membership {
            self.refresh_membership(true);
        }
        self.broadcast_append();
        index
    }

    /// A change of membership to `voters` and `learners`, if this member
    /// leads and the last change is committed: through a joint membership
    /// if the voters change (left by the leader once it commits), else at
    /// once.  The index of its entry.
    pub fn change_membership(
        &mut self,
        voters: &[NodeId],
        learners: &[NodeId],
    ) -> Result<Index, ChangeRefused> {
        if self.role != Role::Leader {
            return Err(ChangeRefused::NotLeader(NotLeader {
                leader: self.leader,
            }));
        }
        if self.membership.is_joint() || !self.membership_committed() || self.transfer.is_some() {
            return Err(ChangeRefused::Pending);
        }
        let old = &self.membership.voters;
        if voters.is_empty()
            || learners
                .iter()
                .any(|l| voters.contains(l) || old.contains(l))
        {
            return Err(ChangeRefused::Invalid);
        }
        let sorted = |v: &[NodeId]| {
            let mut v = v.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        };
        let (voters, learners) = (sorted(voters), sorted(learners));
        let mut old = old.clone();
        old.sort_unstable();
        let next = Membership {
            outgoing: if voters == old { Vec::new() } else { old },
            voters,
            learners,
        };
        Ok(self.append(Kind::Membership(next)))
    }

    /// The commit moved (a leader's): followers told; a joint membership
    /// now committed left; a leader no longer a voter of the committed
    /// membership steps down (the thesis, §4.2.2).
    fn committed_more(&mut self) {
        self.broadcast_append_or_commit();
        if self.own_term_committed() {
            let commit = self.log.commit;
            for r in self.reads.iter_mut().filter(|r| r.index.is_none()) {
                r.index = Some(commit);
            }
            self.confirm_reads();
        }
        if !self.membership_committed() {
            return;
        }
        if self.membership.is_joint() {
            let m = &self.membership;
            let next = Membership {
                voters: m.voters.clone(),
                outgoing: Vec::new(),
                learners: m.learners.clone(),
            };
            self.append(Kind::Membership(next));
        } else if !self.membership.votes(self.cfg.id) {
            self.become_follower(self.term, None);
        }
    }

    fn broadcast_append(&mut self) {
        for p in self.peers() {
            self.send_append(p);
        }
    }

    /// A new round of heartbeats, its time noted for the lease.
    fn broadcast_heartbeat(&mut self) {
        self.round += 1;
        let round = self.round;
        let (lease, now) = (u64::from(self.cfg.lease_ticks()), self.ticks);
        while self
            .rounds_sent
            .front()
            .is_some_and(|&(_, at)| at + lease <= now)
        {
            // Past any lease.
            self.rounds_sent.pop_front();
        }
        if self.rounds_sent.len() >= 4_096 {
            // Many reads within a lease: the oldest forgotten (the lease
            // only shortens).
            self.rounds_sent.pop_front();
        }
        self.rounds_sent.push_back((round, self.ticks));
        let commit = self.log.commit;
        for p in self.peers() {
            let Some(pr) = self.progress.get_mut(&p) else {
                continue;
            };
            // A lost probe may go again.
            pr.probe_sent = false;
            let c = commit.min(pr.matched);
            self.send(p, self.term, Body::Heartbeat { commit: c, round });
        }
    }

    fn send_append(&mut self, to: NodeId) {
        let last = self.log.last_index();
        let Some(pr) = self.progress.get_mut(&to) else {
            return;
        };
        if pr.probe && pr.probe_sent {
            return;
        }
        if !pr.probe && pr.next > last {
            return;
        }
        let prev_index = pr.next - 1;
        let Some(prev_term) = self.log.term(prev_index) else {
            // Compacted away: the snapshot instead, one at a time (one
            // made for it, if asked: [`send_snapshots`](Self::send_snapshots)).
            if self.cfg.fresh_snapshots {
                pr.probe = true;
                return;
            }
            let snapshot = self
                .snapshot
                .clone()
                .expect("a compacted log has its snapshot");
            pr.probe = true;
            pr.probe_sent = true;
            self.send(to, self.term, Body::Snapshot { snapshot });
            return;
        };
        let to_index = last.min(prev_index + self.cfg.max_append.max(1));
        let entries = self.log.slice(pr.next, to_index).to_vec();
        if pr.probe {
            pr.probe_sent = true;
        } else {
            pr.next = to_index + 1;
        }
        let commit = self.log.commit;
        self.send(
            to,
            self.term,
            Body::Append {
                prev_index,
                prev_term,
                entries,
                commit,
            },
        );
    }

    /// The commit index the leader's matches allow: the highest index a
    /// majority holds, if of its own term (§5.4.2: an older term's entry
    /// is committed only by one of the leader's own after it).
    fn maybe_commit(&mut self) -> bool {
        let progress = &self.progress;
        let q = self
            .membership
            .committed(|v| progress.get(&v).map_or(0, |p| p.matched));
        if q > self.log.commit && self.log.term(q) == Some(self.term) {
            self.log.commit = q;
            true
        } else {
            false
        }
    }

    /// A message from another member.
    pub fn step(&mut self, m: Message) {
        // From anyone: a member joining knows no membership yet; what a
        // non-member says counts nowhere (votes are counted by the
        // membership, acknowledgments by the leader's members).
        if m.to != self.cfg.id {
            return;
        }
        // Terms first.
        if m.term > self.term {
            match m.body {
                Body::PreVote { .. } => {}
                // Granted at the term it would stand in: not a newer term.
                Body::PreVoteResp { granted: true } => {}
                Body::Vote { .. } if self.in_lease() => return,
                Body::Append { .. } | Body::Heartbeat { .. } => {
                    self.become_follower(m.term, Some(m.from))
                }
                _ => self.become_follower(m.term, None),
            }
        } else if m.term < self.term {
            match m.body {
                // A leader of an older term learns of this one and steps
                // down.
                Body::Append { .. } | Body::Heartbeat { .. } => {
                    self.send(
                        m.from,
                        self.term,
                        Body::AppendResp {
                            index: 0,
                            refused: true,
                            hint: 0,
                        },
                    );
                }
                Body::PreVote { .. } => {
                    self.send(m.from, self.term, Body::PreVoteResp { granted: false })
                }
                Body::Vote { .. } | Body::TransferVote { .. } => {
                    self.send(m.from, self.term, Body::VoteResp { granted: false })
                }
                _ => {}
            }
            return;
        }
        match m.body {
            Body::PreVote {
                last_index,
                last_term,
            } => {
                let granted = m.term > self.term
                    && !self.abstain
                    && !self.in_lease()
                    && self.log.is_up_to_date(last_index, last_term);
                let term = if granted { m.term } else { self.term };
                self.send(m.from, term, Body::PreVoteResp { granted });
            }
            Body::Vote {
                last_index,
                last_term,
            } => {
                // Within a promise to a leader no new vote is given, even
                // at a term raised meanwhile (by a late answer, say); one
                // given is given again.
                let free = self.vote.is_none() && !self.in_lease();
                let granted = (free || self.vote == Some(m.from))
                    && !self.abstain
                    && self.leader.is_none()
                    && self.log.is_up_to_date(last_index, last_term);
                if granted {
                    self.vote = Some(m.from);
                    self.reset_timeout();
                }
                self.send(m.from, self.term, Body::VoteResp { granted });
            }
            // Asked on the leader's word: its lease given up, the promise
            // to it binds no more — otherwise as a vote.
            Body::TransferVote {
                last_index,
                last_term,
            } => {
                let granted = (self.vote.is_none() || self.vote == Some(m.from))
                    && !self.abstain
                    && self.leader.is_none()
                    && self.log.is_up_to_date(last_index, last_term);
                if granted {
                    self.vote = Some(m.from);
                    self.reset_timeout();
                }
                self.send(m.from, self.term, Body::VoteResp { granted });
            }
            // From its leader: stand now (it holds the leader's log).
            Body::TimeoutNow => {
                if self.leader == Some(m.from) && self.role == Role::Follower && self.promotable() {
                    self.stand(false, true);
                }
            }
            Body::PreVoteResp { granted } => {
                if self.role == Role::PreCandidate && (m.term == self.term + 1 || !granted) {
                    self.votes.insert(m.from, granted);
                    self.tally();
                }
            }
            Body::VoteResp { granted } => {
                if self.role == Role::Candidate {
                    self.votes.insert(m.from, granted);
                    self.tally();
                }
            }
            Body::Append {
                prev_index,
                prev_term,
                entries,
                commit,
            } => {
                self.hear_leader(m.from);
                self.handle_append(m.from, prev_index, prev_term, &entries, commit);
            }
            Body::Snapshot { snapshot } => {
                self.hear_leader(m.from);
                self.handle_snapshot(m.from, snapshot);
            }
            Body::Heartbeat { commit, round } => {
                self.hear_leader(m.from);
                let c = commit.min(self.log.last_index());
                if c > self.log.commit {
                    self.log.commit = c;
                }
                let last = self.log.last_index();
                self.send(m.from, self.term, Body::HeartbeatResp { last, round });
            }
            Body::AppendResp {
                index,
                refused,
                hint,
            } => self.handle_append_resp(m.from, index, refused, hint),
            Body::HeartbeatResp { last, round } => self.handle_heartbeat_resp(m.from, last, round),
        }
    }

    /// A leader of this term heard.
    fn hear_leader(&mut self, from: NodeId) {
        if self.role != Role::Follower || self.leader != Some(from) {
            debug_assert!(
                self.role != Role::Leader,
                "two leaders in term {}",
                self.term
            );
            self.become_follower(self.term, Some(from));
        }
        self.elapsed = 0;
        self.since_leader = 0;
    }

    fn handle_append(
        &mut self,
        from: NodeId,
        prev_index: Index,
        prev_term: Term,
        entries: &[Entry],
        commit: Index,
    ) {
        if prev_index < self.log.commit {
            // Behind what is committed here: those entries match already.
            let index = self.log.commit;
            self.send(
                from,
                self.term,
                Body::AppendResp {
                    index,
                    refused: false,
                    hint: 0,
                },
            );
            return;
        }
        if self.log.term(prev_index) != Some(prev_term) {
            let hint = self.log.hint(prev_index, prev_term);
            self.send(
                from,
                self.term,
                Body::AppendResp {
                    index: prev_index,
                    refused: true,
                    hint,
                },
            );
            return;
        }
        self.log.merge(entries);
        let newer = entries
            .iter()
            .any(|e| matches!(e.kind, Kind::Membership(_)) && e.index > self.membership_at.0);
        self.refresh_membership(newer);
        let matched = prev_index + entries.len() as Index;
        let c = commit.min(matched);
        if c > self.log.commit {
            self.log.commit = c;
        }
        self.send(
            from,
            self.term,
            Body::AppendResp {
                index: matched,
                refused: false,
                hint: 0,
            },
        );
    }

    fn handle_append_resp(&mut self, from: NodeId, index: Index, refused: bool, hint: Index) {
        if self.role != Role::Leader {
            return;
        }
        let Some(pr) = self.progress.get_mut(&from) else {
            return;
        };
        pr.active = true;
        if refused {
            if index <= pr.matched || (pr.probe && index + 1 != pr.next) {
                // Late: about an append already answered, or not the
                // probe out now (etcd's check).
                return;
            }
            pr.next = (pr.matched + 1).max(index.min(hint + 1));
            pr.probe = true;
            pr.probe_sent = false;
            pr.stalls = 0;
        } else {
            if index > pr.matched {
                pr.matched = index;
                pr.stalls = 0;
                // A round done: the next one begun at the log's end.
                if index >= pr.round.0 {
                    pr.caught = self.ticks - pr.round.1 <= u64::from(self.cfg.election_ticks);
                    pr.round = (self.log.last_index(), self.ticks);
                }
            }
            pr.next = pr.next.max(index + 1);
            if pr.probe {
                pr.probe = false;
                pr.probe_sent = false;
            }
            if self.maybe_commit() {
                // Followers learn the commit now, not at the next round.
                self.committed_more();
            }
            if self.transfer.is_some_and(|t| t.to == from) {
                self.maybe_send_timeout_now();
            }
        }
        self.send_append(from);
    }

    /// After the commit moved: an append to each follower that has
    /// entries to take, a heartbeat (carrying the commit) to the rest.
    fn broadcast_append_or_commit(&mut self) {
        let last = self.log.last_index();
        let commit = self.log.commit;
        for p in self.peers() {
            let Some(pr) = self.progress.get(&p) else {
                continue;
            };
            if !pr.probe && pr.next <= last {
                self.send_append(p);
            } else {
                // The last round again: its answer proves no more.
                let c = commit.min(pr.matched);
                let round = self.round;
                self.send(p, self.term, Body::Heartbeat { commit: c, round });
            }
        }
    }

    fn handle_heartbeat_resp(&mut self, from: NodeId, _last: Index, round: u64) {
        if self.role != Role::Leader {
            return;
        }
        let leader_last = self.log.last_index();
        let Some(pr) = self.progress.get_mut(&from) else {
            return;
        };
        pr.active = true;
        if round > pr.acked {
            pr.acked = round;
            self.confirm_reads();
        }
        let Some(pr) = self.progress.get_mut(&from) else {
            return;
        };
        if pr.matched < leader_last {
            if !pr.probe && pr.matched + 1 < pr.next {
                // Appends out and none taken since: lost, or slow — after
                // a few rounds, taken as lost.  (Its last index does not
                // tell: entries of an older term may stand past it.)
                pr.stalls += 1;
                if pr.stalls >= STALLS {
                    pr.probe = true;
                    pr.probe_sent = false;
                    pr.next = pr.matched + 1;
                    pr.stalls = 0;
                }
            }
            self.send_append(from);
        }
    }

    /// The leader's snapshot: ignored if this member committed as far,
    /// taken as a commit if its log holds the snapshot's last entry (the
    /// entries before it match), else installed in place of the log.
    fn handle_snapshot(&mut self, from: NodeId, s: Snapshot) {
        let index = if s.index <= self.log.commit {
            self.log.commit
        } else if self.log.term(s.index) == Some(s.term) {
            self.log.commit = s.index;
            s.index
        } else {
            self.log.install((s.index, s.term));
            self.snapshot = Some(s.clone());
            self.installing = Some(s.clone());
            self.refresh_membership(true);
            s.index
        };
        self.send(
            from,
            self.term,
            Body::AppendResp {
                index,
                refused: false,
                hint: 0,
            },
        );
    }

    /// The state machine's snapshot at `snapshot.index` (at most what was
    /// applied), persisted by the caller: the log's entries up to it
    /// dropped, the snapshot sent to members that need them.
    pub fn compact(&mut self, snapshot: Snapshot) {
        if snapshot.index <= self.log.snapshot_point().0 {
            return;
        }
        assert_eq!(
            self.log.term(snapshot.index),
            Some(snapshot.term),
            "a snapshot of another log"
        );
        self.log.compact(snapshot.index);
        self.snapshot = Some(snapshot);
    }

    /// A leader's: the lowest index a member heard from lately still
    /// catches up from by entries — those after it in the log, not all
    /// sent yet — if one does.  Compacting past it would cost it a
    /// snapshot (gh #51).
    pub fn catching_up_from(&self) -> Option<Index> {
        if self.role != Role::Leader {
            return None;
        }
        self.progress
            .iter()
            .filter(|&(&p, pr)| {
                p != self.cfg.id
                    && pr.active
                    && pr.next <= self.log.last_index()
                    && self.log.term(pr.next.saturating_sub(1)).is_some()
            })
            .map(|(_, pr)| pr.next.saturating_sub(1))
            .min()
    }

    /// A leader's: whether a member needs entries compacted away — a
    /// snapshot.  The caller may take a fresh one first ([`compact`](Self::compact)
    /// at what it applied), so the member gets the state as it is, not as
    /// it was at the last snapshot (CockroachDB sends snapshots made at
    /// the moment; a range's keys may have moved since an old one).
    pub fn needs_snapshot(&self) -> bool {
        self.role == Role::Leader
            && self.progress.iter().any(|(&p, pr)| {
                p != self.cfg.id && self.log.term(pr.next.saturating_sub(1)).is_none()
            })
    }

    /// A leader's last snapshot sent to every member waiting for one
    /// ([`needs_snapshot`](Self::needs_snapshot)) — its caller made it of
    /// the state as it is now ([`Config::fresh_snapshots`]).
    pub fn send_snapshots(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        let waiting: Vec<NodeId> = self
            .progress
            .iter()
            .filter(|&(&p, pr)| {
                p != self.cfg.id
                    && !pr.probe_sent
                    && self.log.term(pr.next.saturating_sub(1)).is_none()
            })
            .map(|(&p, _)| p)
            .collect();
        for p in waiting {
            let pr = self.progress.get_mut(&p).expect("listed");
            pr.probe = true;
            pr.probe_sent = true;
            self.send(
                p,
                self.term,
                Body::Snapshot {
                    snapshot: snapshot.clone(),
                },
            );
        }
    }

    /// Whether there is anything for the caller to do.
    pub fn has_ready(&self) -> bool {
        self.installing.is_some()
            || self.round_wanted
            || !self.reads_ready.is_empty()
            || !self.msgs.is_empty()
            || self.hard_state() != self.saved
            || self.log.last_index() >= self.unstable_from()
            || self.log.commit > self.log.applied
    }

    fn unstable_from(&self) -> Index {
        // The first entry not yet handed out: past the stable ones and any
        // taken but not advanced.
        self.log.stable_index() + 1
    }

    /// What to persist, send and apply now.
    pub fn ready(&mut self) -> Ready {
        if std::mem::take(&mut self.round_wanted) && self.role == Role::Leader {
            // One round for every read asked since the last.
            self.broadcast_heartbeat();
            self.confirm_reads();
        }
        let hs = self.hard_state();
        let hard_state = (hs != self.saved).then_some(hs);
        let voted = hs.term != self.saved.term || hs.vote != self.saved.vote;
        self.saved = hs;
        let snapshot = self.installing.take();
        let entries = self.log.take_unstable();
        Ready {
            must_sync: voted || snapshot.is_some() || !entries.is_empty(),
            snapshot,
            hard_state,
            entries,
            messages: std::mem::take(&mut self.msgs),
            committed: self.log.take_committed(),
            reads: std::mem::take(&mut self.reads_ready),
        }
    }

    /// `ready` done: its entries persisted, its committed entries applied.
    pub fn advance(&mut self, ready: &Ready) {
        if let Some(e) = ready.entries.last() {
            self.log.stable_to(e.index, e.term);
            if self.role == Role::Leader {
                let own = self.log.stable_index();
                let id = self.cfg.id;
                if let Some(pr) = self.progress.get_mut(&id) {
                    pr.matched = pr.matched.max(own);
                }
                if self.maybe_commit() {
                    self.committed_more();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: Index, term: Term) -> Entry {
        Entry {
            term,
            index,
            kind: Kind::Command(vec![index as u8]),
        }
    }

    fn member(id: NodeId, term: Term, terms: &[Term]) -> Raft {
        let entries = terms
            .iter()
            .enumerate()
            .map(|(i, &t)| entry(i as Index + 1, t))
            .collect();
        let mut cfg = Config::new(id, &[1, 2, 3]);
        cfg.pre_vote = false;
        let hard = HardState {
            term,
            vote: None,
            commit: 0,
        };
        Raft::new(cfg, hard, Log::restore((0, 0), entries, 0, 0), None)
    }

    /// Ticks until `r` stands (bounded: a member that never stands fails
    /// here, not by hanging).
    fn stand(r: &mut Raft) {
        for _ in 0..1_000 {
            if r.role() == Role::Candidate {
                return;
            }
            r.tick();
        }
        panic!("member {} never stood", r.id());
    }

    fn msg(from: NodeId, to: NodeId, term: Term, body: Body) -> Message {
        Message {
            from,
            to,
            term,
            body,
        }
    }

    /// Three members of one group passing their messages until none is
    /// left (bounded), those `drop` says lost; no tick.
    fn pump(rs: &mut [Raft], drop: impl Fn(&Message) -> bool) {
        for _ in 0..1_000 {
            let mut out = Vec::new();
            for r in rs.iter_mut() {
                let rd = r.ready();
                r.advance(&rd);
                out.extend(rd.messages);
            }
            if out.is_empty() {
                return;
            }
            for m in out {
                if !drop(&m) {
                    let to = usize::try_from(m.to).unwrap() - 1;
                    rs[to].step(m);
                }
            }
        }
        panic!("messages without end");
    }

    /// Members 1, 2 and 3, member 1 elected and an entry committed.
    fn led_by_one() -> Vec<Raft> {
        let mut rs = vec![member(1, 1, &[]), member(2, 1, &[]), member(3, 1, &[])];
        for r in &mut rs {
            // Started long ago: no promise to a leader holds them yet.
            r.promised_none();
        }
        stand(&mut rs[0]);
        pump(&mut rs, |_| false);
        assert_eq!(rs[0].role(), Role::Leader);
        rs[0].propose(vec![7]).unwrap();
        pump(&mut rs, |_| false);
        rs
    }

    /// A leadership handed over (the thesis, §3.10): the target elected
    /// at once, in the next term, though the third member heard the old
    /// leader within a lease — its vote asked on the leader's word, the
    /// old leader's lease given up first.  (Member 1 cut off once it sent
    /// `TimeoutNow`: member 2 is elected by member 3 alone.)
    #[test]
    fn a_leadership_is_handed_over() {
        let mut rs = led_by_one();
        let term = rs[0].term();
        // A round of heartbeats answered: its lease held.
        rs[0].tick();
        pump(&mut rs, |_| false);
        assert!(rs[0].holds_lease());
        assert!(rs[0].transfer_leadership(2));
        assert!(!rs[0].holds_lease(), "its lease given up");
        assert_eq!(rs[0].propose(vec![8]).map_err(|e| e.leader), Err(Some(2)));
        let sent = std::cell::Cell::new(false);
        pump(&mut rs, |m| {
            let cut = sent.get() && (m.from == 1 || m.to == 1);
            if m.body == Body::TimeoutNow {
                sent.set(true);
            }
            cut
        });
        assert_eq!(rs[1].role(), Role::Leader);
        assert_eq!(rs[1].term(), term + 1);
        assert_eq!(rs[2].leader(), Some(2));
        // Without the leader's word a vote within the lease is refused.
        let mut rs = led_by_one();
        rs[1].stand(false, false);
        pump(&mut rs, |m| m.from == 1 || m.to == 1);
        assert_ne!(rs[1].role(), Role::Leader);
    }

    /// Ticks a pause kept from the clock, counted for the lease alone
    /// (`quiet_ticks`, as a host counts them on waking, gh #47): the
    /// lease ends with them — another may have been elected meanwhile —
    /// while the leader's timers stand (it leads on, in its term, and its
    /// next round answered gives it a lease again).
    #[test]
    fn a_pause_counted_ends_the_lease_not_the_term() {
        let mut rs = led_by_one();
        let term = rs[0].term();
        rs[0].tick();
        pump(&mut rs, |_| false);
        assert!(rs[0].holds_lease());
        let lease = u64::from(rs[0].cfg.lease_ticks());
        rs[0].quiet_ticks(lease - 1);
        assert!(rs[0].holds_lease(), "within its lease still");
        rs[0].quiet_ticks(1);
        assert!(
            !rs[0].holds_lease(),
            "the time that passed is past its lease"
        );
        assert_eq!(rs[0].lease_read(), None);
        assert_eq!((rs[0].role(), rs[0].term()), (Role::Leader, term));
        rs[0].tick();
        pump(&mut rs, |_| false);
        assert!(rs[0].holds_lease(), "a round answered since");
        assert_eq!(rs[0].term(), term);
    }

    /// A target behind is brought up to the log's end before it is told
    /// to stand; a transfer not done within an election timeout is given
    /// up — the leader leads on, takes proposals again, and serves no
    /// lease read for the rest of its term.
    #[test]
    fn a_transfer_waits_for_its_target_and_is_given_up() {
        let mut rs = led_by_one();
        // Member 3 misses two entries.
        for c in [8, 9] {
            rs[0].propose(vec![c]).unwrap();
        }
        pump(&mut rs, |m| m.to == 3);
        assert!(rs[2].log().last_index() < rs[0].log().last_index());
        assert!(rs[0].transfer_leadership(3));
        // (Its appends lost before, the leader finds where it is again
        // by heartbeats.)
        for _ in 0..rs[0].cfg.election_ticks / 2 {
            pump(&mut rs, |_| false);
            if rs[2].role() == Role::Leader {
                break;
            }
            rs[0].tick();
        }
        assert_eq!(rs[2].role(), Role::Leader, "caught up, then elected");
        assert_eq!(rs[2].log().last_index(), rs[1].log().last_index());
        // Given up: its target unreachable.
        let mut rs = led_by_one();
        assert!(rs[0].transfer_leadership(2));
        pump(&mut rs, |m| m.to == 2 || m.from == 2);
        for _ in 0..rs[0].cfg.election_ticks {
            rs[0].tick();
            pump(&mut rs, |m| m.to == 2 || m.from == 2);
        }
        assert_eq!(rs[0].role(), Role::Leader);
        assert_eq!(rs[0].transferring_to(), None);
        assert!(rs[0].propose(vec![9]).is_ok());
        pump(&mut rs, |m| m.to == 2 || m.from == 2);
        assert!(!rs[0].holds_lease(), "no lease read again this term");
        // Not to itself, a non-member, or as a follower.
        assert!(!rs[0].transfer_leadership(1));
        assert!(!rs[0].transfer_leadership(9));
        assert!(!rs[1].transfer_leadership(3));
    }

    /// A member always an entry behind the commit under steady writes
    /// keeps up — it reaches each round's end within an election timeout
    /// (the thesis's rounds, §4.2.1); one that stops answering does not
    /// once its round runs longer.  (Found by §M20 C5: a learner added
    /// under writes waited 15 s to be found caught up.)
    #[test]
    fn a_member_keeps_up_by_rounds() {
        let mut r = member(1, 1, &[]);
        stand(&mut r);
        let term = r.term();
        r.step(msg(2, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(r.role(), Role::Leader);
        let ack = |r: &mut Raft, from: NodeId, index: Index| {
            r.step(msg(
                from,
                1,
                term,
                Body::AppendResp {
                    index,
                    refused: false,
                    hint: 0,
                },
            ));
        };
        let write = |r: &mut Raft| {
            let i = r.propose(vec![1]).unwrap();
            let rd = r.ready();
            r.advance(&rd);
            i
        };
        let mut behind = 0;
        for _ in 0..20 {
            let i = write(&mut r);
            ack(&mut r, 2, i);
            ack(&mut r, 3, behind);
            behind = i;
            r.tick();
        }
        assert!(
            r.progress[&3].matched < r.log().commit_index(),
            "an entry behind"
        );
        assert!(r.caught_up(3), "keeps up");
        for _ in 0..=r.cfg.election_ticks + 1 {
            let i = write(&mut r);
            ack(&mut r, 2, i);
            r.tick();
        }
        assert!(!r.caught_up(3), "stopped answering");
        assert!(r.caught_up(2));
    }

    /// A leader does not commit an older term's entry by counting the
    /// members holding it — only through one of its own term after it
    /// (Raft §5.4.2, Figure 8).
    #[test]
    fn an_older_terms_entry_is_not_committed_by_counting() {
        let mut r = member(1, 3, &[1, 2]);
        stand(&mut r);
        let term = r.term();
        r.step(msg(2, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(r.role(), Role::Leader);
        let rd = r.ready();
        r.advance(&rd);
        // Its own noop (index 3) persisted; member 2 holds up to 2.
        r.step(msg(
            2,
            1,
            term,
            Body::AppendResp {
                index: 2,
                refused: false,
                hint: 0,
            },
        ));
        assert_eq!(
            r.log().commit_index(),
            0,
            "an older term's entry committed by counting"
        );
        r.step(msg(
            2,
            1,
            term,
            Body::AppendResp {
                index: 3,
                refused: false,
                hint: 0,
            },
        ));
        assert_eq!(
            r.log().commit_index(),
            3,
            "its own entry commits those before it"
        );
    }

    /// A follower commits only what it is known to share with the leader:
    /// entries past an append's last, of another term, may not be the
    /// leader's.
    #[test]
    fn a_follower_commits_only_what_matches() {
        let mut f = member(2, 3, &[1, 1, 2, 2]);
        f.step(msg(
            1,
            2,
            3,
            Body::Append {
                prev_index: 1,
                prev_term: 1,
                entries: vec![entry(2, 1)],
                commit: 4,
            },
        ));
        assert_eq!(f.log().commit_index(), 2);
        f.step(msg(
            1,
            2,
            3,
            Body::Heartbeat {
                commit: 2,
                round: 1,
            },
        ));
        assert_eq!(f.log().commit_index(), 2);
    }

    /// An append repeated, late or out of order changes nothing; one that
    /// differs replaces the tail from where it differs.
    #[test]
    fn appends_repeated_or_late_change_nothing() {
        let mut f = member(2, 3, &[1, 1, 3]);
        let append = |prev: Index, prev_term: Term, entries: Vec<Entry>| {
            msg(
                1,
                2,
                3,
                Body::Append {
                    prev_index: prev,
                    prev_term,
                    entries,
                    commit: 0,
                },
            )
        };
        f.step(append(0, 0, vec![entry(1, 1)]));
        assert_eq!(f.log().last_index(), 3, "a late append truncated");
        f.step(append(1, 1, vec![entry(2, 1), entry(3, 3)]));
        assert_eq!(f.log().last_index(), 3);
        f.step(append(1, 1, vec![entry(2, 3)]));
        assert_eq!(f.log().last_index(), 2, "the differing tail replaced");
        assert_eq!(f.log().term(2), Some(3));
    }

    /// A member whose log ends in a joint membership (1, 2, 3 → 1, 4, 5),
    /// term 3.
    fn joint_member(id: NodeId) -> Raft {
        let joint = Entry {
            term: 2,
            index: 2,
            kind: Kind::Membership(Membership {
                voters: vec![1, 4, 5],
                outgoing: vec![1, 2, 3],
                learners: vec![],
            }),
        };
        let mut cfg = Config::new(id, &[1, 2, 3]);
        cfg.pre_vote = false;
        let hard = HardState {
            term: 3,
            vote: None,
            commit: 0,
        };
        Raft::new(
            cfg,
            hard,
            Log::restore((0, 0), vec![entry(1, 1), joint], 0, 0),
            None,
        )
    }

    fn ack(from: NodeId, term: Term, index: Index) -> Message {
        msg(
            from,
            1,
            term,
            Body::AppendResp {
                index,
                refused: false,
                hint: 0,
            },
        )
    }

    /// In a joint membership an election needs a majority of each set of
    /// voters, and so does a commit; then the leader leaves the joint
    /// membership by itself.
    #[test]
    fn a_joint_membership_needs_both_majorities() {
        let mut r = joint_member(1);
        assert!(r.membership().is_joint());
        stand(&mut r);
        let term = r.term();
        let votes: BTreeMap<NodeId, ()> = r.ready().messages.iter().map(|m| (m.to, ())).collect();
        assert_eq!(
            votes.keys().copied().collect::<Vec<_>>(),
            vec![2, 3, 4, 5],
            "votes asked of both sets"
        );
        // 1, 2, 3: the old voters' majority, not the new ones'.
        r.step(msg(2, 1, term, Body::VoteResp { granted: true }));
        r.step(msg(3, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(r.role(), Role::Candidate, "won by one set's majority");
        r.step(msg(4, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(r.role(), Role::Leader);
        let rd = r.ready();
        r.advance(&rd);
        // Its no-op (3) held by 1, 2, 3: not by a majority of 1, 4, 5.
        r.step(ack(2, term, 3));
        r.step(ack(3, term, 3));
        assert_eq!(r.log().commit_index(), 0, "committed by one set's majority");
        r.step(ack(5, term, 3));
        assert_eq!(r.log().commit_index(), 3);
        // The joint membership committed: left at once.
        let last = r.log().entry(r.log().last_index()).expect("held").clone();
        assert_eq!(last.kind, Kind::Membership(Membership::of(&[1, 4, 5])));
        assert_eq!(r.membership(), &Membership::of(&[1, 4, 5]));
    }

    /// A vote refused by a majority of either set loses the election.
    #[test]
    fn a_joint_election_is_lost_by_either_sets_refusal() {
        let mut r = joint_member(1);
        stand(&mut r);
        let term = r.term();
        r.step(msg(4, 1, term, Body::VoteResp { granted: false }));
        r.step(msg(2, 1, term, Body::VoteResp { granted: true }));
        r.step(msg(3, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(r.role(), Role::Candidate);
        r.step(msg(5, 1, term, Body::VoteResp { granted: false }));
        assert_eq!(r.role(), Role::Follower, "the new voters' majority refused");
    }

    /// … and by the old voters' refusal as well.
    #[test]
    fn a_joint_election_is_lost_by_the_old_voters_refusal() {
        let mut r = joint_member(1);
        stand(&mut r);
        let term = r.term();
        r.step(msg(4, 1, term, Body::VoteResp { granted: true }));
        r.step(msg(2, 1, term, Body::VoteResp { granted: false }));
        assert_eq!(r.role(), Role::Candidate);
        r.step(msg(3, 1, term, Body::VoteResp { granted: false }));
        assert_eq!(r.role(), Role::Follower, "the old voters' majority refused");
    }

    /// A learner, and a member that joins knowing no membership, never
    /// stand; a member removed stands only while its removal is not
    /// committed.
    #[test]
    fn who_stands() {
        let mut learner = Raft::new(
            Config::new(9, &[1, 2, 3]),
            HardState::default(),
            Log::restore(
                (0, 0),
                vec![Entry {
                    term: 1,
                    index: 1,
                    kind: Kind::Membership(Membership {
                        voters: vec![1, 2, 3],
                        outgoing: vec![],
                        learners: vec![9],
                    }),
                }],
                1,
                0,
            ),
            None,
        );
        let mut joining = Raft::new(
            Config::new(9, &[]),
            HardState::default(),
            Log::default(),
            None,
        );
        for _ in 0..1000 {
            learner.tick();
            joining.tick();
        }
        assert_eq!(learner.role(), Role::Follower);
        assert_eq!(joining.role(), Role::Follower);
        // Removed (1, 2, 3 → 2, 3, 4) but not committed: stands.
        let removal = |commit| {
            let e = Entry {
                term: 1,
                index: 2,
                kind: Kind::Membership(Membership::of(&[2, 3, 4])),
            };
            let mut cfg = Config::new(1, &[1, 2, 3]);
            cfg.pre_vote = false;
            let hard = HardState {
                term: 1,
                vote: None,
                commit,
            };
            Raft::new(
                cfg,
                hard,
                Log::restore((0, 0), vec![entry(1, 1), e], commit, 0),
                None,
            )
        };
        let (mut pending, mut done) = (removal(1), removal(2));
        for _ in 0..1000 {
            pending.tick();
            done.tick();
        }
        assert_eq!(pending.role(), Role::Candidate);
        assert_eq!(done.role(), Role::Follower);
    }

    /// A member that heard a leader gives no vote for an election timeout
    /// — at a term raised meanwhile by a late answer, and after a restart
    /// (it may have answered a leader just before): a leader's lease rests
    /// on it.  After that, it votes.
    #[test]
    fn a_promise_to_a_leader_holds() {
        let granted = |r: &mut Raft, term: Term| {
            r.step(msg(
                3,
                2,
                term,
                Body::Vote {
                    last_index: 9,
                    last_term: 9,
                },
            ));
            r.ready()
                .messages
                .iter()
                .any(|m| m.body == Body::VoteResp { granted: true })
        };
        let wait = |r: &mut Raft| {
            for _ in 0..r.cfg.election_ticks {
                r.tick();
            }
        };
        let mut f = member(2, 1, &[1]);
        f.step(msg(
            1,
            2,
            1,
            Body::Heartbeat {
                commit: 0,
                round: 1,
            },
        ));
        // A late refusal of term 2 raises its term; it knows no leader.
        f.step(msg(3, 2, 2, Body::PreVoteResp { granted: false }));
        assert_eq!((f.term(), f.leader()), (2, None));
        assert!(!granted(&mut f, 2), "a vote at the raised term");
        assert!(!granted(&mut f, 3), "a vote at a later term");
        wait(&mut f);
        assert!(granted(&mut f, 5), "no vote once the promise ran out");
        // Restarted: no vote for an election timeout from its start.
        let mut r = member(2, 1, &[1]);
        assert!(!granted(&mut r, 2), "a vote just after a restart");
        wait(&mut r);
        assert!(granted(&mut r, 5));
    }

    /// A read is confirmed only by a majority's answers to a round sent
    /// after it was asked — an answer to an earlier round, however late
    /// it comes, proves nothing about the time since.  A lease lasts
    /// `lease_ticks` from the round a majority answered.
    #[test]
    fn a_read_waits_for_a_round_sent_after_it() {
        let mut l = member(1, 0, &[]);
        stand(&mut l);
        let term = l.term();
        l.step(msg(2, 1, term, Body::VoteResp { granted: true }));
        assert_eq!(l.role(), Role::Leader);
        let rd = l.ready();
        l.advance(&rd);
        let last = l.log().last_index();
        l.step(msg(
            2,
            1,
            term,
            Body::AppendResp {
                index: last,
                refused: false,
                hint: 0,
            },
        ));
        assert_eq!(l.log().commit_index(), last, "its no-op committed");
        let rd = l.ready();
        l.advance(&rd);
        l.read_index(7).expect("a leader");
        let rd = l.ready();
        let round = rd
            .messages
            .iter()
            .find_map(|m| match m.body {
                Body::Heartbeat { round, .. } => Some(round),
                _ => None,
            })
            .expect("a round sent for the read");
        let answer = |l: &mut Raft, round| {
            l.step(msg(2, 1, term, Body::HeartbeatResp { last, round }));
            l.ready().reads
        };
        assert!(
            answer(&mut l, round - 1).is_empty(),
            "confirmed by an earlier round"
        );
        assert_eq!(
            answer(&mut l, round),
            vec![ReadState {
                ctx: 7,
                index: last
            }]
        );
        // The lease, from that round's sending.
        assert_eq!(l.lease_read(), Some(last));
        for _ in 0..l.cfg.lease_ticks() {
            l.tick();
        }
        assert_eq!(l.lease_read(), None, "a lease past its ticks");
    }
}
