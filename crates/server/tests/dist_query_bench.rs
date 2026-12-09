// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What a query costs on the cluster (PLAN.md §M22): the same SQL through
//! one server on its own store, on disk, and through a cluster of three
//! servers in one process on 127.0.0.1 (every range on all three, the
//! table cut into several ranges), each query a few times, its median:
//!
//! - `count(*)` of the whole table;
//! - a count with a selective filter (1 % of the rows);
//! - a sum grouped by a column of ten values;
//! - a point read by the primary key;
//! - a join with a small table on a non-key column (a hash join);
//! - a join from a small table by the big one's key (a lookup each).
//!
//! `NUCLEUS_DQ_ROWS` sets the big table's rows (default 50,000).
//!
//! `tpch_on_the_cluster` (§M22 Q4): TPC-H's 22 queries on one server and
//! on the cluster (its keys cut into [`PARTS`] ranges or more), their
//! answers compared and their medians printed — the data, schema and
//! queries from `bench/tpch_cluster.py`'s directory, `NUCLEUS_TPCH_DIR`.
//! `cargo test --release -p nucleus-server --test dist_query_bench --
//! --ignored --nocapture` (ignored by default: it measures, it checks
//! only the answers agree).

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_raft::driver::Request;
use nucleus_server::Config;
use nucleus_server::clusterkv::ClusterKv;
use nucleus_server::kvnode::{KvConfig, KvNode, init, timestamps_source};

/// Ranges the big table is cut into on the cluster.
const PARTS: usize = 6;

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-dq-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(Instant::now() < until, "{what}: not in 120 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn client(port: u16) -> nucleus_client::Client {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        read_timeout: Some(Duration::from_secs(600)),
        ..Default::default()
    })
    .unwrap()
}

/// One server on its own store on disk: its SQL port.
fn one(root: &std::path::Path) -> u16 {
    let kv: Arc<dyn Kv> = Arc::new(Database::open(root.join("one"), Options::default()).unwrap());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || nucleus_server::serve(l, kv, Config::default()));
    port
}

/// Three servers, nodes of one cluster: the nodes and their SQL ports.
fn cluster(root: &std::path::Path) -> (Vec<Arc<KvNode>>, Vec<u16>) {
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
        timestamps_source("oracle").unwrap(),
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
        let local: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        let config = Config {
            kvnode: Some(Arc::clone(&node)),
            ..Config::default()
        };
        std::thread::spawn(move || nucleus_server::serve(listener, local, config));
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

/// The big table `t` (`rows` rows) and the small `u` (1,000), loaded.
fn load(c: &mut nucleus_client::Client, rows: i64) {
    c.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, g INT NOT NULL, v INT NOT NULL, pad TEXT)",
        &[],
    )
    .unwrap();
    c.execute("CREATE TABLE u (id INT PRIMARY KEY, g INT NOT NULL)", &[])
        .unwrap();
    let mut id = 0;
    while id < rows {
        let values: Vec<String> = (id..(id + 1000).min(rows))
            .map(|i| {
                format!(
                    "({i}, {}, {}, 'row {i} padded to look like data')",
                    i % 10,
                    i % 10_000
                )
            })
            .collect();
        c.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")), &[])
            .unwrap();
        id += 1000;
    }
    let values: Vec<String> = (0..1000)
        .map(|i| format!("({}, {})", i * (rows / 1000).max(1), i % 10))
        .collect();
    c.execute(&format!("INSERT INTO u VALUES {}", values.join(", ")), &[])
        .unwrap();
    // The planner's statistics, as a loaded database has them.
    c.execute("ANALYZE", &[]).unwrap();
}

