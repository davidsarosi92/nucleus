// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Raft under the deterministic simulator (PLAN.md §M19 R1–R5): a calm
//! group, CheckQuorum and pre-vote at work, quiescence, voters replaced,
//! and runs of faults from many seeds, with one group or many on every
//! node and ranges split and merged through the driver (§M20 C2) — every
//! one checked after every event, required to converge once healed, and
//! its clients' history required to be linearizable.  `NUCLEUS_SIM_CASES` sets how many seeds, `NUCLEUS_SEED`
//! runs one.

use nucleus_platform::{Rng, SplitMix64};
use nucleus_raft::driver::{NodeState, Request, Rule};
use nucleus_raft::node::Shape;
use nucleus_raft::sim::{Cluster, Faults, SIM_MAX_OFFSET, TICK};
use nucleus_raft::time::Source;
use nucleus_raft::{Config, Role};
use nucleus_range::{LoadRules, Sizes};

/// Group 1's leader of the highest term.
fn leader(c: &Cluster) -> Option<u64> {
    // Among the nodes that still have the group: a replaced one lets it go.
    c.nodes
        .values()
        .filter_map(|n| n.node.raft(1))
        .filter(|r| r.role() == Role::Leader)
        .max_by_key(|r| r.term())
        .map(|r| r.id())
}

