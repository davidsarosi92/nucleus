// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A cluster of real servers on 127.0.0.1 through failures (PLAN.md §M20
//! C5): five `nucleus server` processes, nodes of the cluster's ranges,
//! three voters a range; writers calling the replicated key-value store
//! all along — each its own key, through any server, the next one when a
//! server does not answer.  A node killed (`SIGKILL`) and started again;
//! the driver's node killed and started again; a node decommissioned; a
//! node lost for good, its replicas replaced once it is dead.  What each
//! writer reads is checked against what it wrote, as linearizability has
//! it: the value its last acknowledged write or read left, or one of its
//! writes whose answer was lost or unknown (such a write may take effect
//! at any time after, even after later ones acknowledged — gh #50); the
//! longest pause in
//! the writers' successes is measured for each failure, and the time to
//! replace a node — printed, for PLAN.md; a pause past [`PAUSE_BOUND`]
//! fails it.

mod ports;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_wire::kv::{Op, Reply};

/// A node is dead after this long unheard (`--node-dead-after`).
const DEAD_AFTER: u64 = 6;
const WRITERS: usize = 5;
/// The longest pause in the writers' successes a failure may cause: an
/// election and a directory's update take well under it; a stall until
/// the dead node is replaced (dead after 6 s, #38: inputs queued behind
/// a round each, fixed in §M21 T8) goes past it.
const PAUSE_BOUND: Duration = Duration::from_secs(5);

struct Server {
    child: Option<Child>,
    args: Vec<String>,
    log: PathBuf,
}

/// The wall clock in milliseconds: the test's events and the writers'
/// operations lined up (gh #50).
fn wall_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

impl Server {
    fn start(&mut self) {
        eprintln!("{} start {}", wall_ms(), self.log.display());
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
            eprintln!("{} kill {}", wall_ms(), self.log.display());
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A `nucleus` command's success and output — given up (killed, a
/// failure) past 30 s: a server that takes the connection and never
/// answers must fail the waits below, not hang the test (it did, on
/// Windows, for an hour and a half).
fn nucleus(args: &[&str]) -> (bool, String) {
    use std::io::Read;
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let drain = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            b
        })
    };
    let out = drain(Box::new(child.stdout.take().unwrap()));
    let err = drain(Box::new(child.stderr.take().unwrap()));
    let started = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = String::from_utf8_lossy(&out.join().unwrap()).into_owned()
        + &String::from_utf8_lossy(&err.join().unwrap());
    match status {
        Some(st) => (st.success(), text),
        None => (
            false,
            format!("nucleus {}: no answer in 30 s\n{text}", args.join(" ")),
        ),
    }
}

/// On a failure, the servers' logs' ends, for what CI cannot show
/// otherwise.
struct LogsOnFailure(PathBuf);

impl Drop for LogsOnFailure {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for i in 0..5 {
            let log = std::fs::read_to_string(self.0.join(format!("n{i}.log"))).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(40).collect();
            eprintln!("---- n{i}.log, its last {} lines", tail.len());
            for line in tail.iter().rev() {
                eprintln!("{line}");
            }
        }
    }
}

/// The rows of a query's answer, each its cells trimmed (the header and
/// the count left out).
fn rows(address: &str, q: &str) -> Vec<Vec<String>> {
    let (ok, out) = nucleus(&["sql", "-h", address, "-c", q]);
    if !ok {
        eprintln!("{address} {q}: {}", out.trim());
        return Vec::new();
    }
    out.lines()
        .skip(2)
        .filter(|l| !l.starts_with('('))
        .map(|l| l.split('|').map(|c| c.trim().to_string()).collect())
        .collect()
}

fn until(what: &str, limit: Duration, f: &mut dyn FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < limit, "{what}: not in {limit:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    start.elapsed()
}

/// What the writers saw: each success's time.
#[derive(Default)]
struct Seen {
    ok: Vec<Instant>,
    failed: u64,
    unknown: u64,
}

/// The longest stretch within `from..to` with no success.
fn longest_pause(seen: &Seen, from: Instant, to: Instant) -> Duration {
    let mut times: Vec<Instant> = seen
        .ok
        .iter()
        .copied()
        .filter(|&t| t >= from && t <= to)
        .collect();
    times.sort();
    let mut last = from;
    let mut longest = Duration::ZERO;
    for t in times.into_iter().chain([to]) {
        longest = longest.max(t - last);
        last = t;
    }
    longest
}

