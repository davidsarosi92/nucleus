// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Nodes run for real (PLAN.md §M20 C4b): hosts on threads, real time,
//! frames through their bytes over channels — a cluster started on one
//! node, two joining by its address, the replicated KV served through
//! any of them, a node stopped; timestamps for transactions from the
//! driver's oracle and from hybrid clocks (PLAN.md §M21 T1).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Options};
use nucleus_platform::memory::MemoryFs;
use nucleus_raft::driver::Timing;
use nucleus_raft::host::{
    Answer, Host, HostConfig, Inlet, Outbox, first_node, joining_node, open_node,
};
use nucleus_raft::kv::Op;
use nucleus_raft::time::Source;

/// Hosts by address.
type Net = Arc<Mutex<BTreeMap<Vec<u8>, Inlet>>>;

/// The addresses cut off from every other: what they send and what is
/// sent them lost.
static CUT: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// The addresses cut off from what comes in only: what is sent them lost.
static CUT_IN: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

struct Channels(Net, Vec<u8>);

impl Outbox for Channels {
    fn send(&mut self, _to: u64, address: &[u8], frame: Vec<u8>) {
        {
            let cut = CUT.lock().unwrap();
            if cut.iter().any(|c| c == address || *c == self.1)
                || CUT_IN.lock().unwrap().iter().any(|c| c == address)
            {
                return;
            }
        }
        if let Some(inlet) = self.0.lock().unwrap().get(address) {
            inlet.deliver(frame);
        }
    }
}

fn fast(mut setup: nucleus_raft::node::Setup) -> nucleus_raft::node::Setup {
    setup.timing = Timing {
        suspect_after: 50,
        dead_after: 300,
        retry: 20,
    };
    setup
}

fn start(net: &Net, setup: nucleus_raft::node::Setup, join: &[&[u8]]) -> Host {
    let fs = Arc::new(MemoryFs::new());
    let db = Database::open_in_memory(Options::in_memory()).unwrap();
    let node = open_node(fs, Path::new("/raft"), db, &setup).unwrap();
    let host = Host::start(
        node,
        Channels(Arc::clone(net), setup.address.clone()),
        HostConfig {
            tick: Duration::from_millis(5),
            heartbeat_ticks: 5,
            join: join.iter().map(|a| a.to_vec()).collect(),
            call_timeout: Duration::from_secs(5),
        },
    );
    net.lock()
        .unwrap()
        .insert(setup.address.clone(), host.inlet());
    host
}

fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in {secs} s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sets the flag as it goes, a panic among the ways.
struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A command run through host `first`, following its hints.
fn call(hosts: &BTreeMap<u64, Host>, first: u64, op: Op) -> Option<Vec<u8>> {
    let mut at = first;
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < until, "{op:?}: no answer");
        match hosts[&at].call(op.clone()) {
            Answer::Done(out) => return out,
            Answer::Elsewhere(Some((n, _))) if hosts.contains_key(&n) => at = n,
            _ => {
                std::thread::sleep(Duration::from_millis(50));
                // Another, round the ones running.
                let ids: Vec<u64> = hosts.keys().copied().collect();
                at = ids[(ids.iter().position(|&i| i == at).unwrap() + 1) % ids.len()];
            }
        }
    }
}

