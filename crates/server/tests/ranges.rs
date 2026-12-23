// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A cluster's ranges served by real servers (PLAN.md §M20 C4b): three
//! servers in one process on 127.0.0.1, Raft's frames between them over
//! `ncp`; one made the cluster's first node, two joining by its address;
//! every range up-replicated to all three; the replicated key-value
//! store's calls taken by any server, forwarded to where the key's range
//! is led.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options};
use nucleus_server::Config;
use nucleus_server::kvnode::{KvConfig, KvNode, init, timestamps_source};
use nucleus_wire::kv::{Op, Reply};

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-ranges-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn client(port: u16) -> nucleus_client::Client {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        ..Default::default()
    })
    .unwrap()
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn three_servers_serve_the_replicated_store() {
    let root = temp("three");
    let (nodes, ports) = servers(&root, &["a", "b", "c"]);
    let started = Instant::now();
    wait("every range on all three", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 3 && d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    eprintln!("replicated to three in {:?}", started.elapsed());
    let cluster = nodes[0].status().cluster;
    assert!(nodes.iter().all(|n| n.status().cluster == cluster));

    // Through each server, whichever leads.
    let mut c: Vec<_> = ports.iter().map(|&p| client(p)).collect();
    let put = |k: &[u8], v: &[u8]| Op::Put {
        key: k.to_vec(),
        value: v.to_vec(),
    };
    let get = |k: &[u8]| Op::Get { key: k.to_vec() };
    for (i, c) in c.iter_mut().enumerate() {
        let k = [0x01, i as u8];
        assert_eq!(c.kv(&put(&k, b"v"), 0).unwrap(), Reply::Done(None));
    }
    for c in &mut c {
        for i in 0..3u8 {
            assert_eq!(
                c.kv(&get(&[0x01, i]), 0).unwrap(),
                Reply::Done(Some(b"v".to_vec()))
            );
        }
    }
    let cas = |from: Option<&[u8]>, to: Option<&[u8]>| Op::Cas {
        key: vec![0x01, 0],
        from: from.map(<[u8]>::to_vec),
        to: to.map(<[u8]>::to_vec),
    };
    assert_eq!(
        c[1].kv(&cas(Some(b"x"), Some(b"w")), 0).unwrap(),
        Reply::Done(Some(b"v".to_vec())),
        "not swapped: it held v"
    );
    assert_eq!(
        c[2].kv(&cas(Some(b"v"), Some(b"w")), 0).unwrap(),
        Reply::Done(Some(b"v".to_vec()))
    );
    assert_eq!(
        c[0].kv(&Op::Delete { key: vec![0x01, 0] }, 0).unwrap(),
        Reply::Done(Some(b"w".to_vec()))
    );
    assert_eq!(c[1].kv(&get(&[0x01, 0]), 0).unwrap(), Reply::Done(None));
    // The cluster's own keys are not the clients'.
    let e = c[0].kv(&put(&[0x00, 0x28, 0x01], b"x"), 0).unwrap_err();
    assert!(e.to_string().contains("0x01"), "{e}");
    // A server with no ranges says so.
    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = plain.local_addr().unwrap().port();
    let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
    std::thread::spawn(move || nucleus_server::serve(plain, kv, Config::default()));
    let e = client(port).kv(&get(&[1]), 0).unwrap_err();
    assert!(e.to_string().contains("no node"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Servers started on 127.0.0.1, the first one the cluster's first node,
/// the others joining by its address; each with its node and port.
fn servers(root: &std::path::Path, zones: &[&str]) -> (Vec<Arc<KvNode>>, Vec<u16>) {
    let listeners: Vec<TcpListener> = zones
        .iter()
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
        &format!("zone={}", zones[0]),
        3,
        timestamps_source("oracle").unwrap(),
    )
    .unwrap();
    let mut nodes = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let peer = nucleus_client::Config {
            password: Some("nucleus".into()),
            ..Default::default()
        };
        let mut c = KvConfig::new(root.join(format!("n{i}")), address(i), peer);
        c.locality = format!("zone={}", zones[i]);
        if i > 0 {
            c.join = vec![address(0)];
        }
        let node = KvNode::start(c).unwrap();
        nodes.push(Arc::clone(&node));
        let config = Config {
            kvnode: Some(node),
            ..Config::default()
        };
        let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    }
    (nodes, ports)
}

/// A node decommissioned: its replicas move to the fourth node, it is
/// recorded gone, what was written is still served; the node, told it is
/// gone, holds nothing.
#[test]
fn a_node_decommissioned_leaves() {
    use nucleus_raft::driver::{NodeState, Request};
    let root = temp("decommission");
    let (nodes, ports) = servers(&root, &["a", "b", "c", "d"]);
    wait("every range on three of four", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 4 && d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    let mut c = client(ports[3]);
    for i in 0..20u8 {
        let op = Op::Put {
            key: vec![0x01, i],
            value: vec![i],
        };
        assert_eq!(c.kv(&op, 0).unwrap(), Reply::Done(None));
    }
    // The first node goes: it joined by no address — told it is gone
    // only if it finds the driver moved off it through the directory
    // (found so: it never did, at first).  It holds a range's voter at
    // least (every one, unless the replicas were evened out first — a
    // slow runner: Windows CI).
    let d = nodes[0].status().directory.unwrap();
    let leaving = 0;
    let id = nodes[leaving].id();
    assert!(d.ranges.iter().any(|r| r.voters.contains(&id)));
    let started = Instant::now();
    // (Asked until a node runs the driver: on a slow runner it may be
    // moving just then — Windows CI.)
    wait("the decommission asked", || {
        nodes.iter().any(|n| n.ask(Request::Decommission(id)))
    });
    let gone = |n: &Arc<KvNode>| {
        n.status().directory.is_some_and(|d| {
            d.nodes
                .iter()
                .any(|(m, r)| *m == id && r.state == NodeState::Gone)
                && d.ranges
                    .iter()
                    .all(|r| r.voters.len() == 3 && !r.voters.contains(&id))
        })
    };
    wait("the node gone", || {
        nodes
            .iter()
            .enumerate()
            .all(|(i, n)| i == leaving || gone(n))
    });
    eprintln!("decommissioned in {:?}", started.elapsed());
    for (i, &port) in ports.iter().enumerate() {
        if i == leaving {
            continue;
        }
        let mut c = client(port);
        for k in 0..20u8 {
            let op = Op::Get { key: vec![0x01, k] };
            assert_eq!(c.kv(&op, 0).unwrap(), Reply::Done(Some(vec![k])));
        }
    }
    // Told it is gone, it lets every member go.
    wait("the node left", || {
        let s = nodes[leaving].status();
        s.left && s.groups.is_empty()
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// A node stopping hands its leaderships to the others first (PLAN.md
/// §M29 U5: none of its ranges waits out an election while it is down,
/// as for an upgrade, node by node); the store goes on serving, and
/// every node says its build and the cluster's level.
#[test]
fn a_node_stopping_hands_its_leaderships_over() {
    use nucleus_raft::Role;
    let root = temp("leave");
    let (nodes, ports) = servers(&root, &["a", "b", "c"]);
    let leads = |n: &Arc<KvNode>| {
        n.status()
            .groups
            .iter()
            .filter(|(_, r)| *r == Role::Leader)
            .count()
    };
    wait("every range on three, the first node leading one", || {
        nodes[0]
            .status()
            .directory
            .is_some_and(|d| d.ranges.iter().all(|r| r.voters.len() == 3))
            && leads(&nodes[0]) > 0
    });
    // Every node's build said, the cluster's level told.
    wait("the builds said and the level told", || {
        nodes.iter().all(|n| {
            let s = n.status();
            s.level == nucleus_storage::compat::CLUSTER_LEVEL
                && s.directory.is_some_and(|d| {
                    d.nodes.iter().all(|(_, r)| {
                        r.build.release == nucleus_storage::compat::this_release()
                            && r.build.reads == nucleus_storage::compat::CLUSTER_LEVEL
                    })
                })
        })
    });
    let started = Instant::now();
    assert_eq!(nodes[0].leave(Duration::from_secs(10)), 0);
    eprintln!("leaderships handed over in {:?}", started.elapsed());
    nodes[0].stop();
    let mut c = client(ports[1]);
    let op = Op::Put {
        key: vec![0x01, 7],
        value: vec![7],
    };
    assert_eq!(c.kv(&op, 0).unwrap(), Reply::Done(None));
    let _ = std::fs::remove_dir_all(&root);
}