#[test]
fn a_calm_group_elects_and_commits() {
    let mut c = Cluster::new(1, 3, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(5_000);
    for _ in 0..100 {
        assert!(c.propose_to(2));
        c.run_until(c.now + 1_000);
    }
    c.settle(5_000);
    // 100 commands and the settle's own two, every node applied them
    // (the clients' range; the system range holds the driver's writes).
    let commands = |g: u64| {
        c.checks[&g]
            .committed()
            .iter()
            .filter(|e| matches!(e.kind, nucleus_raft::Kind::Command(_)))
            .count()
    };
    assert_eq!(commands(2), 102);
    for g in [1, 2] {
        for n in c.nodes.values() {
            assert_eq!(
                n.node.apps[&g].applied.len(),
                c.checks[&g].committed().len()
            );
        }
    }
}

/// A leader cut off from the rest steps down within an election timeout
/// (CheckQuorum), and the rest elect another.
#[test]
fn a_leader_cut_off_steps_down() {
    let mut c = Cluster::new(2, 3, Faults::CALM, |c| c);
    // (A quiesced leader does not tick: it is the next test's.)
    c.set_quiescence(false);
    c.settle(5_000);
    let old = leader(&c).expect("a leader");
    for &b in &[1, 2, 3] {
        if b != old {
            c.net.cut(old, b);
            c.net.cut(b, old);
        }
    }
    c.run_until(c.now + 25 * TICK);
    assert_ne!(
        c.nodes[&old].raft(1).role(),
        Role::Leader,
        "still leads without a majority"
    );
    let new = leader(&c).expect("the others elect one");
    assert_ne!(new, old);
}

/// Idle groups quiesce — no heartbeats, only each node's one packet a
/// tick to each other — and a quiesced group whose leader's node falls
/// silent wakes and elects another; a command wakes a group.
#[test]
fn idle_groups_quiesce_and_wake() {
    let mut c = Cluster::with_groups(5, 3, 50, Faults::CALM, |c| c);
    c.set_quiescence(true);
    c.settle(5_000);
    c.run_until(c.now + 30 * TICK);
    // (And the system range.)
    assert_eq!(c.quiet_groups(), 3 * 51, "every group quiet on every node");
    let (packets, messages) = (c.stats.packets, c.stats.messages);
    c.run_until(c.now + 100 * TICK);
    // A second: a packet a tick from each node to each other, nothing in
    // them (a clock up to 5 % fast: up to 105 ticks).
    let sent = c.stats.packets - packets;
    assert!(sent <= 6 * 106, "{sent} packets in 100 ticks");
    assert_eq!(c.stats.messages, messages, "a quiet group sends nothing");
    // A command wakes its group; it commits and quiesces again.
    assert!(c.propose_to(7) || c.propose_to(7));
    c.run_until(c.now + 30 * TICK);
    assert_eq!(c.quiet_groups(), 3 * 51);
    // Group 1's leader cut off: its followers hear its node no more, wake,
    // and elect another.
    let old = leader(&c).expect("a leader");
    let term = c.nodes[&old].raft(1).term();
    for &b in &[1, 2, 3] {
        if b != old {
            c.net.cut(old, b);
            c.net.cut(b, old);
        }
    }
    c.run_until(c.now + 60 * TICK);
    let new = leader(&c).expect("a leader elected");
    assert_ne!(new, old);
    assert!(c.nodes[&new].raft(1).term() > term);
}

/// A quiesced group's leader cut off from what comes in only — its
/// packets still reach the others, so its node is heard — steps down
/// (woken, a voter's node silent to it: CheckQuorum), and the others
/// elect another (gh #41: it led on while every call to it failed).
#[test]
fn a_quiesced_leader_cut_off_from_what_comes_in_steps_down() {
    let mut c = Cluster::with_groups(5, 3, 10, Faults::CALM, |c| c);
    c.set_quiescence(true);
    c.settle(5_000);
    c.run_until(c.now + 30 * TICK);
    assert_eq!(c.quiet_groups(), 3 * 11, "every group quiet on every node");
    let old = leader(&c).expect("a leader");
    let term = c.nodes[&old].raft(1).term();
    for &b in &[1, 2, 3] {
        if b != old {
            c.net.cut(b, old);
        }
    }
    c.run_until(c.now + 80 * TICK);
    assert_ne!(
        c.nodes[&old].raft(1).role(),
        Role::Leader,
        "still leads, hearing no one"
    );
    let new = leader(&c).expect("the others elect one");
    assert_ne!(new, old);
    assert!(c.nodes[&new].raft(1).term() > term);
}

/// A node cut off and back does not depose a working leader: with
/// pre-vote it never raised its term; without, it does.  (The leader
/// commits while the node is away: pre-vote alone, without CheckQuorum,
/// stops a node whose log is behind — one as up to date as the rest may
/// still win the round it asks in.)
#[test]
fn a_node_back_from_a_partition_does_not_depose_the_leader() {
    for pre_vote in [true, false] {
        let mut c = Cluster::new(3, 3, Faults::CALM, |mut c| {
            c.pre_vote = pre_vote;
            c.check_quorum = false;
            c
        });
        c.settle(5_000);
        let l = leader(&c).expect("a leader");
        let term = c.nodes[&l].raft(1).term();
        let lone = if l == 1 { 2 } else { 1 };
        for &b in &[1, 2, 3] {
            if b != lone {
                c.net.cut(lone, b);
                c.net.cut(b, lone);
            }
        }
        let mut taken = 0;
        for _ in 0..100 {
            taken += u32::from(c.propose());
            c.run_until(c.now + TICK);
        }
        assert!(taken > 50, "the leader kept taking commands");
        c.net.heal();
        c.run_until(c.now + 50 * TICK);
        if pre_vote {
            assert_eq!(leader(&c), Some(l), "deposed");
            assert_eq!(c.nodes[&l].raft(1).term(), term);
            assert_eq!(c.nodes[&lone].raft(1).term(), term, "its term rose");
        } else {
            assert!(
                c.nodes[&lone].raft(1).term() > term,
                "without pre-vote its term rises"
            );
        }
    }
}

/// Voters replaced one after another under a stream of commands — each
/// new node a learner first, then swapped in by a joint membership — until
/// none of the group's first three is left; no command lost.
#[test]
fn every_voter_replaced_in_turn() {
    let mut c = Cluster::new(4, 3, Faults::CALM, |c| c);
    // Calm: no disk faults either (nodes crashing faster than a dead one
    // is found dead leave it never found).
    c.set_io_errors(0);
    c.settle(5_000);
    let mut rounds = 0;
    while [1, 2, 3].iter().any(|id| !c.nodes[id].stopped) {
        rounds += 1;
        assert!(rounds < 30, "replacements stalled");
        let before = c.stats.replaced;
        for _ in 0..100 {
            if c.stats.replaced > before {
                break;
            }
            // (Begun only while a driver runs, idle: asked again until.)
            c.start_replacement();
            c.chaos(100, 0, 200);
        }
        assert!(c.stats.replaced > before, "a replacement stalled for 10 s");
    }
    c.settle(5_000);
    let live: Vec<u64> = c
        .nodes
        .iter()
        .filter(|(_, n)| !n.stopped)
        .map(|(&id, _)| id)
        .collect();
    assert_eq!(live.len(), 3);
    assert!(live.iter().all(|&id| id > 3));
    let l = leader(&c).expect("a leader");
    assert_eq!(c.nodes[&l].raft(1).membership().voters, live);
    for id in &live {
        assert_eq!(
            c.nodes[id].node.apps[&1].applied.len(),
            c.checks[&1].committed().len()
        );
    }
    assert!(
        c.commands().len() as u64 > 20 * rounds,
        "commands committed through the changes: {} in {rounds} rounds",
        c.commands().len()
    );
}

/// Placement by rules (§M20 C3): ranges up-replicated when the rule
/// asks for more voters and nodes join; then a rule requiring a region
/// moves every replica onto that region's nodes, spread over its zones;
/// then a node decommissioned has its replicas moved off and is recorded
/// gone.
#[test]
fn replicas_follow_the_rules() {
    let mut c = Cluster::with_groups(6, 3, 4, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(10_000);
    let east: Vec<u64> = ["a", "a", "b", "c"]
        .iter()
        .map(|z| c.join(&format!("region=east,zone={z}")))
        .collect();
    let west = c.join("region=west,zone=a");
    // (Heard by the driver first: a settle ends once it is idle.)
    c.run_until(c.now + 2_000_000);
    c.settle(30_000);
    // Placed already, but the nodes joining hold nothing: replicas move
    // onto them until the loads are even (§M23 B2) — as even as the
    // localities let them be: a move never makes a range less spread.
    let mut load: std::collections::BTreeMap<u64, usize> = (1..=6)
        .chain(east.iter().copied())
        .chain([west])
        .map(|n| (n, 0))
        .collect();
    for &g in c.groups() {
        let m = c.membership(g).unwrap();
        assert_eq!(m.voters.len(), 3, "g{g}: {m:?}");
        for v in m.voters {
            *load.entry(v).or_default() += 1;
        }
    }
    let (lo, hi) = (load.values().min(), load.values().max());
    assert!(
        *lo.unwrap() >= 1 && hi.unwrap() - lo.unwrap() <= 2,
        "{load:?}"
    );
    assert!(c.ask(Request::Rule(Rule::everywhere(5))));
    c.settle(20_000);
    for &g in c.groups() {
        assert_eq!(c.membership(g).unwrap().voters.len(), 5, "g{g}");
    }
    let mut rule = Rule::everywhere(3);
    rule.require = vec![b"region=east".to_vec()];
    assert!(c.ask(Request::Rule(rule)));
    c.settle(30_000);
    for &g in c.groups() {
        let m = c.membership(g).unwrap();
        assert_eq!(m.voters.len(), 3, "g{g}: {m:?}");
        assert!(m.voters.iter().all(|v| east.contains(v)), "g{g}: {m:?}");
        assert!(m.learners.is_empty());
        // Over the east's three zones: never both nodes of zone a.
        assert!(
            !(m.voters.contains(&east[0]) && m.voters.contains(&east[1])),
            "g{g}: {m:?}"
        );
    }
    assert!(
        !c.groups()
            .iter()
            .any(|&g| c.membership(g).unwrap().voters.contains(&west))
    );
    // A node of the east decommissioned: its replicas onto the other.
    let out = c.membership(c.groups()[0]).unwrap().voters[0];
    assert!(c.ask(Request::Decommission(out)));
    c.settle(30_000);
    for &g in c.groups() {
        let m = c.membership(g).unwrap();
        assert!(!m.voters.contains(&out), "g{g}: {m:?}");
        assert!(m.voters.iter().all(|v| east.contains(v)), "g{g}: {m:?}");
    }
    assert_eq!(c.node_state(out), Some(NodeState::Gone));
}

/// A node whose clock runs ahead of the others' by more than the bound,
/// in a cluster of hybrid clocks: the others refuse its frames (its
/// stamps would drag their clocks along), elect among themselves and
/// serve, their timestamps in order (PLAN.md §M21 T1).
#[test]
fn a_clock_beyond_the_bound_is_refused() {
    let source = Source::Hlc {
        max_offset: SIM_MAX_OFFSET,
    };
    let mut c = Cluster::with_source(7, 3, 1, Faults::CALM, Some(source), |c| c);
    c.settle(30_000);
    let ahead = 3;
    c.set_wall_offset(ahead, 2 * SIM_MAX_OFFSET as i64);
    c.kv_ops_per_second = 100;
    c.time_asks_per_second = 50;
    // Longer than a node waits before it stops for its clock (T5).
    c.chaos(5_000, 0, 50);
    assert!(c.stats.clock_refused > 0, "nothing refused");
    for &g in c.groups() {
        let l = c.leader(g).expect("a leader");
        assert_ne!(l, ahead, "g{g} led by the node ahead");
    }
    let (_, done) = c.kv_ops();
    assert!(done > 100, "{done} operations answered");
    let (answered, _) = c.time_asks();
    assert!(answered > 50, "{answered} requests for timestamps answered");
    c.check_timestamps().unwrap();
    // It found its clock off from both others and stopped (§M21 T5);
    // they did not.
    assert_eq!(c.stats.clock_stops, 1, "the node ahead stopped");
    assert!(c.nodes[&ahead].stopped);
}

/// Runs of faults from many seeds: each a group of 1, 3 or 5, a network
/// losing, duplicating and delaying messages as the seed says, links
/// cut, partitions, nodes paused and crashed, commands proposed and
/// timestamps asked all the while; then healed, and it must converge —
/// and every timestamp handed out be in real time's order (PLAN.md §M21
/// T1).
#[test]
fn raft_under_faults() {
    let cases: u64 = std::env::var("NUCLEUS_SIM_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let one: Option<u64> = std::env::var("NUCLEUS_SEED")
        .ok()
        .and_then(|v| v.parse().ok());
    let seeds: Vec<u64> = match one {
        Some(s) => vec![s],
        None => (0..cases).collect(),
    };
    let (mut commands, mut elections, mut crashes, mut faults) = (0, 0, 0, 0);
    let (mut snapshots, mut installs, mut rewrites, mut replaced) = (0, 0, 0, 0);
    let mut transfers = 0;
    let (mut ops, mut answered, mut lease_reads, mut index_reads) = (0, 0, 0, 0);
    let (mut splits, mut merges, mut moved, mut refused, mut subsumed) = (0, 0, 0, 0, 0);
    let mut collected = 0;
    let (mut stamps, mut oracle_seeds, mut clock_refused) = (0, 0, 0);
    let (mut worst, mut worst_seed) = (0, 0);
    for seed in seeds {
        let r = SplitMix64::new(seed);
        let n = [1, 3, 3, 5, 5][r.below(5) as usize];
        let max_delay = [2_000, 10_000, 30_000][r.below(3) as usize];
        let net = Faults {
            loss_ppm: [0, 10_000, 100_000, 200_000][r.below(4) as usize],
            duplicate_ppm: [0, 10_000, 50_000][r.below(3) as usize],
            delay: (200, max_delay),
            // Now and then a message a second late.
            long_delay_ppm: [0, 0, 1_000, 10_000][r.below(4) as usize],
            long_delay: 1_000_000,
        };
        let (pre_vote, check_quorum) =
            [(true, true), (true, false), (false, true), (false, false)][r.below(4) as usize];
        // Appends of one entry make a leader's match stop at each older
        // term's entry (where Figure 8's commit by counting would bite).
        let max_append = [1, 3, 64][r.below(3) as usize];
        // One group, or many on every node (multi-raft).
        let groups = [1, 1, 3, 10][r.below(4) as usize];
        let mut c = Cluster::with_groups(seed, n, groups, net, |c: Config| Config {
            pre_vote,
            check_quorum,
            max_append,
            ..c
        });
        let faults_per_second = [0, 2, 10, 30][r.below(4) as usize];
        // Voters replaced (as a learner first, then by a joint membership).
        c.replacements_per_second = [0, 0, 1, 3][r.below(4) as usize];
        let replacements = c.replacements_per_second;
        // Clients of the store all the while.
        c.kv_ops_per_second = 200;
        // Ranges split and merged (one at a time) under it all.
        c.range_changes_per_second = [0, 0, 2, 10][r.below(4) as usize];
        let changes = c.range_changes_per_second;
        // Timestamps asked through every node.
        c.time_asks_per_second = 50;
        // A seed in four, ranges sized of their own (§M23 B3): split past
        // 16 KiB or 20 requests a second, merged back when small and cold.
        let shaped = r.below(4) == 0;
        if shaped {
            c.set_shape(Shape {
                sizes: Sizes::split_past(16 << 10),
                load: LoadRules {
                    per_second: 20.0,
                    parts: 2,
                    hold: std::time::Duration::ZERO,
                },
                check_every: 2,
                hold: 100,
            });
        }
        let source = c.source;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.chaos(4_000, faults_per_second, 100);
            let took = c.settle(60_000);
            if let Err(e) = c.check_linearizable() {
                panic!("{e}");
            }
            if let Err(e) = c.check_stores() {
                panic!("{e}");
            }
            if let Err(e) = c.check_time_live(10_000) {
                panic!("{e}");
            }
            if let Err(e) = c.check_timestamps() {
                panic!("{e}");
            }
            // Every clock within the bound: none stops for it (§M21 T5),
            // through pauses and late frames.
            assert_eq!(c.stats.clock_stops, 0, "a node stopped for its clock");
            (took, c.commands().len(), c.stats, c.kv_ops())
        }));
        match result {
            Ok((took, n_commands, stats, (called, done))) => {
                ops += called;
                answered += done;
                lease_reads += stats.lease_reads;
                index_reads += stats.index_reads;
                if took > worst {
                    (worst, worst_seed) = (took, seed);
                }
                commands += n_commands;
                elections += stats.elections;
                crashes += stats.crashes;
                faults += stats.faults;
                snapshots += stats.snapshots;
                installs += stats.installs;
                rewrites += stats.rewrites;
                replaced += stats.replaced;
                transfers += stats.transfers;
                splits += stats.splits;
                merges += stats.merges;
                moved += stats.moved;
                refused += stats.snapshots_refused;
                subsumed += stats.subsumed;
                collected += stats.collected;
                stamps += stats.timestamps;
                clock_refused += stats.clock_refused;
                oracle_seeds += u64::from(source == Source::Oracle);
            }
            Err(e) => {
                eprintln!(
                    "seed {seed} failed (NUCLEUS_SEED={seed} to replay): {n} nodes, {groups} groups, {net:?}, pre-vote {pre_vote}, CheckQuorum {check_quorum}, {replacements} replacements, {changes} range changes a second, ranges sized of their own {shaped}, timestamps from {source:?}"
                );
                std::panic::resume_unwind(e);
            }
        }
    }
    eprintln!(
        "{commands} commands committed, {elections} elections, {faults} faults, {crashes} crashes, \
         {snapshots} snapshots, {installs} installed, {rewrites} log rewrites, {replaced} voters replaced, {transfers} leadership transfers begun; \
         {splits} splits, {merges} merges ({moved} commands moved, {refused} snapshots refused, {subsumed} members subsumed, {collected} collected); \
         {ops} client operations ({answered} answered, {index_reads} ReadIndex, {lease_reads} by lease), linearizable; \
         {stamps} requests for timestamps answered ({oracle_seeds} seeds from the oracle, {clock_refused} frames refused), in order; \
         the slowest to settle {} ms (seed {worst_seed})",
        worst / 1_000
    );
}

