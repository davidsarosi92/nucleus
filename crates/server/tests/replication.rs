// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Read replicas over the nucleus protocol (PLAN.md §M17.5 R2): a primary
//! server and a replica seeded from it, under SQL work — a large
//! transaction whose commit crosses in parts, one rolled back, DDL — then
//! the replica stopped and started again from where it was, its slot
//! dropped meanwhile; and at each point the replica's every snapshot is
//! the primary's.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config};
use nucleus_kv::{Database, Kv, Options};
use nucleus_server::replication::{POSITION_KEY, Primary, Replica, ReplicaConfig};
use nucleus_txn::{Timestamp, TxnOptions};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nucleus-replication-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn open(d: &Path, replication: bool) -> Database {
    Database::open(
        d.join("db"),
        Options {
            replication,
            history_time: Duration::from_secs(3600),
            wal_segment_bytes: 1 << 20,
            // A transaction of a few MiB spills its intents to the log.
            txn_memory_bytes: 1 << 20,
            ..Options::default()
        },
    )
    .unwrap()
}

/// A primary server on `d`: its address and its replication side.
fn primary(d: &Path) -> (SocketAddr, Database, Arc<Primary>) {
    let db = open(d, true);
    let p = Primary::open(db.clone(), d).unwrap();
    // Its streams' decoders spill a large transaction's intents.
    p.set_decode_memory(256 << 10);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let config = nucleus_server::Config {
        replication: Some(Arc::clone(&p)),
        ..Default::default()
    };
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    (addr, db, p)
}

fn client(addr: SocketAddr) -> Config {
    Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Default::default()
    }
}

fn sql(c: &mut Client, text: &str) {
    for r in c.query(text, &[], nucleus_client::Format::Typed).unwrap() {
        r.unwrap();
    }
}

/// The whole database at `at`, but a replica's position.
fn snapshot(db: &Database, at: Timestamp) -> BTreeMap<Vec<u8>, Vec<u8>> {
    db.engine()
        .begin_with(TxnOptions {
            at: Some(at),
            read_only: true,
            ..Default::default()
        })
        .unwrap()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(Result::unwrap)
        .filter(|(k, _)| k != POSITION_KEY)
        .collect()
}

/// Waits for the replica to have the primary's last commit; that commit.
fn caught_up(primary: &Database, replica: &Arc<Replica>) -> Timestamp {
    let last = primary.engine().visible();
    let started = Instant::now();
    while replica.state().applied < u64::from(last) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the replica is at {:?}, the primary at {last}",
            replica.state()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    last
}

/// Every commit the replica has, snapshot for snapshot the primary's.
fn same(primary: &Database, replica: &Database, from: u64, to: Timestamp) {
    for ts in from..=u64::from(to) {
        let ts = Timestamp::from(ts);
        assert_eq!(snapshot(replica, ts), snapshot(primary, ts), "at {ts}");
        assert_eq!(
            replica.engine().commit_time(ts).unwrap(),
            primary.engine().commit_time(ts).unwrap(),
            "at {ts}"
        );
    }
}

fn work(c: &mut Client, round: usize) {
    sql(
        c,
        &format!(
            "INSERT INTO t SELECT g + {o}, 'r{round}.' || g FROM generate_series(1, 50) g",
            o = round * 1000
        ),
    );
    sql(
        c,
        &format!("UPDATE t SET v = v || '+' WHERE id % 7 = {}", round % 7),
    );
    sql(c, &format!("DELETE FROM t WHERE id % 11 = {}", round % 11));
    // Rolled back: nothing of it anywhere.
    sql(c, "BEGIN");
    sql(c, "INSERT INTO t VALUES (-1, 'never')");
    sql(c, "ROLLBACK");
}

