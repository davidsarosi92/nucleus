// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Many groups on one node (PLAN.md §M19 R5): multi-raft.
//!
//! A node holds a member of each of its ranges' groups.  What is costly
//! per group is shared per node:
//!
//! - **One write and one sync a round** for every group's hard state and
//!   entries — the node's [`LogStore`] (TiKV's batch system).
//! - **One packet a destination a round**: the messages of every group
//!   bound for the same node travel together, so a tick's heartbeats of
//!   a thousand groups between two nodes are one packet (CockroachDB's
//!   coalesced heartbeats, generalized to every message of a round).
//!   Each node sends every peer node a packet every tick, empty if need
//!   be: the peers hear it is alive.
//! - **Quiescence**: a leader whose group is idle ([`Raft::is_idle`])
//!   stops ticking it and tells its followers, which stop too if their
//!   log is the leader's ([`Raft::quiesce`]) — no heartbeats at all for
//!   the group until something happens (CockroachDB's quiescence, TiKV's
//!   hibernate regions).  Any message for the group, a proposal or a read
//!   wakes it; quiesced followers whose leader's node is not heard for an
//!   election timeout wake, so a leader's death is noticed.
//! - **Work only where there is some**: a round looks only at the groups
//!   touched since the last (a message, a tick, a proposal), a tick only
//!   at the groups awake; a quiesced group's lease clock is caught up when
//!   it wakes ([`Raft::quiet_ticks`]) — CockroachDB's scheduler of ranges
//!   with work, in miniature.

use std::collections::{BTreeMap, BTreeSet};

use crate::{HardState, Index, LogStore, Message, NodeId, Raft, Ready, Role, Term};

/// A group: one range's.
pub type GroupId = u64;

/// A leader's notice that its group is idle at `commit`, in `term`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quiesce {
    #[allow(missing_docs)]
    pub group: GroupId,
    #[allow(missing_docs)]
    pub term: Term,
    #[allow(missing_docs)]
    pub commit: Index,
}

/// What one node sends another in a round: every group's messages, and
/// notices of groups quiesced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// The sending node.
    pub from: NodeId,
    /// The node it is for.
    pub to: NodeId,
    /// Messages, each with its group.
    pub msgs: Vec<(GroupId, Message)>,
    /// Groups the sender leads that went quiet.
    pub quiet: Vec<Quiesce>,
}

/// A round's work: each group's [`Ready`] — persisted and advanced
/// already, its messages taken into the packets — for the caller to
/// install and apply, and the packets to send.
#[derive(Debug, Default)]
pub struct Round {
    /// The groups that had something, with what (messages taken).
    pub groups: Vec<(GroupId, Ready)>,
    /// One packet a destination.
    pub packets: Vec<Packet>,
}

#[derive(Debug)]
struct Group {
    raft: Raft,
    /// Not ticked: idle (a leader) or told so by its leader.
    quiet: bool,
    /// The node's ticks when it quiesced.
    quiet_since: u64,
}

/// The most a node's patience is, in election timeouts
/// ([`MultiNode::patience`]): a node slow lately that dies is taken for
/// gone within this many.
pub const PATIENCE_MAX: u64 = 30;

/// Election timeouts after which the gap a node was heard with counts
/// half ([`MultiNode::patience`]).
pub const PATIENCE_HALF_LIFE: u64 = 50;