/// A node whose disk turns slow (§M23 B4): the driver hears it, moves
/// every leadership off it and puts no new replica there; well again, it
/// leads its share once more.
#[test]
fn a_slow_node_sheds_its_leaderships() {
    let mut c = Cluster::with_groups(11, 5, 8, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(10_000);
    let leads = |c: &Cluster, n: u64| {
        c.groups()
            .iter()
            .filter(|&&g| c.leader(g) == Some(n))
            .count()
    };
    // The node leading most (the driver's, likely).
    let slow = (1..=5).max_by_key(|&n| leads(&c, n)).unwrap();
    assert!(leads(&c, slow) > 0);
    let before: Vec<(u64, bool)> = c
        .groups()
        .iter()
        .map(|&g| (g, c.membership(g).unwrap().voters.contains(&slow)))
        .collect();
    c.set_sync(slow, 80_000);
    c.kv_ops_per_second = 200;
    c.chaos(10_000, 0, 0);
    c.settle(30_000);
    assert_eq!(leads(&c, slow), 0, "node {slow} still leads");
    // One replica more of every range: none of them on the slow node.
    assert!(c.ask(Request::Rule(Rule::everywhere(4))));
    c.settle(30_000);
    for &(g, held) in &before {
        let m = c.membership(g).unwrap();
        assert_eq!(m.voters.len(), 4, "g{g}: {m:?}");
        assert_eq!(m.voters.contains(&slow), held, "g{g}: {m:?}");
    }
    c.check_linearizable().unwrap();
    // Well again: it leads again (leaderships even out).
    c.set_sync(slow, 0);
    c.chaos(10_000, 0, 0);
    c.settle(30_000);
    assert!(leads(&c, slow) > 0, "node {slow} leads nothing");
    c.check_linearizable().unwrap();
    c.check_stores().unwrap();
}

/// What §M23 B6 measures in the simulator, printed for PLAN.md: how long
/// replicas and leaderships take to even out once nodes join, how even
/// they come out, and what a slow node costs the clients — with its
/// leaderships shed, and without.
#[test]
fn balance_and_slow_nodes_measured() {
    use std::collections::BTreeMap;
    // Three nodes and 24 ranges; two more join.
    let mut c = Cluster::with_groups(21, 3, 24, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(20_000);
    let ids: Vec<u64> = (1..=3)
        .chain([c.join("zone=x1"), c.join("zone=x2")])
        .collect();
    let spread = |c: &Cluster| {
        let mut r: BTreeMap<u64, usize> = ids.iter().map(|&n| (n, 0)).collect();
        let mut l = r.clone();
        let mut led = 0;
        for &g in c.groups() {
            // (No leader for a moment: a leadership changing hands.)
            let Some(m) = c.membership(g) else { continue };
            for v in m.voters {
                *r.entry(v).or_default() += 1;
            }
            *l.entry(c.leader(g).unwrap()).or_default() += 1;
            led += 1;
        }
        let range =
            |m: &BTreeMap<u64, usize>| (*m.values().min().unwrap(), *m.values().max().unwrap());
        (range(&r), range(&l), led == c.groups().len())
    };
    let joined = c.now;
    let mut evened = None;
    while c.now < joined + 120_000_000 {
        c.run_until(c.now + 100_000);
        let ((rlo, _), (llo, _), all) = spread(&c);
        // Even as the driver judges it — as even as the localities let
        // a range's replicas be (a move never makes a range less spread).
        if all && rlo > 0 && llo > 0 && c.driver_idle() {
            evened = Some(c.now - joined);
            break;
        }
    }
    let ((rlo, rhi), (llo, lhi), _) = spread(&c);
    let evened = evened.expect("replicas and leaderships even within 120 s");
    // (The seed's localities: nodes 2 and 3 share a region, so no range
    // holds both — 25 replicas between them at most, 50 on the other
    // three: 12–17 is as even as it gets.)
    eprintln!(
        "B6: 2 nodes joining 3 (24 ranges, 3 voters each): even in {} ms — \
         {rlo}–{rhi} replicas a node, {llo}–{lhi} leaderships",
        evened / 1_000
    );
    c.settle(30_000);
    c.check_stores().unwrap();

    // Five nodes, 8 ranges, clients at 200 operations a second.
    let mut c = Cluster::with_groups(22, 5, 8, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(10_000);
    c.kv_ops_per_second = 200;
    let leads = |c: &Cluster, n: u64| {
        c.groups()
            .iter()
            .filter(|&&g| c.leader(g) == Some(n))
            .count()
    };
    let phase = |c: &mut Cluster, millis: u64| {
        let before = c.latencies().len();
        c.chaos(millis, 0, 0);
        let mut l = c.latencies()[before..].to_vec();
        l.sort_unstable();
        (l[l.len() / 2] / 1_000, l[l.len() * 99 / 100] / 1_000)
    };
    let healthy = phase(&mut c, 10_000);
    let slow = (1..=5).max_by_key(|&n| leads(&c, n)).unwrap();
    let led = leads(&c, slow);
    // Its disk 80 ms a sync; nothing judged slow.
    c.set_slow_sync(0);
    c.set_sync(slow, 80_000);
    let kept = phase(&mut c, 10_000);
    // Judged: its leaderships shed.
    c.set_slow_sync(30_000);
    let judged = c.now;
    while leads(&c, slow) > 0 && c.now < judged + 30_000_000 {
        c.chaos(100, 0, 0);
    }
    assert_eq!(leads(&c, slow), 0, "node {slow} still leads");
    let shed_in = (c.now - judged) / 1_000;
    let shed = phase(&mut c, 10_000);
    eprintln!(
        "B6: a node leading {led} of 8 ranges syncing in 80 ms — operations' \
         p50/p99: healthy {}/{} ms, slow and leading {}/{} ms, its leaderships \
         shed in {shed_in} ms, then {}/{} ms",
        healthy.0, healthy.1, kept.0, kept.1, shed.0, shed.1
    );
    assert!(
        shed.1 < kept.1,
        "shedding did not help: {kept:?} → {shed:?}"
    );
    c.check_linearizable().unwrap();
}

/// Ranges split of their own (§M23 B3): past a size, then while hot —
/// the clients' operations linearizable, the stores agreeing; then,
/// with a size far past theirs and no load, merged back.
#[test]
fn ranges_split_and_merge_of_their_own() {
    let mut c = Cluster::with_groups(7, 3, 1, Faults::CALM, |c| c);
    c.set_io_errors(0);
    c.settle(10_000);
    let shape = |split: u64, per_second: f64| Shape {
        sizes: Sizes::split_past(split),
        load: LoadRules {
            per_second,
            parts: 2,
            hold: std::time::Duration::ZERO,
        },
        check_every: 2,
        hold: 0,
    };
    // By size alone: 3,000 keys over ranges of 16 KiB.
    c.set_shape(shape(16 << 10, 0.0));
    c.set_keys(3_000);
    c.kv_ops_per_second = 1_000;
    c.chaos(30_000, 0, 0);
    c.settle(30_000);
    let by_size = c.stats.splits;
    assert!(by_size >= 2, "{by_size} splits by size");
    c.check_linearizable().unwrap();
    c.check_stores().unwrap();
    // By load alone: past 30 requests a second (50–90 each now).
    c.set_shape(shape(64 << 20, 30.0));
    c.chaos(30_000, 0, 0);
    c.settle(30_000);
    let by_load = c.stats.splits - by_size;
    assert!(by_load >= 1, "{by_load} splits by load");
    c.check_linearizable().unwrap();
    c.check_stores().unwrap();
    // Cold, and small for ranges of 4 MiB: merged back.
    c.kv_ops_per_second = 0;
    c.set_shape(shape(4 << 20, 2_500.0));
    c.chaos(60_000, 0, 0);
    c.settle(30_000);
    let merges = c.stats.merges;
    assert!(merges >= 1, "{merges} merges");
    c.check_linearizable().unwrap();
    c.check_stores().unwrap();
    eprintln!("{by_size} splits by size, {by_load} by load, {merges} merges");
}

/// Transactions across ranges on a calm cluster (PLAN.md §M21 T3): a
/// few clients' list appends, reads and scans, every one committed and
/// the history serializable.
#[test]
fn transactions_on_a_calm_cluster() {
    for seed in [1, 2] {
        let mut c = Cluster::with_groups(seed, 3, 3, Faults::CALM, |c| c);
        c.start_txns(4, 8, 10_000);
        c.chaos(3_000, 0, 0);
        c.settle(60_000);
        c.drain_txns(60_000).unwrap();
        c.check_stores().unwrap();
        let summary = c
            .check_txns()
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let committed = c
            .txn_history()
            .iter()
            .filter(|d| matches!(d.ended, nucleus_raft::sim::Ended::Committed(_)))
            .count();
        eprintln!("seed {seed} ({:?}): {summary}", c.source);
        assert!(committed > 40, "seed {seed}: only {committed} committed");
    }
}

/// Transactions across ranges under faults, from many seeds (PLAN.md
/// §M21 T3–T5): clients run list appends, reads and scans while the
/// network drops, delays and partitions, nodes crash, and ranges split
/// and merge; once healed, every transaction ends, the replicas agree,
/// and the history is serializable — strictly with the oracle, without
/// stale reads with hybrid clocks.  `NUCLEUS_SIM_CASES` sets how many
/// seeds (default 100), `NUCLEUS_SEED` runs one.
#[test]
fn transactions_under_faults() {
    let cases: u64 = std::env::var("NUCLEUS_SIM_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let seeds: Vec<u64> = match std::env::var("NUCLEUS_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(s) => vec![s],
        None => (0..cases).collect(),
    };
    let (mut committed, mut failed, mut oracle_seeds) = (0, 0, 0);
    let mut collections = 0;
    let mut records = 0;
    let mut late = 0;
    let mut summaries = Vec::new();
    for seed in seeds {
        let r = SplitMix64::new(seed ^ 0x7478_6e73);
        let n = [1, 3, 3, 5][r.below(4) as usize];
        let net = Faults {
            loss_ppm: [0, 10_000, 100_000][r.below(3) as usize],
            duplicate_ppm: [0, 10_000][r.below(2) as usize],
            delay: (200, [2_000, 10_000, 30_000][r.below(3) as usize]),
            long_delay_ppm: [0, 0, 1_000][r.below(3) as usize],
            long_delay: 1_000_000,
        };
        let groups = [1, 3, 10][r.below(3) as usize];
        let mut c = Cluster::with_groups(seed, n, groups, net, |c: Config| c);
        let faults_per_second = [0, 2, 10][r.below(3) as usize];
        c.range_changes_per_second = [0, 2, 10][r.below(3) as usize];
        let changes = c.range_changes_per_second;
        let clients = 1 + r.below(6);
        let keys = 1 + r.below(10);
        // Coordinators dying in their parallel commits (§M21 T6).
        c.txn_coordinators_die([0, 16][r.below(2) as usize]);
        // Commands run again, late (gh #90): two seeds in three.
        let strays = [0, 4, 30][SplitMix64::new(seed ^ 0x7374_7261).below(3) as usize];
        c.txn_strays(strays);
        // Old versions and ended transactions' records collected under
        // them (gh #61, #64): half the seeds.
        c.collecting = r.below(2) == 0;
        c.start_txns(clients, keys, [2_000, 20_000][r.below(2) as usize]);
        let source = c.source;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.chaos(3_000, faults_per_second, 0);
            c.settle(60_000);
            if let Err(e) = c.drain_txns(60_000) {
                panic!("{e}");
            }
            if let Err(e) = c.check_stores() {
                panic!("{e}");
            }
            match c.check_txns() {
                Ok(s) => s,
                Err(e) => panic!("{e}"),
            }
        }));
        // The history for Elle (`NUCLEUS_ELLE_OUT`: a directory; checked
        // by scripts/sim-elle.sh).
        if let Ok(dir) = std::env::var("NUCLEUS_ELLE_OUT") {
            let model = match source {
                Source::Oracle => "strict-serializable",
                _ => "serializable",
            };
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                format!("{dir}/seed-{seed}.{model}.edn"),
                nucleus_raft::sim::txn_edn(c.txn_history()),
            )
            .unwrap();
        }
        match result {
            Ok(summary) => {
                for d in c.txn_history() {
                    match d.ended {
                        nucleus_raft::sim::Ended::Committed(_) => committed += 1,
                        _ => failed += 1,
                    }
                }
                oracle_seeds += u64::from(source == Source::Oracle);
                collections += c.stats.collections;
                late += c.stats.txn_strays;
                records += c.stats.records;
                summaries.push(summary);
            }
            Err(e) => {
                eprintln!(
                    "seed {seed} failed (NUCLEUS_SEED={seed} to replay): {n} nodes, {groups} groups, {net:?}, {faults_per_second} faults and {changes} range changes a second, one command in {strays} again late, {clients} clients on {keys} keys, timestamps from {source:?}"
                );
                std::panic::resume_unwind(e);
            }
        }
    }
    eprintln!(
        "{committed} transactions committed, {failed} given up ({oracle_seeds} seeds from the oracle), {collections} collections, {records} records removed, {late} commands run again late; serializable; e.g. {:?}",
        summaries.last()
    );
}