#[test]
fn a_cluster_starts_grows_and_serves() {
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    hosts.insert(
        1,
        start(
            &net,
            fast(first_node(1, b"n1", b"zone=a", 3, Source::Oracle)),
            &[],
        ),
    );
    for (id, zone) in [(2, "b"), (3, "c")] {
        let address = format!("n{id}");
        let setup = fast(joining_node(
            id,
            address.as_bytes(),
            format!("zone={zone}").as_bytes(),
        ));
        hosts.insert(id, start(&net, setup, &[b"n1"]));
    }
    // Every range up-replicated onto all three.
    wait("three voters everywhere", 30, || {
        hosts.values().all(|h| {
            h.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 3 && d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    let cluster = hosts[&1].status().cluster;
    assert_ne!(cluster, 0);
    assert!(hosts.values().all(|h| h.status().cluster == cluster));
    // Written through one, read through another.
    let put = |k: u8, v: &[u8]| Op::Put {
        key: vec![0x01, k],
        value: v.to_vec(),
    };
    assert_eq!(call(&hosts, 2, put(1, b"one")), None);
    assert_eq!(
        call(&hosts, 3, Op::Get { key: vec![0x01, 1] }),
        Some(b"one".to_vec())
    );
    // The range's leader stopped: the others elect another and serve.
    let leader = hosts
        .iter()
        .find(|(_, h)| {
            h.status()
                .groups
                .iter()
                .any(|&(g, r)| g == 2 && r == nucleus_raft::Role::Leader)
        })
        .map(|(&id, _)| id)
        .expect("a leader");
    net.lock().unwrap().remove(format!("n{leader}").as_bytes());
    hosts.remove(&leader).unwrap().stop();
    let other = *hosts.keys().next().unwrap();
    assert_eq!(call(&hosts, other, put(2, b"two")), None);
    let last = *hosts.keys().last().unwrap();
    assert_eq!(
        call(&hosts, last, Op::Get { key: vec![0x01, 2] }),
        Some(b"two".to_vec())
    );
    assert_eq!(
        call(&hosts, last, Op::Get { key: vec![0x01, 1] }),
        Some(b"one".to_vec())
    );
}

/// Three nodes, their timestamps from `source`: asked through each in
/// turn, each answer above the one before (the oracle's real-time order;
/// one clock's own on one machine).
fn timestamps_rise(source: Source) {
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    hosts.insert(
        1,
        start(&net, fast(first_node(1, b"n1", b"zone=a", 3, source)), &[]),
    );
    for id in [2, 3] {
        let address = format!("n{id}");
        let setup = fast(joining_node(id, address.as_bytes(), b""));
        hosts.insert(id, start(&net, setup, &[b"n1"]));
    }
    wait("every node told the source", 30, || {
        hosts.values().all(|h| h.status().source == Some(source))
    });
    let mut last = None;
    for i in 0..300u32 {
        let h = &hosts[&(1 + u64::from(i % 3))];
        let count = 1 + i % 5;
        let first = h
            .timestamps(count)
            .unwrap_or_else(|| panic!("timestamps {i}: {:?}", h.status()));
        assert!(Some(first) > last, "{first} after {last:?}");
        last = Some(first.plus(u64::from(count) - 1));
    }
    // Near the wall clock: microseconds since the epoch.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    let got = last.unwrap().micros();
    assert!(got.abs_diff(now) < 60_000_000, "{got} vs {now}");
}

/// The driver's node cut off (as a paused process is): timestamps come
/// from another node's driver within about an election and a lease, not
/// after seconds (gh #41).
fn timestamps_soon_after_the_driver_is_cut(only_in: bool, base: u64) {
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    let source = Source::Oracle;
    let first = format!("t{base}");
    hosts.insert(
        base,
        start(
            &net,
            fast(first_node(base, first.as_bytes(), b"zone=a", 3, source)),
            &[],
        ),
    );
    for id in [base + 1, base + 2] {
        let address = format!("t{id}");
        let setup = fast(joining_node(id, address.as_bytes(), b""));
        hosts.insert(id, start(&net, setup, &[first.as_bytes()]));
    }
    wait("every node told the source", 30, || {
        hosts.values().all(|h| h.status().source == Some(source))
    });
    for h in hosts.values() {
        h.timestamps(1).expect("a timestamp");
    }
    wait("every range on three voters", 60, || {
        hosts.values().all(|h| {
            h.status().directory.is_some_and(|d| {
                !d.ranges.is_empty() && d.ranges.iter().all(|r| r.voters.len() == 3)
            })
        })
    });
    let driver = *hosts
        .iter()
        .find(|(_, h)| h.status().driver)
        .expect("a driver")
        .0;
    let at = format!("t{driver}").into_bytes();
    if only_in {
        CUT_IN.lock().unwrap().push(at.clone());
    } else {
        CUT.lock().unwrap().push(at.clone());
    }
    let other = *hosts.keys().find(|&&n| n != driver).unwrap();
    let cut = Instant::now();
    let mut asked = 0;
    while hosts[&other].timestamps(1).is_none() {
        asked += 1;
        assert!(
            cut.elapsed() < Duration::from_secs(10),
            "no timestamps: {:?}",
            hosts
                .iter()
                .filter(|&(&n, _)| n != driver)
                .map(|(n, h)| {
                    let s = h.status();
                    (*n, s.groups, s.driver, s.driver_hint, s.silent)
                })
                .collect::<Vec<_>>()
        );
    }
    let took = cut.elapsed();
    CUT.lock().unwrap().retain(|c| *c != at);
    CUT_IN.lock().unwrap().retain(|c| *c != at);
    eprintln!("timestamps again after {took:?} ({asked} asks failed; only in: {only_in})");
    // An election (10–20 ticks of 5 ms), the lease the old leader held,
    // the ceiling written: 0.1–0.4 s here, up to 1.13 s on CI's slower
    // runners (macOS, Windows) — and 5 s, the call's timeout, before gh
    // #41's step 4.
    assert!(took < Duration::from_millis(2500), "{took:?}");
}

#[test]
fn timestamps_come_soon_after_the_drivers_node_is_cut_off() {
    timestamps_soon_after_the_driver_is_cut(false, 11);
}

/// As above, its node cut off from what comes in only: it still sends.
#[test]
fn timestamps_come_soon_after_the_drivers_node_hears_nothing() {
    timestamps_soon_after_the_driver_is_cut(true, 21);
}

/// A decommission asked of the driver is answered once its node's record
/// is written: asked as the driver's node is cut off, it is refused (the
/// driver moves before writing it) — not answered and then lost, the
/// next driver holding the node active (a CI run of the `cluster_nodes`
/// test: `decommission --wait` saw the node active again, its voters
/// placed back); asked again of the next driver, it is written.
#[test]
fn a_decommission_answered_is_written() {
    use nucleus_raft::driver::{NodeState, Request};
    let base = 31;
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    let first = format!("t{base}");
    hosts.insert(
        base,
        start(
            &net,
            fast(first_node(
                base,
                first.as_bytes(),
                b"zone=a",
                3,
                Source::Oracle,
            )),
            &[],
        ),
    );
    for id in [base + 1, base + 2] {
        let address = format!("t{id}");
        let setup = fast(joining_node(id, address.as_bytes(), b""));
        hosts.insert(id, start(&net, setup, &[first.as_bytes()]));
    }
    wait("every range on three voters", 60, || {
        hosts.values().all(|h| {
            h.status().directory.is_some_and(|d| {
                !d.ranges.is_empty() && d.ranges.iter().all(|r| r.voters.len() == 3)
            })
        })
    });
    let driver = *hosts
        .iter()
        .find(|(_, h)| h.status().driver)
        .expect("a driver")
        .0;
    let leaving = *hosts.keys().find(|&&n| n != driver).unwrap();
    let state = |h: &Host| {
        h.status().directory.and_then(|d| {
            d.nodes
                .iter()
                .find(|(n, _)| *n == leaving)
                .map(|(_, r)| r.state)
        })
    };
    let at = format!("t{driver}").into_bytes();
    CUT.lock().unwrap().push(at.clone());
    let taken = hosts[&driver].ask(Request::Decommission(leaving));
    wait("a driver elsewhere", 30, || {
        hosts.iter().any(|(&n, h)| n != driver && h.status().driver)
    });
    CUT.lock().unwrap().retain(|c| *c != at);
    let next = *hosts
        .iter()
        .find(|&(&n, h)| n != driver && h.status().driver)
        .expect("the next driver")
        .0;
    assert!(
        !taken || state(&hosts[&next]) == Some(NodeState::Decommissioning),
        "answered, and the next driver holds the node {:?}",
        state(&hosts[&next])
    );
    assert!(!taken, "answered with its node cut off");
    // Asked again of the driver now: written, and so held (its status
    // published a tick later).
    assert!(hosts[&next].ask(Request::Decommission(leaving)));
    wait("the node decommissioning", 5, || {
        state(&hosts[&next]) == Some(NodeState::Decommissioning)
    });
}

/// A node restarted knows where the others are before the driver answers
/// it (gh #51: it knew a range's leader by its votes, not where it was,
/// and held every call it was asked for 2.5 s — one ran after its caller
/// had given up).
#[test]
fn a_node_restarted_knows_the_others_addresses() {
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    hosts.insert(
        71,
        start(
            &net,
            fast(first_node(71, b"a71", b"zone=a", 3, Source::Oracle)),
            &[],
        ),
    );
    let fs = Arc::new(MemoryFs::new());
    let db = Database::open_in_memory(Options::in_memory()).unwrap();
    let setup = fast(joining_node(72, b"a72", b""));
    let node = open_node(fs.clone(), Path::new("/raft"), db.clone(), &setup).unwrap();
    let config = || HostConfig {
        tick: Duration::from_millis(5),
        heartbeat_ticks: 5,
        join: vec![b"a71".to_vec()],
        call_timeout: Duration::from_secs(5),
    };
    let h = Host::start(node, Channels(Arc::clone(&net), b"a72".to_vec()), config());
    net.lock().unwrap().insert(b"a72".to_vec(), h.inlet());
    wait("the directory names both", 30, || {
        h.status().directory.is_some_and(|d| d.nodes.len() == 2)
    });
    // Stopped, cut off, opened again: no driver's answer comes.
    net.lock().unwrap().remove(&b"a72"[..]);
    h.stop();
    let node = open_node(fs, Path::new("/raft"), db, &setup).unwrap();
    assert_eq!(node.address_of(71).as_deref(), Some(&b"a71"[..]));
}

/// Two members behind at once, writes going on: each is sent the one
/// snapshot made (gh #51: made anew for each, every snapshot compacted the
/// log past what the other had just installed, and they took turns — a
/// thousand a minute, neither caught up, a decommission never ended).
#[test]
fn two_members_behind_share_a_snapshot() {
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    let first = "s81";
    hosts.insert(
        81,
        start(
            &net,
            fast(first_node(
                81,
                first.as_bytes(),
                b"zone=a",
                5,
                Source::Oracle,
            )),
            &[],
        ),
    );
    for id in 82..=85u64 {
        let address = format!("s{id}");
        let zone = format!("zone={id}");
        let setup = fast(joining_node(id, address.as_bytes(), zone.as_bytes()));
        hosts.insert(id, start(&net, setup, &[first.as_bytes()]));
    }
    wait("every range on five voters", 60, || {
        hosts.values().all(|h| {
            h.status().directory.is_some_and(|d| {
                !d.ranges.is_empty() && d.ranges.iter().all(|r| r.voters.len() == 5)
            })
        })
    });
    let key = |i: u64| vec![0x01, (i % 200) as u8];
    let leader = *hosts
        .iter()
        .find(|(_, h)| h.leader_of(&key(0)) == Some(h.status().node))
        .expect("the range's leader")
        .0;
    // Two followers cut off while the log grows past a snapshot's due.
    let behind: Vec<u64> = hosts
        .keys()
        .copied()
        .filter(|&n| n != leader)
        .take(2)
        .collect();
    let cut: Vec<Vec<u8>> = behind
        .iter()
        .map(|n| format!("s{n}").into_bytes())
        .collect();
    CUT.lock().unwrap().extend(cut.iter().cloned());
    let put = |i: u64| Op::Put {
        key: key(i),
        value: i.to_be_bytes().to_vec(),
    };
    // Each put to the range's leader as it is, again until it takes
    // effect (on a slow machine the leadership may move among the three
    // still joined).
    let put_done = |i: u64| {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let at = hosts
                .values()
                .find(|h| h.leader_of(&key(i)) == Some(h.status().node));
            if let Some(h) = at
                && matches!(h.call(put(i)), Answer::Done(_))
            {
                return;
            }
            assert!(Instant::now() < until, "put {i} not taken in 30 s");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    std::thread::scope(|sc| {
        for t in 0..8u64 {
            let put_done = &put_done;
            sc.spawn(move || {
                for i in 0..200u64 {
                    put_done(t * 1000 + i);
                }
            });
        }
    });
    let installed = |n: &u64| hosts[n].status().installs;
    let before: u64 = behind.iter().map(installed).sum();
    // Healed, the writes going on: both catch up.
    CUT.lock().unwrap().retain(|c| !cut.contains(c));
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        // The writers stopped however this ends: the scope waits for them,
        // so that a wait failed below hung the test and said nothing.
        let _stop = StopOnDrop(&stop);
        for t in 0..4u64 {
            let (h, stop) = (&hosts[&leader], &stop);
            sc.spawn(move || {
                let mut i = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    i += 1;
                    let _ = h.call(put(10_000 + t * 100_000 + i));
                }
            });
        }
        // Following a leader again, or leading: leaderships are spread over
        // the nodes, and one just back may be given the range's (for ten
        // seconds and more — taken for not back, on a slow machine).
        let caught = |n: u64| {
            let s = hosts[&n].status();
            s.directory.is_some()
                && s.groups.iter().any(|&(g, r)| {
                    g == 2 && matches!(r, nucleus_raft::Role::Follower | nucleus_raft::Role::Leader)
                })
        };
        let until = Instant::now() + Duration::from_secs(30);
        while !behind.iter().all(|&n| caught(n)) {
            if Instant::now() >= until {
                let seen: Vec<String> = hosts
                    .iter()
                    .map(|(n, h)| {
                        let s = h.status();
                        format!(
                            "{n}: {:?}, silent {:?}, {} snapshots, {} installs, failed {:?}",
                            s.groups, s.silent, s.snapshots, s.installs, s.failed
                        )
                    })
                    .collect();
                panic!(
                    "{behind:?} not back in 30 s (leader at first {leader}):\n{}",
                    seen.join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_secs(2));
    });
    // (Counted where installed: the leader's own compactions as the log
    // grows are no snapshot sent.)
    let took = behind.iter().map(installed).sum::<u64>() - before;
    assert!(
        took <= 4,
        "{took} snapshots installed by two members behind"
    );
}

/// A command proposed by a leader cut off, and the entry there another's
/// once it is back (a new leader elected meanwhile): its caller is told
/// at once that it did not take effect — asked again where the range is
/// led — not "unknown" at the call's deadline (gh #51: a replica moved
/// off a node, or its leadership, made a `cluster kv put` fail so).
#[test]
fn a_command_overwritten_is_answered_not_taken_effect() {
    let base = 41;
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    let first = format!("t{base}");
    hosts.insert(
        base,
        start(
            &net,
            fast(first_node(
                base,
                first.as_bytes(),
                b"zone=a",
                3,
                Source::Oracle,
            )),
            &[],
        ),
    );
    for id in [base + 1, base + 2] {
        let address = format!("t{id}");
        let setup = fast(joining_node(id, address.as_bytes(), b""));
        hosts.insert(id, start(&net, setup, &[first.as_bytes()]));
    }
    wait("every range on three voters", 60, || {
        hosts.values().all(|h| {
            h.status().directory.is_some_and(|d| {
                !d.ranges.is_empty() && d.ranges.iter().all(|r| r.voters.len() == 3)
            })
        })
    });
    let key = vec![0x01, 7];
    let put = |v: &[u8]| Op::Put {
        key: key.clone(),
        value: v.to_vec(),
    };
    assert_eq!(call(&hosts, base, put(b"before")), None);
    let leader = *hosts
        .iter()
        .find(|(_, h)| h.leader_of(&key) == Some(h.status().node))
        .expect("the range's leader")
        .0;
    let at = format!("t{leader}").into_bytes();
    CUT.lock().unwrap().push(at.clone());
    // Proposed there, cut off: it cannot commit.
    let (answer, took) = std::thread::scope(|sc| {
        let asked = sc.spawn(|| {
            let t = Instant::now();
            let a = hosts[&leader].call(put(b"lost"));
            (a, t.elapsed())
        });
        wait("another leader of the range", 30, || {
            hosts
                .iter()
                .any(|(&n, h)| n != leader && h.leader_of(&key) == Some(n))
        });
        let other = *hosts.keys().find(|&&n| n != leader).unwrap();
        assert_eq!(call(&hosts, other, put(b"after")), None);
        CUT.lock().unwrap().retain(|c| *c != at);
        asked.join().unwrap()
    });
    let other = *hosts.keys().find(|&&n| n != leader).unwrap();
    assert!(
        matches!(answer, Answer::Elsewhere(_)),
        "{answer:?} after {took:?}"
    );
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(
        call(&hosts, other, Op::Get { key: key.clone() }),
        Some(b"after".to_vec())
    );
}

#[test]
fn timestamps_from_the_oracle_rise_through_every_node() {
    timestamps_rise(Source::Oracle);
}

#[test]
fn timestamps_from_hybrid_clocks_rise_through_every_node() {
    timestamps_rise(Source::Hlc {
        max_offset: Source::DEFAULT_MAX_OFFSET,
    });
}

/// A watch of a transaction's record (gh #36): held by the range's
/// leader while the record keeps the status the watcher saw, answered
/// the moment it ends — not at its time — and at its time if it does
/// not; a watch of no status answered at once.
#[test]
fn a_watch_is_answered_as_its_record_ends() {
    use nucleus_raft::mvcc::{ANY_STATUS, Outcome, RecordOp, TxnOp, TxnOut, status_of};
    use nucleus_raft::time::Hybrid;
    let net: Net = Arc::default();
    let mut hosts = BTreeMap::new();
    hosts.insert(
        1,
        start(
            &net,
            fast(first_node(1, b"n1", b"zone=a", 1, Source::Oracle)),
            &[],
        ),
    );
    let anchor = vec![0x01, b'a'];
    let record = |op| {
        Op::Txn(TxnOp::Record {
            anchor: anchor.clone(),
            txn: 7,
            op,
        })
    };
    let ts = Hybrid::new(1_000, 0);
    call(&hosts, 1, record(RecordOp::Begin { ts, now: ts })).expect("begun");
    let watch = |seen, max| {
        let began = Instant::now();
        let out = match hosts[&1].call(record(RecordOp::Watch { seen, max })) {
            Answer::Done(Some(b)) => TxnOut::decode(&b).expect("an out"),
            a => panic!("{a:?}"),
        };
        let TxnOut::Record(r) = out else {
            panic!("{out:?}")
        };
        (status_of(r.as_ref()), began.elapsed())
    };
    // No status seen: at once.
    let (status, took) = watch(ANY_STATUS, 5_000_000);
    assert_eq!(status, 1);
    assert!(took < Duration::from_secs(1), "{took:?}");
    // Pending seen, nothing changing: at its time.
    let (status, took) = watch(1, 100_000);
    assert_eq!(status, 1);
    assert!(took >= Duration::from_millis(100), "{took:?}");
    // Pending seen, committed meanwhile: as it ends.
    std::thread::scope(|s| {
        let w = s.spawn(|| watch(1, 4_000_000));
        std::thread::sleep(Duration::from_millis(200));
        call(
            &hosts,
            1,
            record(RecordOp::End {
                outcome: Outcome::Commit(ts),
            }),
        );
        let (status, took) = w.join().unwrap();
        assert_eq!(status, 3, "committed");
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(2),
            "{took:?}"
        );
    });
}
