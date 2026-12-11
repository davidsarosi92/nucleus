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

struct Channels(Net);

impl Outbox for Channels {
    fn send(&mut self, _to: u64, address: &[u8], frame: Vec<u8>) {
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
        Channels(Arc::clone(net)),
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
