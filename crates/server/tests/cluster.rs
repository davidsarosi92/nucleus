//! Automatic failover (PLAN.md §M17.5 R4c, R4d): a primary and its
//! replicas (and a witness), each pair of them through a proxy that a
//! test cuts and heals.  The primary cut off loses its lease and stops
//! taking writes; only after that is a replica elected and promoted;
//! never do two take writes at once; healed, the old primary gets no
//! lease again.  Under load, no answered commit is lost, and the other
//! replica follows the new primary.

use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
}

impl Proxy {
    fn new(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let live: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let (c, l) = (Arc::clone(&cut), Arc::clone(&live));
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
                    std::thread::spawn(move || {
                        let _ = io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                        let _ = from.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self { addr, cut, live }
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

fn serve(listener: TcpListener, db: &Database, primary: Option<Arc<Primary>>, member: Arc<Member>) {
    let config = nucleus_server::Config {
        replication: primary,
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
    nodes: Vec<Node>,
    proxies: Vec<Vec<Option<Proxy>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Cluster {
    fn new(name: &str, roles: &[Role], sync: usize) -> Self {
        assert!(roles[0] == Role::Primary);
        let n = roles.len();
        let d = dir(name);
        let lease = Duration::from_millis(400);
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
                    serve(listener, &db, Some(Arc::clone(&p)), Arc::clone(&m));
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
                    serve(listener, &db, Some(Arc::clone(&p)), Arc::clone(&m));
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
                    serve(listener, &db, None, Arc::clone(&m));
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
        let last = u64::from(pdb.engine().last_commit());
        for node in &nodes {
            if let Some(r) = &node.r {
                wait("the replicas", || r.state().applied >= last);
            }
        }
        if sync > 0 {
            nodes[0].p.as_ref().unwrap().set_sync_replicas(sync);
        }
        Self {
            d,
            lease,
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
    let (stop, released) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let writers: Vec<_> = (0..4i64)
        .map(|w| {
            let (db, answered, stop, released) = (
                c.db(0).clone(),
                Arc::clone(&answered),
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
                    if r.is_ok() && !released.load(Ordering::Acquire) {
                        answered.lock().unwrap().push(id);
                    } else if r.is_err() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            })
        })
        .collect();
    // Under load, the replicas follow.
    std::thread::sleep(lease * 3);
    let before = answered.lock().unwrap().len();
    assert!(before > 100, "only {before} commits answered");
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
    // The commits left waiting on the old primary are let go (and not
    // counted: nobody was answered for them before).
    released.store(true, Ordering::Release);
    c.db(0).engine().require_replicas(false);
    stop.store(true, Ordering::Release);
    for w in writers {
        w.join().unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    assert!(answered.len() > before);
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
    sql(c.db(new), "INSERT INTO t VALUES (400, 'new')").unwrap();
    let last = u64::from(c.db(new).engine().last_commit());
    assert!(c.r(other).state().applied >= last);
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
