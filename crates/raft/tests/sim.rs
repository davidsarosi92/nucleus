//! Raft under the deterministic simulator (PLAN.md §M19 R1–R4): a calm
//! group, CheckQuorum and pre-vote at work, voters replaced, and runs of
//! faults from many seeds — every one checked after every event, required
//! to converge once healed, and its clients' history required to be
//! linearizable.  `NUCLEUS_SIM_CASES` sets how many seeds, `NUCLEUS_SEED`
//! runs one.

use nucleus_platform::{Rng, SplitMix64};
use nucleus_raft::sim::{Cluster, Faults, TICK};
use nucleus_raft::{Config, Role};

fn leader(c: &Cluster) -> Option<u64> {
    c.nodes
        .values()
        .find(|n| n.raft.role() == Role::Leader)
        .map(|n| n.raft.id())
}

#[test]
fn a_calm_group_elects_and_commits() {
    let mut c = Cluster::new(1, 3, Faults::CALM, |c| c);
    c.settle(5_000);
    for _ in 0..100 {
        assert!(c.propose());
        c.run_until(c.now + 1_000);
    }
    c.settle(5_000);
    // 100 commands and the settle's own, every node applied them.
    assert_eq!(c.commands().len(), 102);
    for n in c.nodes.values() {
        assert_eq!(n.applied.len(), c.check.committed().len());
    }
}

/// A leader cut off from the rest steps down within an election timeout
/// (CheckQuorum), and the rest elect another.
#[test]
fn a_leader_cut_off_steps_down() {
    let mut c = Cluster::new(2, 3, Faults::CALM, |c| c);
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
        c.nodes[&old].raft.role(),
        Role::Leader,
        "still leads without a majority"
    );
    let new = leader(&c).expect("the others elect one");
    assert_ne!(new, old);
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
        let term = c.nodes[&l].raft.term();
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
            assert_eq!(c.nodes[&l].raft.term(), term);
            assert_eq!(c.nodes[&lone].raft.term(), term, "its term rose");
        } else {
            assert!(
                c.nodes[&lone].raft.term() > term,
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
    c.settle(5_000);
    let mut rounds = 0;
    while [1, 2, 3].iter().any(|id| !c.nodes[id].stopped) {
        rounds += 1;
        assert!(rounds < 30, "replacements stalled");
        let before = c.stats.replaced;
        c.start_replacement();
        for _ in 0..100 {
            if c.stats.replaced > before {
                break;
            }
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
    assert_eq!(c.nodes[&l].raft.membership().voters, live);
    for id in &live {
        assert_eq!(c.nodes[id].applied.len(), c.check.committed().len());
    }
    assert!(
        c.commands().len() as u64 > 20 * rounds,
        "commands committed through the changes: {} in {rounds} rounds",
        c.commands().len()
    );
}

/// Runs of faults from many seeds: each a group of 1, 3 or 5, a network
/// losing, duplicating and delaying messages as the seed says, links
/// cut, partitions, nodes paused and crashed, commands proposed all the
/// while; then healed, and it must converge.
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
    let (mut ops, mut answered, mut lease_reads, mut index_reads) = (0, 0, 0, 0);
    let mut worst = 0;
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
        let mut c = Cluster::new(seed, n, net, |c: Config| Config {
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
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.chaos(4_000, faults_per_second, 100);
            let took = c.settle(60_000);
            if let Err(e) = c.check_linearizable() {
                panic!("{e}");
            }
            (took, c.commands().len(), c.stats, c.kv_ops())
        }));
        match result {
            Ok((took, n_commands, stats, (called, done))) => {
                ops += called;
                answered += done;
                lease_reads += stats.lease_reads;
                index_reads += stats.index_reads;
                worst = worst.max(took);
                commands += n_commands;
                elections += stats.elections;
                crashes += stats.crashes;
                faults += stats.faults;
                snapshots += stats.snapshots;
                installs += stats.installs;
                rewrites += stats.rewrites;
                replaced += stats.replaced;
            }
            Err(e) => {
                eprintln!(
                    "seed {seed} failed (NUCLEUS_SEED={seed} to replay): {n} nodes, {net:?}, pre-vote {pre_vote}, CheckQuorum {check_quorum}, {replacements} replacements a second"
                );
                std::panic::resume_unwind(e);
            }
        }
    }
    eprintln!(
        "{commands} commands committed, {elections} elections, {faults} faults, {crashes} crashes, \
         {snapshots} snapshots, {installs} installed, {rewrites} log rewrites, {replaced} voters replaced; \
         {ops} client operations ({answered} answered, {index_reads} ReadIndex, {lease_reads} by lease), linearizable; \
         the slowest to settle {} ms",
        worst / 1_000
    );
}