/// What many groups cost a node, measured (`--ignored --nocapture`): 3
/// nodes, 1 to 1,000 groups, 100 commands a second spread over them, a
/// calm network — packets (one a destination a round), Raft messages
/// (what packets would be one a message), rounds (a sync each, at most),
/// and the wall time a simulated second takes, with and without
/// quiescence.
#[test]
#[ignore]
fn multi_raft_costs() {
    println!("groups quiescence | packets/s messages/s rounds/s | wall ms per simulated s");
    for groups in [1, 10, 100, 1_000] {
        for quiescence in [false, true] {
            let mut c = Cluster::with_groups(9, 3, groups, Faults::CALM, |c| c);
            c.set_quiescence(quiescence);
            c.checking = false;
            c.settle(30_000);
            c.chaos(1_000, 0, 100);
            let before = c.stats;
            let wall = std::time::Instant::now();
            let seconds = 5;
            c.chaos(seconds * 1_000, 0, 100);
            let wall = wall.elapsed().as_secs_f64() * 1_000.0 / seconds as f64;
            let s = c.stats;
            let per = |a: u64, b: u64| (a - b) / seconds;
            println!(
                "{groups:>6} {quiescence:>10} | {:>9} {:>10} {:>8} | {wall:>8.1}",
                per(s.packets, before.packets),
                per(s.messages, before.messages),
                per(s.rounds, before.rounds),
            );
        }
    }
}