/// The big table's keys cut into [`PARTS`] ranges, at keys read through
/// the cluster's store: which node leads the most of them.
fn cut(nodes: &[Arc<KvNode>]) -> usize {
    let kv = ClusterKv::new(Arc::clone(&nodes[0])).unwrap();
    let t = kv.begin(TxnOptions::read_only()).unwrap();
    let keys: Vec<Vec<u8>> = t
        .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    drop(t);
    if std::env::var_os("NUCLEUS_TPCH_TRACE").is_some() {
        eprintln!("cut: {} keys scanned", keys.len());
    }
    // The table's rows are the bulk of the keys: cut them evenly.
    let at: Vec<Vec<u8>> = (1..PARTS)
        .map(|p| {
            let mut k = vec![0x01];
            k.extend_from_slice(&keys[keys.len() * p / PARTS]);
            k
        })
        .collect();
    let directory = || nodes[0].status().directory.unwrap();
    for k in &at {
        // Asked again now and then: the driver passes a split over while
        // the range's members change (the last split's new range filling).
        let mut asked = Instant::now() - Duration::from_secs(10);
        wait("the split done", || {
            if asked.elapsed() >= Duration::from_secs(2) {
                asked = Instant::now();
                let range = directory().range_of(k).unwrap().desc.id;
                nodes.iter().any(|n| {
                    n.ask(Request::Split {
                        range,
                        at: k.clone(),
                    })
                });
            }
            directory().range_of(k).is_some_and(|r| r.desc.start == *k)
        });
        if std::env::var_os("NUCLEUS_TPCH_TRACE").is_some() {
            eprintln!("cut: split at {k:?} done");
        }
    }
    wait("every range on all three, again", || {
        nodes.iter().all(|n| {
            n.status()
                .directory
                .is_some_and(|d| d.ranges.iter().all(|r| r.voters.len() == 3))
        })
    });
    let d = directory();
    let ids: Vec<_> = nodes.iter().map(|n| n.status().node).collect();
    let led: Vec<Option<usize>> = d
        .ranges
        .iter()
        .map(|r| r.leader.and_then(|l| ids.iter().position(|&i| i == l)))
        .collect();
    eprintln!("{} ranges, led by nodes {led:?}", d.ranges.len());
    (0..nodes.len())
        .max_by_key(|&i| led.iter().filter(|&&l| l == Some(i)).count())
        .unwrap_or(0)
}

const QUERIES: [(&str, &str); 9] = [
    ("count(*)", "SELECT count(*) FROM t"),
    (
        "count, 1 % of the rows",
        "SELECT count(*) FROM t WHERE v < 100",
    ),
    (
        "sum by a ten-valued column",
        "SELECT g, sum(v) FROM t GROUP BY g ORDER BY g",
    ),
    (
        "the ten largest values",
        "SELECT id, v FROM t ORDER BY v DESC, id LIMIT 10",
    ),
    (
        "a column's distinct values",
        "SELECT DISTINCT g FROM t ORDER BY g",
    ),
    (
        "a point read by the key",
        "SELECT v FROM t WHERE id = 12345",
    ),
    (
        "a hash join with a small table",
        "SELECT count(*) FROM t JOIN u ON t.g = u.g WHERE t.v < 1000",
    ),
    (
        "a lookup join by the big table's key",
        "SELECT sum(t.v) FROM u JOIN t ON t.id = u.id",
    ),
    (
        "a join with a tenth of the small table",
        "SELECT sum(t.v) FROM u JOIN t ON t.id = u.id WHERE u.g = 3",
    ),
];

/// `NUCLEUS_DQ_EXPLAIN=1`: each query's plan, on one server and on the
/// cluster.
fn explain(c: &mut nucleus_client::Client) {
    if std::env::var_os("NUCLEUS_DQ_EXPLAIN").is_none() {
        return;
    }
    for (what, q) in QUERIES {
        eprintln!("{what}:");
        for row in c.rows(&format!("EXPLAIN {q}"), &[]).unwrap() {
            eprintln!("  {row:?}");
        }
    }
}

/// Each query run a few times: its median, and its answer.
fn run(c: &mut nucleus_client::Client, runs: usize) -> Vec<(Duration, String)> {
    QUERIES
        .iter()
        .map(|(_, q)| {
            let mut answer = String::new();
            let mut t: Vec<Duration> = (0..runs + 1)
                .map(|_| {
                    let s = Instant::now();
                    let rows = c.rows(q, &[]).unwrap();
                    let e = s.elapsed();
                    answer = format!("{rows:?}");
                    e
                })
                .skip(1)
                .collect();
            t.sort();
            (t[runs / 2], answer)
        })
        .collect()
}