#[test]
fn a_replica_follows_its_primary_and_starts_again_where_it_was() {
    let d = dir("follows");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut c = Client::connect(client(addr)).unwrap();
    sql(&mut c, "CREATE TABLE t (id bigint PRIMARY KEY, v text)");
    sql(
        &mut c,
        "CREATE TABLE big (id bigint PRIMARY KEY, body text)",
    );
    work(&mut c, 0);
    let config = ReplicaConfig {
        primary: client(addr),
        slot: "r1".into(),
        alternates: Vec::new(),
    };
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let r = Replica::start(rdb.clone(), config.clone()).unwrap();
    let seeded = r.state().applied;
    let seeded_at = p.slots()[0].restart;
    let follower = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    // Its writes refused, from SQL as from the engine.
    {
        let kv: Arc<dyn Kv> = Arc::new(rdb.clone());
        let mut s = nucleus_sql::Session::new(kv);
        let e = s.execute("INSERT INTO t VALUES (99999, 'no')").unwrap_err();
        assert_eq!(e.code, "25006");
    }
    for round in 1..6 {
        work(&mut c, round);
    }
    sql(&mut c, "CREATE INDEX t_v ON t (v)");
    // A transaction of about 6 MiB: its commit crosses in parts, its
    // intents spilled by the stream's decoder to scratch files.
    let scratch = pdb.scratch_files_made();
    sql(
        &mut c,
        "INSERT INTO big SELECT g, repeat('x', 3000) FROM generate_series(1, 2000) g",
    );
    let last = caught_up(&pdb, &r);
    same(&pdb, &rdb, seeded, last);
    assert!(
        pdb.scratch_files_made() > scratch,
        "the decoder spilled nothing"
    );
    let slots = p.slots();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].peer.as_deref(), Some("127.0.0.1"));
    // Its acknowledgements move its hold: the log before it is let go.
    let started = Instant::now();
    while p.slots()[0].applied < u64::from(last) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            p.slots()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    pdb.checkpoint().unwrap();
    assert!(
        pdb.engine().log_start() > seeded_at,
        "the log from {} held, the replica at {}",
        pdb.engine().log_start(),
        p.slots()[0].restart
    );

    // Stopped, the primary goes on; started again, it picks up there.
    r.stop();
    follower.join().unwrap();
    drop(r);
    drop(rdb);
    for round in 6..9 {
        work(&mut c, round);
    }
    let rdb = open(&rd, false);
    let r = Replica::start(rdb.clone(), config.clone()).unwrap();
    let follower = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    let last = caught_up(&pdb, &r);
    same(&pdb, &rdb, seeded, last);
    r.stop();
    follower.join().unwrap();
    drop(r);
    drop(rdb);

    // Its slot dropped while it was away, and the log moved on: it is told
    // to be seeded again, and applies nothing.
    let started = Instant::now();
    while p.slots().iter().any(|s| s.peer.is_some()) {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(p.drop_slot("r1").unwrap());
    for round in 9..15 {
        work(&mut c, round);
        sql(
            &mut c,
            &format!(
                "INSERT INTO big SELECT g + {o}, repeat('y', 3000) FROM generate_series(1, 1000) g",
                o = round * 10_000
            ),
        );
        pdb.checkpoint().unwrap();
    }
    let rdb = open(&rd, false);
    let r = Replica::start(rdb.clone(), config).unwrap();
    let follower = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    let started = Instant::now();
    let error = loop {
        if let Some(e) = r.state().error {
            break e;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        error.contains("is gone") && error.contains("55000"),
        "{error}"
    );
    assert!(r.state().applied < u64::from(pdb.engine().visible()));
    r.stop();
    follower.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// The first value of a statement's rows.
fn one(s: &mut nucleus_sql::Session, text: &str) -> nucleus_sql::types::Value {
    match s.execute(text).unwrap().pop() {
        Some(nucleus_sql::Output::Rows { mut rows, .. }) => rows.remove(0).remove(0),
        other => panic!("{text}: {other:?}"),
    }
}

fn session(db: &Database) -> nucleus_sql::Session {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    nucleus_sql::Session::new(kv)
}

fn token(s: &mut nucleus_sql::Session) -> i64 {
    match one(s, "SELECT nc_last_commit()") {
        nucleus_sql::types::Value::Int(t) => t,
        v => panic!("{v:?}"),
    }
}

/// A replica's live queries and past snapshots, in SQL (§M17.5 R2's,
/// tested in R7): a subscription there is told of its primary's commits
/// as they are applied, and `AS OF COMMIT` reads there what the primary
/// had at that commit — the same timestamps on both.
#[test]
fn a_replicas_live_queries_and_past_snapshots() {
    let d = dir("live");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut ps = session(&pdb);
    ps.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    ps.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    let before = token(&mut ps);
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r");
    // Seeded: the primary's snapshot as one commit, where the replica's
    // history begins.
    let seeded = r.state().applied;
    let mut rs = session(&rdb);
    assert_eq!(
        one(&mut rs, &format!("SELECT nc_wait_commit({before}, 10000)")),
        nucleus_sql::types::Value::Bool(true)
    );
    let first = rs
        .execute("SUBSCRIBE w AS SELECT id, v FROM t")
        .unwrap()
        .pop();
    match first {
        Some(nucleus_sql::Output::Rows { rows, .. }) => assert_eq!(rows.len(), 1),
        other => panic!("{other:?}"),
    }
    // A commit on the primary, waited for on the replica.
    let waiting = std::thread::spawn(move || {
        let out = rs.execute("CHANGES w WAIT 10000").unwrap().pop();
        (rs, out)
    });
    std::thread::sleep(Duration::from_millis(100));
    ps.execute("UPDATE t SET v = 'b' WHERE id = 1").unwrap();
    ps.execute("INSERT INTO t VALUES (2, 'c')").unwrap();
    let after = token(&mut ps);
    let (mut rs, out) = waiting.join().unwrap();
    let Some(nucleus_sql::Output::Rows { rows, .. }) = out else {
        panic!("{out:?}")
    };
    assert!(!rows.is_empty(), "nothing told");
    // Every batch until both commits: (nc_ts, nc_diff, id, v).
    let mut got: Vec<(i64, String)> = rows
        .iter()
        .map(|r| (r[1].render().parse().unwrap(), r[3].render()))
        .collect();
    while !got.iter().any(|(_, v)| v == "c") {
        match rs.execute("CHANGES w WAIT 10000").unwrap().pop() {
            Some(nucleus_sql::Output::Rows { rows, .. }) if !rows.is_empty() => got.extend(
                rows.iter()
                    .map(|r| (r[1].render().parse().unwrap(), r[3].render())),
            ),
            other => panic!("{other:?}"),
        }
    }
    got.sort();
    assert_eq!(
        got,
        [
            (-1, "a".to_string()),
            (1, "b".to_string()),
            (1, "c".to_string())
        ]
    );
    rs.execute("UNSUBSCRIBE w").unwrap();
    // As it was at each commit, on the replica and on the primary.
    assert_eq!(
        one(&mut rs, &format!("SELECT nc_wait_commit({after}, 10000)")),
        nucleus_sql::types::Value::Bool(true)
    );
    // Before its seed the replica had nothing: too old there, not empty.
    let e = rs
        .execute(&format!("BEGIN READ ONLY AS OF COMMIT {}", seeded - 1))
        .and_then(|_| rs.execute("SELECT count(*) FROM t"));
    assert_eq!(e.map(|_| ()).unwrap_err().code.to_string(), "72000");
    let _ = rs.execute("ROLLBACK");
    for s in [&mut rs, &mut ps] {
        s.execute(&format!("BEGIN READ ONLY AS OF COMMIT {seeded}"))
            .unwrap();

        assert_eq!(
            one(s, "SELECT string_agg(v, ',' ORDER BY id) FROM t"),
            nucleus_sql::types::Value::Text("a".into())
        );
        s.execute("COMMIT").unwrap();
        assert_eq!(
            one(
                s,
                &format!("SELECT (SELECT count(*) FROM t AS OF COMMIT {seeded}), count(*) FROM t")
            ),
            nucleus_sql::types::Value::Int(1)
        );
    }
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A table of the LSM engine on a replica (§M17.5 R2's, done in R7): its
/// route is made out of the log, so the primary sends its routes — at
/// the seed and before the commits that write into a new one — and the
/// replica keeps such a table in the LSM tree too, not its B+tree.
#[test]
fn a_replica_keeps_lsm_tables_in_the_lsm_tree() {
    let lsm = |db: &Database| {
        db.engine()
            .routes()
            .unwrap()
            .into_iter()
            .filter(|r| r.2 == nucleus_txn::EngineKind::Lsm)
            .count()
    };
    let d = dir("lsm");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut ps = session(&pdb);
    ps.execute("CREATE TABLE a (id bigint PRIMARY KEY, v text) WITH (engine = lsm)")
        .unwrap();
    ps.execute("INSERT INTO a SELECT g, 'a' FROM generate_series(1, 100) g")
        .unwrap();
    assert_eq!(lsm(&pdb), 1);
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r");
    assert_eq!(lsm(&rdb), 1, "the seed's route");
    // A table made while it follows.
    ps.execute("CREATE TABLE b (id bigint PRIMARY KEY, v text) WITH (engine = lsm)")
        .unwrap();
    ps.execute("INSERT INTO b SELECT g, 'b' FROM generate_series(1, 50) g")
        .unwrap();
    let last = token(&mut ps);
    let mut rs = session(&rdb);
    assert_eq!(
        one(&mut rs, &format!("SELECT nc_wait_commit({last}, 10000)")),
        nucleus_sql::types::Value::Bool(true)
    );
    assert_eq!(lsm(&rdb), 2, "the route of a table made meanwhile");
    assert_eq!(
        pdb.engine().routes().unwrap(),
        rdb.engine().routes().unwrap()
    );
    assert_eq!(
        one(
            &mut rs,
            "SELECT (SELECT count(*) FROM a) + (SELECT count(*) FROM b)"
        ),
        nucleus_sql::types::Value::Int(150)
    );
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// Waits up to 20 s for `f`.
fn until(what: &str, f: &dyn Fn() -> bool) {
    let started = Instant::now();
    while !f() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The rows of `t` on branch `branch` of `db`, if it is there.
fn rows_on(db: &Database, branch: &str) -> Option<i64> {
    let b = db.branch_database(branch).ok()?;
    match session(&b).execute("SELECT count(*) FROM t").ok()?.pop() {
        Some(nucleus_sql::Output::Rows { mut rows, .. }) => match rows.remove(0).remove(0) {
            nucleus_sql::types::Value::Int(n) => Some(n),
            _ => None,
        },
        _ => None,
    }
}

/// A replica follows every branch of its primary (§M17.5): one made
/// before it was seeded and one made while it follows — of a branch —
/// each with its rows and at the primary's timestamps; none made or
/// written there; one dropped on the primary dropped there; promoted, its
/// branches take writes.
#[test]
fn a_replica_follows_every_branch() {
    let d = dir("branches");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut ps = session(&pdb);
    ps.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    ps.execute("INSERT INTO t VALUES (1, 'main')").unwrap();
    ps.execute("CREATE BRANCH dev").unwrap();
    let pdev_db = pdb.branch_database("dev").unwrap();
    let mut pdev = session(&pdev_db);
    pdev.execute("INSERT INTO t VALUES (2, 'dev')").unwrap();
    // The main branch's clock well past dev's: dev's commits below the
    // main branch's last on the replica too, its own clock kept.
    for i in 10..30 {
        ps.execute(&format!("INSERT INTO t VALUES ({i}, 'main')"))
            .unwrap();
    }
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r");
    until("dev followed", &|| rows_on(&rdb, "dev") == Some(2));
    assert_eq!(rows_on(&rdb, "main"), Some(21));
    // A branch of a branch, made while it follows.
    ps.execute("CREATE BRANCH pr FROM dev").unwrap();
    let ppr_db = pdb.branch_database("pr").unwrap();
    session(&ppr_db)
        .execute("INSERT INTO t VALUES (3, 'pr')")
        .unwrap();
    pdev.execute("INSERT INTO t VALUES (4, 'dev')").unwrap();
    until("pr and dev followed", &|| {
        rows_on(&rdb, "pr") == Some(3) && rows_on(&rdb, "dev") == Some(3)
    });
    let last = |db: &Database, b: &str| db.branch_database(b).unwrap().engine().last_commit();
    until("the same timestamps", &|| {
        last(&rdb, "pr") == last(&pdb, "pr") && last(&rdb, "dev") == last(&pdb, "dev")
    });
    // One of main made while it follows, main written after: as main
    // was then.
    ps.execute("CREATE BRANCH qa").unwrap();
    ps.execute("INSERT INTO t VALUES (100, 'main later')")
        .unwrap();
    until("qa followed", &|| {
        rows_on(&rdb, "qa") == Some(21) && rows_on(&rdb, "main") == Some(22)
    });
    // Made where the replica's copy was: of it, no seed; dev, made
    // before the replica was seeded, seeded.
    let seeds = |b: &str| {
        r.branch_replicas()
            .into_iter()
            .find(|(n, _)| n == b)
            .map(|(_, x)| x.seeds())
    };
    assert_eq!(seeds("dev"), Some(1));
    assert_eq!(seeds("pr"), Some(0));
    assert_eq!(seeds("qa"), Some(0));
    let parent = |db: &Database, b: &str| {
        let all = db.engine().branches();
        let p = all.iter().find(|x| x.name == b).unwrap().parent.unwrap();
        all.iter().find(|x| x.id == p).unwrap().name.clone()
    };
    assert_eq!(parent(&rdb, "pr"), "dev");
    // A replica's branches are its primary's.
    let mut rs = session(&rdb);
    assert_eq!(rs.execute("CREATE BRANCH x").unwrap_err().code, "25006");
    // (What the primary's sessions tell each other does not come here.)
    assert_eq!(rs.execute("LISTEN x").unwrap_err().code, "0A000");
    let rdev_db = rdb.branch_database("dev").unwrap();
    assert_eq!(
        session(&rdev_db)
            .execute("INSERT INTO t VALUES (9, 'no')")
            .unwrap_err()
            .code,
        "25006"
    );
    // Each branch's link seen, on both ends.
    let branches = |l: Vec<nucleus_server::replication::Link>| {
        let mut b: Vec<String> = l.into_iter().map(|l| l.branch).collect();
        b.sort();
        b
    };
    assert_eq!(
        branches(nucleus_server::replication::links(None, Some(&r))),
        ["dev", "main", "pr", "qa"]
    );
    assert_eq!(
        branches(nucleus_server::replication::links(Some(&p), None)),
        ["dev", "main", "pr", "qa"]
    );
    // Dropped there, dropped here.
    ps.execute("DROP BRANCH pr").unwrap();
    until("pr dropped", &|| {
        rdb.engine().branches().iter().all(|b| b.name != "pr")
    });
    // Promoted: its branches take writes, their histories forked.
    caught_up(&pdb, &r);
    r.promote().unwrap();
    f.join().unwrap();
    session(&rdev_db)
        .execute("INSERT INTO t VALUES (5, 'after')")
        .unwrap();
    assert_eq!(rows_on(&rdb, "dev"), Some(4));
    session(&rdb.branch_database("qa").unwrap())
        .execute("INSERT INTO t VALUES (6, 'after')")
        .unwrap();
    assert_eq!(rows_on(&rdb, "qa"), Some(22));
    let _ = std::fs::remove_dir_all(&d);
}

/// A branch made right after a commit, the stream behind (§M17.5): told
/// of after that commit, not before, so the replica's copy is where the
/// primary's was and the branch is made of it, no seed.  (The stream
/// stops reading the log while the replica's answers are held back.)
#[test]
fn a_branch_made_right_after_a_commit_is_told_of_after_it() {
    let d = dir("branch-after");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut ps = session(&pdb);
    ps.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    ps.execute("INSERT INTO t VALUES (0, 'main')").unwrap();
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let relay = Silent::new(addr);
    let (r, f) = following(&rdb, relay.addr, "r");
    caught_up(&pdb, &r);
    relay.silence(true);
    for i in 1..=12 {
        ps.execute(&format!("INSERT INTO t VALUES ({i}, 'main')"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    ps.execute("CREATE BRANCH x").unwrap();
    relay.silence(false);
    session(&pdb.branch_database("x").unwrap())
        .execute("INSERT INTO t VALUES (99, 'x')")
        .unwrap();
    until("x followed", &|| rows_on(&rdb, "x") == Some(14));
    let seeds = r
        .branch_replicas()
        .into_iter()
        .find(|(n, _)| n == "x")
        .map(|(_, x)| x.seeds());
    assert_eq!(seeds, Some(0));
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A replica's branches across its restart (§M17.5): one written
/// meanwhile is followed from where it was; one dropped and made again
/// under its name meanwhile — another branch — is seeded anew.
#[test]
fn a_replicas_branches_across_its_restart() {
    let d = dir("branch-restart");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut ps = session(&pdb);
    ps.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    ps.execute("CREATE BRANCH a").unwrap();
    ps.execute("CREATE BRANCH b").unwrap();
    let write = |branch: &str, id: i64| {
        session(&pdb.branch_database(branch).unwrap())
            .execute(&format!("INSERT INTO t VALUES ({id}, '{branch}')"))
            .unwrap();
    };
    write("a", 1);
    write("b", 1);
    write("b", 2);
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r");
    until("followed", &|| {
        rows_on(&rdb, "a") == Some(1) && rows_on(&rdb, "b") == Some(2)
    });
    r.stop();
    f.join().unwrap();
    drop(r);
    // Meanwhile: a written, b made again (empty, one row).
    write("a", 2);
    ps.execute("DROP BRANCH b").unwrap();
    ps.execute("CREATE BRANCH b").unwrap();
    write("b", 7);
    let (r, f) = following(&rdb, addr, "r");
    until("caught up", &|| {
        rows_on(&rdb, "a") == Some(2) && rows_on(&rdb, "b") == Some(1)
    });
    let rb = rdb.branch_database("b").unwrap();
    assert_eq!(
        one(&mut session(&rb), "SELECT id FROM t"),
        nucleus_sql::types::Value::Int(7)
    );
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// Synchronous replication and commit tokens (§M17.5 R3): with no replica
/// a commit waits, unseen; a replica seeded meanwhile lets it go, and from
/// then on each commit returns with the replica having it.  And without:
/// a token read on the primary, waited for on the replica, gives one's
/// own writes there.
#[test]
fn a_synchronous_commit_returns_once_its_replica_has_it() {
    let d = dir("sync");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    p.set_sync_replicas(1);
    let writer = {
        let pdb = pdb.clone();
        std::thread::spawn(move || {
            let mut s = session(&pdb);
            s.execute("INSERT INTO t VALUES (1, 'waits')").unwrap();
            token(&mut s)
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    assert!(!writer.is_finished(), "a commit with no replica returned");
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM t"),
        nucleus_sql::types::Value::Int(0),
        "a commit no replica has is seen"
    );
    // A replica: seeded with that commit, it lets it go.
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let config = ReplicaConfig {
        primary: client(addr),
        slot: "r1".into(),
        alternates: Vec::new(),
    };
    let r = Replica::start(rdb.clone(), config.clone()).unwrap();
    let follower = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    let started = Instant::now();
    while !writer.is_finished() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            p.slots()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let first = writer.join().unwrap();
    assert!(r.state().applied >= first as u64);
    // Each commit back with the replica having it: read there at once.
    let mut rs = session(&rdb);
    // (Answered at once, not with the next idle heartbeat a second on.)
    let started = Instant::now();
    for i in 2..40 {
        s.execute(&format!("INSERT INTO t VALUES ({i}, 'sync')"))
            .unwrap();
        let t = token(&mut s);
        assert!(
            u64::from(rdb.engine().visible()) >= t as u64,
            "commit {t} returned, the replica at {}",
            rdb.engine().visible()
        );
        assert_eq!(
            one(&mut rs, &format!("SELECT v FROM t WHERE id = {i}")),
            nucleus_sql::types::Value::Text("sync".into())
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "38 synchronous commits took {:?}",
        started.elapsed()
    );
    // Asynchronous: the token waited for.
    p.set_sync_replicas(0);
    let mut missed = 0;
    for i in 40..100 {
        // Half in a transaction block: its COMMIT's token.
        if i % 2 == 0 {
            s.execute("BEGIN").unwrap();
            s.execute(&format!("INSERT INTO t VALUES ({i}, 'async')"))
                .unwrap();
            s.execute("COMMIT").unwrap();
        } else {
            s.execute(&format!("INSERT INTO t VALUES ({i}, 'async')"))
                .unwrap();
        }
        let t = token(&mut s);
        if u64::from(rdb.engine().visible()) < t as u64 {
            missed += 1;
        }
        assert_eq!(
            one(&mut rs, &format!("SELECT nc_wait_commit({t}, 10000)")),
            nucleus_sql::types::Value::Bool(true)
        );
        assert_eq!(
            one(&mut rs, &format!("SELECT v FROM t WHERE id = {i}")),
            nucleus_sql::types::Value::Text("async".into())
        );
    }
    eprintln!("tokens waited for: {missed} of 60");
    // A token not reached in time: false, after the wait.
    let far = token(&mut s) + 1_000_000;
    let at = Instant::now();
    assert_eq!(
        one(&mut rs, &format!("SELECT nc_wait_commit({far}, 50)")),
        nucleus_sql::types::Value::Bool(false)
    );
    assert!(at.elapsed() >= Duration::from_millis(50));
    assert!(rs.execute("SELECT nc_wait_commit(-1, 0)").is_err());
    drop(rs);

    // Two replicas needed, one there: it has the commit, which waits.
    p.set_sync_replicas(2);
    let before = pdb.engine().last_commit();
    let insert = |id: i64| {
        let pdb = pdb.clone();
        std::thread::spawn(move || {
            let mut s = session(&pdb);
            s.execute(&format!("INSERT INTO t VALUES ({id}, 'two')"))
                .unwrap();
            token(&mut s) as u64
        })
    };
    let done = |w: &std::thread::JoinHandle<u64>| {
        let started = Instant::now();
        while !w.is_finished() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                p.slots()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let writer = insert(200);
    let started = Instant::now();
    while pdb.engine().last_commit() <= before
        || r.state().applied < u64::from(pdb.engine().last_commit())
    {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !writer.is_finished(),
        "a commit one of two replicas has returned"
    );
    // The replica started again — ahead of what its primary shows — picks
    // up where it was.
    r.stop();
    follower.join().unwrap();
    drop(r);
    drop(rdb);
    let rdb = open(&rd, false);
    let r = Replica::start(rdb.clone(), config).unwrap();
    let follower = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    // (Following again while its commit is still unseen there.)
    let started = Instant::now();
    while !r.state().connected {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            r.state()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!writer.is_finished());
    p.set_sync_replicas(1);
    done(&writer);
    writer.join().unwrap();
    let writer = insert(201);
    done(&writer);
    let t = writer.join().unwrap();
    assert!(u64::from(rdb.engine().visible()) >= t);
    assert_eq!(r.state().error, None);
    r.stop();
    follower.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A server on `db` serving replicas from `d`.
fn serve(db: &Database, d: &Path) -> (SocketAddr, Arc<Primary>) {
    let p = Primary::open(db.clone(), d).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let config = nucleus_server::Config {
        replication: Some(Arc::clone(&p)),
        ..Default::default()
    };
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    (addr, p)
}

fn following(
    db: &Database,
    addr: SocketAddr,
    slot: &str,
) -> (Arc<Replica>, std::thread::JoinHandle<()>) {
    let r = Replica::start(
        db.clone(),
        ReplicaConfig {
            primary: client(addr),
            slot: slot.into(),
            alternates: Vec::new(),
        },
    )
    .unwrap();
    let f = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    (r, f)
}

/// Waits for `r` to stop with an error; the error.
fn refused(r: &Arc<Replica>) -> String {
    let started = Instant::now();
    loop {
        if let Some(e) = r.state().error {
            return e;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            r.state()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Failover (§M17.5 R4): a replica promoted is the primary of a new epoch,
/// its history the old primary's up to its last commit; a new replica
/// follows it; a replica of the old primary past the fork is told to be
/// seeded again; and the old primary, reached by a replica of the new
/// epoch, steps down.
/// A replica being seeded has nothing yet (gh #48): a synchronous commit
/// waiting, in the seed it is sent, is let go only once the replica has
/// installed it — not when the seed starts, though the slot's place is
/// looked at again meanwhile (another replica's answer, the count of
/// replicas set again).
#[test]
fn a_commit_waits_for_its_replicas_seed_to_be_installed() {
    let d = dir("seeding");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    // A seed that takes a while.
    s.execute("INSERT INTO t SELECT i, repeat('x', 200) FROM generate_series(1, 200000) i")
        .unwrap();
    p.set_sync_replicas(1);
    let writer = {
        let pdb = pdb.clone();
        std::thread::spawn(move || {
            let mut s = session(&pdb);
            s.execute("INSERT INTO t VALUES (0, 'waits')").unwrap();
            token(&mut s)
        })
    };
    let waiting = Instant::now();
    while pdb.engine().waiting_for_replicas().0 == 0 {
        assert!(
            waiting.elapsed() < Duration::from_secs(10),
            "no commit waiting"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    // (The seed is taken as the replica starts.)
    let starting = {
        let rdb = rdb.clone();
        std::thread::spawn(move || {
            let r = Replica::start(
                rdb,
                ReplicaConfig {
                    primary: client(addr),
                    slot: "r1".into(),
                    alternates: Vec::new(),
                },
            )
            .unwrap();
            let follower = {
                let r = Arc::clone(&r);
                std::thread::spawn(move || r.follow())
            };
            (r, follower)
        })
    };
    let started = Instant::now();
    // How far the seed is, as `nc_catalog.replication` has it.
    let seeded = || nucleus_server::replication::links(Some(&p), None)[0].seeded_bytes;
    let mut seen = Vec::new();
    while !writer.is_finished() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            p.slots()
        );
        if p.slots().iter().any(|s| s.name == "r1") {
            seen.extend(seeded());
        }
        // The slot's place looked at again while the seed goes on.
        p.set_sync_replicas(1);
        std::thread::sleep(Duration::from_millis(1));
    }
    let installed = u64::from(rdb.engine().last_commit());
    let first = writer.join().unwrap() as u64;
    assert!(
        installed >= first,
        "commit {first} answered, its only replica at {installed} ({:?})",
        p.slots()
    );
    assert!(seen.is_sorted(), "{seen:?}");
    assert!(seen.last().is_some_and(|n| *n > 40_000_000), "{seen:?}");
    assert_eq!(seeded(), None);
    let (r, follower) = starting.join().unwrap();
    r.stop();
    let _ = follower.join();
    let _ = std::fs::remove_dir_all(&d);
}

/// Synchronous replication asked again while the primary holds no lease
/// (its writes stopped as a replica's are: what a cluster's member does
/// until its lease is granted, a promoted replica's first moments) stays
/// on: its commits, once the lease is held, wait for a replica.  Turned
/// off so, a new primary answered its first commit with no replica
/// holding it (CI, the cluster failover test: its member had stopped
/// writes as the promotion asked for synchronous commits again).
#[test]
fn synchronous_commits_stay_so_through_a_primarys_lease_lapse() {
    let d = dir("lapse");
    let (_addr, pdb, p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY)").unwrap();
    p.set_sync_replicas(1);
    // No lease: writes stopped, as on a replica.
    pdb.engine().set_replica(true);
    p.set_sync_replicas(1);
    // The lease held again.
    pdb.engine().set_replica(false);
    let writer = {
        let pdb = pdb.clone();
        std::thread::spawn(move || {
            session(&pdb)
                .execute("INSERT INTO t VALUES (1)")
                .map(|_| ())
        })
    };
    let t = Instant::now();
    while pdb.engine().waiting_for_replicas().0 == 0 {
        assert!(
            !writer.is_finished(),
            "the commit was answered with no replica holding it"
        );
        assert!(t.elapsed() < Duration::from_secs(10), "no commit waiting");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Let go: no replica will come.
    p.set_sync_replicas(0);
    writer.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_promoted_replica_is_the_primary_of_a_new_epoch() {
    let d = dir("promote");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    let mut ps = |sql: &str| {
        s.execute(sql).unwrap();
    };
    ps("INSERT INTO t SELECT g, 'p' FROM generate_series(1, 100) g");
    let replica = |name: &str| {
        let rd = d.join(name);
        std::fs::create_dir_all(&rd).unwrap();
        (open(&rd, true), rd)
    };
    let (adb, ad) = replica("a");
    let (bdb, _) = replica("b");
    let (a, af) = following(&adb, addr, "a");
    let (b, bf) = following(&bdb, addr, "b");
    ps("UPDATE t SET v = 'p2' WHERE id <= 10");
    caught_up(&pdb, &a);
    caught_up(&pdb, &b);
    // b stops; the primary goes on (asynchronously: a has it, b not).
    b.stop();
    bf.join().unwrap();
    drop(b);
    ps("INSERT INTO t VALUES (101, 'after b')");
    let fork = caught_up(&pdb, &a);
    assert!(
        adb.engine()
            .begin()
            .get(nucleus_server::replication::POSITION_KEY)
            .unwrap()
            .is_some()
    );
    // A replica serves no replicas.
    let (aaddr, _ap) = serve(&adb, &ad);
    let (cdb, cd) = replica("c");
    let e = Replica::start(
        cdb.clone(),
        ReplicaConfig {
            primary: client(aaddr),
            slot: "c".into(),
            alternates: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(e.contains("is a replica"), "{e}");

    // a promoted: epoch 1, forked at its last commit, its position gone,
    // writable.
    // Watched throughout: it takes writes only once its database shows
    // the new epoch — in between, a replica of the old primary asking to
    // follow would be served from a place in the wrong log (issue #29).
    let watching = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let watcher = {
        let (db, w) = (adb.clone(), Arc::clone(&watching));
        std::thread::spawn(move || {
            let mut early = 0;
            while w.load(std::sync::atomic::Ordering::Acquire) {
                if !db.engine().is_replica()
                    && nucleus_server::replication::epochs(&db)
                        .unwrap()
                        .last()
                        .is_none_or(|e| e.0 == 0)
                {
                    early += 1;
                }
            }
            early
        })
    };
    assert_eq!(a.promote().unwrap(), 1);
    watching.store(false, std::sync::atomic::Ordering::Release);
    assert_eq!(
        watcher.join().unwrap(),
        0,
        "writes taken before the new epoch"
    );
    af.join().unwrap();
    assert!(a.promote().is_err());
    assert_eq!(
        nucleus_server::replication::epochs(&adb).unwrap(),
        vec![(1, u64::from(fork))]
    );
    assert_eq!(
        adb.engine()
            .begin()
            .get(nucleus_server::replication::POSITION_KEY)
            .unwrap(),
        None
    );
    let mut asess = session(&adb);
    asess.execute("INSERT INTO t VALUES (200, 'on a')").unwrap();
    // The old primary, not stopped, takes a write after the fork.
    ps("INSERT INTO t VALUES (102, 'lost')");

    // A new replica of a: seeded with epoch 1, following.
    let (c, cf) = following(&cdb, aaddr, "c");
    asess.execute("INSERT INTO t VALUES (201, 'on a')").unwrap();
    caught_up(&adb, &c);
    assert_eq!(
        nucleus_server::replication::epochs(&cdb).unwrap(),
        vec![(1, u64::from(fork))]
    );
    let mut cs = session(&cdb);
    assert_eq!(
        one(
            &mut cs,
            "SELECT count(*) FROM t WHERE id IN (101, 102, 200, 201)"
        ),
        nucleus_sql::types::Value::Int(3)
    );

    // b, of the old primary: at the fork or before it, new to a —
    // refused; and once it has what the old primary wrote after the fork,
    // past it — it seeds itself again from a, what the old primary wrote
    // after the fork gone (gh #57: no more refused for good).
    let (b, bf) = following(&bdb, aaddr, "b");
    let e = refused(&b);
    assert!(e.contains("is new here") && e.contains("55000"), "{e}");
    b.stop();
    bf.join().unwrap();
    drop(b);
    let (b, bf) = following(&bdb, addr, "b");
    caught_up(&pdb, &b);
    b.stop();
    bf.join().unwrap();
    drop(b);
    let mut bs = session(&bdb);
    assert_eq!(
        one(&mut bs, "SELECT count(*) FROM t WHERE id = 102"),
        nucleus_sql::types::Value::Int(1)
    );
    let (b, bf) = following(&bdb, aaddr, "b");
    asess.execute("INSERT INTO t VALUES (202, 'on a')").unwrap();
    caught_up(&adb, &b);
    assert_eq!(b.seeds(), 1);
    assert_eq!(
        nucleus_server::replication::epochs(&bdb).unwrap(),
        vec![(1, u64::from(fork))]
    );
    assert_eq!(
        one(
            &mut bs,
            "SELECT string_agg(id::text, ',' ORDER BY id) FROM t WHERE id > 100"
        ),
        nucleus_sql::types::Value::Text("101,200,201,202".into())
    );
    assert_eq!(
        one(&mut bs, "SELECT count(*) FROM t"),
        one(&mut asess, "SELECT count(*) FROM t")
    );
    // Following on: a's next commit there too.
    asess.execute("INSERT INTO t VALUES (203, 'on a')").unwrap();
    caught_up(&adb, &b);
    assert_eq!(
        one(&mut bs, "SELECT count(*) FROM t WHERE id = 203"),
        nucleus_sql::types::Value::Int(1)
    );
    b.stop();
    bf.join().unwrap();
    drop(bs);

    // c, of epoch 1, sent to the old primary: it steps down.
    c.stop();
    cf.join().unwrap();
    drop(c);
    drop(cs);
    drop(cdb);
    let cdb = open(&cd, true);
    let (c, cf) = following(&cdb, addr, "c");
    let e = refused(&c);
    assert!(e.contains("steps down"), "{e}");
    let e = s_err(&pdb, "INSERT INTO t VALUES (103, 'refused')");
    assert_eq!(e, "25006");
    c.stop();
    cf.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

fn s_err(db: &Database, sql: &str) -> String {
    session(db).execute(sql).unwrap_err().code.to_string()
}

/// Failover slots (§M17.5 R4b): a replica keeps its primary's other
/// replicas' slots, its own log held for them; promoted, it serves them
/// from where they are — no seed — though its log moved on meanwhile.  A
/// replica of another database is refused.
#[test]
fn the_other_replicas_follow_the_promoted_one_from_where_they_are() {
    let d = dir("siblings");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    let mut n = 0;
    let mut write = |s: &mut nucleus_sql::Session, rows: usize, what: &str| {
        s.execute(&format!(
            "INSERT INTO t SELECT g + {n}, repeat('{what}', 1000) FROM generate_series(1, {rows}) g"
        ))
        .unwrap();
        n += rows;
    };
    write(&mut s, 100, "p");
    let replica = |name: &str| {
        let rd = d.join(name);
        std::fs::create_dir_all(&rd).unwrap();
        (open(&rd, true), rd)
    };
    let (adb, ad) = replica("a");
    let (bdb, bd) = replica("b");
    let (a, af) = following(&adb, addr, "a");
    let (aaddr, ap) = serve(&adb, &ad);
    a.keep_slots(Arc::clone(&ap));
    let seeded = adb.engine().log_span().1;
    let (b, bf) = following(&bdb, addr, "b");
    let (_baddr, bp) = serve(&bdb, &bd);
    b.keep_slots(bp);
    for _ in 0..5 {
        write(&mut s, 50, "q");
    }
    caught_up(&pdb, &a);
    let at = caught_up(&pdb, &b);
    // a keeps b's slot at what b applied.
    let started = Instant::now();
    while !ap
        .slots()
        .iter()
        .any(|s| s.name == "b" && s.applied >= u64::from(at))
    {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            ap.slots()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Held from where b is, not from a's start.
    assert!(ap.slots()[0].restart > seeded, "{:?}", ap.slots());
    b.stop();
    bf.join().unwrap();
    drop(b);
    // The primary goes on: a's log moves well past where b is.
    for _ in 0..8 {
        write(&mut s, 500, "r");
        adb.checkpoint().unwrap();
    }
    let fork = caught_up(&pdb, &a);
    adb.checkpoint().unwrap();
    // (Without the hold, a's log would start past b.)
    assert!(adb.engine().log_start() <= ap.slots()[0].restart);
    a.promote().unwrap();
    af.join().unwrap();
    let mut asess = session(&adb);
    write(&mut asess, 10, "a");
    // b follows a from where it was.
    let (b, bf) = following(&bdb, aaddr, "b");
    let last = caught_up(&adb, &b);
    assert_eq!(b.state().error, None);
    same(&adb, &bdb, u64::from(at), last);
    assert!(u64::from(fork) < u64::from(last));
    b.stop();
    bf.join().unwrap();

    // Another database's primary: refused.
    let (qaddr, _qdb, _q) = primary(&d.join("q"));
    let (b, bf) = following(&bdb, qaddr, "b");
    let e = refused(&b);
    assert!(e.contains("another database"), "{e}");
    b.stop();
    bf.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A metric's value in a snapshot of `primary`'s, `replica`'s metrics.
fn metric(
    primary: Option<&Arc<Primary>>,
    replica: Option<&Arc<Replica>>,
    name: &str,
    labels: &[(&str, &str)],
) -> Option<f64> {
    let mut s = nucleus_platform::metrics::Snapshot::default();
    nucleus_server::replication::metrics(&mut s, primary, replica, None);
    s.value(name, labels)
}

/// The slots' cap (§M17.5 R6, PostgreSQL's `max_slot_wal_keep_size`): a
/// slot whose replica is away, holding more of the log than the cap, is
/// dropped and the log let go; its replica, back, is told why and to be
/// seeded again; seeded again under the same name, it follows.  A
/// connected replica past the cap is cut off the same way.
#[test]
fn a_slot_past_the_cap_is_dropped_and_its_replica_seeded_again() {
    let d = dir("cap");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut c = Client::connect(client(addr)).unwrap();
    sql(
        &mut c,
        "CREATE TABLE big (id bigint PRIMARY KEY, body text)",
    );
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r1");
    sql(&mut c, "INSERT INTO big VALUES (0, 'first')");
    caught_up(&pdb, &r);
    assert_eq!(
        metric(
            Some(&p),
            None,
            "nucleus_replication_slot_connected",
            &[("slot", "r1")]
        ),
        Some(1.0)
    );
    r.stop();
    f.join().unwrap();
    drop(r);
    drop(rdb);
    let started = Instant::now();
    while p.slots().iter().any(|s| s.peer.is_some()) {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    // Away, the slot holds what comes: about 3 MiB.
    p.set_max_retained(Some(1 << 20));
    assert_eq!(
        p.enforce_cap(),
        Vec::<String>::new(),
        "dropped under the cap"
    );
    // (Uncapped while the slot is looked at: the primary enforces the cap
    // on a thread of its own each second, and might drop it first.)
    p.set_max_retained(None);
    sql(
        &mut c,
        "INSERT INTO big SELECT g, repeat('x', 3000) FROM generate_series(1, 1000) g",
    );
    let held = metric(
        Some(&p),
        None,
        "nucleus_replication_slot_retained_bytes",
        &[("slot", "r1")],
    )
    .unwrap();
    assert!(held > f64::from(1 << 20), "{held}");
    assert_eq!(
        metric(
            Some(&p),
            None,
            "nucleus_replication_slot_connected",
            &[("slot", "r1")]
        ),
        Some(0.0)
    );
    let restart = p.slots()[0].restart;
    // (Setting the cap enforces it.)
    p.set_max_retained(Some(1 << 20));
    assert!(p.slots().is_empty());
    assert_eq!(p.lost_total(), 1);
    assert_eq!(
        metric(Some(&p), None, "nucleus_replication_slots_lost_total", &[]),
        Some(1.0)
    );
    // (A checkpoint lets go of the log before the one before it.)
    pdb.checkpoint().unwrap();
    sql(&mut c, "INSERT INTO big VALUES (-2, 'between')");
    pdb.checkpoint().unwrap();
    assert_eq!(pdb.engine().store().log_held(), None);
    assert!(
        pdb.engine().log_start() > restart,
        "the log still held from {restart}: starts at {}",
        pdb.engine().log_start()
    );
    // Back, it is told why.
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r1");
    let e = refused(&r);
    assert!(
        e.contains("slot r1 was dropped") && e.contains("--max-slot-log"),
        "{e}"
    );
    r.stop();
    f.join().unwrap();
    drop(r);
    drop(rdb);
    // Seeded again (a new directory), it follows under the same name.
    let rd2 = d.join("r2");
    std::fs::create_dir_all(&rd2).unwrap();
    let rdb2 = open(&rd2, false);
    p.set_max_retained(None);
    // (Through a relay: its answers held back below, so the slot's place
    // cannot keep up with the writes — a replica answering at once kept
    // it under even a byte's cap on a slow machine.)
    let relay = Silent::new(addr);
    let (r2, f2) = following(&rdb2, relay.addr, "r1");
    sql(&mut c, "INSERT INTO big VALUES (-1, 'after')");
    caught_up(&pdb, &r2);
    assert_eq!(p.slots().len(), 1);
    // Connected and past the cap (one byte): cut off — by whichever
    // enforces it first: setting the cap, the primary's own thread or
    // the call here (on a slow machine one of the first two did, and
    // the call here found nothing left to drop).
    relay.silence(true);
    p.set_max_retained(Some(1));
    let started = Instant::now();
    let mut id = 10_000;
    while {
        p.enforce_cap();
        p.lost_total() == 1
    } {
        assert!(started.elapsed() < Duration::from_secs(10));
        id += 1;
        sql(&mut c, &format!("INSERT INTO big VALUES ({id}, 'more')"));
    }
    relay.silence(false);
    let e = refused(&r2);
    assert!(e.contains("slot r1 was dropped"), "{e}");
    let started = Instant::now();
    while !p.slots().is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            p.slots()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Not kept for a restart either.
    let kept = std::fs::read_to_string(d.join("p").join("replication-slots")).unwrap();
    assert!(!kept.contains("r1 "), "{kept}");
    r2.stop();
    f2.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// The metrics of both ends (§M17.5 R6): roles, writability, the links'
/// lag; and a synchronous commit with no replica counted as waiting,
/// for longer and longer, until one comes.
#[test]
fn the_metrics_show_each_end_and_the_commits_waiting() {
    let d = dir("metrics");
    let (addr, pdb, p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    s.execute("CREATE TABLE t (id bigint PRIMARY KEY, v text)")
        .unwrap();
    let m = |name: &str, labels: &[(&str, &str)]| metric(Some(&p), None, name, labels);
    assert_eq!(
        m("nucleus_replication_role", &[("role", "primary")]),
        Some(1.0)
    );
    assert_eq!(m("nucleus_replication_writable", &[]), Some(1.0));
    assert_eq!(m("nucleus_replication_epoch", &[]), Some(0.0));
    assert_eq!(
        m("nucleus_replication_sync_waiting_commits", &[]),
        Some(0.0)
    );
    p.set_sync_replicas(1);
    assert_eq!(m("nucleus_replication_sync_replicas", &[]), Some(1.0));
    let writer = {
        let pdb = pdb.clone();
        std::thread::spawn(move || {
            session(&pdb)
                .execute("INSERT INTO t VALUES (1, 'waits')")
                .unwrap();
        })
    };
    let started = Instant::now();
    while m("nucleus_replication_sync_waiting_commits", &[]) != Some(1.0) {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    let first = m("nucleus_replication_sync_wait_seconds", &[]).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let later = m("nucleus_replication_sync_wait_seconds", &[]).unwrap();
    assert!(later >= first + 0.04, "{first} then {later}");
    // A replica: the commit let go, nothing waiting.
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let (r, f) = following(&rdb, addr, "r1");
    writer.join().unwrap();
    assert_eq!(
        m("nucleus_replication_sync_waiting_commits", &[]),
        Some(0.0)
    );
    assert_eq!(m("nucleus_replication_sync_wait_seconds", &[]), Some(0.0));
    caught_up(&pdb, &r);
    let started = Instant::now();
    while m("nucleus_replication_slot_lag_commits", &[("slot", "r1")]) != Some(0.0) {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        m("nucleus_replication_slot_lag_seconds", &[("slot", "r1")]),
        Some(0.0)
    );
    // The replica's side.
    let mr = |name: &str| metric(None, Some(&r), name, &[]);
    assert_eq!(
        metric(
            None,
            Some(&r),
            "nucleus_replication_role",
            &[("role", "replica")]
        ),
        Some(1.0)
    );
    assert_eq!(mr("nucleus_replication_writable"), Some(0.0));
    assert_eq!(mr("nucleus_replica_connected"), Some(1.0));
    assert_eq!(mr("nucleus_replica_lag_commits"), Some(0.0));
    assert!(mr("nucleus_replica_heard_seconds").unwrap() < 5.0);
    // Its primary gone: no longer connected.
    r.stop();
    f.join().unwrap();
    assert_eq!(mr("nucleus_replica_connected"), Some(0.0));
    let _ = std::fs::remove_dir_all(&d);
}

/// A TCP relay to `target` that can fall silent: the connections stay
/// open, nothing goes either way (a peer cut off without a reset — a
/// cable pulled, a firewall dropping packets).
struct Silent {
    addr: SocketAddr,
    silent: Arc<std::sync::atomic::AtomicBool>,
}

impl Silent {
    fn new(target: SocketAddr) -> Self {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&silent);
        std::thread::spawn(move || {
            for inbound in listener.incoming() {
                let (Ok(inbound), Ok(outbound)) = (inbound, std::net::TcpStream::connect(target))
                else {
                    continue;
                };
                for (mut from, mut to) in [
                    (inbound.try_clone().unwrap(), outbound.try_clone().unwrap()),
                    (outbound, inbound),
                ] {
                    let s = Arc::clone(&s);
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 16 << 10];
                        loop {
                            while s.load(Ordering::Acquire) {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            match from.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    // (Fallen silent meanwhile: held, never sent.)
                                    while s.load(Ordering::Acquire) {
                                        std::thread::sleep(Duration::from_millis(10));
                                    }
                                    if to.write_all(&buf[..n]).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        // (Nor does a close get through while silent.)
                        while s.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        Self { addr, silent }
    }

    fn silence(&self, on: bool) {
        self.silent.store(on, std::sync::atomic::Ordering::Release);
    }
}

/// A peer fallen silent is seen by a timeout (§M17.5 R6c; PostgreSQL's
/// `wal_receiver_timeout` and `wal_sender_timeout`): through a relay that
/// stops passing anything but keeps the connection, the replica stops
/// waiting for its primary and the primary lets go of the slot's
/// connection; heard again, the replica follows from where it was.
#[test]
fn a_silent_peer_is_seen_by_a_timeout() {
    let d = dir("silent");
    let (addr, pdb, p) = primary(&d.join("p"));
    p.set_timeout(Duration::from_millis(1500));
    let relay = Silent::new(addr);
    let mut c = Client::connect(client(addr)).unwrap();
    sql(&mut c, "CREATE TABLE t (id bigint PRIMARY KEY, v text)");
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let rdb = open(&rd, false);
    let r = Replica::start(
        rdb.clone(),
        ReplicaConfig {
            primary: Config {
                read_timeout: Some(Duration::from_millis(1500)),
                ..client(relay.addr)
            },
            slot: "r1".into(),
            alternates: Vec::new(),
        },
    )
    .unwrap();
    let f = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    sql(&mut c, "INSERT INTO t VALUES (1, 'before')");
    caught_up(&pdb, &r);
    relay.silence(true);
    let cut = Instant::now();
    let connected = |p: &Arc<Primary>| p.slots().iter().any(|s| s.peer.is_some());
    while r.state().connected || connected(&p) {
        assert!(
            cut.elapsed() < Duration::from_secs(10),
            "still connected: {:?}, {:?}",
            r.state(),
            p.slots()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        cut.elapsed() >= Duration::from_secs(1),
        "{:?}",
        cut.elapsed()
    );
    sql(&mut c, "INSERT INTO t VALUES (2, 'meanwhile')");
    relay.silence(false);
    caught_up(&pdb, &r);
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A replica says its build (PLAN.md §M29 U4): its slot keeps the level
/// it reads and its release, and a primary a release on reads it before
/// it opens — to hold its own upgrade until the replicas read it.  A
/// primary at a level its replica does not read refuses it.
#[test]
fn replicas_say_their_build_and_one_that_reads_less_is_refused() {
    use nucleus_storage::compat;
    let d = dir("builds");
    let (addr, _pdb, p) = primary(&d.join("p"));
    let config = ReplicaConfig {
        primary: client(addr),
        slot: "r1".into(),
        alternates: Vec::new(),
    };
    let rd = d.join("r");
    std::fs::create_dir_all(&rd).unwrap();
    let r = Replica::start(open(&rd, false), config).unwrap();
    until("the slot saved", &|| {
        Primary::replicas_below(&d.join("p"), compat::READS + 1).len() == 1
    });
    let s = &p.slots()[0];
    assert_eq!(
        (s.reads, s.release),
        (compat::READS, compat::this_release())
    );
    assert!(Primary::replicas_below(&d.join("p"), compat::READS).is_empty());
    let below = Primary::replicas_below(&d.join("p"), compat::READS + 1);
    assert_eq!(below[0].0, "r1");
    r.stop();

    // A primary at a level this build's replica does not read.
    let d2 = dir("builds-newer");
    let db = Database::open(
        d2.join("p").join("db"),
        Options {
            replication: true,
            upgrade: nucleus_kv::UpgradeOptions {
                target_level: Some(compat::READS + 1),
                ..Default::default()
            },
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(db.versions().level, compat::READS + 1);
    let p2 = Primary::open(db.clone(), &d2.join("p")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener.local_addr().unwrap();
    let kv: Arc<dyn Kv> = Arc::new(db);
    let cfg = nucleus_server::Config {
        replication: Some(p2),
        ..Default::default()
    };
    std::thread::spawn(move || nucleus_server::serve(listener, kv, cfg));
    let rd2 = d2.join("r");
    std::fs::create_dir_all(&rd2).unwrap();
    let e = Replica::start(
        open(&rd2, false),
        ReplicaConfig {
            primary: client(addr2),
            slot: "r2".into(),
            alternates: Vec::new(),
        },
    )
    .map(|_| ())
    .unwrap_err();
    assert!(
        e.contains(&format!("up to level {}", compat::READS))
            && e.contains(&format!("level {}", compat::READS + 1)),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&d2);
}

/// A replica logs in as a role with `REPLICATION`, no administrator's
/// (PLAN.md §M30 A11); one with neither is refused.
#[test]
fn a_replicas_login_is_no_administrators() {
    let d = dir("login");
    let (addr, pdb, _p) = primary(&d.join("p"));
    let mut s = session(&pdb);
    for text in [
        "CREATE ROLE root SUPERUSER LOGIN PASSWORD 'p'",
        "CREATE ROLE follower LOGIN REPLICATION PASSWORD 'p'",
        "CREATE ROLE ann LOGIN PASSWORD 'p'",
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "INSERT INTO t VALUES (1)",
    ] {
        s.execute(text).unwrap();
    }
    let config = |user: &str| ReplicaConfig {
        primary: Config {
            user: user.into(),
            password: Some("p".into()),
            ..client(addr)
        },
        slot: user.into(),
        alternates: Vec::new(),
    };
    let at = |user: &str| {
        let d = d.join(user);
        std::fs::create_dir_all(&d).unwrap();
        open(&d, false)
    };
    let e = Replica::start(at("ann"), config("ann"))
        .map(|_| ())
        .unwrap_err();
    assert!(e.contains("REPLICATION"), "{e}");
    let rdb = at("follower");
    let r = Replica::start(rdb.clone(), config("follower")).unwrap();
    let f = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    s.execute("INSERT INTO t VALUES (2)").unwrap();
    caught_up(&pdb, &r);
    assert_eq!(rows_on(&rdb, "main"), Some(2));
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}