/// What splits and merges cost, measured (`--ignored --nocapture`): 3
/// nodes, a calm network, five clients on 8 keys at 200 operations a
/// second, ranges split or merged 0, 1 or 4 times a second for 20
/// simulated seconds — how long a change takes (begun to routed), the
/// commands refused as moved, and the clients' latency.
#[test]
#[ignore]
fn range_change_costs() {
    println!("changes/s | splits merges | split ms merge ms | moved | ops p50 ms p99 ms max ms");
    for per_second in [0, 1, 4] {
        let mut c = Cluster::new(3, 3, Faults::CALM, |c| c);
        c.set_quiescence(false);
        c.set_keys(8);
        c.kv_ops_per_second = 200;
        c.range_changes_per_second = per_second;
        c.settle(30_000);
        c.chaos(20_000, 0, 0);
        c.settle(30_000);
        if let Err(e) = c.check_linearizable() {
            panic!("{e}");
        }
        let s = c.stats;
        let mut l = c.latencies();
        l.sort_unstable();
        let at = |q: f64| l[((l.len() - 1) as f64 * q) as usize] as f64 / 1_000.0;
        let avg = |sum: u64, n: u64| {
            if n == 0 {
                0.0
            } else {
                sum as f64 / n as f64 / 1_000.0
            }
        };
        println!(
            "{per_second:>9} | {:>6} {:>6} | {:>8.0} {:>8.0} | {:>5} | {:>7.1} {:>6.1} {:>6.1}",
            s.splits,
            s.merges,
            avg(s.split_micros, s.splits),
            avg(s.merge_micros, s.merges),
            s.moved,
            at(0.5),
            at(0.99),
            at(1.0),
        );
    }
}

