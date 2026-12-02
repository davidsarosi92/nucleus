//! Automatic failover (PLAN.md §M17.5 R4c): a primary, a replica and a
//! witness, each pair of them through a proxy that a test cuts and heals.
//! The primary cut off loses its lease and stops taking writes; only
//! after that is the replica elected and promoted; never do two take
//! writes at once; healed, the old primary gets no lease again.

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

/// Three members — a primary, a replica following it, a witness — with a
/// proxy for each one's way to each other.
struct Cluster {
    d: PathBuf,
    lease: Duration,
    pdb: Database,
    rdb: Database,
    pm: Arc<Member>,
    rm: Arc<Member>,
    wm: Arc<Member>,
    r: Arc<Replica>,
    proxies: Vec<Vec<Option<Proxy>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Cluster {
    fn new(name: &str) -> Self {
        let d = dir(name);
        let lease = Duration::from_millis(400);
        let names = ["p", "r", "w"];
        let listeners: Vec<TcpListener> = names
            .iter()
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let addrs: Vec<SocketAddr> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        // proxies[i][j]: i's way to j.
        let proxies: Vec<Vec<Option<Proxy>>> = (0..3)
            .map(|i| {
                (0..3)
                    .map(|j| (i != j).then(|| Proxy::new(addrs[j])))
                    .collect()
            })
            .collect();
        let config = |i: usize| ClusterConfig {
            name: names[i].into(),
            peers: (0..3)
                .filter(|&j| j != i)
                .map(|j| {
                    (
                        names[j].to_string(),
                        client(proxies[i][j].as_ref().unwrap().addr),
                    )
                })
                .collect(),
            lease,
        };
        let mut listeners = listeners.into_iter();
        let (pl, rl, wl) = (
            listeners.next().unwrap(),
            listeners.next().unwrap(),
            listeners.next().unwrap(),
        );
        let mut threads = Vec::new();
        // The primary.
        let pd = d.join("p");
        std::fs::create_dir_all(&pd).unwrap();
        let pdb = open(&pd);
        let pp = Primary::open(pdb.clone(), &pd).unwrap();
        let pm = Member::open(&pd, config(0), Some(pdb.clone())).unwrap();
        pm.attach(Some(Arc::clone(&pp)), None);
        serve(pl, &pdb, Some(pp), Arc::clone(&pm));
        // The witness.
        let wd = d.join("w");
        std::fs::create_dir_all(&wd).unwrap();
        let wdb = open(&wd);
        let wm = Member::open(&wd, config(2), None).unwrap();
        serve(wl, &wdb, None, Arc::clone(&wm));
        threads.push({
            let m = Arc::clone(&pm);
            std::thread::spawn(move || m.run())
        });
        wait("the primary's lease", || pm.status().leased && writes(&pdb));
        sql(&pdb, "CREATE TABLE t (id bigint PRIMARY KEY, v text)").unwrap();
        sql(
            &pdb,
            "INSERT INTO t SELECT g, 'p' FROM generate_series(1, 100) g",
        )
        .unwrap();
        // The replica, following through its way to the primary.
        let rd = d.join("r");
        std::fs::create_dir_all(&rd).unwrap();
        let rdb = open(&rd);
        let r = Replica::start(
            rdb.clone(),
            ReplicaConfig {
                primary: client(proxies[1][0].as_ref().unwrap().addr),
                slot: "r".into(),
            },
        )
        .unwrap();
        let rp = Primary::open(rdb.clone(), &rd).unwrap();
        r.keep_slots(Arc::clone(&rp));
        let rm = Member::open(&rd, config(1), Some(rdb.clone())).unwrap();
        rm.attach(Some(Arc::clone(&rp)), Some(Arc::clone(&r)));
        serve(rl, &rdb, Some(rp), Arc::clone(&rm));
        threads.push({
            let r = Arc::clone(&r);
            std::thread::spawn(move || r.follow())
        });
        threads.push({
            let m = Arc::clone(&rm);
            std::thread::spawn(move || m.run())
        });
        sql(&pdb, "INSERT INTO t VALUES (101, 'p')").unwrap();
        let last = u64::from(pdb.engine().last_commit());
        wait("the replica", || r.state().applied >= last);
        Self {
            d,
            lease,
            pdb,
            rdb,
            pm,
            rm,
            wm,
            r,
            proxies,
            threads,
        }
    }

    /// Cuts (or heals) the ways between `i` and `j`, both directions.
    fn cut(&self, pairs: &[(usize, usize)], cut: bool) {
        for &(i, j) in pairs {
            self.proxies[i][j].as_ref().unwrap().set_cut(cut);
            self.proxies[j][i].as_ref().unwrap().set_cut(cut);
        }
    }

    /// Watches that no two take writes at once, until the result is asked.
    fn watch(&self) -> impl FnOnce() -> bool {
        let watching = Arc::new(AtomicBool::new(true));
        let both = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (p, r, w, b) = (
                self.pdb.clone(),
                self.rdb.clone(),
                Arc::clone(&watching),
                Arc::clone(&both),
            );
            std::thread::spawn(move || {
                while w.load(Ordering::Acquire) {
                    if writes(&p) && writes(&r) {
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
        for m in [&self.pm, &self.rm, &self.wm] {
            m.stop();
        }
        self.r.stop();
        for t in self.threads {
            t.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.d);
    }
}

#[test]
fn a_cut_off_primary_steps_down_before_its_replica_is_elected() {
    let c = Cluster::new("failover");
    let lease = c.lease;
    // Quiet for a while: no election while the primary is heard.
    std::thread::sleep(lease * 4);
    assert_eq!(c.rm.status().role, "replica");
    assert!(writes(&c.pdb) && !writes(&c.rdb));
    let alone = c.watch();
    // The primary cut off from both.
    c.cut(&[(0, 1), (0, 2)], true);
    let cut = Instant::now();
    wait("the primary stepping down", || !writes(&c.pdb));
    let down = cut.elapsed();
    assert_eq!(
        sql(&c.pdb, "INSERT INTO t VALUES (102, 'lost')"),
        Err("25006".into())
    );
    wait("the replica elected", || writes(&c.rdb));
    let up = cut.elapsed();
    assert!(down < up, "stepped down at {down:?}, elected at {up:?}");
    assert!(down <= lease * 2, "stepped down only at {down:?}");
    wait("the replica's role", || c.rm.status().role == "primary");
    sql(&c.rdb, "INSERT INTO t VALUES (200, 'r')").unwrap();
    // Healed: the old primary's epoch is known to be over.
    c.cut(&[(0, 1), (0, 2)], false);
    std::thread::sleep(lease * 4);
    assert!(!writes(&c.pdb), "the old primary took its lease again");
    assert!(writes(&c.rdb));
    assert!(alone(), "two members took writes at once");
    c.end();
}

/// The replica cut off from the primary alone: the witness still hears
/// the primary, so no vote is given — the replica does not even raise the
/// epoch (pre-vote) — and the primary keeps its lease; healed, the replica
/// follows again.
#[test]
fn a_replica_cut_off_alone_starts_no_election() {
    let c = Cluster::new("alone");
    let lease = c.lease;
    let alone = c.watch();
    c.cut(&[(1, 0)], true);
    std::thread::sleep(lease * 8);
    assert!(writes(&c.pdb) && c.pm.status().leased);
    assert!(!writes(&c.rdb));
    assert_eq!(c.rm.status().role, "replica");
    assert_eq!(c.rm.status().epoch, 0, "the replica raised the epoch");
    c.cut(&[(1, 0)], false);
    sql(&c.pdb, "INSERT INTO t VALUES (300, 'p')").unwrap();
    let last = u64::from(c.pdb.engine().last_commit());
    wait("the replica following again", || {
        c.r.state().applied >= last
    });
    assert!(writes(&c.pdb) && c.pm.status().leased);
    assert!(alone(), "two members took writes at once");
    c.end();
}
