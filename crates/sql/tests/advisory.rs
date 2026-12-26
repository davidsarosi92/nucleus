// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Advisory locks (PLAN.md §M30 A7) between sessions: who waits, for how
//! long, and what the next one sees.  A session's own are
//! `slt/123_advisory.slt`'s.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

/// (By the system's clock, which a statement's timeout is told by.)
fn db() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::in_memory()).unwrap())
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e.code.to_string(),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// Runs `sql` in `s` on a thread of its own.
fn later(mut s: Session, sql: &'static str) -> std::thread::JoinHandle<(Session, String)> {
    std::thread::spawn(move || {
        let r = match s.execute(sql) {
            Ok(_) => String::new(),
            Err(e) => e.code.to_string(),
        };
        (s, r)
    })
}

/// Until `n` locks are waited for.
fn until_waiting(s: &mut Session, n: usize) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let sql = "SELECT count(*) FROM nc_catalog.advisory_locks WHERE NOT held";
    while rows(s, sql) != [n.to_string()] {
        assert!(std::time::Instant::now() < end, "{n} never waited");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn of_a_session_and_of_a_transaction() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    let free = |b: &mut Session, k: &str| {
        let r = rows(b, &format!("SELECT nc_try_advisory_lock({k})"));
        rows(b, "SELECT nc_advisory_unlock_all()");
        r == ["t"]
    };
    // A session's outlives a rollback; its transaction's does not.
    run(&mut a, "BEGIN");
    rows(
        &mut a,
        "SELECT nc_advisory_lock(1), nc_advisory_xact_lock(2)",
    );
    assert!(!free(&mut b, "1") && !free(&mut b, "2") && free(&mut b, "3"));
    assert!(free(&mut b, "0, 1"), "two numbers are another space");
    run(&mut a, "ROLLBACK");
    assert!(!free(&mut b, "1") && free(&mut b, "2"));
    // Held twice, let go of twice.
    rows(&mut a, "SELECT nc_advisory_lock(1)");
    assert_eq!(rows(&mut a, "SELECT nc_advisory_unlock(1)"), ["t"]);
    assert!(!free(&mut b, "1"));
    assert_eq!(rows(&mut a, "SELECT nc_advisory_unlock(1)"), ["t"]);
    assert_eq!(rows(&mut a, "SELECT nc_advisory_unlock(1)"), ["f"]);
    assert!(free(&mut b, "1"));
    // A savepoint gives back what was taken after it.
    run(&mut a, "BEGIN");
    rows(&mut a, "SELECT nc_advisory_xact_lock(4)");
    run(&mut a, "SAVEPOINT s");
    rows(&mut a, "SELECT nc_advisory_xact_lock(5)");
    run(&mut a, "ROLLBACK TO s");
    assert!(!free(&mut b, "4") && free(&mut b, "5"));
    run(&mut a, "COMMIT");
    assert!(free(&mut b, "4"));
    // A statement's own transaction ends with it.
    rows(&mut a, "SELECT nc_advisory_xact_lock(6)");
    assert!(free(&mut b, "6"));
    // `DISCARD ALL` and the session's end let go.
    rows(&mut a, "SELECT nc_advisory_lock(7)");
    run(&mut a, "DISCARD ALL");
    assert!(free(&mut b, "7"));
    rows(&mut a, "SELECT nc_advisory_lock(8)");
    drop(a);
    assert!(free(&mut b, "8"));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn shared_ones_and_the_queue() {
    let kv = db();
    let mut s: Vec<Session> = (0..4).map(|_| Session::new(Arc::clone(&kv))).collect();
    let mut look = Session::new(kv);
    rows(&mut s[0], "SELECT nc_advisory_lock_shared(1)");
    rows(&mut s[1], "SELECT nc_advisory_lock_shared(1)");
    let writer = later(s.pop().unwrap(), "SELECT nc_advisory_lock(1)");
    until_waiting(&mut look, 1);
    // One who comes after the writer waits behind it …
    let try_shared = "SELECT nc_try_advisory_lock_shared(1)";
    assert_eq!(rows(&mut look, try_shared), ["f"]);
    let reader = later(s.pop().unwrap(), "SELECT nc_advisory_lock_shared(1)");
    until_waiting(&mut look, 2);
    // … but one who holds it does not.
    assert_eq!(rows(&mut s[0], try_shared), ["t"]);
    drop(s);
    let (writer, r) = writer.join().unwrap();
    assert_eq!(r, "");
    until_waiting(&mut look, 1);
    drop(writer);
    let (_reader, r) = reader.join().unwrap();
    assert_eq!(r, "");
    assert_eq!(rows(&mut look, try_shared), ["t"]);
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_wait_ends() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    let mut b = Session::new(Arc::clone(&kv));
    rows(&mut a, "SELECT nc_advisory_lock(1)");
    run(&mut b, "SET lock_timeout = '20ms'");
    assert_eq!(code(&mut b, "SELECT nc_advisory_lock(1)"), "55P03");
    run(&mut b, "SET lock_timeout = 0");
    run(&mut b, "SET statement_timeout = '20ms'");
    assert_eq!(code(&mut b, "SELECT nc_advisory_lock(1)"), "57014");
    run(&mut b, "SET statement_timeout = 0");
    // Nothing is left of those who gave up.
    assert_eq!(
        rows(
            &mut a,
            "SELECT key, key2, shared, held FROM nc_catalog.advisory_locks"
        ),
        ["1 NULL f t"]
    );
    // Two who wait for each other: the one who closes the circle fails.
    rows(&mut b, "SELECT nc_advisory_lock(2)");
    let b = later(b, "SELECT nc_advisory_lock(1)");
    until_waiting(&mut a, 1);
    assert_eq!(code(&mut a, "SELECT nc_advisory_lock(2)"), "40P01");
    rows(&mut a, "SELECT nc_advisory_unlock(1)");
    assert_eq!(b.join().unwrap().1, "");
}

/// Two who hold it shared and both want it alone.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn two_upgrades_are_a_deadlock() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    let mut b = Session::new(kv);
    rows(&mut a, "SELECT nc_advisory_lock_shared(1)");
    rows(&mut b, "SELECT nc_advisory_lock_shared(1)");
    let b = later(b, "SELECT nc_advisory_lock(1)");
    until_waiting(&mut a, 1);
    assert_eq!(code(&mut a, "SELECT nc_advisory_lock(1)"), "40P01");
    drop(a);
    assert_eq!(b.join().unwrap().1, "");
}

