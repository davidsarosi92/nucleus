// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Live queries against a server killed mid-run (PLAN.md §M16.6 S5):
//! three writers commit random inserts, updates (a primary key's
//! included), deletes and upserts over the network, while subscribers
//! keep four queries' results — one kept by the rows a commit wrote, two
//! alike sharing their runs, a join run whole.  `nucleus server` is
//! killed (`SIGKILL` on Unix) and started again three times; the clients
//! reconnect, and the subscribers subscribe again and get the whole
//! result.  After every batch a subscriber's result is the query's at the
//! batch's commit (no batch lost or doubled), and at the end it is the
//! query's now.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Error, Subscription, TxnStatus, Value};

/// Commits the writers make in all.
const COMMITS: u64 = 3000;

const QUERIES: [&str; 4] = [
    "SELECT id, v FROM t WHERE g = 3",
    "SELECT g, count(*), sum(id) FROM t GROUP BY g",
    "SELECT g, count(*), sum(id) FROM t GROUP BY g",
    "SELECT t.id, k.name FROM t JOIN k ON k.g = t.g WHERE t.id % 7 = 0",
];

/// The server, killed when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `nucleus server` on `dir`, keeping an hour of history; its port.
fn start(dir: &str) -> (Server, u16) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["server", dir, "--listen", "127.0.0.1:0", "--history", "1h"])
        .env_remove("NUCLEUS_PASSWORD")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Its first lines: a recovery's report perhaps, then where it listens.
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("127.0.0.1:") {
        line.clear();
        if std::io::BufRead::read_line(&mut stderr, &mut line).unwrap() == 0 {
            break;
        }
    }
    let port = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("127.0.0.1:"))
        .and_then(|p| {
            p.trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    (Server(child), port)
}

fn connect(port: &Mutex<u16>) -> Option<Client> {
    Client::connect(Config {
        port: *port.lock().unwrap(),
        connect_timeout: Duration::from_secs(2),
        ..Config::default()
    })
    .ok()
}

/// Rows as text, sorted: a multiset to compare.
fn sorted(rows: &[Vec<Value>]) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

/// A writer's transaction: one to four writes, committed.  Whether the
/// writers are done.
fn write(c: &mut Client, rng: &mut u64, commits: &AtomicU64) -> Result<bool, Error> {
    if commits.load(Ordering::Relaxed) >= COMMITS {
        return Ok(true);
    }
    let mut next = |n: u64| {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        *rng % n
    };
    let mut sql = vec!["BEGIN".to_string()];
    for _ in 0..1 + next(4) {
        let (id, g, v) = (1 + next(3000), next(10), next(1000));
        sql.push(match next(6) {
            0 => format!("INSERT INTO t VALUES ({id}, {g}, 'w{v}') ON CONFLICT (id) DO NOTHING"),
            1 => format!(
                "INSERT INTO t VALUES ({id}, {g}, 'u{v}') \
                 ON CONFLICT (id) DO UPDATE SET g = excluded.g, v = excluded.v"
            ),
            2 => format!("UPDATE t SET g = {g}, v = 'x{v}' WHERE id = {id}"),
            // A primary key changed: a row gone under one key, come under
            // another (a key taken refuses the transaction).
            3 => format!("UPDATE t SET id = {} WHERE id = {id}", 1 + next(3000)),
            4 => format!("DELETE FROM t WHERE id = {id}"),
            // The join's other table.
            _ => format!("UPDATE k SET name = 'k{v}' WHERE g = {g}"),
        });
    }
    sql.push("COMMIT".to_string());
    for s in &sql {
        if let Err(e) = c.execute(s, &[]) {
            if matches!(e, Error::Server(_)) && c.status() != TxnStatus::Idle {
                // A conflict, a key taken: rolled back.
                let _ = c.execute("ROLLBACK", &[]);
            }
            return Err(e);
        }
    }
    commits.fetch_add(1, Ordering::Relaxed);
    Ok(false)
}

/// The query's result at the subscription's commit.
fn at(c: &mut Client, sub: &Subscription, query: &str) -> Result<Vec<String>, Error> {
    c.execute(&format!("BEGIN READ ONLY AS OF COMMIT {}", sub.at()), &[])?;
    let rows = c.rows(query, &[]);
    let _ = c.execute("COMMIT", &[]);
    Ok(sorted(&rows?))
}

/// What a subscriber saw.
#[derive(Default, Debug)]
struct Seen {
    subscribed: u64,
    batches: u64,
}

/// A subscriber: subscribed (again after each lost connection), each
/// batch checked against the query at its commit, until the writers are
/// done and its result is the query's now.
fn subscriber(port: Arc<Mutex<u16>>, done: Arc<AtomicBool>, query: &str) -> Seen {
    let mut seen = Seen::default();
    let until = Instant::now() + Duration::from_secs(180);
    loop {
        assert!(Instant::now() < until, "{query}: no end ({seen:?})");
        let Some(mut c) = connect(&port) else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let Ok(mut sub) = c.subscribe(query, &[]) else {
            continue;
        };
        seen.subscribed += 1;
        // The whole result, again.
        match at(&mut c, &sub, query) {
            Ok(want) => assert_eq!(sorted(sub.rows()), want, "{query} at {}", sub.at()),
            Err(Error::Server(e)) => panic!("{query} at {}: {e:?}", sub.at()),
            Err(_) => continue,
        }
        loop {
            // Read before the wait: an empty one after it means the
            // result has every commit.
            let finished = done.load(Ordering::SeqCst);
            match sub.changes(&mut c, 300) {
                Ok(batch) if batch.is_empty() => {
                    if finished {
                        let now = c.rows(query, &[]).map(|r| sorted(&r));
                        if let Ok(now) = now {
                            assert_eq!(sorted(sub.rows()), now, "{query} at the end");
                            return seen;
                        }
                        break;
                    }
                }
                Ok(_) => {
                    seen.batches += 1;
                    match at(&mut c, &sub, query) {
                        Ok(want) => {
                            assert_eq!(sorted(sub.rows()), want, "{query} at {}", sub.at())
                        }
                        Err(Error::Server(e)) => panic!("{query} at {}: {e:?}", sub.at()),
                        Err(_) => break,
                    }
                }
                Err(Error::Server(e)) => panic!("{query}: {e:?}"),
                // The connection lost: subscribed again.
                Err(_) => break,
            }
        }
    }
}

#[test]
fn live_queries_survive_a_killed_server() {
    let dir = std::env::temp_dir().join(format!("nucleus-live-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let d = dir.to_str().unwrap().to_string();
    let (mut server, p) = start(&d);
    let port = Arc::new(Mutex::new(p));
    {
        let mut c = connect(&port).expect("connected");
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY, g INT NOT NULL, v TEXT)",
            "INSERT INTO t SELECT x, x % 10, md5(x::text) FROM generate_series(1, 2000) x",
            "CREATE TABLE k (g INT PRIMARY KEY, name TEXT)",
            "INSERT INTO k SELECT x, 'k' || x FROM generate_series(0, 9) x",
        ] {
            c.execute(sql, &[]).unwrap();
        }
    }
    let commits = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let mut subscribers = Vec::new();
    for q in QUERIES {
        let (port, done) = (port.clone(), done.clone());
        subscribers.push(std::thread::spawn(move || subscriber(port, done, q)));
    }
    let mut writers = Vec::new();
    for w in 0..3u64 {
        let (port, commits) = (port.clone(), commits.clone());
        writers.push(std::thread::spawn(move || {
            let mut rng = 0x9E37_79B9_7F4A_7C15 ^ ((w + 1) * 0x1234_5678);
            let mut c: Option<Client> = None;
            loop {
                let Some(conn) = c.as_mut() else {
                    c = connect(&port);
                    if c.is_none() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    continue;
                };
                match write(conn, &mut rng, &commits) {
                    Ok(true) => return,
                    Ok(false) | Err(Error::Server(_)) => {}
                    Err(_) => c = None,
                }
            }
        }));
    }
    // Killed at a quarter of the commits, half and three quarters.
    for k in 1..=3u64 {
        let until = Instant::now() + Duration::from_secs(60);
        while commits.load(Ordering::Relaxed) < k * COMMITS / 4 {
            assert!(
                Instant::now() < until && writers.iter().all(|t| !t.is_finished()),
                "no progress to kill {k}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(server);
        let (s, p) = start(&d);
        server = s;
        *port.lock().unwrap() = p;
    }
    for t in writers {
        t.join().unwrap();
    }
    done.store(true, Ordering::SeqCst);
    let seen: Vec<Seen> = subscribers.into_iter().map(|t| t.join().unwrap()).collect();
    for (q, s) in QUERIES.iter().zip(&seen) {
        // Subscribed at the start and after each kill at least.
        assert!(s.subscribed >= 4, "{q}: {s:?}");
        assert!(s.batches >= 50, "{q}: {s:?}");
    }
    eprintln!("{seen:?}");
    drop(server);
    std::fs::remove_dir_all(&dir).unwrap();
}
