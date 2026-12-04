//! The protocol: one member of one group.

use std::collections::BTreeMap;

use nucleus_platform::{Rng, SplitMix64};

use crate::log::Log;
use crate::{Body, Entry, Index, Kind, Message, NodeId, Snapshot, Term};

/// Heartbeat rounds a follower may fall behind what was sent it before
/// the leader takes its appends as lost and probes again.
const STALLS: u32 = 3;

/// How a member is set up.
#[derive(Debug, Clone)]
pub struct Config {
    /// This member.
    pub id: NodeId,
    /// The group's voters, this member among them.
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
}

impl Config {
    /// A member `id` of `voters`, with the defaults: elections after 10
    /// to 20 ticks, heartbeats every tick, pre-vote and CheckQuorum on.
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
        }
    }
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

/// What a member asks of its caller, in this order: persist `snapshot`
/// (and install it in the state machine: it replaces the state, and the
/// log up to it), `hard_state` and `entries` (`entries[0]` and after
/// replace what is persisted from its index), then send `messages`, then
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
}

impl Ready {
    /// Nothing to do.
    pub fn is_empty(&self) -> bool {
        self.snapshot.is_none()
            && self.hard_state.is_none()
            && self.entries.is_empty()
            && self.messages.is_empty()
            && self.committed.is_empty()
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
    heartbeat_elapsed: u32,
    rng: SplitMix64,
    msgs: Vec<Message>,
    /// The hard state as last handed out.
    saved: HardState,
    /// The latest snapshot: the log holds the entries after it.
    snapshot: Option<Snapshot>,
    /// A snapshot from the leader not yet handed out to install.
    installing: Option<Snapshot>,
}

impl Raft {
    /// A member as `hard`, `log` and the `snapshot` the log follows
    /// restore it (a new one: all empty).
    pub fn new(cfg: Config, hard: HardState, log: Log, snapshot: Option<Snapshot>) -> Self {
        assert!(cfg.voters.contains(&cfg.id), "a member votes in its group");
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
            heartbeat_elapsed: 0,
            rng,
            msgs: Vec::new(),
            saved: hard,
            snapshot,
            installing: None,
            cfg,
        };
        r.reset_timeout();
        r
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

    fn quorum(&self) -> usize {
        self.cfg.voters.len() / 2 + 1
    }

    fn reset_timeout(&mut self) {
        let e = self.cfg.election_ticks;
        self.timeout = e + self.rng.below(u64::from(e)) as u32;
        self.elapsed = 0;
    }

    /// Whether a leader was heard within an election timeout: it may still
    /// hold its lease, so votes are ignored (CheckQuorum's other half).
    fn in_lease(&self) -> bool {
        self.cfg.check_quorum && self.leader.is_some() && self.elapsed < self.cfg.election_ticks
    }

    fn send(&mut self, to: NodeId, term: Term, body: Body) {
        self.msgs.push(Message {
            from: self.cfg.id,
            to,
            term,
            body,
        });
    }

    fn peers(&self) -> Vec<NodeId> {
        self.cfg
            .voters
            .iter()
            .copied()
            .filter(|&v| v != self.cfg.id)
            .collect()
    }

    fn become_follower(&mut self, term: Term, leader: Option<NodeId>) {
        if term > self.term {
            self.term = term;
            self.vote = None;
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.progress.clear();
        self.votes.clear();
        self.reset_timeout();
    }

    /// One tick of the caller's clock.
    pub fn tick(&mut self) {
        self.elapsed += 1;
        match self.role {
            Role::Leader => {
                self.heartbeat_elapsed += 1;
                if self.heartbeat_elapsed >= self.cfg.heartbeat_ticks {
                    self.heartbeat_elapsed = 0;
                    self.broadcast_heartbeat();
                }
                if self.elapsed >= self.cfg.election_ticks {
                    self.elapsed = 0;
                    if self.cfg.check_quorum && !self.quorum_active() {
                        self.become_follower(self.term, None);
                    }
                }
            }
            _ => {
                if self.elapsed >= self.timeout {
                    self.campaign(self.cfg.pre_vote);
                }
            }
        }
    }

    /// Whether a majority was heard since the last check (resetting it).
    fn quorum_active(&mut self) -> bool {
        let id = self.cfg.id;
        let mut n = 0;
        for (&p, pr) in self.progress.iter_mut() {
            if p == id || pr.active {
                n += 1;
            }
            pr.active = false;
        }
        n >= self.quorum()
    }

    fn campaign(&mut self, pre: bool) {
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
            (
                self.term,
                Body::Vote {
                    last_index: self.log.last_index(),
                    last_term: self.log.last_term(),
                },
            )
        };
        self.reset_timeout();
        self.votes.clear();
        self.votes.insert(self.cfg.id, true);
        if self.tally() {
            return;
        }
        for p in self.peers() {
            self.send(p, term, body.clone());
        }
    }