/// What the lock is for: read, then write, one at a time — no conflict,
/// no addition lost.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn what_the_last_holder_committed_is_seen() {
    let kv = db();
    run(&mut Session::new(Arc::clone(&kv)), "CREATE TABLE t (n int)");
    run(
        &mut Session::new(Arc::clone(&kv)),
        "INSERT INTO t VALUES (0)",
    );
    let all: Vec<_> = (0..6)
        .map(|_| {
            let mut s = Session::new(Arc::clone(&kv));
            std::thread::spawn(move || {
                for _ in 0..25 {
                    run(&mut s, "BEGIN");
                    rows(&mut s, "SELECT nc_advisory_xact_lock(9)");
                    run(&mut s, "UPDATE t SET n = n + 1");
                    run(&mut s, "COMMIT");
                }
            })
        })
        .collect();
    for t in all {
        t.join().unwrap();
    }
    assert_eq!(rows(&mut Session::new(kv), "SELECT n FROM t"), ["150"]);
}

/// A block that read a table with its lock keeps its snapshot.
#[test]
fn a_snapshot_read_from_stays() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE TABLE t (n int)");
    rows(&mut a, "SELECT nc_advisory_lock(1)");
    run(&mut a, "BEGIN");
    let sql = "SELECT count(*), nc_try_advisory_xact_lock(2) FROM t";
    assert_eq!(rows(&mut a, sql), ["0 t"]);
    run(&mut b, "INSERT INTO t VALUES (1)");
    assert_eq!(rows(&mut a, "SELECT count(*) FROM t"), ["0"]);
    run(&mut a, "COMMIT");
    // Nor does a lock of before the block begin it again.
    rows(&mut a, "SELECT nc_advisory_lock(3)");
    run(&mut a, "BEGIN");
    assert_eq!(rows(&mut a, "SELECT 1"), ["1"]);
    run(&mut b, "INSERT INTO t VALUES (1)");
    assert_eq!(rows(&mut a, "SELECT count(*) FROM t"), ["1"]);
}
