// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What a transaction across ranges costs (PLAN.md §M21 T8): three
//! servers in one process on 127.0.0.1, on disk (each commit synced as
//! the store's default says), every range on all three; one writer at a
//! time, so each number is a commit's latency, not contention's.
//! Measured, each many times, median and 99th percentile:
//!
//! - one node's commit of one key (a `Database` on disk, no cluster);
//! - a timestamp from the cluster's source;
//! - one round of consensus: the replicated store's put (`Op::Put`);
//! - a transaction writing one key (one range: one-phase commit);
//! - a transaction writing two keys on two ranges led by different
//!   nodes (a parallel commit) — again, and by writers on two nodes
//!   taking turns (each meeting the other's intents, gh #36);
//! - a transaction reading one key (no commit work).
//!
//! `cargo test --release -p nucleus-server --test txn_bench -- --ignored
//! --nocapture` (ignored by default: it measures, it checks little).

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_raft::driver::Request;
use nucleus_server::Config;
use nucleus_server::clusterkv::ClusterKv;
use nucleus_server::kvnode::{KvConfig, KvNode, init, timestamps_source};
use nucleus_wire::kv::{Op, Reply};

const RUNS: usize = 300;

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-tb-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in 60 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn servers(root: &std::path::Path, source: &str) -> Vec<Arc<KvNode>> {
    let listeners: Vec<TcpListener> = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let ports: Vec<u16> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect();
    let address = |i: usize| format!("127.0.0.1:{}", ports[i]);
    init(
        &root.join("n0"),
        &address(0),
        "zone=a",
        3,
        timestamps_source(source).unwrap(),
    )
    .unwrap();
    let mut nodes = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let peer = nucleus_client::Config {
            password: Some("nucleus".into()),
            ..Default::default()
        };
        let mut c = KvConfig::new(root.join(format!("n{i}")), address(i), peer);
        c.locality = format!("zone={}", ["a", "b", "c"][i]);
        if i > 0 {
            c.join = vec![address(0)];
        }
        let node = KvNode::start(c).unwrap();
        nodes.push(Arc::clone(&node));
        let local: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        let config = Config {
            kvnode: Some(node),
            ..Config::default()
        };
        std::thread::spawn(move || nucleus_server::serve(listener, local, config));
    }
    wait("every range on all three", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 3 && d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    nodes
}

/// `f` run [`RUNS`] times (after a few to warm up): its median and 99th
/// percentile.
fn measure(what: &str, mut f: impl FnMut(usize)) -> (Duration, Duration) {
    for i in 0..10 {
        f(i);
    }
    let mut t: Vec<Duration> = (0..RUNS)
        .map(|i| {
            let s = Instant::now();
            f(10 + i);
            s.elapsed()
        })
        .collect();
    t.sort();
    let (p50, p99) = (t[RUNS / 2], t[RUNS * 99 / 100]);
    eprintln!("{what:<52} median {p50:>10.2?}   p99 {p99:>10.2?}");
    (p50, p99)
}

/// Retried on a conflict (none expected: one writer).
fn commit_put(kv: &dyn Kv, keys: &[Vec<u8>], v: &[u8]) {
    for _ in 0..10 {
        let mut t = kv.begin(TxnOptions::default()).unwrap();
        for k in keys {
            t.put(k, v).unwrap();
        }
        match t.commit() {
            Ok(_) => return,
            Err(e) if e.is_retryable() => continue,
            Err(e) => panic!("{e}"),
        }
    }
    panic!("not committed in 10 tries");
}

fn run(source: &str) {
    let root = temp(source);
    eprintln!("---- timestamps from {source}");
    // One node: a database on disk.
    let one = Database::open(root.join("one"), Options::default()).unwrap();
    measure("one node: a commit of one key", |i| {
        commit_put(&one, &[b"k".to_vec()], &i.to_be_bytes())
    });
    drop(one);

    let nodes = servers(&root, source);
    // Two ranges for the SQL layer's keys (stored under 01): split at
    // `01 m`; each range's leader moved apart by the driver in time — the
    // keys `a` and `z` on different ranges.
    let directory = || nodes[0].status().directory.unwrap();
    let range = directory().range_of(&[0x01, b'a']).unwrap().desc.id;
    wait("the split asked", || {
        nodes.iter().any(|n| {
            n.ask(Request::Split {
                range,
                at: vec![0x01, b'm'],
            })
        })
    });
    wait("two ranges for the keys", || {
        let d = directory();
        let (a, z) = (
            d.range_of(&[0x01, b'a']).map(|r| r.desc.id),
            d.range_of(&[0x01, b'z']).map(|r| r.desc.id),
        );
        a.is_some() && z.is_some() && a != z && d.ranges.iter().all(|r| r.voters.len() == 3)
    });
    let d = directory();
    let leaders: Vec<_> = b"az"
        .iter()
        .map(|&k| d.range_of(&[0x01, k]).and_then(|r| r.leader))
        .collect();
    eprintln!("the ranges of `a` and `z` led by {leaders:?}");

    let n0 = &nodes[0];
    measure("a timestamp from the cluster's source", |_| {
        assert!(n0.timestamps(1).is_some());
    });
    measure("one round of consensus: the replicated store's put", |i| {
        let put = Op::Put {
            key: vec![0x01, b'p'],
            value: i.to_be_bytes().to_vec(),
        };
        assert!(matches!(n0.call(&put, 0), Reply::Done(_)));
    });
    for (what, keys) in [
        ("three puts at once, one range", *b"bcd"),
        ("three puts at once, two ranges", *b"bcx"),
    ] {
        measure(what, |i| {
            std::thread::scope(|s| {
                for k in keys {
                    s.spawn(move || {
                        let put = Op::Put {
                            key: vec![0x01, k],
                            value: i.to_be_bytes().to_vec(),
                        };
                        assert!(matches!(n0.call(&put, 0), Reply::Done(_)));
                    });
                }
            })
        });
    }
    let kv = ClusterKv::new(Arc::clone(n0)).unwrap();
    measure("a transaction writing one key (one-phase)", |i| {
        commit_put(&kv, &[b"a".to_vec()], &i.to_be_bytes())
    });
    measure("a transaction writing a key on each of two ranges", |i| {
        commit_put(&kv, &[b"a".to_vec(), b"z".to_vec()], &i.to_be_bytes())
    });
    // Two writers on two nodes taking turns: each meets the intents of
    // the other's last transaction, its finish still running there (gh
    // #36: waited for at the record's leader, not polled).
    let kv1 = ClusterKv::new(Arc::clone(&nodes[1])).unwrap();
    measure("… two ranges, the last writer on another node", |i| {
        let kv: &dyn Kv = if i % 2 == 0 { &kv } else { &kv1 };
        commit_put(kv, &[b"a".to_vec(), b"z".to_vec()], &i.to_be_bytes())
    });
    measure("… two ranges, new keys each time (no intent met)", |i| {
        let (mut a, mut z) = (b"a".to_vec(), b"z".to_vec());
        a.extend_from_slice(&i.to_be_bytes());
        z.extend_from_slice(&i.to_be_bytes());
        commit_put(&kv, &[a, z], &i.to_be_bytes())
    });
    measure("a transaction reading one key", |_| {
        let t = kv.begin(TxnOptions::read_only()).unwrap();
        assert!(t.get(b"a").unwrap().is_some());
        t.commit().unwrap();
    });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn what_a_transaction_costs() {
    run("oracle");
    run("hlc");
}