/// A node's groups.
#[derive(Debug)]
pub struct MultiNode {
    id: NodeId,
    groups: BTreeMap<GroupId, Group>,
    store: LogStore,
    /// Ticks of this node's clock.
    ticks: u64,
    /// When each node was last heard, in this node's ticks.
    heard: BTreeMap<NodeId, u64>,
    /// The longest gap each node was heard with lately, in this node's
    /// ticks, and when it was seen ([`MultiNode::patience`]).
    gaps: BTreeMap<NodeId, (u64, u64)>,
    /// Nodes silent for an election timeout (their quiesced groups woken).
    silent: BTreeSet<NodeId>,
    /// Nodes whose address refused a connection since last heard
    /// ([`MultiNode::refused`]): the gap until they are heard again is an
    /// outage, not a measure of their speed.
    refused: BTreeSet<NodeId>,
    election_ticks: u32,
    /// Idle groups quiesce.
    quiescence: bool,
    /// The groups not quiesced: ticked.
    awake: BTreeSet<GroupId>,
    /// The groups touched since the last round: looked at by the next.
    touched: BTreeSet<GroupId>,
    /// Notices to send.
    notices: Vec<(NodeId, Quiesce)>,
    /// A packet to every peer node due (a tick passed).
    ping: bool,
    /// The nodes its groups have members on (grown as memberships are
    /// seen; one removed everywhere still gets its empty packet).
    peers: BTreeSet<NodeId>,
}

impl MultiNode {
    /// Node `id`, persisting through `store`; quiesced followers wake
    /// once their leader's node was silent for `election_ticks`.
    pub fn new(id: NodeId, store: LogStore, election_ticks: u32, quiescence: bool) -> Self {
        Self {
            id,
            groups: BTreeMap::new(),
            store,
            ticks: 0,
            heard: BTreeMap::new(),
            gaps: BTreeMap::new(),
            silent: BTreeSet::new(),
            refused: BTreeSet::new(),
            election_ticks,
            quiescence,
            awake: BTreeSet::new(),
            touched: BTreeSet::new(),
            notices: Vec::new(),
            ping: false,
            peers: BTreeSet::new(),
        }
    }

    /// The node.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The ticks to wait on node `n` before taking it for gone: twice the
    /// longest gap it was heard with lately (a node pings its peers every
    /// tick), at most [`PATIENCE_MAX`] election timeouts; the gap halves
    /// every [`PATIENCE_HALF_LIFE`] election timeouts it is not seen
    /// again (gh #51).  Measured in this node's ticks, which a pause of
    /// its own does not move (a stall ticks once): a node heard late
    /// because this one stalled is not judged slow.
    pub fn patience(&self, n: NodeId) -> u32 {
        let e = u64::from(self.election_ticks);
        let gap = self.gap(n);
        u32::try_from((2 * gap).min(PATIENCE_MAX * e)).unwrap_or(u32::MAX)
    }

    /// Node `n`'s address refused a connection: no process listens there
    /// — killed, stopped, or starting again (gh #49).  Its patience goes
    /// back to the election timeout: a leader there is gone, and its
    /// followers stand after one election timeout, not after the gaps it
    /// was once heard with (up to [`PATIENCE_MAX`] of them: 3–6 s pauses
    /// when a node slow lately was killed or lost).  And the time until
    /// it is heard again is its outage: not counted as a gap, else a node
    /// down 2 s and back is waited on 3 s at every later election.  (Its
    /// lease, if it led, ended with its process; a node merely slow or
    /// paused still accepts connections, and keeps its patience.)
    pub fn refused(&mut self, n: NodeId) {
        if n != self.id {
            self.gaps.remove(&n);
            self.refused.insert(n);
        }
    }

    /// The longest gap node `n` was heard with lately, halved for every
    /// half-life since.
    fn gap(&self, n: NodeId) -> u64 {
        let Some(&(gap, at)) = self.gaps.get(&n) else {
            return 0;
        };
        let half_life = (PATIENCE_HALF_LIFE * u64::from(self.election_ticks)).max(1);
        let halvings = (self.ticks - at) / half_life;
        gap.checked_shr(u32::try_from(halvings).unwrap_or(u32::MAX))
            .unwrap_or(0)
    }

    /// A group's patience: its leader's node's, if a follower; the
    /// slowest of its voters', if the leader.
    fn patience_of(&self, r: &Raft) -> u32 {
        match r.role() {
            Role::Leader => {
                let m = r.membership();
                m.members()
                    .into_iter()
                    .filter(|&v| v != self.id && m.votes(v))
                    .map(|v| self.patience(v))
                    .max()
                    .unwrap_or(0)
            }
            _ => r.leader().map_or(0, |l| self.patience(l)),
        }
    }