/// Rolling upgrades under faults (PLAN.md §M29 U6; CockroachDB's mixed-
/// version runs, TigerBeetle's findings): three nodes at release 1, its
/// clients all the while; each node in turn stopped and started on
/// release 2, which reads a level more — the cluster's level never
/// raised while one runs release 1, a node rolled back to it before the
/// end taken back; once all run release 2, the level raised on every
/// node.  Then release 1 again on a node: refused, it stops; release 2
/// again, it rejoins.  A seed in three, release 3 right after (two
/// upgrades in quick succession); a seed in four, a node down a while
/// before its turn; a seed in four, a node replaced by a new one on
/// release 2 before the rest (a new node joining an old cluster, a fresh
/// disk) — one replaced by a kill decommissioned, as a node dead and not
/// decommissioned holds the level back.  Through it all the clients' history
/// linearizable and the stores whole.  `NUCLEUS_SIM_CASES` sets how many
/// seeds, `NUCLEUS_SEED` runs one.
#[test]
fn rolling_upgrades_under_faults() {
    let cases: u64 = std::env::var("NUCLEUS_SIM_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let one: Option<u64> = std::env::var("NUCLEUS_SEED")
        .ok()
        .and_then(|v| v.parse().ok());
    let seeds: Vec<u64> = match one {
        Some(s) => vec![s],
        None => (0..cases).collect(),
    };
    let level = nucleus_storage::compat::CLUSTER_LEVEL;
    let (mut rollbacks, mut twice, mut refused) = (0, 0, 0);
    let (mut downs, mut replaced) = (0, 0);
    for seed in seeds {
        let r = SplitMix64::new(seed);
        let net = Faults {
            loss_ppm: [0, 10_000, 100_000][r.below(3) as usize],
            duplicate_ppm: [0, 10_000][r.below(2) as usize],
            delay: (200, [2_000, 10_000][r.below(2) as usize]),
            long_delay_ppm: [0, 1_000][r.below(2) as usize],
            long_delay: 1_000_000,
        };
        let groups = [1, 3][r.below(2) as usize];
        let faults_per_second = [0, 2, 10][r.below(3) as usize];
        let rollback = r.below(3) == 0;
        let again = r.below(3) == 0;
        let down = r.below(4) == 0;
        let replace = r.below(4) == 0;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut c = Cluster::with_groups(seed, 3, groups, net, |c| c);
            c.kv_ops_per_second = 100;
            c.settle(30_000);
            // While a node not stopped (down or up) runs a build reading
            // only `max`: every live node's level at most that (0: not
            // told yet).
            let at_most = |c: &Cluster, max: u32| {
                let live = || c.nodes.iter().filter(|(_, n)| !n.stopped);
                if !live().any(|(&id, _)| c.reads(id) <= max) {
                    return;
                }
                for (&id, _) in live() {
                    assert!(
                        c.level(id) <= max,
                        "n{id} told level {} while a node reads only {max}",
                        c.level(id)
                    );
                }
            };
            // Until every node is told `want` (or 60 s of calm run out).
            let told = |c: &mut Cluster, want: u32| {
                for _ in 0..60 {
                    if c.nodes
                        .iter()
                        .all(|(&id, n)| n.stopped || c.level(id) == want)
                    {
                        return;
                    }
                    c.chaos(1_000, 0, 50);
                }
                let levels: Vec<_> = c
                    .nodes
                    .iter()
                    .filter(|(_, n)| !n.stopped)
                    .map(|(&id, _)| (id, c.level(id)))
                    .collect();
                let records: Vec<String> = c
                    .nodes
                    .values()
                    .filter(|n| !n.stopped)
                    .filter_map(|n| n.node.directory())
                    .take(1)
                    .flat_map(|d| {
                        d.nodes
                            .iter()
                            .map(|(id, r)| format!("n{id} {:?} {:?}", r.state, r.build))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                panic!(
                    "level {want} not told to every node in 60 s: {levels:?}; the directory: {records:?}"
                );
            };
            told(&mut c, level);
            let mut order = [1u64, 2, 3];
            for i in (1..order.len()).rev() {
                order.swap(i, r.below(i as u64 + 1) as usize);
            }
            for (i, &id) in order.iter().enumerate() {
                c.chaos(500, faults_per_second, 100);
                at_most(&c, level);
                if c.nodes[&id].stopped {
                    // Replaced (below).
                    continue;
                }
                if down && i == 2 {
                    // Down a while before its turn: the level held.
                    c.nodes.get_mut(&id).expect("a node").paused = true;
                    c.chaos(2_000, 0, 100);
                    at_most(&c, level);
                    c.nodes.get_mut(&id).expect("a node").paused = false;
                }
                if replace && i == 0 {
                    // A node replaced by a new one on release 2, before
                    // any is upgraded: a new node joining an old cluster
                    // (begun only while the cluster is even — not while
                    // mixed, where it is not evened out).
                    c.new_build = (2, level + 1);
                    // (No disk faults from here: nodes crashing faster
                    // than a dead one is found dead leave it never found,
                    // as in every_voter_replaced_in_turn.)
                    c.set_io_errors(0);
                    c.settle(60_000);
                    let before = c.stats.replaced;
                    for _ in 0..100 {
                        if c.stats.replaced > before {
                            break;
                        }
                        c.start_replacement();
                        c.chaos(100, 0, 100);
                    }
                    assert!(c.stats.replaced > before, "a replacement stalled for 10 s");
                    at_most(&c, level);
                    if c.nodes[&id].stopped {
                        continue;
                    }
                }
                c.run_build(id, 2, level + 1);
                if rollback && i == 1 && !c.nodes[&order[0]].stopped {
                    // The first upgraded rolled back, then on again.
                    c.chaos(300, faults_per_second, 100);
                    c.run_build(order[0], 1, level);
                    c.chaos(300, faults_per_second, 100);
                    at_most(&c, level);
                    c.run_build(order[0], 2, level + 1);
                }
                if i + 1 < order.len() {
                    c.chaos(300, faults_per_second, 100);
                    at_most(&c, level);
                }
            }
            // Every fault healed first (a partition left by the faults
            // outlives `chaos` without them).
            c.settle(60_000);
            // A node killed in its replacement, never decommissioned,
            // holds the level back: decommissioned now.
            let dead: Vec<u64> = c
                .nodes
                .iter()
                .filter(|(_, n)| n.stopped && !n.too_old)
                .map(|(&id, _)| id)
                .collect();
            for id in dead {
                // Recorded so as a live node's directory says (a driver
                // that took the request may lose it before writing it).
                let recorded = |c: &Cluster| {
                    c.nodes.values().filter(|n| !n.stopped).any(|n| {
                        n.node.directory().is_some_and(|d| {
                            d.nodes
                                .iter()
                                .any(|(m, r)| *m == id && r.state != NodeState::Active)
                        })
                    })
                };
                for _ in 0..30 {
                    if recorded(&c) {
                        break;
                    }
                    c.ask(Request::Decommission(id));
                    c.chaos(1_000, 0, 50);
                }
                assert!(recorded(&c), "n{id} not decommissioned in 30 s");
            }
            c.settle(60_000);
            told(&mut c, level + 1);
            // Release 1 again: refused, stopped; release 2: back.
            let live: Vec<u64> = c
                .nodes
                .iter()
                .filter(|(_, n)| !n.stopped)
                .map(|(&id, _)| id)
                .collect();
            let back = live[r.below(live.len() as u64) as usize];
            c.run_build(back, 1, level);
            for _ in 0..30 {
                if c.nodes[&back].too_old {
                    break;
                }
                c.chaos(1_000, 0, 50);
            }
            assert!(c.nodes[&back].too_old, "n{back} on release 1 not refused");
            c.run_build(back, 2, level + 1);
            c.settle(60_000);
            if again {
                for &id in &live {
                    c.run_build(id, 3, level + 2);
                    c.chaos(100, faults_per_second, 100);
                }
                c.settle(60_000);
                told(&mut c, level + 2);
            }
            c.settle(60_000);
            if let Err(e) = c.check_linearizable() {
                panic!("{e}");
            }
            if let Err(e) = c.check_stores() {
                panic!("{e}");
            }
            c.stats.too_old_stops
        }));
        match result {
            Ok(stops) => {
                rollbacks += u64::from(rollback);
                twice += u64::from(again);
                downs += u64::from(down);
                replaced += u64::from(replace);
                refused += stops;
            }
            Err(e) => {
                eprintln!(
                    "seed {seed} failed (NUCLEUS_SEED={seed} to replay): {groups} groups, {net:?}, {faults_per_second} faults a second, rollback {rollback}, release 3 after {again}, a node down {down}, one replaced {replace}"
                );
                std::panic::resume_unwind(e);
            }
        }
    }
    eprintln!(
        "rolling upgrades: {rollbacks} with a rollback, {twice} upgraded twice, {downs} with a node down, {replaced} with a new node on the new release, {refused} nodes refused as too old; linearizable"
    );
}
