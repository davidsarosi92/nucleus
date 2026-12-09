// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL on a cluster (PLAN.md §M21 T7): three servers in one process on
//! 127.0.0.1 make one cluster; each serves SQL on the cluster's ranges
//! (`ClusterKv`) on a port of its own, so a table made through one is
//! read through another, and transfers between accounts run by clients
//! of every server at once keep the total — serializable transactions
//! across ranges led by different nodes.  The nodes' own traffic goes
//! to their node ports, whose logins do not need the cluster.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::Value;
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::Config;
use nucleus_server::clusterkv::ClusterKv;
use nucleus_server::kvnode::{KvConfig, KvNode, init, timestamps_source};

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-csql-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn client(port: u16) -> nucleus_client::Client {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        read_timeout: Some(Duration::from_secs(60)),
        ..Default::default()
    })
    .unwrap()
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in 60 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Three servers of one cluster, timestamps from `source`, each serving
/// SQL on the cluster's ranges on a port of its own (the ports given);
/// every range on all three.
fn servers(root: &std::path::Path, source: &str) -> (Vec<Arc<KvNode>>, Vec<u16>) {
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
    let mut sql_ports = Vec::new();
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
        // The node's port: its logins on the server's own store.
        let local: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        let config = Config {
            kvnode: Some(Arc::clone(&node)),
            ..Config::default()
        };
        std::thread::spawn(move || nucleus_server::serve(listener, local, config));
        // SQL on the cluster.
        let sql = TcpListener::bind("127.0.0.1:0").unwrap();
        sql_ports.push(sql.local_addr().unwrap().port());
        let kv: Arc<dyn Kv> = Arc::new(ClusterKv::new(Arc::clone(&node)).unwrap());
        let config = Config {
            kvnode: Some(node),
            ..Config::default()
        };
        std::thread::spawn(move || nucleus_server::serve(sql, kv, config));
    }
    wait("every range on all three", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.nodes.len() == 3 && d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    (nodes, sql_ports)
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::Integer(n) => i64::from(*n),
        Value::SmallInt(n) => i64::from(*n),
        other => panic!("not an integer: {other:?}"),
    }
}

/// Runs `sql` until it commits (a conflict, or no leader reached yet,
/// tried again a while).
fn run(c: &mut nucleus_client::Client, sql: &str) {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        match c.execute(sql, &[]) {
            Ok(_) => return,
            Err(e) => {
                if std::env::var("NUCLEUS_CSQL_TRACE").is_ok() {
                    eprintln!("retry: {e}");
                }
                assert!(Instant::now() < until, "{sql}: {e}");
                let _ = c.execute("ROLLBACK", &[]);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn check(source: &str) {
    let root = temp(source.split(':').next().unwrap_or(source));
    let (_nodes, ports) = servers(&root, source);
    let mut a = client(ports[0]);
    run(
        &mut a,
        "CREATE TABLE accounts (id INT PRIMARY KEY, balance INT NOT NULL)",
    );
    const N: i64 = 8;
    const EACH: i64 = 100;
    for id in 0..N {
        run(
            &mut a,
            &format!("INSERT INTO accounts VALUES ({id}, {EACH})"),
        );
    }
    // The table and its rows, read through the other servers.
    for &p in &ports[1..] {
        let mut c = client(p);
        let rows = c
            .rows("SELECT count(*), sum(balance) FROM accounts", &[])
            .unwrap();
        assert_eq!(
            (int(&rows[0][0]), int(&rows[0][1])),
            (N, N * EACH),
            "through port {p}"
        );
    }
    // Transfers by clients of every server at once.
    let started = Instant::now();
    let n: usize = std::env::var("NUCLEUS_CSQL_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let workers: Vec<_> = (0..n)
        .map(|w| {
            let port = ports[w % 3];
            std::thread::spawn(move || {
                let mut c = client(port);
                let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ w as u64;
                let mut done = 0;
                for _ in 0..15 {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let from = (seed >> 33) as i64 % N;
                    let to = (from + 1 + (seed >> 40) as i64 % (N - 1)) % N;
                    let amount = 1 + (seed >> 50) as i64 % 10;
                    run(
                        &mut c,
                        &format!(
                            "BEGIN; \
                             UPDATE accounts SET balance = balance - {amount} WHERE id = {from}; \
                             UPDATE accounts SET balance = balance + {amount} WHERE id = {to}; \
                             COMMIT"
                        ),
                    );
                    done += 1;
                }
                done
            })
        })
        .collect();
    let transfers: i64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
    eprintln!("{source}: {transfers} transfers in {:?}", started.elapsed());
    for &p in &ports {
        let mut c = client(p);
        let rows = c
            .rows("SELECT count(*), sum(balance) FROM accounts", &[])
            .unwrap();
        assert_eq!(
            (int(&rows[0][0]), int(&rows[0][1])),
            (N, N * EACH),
            "the total, through port {p}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sql_on_a_cluster_with_the_oracle() {
    check("oracle");
}

#[test]
fn sql_on_a_cluster_with_hybrid_clocks() {
    check("hlc");
}

/// The catalog cached on each server (§M22 Q0): a change made through one
/// server is seen at once through another whose session cached it — a
/// column added, a table dropped and made again.
#[test]
fn a_catalog_change_is_seen_through_every_server() {
    let root = temp("catalog");
    let (_nodes, ports) = servers(&root, "oracle");
    let (mut a, mut b) = (client(ports[0]), client(ports[1]));
    run(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    run(&mut a, "INSERT INTO t VALUES (1, 10)");
    // Cached by `a`'s session (read twice).
    for _ in 0..2 {
        let rows = a.rows("SELECT * FROM t", &[]).unwrap();
        assert_eq!(rows[0].len(), 2);
    }
    run(&mut b, "ALTER TABLE t ADD COLUMN note TEXT");
    let rows = a.rows("SELECT * FROM t", &[]).unwrap();
    assert_eq!(
        rows[0].len(),
        3,
        "the added column seen through the other server"
    );
    run(&mut b, "DROP TABLE t");
    assert!(a.rows("SELECT * FROM t", &[]).is_err(), "the dropped table");
    run(
        &mut b,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, c INT)",
    );
    run(&mut b, "INSERT INTO t VALUES (1, 2, 3, 4)");
    let rows = a.rows("SELECT * FROM t", &[]).unwrap();
    assert_eq!((rows.len(), rows[0].len()), (1, 4), "the table made again");
    let _ = std::fs::remove_dir_all(&root);
}