    /// Its store.
    pub fn store(&mut self) -> &mut LogStore {
        &mut self.store
    }

    /// Idle groups quiesce (or not, from now: every group woken).
    pub fn set_quiescence(&mut self, on: bool) {
        self.quiescence = on;
        if !on {
            let quiet: Vec<GroupId> = self.awake_not();
            for g in quiet {
                self.wake(g);
            }
        }
    }

    fn awake_not(&self) -> Vec<GroupId> {
        self.groups
            .iter()
            .filter(|(_, g)| g.quiet)
            .map(|(&g, _)| g)
            .collect()
    }

    /// Group `g` woken, if quiesced (its lease clock caught up), and
    /// looked at by the next round.
    fn wake(&mut self, g: GroupId) {
        let Some(grp) = self.groups.get_mut(&g) else {
            return;
        };
        if grp.quiet {
            grp.quiet = false;
            grp.raft.quiet_ticks(self.ticks - grp.quiet_since);
            self.awake.insert(g);
        }
        self.touched.insert(g);
    }

    /// Group `g` quiesced now.
    fn quiet(&mut self, g: GroupId) {
        if let Some(grp) = self.groups.get_mut(&g) {
            grp.quiet = true;
            grp.quiet_since = self.ticks;
            self.awake.remove(&g);
        }
    }

    /// Group `g`'s state machine snapshotted (by [`Raft::snapshot`]):
    /// persisted, then the member's log compacted (the group stays as
    /// quiet as it was).
    pub fn compact(&mut self, g: GroupId, snapshot: crate::Snapshot) -> std::io::Result<()> {
        self.store.save(g, Some(&snapshot), None, &[]);
        self.store.sync()?;
        if let Some(grp) = self.groups.get_mut(&g) {
            grp.raft.compact(snapshot);
        }
        Ok(())
    }

    /// Group `g`'s member added (or replaced).
    pub fn add(&mut self, g: GroupId, raft: Raft) {
        self.groups.insert(
            g,
            Group {
                raft,
                quiet: false,
                quiet_since: 0,
            },
        );
        self.awake.insert(g);
        self.touched.insert(g);
        self.see_members(g);
    }

    /// Group `g`'s member started from `snapshot` (a range split off,
    /// PLAN.md §M19 R5b), as `hard` says: persisted with the next sync,
    /// before anything it sends.
    pub fn init(
        &mut self,
        g: GroupId,
        raft: Raft,
        snapshot: &crate::Snapshot,
        hard: crate::HardState,
    ) {
        self.store.save(g, Some(snapshot), Some(hard), &[]);
        self.add(g, raft);
    }

    /// Whether a member of group `g` is here.
    pub fn has(&self, g: GroupId) -> bool {
        self.groups.contains_key(&g)
    }

    /// Whether group `g` was removed here for good.
    pub fn is_tombstoned(&self, g: GroupId) -> bool {
        self.store.is_tombstoned(g)
    }

    /// Group `g`'s member dropped, not refused from now on: its node no
    /// longer a member (collected, PLAN.md §M20), perhaps one again later.
    pub fn forget(&mut self, g: GroupId) {
        if let Some(r) = self.remove(g) {
            self.store.forget(g, r.hard_state());
        }
    }

    /// The term and vote group `g`'s member here was forgotten with, if it
    /// was: one made again starts from them.
    pub fn forgotten(&self, g: GroupId) -> Option<HardState> {
        self.store.forgotten(g)
    }

    /// Group `g`'s member removed for good (its range merged away): its
    /// state dropped, its id refused from now on (persisted with the next
    /// sync).
    pub fn destroy(&mut self, g: GroupId) {
        self.remove(g);
        self.store.tombstone(g);
    }

