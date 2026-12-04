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
use nucleus_server::kvnode::{KvConfig, KvNode, init};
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
    let listeners: Vec<TcpListener> = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let ports: Vec<u16> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect();
    let address = |i: usize| format!("127.0.0.1:{}", ports[i]);
    init(&root.join("n0"), &address(0), "zone=a", 3).unwrap();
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
        let config = Config {
            kvnode: Some(node),
            ..Config::default()
        };
        let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    }
    let started = Instant::now();
    wait("every range on all three", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 3 && d.ranges.iter().all(|(_, v)| v.len() == 3))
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