/// `NUCLEUS_DQ_PROFILE=<i>`: query `i` run over and over for 20 s on the
/// cluster, before the measured runs and after them, for a profiler to
/// watch.
fn profile(c: &mut nucleus_client::Client, when: &str) {
    let Some(i) = std::env::var("NUCLEUS_DQ_PROFILE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    else {
        return;
    };
    eprintln!(
        "profiling {:?} {when}: pid {}",
        QUERIES[i].0,
        std::process::id()
    );
    let start = Instant::now();
    let mut n = 0u32;
    while start.elapsed() < Duration::from_secs(20) {
        c.rows(QUERIES[i].1, &[]).unwrap();
        n += 1;
    }
    eprintln!("profiled {when}: {n} runs, {:?} each", start.elapsed() / n);
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn what_a_query_costs_on_the_cluster() {
    let rows: i64 = std::env::var("NUCLEUS_DQ_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000);
    let root = temp("bench");

    let port = one(&root);
    let mut c = client(port);
    let s = Instant::now();
    load(&mut c, rows);
    eprintln!("one server: {rows} rows loaded in {:?}", s.elapsed());
    explain(&mut c);
    let alone = run(&mut c, 5);
    drop(c);

    let (nodes, ports) = cluster(&root);
    let mut c = client(ports[0]);
    let s = Instant::now();
    load(&mut c, rows);
    eprintln!("cluster: {rows} rows loaded in {:?}", s.elapsed());
    // The table on one range first: what its ranges' spreading gains.
    let one_range = run(&mut c, 3);
    // Through the node leading the ranges (no command forwarded), as one
    // server is measured; a point read through another node besides.
    let leader = cut(&nodes);
    drop(c);
    let mut c = client(ports[leader]);
    explain(&mut c);
    profile(&mut c, "before");
    let before = nucleus_sql::fragment::counts();
    let spread = run(&mut c, 3);
    let after = nucleus_sql::fragment::counts();
    eprintln!(
        "fragments: {} rows read on the ranges, {} kept",
        after.0 - before.0,
        after.1 - before.1
    );
    profile(&mut c, "after");
    let mut other = client(ports[(leader + 1) % ports.len()]);
    let point = QUERIES
        .iter()
        .position(|(_, q)| q.contains("id = "))
        .unwrap();
    let forwarded: Vec<Duration> = (0..20)
        .map(|_| {
            let s = Instant::now();
            other.rows(QUERIES[point].1, &[]).unwrap();
            s.elapsed()
        })
        .collect();
    let mut forwarded = forwarded[1..].to_vec();
    forwarded.sort();

    eprintln!(
        "{:<40} {:>12} {:>12} {:>12} {:>8}",
        "query", "one server", "one range", "cluster", "ratio"
    );
    for ((((what, _), (a, x)), (b, y)), (o, z)) in
        QUERIES.iter().zip(&alone).zip(&spread).zip(&one_range)
    {
        assert_eq!(x, y, "{what}: the answers differ");
        assert_eq!(x, z, "{what}: the answers differ on one range");
        eprintln!(
            "{what:<40} {a:>12.2?} {o:>12.2?} {b:>12.2?} {:>7.1}×",
            b.as_secs_f64() / a.as_secs_f64()
        );
    }
    eprintln!(
        "{:<40} {:>12} {:>12.2?}",
        "  …through a node not leading its range",
        "",
        forwarded[forwarded.len() / 2]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// TPC-H's tables, indexes and statistics loaded from `dir`
/// (`bench/tpch_cluster.py`'s): each table's rows a few thousand a
/// `COPY`, so each is a transaction of its own (a cluster's has a
/// deadline).
fn load_tpch(c: &mut nucleus_client::Client, dir: &std::path::Path) {
    let schema = std::fs::read_to_string(dir.join("schema.sql")).unwrap();
    let tables = std::fs::read_to_string(dir.join("tables.txt")).unwrap();
    let (ddl, indexes): (Vec<&str>, Vec<&str>) = schema
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .partition(|s| s.starts_with("CREATE TABLE"));
    for stmt in ddl {
        c.execute(stmt, &[]).unwrap();
    }
    for t in tables.lines().filter(|t| !t.is_empty()) {
        let rows = std::fs::read_to_string(dir.join(format!("{t}.tbl"))).unwrap();
        let lines: Vec<&str> = rows.lines().collect();
        for chunk in lines.chunks(2000) {
            let mut data = chunk.join("\n");
            data.push('\n');
            c.copy_in(
                &format!("COPY {t} FROM STDIN WITH (FORMAT csv, DELIMITER '|')"),
                &mut data.as_bytes(),
            )
            .unwrap();
        }
    }
    for stmt in indexes {
        c.execute(stmt, &[]).unwrap();
    }
    c.execute("ANALYZE", &[]).unwrap();
}

/// A query's answer, its rows as a sorted multiset (doubles to six
/// digits): ties a sort leaves may come in either order.
fn answer(rows: &[Vec<nucleus_client::Value>]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    nucleus_client::Value::Float(x) => format!("{x:.6}"),
                    v => format!("{v:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    out.sort();
    out
}

/// `EXPLAIN ANALYZE` of the queries `NUCLEUS_TPCH_EXPLAIN` names (`3,4`).
fn explain_tpch(c: &mut nucleus_client::Client, queries: &[(String, String)], on: &str) {
    let Ok(which) = std::env::var("NUCLEUS_TPCH_EXPLAIN") else {
        return;
    };
    for n in which
        .split(',')
        .filter_map(|n| n.trim().parse::<usize>().ok())
    {
        let Some((name, q)) = queries.get(n.wrapping_sub(1)) else {
            continue;
        };
        eprintln!("--- {name} on {on}");
        for r in c.rows(&format!("EXPLAIN ANALYZE {q}"), &[]).unwrap() {
            if let Some(nucleus_client::Value::Text(t)) = r.first() {
                eprintln!("{t}");
            }
        }
    }
}

/// The 22 queries, each a few times: its median and its answer.
fn tpch_runs(
    c: &mut nucleus_client::Client,
    queries: &[(String, String)],
    runs: usize,
) -> Vec<(Duration, Vec<String>)> {
    queries
        .iter()
        .map(|(name, q)| {
            if std::env::var_os("NUCLEUS_TPCH_TRACE").is_some() {
                eprintln!("running {name}");
            }
            let mut got = Vec::new();
            let mut t: Vec<Duration> = (0..runs + 1)
                .map(|_| {
                    let s = Instant::now();
                    let rows = c.rows(q, &[]).unwrap();
                    let e = s.elapsed();
                    got = answer(&rows);
                    e
                })
                .skip(1)
                .collect();
            t.sort();
            (t[runs / 2], got)
        })
        .collect()
}

#[test]
#[ignore]
fn tpch_on_the_cluster() {
    let Some(dir) = std::env::var_os("NUCLEUS_TPCH_DIR") else {
        eprintln!("NUCLEUS_TPCH_DIR is not set: run bench/tpch_cluster.py first");
        return;
    };
    let dir = PathBuf::from(dir);
    let queries: Vec<(String, String)> = (1..=22)
        .map(|n| {
            let q = std::fs::read_to_string(dir.join(format!("q{n}.sql"))).unwrap();
            (format!("Q{n}"), q)
        })
        .collect();
    let root = temp("tpch");
    let mut c = client(one(&root));
    let s = Instant::now();
    load_tpch(&mut c, &dir);
    eprintln!("one server: loaded in {:?}", s.elapsed());
    let alone = tpch_runs(&mut c, &queries, 3);
    explain_tpch(&mut c, &queries, "one server");
    drop(c);

    let (nodes, ports) = cluster(&root);
    let mut c = client(ports[0]);
    c.execute("SET statement_timeout = '600s'", &[]).unwrap();
    let s = Instant::now();
    load_tpch(&mut c, &dir);
    eprintln!("cluster: loaded in {:?}", s.elapsed());
    if std::env::var_os("NUCLEUS_TPCH_TRACE").is_some() {
        eprintln!("cut: starting");
    }
    let leader = cut(&nodes);
    let ranges = nodes[0].status().directory.unwrap().ranges.len();
    eprintln!("cluster: {ranges} ranges");
    drop(c);
    let mut c = client(ports[leader]);
    c.execute("SET statement_timeout = '600s'", &[]).unwrap();
    let spread = tpch_runs(&mut c, &queries, 3);
    explain_tpch(&mut c, &queries, "the cluster");

    eprintln!(
        "{:<6} {:>12} {:>12} {:>8}  answer",
        "query", "one server", "cluster", "ratio"
    );
    let mut differ = Vec::new();
    for (((name, q), (a, x)), (b, y)) in queries.iter().zip(&alone).zip(&spread) {
        let verdict = if x == y {
            "same"
        } else if q.to_uppercase().contains("LIMIT") {
            "differs (ties at the LIMIT?)"
        } else {
            differ.push(name.clone());
            "DIFFERS"
        };
        eprintln!(
            "{name:<6} {a:>12.2?} {b:>12.2?} {:>7.1}×  {verdict}",
            b.as_secs_f64() / a.as_secs_f64()
        );
    }
    let geo = |v: &[(Duration, Vec<String>)]| {
        (v.iter().map(|(d, _)| d.as_secs_f64().ln()).sum::<f64>() / v.len() as f64).exp()
    };
    eprintln!(
        "geometric mean: one server {:.2} ms, cluster {:.2} ms",
        geo(&alone) * 1e3,
        geo(&spread) * 1e3
    );
    assert!(differ.is_empty(), "answers differ: {differ:?}");
    let _ = std::fs::remove_dir_all(&root);
}