    /// Group `g`'s member taken away.
    pub fn remove(&mut self, g: GroupId) -> Option<Raft> {
        self.awake.remove(&g);
        self.touched.remove(&g);
        self.groups.remove(&g).map(|g| g.raft)
    }

    /// Group `g`'s member, as it is (a quiesced one's lease clock is
    /// behind until it wakes: ask through [`raft_mut`](Self::raft_mut)).
    pub fn raft(&self, g: GroupId) -> Option<&Raft> {
        self.groups.get(&g).map(|g| &g.raft)
    }

    /// Group `g`'s member, to propose or read through: the group wakes.
    pub fn raft_mut(&mut self, g: GroupId) -> Option<&mut Raft> {
        self.wake(g);
        self.groups.get_mut(&g).map(|g| &mut g.raft)
    }

    /// Every group's member.
    pub fn rafts(&self) -> impl Iterator<Item = (GroupId, &Raft)> {
        self.groups.iter().map(|(&g, grp)| (g, &grp.raft))
    }

    /// Whether group `g` is quiesced here.
    pub fn is_quiet(&self, g: GroupId) -> bool {
        self.groups.get(&g).is_some_and(|g| g.quiet)
    }

    /// The groups quiesced here.
    pub fn quiet_groups(&self) -> usize {
        self.groups.len() - self.awake.len()
    }

    /// Group `g`'s members among the peers.
    fn see_members(&mut self, g: GroupId) {
        if let Some(grp) = self.groups.get(&g) {
            let id = self.id;
            self.peers.extend(
                grp.raft
                    .membership()
                    .members()
                    .into_iter()
                    .filter(|&p| p != id),
            );
        }
    }

    /// `n` ticks of real time that passed uncounted — the node paused
    /// (`SIGSTOP`, a virtual machine's pause, a stall) and ticked once on
    /// waking, not a burst: every group's lease clock moved by them, its
    /// timers not ([`Raft::quiet_ticks`]).  A lease measured in ticks
    /// would outlive the time that passed otherwise, and a leader deposed
    /// meanwhile serve a read from what it held (gh #47).
    pub fn lease_ticks(&mut self, n: u64) {
        for grp in self.groups.values_mut() {
            grp.raft.quiet_ticks(n);
        }
    }

    /// One tick of the node's clock: every group awake ticked, or, if it
    /// leads and is idle, quiesced (its followers told); the quiesced
    /// followers of a node newly silent for an election timeout woken.
    pub fn tick(&mut self) {
        self.ticks += 1;
        self.ping = true;
        let awake: Vec<GroupId> = self.awake.iter().copied().collect();
        for g in awake {
            let r = &mut self.groups.get_mut(&g).expect("awake: held").raft;
            // Quiesced only while a majority of its voters' nodes are heard
            // (itself among them): a leader that hears too few would
            // quiesce again at once, never ticked to see it lost its
            // quorum (gh #41).
            let heard_by_most = || {
                let m = r.membership();
                let (mut voters, mut heard) = (0, 0);
                for v in m.members() {
                    if m.votes(v) {
                        voters += 1;
                        heard += usize::from(!self.silent.contains(&v));
                    }
                }
                2 * heard > voters
            };
            if self.quiescence && r.is_idle() && heard_by_most() {
                let q = Quiesce {
                    group: g,
                    term: r.term(),
                    commit: r.log().commit_index(),
                };
                for p in r.membership().members() {
                    if p != self.id {
                        self.notices.push((p, q));
                    }
                }
                // This tick counted on waking.
                self.quiet(g);
                if let Some(grp) = self.groups.get_mut(&g) {
                    grp.quiet_since -= 1;
                }
                continue;
            }
            let p = self.patience_of(&self.groups[&g].raft);
            let r = &mut self.groups.get_mut(&g).expect("awake: held").raft;
            r.set_patience(p);
            r.tick();
            self.touched.insert(g);
        }
        let e = u64::from(self.election_ticks);
        let newly: Vec<NodeId> = self
            .heard
            .iter()
            .filter(|&(n, &at)| self.ticks - at >= e && !self.silent.contains(n))
            .map(|(&n, _)| n)
            .collect();
        for n in newly {
            self.silent.insert(n);
            let woken: Vec<GroupId> = self
                .groups
                .iter()
                .filter(|(_, g)| {
                    g.quiet
                        && if g.raft.role() == Role::Leader {
                            // A leader quiesced with a voter's node silent:
                            // woken to look (CheckQuorum) — a leader cut
                            // off from what comes in hears no one, and its
                            // quiesced groups, never ticked, kept it
                            // leading them while every call to them failed
                            // (gh #41).  Heard by a majority, it quiesces
                            // again.
                            g.raft.membership().votes(n)
                        } else {
                            g.raft.leader() == Some(n)
                        }
                })
                .map(|(&g, _)| g)
                .collect();
            for g in woken {
                self.wake(g);
            }
        }
    }

