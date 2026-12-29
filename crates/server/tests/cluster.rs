// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Automatic failover (PLAN.md §M17.5 R4c, R4d): a primary and its
//! replicas (and a witness), each pair of them through a proxy that a
//! test cuts and heals.  The primary cut off loses its lease and stops
//! taking writes; only after that is a replica elected and promoted;
//! never do two take writes at once; healed, the old primary gets no
//! lease again.  Under load, no answered commit is lost, and the other
//! replica follows the new primary.

use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options};
use nucleus_server::cluster::{ClusterConfig, Member};
use nucleus_server::replication::{Primary, Replica, ReplicaConfig};

/// A TCP proxy to `target` that can be cut (every connection closed, new
/// ones refused) and healed.
struct Proxy {
    addr: SocketAddr,
    cut: Arc<AtomicBool>,
    live: Arc<Mutex<Vec<TcpStream>>>,
    /// How late each chunk passes, in ms (R7's chaos).
    delay: Arc<AtomicU64>,
}

impl Proxy {
    fn new(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let live: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let delay = Arc::new(AtomicU64::new(0));
        let (c, l, late) = (Arc::clone(&cut), Arc::clone(&live), Arc::clone(&delay));
        std::thread::spawn(move || {
            for inbound in listener.incoming() {
                let Ok(inbound) = inbound else { continue };
                if c.load(Ordering::Acquire) {
                    continue;
                }
                let Ok(outbound) = TcpStream::connect(target) else {
                    continue;
                };
                let mut keep = l.lock().unwrap();
                keep.push(inbound.try_clone().unwrap());
                keep.push(outbound.try_clone().unwrap());
                drop(keep);
                for (mut from, mut to) in [
                    (inbound.try_clone().unwrap(), outbound.try_clone().unwrap()),
                    (outbound, inbound),
                ] {
                    let late = Arc::clone(&late);
                    std::thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut buf = [0u8; 16 << 10];
                        while let Ok(n) = from.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                            let ms = late.load(Ordering::Acquire);
                            if ms > 0 {
                                std::thread::sleep(Duration::from_millis(ms));
                            }
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                        let _ = from.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self {
            addr,
            cut,
            live,
            delay,
        }
    }

    fn set_cut(&self, cut: bool) {
        self.cut.store(cut, Ordering::Release);
        if cut {
            for s in self.live.lock().unwrap().drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-cluster-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn open(d: &Path) -> Database {
    Database::open(
        d.join("db"),
        Options {
            replication: true,
            wal_segment_bytes: 1 << 20,
            // (The chaos tests read the replicas' snapshots again.)
            history_time: Duration::from_secs(3600),
            ..Options::default()
        },
    )
    .unwrap()
}

fn client(addr: SocketAddr) -> nucleus_client::Config {
    nucleus_client::Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        connect_timeout: Duration::from_millis(500),
        ..Default::default()
    }
}

fn serve(
    listener: TcpListener,
    db: &Database,
    primary: Option<Arc<Primary>>,
    replica: Option<Arc<Replica>>,
    member: Arc<Member>,
) {
    let config = nucleus_server::Config {
        replication: primary,
        replica,
        cluster: Some(member),
        ..Default::default()
    };
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
}

fn writes(db: &Database) -> bool {
    !db.engine().is_replica()
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let started = Instant::now();
    while !f() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn sql(db: &Database, text: &str) -> Result<(), String> {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    nucleus_sql::Session::new(kv)
        .execute(text)
        .map(|_| ())
        .map_err(|e| e.code.to_string())
}

fn ids(db: &Database) -> std::collections::BTreeSet<i64> {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    match nucleus_sql::Session::new(kv)
        .execute("SELECT id FROM t")
        .unwrap()
        .pop()
        .unwrap()
    {
        nucleus_sql::Output::Rows { rows, .. } => rows
            .iter()
            .map(|r| r[0].render().parse().unwrap())
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// What a member is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Primary,
    Replica,
    Witness,
}

/// A member: its database (a witness's holds nothing), its cluster side,
/// its replication sides.
struct Node {
    db: Database,
    m: Arc<Member>,
    p: Option<Arc<Primary>>,
    r: Option<Arc<Replica>>,
}

/// Members — the first the primary, the others following it (or
/// witnesses) — with a proxy for each one's way to each other.  A
/// replica's alternates are the other members but the primary, through
/// its own ways to them.
struct Cluster {
    d: PathBuf,
    lease: Duration,
    /// Where each member serves (clients).
    addrs: Vec<SocketAddr>,
    nodes: Vec<Node>,
    proxies: Vec<Vec<Option<Proxy>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Cluster {
    fn new(name: &str, roles: &[Role], sync: usize) -> Self {
        Self::leased(name, roles, sync, Duration::from_millis(400))
    }

    /// With leases of `lease`: a machine that stands still for longer has
    /// another elected, rightly.  So a long one where the test says who is
    /// the primary.
    fn leased(name: &str, roles: &[Role], sync: usize, lease: Duration) -> Self {
        assert!(roles[0] == Role::Primary);
        let n = roles.len();
        let d = dir(name);
        let names: Vec<String> = (0..n).map(|i| format!("m{i}")).collect();
        let listeners: Vec<TcpListener> = (0..n)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let addrs: Vec<SocketAddr> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        // proxies[i][j]: i's way to j.
        let proxies: Vec<Vec<Option<Proxy>>> = (0..n)
            .map(|i| {
                (0..n)
                    .map(|j| (i != j).then(|| Proxy::new(addrs[j])))
                    .collect()
            })
            .collect();
        let way = |i: usize, j: usize| client(proxies[i][j].as_ref().unwrap().addr);
        let config = |i: usize| ClusterConfig {
            name: names[i].clone(),
            peers: (0..n)
                .filter(|&j| j != i)
                .map(|j| (names[j].clone(), way(i, j)))
                .collect(),
            lease,
        };
        let mut threads = Vec::new();
        let mut nodes: Vec<Node> = Vec::new();
        for (i, (role, listener)) in roles.iter().zip(listeners).enumerate() {
            let md = d.join(&names[i]);
            std::fs::create_dir_all(&md).unwrap();
            let db = open(&md);
            let node = match role {
                Role::Primary => {
                    let p = Primary::open(db.clone(), &md).unwrap();
                    let m = Member::open(&md, config(i), Some(db.clone())).unwrap();
                    m.attach(Some(Arc::clone(&p)), None);
                    assert!(!writes(&db), "a primary writing before its lease");
                    serve(listener, &db, Some(Arc::clone(&p)), None, Arc::clone(&m));
                    threads.push({
                        let m = Arc::clone(&m);
                        std::thread::spawn(move || m.run())
                    });
                    Node {
                        db,
                        m,
                        p: Some(p),
                        r: None,
                    }
                }
                Role::Replica => {
                    // Seeded once the primary takes writes: its lease
                    // needs this member's answer.
                    let r = Replica::open(
                        db.clone(),
                        ReplicaConfig {
                            primary: way(i, 0),
                            slot: names[i].clone(),
                            alternates: (1..n).filter(|&j| j != i).map(|j| way(i, j)).collect(),
                        },
                    )
                    .unwrap();
                    let p = Primary::open(db.clone(), &md).unwrap();
                    // Synchronous once promoted (a replica waits for nobody).
                    p.set_sync_replicas(sync);
                    r.keep_slots(Arc::clone(&p));
                    let m = Member::open(&md, config(i), Some(db.clone())).unwrap();
                    m.attach(Some(Arc::clone(&p)), Some(Arc::clone(&r)));
                    serve(
                        listener,
                        &db,
                        Some(Arc::clone(&p)),
                        Some(Arc::clone(&r)),
                        Arc::clone(&m),
                    );
                    threads.push({
                        let r = Arc::clone(&r);
                        std::thread::spawn(move || r.follow())
                    });
                    threads.push({
                        let m = Arc::clone(&m);
                        std::thread::spawn(move || m.run())
                    });
                    Node {
                        db,
                        m,
                        p: Some(p),
                        r: Some(r),
                    }
                }
                Role::Witness => {
                    let m = Member::open(&md, config(i), None).unwrap();
                    // No data: its sessions read only (as the edition's).
                    db.engine().set_replica(true);
                    serve(listener, &db, None, None, Arc::clone(&m));
                    Node {
                        db,
                        m,
                        p: None,
                        r: None,
                    }
                }
            };
            nodes.push(node);
        }
        let pdb = nodes[0].db.clone();
        wait("the primary's lease", || {
            nodes[0].m.status().leased && writes(&pdb)
        });
        sql(&pdb, "CREATE TABLE t (id bigint PRIMARY KEY, v text)").unwrap();
        sql(
            &pdb,
            "INSERT INTO t SELECT g, 'p' FROM generate_series(1, 100) g",
        )
        .unwrap();
        sql(&pdb, "INSERT INTO t VALUES (101, 'p')").unwrap();
        // Every replica connected — its login, a commit here, made — and
        // at the primary's last commit: a login committed later, after a
        // cut, would be on one replica and not on another.
        wait("the replicas", || {
            nodes.iter().filter_map(|n| n.r.as_ref()).all(|r| {
                let s = r.state();
                s.connected && s.applied >= u64::from(pdb.engine().last_commit())
            })
        });
        if sync > 0 {
            nodes[0].p.as_ref().unwrap().set_sync_replicas(sync);
        }
        Self {
            d,
            lease,
            addrs,
            nodes,
            proxies,
            threads,
        }
    }

    fn db(&self, i: usize) -> &Database {
        &self.nodes[i].db
    }

    fn m(&self, i: usize) -> &Arc<Member> {
        &self.nodes[i].m
    }

    fn r(&self, i: usize) -> &Arc<Replica> {
        self.nodes[i].r.as_ref().unwrap()
    }

    /// The members taking writes now.
    fn writing(&self) -> Vec<usize> {
        (0..self.nodes.len())
            .filter(|&i| self.nodes[i].p.is_some() && writes(self.db(i)))
            .collect()
    }

    /// Cuts (or heals) the ways between `i` and `j`, both directions.
    fn cut(&self, pairs: &[(usize, usize)], cut: bool) {
        for &(i, j) in pairs {
            self.proxies[i][j].as_ref().unwrap().set_cut(cut);
            self.proxies[j][i].as_ref().unwrap().set_cut(cut);
        }
    }

    /// Cuts (or heals) every way to and from `i`.
    fn isolate(&self, i: usize, cut: bool) {
        let pairs: Vec<(usize, usize)> = (0..self.nodes.len())
            .filter(|&j| j != i)
            .map(|j| (i, j))
            .collect();
        self.cut(&pairs, cut);
    }

    /// Watches that no two take writes at once, until the result is asked.
    fn watch(&self) -> impl FnOnce() -> bool {
        let watching = Arc::new(AtomicBool::new(true));
        let both = Arc::new(AtomicBool::new(false));
        let watcher = {
            let dbs: Vec<Database> = self
                .nodes
                .iter()
                .filter(|n| n.p.is_some())
                .map(|n| n.db.clone())
                .collect();
            let (w, b) = (Arc::clone(&watching), Arc::clone(&both));
            std::thread::spawn(move || {
                while w.load(Ordering::Acquire) {
                    if dbs.iter().filter(|d| writes(d)).count() > 1 {
                        b.store(true, Ordering::Release);
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            })
        };
        move || {
            watching.store(false, Ordering::Release);
            watcher.join().unwrap();
            !both.load(Ordering::Acquire)
        }
    }

    fn end(self) {
        for node in &self.nodes {
            node.m.stop();
            if let Some(r) = &node.r {
                r.stop();
            }
        }
        for t in self.threads {
            t.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.d);
    }
}

const PRW: [Role; 3] = [Role::Primary, Role::Replica, Role::Witness];

impl Cluster {
    /// Cuts (or heals) `i`'s way to `j` only: what `i` sends `j`, and its
    /// answers, go no more; `j`'s way to `i` stays.
    fn cut_way(&self, i: usize, j: usize, cut: bool) {
        self.proxies[i][j].as_ref().unwrap().set_cut(cut);
    }

    /// Makes every way to and from `i` late by `ms` a chunk.
    fn delay(&self, i: usize, ms: u64) {
        for j in (0..self.nodes.len()).filter(|&j| j != i) {
            for p in [&self.proxies[i][j], &self.proxies[j][i]] {
                p.as_ref().unwrap().delay.store(ms, Ordering::Release);
            }
        }
    }

    /// Heals every way, none late.
    fn heal(&self) {
        for row in &self.proxies {
            for p in row.iter().flatten() {
                p.set_cut(false);
                p.delay.store(0, Ordering::Release);
            }
        }
    }
}

/// The ids `db` had at commit `n` (`BEGIN … AS OF COMMIT`).
fn ids_at(db: &Database, n: u64) -> Result<std::collections::BTreeSet<i64>, String> {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    let mut s = nucleus_sql::Session::new(kv);
    s.execute(&format!("BEGIN READ ONLY AS OF COMMIT {n}"))
        .map_err(|e| e.code.to_string())?;
    let out = s
        .execute("SELECT id FROM t")
        .map_err(|e| e.code.to_string())?;
    s.execute("COMMIT").map_err(|e| e.code.to_string())?;
    match out.into_iter().last() {
        Some(nucleus_sql::Output::Rows { rows, .. }) => Ok(rows
            .iter()
            .map(|r| r[0].render().parse().unwrap())
            .collect()),
        other => Err(format!("{other:?}")),
    }
}

/// A database's epochs, the first (0, from the start) included.
fn history(db: &Database) -> Vec<(u64, u64)> {
    let mut h = nucleus_server::replication::epochs(db).unwrap();
    if h.first().is_none_or(|e| e.0 != 0) {
        h.insert(0, (0, 0));
    }
    h
}

/// One chaos run (§M17.5 R7): writers on whichever member takes writes,
/// each commit waiting for one replica; meanwhile, chosen by `seed`,
/// members cut off, ways cut one way, made late, connections reset, a
/// member's rounds held back (a process paused). Then healed: one member
/// takes writes, every commit answered is on it, the replicas following
/// it have its snapshots, and never did two take writes at once.
fn chaos(seed: u64, roles: &[Role]) {
    use nucleus_platform::{Rng, SplitMix64};
    let rng = SplitMix64::new(seed);
    let pick = |n: u64| rng.next_u64() % n;
    eprintln!("chaos seed {seed:#x}: {} members", roles.len());
    let shape: String = roles
        .iter()
        .map(|r| match r {
            Role::Primary => 'p',
            Role::Replica => 'r',
            Role::Witness => 'w',
        })
        .collect();
    let c = Cluster::new(&format!("chaos-{shape}-{seed:x}"), roles, 1);
    let lease = c.lease;
    let n = roles.len();
    let data: Vec<usize> = (0..n).filter(|&i| roles[i] != Role::Witness).collect();
    let alone = c.watch();
    let answered: Arc<Mutex<Vec<i64>>> = Arc::default();
    let (stop, released) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let writers: Vec<_> = (0..3i64)
        .map(|w| {
            let dbs: Vec<Database> = data.iter().map(|&i| c.db(i).clone()).collect();
            let (answered, stop, released) = (
                Arc::clone(&answered),
                Arc::clone(&stop),
                Arc::clone(&released),
            );
            std::thread::spawn(move || {
                let mut sessions: Vec<nucleus_sql::Session> = dbs
                    .iter()
                    .map(|db| {
                        let kv: Arc<dyn Kv> = Arc::new(db.clone());
                        nucleus_sql::Session::new(kv)
                    })
                    .collect();
                let mut id = 1_000_000 * (w + 1);
                let mut at = 0;
                while !stop.load(Ordering::Acquire) {
                    id += 1;
                    let s = &mut sessions[at % dbs.len()];
                    match s.execute(&format!("INSERT INTO t VALUES ({id}, 'w')")) {
                        Ok(_) if !released.load(Ordering::Acquire) => {
                            answered.lock().unwrap().push(id);
                        }
                        Ok(_) => {}
                        Err(_) => {
                            // Elsewhere next (25006: not the primary).
                            at += 1;
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            })
        })
        .collect();
    // The replicas' snapshots, read as they follow (on a replica, at the
    // commit it applied last: SQL's AS OF there, R2's): each must be
    // one the primary had — checked at the end against the last
    // primary's, at that commit, if it is in its history.
    type Sample = (usize, u64, u64, std::collections::BTreeSet<i64>);
    let samples: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let sampler = {
        let followers: Vec<(usize, Database, Arc<Replica>)> = data
            .iter()
            .filter_map(|&i| {
                c.nodes[i]
                    .r
                    .as_ref()
                    .map(|r| (i, c.db(i).clone(), Arc::clone(r)))
            })
            .collect();
        let (samples, stop) = (Arc::clone(&samples), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                for (i, db, r) in &followers {
                    let st = r.state();
                    if st.promoted.is_some() || st.applied == 0 {
                        continue;
                    }
                    let epoch = history(db).last().unwrap().0;
                    let Ok(got) = ids_at(db, st.applied) else {
                        continue;
                    };
                    if history(db).last().unwrap().0 == epoch && r.state().promoted.is_none() {
                        samples.lock().unwrap().push((*i, epoch, st.applied, got));
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let mut done = Vec::new();
    for _ in 0..16 {
        let i = pick(n as u64) as usize;
        let j = (i + 1 + pick(n as u64 - 1) as usize) % n;
        match pick(6) {
            0 => {
                c.isolate(i, true);
                done.push(format!("isolate m{i}"));
            }
            1 => {
                c.cut_way(i, j, true);
                done.push(format!("cut m{i}→m{j}"));
            }
            2 => {
                let ms = 20 + pick(300);
                c.delay(i, ms);
                done.push(format!("m{i} late {ms} ms"));
            }
            3 => {
                c.cut(&[(i, j)], true);
                c.cut(&[(i, j)], false);
                done.push(format!("reset m{i}–m{j}"));
            }
            4 => {
                let d = lease.mul_f64(0.5 + pick(250) as f64 / 100.0);
                c.m(i).stall(d);
                done.push(format!("m{i} paused {d:?}"));
            }
            _ => {
                c.heal();
                done.push("healed".into());
            }
        }
        std::thread::sleep(Duration::from_millis(200 + pick(1000)));
    }
    c.heal();
    // Settled: one member takes writes, the others following it caught up
    // (a commit there answered: a replica has it).
    let started = Instant::now();
    let state = |c: &Cluster| {
        c.nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                format!(
                    "m{i}: {:?} writes {} last {} replica {:?} slots {:?}",
                    n.m.status(),
                    writes(&n.db),
                    u64::from(n.db.engine().last_commit()),
                    n.r.as_ref().map(|r| r.state()),
                    n.p.as_ref().map(|p| p.slots())
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut probe: Option<(usize, std::thread::JoinHandle<bool>)> = None;
    // The writer's last commit when first seen taking writes: the others
    // have it once caught up.  (Not its last commit at each look: the
    // writers go on, and under synchronous replication one of theirs is
    // nearly always on its way — on a slow machine the others never
    // "had the last one", 30 s long.)
    let mut target: Option<(usize, u64)> = None;
    let primary = loop {
        let w = c.writing();
        if let [p] = w[..] {
            if probe.as_ref().is_none_or(|(q, _)| *q != p) {
                let db = c.db(p).clone();
                probe = Some((
                    p,
                    std::thread::spawn(move || {
                        sql(
                            &db,
                            "INSERT INTO t VALUES (-1, 'settled') ON CONFLICT DO NOTHING",
                        )
                        .is_ok()
                    }),
                ));
            }
            // (No replica to have it — the only one was the old primary,
            // which does not follow again by itself — and it waits: as
            // synchronous replication does with too few replicas.)
            let none_to_follow = data.iter().filter(|&&i| i != p).all(|&i| {
                c.nodes[i]
                    .r
                    .as_ref()
                    .is_none_or(|r| r.state().promoted.is_some())
            });
            let answered = none_to_follow
                || probe
                    .as_ref()
                    .is_some_and(|(q, h)| *q == p && h.is_finished());
            if target.is_none_or(|(q, _)| q != p) {
                target = Some((p, u64::from(c.db(p).engine().last_commit())));
            }
            let last = target.map_or(0, |(_, t)| t);
            let following = data.iter().filter(|&&i| i != p).all(|&i| {
                c.nodes[i]
                    .r
                    .as_ref()
                    .is_none_or(|r| !r.state().connected || r.state().applied >= last)
            });
            if following && answered {
                break p;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "seed {seed:#x}: not settled (writing {w:?}) after {done:?}\n{}",
            state(&c)
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    released.store(true, Ordering::Release);
    stop.store(true, Ordering::Release);
    for &i in &data {
        // (Commits still waiting: on a member that lost its lease, or on
        // the primary with no replica; nobody was answered for them.)
        c.db(i).engine().require_replicas(false);
    }
    for w in writers {
        w.join().unwrap();
    }
    sampler.join().unwrap();
    let answered = answered.lock().unwrap().clone();
    let there = ids(c.db(primary));
    // Every replica's snapshot in the last primary's history was one it had.
    let h = history(c.db(primary));
    let samples = std::mem::take(&mut *samples.lock().unwrap());
    let mut checked = 0;
    for (i, epoch, n, got) in &samples {
        let Some(at) = h.iter().position(|e| e.0 == *epoch) else {
            continue;
        };
        if h.get(at + 1).is_some_and(|next| *n > next.1) {
            // Past where the history it was in forked from the last's.
            continue;
        }
        let want = ids_at(c.db(primary), *n).unwrap();
        assert!(
            *got == want,
            "seed {seed:#x}: m{i}'s snapshot at commit {n} (epoch {epoch}) is none m{primary} had: \
             {} ids there, {} on m{primary} at that commit\nafter {done:?}",
            got.len(),
            want.len()
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "seed {seed:#x}: none of {} snapshots checked",
        samples.len()
    );
    let lost: Vec<_> = answered.iter().filter(|id| !there.contains(id)).collect();
    assert!(
        lost.is_empty(),
        "seed {seed:#x}: {} of {} answered commits lost on m{primary}: {lost:?}\nafter {done:?}",
        lost.len(),
        answered.len()
    );
    // The replicas following it: its snapshots.
    let last = u64::from(c.db(primary).engine().last_commit());
    for &i in data.iter().filter(|&&i| i != primary) {
        if let Some(r) = &c.nodes[i].r
            && r.state().connected
            && r.state().promoted.is_none()
        {
            wait("a replica caught up", || r.state().applied >= last);
            assert_eq!(ids(c.db(i)), there, "seed {seed:#x}: m{i} after {done:?}");
        }
    }
    assert!(
        alone(),
        "seed {seed:#x}: two members took writes at once, after {done:?}"
    );
    eprintln!(
        "seed {seed:#x}: {} answered, {checked} of {} replica snapshots checked, m{primary} \
         primary at the end, after {done:?}",
        answered.len(),
        samples.len()
    );
    c.end();
}

/// Chaos on a primary and two replicas (§M17.5 R7); more seeds with
/// `NUCLEUS_SIM_CASES`, one with `NUCLEUS_SEED`.
#[test]
fn chaos_loses_no_answered_commit() {
    nucleus_platform::harness::run("cluster chaos prr", 1, |seed| {
        chaos(seed, &[Role::Primary, Role::Replica, Role::Replica])
    });
}

/// Chaos on four members: a primary, two replicas and a witness (a
/// majority of three).
#[test]
fn chaos_on_four_members_loses_no_answered_commit() {
    nucleus_platform::harness::run("cluster chaos prrw", 1, |seed| {
        chaos(
            seed,
            &[Role::Primary, Role::Replica, Role::Replica, Role::Witness],
        )
    });
}

/// Chaos on a primary, a replica and a witness.
#[test]
fn chaos_with_a_witness_loses_no_answered_commit() {
    nucleus_platform::harness::run("cluster chaos prw", 1, |seed| chaos(seed, &PRW));
}

/// A primary's lease thread held back (a process paused, its sessions
/// going on) past the lease, cut off meanwhile: its writes end with the
/// lease — sessions read only, a transaction begun before refused at its
/// commit — though the thread that would step it down has not run; the
/// replica elected is the only one taking writes (a chaos seed found two).
#[test]
fn a_paused_primary_takes_no_writes_past_its_lease() {
    let c = Cluster::new("paused", &PRW, 0);
    let lease = c.lease;
    let alone = c.watch();
    let kv: Arc<dyn Kv> = Arc::new(c.db(0).clone());
    let mut begun = nucleus_sql::Session::new(kv);
    begun.execute("BEGIN").unwrap();
    begun
        .execute("INSERT INTO t VALUES (500, 'begun')")
        .unwrap();
    c.m(0).stall(lease * 6);
    c.isolate(0, true);
    std::thread::sleep(lease * 2);
    assert!(!writes(c.db(0)), "a paused primary writing past its lease");
    assert_eq!(
        sql(c.db(0), "INSERT INTO t VALUES (501, 'p')").unwrap_err(),
        "25006"
    );
    let e = begun.execute("COMMIT").unwrap_err();
    assert_eq!(e.code.to_string(), "25006");
    wait("the replica elected", || writes(c.db(1)));
    assert!(!ids(c.db(1)).contains(&500));
    // The one writing from now on: no snapshot of who writes at one
    // moment — a primary just elected, on a loaded machine, may be
    // between two of its lease's rounds (gh #58) — while `alone` watches
    // throughout that no two ever took writes at once.
    wait("the replica elected the only one writing", || {
        c.writing() == [1]
    });
    assert!(!writes(c.db(0)), "the paused primary writing again");
    assert!(alone(), "two members took writes at once");
    c.isolate(0, false);
    c.end();
}

/// Four members, the primary cut off from all but one replica (§M17.5
/// R7, left from R4d): it loses its lease (two of four), and the replica
/// still reaching it must not go on hearing a primary from the leases it
/// grants — a primary without its lease asks again only after a while
/// (Raft's CheckQuorum steps such a leader down) — so a replica is
/// elected by the other three.
#[test]
fn a_primary_reaching_one_member_keeps_no_election_back() {
    let c = Cluster::new(
        "one-way",
        &[Role::Primary, Role::Replica, Role::Replica, Role::Witness],
        0,
    );
    let alone = c.watch();
    c.cut(&[(0, 2), (0, 3)], true);
    wait("the primary's lease lost", || !writes(c.db(0)));
    let started = Instant::now();
    wait("a replica elected", || writes(c.db(1)) || writes(c.db(2)));
    eprintln!(
        "elected after {:?} (lease {:?})",
        started.elapsed(),
        c.lease
    );
    assert!(!writes(c.db(0)));
    assert!(alone(), "two members took writes at once");
    c.cut(&[(0, 2), (0, 3)], false);
    c.end();
}

/// The election restriction for a primary's vote too (§M17.5 R7, found
/// by a chaos seed): a replica cut off falls behind while the other
/// answers for the commits; that one cut off in turn, the primary loses
/// its lease, and — asking for none a while — may vote.  The replica
/// behind must not be elected by it: it lacks commits answered.
#[test]
fn a_primary_votes_for_no_replica_lacking_its_commits() {
    let c = Cluster::new("behind", &[Role::Primary, Role::Replica, Role::Replica], 1);
    let lease = c.lease;
    c.cut(&[(0, 1)], true);
    let answered: Vec<i64> = (1000..1010).collect();
    for id in &answered {
        sql(c.db(0), &format!("INSERT INTO t VALUES ({id}, 'answered')")).unwrap();
    }
    // Its rounds held back: it asks for no lease (as it waits after a
    // round without one), but answers votes.
    c.m(0).stall(lease * 16);
    c.isolate(2, true);
    wait("the primary's lease lost", || !writes(c.db(0)));
    c.cut(&[(0, 1)], false);
    let until = Instant::now() + lease * 12;
    while Instant::now() < until {
        if writes(c.db(1)) {
            let there = ids(c.db(1));
            let lost: Vec<_> = answered.iter().filter(|id| !there.contains(id)).collect();
            assert!(lost.is_empty(), "m1 elected lacking {lost:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    c.isolate(2, false);
    for i in 0..3 {
        c.db(i).engine().require_replicas(false);
    }
    c.end();
}

/// A vote weighs the epoch of the candidate's last commit before its
/// timestamp (Raft's last log term, then index; §M17.5): a primary
/// commits ten times while its replicas hear nothing (asynchronous,
/// leased by the witnesses), is cut off, and a replica is elected that
/// commits fewer times than that.  That one cut off with a witness, the
/// other replica's election needs the former primary's vote — given,
/// though the former primary's last commit is past the candidate's by
/// timestamp: those commits are of the older epoch, after its fork.
#[test]
fn a_former_primary_votes_for_a_newer_epochs_replica() {
    let c = Cluster::new(
        "epochs",
        &[
            Role::Primary,
            Role::Replica,
            Role::Replica,
            Role::Witness,
            Role::Witness,
        ],
        0,
    );
    // The replicas' streams cut; the primary's lease asked of all still.
    c.cut_way(1, 0, true);
    c.cut_way(2, 0, true);
    for id in 1000..1010 {
        sql(
            c.db(0),
            &format!("INSERT INTO t VALUES ({id}, 'past the fork')"),
        )
        .unwrap();
    }
    let stale = u64::from(c.db(0).engine().last_commit());
    // (Isolated before the streams' ways heal: they would send them.)
    c.isolate(0, true);
    wait("a replica elected", || writes(c.db(1)) || writes(c.db(2)));
    let (a, b) = if writes(c.db(1)) { (1, 2) } else { (2, 1) };
    sql(c.db(a), "INSERT INTO t VALUES (2000, 'epoch 1')").unwrap();
    let last = u64::from(c.db(a).engine().last_commit());
    wait("the other replica following", || {
        c.r(b).state().applied >= last
    });
    assert!(
        last < stale,
        "the new primary's last commit {last} is not before the old one's {stale}"
    );
    // The former primary back; the new one and a witness cut off: the
    // other replica needs three of five — itself, a witness, the former
    // primary.
    c.isolate(0, false);
    c.isolate(a, true);
    c.isolate(4, true);
    wait("the other replica elected", || writes(c.db(b)));
    let there = ids(c.db(b));
    assert!(there.contains(&2000));
    assert!(!there.contains(&1000), "a commit past the fork");
    assert!(!writes(c.db(0)) && !writes(c.db(a)));
    c.heal();
    c.end();
}

#[test]
fn a_cut_off_primary_steps_down_before_its_replica_is_elected() {
    let c = Cluster::new("failover", &PRW, 0);
    let lease = c.lease;
    // Quiet for a while: no election while the primary is heard.
    std::thread::sleep(lease * 4);
    assert_eq!(c.m(1).status().role, "replica");
    assert_eq!(c.writing(), [0]);
    let alone = c.watch();
    // The primary cut off from both.
    c.isolate(0, true);
    let cut = Instant::now();
    wait("the primary stepping down", || !writes(c.db(0)));
    let down = cut.elapsed();
    assert_eq!(
        sql(c.db(0), "INSERT INTO t VALUES (102, 'lost')"),
        Err("25006".into())
    );
    wait("the replica elected", || writes(c.db(1)));
    let up = cut.elapsed();
    assert!(down < up, "stepped down at {down:?}, elected at {up:?}");
    assert!(down <= lease * 2, "stepped down only at {down:?}");
    wait("the replica's role", || c.m(1).status().role == "primary");
    sql(c.db(1), "INSERT INTO t VALUES (200, 'r')").unwrap();
    // Healed: the old primary's epoch is known to be over.
    c.isolate(0, false);
    std::thread::sleep(lease * 4);
    assert_eq!(c.writing(), [1], "the old primary took its lease again");
    assert!(alone(), "two members took writes at once");
    c.end();
}

/// The replica cut off from the primary alone: the witness still hears
/// the primary, so no vote is given — the replica does not even raise the
/// epoch (pre-vote) — and the primary keeps its lease; healed, the replica
/// follows again.
#[test]
fn a_replica_cut_off_alone_starts_no_election() {
    let c = Cluster::new("alone", &PRW, 0);
    let lease = c.lease;
    let alone = c.watch();
    c.cut(&[(1, 0)], true);
    std::thread::sleep(lease * 8);
    assert!(c.m(0).status().leased);
    assert_eq!(c.writing(), [0]);
    assert_eq!(c.m(1).status().role, "replica");
    assert_eq!(c.m(1).status().epoch, 0, "the replica raised the epoch");
    c.cut(&[(1, 0)], false);
    sql(c.db(0), "INSERT INTO t VALUES (300, 'p')").unwrap();
    let last = u64::from(c.db(0).engine().last_commit());
    wait("the replica following again", || {
        c.r(1).state().applied >= last
    });
    assert!(c.m(0).status().leased);
    assert_eq!(c.writing(), [0]);
    assert!(alone(), "two members took writes at once");
    c.end();
}

/// A failover under load (§M17.5 R4d): writers on a primary with two
/// replicas, each commit waiting for one of them; the primary cut off.
/// One replica is elected; every commit the writers were answered is
/// there; the other replica follows it — the old primary refuses it, the
/// new one serves it from the slot it kept — and, the new primary being
/// synchronous too, its commits wait for that replica.
#[test]
fn a_failover_under_load_loses_no_answered_commit() {
    let c = Cluster::new("load", &[Role::Primary, Role::Replica, Role::Replica], 1);
    let lease = c.lease;
    let alone = c.watch();
    let answered: Arc<Mutex<Vec<i64>>> = Arc::default();
    let refused: Arc<Mutex<std::collections::BTreeSet<String>>> = Arc::default();
    let (stop, released) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let writers: Vec<_> = (0..4i64)
        .map(|w| {
            let (db, answered, refused, stop, released) = (
                c.db(0).clone(),
                Arc::clone(&answered),
                Arc::clone(&refused),
                Arc::clone(&stop),
                Arc::clone(&released),
            );
            std::thread::spawn(move || {
                let kv: Arc<dyn Kv> = Arc::new(db);
                let mut s = nucleus_sql::Session::new(kv);
                let mut id = 1_000_000 * (w + 1);
                while !stop.load(Ordering::Acquire) {
                    id += 1;
                    let r = s.execute(&format!("INSERT INTO t VALUES ({id}, 'w')"));
                    match r {
                        Ok(_) if !released.load(Ordering::Acquire) => {
                            answered.lock().unwrap().push(id);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            refused.lock().unwrap().insert(e.code.to_string());
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            })
        })
        .collect();
    // Under load, the replicas follow.
    // A slow runner answers fewer in the time (36 in 1.2 s on Windows):
    // the load is counted, not timed.
    std::thread::sleep(lease * 3);
    wait("a hundred commits answered", || {
        answered.lock().unwrap().len() > 100
    });
    let before = answered.lock().unwrap().len();
    let last = u64::from(c.db(0).engine().last_commit());
    wait("the replicas under load", || {
        c.r(1).state().applied >= last && c.r(2).state().applied >= last
    });
    // The primary cut off while they write.
    c.isolate(0, true);
    let cut = Instant::now();
    wait("the primary stepping down", || !writes(c.db(0)));
    let down = cut.elapsed();
    wait("a replica elected", || writes(c.db(1)) || writes(c.db(2)));
    let up = cut.elapsed();
    let (new, other) = if writes(c.db(1)) { (1, 2) } else { (2, 1) };
    wait("the new primary's role", || {
        c.m(new).status().role == "primary"
    });
    // The commits left waiting on the old primary were let go once it
    // lost its lease: their outcome unknown (40003), not hanging (#29).
    wait("the old primary's waiting commits let go", || {
        refused.lock().unwrap().contains("40003")
    });
    // Any still waiting are let go (and not counted: nobody was answered
    // for them before).
    released.store(true, Ordering::Release);
    c.db(0).engine().require_replicas(false);
    stop.store(true, Ordering::Release);
    for w in writers {
        w.join().unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    assert!(answered.len() >= before);
    // Every answered commit is on the new primary.
    let there = ids(c.db(new));
    let lost: Vec<_> = answered.iter().filter(|id| !there.contains(id)).collect();
    assert!(
        lost.is_empty(),
        "{} answered commits lost: {lost:?}",
        lost.len()
    );
    eprintln!(
        "{} commits answered ({before} before the cut); stepped down after {down:?}, \
         m{new} elected after {up:?} (lease {lease:?})",
        answered.len()
    );
    // Synchronous: a commit there returns once the other replica, now
    // following it, has it.
    // (Its own commit: not the database's last, which may be a login's
    // audit record since — a commit that waits for no replica, PLAN.md
    // §M17.5 R3 — gh #48.)
    let last = {
        let kv: Arc<dyn Kv> = Arc::new(c.db(new).clone());
        let mut s = nucleus_sql::Session::new(kv);
        s.execute("INSERT INTO t VALUES (400, 'new')").unwrap();
        s.last_commit()
    };
    // (What the replica, the slots and the waiting commits were, and a
    // moment after, if it ever fails.)
    if c.r(other).state().applied < last {
        let state = c.r(other).state();
        let slots = c.nodes[new].p.as_ref().map(|p| p.slots());
        let waiting = c.db(new).engine().waiting_for_replicas();
        std::thread::sleep(Duration::from_millis(100));
        panic!(
            "answered before the other replica had it: last {last}, the replica \
             {state:?}, the new primary's slots {slots:?}, waiting {waiting:?}; \
             100 ms later {:?}",
            c.r(other).state()
        );
    }
    wait("the other replica's snapshot", || {
        ids(c.db(other)) == ids(c.db(new))
    });
    // Healed: the old primary stays down.
    c.isolate(0, false);
    std::thread::sleep(lease * 4);
    assert_eq!(c.writing(), [new]);
    assert!(alone(), "two members took writes at once");
    c.end();
}

fn connect(
    target: nucleus_client::Target,
    first: SocketAddr,
    more: &[SocketAddr],
) -> nucleus_client::Client {
    nucleus_client::Client::connect(nucleus_client::Config {
        hosts: more
            .iter()
            .map(|a| (a.ip().to_string(), a.port()))
            .collect(),
        target,
        failover_timeout: Duration::from_secs(20),
        ..client(first)
    })
    .unwrap()
}

fn at(c: &nucleus_client::Client) -> SocketAddr {
    let (h, p) = c.server_at();
    format!("{h}:{p}").parse().unwrap()
}

/// A client naming every member (PLAN.md §M17.5 R5): it settles on the
/// one its target asks for, whatever the order, by the role the Welcome
/// gives; reads its writes on a replica by the commit token each Ready
/// brings; and after a failover finds the new primary — a statement the
/// old one refused is run there, one whose connection died gives its
/// error, and the next connects anew.
#[test]
fn a_client_follows_the_primary_through_a_failover() {
    use nucleus_client::{Target, Value};
    let c = Cluster::new("client", &PRW, 0);
    let (p, r, w) = (c.addrs[0], c.addrs[1], c.addrs[2]);
    // The witness first: passed by (it reads only, holding nothing).
    let mut writer = connect(Target::Primary, w, &[r, p]);
    assert_eq!(at(&writer), p);
    assert_eq!(writer.role(), Some(nucleus_wire::role::PRIMARY));
    let mut reader = connect(Target::Replica, p, &[w, r]);
    assert_eq!(at(&reader), r);
    assert_eq!(reader.role(), Some(nucleus_wire::role::REPLICA));
    assert_eq!(at(&connect(Target::PreferReplica, p, &[r])), r);
    assert_eq!(at(&connect(Target::Any, w, &[p])), w);
    // Read one's writes on the replica: the token came with the Ready.
    let before = writer.last_commit();
    writer
        .execute("INSERT INTO t VALUES (500, 'token')", &[])
        .unwrap();
    let token = writer.last_commit();
    assert!(token > before, "no token: {before} → {token}");
    assert_eq!(token, u64::from(c.db(0).engine().last_commit()));
    assert!(reader.wait_commit(token, 5000).unwrap());
    let seen = reader.rows("SELECT v FROM t WHERE id = 500", &[]).unwrap();
    assert_eq!(seen, [[Value::Text("token".into())]]);
    // The token outlives the session (a new one's starts at 0).
    let had = reader.last_commit();
    assert!(had >= token);
    reader.reconnect().unwrap();
    assert_eq!(reader.last_commit(), had);
    // Spread: the order shuffled each time.
    let spread: std::collections::BTreeSet<SocketAddr> = (0..20)
        .map(|_| {
            at(&nucleus_client::Client::connect(nucleus_client::Config {
                hosts: [r, w]
                    .iter()
                    .map(|a| (a.ip().to_string(), a.port()))
                    .collect(),
                target: Target::Any,
                load_balance: true,
                ..client(p)
            })
            .unwrap())
        })
        .collect();
    assert!(spread.len() > 1, "always {spread:?}");
    // A second writer reaching the primary through a way the test cuts.
    let way = Proxy::new(p);
    let mut cut_off = connect(Target::Primary, way.addr, &[r, w]);
    assert_eq!(at(&cut_off), way.addr);
    cut_off
        .execute("INSERT INTO t VALUES (501, 'p')", &[])
        .unwrap();
    // And one inside a transaction block when it is cut.
    let txn_way = Proxy::new(p);
    let mut txn = connect(Target::Primary, txn_way.addr, &[r, w]);
    let mut undo = connect(Target::Primary, txn_way.addr, &[r, w]);
    txn.execute("BEGIN", &[]).unwrap();
    undo.execute("BEGIN", &[]).unwrap();
    txn.execute("INSERT INTO t VALUES (505, 'lost')", &[])
        .unwrap();
    // The failover.
    c.isolate(0, true);
    way.set_cut(true);
    txn_way.set_cut(true);
    wait("the primary stepping down", || !writes(c.db(0)));
    // Refused by the old primary (it takes no writes): run on the new one
    // once it is elected.
    writer
        .execute("INSERT INTO t VALUES (502, 'after')", &[])
        .unwrap();
    assert_eq!(at(&writer), r);
    assert_eq!(writer.role(), Some(nucleus_wire::role::PRIMARY));
    assert!(writer.last_commit() > token);
    assert!(ids(c.db(1)).contains(&502));
    // Its connection died: an error (or, not sent, run anew) — then the
    // next statement on the new primary.
    match cut_off.execute("INSERT INTO t VALUES (503, 'unknown')", &[]) {
        Err(nucleus_client::Error::Io(_)) => {}
        Ok(_) => assert_eq!(at(&cut_off), r),
        Err(e) => panic!("{e}"),
    }
    cut_off
        .execute("INSERT INTO t VALUES (504, 'r')", &[])
        .unwrap();
    assert_eq!(at(&cut_off), r);
    assert!(ids(c.db(1)).contains(&504));
    // The transaction block went with its connection: the statement that
    // finds it gone fails, the next is refused (not run alone on the new
    // primary), the one after runs there.
    let code = |e: nucleus_client::Error| match e {
        nucleus_client::Error::Server(e) => e.code,
        e => panic!("{e}"),
    };
    assert!(matches!(
        txn.execute("INSERT INTO t VALUES (506, 'lost')", &[]),
        Err(nucleus_client::Error::Io(_))
    ));
    assert_eq!(
        code(
            txn.execute("INSERT INTO t VALUES (507, 'lost')", &[])
                .unwrap_err()
        ),
        "08007"
    );
    txn.execute("INSERT INTO t VALUES (508, 'r')", &[]).unwrap();
    assert_eq!(at(&txn), r);
    // A ROLLBACK passes.
    assert!(matches!(
        undo.execute("INSERT INTO t VALUES (509, 'lost')", &[]),
        Err(nucleus_client::Error::Io(_))
    ));
    undo.execute(" rollback", &[]).unwrap();
    assert_eq!(at(&undo), r);
    let held = ids(c.db(1));
    assert!(!held.contains(&505) && !held.contains(&506) && !held.contains(&507));
    assert!(held.contains(&508));
    // No replica left: preferring one, the primary.
    assert_eq!(at(&connect(Target::PreferReplica, w, &[p, r])), r);
    assert!(!ids(c.db(0)).contains(&502));
    c.end();
}

/// A replica whose member granted a newer epoch's primary its lease takes
/// no more commits of the old primary, still leased a while (gh #33): a
/// commit there after the grant is not in the new primary's history, and
/// a replica that took it would be past the fork, to be seeded again
/// (found by CI: a login's audit record, committed on the old primary).
#[test]
fn a_replica_takes_no_commit_of_a_replaced_primary() {
    let c = Cluster::leased(
        "replaced",
        &[Role::Primary, Role::Replica, Role::Replica],
        0,
        Duration::from_secs(3),
    );
    c.cut(&[(0, 1)], true);
    c.r(1).promote().unwrap();
    wait(
        "the new primary's lease granted by the other replica",
        || c.m(2).status().epoch >= 1,
    );
    // The old primary takes writes until its lease runs out: one now.
    let written = sql(c.db(0), "INSERT INTO t VALUES (700, 'old')").is_ok();
    wait("the old primary's lease lost", || !writes(c.db(0)));
    wait("the new primary's lease", || {
        c.m(1).status().leased && writes(c.db(1))
    });
    sql(c.db(1), "INSERT INTO t VALUES (601, 'r1')").unwrap();
    let last = u64::from(c.db(1).engine().last_commit());
    let started = Instant::now();
    while c.r(2).state().applied < last {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the other replica not following the new primary (the old one's write taken: {written}): {:?}",
            c.r(2).state()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ids(c.db(2)), ids(c.db(1)));
    assert!(!ids(c.db(2)).contains(&700));
    c.end();
}

/// The primary cut off from one replica only, which is then promoted by
/// hand (`nc_promote`): the other replica learns the newer epoch from the
/// new primary's lease requests and refuses the old one its lease; the
/// old primary, taking no writes now, lets its replica go — which then
/// follows the new primary.  (Kept, the stream would have it hear a
/// primary for ever.)
#[test]
fn a_primary_without_its_lease_lets_its_replicas_go() {
    let c = Cluster::leased(
        "by-hand",
        &[Role::Primary, Role::Replica, Role::Replica],
        0,
        Duration::from_secs(3),
    );
    c.cut(&[(0, 1)], true);
    c.r(1).promote().unwrap();
    wait("the old primary's lease lost", || !writes(c.db(0)));
    // The new one takes writes once it holds its own lease.
    wait("the new primary's lease", || {
        c.m(1).status().leased && writes(c.db(1))
    });
    sql(c.db(1), "INSERT INTO t VALUES (600, 'r1')").unwrap();
    let last = u64::from(c.db(1).engine().last_commit());
    let started = Instant::now();
    while c.r(2).state().applied < last {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the other replica not following the new primary: {:?}",
            c.r(2).state()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ids(c.db(2)), ids(c.db(1)));
    assert_eq!(c.writing(), [1]);
    c.end();
}
