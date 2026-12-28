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
use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_raft::driver::Request;
use nucleus_server::Config;
use nucleus_server::clusterkv::ClusterKv;
use nucleus_server::kvnode::{KvConfig, KvNode, init, timestamps_source};

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-csql-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A client of the server at `port` — its login tried again a while, as
/// [`run`] tries a statement: a login is a commit on the cluster (its
/// audit record), which a slow runner's busy cluster may not reach in
/// time (Windows CI: `58030` while six clients made transfers).
fn client(port: u16) -> nucleus_client::Client {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        match nucleus_client::Client::connect(nucleus_client::Config {
            host: "127.0.0.1".into(),
            port,
            password: Some("nucleus".into()),
            read_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        }) {
            Ok(c) => return c,
            Err(e) => {
                assert!(Instant::now() < until, "a login at port {port}: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in 60 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A test's three nodes: one test's at a time in the process (a cluster
/// is three nodes' Raft rounds every tick; eleven at once outran CI's few
/// cores), stopped when the test ends.
struct Nodes {
    nodes: Vec<Arc<KvNode>>,
    _one: std::sync::MutexGuard<'static, ()>,
}

impl std::ops::Deref for Nodes {
    type Target = Vec<Arc<KvNode>>;
    fn deref(&self) -> &Vec<Arc<KvNode>> {
        &self.nodes
    }
}

impl Drop for Nodes {
    fn drop(&mut self) {
        for n in &self.nodes {
            n.stop();
        }
    }
}

fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Three servers of one cluster, timestamps from `source`, each serving
/// SQL on the cluster's ranges on a port of its own (the ports given);
/// every range on all three.
fn servers(root: &std::path::Path, source: &str) -> (Nodes, Vec<u16>) {
    servers_played(root, source, None)
}

/// [`servers`], keeping versions written over for `history`.
fn servers_keeping(root: &std::path::Path, source: &str, history: Duration) -> (Nodes, Vec<u16>) {
    servers_with(root, source, &|_, c| c.history = history)
}

/// [`servers`], the third node playing another release, if one is given.
fn servers_played(
    root: &std::path::Path,
    source: &str,
    played: Option<(u64, u32)>,
) -> (Nodes, Vec<u16>) {
    servers_with(root, source, &|i, c| {
        if i == 2 {
            c.played = played;
        }
    })
}

/// [`servers`], each node's configuration as `with` leaves it.
fn servers_with(
    root: &std::path::Path,
    source: &str,
    with: &dyn Fn(usize, &mut KvConfig),
) -> (Nodes, Vec<u16>) {
    let one = one_at_a_time();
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
        with(i, &mut c);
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
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = nodes.iter().map(Arc::downgrade).collect();
    let nodes = Nodes { nodes, _one: one };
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

/// The nodes of the test that runs, for [`tell`].
static RUNNING: std::sync::Mutex<Vec<std::sync::Weak<KvNode>>> = std::sync::Mutex::new(Vec::new());

/// What each node knows of its cluster, printed: a statement took so long
/// that something stood still, and a CI log alone would not say what.
fn tell(sql: &str, took: Duration) {
    eprintln!("{took:?}: {sql}");
    for n in RUNNING.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if let Some(n) = n.upgrade() {
            eprintln!("  node {}: {:?}", n.id(), n.status());
        }
    }
}

/// Runs `sql` until it commits (a conflict, or no leader reached yet,
/// tried again a while).  How often it was tried again though it may have
/// committed (`40003`): a statement that adds may then have added twice.
fn run(c: &mut nucleus_client::Client, sql: &str) -> i64 {
    let until = Instant::now() + Duration::from_secs(60);
    let mut unknown = 0;
    loop {
        let began = Instant::now();
        let ran = c.execute(sql, &[]);
        if began.elapsed() > Duration::from_secs(15) {
            tell(sql, began.elapsed());
        }
        match ran {
            Ok(_) => return unknown,
            Err(e) => {
                if matches!(&e, nucleus_client::Error::Server(s) if s.code == "40003") {
                    unknown += 1;
                }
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

/// While its nodes run different releases, a cluster takes no schema
/// change (PLAN.md §M29 U5: nodes of two releases would read a catalog
/// one of them wrote); a statement that changes no schema runs.
#[test]
fn a_schema_change_waits_while_releases_are_mixed() {
    let root = temp("mixed");
    let release = nucleus_storage::compat::this_release();
    let (nodes, ports) = servers_played(
        &root,
        "oracle",
        Some((release + 1, nucleus_storage::compat::CLUSTER_LEVEL)),
    );
    let mut a = client(ports[0]);
    wait("the releases heard", || nodes[0].status().mixed);
    let e = a
        .execute("CREATE TABLE t (id INT PRIMARY KEY)", &[])
        .unwrap_err();
    assert!(e.to_string().contains("upgrade"), "{e}");
    assert_eq!(int(&a.rows("SELECT 1 + 1", &[]).unwrap()[0][0]), 2);
    drop(nodes);
    let _ = std::fs::remove_dir_all(&root);
}

/// A scan's conditions run on the ranges (§M22 Q1) answer as the executor
/// alone does: each query against the same query over a subquery the
/// conditions cannot reach (`OFFSET 0`) — constants and parameters,
/// operators, `LIKE`, `IN`, `CASE`, built-in functions, `NULL`s, an error
/// raised the same, an enum's column (not sent), a transaction's own
/// writes, and a table whose columns were dropped and added (not sent).
#[test]
fn a_scans_conditions_run_on_the_ranges_as_on_one_server() {
    let root = temp("fragments");
    let (_nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(&mut c, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
    run(
        &mut c,
        "CREATE TABLE f (id INT PRIMARY KEY, i INT, t TEXT, r REAL, b BOOL, m mood, pad TEXT)",
    );
    run(
        &mut c,
        "INSERT INTO f SELECT g, CASE WHEN g % 17 = 0 THEN NULL ELSE g END, \
         CASE WHEN g % 13 = 0 THEN NULL ELSE 'x' || g END, g * 0.75, g % 2 = 0, \
         (ARRAY['sad', 'ok', 'happy'])[g % 3 + 1]::mood, repeat('p', 50) \
         FROM generate_series(1, 500) g",
    );
    run(&mut c, "CREATE TABLE g (id INT PRIMARY KEY, x INT, v INT)");
    run(
        &mut c,
        "INSERT INTO g SELECT g, g, g % 7 FROM generate_series(1, 200) g",
    );
    run(&mut c, "ALTER TABLE g DROP COLUMN x");
    run(&mut c, "ALTER TABLE g ADD COLUMN y INT DEFAULT 5");
    let same = |c: &mut nucleus_client::Client,
                select: &str,
                table: &str,
                cond: &str,
                params: &[Value]| {
        let direct = format!("{select} FROM {table} WHERE {cond}");
        let apart = format!("{select} FROM (SELECT * FROM {table} OFFSET 0) s WHERE {cond}");
        let a = c.rows(&direct, params).map_err(|e| e.to_string());
        let b = c.rows(&apart, params).map_err(|e| e.to_string());
        match (&a, &b) {
            (Ok(x), Ok(y)) => assert_eq!(format!("{x:?}"), format!("{y:?}"), "{direct}"),
            (Err(_), Err(_)) => {}
            _ => panic!("{direct}: {a:?} against {b:?}"),
        }
        a.is_ok()
    };
    let before = nucleus_sql::fragment::counts();
    for (select, cond) in [
        ("SELECT id", "i < 100 ORDER BY id"),
        ("SELECT id, t", "t LIKE 'x1%' ORDER BY id"),
        ("SELECT count(*)", "i IN (1, 2, 3, 500) OR t IS NULL"),
        (
            "SELECT id",
            "CASE WHEN b THEN i ELSE -i END > 400 ORDER BY id",
        ),
        (
            "SELECT id",
            "lower(upper(t)) = 'x12' OR length(t) = 2 ORDER BY id",
        ),
        (
            "SELECT id, r",
            "abs(i - 250) < 3 AND r * 2 > 300.5 ORDER BY id",
        ),
        ("SELECT id", "i IS NULL AND NOT b ORDER BY id"),
        ("SELECT sum(i)", "m = 'happy'"),
        ("SELECT count(*)", "m = 'happy' AND i > 250"),
        ("SELECT id", "t ~ '^x4[0-9]$' ORDER BY id"),
    ] {
        assert!(same(&mut c, select, "f", cond, &[]), "{select} … {cond}");
    }
    assert!(same(
        &mut c,
        "SELECT id",
        "f",
        "i = $1 OR t = $2 ORDER BY id",
        &[Value::Int(7), Value::Text("x9".into())]
    ));
    // An error the same, wherever the condition runs.
    assert!(!same(&mut c, "SELECT id", "f", "100 / (i - 250) > 1", &[]));
    // A table whose stored rows are not its columns': read as before.
    assert!(same(
        &mut c,
        "SELECT id, y",
        "g",
        "y = 5 AND v = 3 ORDER BY id",
        &[]
    ));
    let after = nucleus_sql::fragment::counts();
    assert!(
        after.0 > before.0 && after.1 < after.0 - before.0 + before.1,
        "the ranges ran the conditions: {before:?} → {after:?}"
    );
    // A transaction's own writes among the rows the ranges narrowed.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("UPDATE f SET i = 1000 WHERE id = 3", &[])
        .unwrap();
    c.execute("DELETE FROM f WHERE id = 5", &[]).unwrap();
    c.execute("INSERT INTO f (id, i, t) VALUES (900, 1000, 'new')", &[])
        .unwrap();
    let rows = c
        .rows("SELECT id FROM f WHERE i = 1000 ORDER BY id", &[])
        .unwrap();
    assert_eq!(
        rows.iter().map(|r| int(&r[0])).collect::<Vec<_>>(),
        [3, 900]
    );
    let rows = c.rows("SELECT count(*) FROM f WHERE i < 10", &[]).unwrap();
    // 1…9 but the 3 now 1,000 and the 5 deleted.
    assert_eq!(int(&rows[0][0]), 7);
    c.execute("ROLLBACK", &[]).unwrap();
    let rows = c.rows("SELECT count(*) FROM f WHERE i < 10", &[]).unwrap();
    assert_eq!(int(&rows[0][0]), 9);
    let _ = std::fs::remove_dir_all(&root);
}

/// A transaction scanning more of its own writes than a page holds: the
/// pages go on after the last row given, none read twice (found reading
/// §M22 Q1: the coordinator went on from a stored key, not a client
/// key).
#[test]
fn a_scan_over_more_own_writes_than_a_page() {
    let root = temp("own-writes");
    let (_nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(&mut c, "CREATE TABLE w (id INT PRIMARY KEY, v INT)");
    run(
        &mut c,
        "INSERT INTO w SELECT g, g FROM generate_series(1, 100) g",
    );
    c.execute("BEGIN", &[]).unwrap();
    c.execute(
        "INSERT INTO w SELECT g, g FROM generate_series(101, 1000) g",
        &[],
    )
    .unwrap();
    let rows = c.rows("SELECT count(*), sum(v) FROM w", &[]).unwrap();
    assert_eq!((int(&rows[0][0]), int(&rows[0][1])), (1000, 500_500));
    let rows = c
        .rows("SELECT count(*) FROM w WHERE v % 2 = 0", &[])
        .unwrap();
    assert_eq!(int(&rows[0][0]), 500);
    c.execute("COMMIT", &[]).unwrap();
    let rows = c.rows("SELECT count(*), sum(v) FROM w", &[]).unwrap();
    assert_eq!((int(&rows[0][0]), int(&rows[0][1])), (1000, 500_500));
    let _ = std::fs::remove_dir_all(&root);
}

/// The cluster's keys cut into `parts` ranges of about equal size.
fn cut(nodes: &[Arc<KvNode>], parts: usize) {
    let kv = ClusterKv::new(Arc::clone(&nodes[0])).unwrap();
    let t = kv.begin(TxnOptions::read_only()).unwrap();
    let keys: Vec<Vec<u8>> = t
        .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    drop(t);
    let directory = || nodes[0].status().directory.unwrap();
    for p in 1..parts {
        let mut k = vec![0x01];
        k.extend_from_slice(&keys[keys.len() * p / parts]);
        // Asked again now and then: the driver passes a split over while
        // the range's members change (the last split's new range filling).
        let mut asked = Instant::now() - Duration::from_secs(10);
        wait("the split done", || {
            if asked.elapsed() >= Duration::from_secs(2) {
                asked = Instant::now();
                let range = directory().range_of(&k).unwrap().desc.id;
                nodes.iter().any(|n| {
                    n.ask(Request::Split {
                        range,
                        at: k.clone(),
                    })
                });
            }
            directory().range_of(&k).is_some_and(|r| r.desc.start == k)
        });
    }
    // Settled before the test reads: each range with all its voters and a
    // leader leading it (a range just split fills its new members, its
    // leadership perhaps moved to even them out — CI's slow runners read
    // one before and waited past a call's time).
    let replicas = nodes.len().min(3);
    wait("the ranges settled", || {
        directory().ranges.iter().all(|r| {
            r.voters.len() == replicas
                && r.leader.is_some_and(|l| {
                    nodes.iter().any(|n| {
                        let s = n.status();
                        s.node == l
                            && s.groups.iter().any(|(g, role)| {
                                *g == r.desc.id && *role == nucleus_raft::Role::Leader
                            })
                    })
                })
        })
    });
}

/// Aggregates run on the ranges (§M22 Q2) answer as the executor's own:
/// each query against the same over `OFFSET 0`, which the ranges do not
/// aggregate — groups of every kind, NULLs, conditions, parameters, no
/// rows, more groups than a page holds, errors, an aggregate a node does
/// not run, and a transaction's own writes.
#[test]
fn aggregates_run_on_the_ranges_as_on_one_server() {
    let root = temp("aggregates");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(&mut c, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
    run(
        &mut c,
        "CREATE TABLE a (id INT PRIMARY KEY, i INT, t TEXT, r REAL, n NUMERIC, \
         b BOOL, m mood, d DATE)",
    );
    // (A thousand rows a statement: a transaction's deadline holds with
    // the other tests' clusters running beside it.)
    for from in (1..=10_000).step_by(1000) {
        run(
            &mut c,
            &format!(
                "INSERT INTO a SELECT g, CASE WHEN g % 17 = 0 THEN NULL ELSE g % 50 END, \
                 CASE WHEN g % 13 = 0 THEN NULL ELSE 'x' || (g % 7) END, g * 0.25, g * 1.5, \
                 g % 3 = 0, (ARRAY['sad', 'ok', 'happy'])[g % 3 + 1]::mood, \
                 DATE '2026-01-01' + g % 40 \
                 FROM generate_series({from}, {}) g",
                from + 999
            ),
        );
    }
    // Two ranges of 5,000 rows: more groups than a page holds in each.
    cut(&nodes, 2);
    let same = |c: &mut nucleus_client::Client, sql: &str, params: &[Value]| {
        let direct = sql.replace("{a}", "a");
        let apart = sql.replace("{a}", "(SELECT * FROM a OFFSET 0) s");
        let x = c.rows(&direct, params).map_err(|e| e.to_string());
        let y = c.rows(&apart, params).map_err(|e| e.to_string());
        match (&x, &y) {
            (Ok(p), Ok(q)) => assert_eq!(format!("{p:?}"), format!("{q:?}"), "{direct}"),
            (Err(p), Err(q)) => assert_eq!(p, q, "{direct}"),
            _ => panic!("{direct}: {x:?} against {y:?}"),
        }
        x.is_ok()
    };
    let before = nucleus_sql::fragment::combined();
    for sql in [
        "SELECT count(*) FROM {a}",
        "SELECT count(*), count(i), sum(i), min(i), max(i), avg(i) FROM {a}",
        "SELECT sum(r), avg(r), sum(n), avg(n), min(t), max(t), min(d), max(d) FROM {a}",
        "SELECT bool_and(b), bool_or(b), count(t) FROM {a}",
        "SELECT i, count(*), sum(r) FROM {a} GROUP BY i ORDER BY i",
        "SELECT t, count(*), max(id) FROM {a} GROUP BY t ORDER BY t",
        "SELECT i % 5, t, count(*) FROM {a} WHERE id > 1000 GROUP BY i % 5, t ORDER BY 1, 2",
        "SELECT d, sum(n) FROM {a} WHERE i IS NULL OR t LIKE 'x3%' GROUP BY d ORDER BY d",
        "SELECT count(*), sum(i) FROM {a} WHERE id < 0",
        "SELECT i, count(*) FROM {a} WHERE id < 0 GROUP BY i",
        "SELECT b, count(*) FROM {a} WHERE id BETWEEN 1500 AND 4500 GROUP BY b ORDER BY b",
        // More groups than a page holds.
        "SELECT id % 5000, count(*), sum(i) FROM {a} GROUP BY id % 5000 ORDER BY 1",
        "SELECT count(*) FROM (SELECT id FROM {a} GROUP BY id) z",
        // Grouped by an enum: the executor's (a node has no labels).
        "SELECT m, count(*) FROM {a} GROUP BY m ORDER BY m",
        // Groups in the order their first rows come, as one pass has them.
        "SELECT t, count(*) FROM {a} GROUP BY t",
        // Over a projection.
        "SELECT k, sum(v) FROM (SELECT i + 1 AS k, id * 2 AS v FROM {a} WHERE b) z \
         GROUP BY k ORDER BY k",
        "SELECT string_agg(t, ',') FROM {a} WHERE id < 40",
        "SELECT array_agg(id) FROM {a} WHERE id < 30 AND t IS NOT NULL",
    ] {
        assert!(same(&mut c, sql, &[]), "{sql}");
    }
    assert!(same(
        &mut c,
        "SELECT t, sum(i) FROM {a} WHERE i > $1 AND t <> $2 GROUP BY t ORDER BY t",
        &[Value::Int(20), Value::Text("x3".into())]
    ));
    // An error the same, wherever the aggregate runs.
    assert!(!same(&mut c, "SELECT sum(100 / (i - 25)) FROM {a}", &[]));
    assert!(!same(
        &mut c,
        "SELECT t, max(1 / (id - 4000)) FROM {a} GROUP BY t",
        &[]
    ));
    let after = nucleus_sql::fragment::combined();
    assert!(
        after > before + 10,
        "the ranges aggregated: {before} → {after}"
    );
    // A DISTINCT's repeats and the rows past a top-N passed over on the
    // ranges (ties: only the sort's values compared).
    let passed = nucleus_sql::fragment::passed_over_rows();
    for sql in [
        "SELECT DISTINCT t FROM {a} ORDER BY t",
        "SELECT DISTINCT i % 7, b FROM {a} WHERE id > 100 ORDER BY 1, 2",
        "SELECT DISTINCT t FROM {a}",
        "SELECT DISTINCT d + 1 FROM {a} WHERE t IS NOT NULL ORDER BY 1",
        "SELECT id, i FROM {a} ORDER BY i DESC NULLS LAST, id LIMIT 12",
        "SELECT id FROM {a} ORDER BY r DESC LIMIT 5",
        "SELECT i FROM {a} ORDER BY i LIMIT 7",
        "SELECT i FROM {a} ORDER BY i NULLS FIRST LIMIT 30",
        "SELECT t FROM {a} ORDER BY t DESC LIMIT 20 OFFSET 990",
        "SELECT id FROM {a} WHERE b ORDER BY id % 1000, id LIMIT 9",
        "SELECT id FROM {a} ORDER BY id LIMIT 0",
        "SELECT id * 2 FROM {a} WHERE t LIKE 'x1%' ORDER BY 1 DESC LIMIT 3",
    ] {
        assert!(same(&mut c, sql, &[]), "{sql}");
    }
    assert!(!same(&mut c, "SELECT DISTINCT 1 / (i - 30) FROM {a}", &[]));
    assert!(!same(
        &mut c,
        "SELECT id FROM {a} ORDER BY 1 / (id - 9000) LIMIT 3",
        &[]
    ));
    let passed = nucleus_sql::fragment::passed_over_rows() - passed;
    assert!(passed > 50_000, "rows passed over on the ranges: {passed}");
    // A transaction's own writes: aggregated here.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("UPDATE a SET i = 1000 WHERE id = 3", &[])
        .unwrap();
    c.execute("DELETE FROM a WHERE id = 5", &[]).unwrap();
    c.execute("INSERT INTO a (id, i, t) VALUES (20000, 7, 'new')", &[])
        .unwrap();
    assert!(same(
        &mut c,
        "SELECT count(*), sum(i), max(i) FROM {a}",
        &[]
    ));
    assert!(same(
        &mut c,
        "SELECT t, count(*) FROM {a} GROUP BY t ORDER BY t",
        &[]
    ));
    c.execute("COMMIT", &[]).unwrap();
    let rows = c
        .rows("SELECT count(*), sum(i), max(i) FROM a", &[])
        .unwrap();
    assert_eq!((int(&rows[0][0]), int(&rows[0][2])), (10000, 1000));
    let _ = std::fs::remove_dir_all(&root);
}

/// A hash join's key filters run on the ranges (§M22 Q3): the probe
/// side's rows no key of the hashed side matches passed over where they
/// are kept — each query against the same over `OFFSET 0`, whose scan
/// has no key filter.
#[test]
fn a_hash_joins_key_filters_run_on_the_ranges() {
    let root = temp("key-filters");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(
        &mut c,
        "CREATE TABLE big (id INT PRIMARY KEY, k INT, v INT, t TEXT)",
    );
    for from in (1..=8000).step_by(1000) {
        run(
            &mut c,
            &format!(
                "INSERT INTO big SELECT g, g % 400, g % 13, 'x' || (g % 5) \
                 FROM generate_series({from}, {}) g",
                from + 999
            ),
        );
    }
    run(
        &mut c,
        "CREATE TABLE small (id INT PRIMARY KEY, k INT, w INT)",
    );
    run(
        &mut c,
        "INSERT INTO small SELECT g, g * 7 % 400, g % 3 FROM generate_series(1, 300) g",
    );
    cut(&nodes, 3);
    let same = |c: &mut nucleus_client::Client, sql: &str| {
        let direct = sql.replace("{big}", "big");
        let apart = sql.replace("{big}", "(SELECT * FROM big OFFSET 0)");
        let x = c.rows(&direct, &[]).map_err(|e| e.to_string());
        let y = c.rows(&apart, &[]).map_err(|e| e.to_string());
        assert!(x.is_ok(), "{direct}: {x:?}");
        assert_eq!(format!("{x:?}"), format!("{y:?}"), "{direct}");
    };
    let before = nucleus_sql::fragment::keyed_out_rows();
    for sql in [
        // A few keys (a list).
        "SELECT count(*), sum(b.v) FROM {big} b JOIN small s ON b.k = s.k WHERE s.id < 5",
        "SELECT b.id, s.id FROM {big} b JOIN small s ON b.id = s.id * 20 \
         WHERE s.w = 1 ORDER BY 1, 2",
        // Many keys (a Bloom filter).
        "SELECT count(*), sum(b.v) FROM {big} b JOIN small s ON b.id = s.id * 3 WHERE s.w <> 2",
        "SELECT count(*) FROM {big} b WHERE b.id IN (SELECT id * 11 FROM small WHERE w = 0)",
        // With the probe side's own conditions.
        "SELECT b.t, count(*) FROM {big} b JOIN small s ON b.k = s.k \
         WHERE s.w = 2 AND b.v > 3 GROUP BY b.t ORDER BY b.t",
    ] {
        same(&mut c, sql);
    }
    let keyed = nucleus_sql::fragment::keyed_out_rows() - before;
    assert!(keyed > 10_000, "rows passed over on the ranges: {keyed}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A lookup join's reads by key go to the ranges at once (§M22 Q3): a
/// batch's keys a command a range — each query against the same over
/// `OFFSET 0`, which is hashed instead; inner, left, semi and anti joins,
/// keys found and not, the right side's own conditions, and a
/// transaction's own writes among the rows read.
#[test]
fn a_lookup_joins_reads_go_to_the_ranges_at_once() {
    let root = temp("lookups");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(
        &mut c,
        "CREATE TABLE big (id INT PRIMARY KEY, v INT, t TEXT)",
    );
    for from in (1..=6000).step_by(1000) {
        run(
            &mut c,
            &format!(
                "INSERT INTO big SELECT g, g % 13, 'x' || (g % 5) \
                 FROM generate_series({from}, {}) g",
                from + 999
            ),
        );
    }
    run(
        &mut c,
        "CREATE TABLE small (id INT PRIMARY KEY, ref INT, w INT)",
    );
    run(
        &mut c,
        "INSERT INTO small SELECT g, CASE WHEN g % 10 = 0 THEN g + 100000 ELSE g * 17 % 6000 + 1 END, \
         g % 4 FROM generate_series(1, 100) g",
    );
    cut(&nodes, 3);
    run(&mut c, "ANALYZE");
    let same = |c: &mut nucleus_client::Client, sql: &str| {
        let direct = sql.replace("{big}", "big");
        let plan = c.rows(&format!("EXPLAIN {direct}"), &[]).unwrap();
        assert!(
            format!("{plan:?}").contains("Index Nested Loop"),
            "{direct}: {plan:?}"
        );
        let apart = sql.replace("{big}", "(SELECT * FROM big OFFSET 0)");
        let x = c.rows(&direct, &[]).map_err(|e| e.to_string());
        let y = c.rows(&apart, &[]).map_err(|e| e.to_string());
        assert!(x.is_ok(), "{direct}: {x:?}");
        assert_eq!(format!("{x:?}"), format!("{y:?}"), "{direct}");
    };
    let queries = [
        "SELECT s.id, b.v, b.t FROM small s JOIN {big} b ON b.id = s.ref ORDER BY s.id",
        "SELECT s.id, b.v FROM small s LEFT JOIN {big} b ON b.id = s.ref \
         WHERE s.w = 1 ORDER BY s.id",
        "SELECT count(*), sum(b.v) FROM small s JOIN {big} b ON b.id = s.ref \
         WHERE b.t <> 'x3'",
        "SELECT s.id FROM small s WHERE EXISTS (SELECT 1 FROM {big} b WHERE b.id = s.ref) \
         AND s.w = 2 ORDER BY s.id",
        "SELECT s.id FROM small s WHERE NOT EXISTS (SELECT 1 FROM {big} b WHERE b.id = s.ref) \
         ORDER BY s.id",
    ];
    for sql in queries {
        same(&mut c, sql);
    }
    // A transaction's own writes among the rows a batch reads.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("UPDATE big SET v = 1000 WHERE id IN (18, 35)", &[])
        .unwrap();
    c.execute("DELETE FROM big WHERE id = 52", &[]).unwrap();
    c.execute("INSERT INTO big VALUES (100010, 77, 'new')", &[])
        .unwrap();
    for sql in queries {
        same(&mut c, sql);
    }
    c.execute("ROLLBACK", &[]).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// A lookup join by a prefix of the right side's primary key (TPC-H's
/// `lineitem` by `l_orderkey`) reads a batch of left rows' spans at once,
/// a range's in one command (§M22): the same rows as the hashed join,
/// with keys with no rows, several rows a key, the right side's own
/// conditions, and a transaction's own writes among the spans read.
#[test]
fn a_lookup_joins_prefix_spans_go_to_the_ranges_at_once() {
    let root = temp("prefix-lookups");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(
        &mut c,
        "CREATE TABLE item (o INT, n INT, v INT, PRIMARY KEY (o, n))",
    );
    // Order o has o % 4 items (none for a multiple of four).
    for from in (1..=6000).step_by(1000) {
        run(
            &mut c,
            &format!(
                "INSERT INTO item SELECT o, n, (o * 7 + n) % 11 \
                 FROM generate_series({from}, {}) o, generate_series(1, 3) n WHERE n <= o % 4",
                from + 999
            ),
        );
    }
    run(
        &mut c,
        "CREATE TABLE ord (id INT PRIMARY KEY, ref INT, w INT)",
    );
    run(
        &mut c,
        "INSERT INTO ord SELECT g, CASE WHEN g % 10 = 0 THEN g + 100000 ELSE g * 17 % 6000 + 1 END, \
         g % 4 FROM generate_series(1, 50) g",
    );
    cut(&nodes, 3);
    run(&mut c, "ANALYZE");
    let same = |c: &mut nucleus_client::Client, sql: &str| {
        let direct = sql.replace("{item}", "item");
        let plan = c.rows(&format!("EXPLAIN {direct}"), &[]).unwrap();
        let plan = format!("{plan:?}");
        assert!(
            plan.contains("Index Nested Loop") || plan.contains("or lookups"),
            "{direct}: {plan}"
        );
        let apart = sql.replace("{item}", "(SELECT * FROM item OFFSET 0)");
        let x = c.rows(&direct, &[]).map_err(|e| e.to_string());
        let y = c.rows(&apart, &[]).map_err(|e| e.to_string());
        assert!(x.is_ok(), "{direct}: {x:?}");
        assert_eq!(format!("{x:?}"), format!("{y:?}"), "{direct}");
    };
    let queries = [
        "SELECT s.id, i.n, i.v FROM ord s JOIN {item} i ON i.o = s.ref ORDER BY s.id, i.n",
        "SELECT s.id, i.n FROM ord s LEFT JOIN {item} i ON i.o = s.ref \
         WHERE s.w = 1 ORDER BY s.id, i.n",
        "SELECT count(*), sum(i.v) FROM ord s JOIN {item} i ON i.o = s.ref WHERE i.v > 3",
        "SELECT s.id FROM ord s WHERE EXISTS (SELECT 1 FROM {item} i WHERE i.o = s.ref AND i.v < 5) \
         ORDER BY s.id",
        "SELECT s.id FROM ord s WHERE NOT EXISTS (SELECT 1 FROM {item} i WHERE i.o = s.ref) \
         ORDER BY s.id",
    ];
    let before = nucleus_sql::exec::key_lookups();
    for sql in queries {
        same(&mut c, sql);
    }
    assert!(
        nucleus_sql::exec::key_lookups() > before,
        "no lookup read by key"
    );
    // A transaction's own writes among the spans a batch reads.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("UPDATE item SET v = 1000 WHERE o = 18", &[])
        .unwrap();
    c.execute("DELETE FROM item WHERE o = 35 AND n = 2", &[])
        .unwrap();
    c.execute("INSERT INTO item VALUES (52, 9, 77), (100010, 1, 5)", &[])
        .unwrap();
    for sql in queries {
        same(&mut c, sql);
    }
    c.execute("ROLLBACK", &[]).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// A lookup join through a secondary index (TPC-H's `orders` by
/// `o_custkey`) reads a batch of left rows' index spans at once, then
/// their rows at once — or none, where the entries hold the columns
/// wanted (§M22): the same rows as the hashed join, with keys with no
/// rows and several, the right side's own conditions, and a
/// transaction's own writes among the entries and rows read.
#[test]
fn a_lookup_joins_index_spans_go_to_the_ranges_at_once() {
    let root = temp("index-lookups");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(
        &mut c,
        "CREATE TABLE orders (id INT PRIMARY KEY, cust INT, v INT, t TEXT)",
    );
    // Customer c has c % 4 orders (none for a multiple of four).
    for from in (1..=6000).step_by(1000) {
        run(
            &mut c,
            &format!(
                "INSERT INTO orders SELECT c * 4 + n, c, (c * 7 + n) % 11, 'x' || n \
                 FROM generate_series({from}, {}) c, generate_series(1, 3) n WHERE n <= c % 4",
                from + 999
            ),
        );
    }
    run(&mut c, "CREATE INDEX orders_cust ON orders (cust)");
    run(
        &mut c,
        "CREATE TABLE cust (id INT PRIMARY KEY, ref INT, w INT)",
    );
    run(
        &mut c,
        "INSERT INTO cust SELECT g, CASE WHEN g % 10 = 0 THEN g + 100000 ELSE g * 17 % 6000 + 1 END, \
         g % 4 FROM generate_series(1, 50) g",
    );
    cut(&nodes, 3);
    run(&mut c, "ANALYZE");
    let same = |c: &mut nucleus_client::Client, sql: &str| {
        let direct = sql.replace("{orders}", "orders");
        let plan = format!("{:?}", c.rows(&format!("EXPLAIN {direct}"), &[]).unwrap());
        assert!(
            (plan.contains("Index Nested Loop") || plan.contains("or lookups"))
                && plan.contains("orders_cust"),
            "{direct}: {plan}"
        );
        let apart = sql.replace("{orders}", "(SELECT * FROM orders OFFSET 0)");
        let x = c.rows(&direct, &[]).map_err(|e| e.to_string());
        let y = c.rows(&apart, &[]).map_err(|e| e.to_string());
        assert!(x.is_ok(), "{direct}: {x:?}");
        assert_eq!(format!("{x:?}"), format!("{y:?}"), "{direct}");
    };
    let queries = [
        // The rows' columns: each entry's row read.
        "SELECT s.id, o.id, o.v, o.t FROM cust s JOIN {orders} o ON o.cust = s.ref ORDER BY s.id, o.id",
        "SELECT s.id, o.v FROM cust s LEFT JOIN {orders} o ON o.cust = s.ref \
         WHERE s.w = 1 ORDER BY s.id, o.v",
        "SELECT count(*), sum(o.v) FROM cust s JOIN {orders} o ON o.cust = s.ref WHERE o.v > 3",
        // The entries' columns alone: no row read.
        "SELECT s.id, o.id FROM cust s JOIN {orders} o ON o.cust = s.ref ORDER BY s.id, o.id",
        "SELECT s.id FROM cust s WHERE EXISTS (SELECT 1 FROM {orders} o WHERE o.cust = s.ref AND o.v < 5) \
         ORDER BY s.id",
        "SELECT s.id FROM cust s WHERE NOT EXISTS (SELECT 1 FROM {orders} o WHERE o.cust = s.ref) \
         ORDER BY s.id",
    ];
    for sql in queries {
        same(&mut c, sql);
    }
    // A transaction's own writes among the entries and rows read.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("UPDATE orders SET v = 1000 WHERE cust = 18", &[])
        .unwrap();
    c.execute("UPDATE orders SET cust = 52 WHERE id = 35 * 4 + 2", &[])
        .unwrap();
    c.execute("DELETE FROM orders WHERE id = 69 * 4 + 1", &[])
        .unwrap();
    c.execute(
        "INSERT INTO orders VALUES (900001, 52, 77, 'new'), (900002, 100010, 5, 'new')",
        &[],
    )
    .unwrap();
    for sql in queries {
        same(&mut c, sql);
    }
    c.execute("ROLLBACK", &[]).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// A login the server cannot check — the catalog's roles out of reach,
/// the cluster's nodes stopped — fails with why, not as a wrong password
/// (which the throttle would count against the user and the audit record
/// as refused): found by CI, where a cluster out of time told a client
/// its password was wrong.
#[test]
fn a_login_that_cannot_be_checked_is_not_refused() {
    let root = temp("unchecked");
    let (nodes, ports) = servers(&root, "oracle");
    // Logged in once while the cluster runs: the password is right.
    drop(client(ports[0]));
    for n in nodes.iter() {
        n.stop();
    }
    let started = Instant::now();
    let Err(e) = nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port: ports[1],
        password: Some("nucleus".into()),
        read_timeout: Some(Duration::from_secs(60)),
        ..Default::default()
    }) else {
        panic!("a login without the catalog");
    };
    let text = e.to_string();
    assert!(!text.contains("28P01"), "{text}");
    assert!(!text.contains("password authentication failed"), "{text}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

/// An insert's keys are looked at together (one read for a statement's
/// rows, every range's at once — not a round a row, past the deadline on
/// a slow host: found by CI on Windows); a key held already, or twice in
/// the statement, is still a duplicate, of the primary key or of a
/// unique index, and nothing of the statement stays.
#[test]
fn an_inserts_keys_are_looked_at_together() {
    let root = temp("put-new");
    let (nodes, ports) = servers(&root, "oracle");
    let mut c = client(ports[0]);
    run(
        &mut c,
        "CREATE TABLE u (id INT PRIMARY KEY, code INT UNIQUE, v INT)",
    );
    run(
        &mut c,
        "INSERT INTO u SELECT g, g + 10000, g FROM generate_series(1, 600) g",
    );
    cut(&nodes, 3);
    let count = |c: &mut nucleus_client::Client| {
        let rows = c.rows("SELECT count(*), sum(v) FROM u", &[]).unwrap();
        (int(&rows[0][0]), int(&rows[0][1]))
    };
    let code = |e: nucleus_client::Error| match e {
        nucleus_client::Error::Server(s) => s.code,
        other => panic!("{other:?}"),
    };
    let start = count(&mut c);
    assert_eq!(start, (600, 180_300));
    let failing = [
        // A key held already, among new ones on every range.
        "INSERT INTO u SELECT g, g + 20000, g FROM generate_series(590, 1200) g",
        // A key twice in the statement.
        "INSERT INTO u VALUES (2000, 30000, 1), (2001, 30001, 1), (2000, 30002, 1)",
        // A unique value held already.
        "INSERT INTO u SELECT g, g + 9000, g FROM generate_series(1001, 1600) g",
        // A unique value twice in the statement.
        "INSERT INTO u VALUES (3000, 40000, 1), (3001, 40001, 1), (3002, 40000, 1)",
    ];
    for sql in failing {
        let e = c.execute(sql, &[]).map(|_| ()).map_err(code);
        assert_eq!(e, Err("23505".to_string()), "{sql}");
        assert_eq!(count(&mut c), start, "{sql}");
    }
    // New keys on every range: all stored.
    run(
        &mut c,
        "INSERT INTO u SELECT g, g + 10000, 1 FROM generate_series(601, 1800) g",
    );
    assert_eq!(count(&mut c), (1800, 181_500));
    drop(nodes);
    let _ = std::fs::remove_dir_all(&root);
}

/// DDL through every server at once, each session making tables of its
/// own (gh #62): every one commits, none lost to the others' retries.
#[test]
fn ddl_through_every_server_at_once() {
    let root = temp("ddl");
    let (_nodes, ports) = servers(&root, "hlc");
    let sessions: usize = std::env::var("NUCLEUS_CSQL_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12);
    const EACH: usize = 5;
    let started = Instant::now();
    let barrier = Arc::new(std::sync::Barrier::new(sessions));
    let made: Vec<_> = (0..sessions)
        .map(|s| {
            let (port, barrier) = (ports[s % 3], Arc::clone(&barrier));
            std::thread::spawn(move || {
                let mut c = client(port);
                barrier.wait();
                let mut failed = Vec::new();
                let mut slowest = Duration::ZERO;
                for i in 0..EACH {
                    let t = Instant::now();
                    if let Err(e) = c.execute(
                        &format!("CREATE TABLE own_{s}_{i} (id INT PRIMARY KEY)"),
                        &[],
                    ) {
                        failed.push(e.to_string());
                    }
                    slowest = slowest.max(t.elapsed());
                }
                (failed, slowest)
            })
        })
        .collect();
    let made: Vec<(Vec<String>, Duration)> = made.into_iter().map(|t| t.join().unwrap()).collect();
    let failed: Vec<&String> = made.iter().flat_map(|m| &m.0).collect();
    eprintln!(
        "{} of {} failed in {:?}, the slowest {:?}",
        failed.len(),
        sessions * EACH,
        started.elapsed(),
        made.iter().map(|m| m.1).max().unwrap()
    );
    assert!(failed.is_empty(), "{failed:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The cluster's turn at a schema change (gh #62) goes from server to
/// server in the order asked, and one never given back is passed over.
#[test]
fn a_schema_turn_goes_from_server_to_server() {
    let root = temp("turn");
    let (nodes, _ports) = servers(&root, "hlc");
    let kv = |i: usize| ClusterKv::new(Arc::clone(&nodes[i])).unwrap();
    let held = kv(0).schema_turn(&mut || true).expect("a turn");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut waiting = Vec::new();
    for i in [1, 2] {
        let (kv, tx) = (kv(i), tx.clone());
        waiting.push(std::thread::spawn(move || {
            let turn = kv.schema_turn(&mut || true).expect("a turn");
            tx.send(i).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            drop(turn);
        }));
        // (In line before the next asks.)
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(
        rx.try_recv().is_err(),
        "a turn given while another holds it"
    );
    drop(held);
    assert_eq!((rx.recv().unwrap(), rx.recv().unwrap()), (1, 2));
    waiting.into_iter().for_each(|t| t.join().unwrap());
    // A holder that died: its turn never given back.
    std::mem::forget(kv(0).schema_turn(&mut || true).expect("a turn"));
    let started = Instant::now();
    assert!(kv(1).schema_turn(&mut || true).is_some());
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(20)).contains(&waited),
        "{waited:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The versions a node's store (its node stopped) holds.
fn stored_versions(dir: &std::path::Path) -> usize {
    // `… 00 01 · 01 · !ts`: a version's.
    stored(dir, |k| {
        k.len() > 11 && k[k.len() - 11..k.len() - 8] == [0, 1, 1]
    })
}

/// The transactions' records it holds.
fn stored_records(dir: &std::path::Path) -> usize {
    // `… 00 01 · 02 · id`.
    stored(dir, |k| {
        k.len() > 19 && k[k.len() - 19..k.len() - 16] == [0, 1, 2]
    })
}

/// The entries of its ranges' keys that are `what`.
fn stored(dir: &std::path::Path, what: impl Fn(&[u8]) -> bool) -> usize {
    use nucleus_kv::{Database, Kv as _, Options, TxnOptions};
    let until = Instant::now() + Duration::from_secs(20);
    let db = loop {
        match Database::open(dir.join("store"), Options::default()) {
            Ok(db) => break db,
            // (Its host's thread lets go of it in a moment.)
            Err(e) => assert!(Instant::now() < until, "{}: {e}", dir.display()),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let t = db.begin(TxnOptions::read_only()).unwrap();
    let entries = nucleus_raft::mvcc::entries(t.as_ref(), &[], None).unwrap();
    entries.iter().filter(|(k, _)| what(k)).count()
}

/// A query's first row, as text; tried again as [`run`] does.
fn row(c: &mut nucleus_client::Client, sql: &str) -> String {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        match c.execute(sql, &[]) {
            Ok(r) => return format!("{:?}", r.rows[0]),
            Err(e) => assert!(Instant::now() < until, "{sql}: {e}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Versions written over are collected on every replica once older than
/// the history kept (gh #61) — with statements running all the while, none
/// failing, their sums right — and `AS OF` before it is refused; with the
/// default history, all are kept.
#[test]
fn versions_written_over_are_collected() {
    const ROWS: i64 = 50;
    const ROUNDS: i64 = 100;
    let mut left = Vec::new();
    for (name, source, history) in [
        ("gc-oracle", "oracle", Some(Duration::from_secs(2))),
        ("gc-hlc", "hlc", Some(Duration::from_secs(2))),
        ("gc-none", "hlc", None),
    ] {
        let root = temp(name);
        let (nodes, ports) = match history {
            Some(h) => servers_keeping(&root, source, h),
            None => servers(&root, source),
        };
        let mut c = client(ports[0]);
        run(&mut c, "CREATE TABLE t (id int PRIMARY KEY, n int)");
        run(
            &mut c,
            &format!("INSERT INTO t SELECT g, 0 FROM generate_series(1, {ROWS}) g"),
        );
        run(&mut c, "CREATE TABLE gone (id int PRIMARY KEY)");
        run(
            &mut c,
            "INSERT INTO gone SELECT g FROM generate_series(1, 200) g",
        );
        run(&mut c, "DELETE FROM gone");
        std::thread::sleep(Duration::from_millis(50));
        let then = row(&mut c, "SELECT CAST(now() AS text)");
        let mut other = client(ports[1]);
        for i in 1..=ROUNDS {
            // (Not `n + 1`: run again after an unknown outcome, it would
            // add twice.)
            run(&mut c, &format!("UPDATE t SET n = {i}"));
            if i % 10 == 0 {
                let r = row(&mut other, "SELECT CAST(sum(n) AS text) FROM t");
                assert!(r.contains(&format!("\"{}\"", ROWS * i)), "{r}");
            }
        }
        let then = then.split('"').nth(1).expect("a text");
        let as_of = format!("SELECT CAST(sum(n) AS text) FROM t AS OF SYSTEM TIME '{then}'");
        if history.is_some() && source == "hlc" {
            wait("the past collected", || match c.execute(&as_of, &[]) {
                Ok(_) => false,
                Err(e) => {
                    assert!(e.to_string().contains("too old"), "{e}");
                    true
                }
            });
        } else if source == "hlc" {
            let r = row(&mut c, &as_of);
            assert!(r.contains("\"0\""), "the past is kept: {r}");
        }
        if history.is_some() {
            // The history over, a turn and its applies on every replica.
            std::thread::sleep(Duration::from_secs(5));
        }
        let r = row(
            &mut c,
            "SELECT CAST(sum(n) AS text), CAST(count(*) AS text) FROM t",
        );
        assert!(r.contains(&format!("\"{}\"", ROWS * ROUNDS)), "{r}");
        assert!(r.contains(&format!("\"{ROWS}\"")), "{r}");
        let r = row(&mut c, "SELECT CAST(count(*) AS text) FROM gone");
        assert!(r.contains("\"0\""), "{r}");
        drop((c, other));
        drop(nodes);
        let n: Vec<usize> = (0..3)
            .map(|i| stored_versions(&root.join(format!("n{i}"))))
            .collect();
        eprintln!("{name}: {n:?} versions stored");
        left.push(n);
        let _ = std::fs::remove_dir_all(&root);
    }
    let written = usize::try_from(ROWS * ROUNDS).unwrap();
    assert!(left[2].iter().all(|&n| n > written), "{left:?}");
    assert!(
        left[..2].iter().flatten().all(|&n| n < written / 2),
        "{left:?}"
    );
}

/// Records of transactions over several ranges are removed on every
/// replica once older than the history kept (gh #64) — with transfers
/// running all the while on every server, meeting each other, no money
/// made or lost; with the default history, all are kept.
#[test]
fn ended_transactions_records_are_removed() {
    const ACCOUNTS: i64 = 200;
    const EACH: i64 = 500;
    let mut left = Vec::new();
    for (name, source, history) in [
        ("records-oracle", "oracle", Some(Duration::from_secs(2))),
        ("records-hlc", "hlc", Some(Duration::from_secs(2))),
        ("records-none", "hlc", None),
    ] {
        let root = temp(name);
        let (nodes, ports) = match history {
            Some(h) => servers_keeping(&root, source, h),
            None => servers(&root, source),
        };
        let mut c = client(ports[0]);
        run(&mut c, "CREATE TABLE a (id int PRIMARY KEY, n int)");
        run(
            &mut c,
            &format!("INSERT INTO a SELECT g, 0 FROM generate_series(1, {ACCOUNTS}) g"),
        );
        cut(&nodes, 2);
        let began = Instant::now();
        let moving: Vec<_> = (0..4)
            .map(|w| {
                let mut c = client(ports[w % 3]);
                std::thread::spawn(move || {
                    let mut unknown = 0;
                    for i in 0..EACH {
                        // One of the first few, one of the last: on both
                        // ranges, and often another's too.
                        let from = 1 + (i * 7 + w as i64) % 20;
                        let to = ACCOUNTS - (i * 11 + w as i64) % 20;
                        unknown += run(
                            &mut c,
                            &format!(
                                "UPDATE a SET n = n + CASE id WHEN {from} THEN -1 ELSE 1 END \
                                 WHERE id IN ({from}, {to})"
                            ),
                        );
                    }
                    unknown
                })
            })
            .collect();
        let unknown: i64 = moving.into_iter().map(|m| m.join().unwrap()).sum();
        let took = began.elapsed();
        if history.is_some() {
            std::thread::sleep(Duration::from_secs(5));
        }
        let r = row(
            &mut c,
            "SELECT CAST(sum(n) AS text), CAST(sum(CASE WHEN id <= 20 THEN -n ELSE n END) AS text) FROM a",
        );
        assert!(r.contains("\"0\""), "{r}");
        // Each once — or twice, where its first run may have committed.
        assert!(
            (0..=unknown).any(|k| r.contains(&format!("\"{}\"", 2 * (4 * EACH + k)))),
            "{r}, {unknown} of unknown outcome"
        );
        drop(c);
        drop(nodes);
        let n: Vec<usize> = (0..3)
            .map(|i| stored_records(&root.join(format!("n{i}"))))
            .collect();
        eprintln!("{name}: {n:?} records stored, {took:?}, {unknown} of unknown outcome, {r}");
        left.push(n);
        let _ = std::fs::remove_dir_all(&root);
    }
    let made = usize::try_from(4 * EACH).unwrap();
    assert!(left[2].iter().all(|&n| n >= made), "{left:?}");
    assert!(
        left[..2].iter().flatten().all(|&n| n < made / 2),
        "{left:?}"
    );
}

/// Locking reads on a cluster (PLAN.md §M30 A5): what `FOR UPDATE`
/// returned is a premise of the commit, by row, whichever server the
/// other transaction ran on; `SKIP LOCKED`, which needs to know the rows
/// other servers' transactions hold, is refused.
#[test]
fn a_locking_read_on_a_cluster_is_by_row() {
    let root = temp("locking");
    let (_nodes, ports) = servers(&root, "oracle");
    let (mut a, mut b) = (client(ports[0]), client(ports[1]));
    run(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    run(&mut a, "INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)");
    // (Nor what a server keeps in its own memory, §M30 A7.)
    for sql in [
        "SELECT nc_try_advisory_lock(1)",
        "SELECT nc_notify('x', 'y')",
        "LISTEN x",
    ] {
        let e = a.rows(sql, &[]).expect_err(sql).to_string();
        assert!(e.contains("0A000"), "{sql}: {e}");
    }
    let refused = a.rows("SELECT id FROM t FOR UPDATE SKIP LOCKED", &[]);
    let refused = refused
        .expect_err("no SKIP LOCKED on a cluster")
        .to_string();
    assert!(refused.contains("0A000"), "{refused}");
    // The row another transaction changes: this one's own, or not.
    for (changed, conflicts) in [(2, false), (1, true)] {
        let until = Instant::now() + Duration::from_secs(60);
        // (A conflict may have another cause on a busy cluster — a
        // leader's change — so a commit is tried again; one that must
        // not succeed never does.)
        loop {
            let ended = (|| -> Result<(), nucleus_client::Error> {
                a.execute("BEGIN", &[])?;
                a.rows("SELECT v FROM t WHERE id = 1 FOR UPDATE", &[])?;
                run(
                    &mut b,
                    &format!("UPDATE t SET v = v + 1 WHERE id = {changed}"),
                );
                a.execute("UPDATE t SET v = v + 1 WHERE id = 3", &[])?;
                a.execute("COMMIT", &[])?;
                Ok(())
            })();
            match ended {
                Ok(()) => {
                    assert!(!conflicts, "a held row changed, and the commit passed");
                    break;
                }
                Err(e) => {
                    let _ = a.execute("ROLLBACK", &[]);
                    if conflicts {
                        assert!(e.to_string().contains("40001"), "{e}");
                        break;
                    }
                    assert!(Instant::now() < until, "row {changed}: {e}");
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Stored functions and procedures (§M30 A8): made through one server and
/// called through another, what they write in the caller's transaction,
/// on whichever ranges it is.
#[test]
fn routines_on_a_cluster() {
    let root = temp("routines");
    let (nodes, ports) = servers(&root, "oracle");
    let (mut a, mut b) = (client(ports[0]), client(ports[1]));
    run(
        &mut a,
        "CREATE TABLE stock (id INT PRIMARY KEY, n INT NOT NULL); \
         INSERT INTO stock SELECT g, 10 FROM generate_series(1, 300) g; \
         CREATE TABLE moves (id INT PRIMARY KEY, n INT)",
    );
    cut(&nodes, 4);
    run(
        &mut a,
        "CREATE FUNCTION take(i INT, k INT) RETURNS INT LANGUAGE sql AS \
         'INSERT INTO moves VALUES (i, k); UPDATE stock SET n = n - k WHERE id = i RETURNING n'; \
         CREATE FUNCTION big(x INT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS 'SELECT x > 290'; \
         CREATE PROCEDURE put_back(i INT) LANGUAGE sql AS \
         'UPDATE stock SET n = 10 WHERE id = i; DELETE FROM moves WHERE id = i'",
    );
    wait("the other server has it", || {
        b.rows("SELECT count(*) FROM stock WHERE big(id)", &[])
            .is_ok_and(|r| int(&r[0][0]) == 10)
    });
    let one = |c: &mut nucleus_client::Client, sql: &str| {
        let r = c.rows(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
        int(&r[0][0])
    };
    assert_eq!(one(&mut b, "SELECT take(7, 3)"), 7);
    assert_eq!(one(&mut b, "SELECT take(299, 4)"), 6);
    let moved = "SELECT count(*) FROM moves";
    wait("the first server sees them", || one(&mut a, moved) == 2);
    // It fails: nothing of it is there, on any range.
    let e = b
        .rows("SELECT take(8, 1), take(7, 1)", &[])
        .expect_err("twice");
    assert!(e.to_string().contains("23505"), "{e}");
    assert_eq!(one(&mut b, moved), 2);
    assert_eq!(one(&mut b, "SELECT n FROM stock WHERE id = 8"), 10);
    run(&mut b, "CALL put_back(7)");
    assert_eq!(one(&mut b, "SELECT n FROM stock WHERE id = 7"), 10);
    assert_eq!(
        one(&mut b, "SELECT sum(n) FROM stock WHERE NOT big(id)"),
        2900
    );
    // Savepoints: a row written before one, changed and one more written
    // after it, on two ranges.
    for sql in [
        "BEGIN",
        "INSERT INTO moves VALUES (1000, 1)",
        "SAVEPOINT a",
        "UPDATE moves SET n = 2 WHERE id = 1000",
        "SAVEPOINT b",
        "UPDATE moves SET n = 3 WHERE id = 1000",
        "INSERT INTO moves VALUES (1001, 1)",
        "RELEASE b",
        "DELETE FROM stock WHERE id = 250",
        "ROLLBACK TO a",
    ] {
        run(&mut b, sql);
    }
    assert_eq!(
        one(&mut b, "SELECT sum(id * 10 + n) FROM moves WHERE id > 999"),
        10_001
    );
    run(&mut b, "COMMIT");
    assert_eq!(one(&mut b, "SELECT count(*) FROM stock WHERE id = 250"), 1);
    assert_eq!(
        one(&mut b, "SELECT sum(id * 10 + n) FROM moves WHERE id > 999"),
        10_001
    );
    // PL/pgSQL: what a block with a handler did is taken back on every
    // range, and a procedure ends its transactions.
    run(
        &mut b,
        "CREATE PROCEDURE sweep() LANGUAGE plpgsql AS $$
         BEGIN
           FOR i IN 1..300 BY 50 LOOP
             BEGIN
               UPDATE stock SET n = 0 WHERE id = i OR id = 300 - i;
               IF i = 101 THEN RAISE EXCEPTION 'not this one'; END IF;
             EXCEPTION WHEN raise_exception THEN NULL;
             END;
             IF i = 201 THEN ROLLBACK; ELSE COMMIT; END IF;
           END LOOP;
         END $$",
    );
    run(&mut b, "CALL sweep()");
    let zero = "SELECT count(*) FROM stock WHERE n = 0";
    assert_eq!(one(&mut b, zero), 8);
    wait("the first server sees them too", || one(&mut a, zero) == 8);
    // Replaced through one, the other has the new one.
    run(
        &mut a,
        "CREATE OR REPLACE FUNCTION big(x INT) RETURNS BOOLEAN LANGUAGE sql IMMUTABLE AS 'SELECT x > 295'",
    );
    wait("the other server has the new one", || {
        one(&mut b, "SELECT count(*) FROM stock WHERE big(id)") == 5
    });
    // Triggers: made through one server, run by a write through the other,
    // whose rows are on every range; one that waits runs in the commit and
    // takes all of it back.
    for sql in [
        "CREATE TABLE audit (id INT, was INT, now INT)",
        "CREATE TABLE totals (what TEXT, n BIGINT)",
        "CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.n = 77 THEN NEW.n := 78; END IF;
           INSERT INTO audit VALUES (OLD.id, OLD.n, NEW.n);
           RETURN NEW;
         END $$",
        "CREATE FUNCTION summed() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO totals SELECT tg_op, sum(n) FROM fresh;
           RETURN NULL;
         END $$",
        "CREATE FUNCTION held() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF (SELECT count(*) FROM stock WHERE n = 99) > 1 THEN
             RAISE EXCEPTION 'one alone' USING ERRCODE = '23514';
           END IF;
           RETURN NULL;
         END $$",
        "CREATE TRIGGER noted BEFORE UPDATE ON stock FOR EACH ROW EXECUTE FUNCTION noted()",
        "CREATE TRIGGER summed AFTER UPDATE ON stock REFERENCING NEW TABLE AS fresh
         FOR EACH STATEMENT EXECUTE FUNCTION summed()",
        "CREATE CONSTRAINT TRIGGER held AFTER UPDATE ON stock DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION held()",
    ] {
        run(&mut a, sql);
    }
    wait("the other server has the triggers", || {
        one(&mut b, "SELECT count(*) FROM nc_catalog.triggers") == 3
    });
    run(&mut b, "UPDATE stock SET n = 77 WHERE id IN (10, 150, 290)");
    assert_eq!(one(&mut b, "SELECT count(*) FROM audit WHERE now = 78"), 3);
    assert_eq!(one(&mut b, "SELECT n FROM totals"), 3 * 78);
    for sql in [
        "BEGIN",
        "UPDATE stock SET n = 99 WHERE id = 11",
        "UPDATE stock SET n = 99 WHERE id = 291",
    ] {
        run(&mut b, sql);
    }
    assert!(b.execute("COMMIT", &[]).is_err());
    assert_eq!(one(&mut b, "SELECT count(*) FROM stock WHERE n = 99"), 0);
    assert_eq!(one(&mut b, "SELECT count(*) FROM audit"), 3);
    // One database on a cluster, for now (§M30 A11): neither made nor read,
    // the word being that and not that a table is missing.
    for sql in [
        "CREATE DATABASE shop",
        "SELECT * FROM shop.public.stock",
        "INSERT INTO shop.public.stock VALUES (1, 1)",
    ] {
        let e = b.execute(sql, &[]).unwrap_err();
        assert!(e.to_string().contains("0A000"), "{sql}: {e}");
    }
    assert_eq!(
        one(&mut b, "SELECT count(*) FROM nucleus.public.stock"),
        300
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A schedule on three servers (PLAN.md §M30 A10): each time due is run
/// by one of them, one's end leaves it to the others, and what it writes
/// is there through each.
#[test]
fn a_schedule_runs_on_one_server_at_a_time() {
    let root = temp("schedules");
    let (nodes, ports) = servers(&root, "hlc");
    let mut a = client(ports[0]);
    let mut b = client(ports[1]);
    run(&mut a, "CREATE TABLE t (id bigserial PRIMARY KEY, x int)");
    run(
        &mut a,
        "CREATE SCHEDULE q EVERY '1 second' AS INSERT INTO t (x) VALUES (1)",
    );
    let registry = nucleus_sql::ext::Registry::shared_builtin();
    let mut runners: Vec<_> = nodes
        .iter()
        .map(|n| {
            let kv: Arc<dyn Kv> = Arc::new(ClusterKv::new(Arc::clone(n)).unwrap());
            nucleus_sql::schedules::serve(kv, Arc::clone(&registry), false)
        })
        .collect();
    let mut one = |sql: &str| int(&b.rows(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"))[0][0]);
    let done = "SELECT count(*) FROM nc_catalog.schedule_runs WHERE status = 'succeeded'";
    wait("five runs", || one(done) >= 5);
    runners.remove(0).stop();
    let so_far = one(done);
    wait("three more without one server", || one(done) >= so_far + 3);
    run(&mut a, "ALTER SCHEDULE q DISABLE");
    drop(runners);
    // Each run one time due, and one row; but for a run its server's stop
    // cut off, which is recorded so and leaves nothing.
    assert_eq!(
        one(
            "SELECT count(*) FROM nc_catalog.schedule_runs WHERE status <> 'succeeded'
             AND status <> 'skipped'
             AND NOT (status = 'failed' AND error_code IS NOT DISTINCT FROM '57P01')"
        ),
        0
    );
    assert_eq!(
        one("SELECT count(*) - count(DISTINCT due) FROM nc_catalog.schedule_runs"),
        0
    );
    assert_eq!(one("SELECT count(*) FROM t"), one(done));
    let _ = std::fs::remove_dir_all(&root);
}