    /// A packet from another node: each message to its group (waking it;
    /// a group not here drops it), then the notices of groups quiesced.
    pub fn step(&mut self, p: Packet) {
        if p.to != self.id {
            return;
        }
        let refused = self.refused.remove(&p.from);
        if let Some(at) = self.heard.insert(p.from, self.ticks)
            && !refused
        {
            let gap = self.ticks - at;
            if gap > self.gap(p.from) {
                self.gaps.insert(p.from, (gap, self.ticks));
            }
        }
        self.silent.remove(&p.from);
        for (g, m) in p.msgs {
            if self.groups.contains_key(&g) {
                self.wake(g);
                let patience = self.patience_of(&self.groups[&g].raft);
                let r = &mut self.groups.get_mut(&g).expect("held").raft;
                r.set_patience(patience);
                r.step(m);
            }
        }
        for q in p.quiet {
            if let Some(grp) = self.groups.get_mut(&q.group)
                && grp.raft.quiesce(p.from, q.term, q.commit)
            {
                // (Its commit may have moved: handed out next round.)
                self.touched.insert(q.group);
                self.quiet(q.group);
            }
        }
    }

    /// Whether a round has anything to do.
    pub fn has_ready(&self) -> bool {
        self.ping
            || !self.notices.is_empty()
            || self
                .touched
                .iter()
                .any(|g| self.groups.get(g).is_some_and(|g| g.raft.has_ready()))
    }