    /// Counts the votes: won (and acted on), lost (a follower again), or
    /// still open.  Whether it decided.
    fn tally(&mut self) -> bool {
        let yes = self.votes.values().filter(|&&g| g).count();
        let no = self.votes.len() - yes;
        if yes >= self.quorum() {
            if self.role == Role::PreCandidate {
                self.campaign(false);
            } else {
                self.become_leader();
            }
            true
        } else if no >= self.quorum() {
            self.become_follower(self.term, None);
            true
        } else {
            false
        }
    }

    fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader = Some(self.cfg.id);
        self.elapsed = 0;
        self.heartbeat_elapsed = 0;
        let next = self.log.last_index() + 1;
        self.progress = self
            .cfg
            .voters
            .iter()
            .map(|&v| {
                (
                    v,
                    Progress {
                        matched: 0,
                        next,
                        probe: true,
                        probe_sent: false,
                        active: true,
                        stalls: 0,
                    },
                )
            })
            .collect();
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
        let index = self.log.last_index() + 1;
        self.log.push(Entry {
            term: self.term,
            index,
            kind: Kind::Command(command),
        });
        self.broadcast_append();
        Ok(index)
    }

    fn broadcast_append(&mut self) {
        for p in self.peers() {
            self.send_append(p);
        }
    }

    fn broadcast_heartbeat(&mut self) {
        let commit = self.log.commit;
        for p in self.peers() {
            let Some(pr) = self.progress.get_mut(&p) else {
                continue;
            };
            // A lost probe may go again.
            pr.probe_sent = false;
            let c = commit.min(pr.matched);
            self.send(p, self.term, Body::Heartbeat { commit: c });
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
            // Compacted away: the snapshot instead, one at a time.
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
        let mut m: Vec<Index> = self.progress.values().map(|p| p.matched).collect();
        m.sort_unstable_by(|a, b| b.cmp(a));
        let q = m[self.quorum() - 1];
        if q > self.log.commit && self.log.term(q) == Some(self.term) {
            self.log.commit = q;
            true
        } else {
            false
        }
    }

    /// A message from another member.
    pub fn step(&mut self, m: Message) {
        if m.to != self.cfg.id || !self.cfg.voters.contains(&m.from) {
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
                Body::Vote { .. } => {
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
                    && !self.in_lease()
                    && self.log.is_up_to_date(last_index, last_term);
                let term = if granted { m.term } else { self.term };
                self.send(m.from, term, Body::PreVoteResp { granted });
            }
            Body::Vote {
                last_index,
                last_term,
            } => {
                let granted = (self.vote.is_none() || self.vote == Some(m.from))
                    && self.leader.is_none()
                    && self.log.is_up_to_date(last_index, last_term);
                if granted {
                    self.vote = Some(m.from);
                    self.reset_timeout();
                }
                self.send(m.from, self.term, Body::VoteResp { granted });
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
            Body::Heartbeat { commit } => {
                self.hear_leader(m.from);
                let c = commit.min(self.log.last_index());
                if c > self.log.commit {
                    self.log.commit = c;
                }
                let last = self.log.last_index();
                self.send(m.from, self.term, Body::HeartbeatResp { last });
            }
            Body::AppendResp {
                index,
                refused,
                hint,
            } => self.handle_append_resp(m.from, index, refused, hint),
            Body::HeartbeatResp { last } => self.handle_heartbeat_resp(m.from, last),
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
            }
            pr.next = pr.next.max(index + 1);
            if pr.probe {
                pr.probe = false;
                pr.probe_sent = false;
            }
            if self.maybe_commit() {
                // Followers learn the commit now, not at the next round.
                self.broadcast_append_or_commit();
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
                let c = commit.min(pr.matched);
                self.send(p, self.term, Body::Heartbeat { commit: c });
            }
        }
    }

    fn handle_heartbeat_resp(&mut self, from: NodeId, _last: Index) {
        if self.role != Role::Leader {
            return;
        }
        let leader_last = self.log.last_index();
        let Some(pr) = self.progress.get_mut(&from) else {
            return;
        };
        pr.active = true;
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

    /// Whether there is anything for the caller to do.
    pub fn has_ready(&self) -> bool {
        self.installing.is_some()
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
        let hs = self.hard_state();
        let hard_state = (hs != self.saved).then_some(hs);
        self.saved = hs;
        Ready {
            snapshot: self.installing.take(),
            hard_state,
            entries: self.log.take_unstable(),
            messages: std::mem::take(&mut self.msgs),
            committed: self.log.take_committed(),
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
                    self.broadcast_append_or_commit();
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

    fn msg(from: NodeId, to: NodeId, term: Term, body: Body) -> Message {
        Message {
            from,
            to,
            term,
            body,
        }
    }

    /// A leader does not commit an older term's entry by counting the
    /// members holding it — only through one of its own term after it
    /// (Raft §5.4.2, Figure 8).
    #[test]
    fn an_older_terms_entry_is_not_committed_by_counting() {
        let mut r = member(1, 3, &[1, 2]);
        while r.role() != Role::Candidate {
            r.tick();
        }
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
        f.step(msg(1, 2, 3, Body::Heartbeat { commit: 2 }));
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
}
