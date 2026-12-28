// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Audit records and transactions open for long (gh #78): what is
//! recorded meanwhile — a login, a refusal, another session's statement —
//! ends no schema change, every change committed has its record, and the
//! chain holds.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::in_memory()).unwrap())
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// The records from after the first `skip`, and the chain intact, numbered
/// without a gap.
fn log(s: &mut Session, skip: usize) -> Vec<String> {
    let all = texts(
        s,
        "SELECT seq, kind, detail FROM nc_catalog.audit ORDER BY seq",
    );
    for (i, r) in all.iter().enumerate() {
        assert!(r.starts_with(&format!("{} ", i + 1)), "{r} at {i}");
    }
    let chain = texts(s, "SELECT records, intact FROM nc_catalog.audit_chain");
    assert_eq!(chain, [format!("{} t", all.len())]);
    all[skip..]
        .iter()
        .map(|r| r.split_once(' ').unwrap().1.to_string())
        .collect()
}

#[test]
fn a_login_while_a_schema_change_is_open_does_not_end_it() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE before (x int)").unwrap();
    let skip = log(&mut s, 0).len();
    s.execute("BEGIN; CREATE TABLE a (x int); CREATE ROLE r")
        .unwrap();
    let other = Session::new(kv.clone());
    other.audit_login(true, "", "scram").unwrap();
    other.audit_login(false, "28P01", "wrong").unwrap();
    s.execute("CREATE TABLE b (x int)").unwrap();
    // Its own records are there for it to read, the login after its
    // snapshot not.
    let own = texts(&mut s, "SELECT detail FROM nc_catalog.audit ORDER BY seq");
    assert_eq!(own.len(), skip + 3, "{own:?}");
    s.execute("COMMIT").unwrap();
    assert_eq!(
        log(&mut s, skip),
        [
            "login scram",
            "login wrong",
            "ddl CREATE TABLE a (x int)",
            "ddl CREATE ROLE r",
            "ddl CREATE TABLE b (x int)",
        ]
    );
}

#[test]
fn what_is_rolled_back_leaves_no_record() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE before (x int)").unwrap();
    let skip = log(&mut s, 0).len();
    s.execute(
        "BEGIN; CREATE TABLE a (x int); SAVEPOINT p; CREATE TABLE b (x int); ROLLBACK TO p; COMMIT",
    )
    .unwrap();
    s.execute("BEGIN; CREATE TABLE c (x int); ROLLBACK")
        .unwrap();
    let got = log(&mut s, skip);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("CREATE TABLE a"), "{got:?}");
}

/// Statements recorded because the settings ask for it: two blocks open at
/// once, each writing rows of its own, both commit.
#[test]
fn recorded_writers_at_once_do_not_meet() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute(
        "CREATE TABLE t (id int PRIMARY KEY); ALTER DATABASE nucleus SET audit_statements = 'all'",
    )
    .unwrap();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv.clone()));
    a.execute("BEGIN; INSERT INTO t VALUES (1)").unwrap();
    b.execute("BEGIN; INSERT INTO t VALUES (2)").unwrap();
    a.execute("COMMIT").unwrap();
    b.execute("COMMIT").unwrap();
    // (Else what reads the log is recorded in it.)
    s.execute("ALTER DATABASE nucleus SET audit_statements = 'none'")
        .unwrap();
    let got = log(&mut s, 0);
    for n in [1, 2] {
        let of = |r: &&String| r.contains("INSERT INTO t") && r.contains(&format!("({n})"));
        assert_eq!(got.iter().filter(of).count(), 1, "{got:?}");
    }
}

/// Logins all the while, and schema changes, in blocks and alone, by one
/// session: none fails, all are recorded once.
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn logins_all_the_while() {
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let kv = db();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let logins = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| {
        let _stop = Stop(&stop);
        for _ in 0..3 {
            sc.spawn(|| {
                let s = Session::new(kv.clone());
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    s.audit_login(true, "", "scram").unwrap();
                    logins.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
        }
        let mut s = Session::new(kv.clone());
        for i in 0..15 {
            s.execute(&format!(
                "BEGIN; CREATE TABLE a{i} (x int); CREATE TABLE b{i} (x int); COMMIT"
            ))
            .unwrap();
            s.execute(&format!(
                "CREATE TABLE c{i} AS SELECT * FROM generate_series(1, 500) AS g(x)"
            ))
            .unwrap();
        }
    });
    let mut s = Session::new(kv.clone());
    let got = log(&mut s, 0);
    let count = |k: &str| got.iter().filter(|r| r.starts_with(k)).count();
    assert_eq!(count("ddl CREATE TABLE"), 45);
    assert_eq!(count("login"), logins.into_inner());
}