/// One writer: its key `01 w`, a counter put then read back, through the
/// servers in turn (the next when one does not answer).
/// What a writer's key may hold at the end: the value its last
/// acknowledged write or read left, and its writes whose answer was lost
/// or unknown and not yet seen.
struct Left {
    current: u64,
    pending: std::collections::BTreeSet<u64>,
}

fn writer(w: u8, ports: Vec<u16>, stop: Arc<AtomicBool>, seen: Arc<Mutex<Seen>>) -> Left {
    let key = vec![0x01, w];
    // The value the key holds as far as this writer knows (its last
    // acknowledged write, or its last read), the last value sent, and
    // the writes whose answer was lost or unknown: any of them may take
    // effect later — once, at any time, even after writes acknowledged
    // since (an indeterminate operation, as Jepsen's histories take it:
    // its interval never closes).
    let (mut current, mut sent) = (0u64, 0u64);
    let mut pending = std::collections::BTreeSet::new();
    let mut at = usize::from(w) % ports.len();
    let mut client: Option<nucleus_client::Client> = None;
    // Its last operations (wall-clock ms, the server's port, what, the
    // answer), shown with a stale read (gh #50: seen twice on Windows
    // CI, never in 300 traced runs).
    let mut hist: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    fn note(hist: &mut std::collections::VecDeque<String>, h: String) {
        if hist.len() == 40 {
            hist.pop_front();
        }
        hist.push_back(h);
    }
    while !stop.load(Ordering::Relaxed) {
        let c = match client.as_mut() {
            Some(c) => c,
            None => {
                let config = nucleus_client::Config {
                    host: "127.0.0.1".into(),
                    port: ports[at],
                    password: Some("nucleus".into()),
                    connect_timeout: Duration::from_secs(1),
                    read_timeout: Some(Duration::from_secs(15)),
                    ..Default::default()
                };
                match nucleus_client::Client::connect(config) {
                    Ok(c) => client.insert(c),
                    Err(_) => {
                        at = (at + 1) % ports.len();
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                }
            }
        };
        let put = Op::Put {
            key: key.clone(),
            value: (sent + 1).to_be_bytes().to_vec(),
        };
        let t0 = wall_ms();
        let answer = c.kv(&put, 0);
        note(
            &mut hist,
            format!(
                "{t0}..{} port {} put {} -> {:?}",
                wall_ms(),
                ports[at],
                sent + 1,
                answer
                    .as_ref()
                    .map(|r| format!("{r:?}"))
                    .map_err(|e| e.to_string())
            ),
        );
        let mut lock = seen.lock().unwrap();
        match answer {
            Ok(Reply::Done(_)) => {
                sent += 1;
                current = sent;
                lock.ok.push(Instant::now());
            }
            Ok(Reply::Unknown) => {
                sent += 1;
                pending.insert(sent);
                lock.unknown += 1;
                continue;
            }
            // Not served there now (a node gone, say): the next server.
            // (Moved: a transaction's command's only.)
            Ok(Reply::Unavailable | Reply::Moved) => {
                lock.failed += 1;
                drop(lock);
                client = None;
                at = (at + 1) % ports.len();
                continue;
            }
            // Its answer lost: it may have taken effect.
            Err(_) => {
                sent += 1;
                pending.insert(sent);
                lock.failed += 1;
                drop(lock);
                client = None;
                at = (at + 1) % ports.len();
                continue;
            }
        }
        drop(lock);
        let get = Op::Get { key: key.clone() };
        let t0 = wall_ms();
        let got = c.kv(&get, 0);
        note(
            &mut hist,
            format!(
                "{t0}..{} port {} get -> {:?}",
                wall_ms(),
                ports[at],
                got.as_ref()
                    .map(|r| format!("{r:?}"))
                    .map_err(|e| e.to_string())
            ),
        );
        match got {
            Ok(Reply::Done(v)) => {
                let v = v.map_or(0, |v| u64::from_be_bytes(v.try_into().unwrap()));
                let late = v != current && pending.remove(&v);
                if late && v < current {
                    // Legal, and worth seeing: a write given up on, taken
                    // effect after later ones.
                    eprintln!(
                        "writer {w} read {v}: its write of {v} (answer lost or unknown) took \
                         effect after the one of {current}"
                    );
                }
                if v != current && !late {
                    eprintln!("writer {w}, its last operations:");
                    for h in &hist {
                        eprintln!("  {h}");
                    }
                }
                assert!(
                    v == current || late,
                    "writer {w} read {v}: the key held {current} (sent {sent}; answers \
                     lost or unknown: {pending:?})"
                );
                current = v;
                seen.lock().unwrap().ok.push(Instant::now());
            }
            Ok(_) => seen.lock().unwrap().failed += 1,
            Err(_) => {
                seen.lock().unwrap().failed += 1;
                client = None;
                at = (at + 1) % ports.len();
            }
        }
    }
    Left { current, pending }
}

#[test]
fn a_cluster_of_servers_through_failures() {
    let root = std::env::temp_dir().join(format!("nucleus-c5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ports = ports::spare_ports(5);
    let at = |i: usize| format!("127.0.0.1:{}", ports[i]);
    let dir = |i: usize| root.join(format!("n{i}"));
    let (ok, out) = nucleus(&[
        "cluster",
        "init",
        dir(0).to_str().unwrap(),
        "--address",
        &at(0),
        "--locality",
        "zone=a",
    ]);
    assert!(ok, "{out}");
    let started = Instant::now();
    // (Dropped after the servers: they are killed first, their logs whole.)
    let _logs = LogsOnFailure(root.clone());
    let mut servers: Vec<Server> = (0..5)
        .map(|i| {
            let mut args = vec![
                "server".to_string(),
                dir(i).to_str().unwrap().to_string(),
                "--listen".into(),
                at(i),
                "--locality".into(),
                format!("zone={}", ["a", "b", "c", "d", "e"][i]),
                "--node-dead-after".into(),
                DEAD_AFTER.to_string(),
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

    // Who is where, as server `i` knows: each node's id, address, voters,
    // ranges led and whether it runs the driver.
    let nodes = |i: usize| -> Vec<(String, String, usize, usize, bool)> {
        rows(
            &at(i),
            "SELECT node_id, address, voters, leaders, driver FROM nc_catalog.nodes \
             WHERE state = 'active' ORDER BY node_id",
        )
        .into_iter()
        .filter(|r| r.len() == 5)
        .map(|r| {
            (
                r[0].clone(),
                r[1].clone(),
                r[2].parse().unwrap_or(0),
                r[3].parse().unwrap_or(0),
                r[4] == "t",
            )
        })
        .collect()
    };
    let index_of = |address: &str| (0..5).find(|&i| at(i) == address).unwrap();
    // A node holding voters that `fits`, as server `i` knows them — a
    // moment after a restart its directory may not say them yet (aarch64
    // and x86_64 CI): asked again, 60 s at most, then what it said shown.
    let with_voters = |i: usize, fits: &dyn Fn(&(String, String, usize, usize, bool)) -> bool| {
        let t = Instant::now();
        loop {
            let n = nodes(i);
            if let Some(r) = n.iter().find(|r| r.2 > 0 && fits(r)) {
                return (r.0.clone(), r.1.clone());
            }
            assert!(
                t.elapsed() < Duration::from_secs(60),
                "no node with voters in 60 s, as server {i} knows them: {n:?}; its ranges: {:?}",
                rows(&at(i), "SELECT * FROM nc_catalog.cluster_ranges")
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    // Every range on three voters, none on `without`.
    let placed = |i: usize, without: &[String]| {
        let r = rows(&at(i), "SELECT voters FROM nc_catalog.cluster_ranges");
        // The system range and the data's — more once the load split one
        // (gh #46: three ranges, each on the three nodes left, read as
        // "not replaced" for 120 s).
        r.len() >= 2
            && r.iter().all(|r| {
                let v: Vec<&str> = r[0].split(',').collect();
                v.len() == 3 && !v.iter().any(|n| without.iter().any(|w| w == n))
            })
    };
    // A server caught up: a member in every range the directory says it
    // is a voter of.
    let caught_up = |i: usize| {
        let mine = rows(
            &at(i),
            "SELECT count(*) FROM nc_catalog.nodes WHERE self AND voters = \
             (SELECT count(role) FROM nc_catalog.cluster_ranges)",
        );
        mine.first().is_some_and(|r| r[0] == "1")
    };
    until(
        "five nodes, every range on three",
        Duration::from_secs(60),
        &mut || nodes(1).len() == 5 && placed(1, &[]),
    );
    let up = started.elapsed();

    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let writers: Vec<_> = (0..WRITERS as u8)
        .map(|w| {
            let (ports, stop, seen) = (ports.clone(), stop.clone(), seen.clone());
            std::thread::spawn(move || writer(w, ports, stop, seen))
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    let mut report = vec![format!("up, every range on three of five: {up:?}")];
    let mut pauses: Vec<Duration> = Vec::new();

    // 1. A node holding voters, leading none, not the driver: killed,
    // started again before it is dead.
    let n = nodes(1);
    let victim = n
        .iter()
        .find(|(_, _, v, l, d)| *v > 0 && *l == 0 && !d)
        .map(|r| index_of(&r.1));
    if let Some(v) = victim {
        let t = Instant::now();
        servers[v].kill();
        std::thread::sleep(Duration::from_secs(2));
        servers[v].start();
        let back = until(
            "the follower caught up",
            Duration::from_secs(60),
            &mut || caught_up(v),
        );
        std::thread::sleep(Duration::from_secs(1));
        let pause = longest_pause(&seen.lock().unwrap(), t, Instant::now());
        pauses.push(pause);
        report.push(format!(
            "a follower killed, started 2 s later: caught up {back:?} after; longest pause {pause:?}"
        ));
    }

    // 2. The driver's node — the ranges' leader too, as it started —
    // killed, started again before it is dead.
    // (Looked at until a node is told to run it: just after the
    // follower's restart the catalog may name none a moment, or not
    // answer — Windows CI.)
    let mut n = Vec::new();
    until("a driver named", Duration::from_secs(30), &mut || {
        n = nodes(1);
        n.iter().any(|r| r.4)
    });
    let d = index_of(&n.iter().find(|r| r.4).expect("a driver").1);
    let leads = n.iter().find(|r| r.4).unwrap().3;
    let t = Instant::now();
    servers[d].kill();
    let other = (d + 1) % 5;
    let driver_again = until("a new driver", Duration::from_secs(60), &mut || {
        nodes(other).iter().any(|r| r.4 && r.1 != at(d))
    });
    std::thread::sleep(Duration::from_secs(1));
    servers[d].start();
    until(
        "the old driver's node caught up",
        Duration::from_secs(60),
        &mut || caught_up(d),
    );
    std::thread::sleep(Duration::from_secs(1));
    let pause = longest_pause(&seen.lock().unwrap(), t, Instant::now());
    pauses.push(pause);
    report.push(format!(
        "the driver's node (leading {leads} ranges) killed: a new driver in {driver_again:?}; \
         longest pause {pause:?}"
    ));

    // 2b. The cluster's first node — joined by no address — down past
    // dead: its replicas replaced meanwhile; started again, it finds the
    // cluster through the addresses it kept (it did not, at first) and
    // lets go of the members it held.
    let first_id = nodes(1)
        .iter()
        .find(|r| r.1 == at(0))
        .map(|r| r.0.clone())
        .expect("the first node");
    let t = Instant::now();
    servers[0].kill();
    let replaced = until(
        "the first node's replicas replaced",
        Duration::from_secs(120),
        &mut || placed(1, std::slice::from_ref(&first_id)),
    );
    servers[0].start();
    let back = until("the first node back", Duration::from_secs(60), &mut || {
        caught_up(0)
    });
    let pause = longest_pause(&seen.lock().unwrap(), t, Instant::now());
    pauses.push(pause);
    report.push(format!(
        "the first node down past dead: replaced {replaced:?} after; started again, back in \
         {back:?}; longest pause {pause:?}"
    ));

    // 3. A node holding voters decommissioned — one found as the second
    // server knows them (a moment after a restart its directory may not
    // say them yet: aarch64 CI; asked again, 60 s at most).
    let (id, address) = with_voters(1, &|r| !r.4);
    let leaving = index_of(&address);
    let asked = (leaving + 1) % 5;
    let t = Instant::now();
    let (ok, out) = nucleus(&["cluster", "decommission", &id, "--wait", "-h", &at(asked)]);
    assert!(ok && out.contains("gone"), "{out}");
    let gone = t.elapsed();
    let pause = longest_pause(&seen.lock().unwrap(), t, Instant::now());
    pauses.push(pause);
    report.push(format!(
        "a node decommissioned: gone in {gone:?}; longest pause {pause:?}"
    ));

    // 4. A node holding voters lost for good: its replicas replaced once
    // it is dead.
    let watcher = (0..5).find(|&i| i != leaving).unwrap();
    let (lost_id, lost_address) = with_voters(watcher, &|r| {
        index_of(&r.1) != leaving && index_of(&r.1) != watcher
    });
    let lost = index_of(&lost_address);
    let watcher = (0..5).find(|&i| i != leaving && i != lost).unwrap();
    let t = Instant::now();
    servers[lost].kill();
    let mut looks = 0;
    let replaced = until(
        "the lost node's replicas replaced",
        Duration::from_secs(120),
        &mut || {
            let done = placed(watcher, std::slice::from_ref(&lost_id));
            looks += 1;
            // Not yet, a long while: the directory as the watcher sees it,
            // for the failure's reader (gh #46).
            if !done && looks % 300 == 0 {
                for q in [
                    "SELECT * FROM nc_catalog.nodes ORDER BY node_id",
                    "SELECT * FROM nc_catalog.cluster_ranges",
                ] {
                    eprintln!("{q}: {:?}", rows(&at(watcher), q));
                }
            }
            done
        },
    );
    std::thread::sleep(Duration::from_secs(1));
    let pause = longest_pause(&seen.lock().unwrap(), t, Instant::now());
    pauses.push(pause);
    report.push(format!(
        "a node lost for good: replaced {replaced:?} after (dead after {DEAD_AFTER} s: \
         {:?} beyond); longest pause {pause:?}",
        replaced.saturating_sub(Duration::from_secs(DEAD_AFTER))
    ));

    // The writers stopped: what each acknowledged last is read through
    // every server left.
    stop.store(true, Ordering::Relaxed);
    let left: Vec<Left> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    let last: Vec<u64> = left.iter().map(|l| l.current).collect();
    for i in (0..5).filter(|&i| i != lost && i != leaving) {
        let mut c = nucleus_client::Client::connect(nucleus_client::Config {
            host: "127.0.0.1".into(),
            port: ports[i],
            password: Some("nucleus".into()),
            ..Default::default()
        })
        .unwrap();
        for (w, l) in left.iter().enumerate() {
            let Ok(Reply::Done(Some(v))) = c.kv(
                &Op::Get {
                    key: vec![0x01, w as u8],
                },
                0,
            ) else {
                panic!("writer {w}'s key not read through server {i}");
            };
            let v = u64::from_be_bytes(v.try_into().unwrap());
            assert!(
                v == l.current || l.pending.contains(&v),
                "writer {w}'s key read {v} through server {i}: it held {} (answers lost \
                 or unknown: {:?})",
                l.current,
                l.pending
            );
        }
    }
    let s = seen.lock().unwrap();
    report.push(format!(
        "{} calls answered, {} failed (tried again elsewhere), {} unknown; writes acknowledged {last:?}",
        s.ok.len(),
        s.failed,
        s.unknown
    ));
    drop(s);

    // Idle: the processor time of each server left over 5 s.
    let cpu = |pid: u32| -> f64 {
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        // [[dd-]hh:]mm:ss.cc
        out.rsplit(':')
            .enumerate()
            .map(|(k, p)| p.parse::<f64>().unwrap_or(0.0) * 60f64.powi(k as i32))
            .sum()
    };
    if cfg!(unix) {
        let live: Vec<(usize, u32)> = (0..5)
            .filter(|&i| i != lost)
            .filter_map(|i| servers[i].pid().map(|p| (i, p)))
            .collect();
        let before: Vec<f64> = live.iter().map(|&(_, p)| cpu(p)).collect();
        std::thread::sleep(Duration::from_secs(5));
        let driver = nodes(watcher).iter().find(|r| r.4).map(|r| index_of(&r.1));
        let mut idle = Vec::new();
        for (k, &(i, p)) in live.iter().enumerate() {
            let pct = (cpu(p) - before[k]) / 5.0 * 100.0;
            idle.push(format!(
                "n{i}{} {pct:.1}%",
                if Some(i) == driver { " (driver)" } else { "" }
            ));
        }
        report.push(format!("idle, a processor's share: {}", idle.join(", ")));
    }
    for line in &report {
        eprintln!("c5: {line}");
    }
    assert!(
        pauses.iter().all(|&p| p <= PAUSE_BOUND),
        "a pause past {PAUSE_BOUND:?}: {pauses:?} (the report above)"
    );
    drop(servers);
    let _ = std::fs::remove_dir_all(&root);
}

/// A server's database moved into a cluster as docs/cluster.md says: its
/// schema as SQL, its rows read from it as a foreign server.
#[test]
fn a_database_moved_in() {
    let root = std::env::temp_dir().join(format!("nucleus-cluster-move-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let [old, node, sql] = ports::spare_ports(3)[..] else {
        unreachable!()
    };
    let at = |port: u16| format!("127.0.0.1:{port}");
    let dir = |name: &str| root.join(name).to_str().unwrap().to_string();
    let (ok, out) = nucleus(&["cluster", "init", &dir("n"), "--address", &at(node)]);
    assert!(ok, "{out}");
    let mut servers = [
        vec!["server".into(), dir("old"), "--listen".into(), at(old)],
        vec![
            "server".into(),
            dir("n"),
            "--listen".into(),
            at(node),
            "--cluster-sql".into(),
            at(sql),
        ],
    ]
    .map(|args| Server {
        child: None,
        log: root.join(format!(
            "{}.log",
            args[1].rsplit(['/', '\\']).next().unwrap()
        )),
        args,
    });
    for s in &mut servers {
        s.start();
    }
    for port in [old, sql] {
        until("a server to answer", Duration::from_secs(30), &mut || {
            nucleus(&["sql", "-h", &at(port), "-c", "SELECT 1"]).0
        });
    }
    let run = |port: u16, q: &str| {
        let (ok, out) = nucleus(&["sql", "-h", &at(port), "-c", q]);
        assert!(ok, "{q}: {out}");
        out
    };
    run(
        old,
        "CREATE SCHEMA app; CREATE TYPE mood AS ENUM ('sad', 'ok');
         CREATE TABLE app.customer (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
             name text NOT NULL, m mood, up text GENERATED ALWAYS AS (upper(name)) STORED);
         CREATE TABLE app.orders (id bigserial PRIMARY KEY,
             customer integer REFERENCES app.customer (id), total numeric(10,2), tags text[]);
         CREATE TABLE app.log (what text);
         CREATE FUNCTION app.noted() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN INSERT INTO app.log VALUES ('row ' || NEW.id); RETURN NEW; END $$;
         CREATE TRIGGER t AFTER INSERT ON app.customer FOR EACH ROW EXECUTE FUNCTION app.noted();
         INSERT INTO app.customer (name, m) SELECT 'név ' || g, 'ok' FROM generate_series(1, 20) g;
         INSERT INTO app.orders (customer, total, tags)
             SELECT 1 + g % 20, g / 10.0, ARRAY['x', NULL] FROM generate_series(1, 300) g",
    );
    let (ok, schema) = nucleus(&["dump", "--schema", "-h", &at(old)]);
    assert!(ok, "{schema}");
    run(sql, &schema);
    run(
        sql,
        &format!(
            "CREATE SECRET old_pw VALUE 'nucleus';
             CREATE SERVER old FOREIGN DATA WRAPPER nucleus
                 OPTIONS (host '127.0.0.1', port '{old}', tls 'off');
             CREATE USER MAPPING FOR PUBLIC SERVER old
                 OPTIONS (user 'nucleus', secret 'old_pw');
             ATTACH SERVER old AS old_app OPTIONS (schema 'app');
             ALTER TABLE app.customer DISABLE TRIGGER USER;
             INSERT INTO app.customer (id, name, m) OVERRIDING SYSTEM VALUE
                 SELECT id, name, m FROM old_app.customer;
             ALTER TABLE app.customer ENABLE TRIGGER USER;
             INSERT INTO app.log SELECT * FROM old_app.log;
             INSERT INTO app.orders SELECT * FROM old_app.orders WHERE id < 100;
             INSERT INTO app.orders SELECT * FROM old_app.orders WHERE id >= 100;
             SELECT setval('app.customer_id_seq', max(id)) FROM app.customer;
             SELECT setval('app.orders_id_seq', max(id)) FROM app.orders;
             DETACH old_app; DROP SERVER old CASCADE; DROP SECRET old_pw"
        ),
    );
    for q in [
        "SELECT md5(string_agg(c::text, ',' ORDER BY id)) FROM app.customer c",
        "SELECT md5(string_agg(o::text, ',' ORDER BY id)) FROM app.orders o",
        "SELECT count(*), min(what) FROM app.log",
        "INSERT INTO app.customer (name) VALUES ('new') RETURNING id, up",
        "INSERT INTO app.orders (customer) VALUES (21) RETURNING id",
    ] {
        let (there, here) = (run(old, q), run(sql, q));
        assert_eq!(there, here, "{q}");
    }
    drop(servers);
    let _ = std::fs::remove_dir_all(&root);
}