    /// A round: the ready of every group touched since the last, persisted
    /// with one sync, each member advanced, the messages packed by
    /// destination (every peer node gets one a tick).  A failed write or
    /// sync: nothing of the round may be taken as durable — no message is
    /// sent; the node must stop.
    pub fn round(&mut self) -> std::io::Result<Round> {
        let mut groups = Vec::new();
        for g in std::mem::take(&mut self.touched) {
            let Some(grp) = self.groups.get_mut(&g) else {
                continue;
            };
            if grp.raft.has_ready() {
                let rd = grp.raft.ready();
                self.store
                    .save(g, rd.snapshot.as_ref(), rd.hard_state, &rd.entries);
                groups.push((g, rd));
            }
        }
        if groups.iter().any(|(_, rd)| rd.must_sync) {
            self.store.sync()?;
        }
        let mut out: BTreeMap<NodeId, Packet> = BTreeMap::new();
        let from = self.id;
        let packet = |to: NodeId| Packet {
            from,
            to,
            msgs: Vec::new(),
            quiet: Vec::new(),
        };
        for (g, rd) in &mut groups {
            self.groups
                .get_mut(g)
                .expect("a group of the round")
                .raft
                .advance(rd);
            // Advancing may leave more to do (a leader's commit).
            self.touched.insert(*g);
            let id = self.id;
            let members = self.groups[g].raft.membership().members();
            self.peers.extend(members.into_iter().filter(|&p| p != id));
            for m in rd.messages.drain(..) {
                out.entry(m.to)
                    .or_insert_with(|| packet(m.to))
                    .msgs
                    .push((*g, m));
            }
        }
        for (to, q) in self.notices.drain(..) {
            out.entry(to).or_insert_with(|| packet(to)).quiet.push(q);
        }
        if std::mem::take(&mut self.ping) {
            for &p in &self.peers {
                out.entry(p).or_insert_with(|| packet(p));
            }
        }
        Ok(Round {
            groups,
            packets: out.into_values().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use nucleus_platform::sim::SimFs;

    use super::*;
    use crate::{Config, Log};

    /// Three nodes on a disk whose syncs stall: each stops, in turn, for
    /// four election timeouts (its loop held by a sync — no tick, no
    /// packet).  The first stalls cost elections; once each node was
    /// heard so far apart, waited on that long (gh #51): no more.
    /// Without, every stall of a leader's node elected another.
    #[test]
    fn nodes_heard_with_long_gaps_are_waited_on() {
        let ids = [1, 2, 3];
        let mut nodes: Vec<MultiNode> = ids
            .iter()
            .map(|&id| {
                let fs = SimFs::new(id);
                let store =
                    LogStore::open(Arc::new(fs), Path::new("/raft"), 1 << 20).expect("opens");
                let mut cfg = Config::new(id, &ids);
                cfg.check_quorum = true;
                let e = cfg.election_ticks;
                let mut m = MultiNode::new(id, store, e, false);
                m.add(
                    1,
                    Raft::new(
                        cfg,
                        HardState::default(),
                        Log::restore((0, 0), Vec::new(), 0, 0),
                        None,
                    ),
                );
                m
            })
            .collect();
        let e = u64::from(Config::new(1, &ids).election_ticks);
        let mut queued: Vec<Packet> = Vec::new();
        let terms = |nodes: &[MultiNode]| {
            nodes
                .iter()
                .map(|m| m.raft(1).expect("held").term())
                .max()
                .expect("nodes")
        };
        let mut term_at_half = 0;
        let period = 12 * e;
        let rounds = 20;
        for t in 0..rounds * period {
            if t == rounds / 2 * period {
                term_at_half = terms(&nodes);
            }
            // Node i stalls for 4 election timeouts in each period, the
            // three apart.
            let stalled = |i: usize| {
                let at = (t % period) as i64 - (i as i64) * 4 * e as i64;
                (0..(4 * e) as i64).contains(&at)
            };
            for (i, m) in nodes.iter_mut().enumerate() {
                if stalled(i) {
                    continue;
                }
                let mine: Vec<Packet> = queued.extract_if(.., |p| p.to == ids[i]).collect();
                for p in mine {
                    m.step(p);
                }
                m.tick();
                if m.has_ready() {
                    let round = m.round().expect("round");
                    queued.extend(round.packets);
                }
            }
        }
        let leaders = nodes
            .iter()
            .filter(|m| m.raft(1).expect("held").role() == Role::Leader)
            .count();
        assert!(term_at_half > 0, "a leader elected at all");
        assert_eq!(
            terms(&nodes),
            term_at_half,
            "elections in the second half (a leader's stalls learned by then)"
        );
        assert!(leaders <= 1);
    }

    /// Three nodes with check-quorum, one group, none stalled.
    fn three() -> Vec<MultiNode> {
        let ids = [1, 2, 3];
        ids.iter()
            .map(|&id| {
                let fs = SimFs::new(id);
                let store =
                    LogStore::open(Arc::new(fs), Path::new("/raft"), 1 << 20).expect("opens");
                let mut cfg = Config::new(id, &ids);
                cfg.check_quorum = true;
                let e = cfg.election_ticks;
                let mut m = MultiNode::new(id, store, e, false);
                m.add(
                    1,
                    Raft::new(
                        cfg,
                        HardState::default(),
                        Log::restore((0, 0), Vec::new(), 0, 0),
                        None,
                    ),
                );
                m
            })
            .collect()
    }

    /// Ticks the nodes not `down` once, their packets delivered (none to
    /// or from `down`).
    fn tick_all(nodes: &mut [MultiNode], queued: &mut Vec<Packet>, down: Option<NodeId>) {
        for m in nodes.iter_mut() {
            if Some(m.id()) == down {
                continue;
            }
            let id = m.id();
            let mine: Vec<Packet> = queued.extract_if(.., |p| p.to == id).collect();
            for p in mine {
                if Some(p.from) != down {
                    m.step(p);
                }
            }
            m.tick();
            if m.has_ready() {
                let round = m.round().expect("round");
                queued.extend(round.packets.into_iter().filter(|p| Some(p.to) != down));
            }
        }
    }

    fn leader(nodes: &[MultiNode], but: Option<NodeId>) -> Option<NodeId> {
        nodes
            .iter()
            .filter(|m| Some(m.id()) != but)
            .find(|m| m.raft(1).expect("held").role() == Role::Leader)
            .map(MultiNode::id)
    }

    /// The ticks until the others elect a leader once the leader's node,
    /// heard with long gaps lately (its patience at the most), is killed
    /// — its address refusing connections or not (gh #49).
    fn ticks_to_elect_after_a_kill(refused: bool) -> u64 {
        let mut nodes = three();
        let mut queued = Vec::new();
        let e = u64::from(nodes[0].election_ticks);
        for _ in 0..20 * e {
            tick_all(&mut nodes, &mut queued, None);
        }
        let old = leader(&nodes, None).expect("a leader");
        for m in nodes.iter_mut().filter(|m| m.id() != old) {
            let at = m.ticks;
            m.gaps.insert(old, (PATIENCE_MAX * e, at));
            assert_eq!(u64::from(m.patience(old)), PATIENCE_MAX * e);
        }
        queued.clear();
        for t in 1..=100 * e {
            if refused {
                for m in nodes.iter_mut().filter(|m| m.id() != old) {
                    m.refused(old);
                }
            }
            tick_all(&mut nodes, &mut queued, Some(old));
            if leader(&nodes, Some(old)).is_some() {
                return t;
            }
        }
        u64::MAX
    }

    /// A killed node's address refuses connections: its followers stand
    /// after an election timeout or so, not after the gaps it was once
    /// heard with (3 s and more on slow CI runners, gh #49).
    #[test]
    fn a_node_whose_address_refuses_is_not_waited_on() {
        let e = u64::from(Config::new(1, &[1, 2, 3]).election_ticks);
        let waited = ticks_to_elect_after_a_kill(false);
        let refused = ticks_to_elect_after_a_kill(true);
        assert!(
            waited >= PATIENCE_MAX * e,
            "waited on its patience: {waited} ticks"
        );
        assert!(refused <= 4 * e, "a new leader in {refused} ticks");
    }

    /// The time until a node refused is heard again is its outage, not a
    /// gap its speed is judged by.
    #[test]
    fn an_outage_is_not_a_gap() {
        let mut nodes = three();
        let mut queued = Vec::new();
        let e = u64::from(nodes[0].election_ticks);
        for _ in 0..20 * e {
            tick_all(&mut nodes, &mut queued, None);
        }
        // Node 3 down for 20 election timeouts, then back.
        for _ in 0..20 * e {
            tick_all(&mut nodes, &mut queued, Some(3));
        }
        let mut counted = nodes.remove(0);
        let mut told = nodes.remove(0);
        told.refused(3);
        let back = |m: &mut MultiNode| {
            m.step(Packet {
                from: 3,
                to: m.id(),
                msgs: Vec::new(),
                quiet: Vec::new(),
            });
            m.patience(3)
        };
        assert!(
            u64::from(back(&mut counted)) >= 20 * e,
            "a gap counted without the refusal"
        );
        assert!(
            u64::from(back(&mut told)) < 2 * e,
            "the outage not counted: {}",
            told.patience(3)
        );
    }
}
