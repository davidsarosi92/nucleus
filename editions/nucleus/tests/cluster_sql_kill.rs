// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL on a cluster of real servers through a node's death (PLAN.md
//! §M21 T7): three `nucleus server` processes on 127.0.0.1, nodes of the
//! cluster's ranges, each serving SQL on the ranges (`--cluster-sql`).
//! Clients of every server move money between accounts all along —
//! each transfer one transaction over keys of ranges led by different
//! nodes — while one node is killed (`SIGKILL`) and started again.  The
//! total never changes, through every server: a transfer whose answer was
//! lost happened whole or not at all.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nucleus_client::Value;

const N: i64 = 10;
const EACH: i64 = 1_000;

struct Server {
    child: Option<Child>,
    args: Vec<String>,
    log: PathBuf,
}

impl Server {
    fn start(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&self.args)
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

/// On a failure, the servers' logs' ends.
struct LogsOnFailure(PathBuf);

impl Drop for LogsOnFailure {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for i in 0..3 {
            let log = std::fs::read_to_string(self.0.join(format!("n{i}.log"))).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(30).collect();
            eprintln!("---- n{i}.log, its last {} lines", tail.len());
            for line in tail.iter().rev() {
                eprintln!("{line}");
            }
        }
    }
}

fn connect(port: u16) -> Option<nucleus_client::Client> {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    })
    .ok()
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::Integer(n) => i64::from(*n),
        other => panic!("not an integer: {other:?}"),
    }
}

/// `sql` through the SQL port `port` until it succeeds, within `limit`.
fn until_ok(port: u16, sql: &str, limit: Duration) -> Vec<Vec<Value>> {
    let start = Instant::now();
    loop {
        let last = match connect(port) {
            Some(mut c) => match c.rows(sql, &[]) {
                Ok(r) => return r,
                Err(e) => e.to_string(),
            },
            None => "no connection".into(),
        };
        assert!(start.elapsed() < limit, "{sql}: not in {limit:?}: {last}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A client moving money through the SQL ports in turn (the next when
/// one does not answer); its transfers that committed, and those whose
/// answer was lost.
fn mover(
    w: u64,
    ports: Vec<u16>,
    stop: Arc<AtomicBool>,
    lost: Arc<AtomicU64>,
    moved: Arc<AtomicU64>,
) -> u64 {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ w;
    let mut at = w as usize % ports.len();
    let mut client = None;
    let mut done = 0;
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = client.as_mut() else {
            client = connect(ports[at]);
            if client.is_none() {
                at = (at + 1) % ports.len();
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        };
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let from = (seed >> 33) as i64 % N;
        let to = (from + 1 + (seed >> 40) as i64 % (N - 1)) % N;
        let amount = 1 + (seed >> 50) as i64 % 10;
        let sql = format!(
            "BEGIN; \
             UPDATE accounts SET balance = balance - {amount} WHERE id = {from}; \
             UPDATE accounts SET balance = balance + {amount} WHERE id = {to}; \
             COMMIT"
        );
        match c.execute(&sql, &[]) {
            Ok(_) => {
                done += 1;
                moved.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                let s = e.to_string();
                if s.contains("40001") || s.contains("serialize") {
                    // A conflict: rolled back, tried anew.
                    let _ = c.execute("ROLLBACK", &[]);
                } else {
                    // The server gone, or the outcome unknown: the next.
                    if !s.contains("58030") {
                        lost.fetch_add(1, Ordering::Relaxed);
                    }
                    client = None;
                    at = (at + 1) % ports.len();
                }
            }
        }
    }
    done
}

#[test]
fn sql_on_a_cluster_through_a_nodes_death() {
    let root = std::env::temp_dir().join(format!("nucleus-csql-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ports: Vec<u16> = {
        let ls: Vec<_> = (0..6)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        ls.iter().map(|l| l.local_addr().unwrap().port()).collect()
    };
    let (node_ports, sql_ports) = (ports[..3].to_vec(), ports[3..].to_vec());
    let at = |i: usize| format!("127.0.0.1:{}", node_ports[i]);
    let dir = |i: usize| root.join(format!("n{i}"));
    let init = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "cluster",
            "init",
            dir(0).to_str().unwrap(),
            "--address",
            &at(0),
            "--locality",
            "zone=a",
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let _logs = LogsOnFailure(root.clone());
    let mut servers: Vec<Server> = (0..3)
        .map(|i| {
            let mut args = vec![
                "server".to_string(),
                dir(i).to_str().unwrap().to_string(),
                "--listen".into(),
                at(i),
                "--locality".into(),
                format!("zone={}", ["a", "b", "c"][i]),
                "--cluster-sql".into(),
                format!("127.0.0.1:{}", sql_ports[i]),
            ];
            if i > 0 {
                args.extend(["--join".into(), at(0)]);
            }
            let mut s = Server {
                child: None,
                args,
                log: root.join(format!("n{i}.log")),
            };
            s.start();
            s
        })
        .collect();
    let limit = Duration::from_secs(90);
    until_ok(
        sql_ports[0],
        "CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance INT NOT NULL)",
        limit,
    );
    let values: Vec<String> = (0..N).map(|i| format!("({i}, {EACH})")).collect();
    until_ok(
        sql_ports[0],
        &format!("INSERT INTO accounts VALUES {}", values.join(", ")),
        limit,
    );
    let total = |port: u16| {
        let r = until_ok(port, "SELECT count(*), sum(balance) FROM accounts", limit);
        (int(&r[0][0]), int(&r[0][1]))
    };
    for &p in &sql_ports {
        assert_eq!(total(p), (N, N * EACH), "before, through {p}");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let lost = Arc::new(AtomicU64::new(0));
    let moved = Arc::new(AtomicU64::new(0));
    let movers: Vec<_> = (0..3)
        .map(|w| {
            let (ports, stop, lost, moved) =
                (sql_ports.clone(), stop.clone(), lost.clone(), moved.clone());
            std::thread::spawn(move || mover(w, ports, stop, lost, moved))
        })
        .collect();
    std::thread::sleep(Duration::from_secs(3));
    // A node killed, started again 3 s later.
    servers[2].kill();
    std::thread::sleep(Duration::from_secs(3));
    servers[2].start();
    // Transfers go on after it is back: ten more, however slow the
    // machine's disk (a round of consensus syncs; a CI runner's sync can
    // take tens of milliseconds) — within a bound.
    let back = moved.load(Ordering::Relaxed);
    let until = Instant::now() + Duration::from_secs(120);
    std::thread::sleep(Duration::from_secs(5));
    while moved.load(Ordering::Relaxed) < back + 10 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::Relaxed);
    let moved: u64 = movers.into_iter().map(|m| m.join().unwrap()).sum();
    eprintln!(
        "{moved} transfers committed, {} answers lost, through a node killed and started again",
        lost.load(Ordering::Relaxed)
    );
    assert!(
        moved >= back + 10,
        "only {moved} transfers, {back} of them before the node was back"
    );
    for &p in &sql_ports {
        assert_eq!(total(p), (N, N * EACH), "after, through {p}");
    }
    drop(servers);
    let _ = std::fs::remove_dir_all(&root);
}
