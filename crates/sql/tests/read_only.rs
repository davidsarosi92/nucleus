// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What may only read writes nothing (`25006`), whichever statement asks:
//! a session by `default_transaction_read_only` (gh #71), a login by its
//! access rule's `READ ONLY` — the statements that write in transactions
//! of their own too, which the session's read-only one does not hold.
//! (The setting's forms: `slt/107_read_only.slt`.)

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, ext::Context};

fn db() -> Arc<dyn Kv> {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(5)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let mut s = Session::new(Arc::clone(&db));
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, v int)",
        "INSERT INTO t VALUES (1, 1)",
        "CREATE TABLE log (at timestamptz NOT NULL, v int) PARTITION BY RANGE (at) EVERY (INTERVAL '1 day')",
        "INSERT INTO log VALUES ('2001-01-01 00:00:00+00', 1)",
        "CREATE SEQUENCE q",
        "CREATE ROLE root LOGIN SUPERUSER",
        "CREATE ACCESS RULE readers FOR root ALLOW READ ONLY",
    ] {
        run(&mut s, sql);
    }
    db
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn one(s: &mut Session, sql: &str) -> String {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows[0][0].render(),
        o => panic!("{o:?}"),
    }
}

/// Every way to change the database, those in transactions of their own
/// last.
const WRITES: &[&str] = &[
    "INSERT INTO t VALUES (2, 2)",
    "UPDATE t SET v = 9",
    "DELETE FROM t",
    "TRUNCATE t",
    "SELECT nextval('q')",
    "CREATE TABLE u (id int)",
    "DROP TABLE t",
    "ANALYZE t",
    "CREATE INDEX i ON t (v)",
    "CREATE INDEX CONCURRENTLY i ON t (v)",
    "ALTER TABLE t ALTER COLUMN v TYPE bigint",
    "ALTER TABLE t ALTER COLUMN v TYPE bigint CONCURRENTLY",
    "ALTER TABLE t SET (sync_conflict = 'last_writer_wins')",
    "ALTER TABLE t SET (engine = 'lsm')",
    "ALTER TABLE t SET STORAGE COLUMN",
    "ALTER TABLE log SET RETENTION (INTERVAL '30 days')",
    "CREATE BRANCH dev",
    "DROP BRANCH main2",
    "SYNC SHAPE mine AS SELECT * FROM t",
];

fn refuses_each(s: &mut Session, who: &str) {
    for sql in WRITES {
        match s.execute(sql) {
            Err(e) => assert_eq!(e.code, "25006", "{who}: {sql}: {e:?}"),
            Ok(_) => panic!("{who}: {sql}: went through"),
        }
    }
    assert_eq!(one(s, "SELECT sum(id * 10 + v) FROM t"), "11", "{who}");
    assert_eq!(one(s, "SELECT count(*) FROM log"), "1", "{who}");
}

#[test]
fn a_session_read_only_by_default_writes_nothing() {
    let db = db();
    let mut s = Session::new(Arc::clone(&db));
    run(&mut s, "SET default_transaction_read_only = on");
    refuses_each(&mut s, "the setting");
    // Not reused for another request, and what a pool hands on writes.
    assert!(!s.reuse());
    run(&mut s, "DISCARD ALL");
    run(&mut s, "INSERT INTO t VALUES (2, 2)");
    assert!(s.reuse());
}

#[test]
fn a_login_that_may_only_read_writes_nothing() {
    let db = db();
    let mut s = Session::new(Arc::clone(&db));
    s.login("root").unwrap();
    s.admit(Context::default()).unwrap();
    refuses_each(&mut s, "the access rule");
    // Its own word does not lift it.
    run(&mut s, "SET default_transaction_read_only = off");
    refuses_each(&mut s, "the access rule, the setting off");
    assert_eq!(one(&mut s, "SHOW transaction_read_only"), "on");
    run(&mut s, "BEGIN READ WRITE");
    assert_eq!(
        s.execute("INSERT INTO t VALUES (3, 3)").unwrap_err().code,
        "25006"
    );
    run(&mut s, "ROLLBACK");
}
