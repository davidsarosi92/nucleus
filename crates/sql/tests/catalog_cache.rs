// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A session's catalog cache (§M14.20 W8): kept while no commit writes the
//! catalog, never shown to a snapshot that reads the catalog otherwise.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::Session;
use nucleus_sql::session::Output;
use nucleus_sql::types::Value;

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(7)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    }
}

fn width(s: &mut Session, table: &str) -> usize {
    match s
        .execute(&format!("SELECT * FROM {table}"))
        .unwrap()
        .pop()
        .unwrap()
    {
        Output::Rows { columns, .. } => columns.len(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn another_sessions_ddl_is_seen() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    a.execute("CREATE TABLE t (x INT); INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(width(&mut b, "t"), 1);
    assert_eq!(width(&mut b, "t"), 1);
    a.execute("ALTER TABLE t ADD COLUMN y INT").unwrap();
    assert_eq!(width(&mut b, "t"), 2);
    a.execute("DROP TABLE t").unwrap();
    assert_eq!(b.execute("SELECT * FROM t").unwrap_err().code, "42P01");
    // Writes outside the catalog leave it be (and are seen).
    a.execute("CREATE TABLE u (x INT)").unwrap();
    assert_eq!(width(&mut b, "u"), 1);
    a.execute("INSERT INTO u VALUES (1), (2)").unwrap();
    assert_eq!(
        rows(&mut b, "SELECT count(*) FROM u"),
        vec![vec![Value::Int(2)]]
    );
}

#[test]
fn a_snapshot_reads_its_own_catalog() {
    let kv = db();
    let (mut a, mut b, mut c) = (
        Session::new(kv.clone()),
        Session::new(kv.clone()),
        Session::new(kv),
    );
    a.execute("CREATE TABLE t (x INT)").unwrap();
    b.execute("BEGIN").unwrap();
    assert_eq!(width(&mut b, "t"), 1);
    a.execute("ALTER TABLE t ADD COLUMN y INT").unwrap();
    // A newer snapshot fills its session's cache with the new definition…
    assert_eq!(width(&mut c, "t"), 2);
    // … the older one keeps reading its own.
    assert_eq!(width(&mut b, "t"), 1);
    b.execute("COMMIT").unwrap();
    assert_eq!(width(&mut b, "t"), 2);
}

#[test]
fn a_transactions_own_ddl_is_seen_and_rolled_back() {
    let kv = db();
    let mut a = Session::new(kv);
    a.execute("CREATE TABLE t (x INT)").unwrap();
    assert_eq!(width(&mut a, "t"), 1);
    a.execute("BEGIN; ALTER TABLE t ADD COLUMN y INT").unwrap();
    assert_eq!(width(&mut a, "t"), 2);
    a.execute("ROLLBACK").unwrap();
    assert_eq!(width(&mut a, "t"), 1);
    // Serializable, writing: the catalog read as it is.
    a.execute("BEGIN ISOLATION LEVEL SERIALIZABLE; INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(width(&mut a, "t"), 1);
    a.execute("COMMIT").unwrap();
}

#[test]
fn privileges_and_settings_are_seen() {
    let kv = db();
    let mut admin = Session::new(kv.clone());
    admin
        .execute("CREATE TABLE t (x INT); CREATE USER reader")
        .unwrap();
    let mut r = Session::new(kv.clone());
    r.login("reader").unwrap();
    assert_eq!(r.execute("SELECT * FROM t").unwrap_err().code, "42501");
    admin.execute("GRANT SELECT ON t TO reader").unwrap();
    assert_eq!(width(&mut r, "t"), 1);
    admin.execute("REVOKE SELECT ON t FROM reader").unwrap();
    assert_eq!(r.execute("SELECT * FROM t").unwrap_err().code, "42501");
    // Through a role.
    admin
        .execute("CREATE ROLE readers; GRANT SELECT ON t TO readers; GRANT readers TO reader")
        .unwrap();
    assert_eq!(width(&mut r, "t"), 1);
    admin.execute("REVOKE readers FROM reader").unwrap();
    assert_eq!(r.execute("SELECT * FROM t").unwrap_err().code, "42501");
    // A database setting.
    let show = |s: &mut Session| {
        rows(
            s,
            "SELECT value FROM nc_catalog.database_settings WHERE name = 'password_min_length'",
        )
    };
    assert_eq!(show(&mut admin), vec![vec![Value::Text("1".into())]]);
    admin
        .execute("ALTER DATABASE nucleus SET password_min_length = 8")
        .unwrap();
    let mut other = Session::new(kv);
    assert_eq!(
        other
            .execute("CREATE USER short PASSWORD 'short'")
            .unwrap_err()
            .code,
        "22023"
    );
}

#[test]
fn a_kept_plan_is_checked_for_who_runs_it() {
    let kv = db();
    let mut s = Session::new(kv);
    s.execute(
        "CREATE TABLE t (x INT, owner TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b'); \
         CREATE USER a; CREATE USER b; GRANT SELECT ON t TO a; GRANT SELECT ON t TO b; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY mine ON t USING (owner = current_user)",
    )
    .unwrap();
    let q = "SELECT x FROM t ORDER BY x";
    assert_eq!(
        rows(&mut s, q),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
    assert_eq!(rows(&mut s, q).len(), 2);
    // (A plan is kept once its text comes again: each twice.)
    s.execute("SET ROLE a").unwrap();
    for _ in 0..2 {
        assert_eq!(rows(&mut s, q), vec![vec![Value::Int(1)]]);
    }
    s.execute("SET ROLE b").unwrap();
    for _ in 0..2 {
        assert_eq!(rows(&mut s, q), vec![vec![Value::Int(2)]]);
    }
    s.execute("RESET ROLE; CREATE USER c; SET ROLE c").unwrap();
    assert_eq!(s.execute(q).unwrap_err().code, "42501");
}

#[test]
fn a_kept_plan_still_notes_its_tables_for_the_audit_log() {
    let kv = db();
    let mut s = Session::new(kv);
    s.execute(
        "CREATE TABLE pay (x INT); CREATE TABLE other (x INT); \
         ALTER DATABASE nucleus SET audit_tables = 'pay'",
    )
    .unwrap();
    for _ in 0..3 {
        s.execute("SELECT * FROM pay").unwrap();
        s.execute("SELECT * FROM other").unwrap();
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM nc_catalog.audit WHERE detail = 'SELECT * FROM pay'"
        ),
        vec![vec![Value::Int(3)]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM nc_catalog.audit WHERE detail = 'SELECT * FROM other'"
        ),
        vec![vec![Value::Int(0)]]
    );
}

#[test]
fn an_entry_by_text_serves_the_same_statement_only() {
    let kv = db();
    let mut s = Session::new(kv);
    s.execute("CREATE TABLE t (x INT, y TEXT)").unwrap();
    let parse = |sql: &str| nucleus_sql::parser::parse(sql).unwrap().pop().unwrap();
    let (a, b) = (
        parse("SELECT x FROM t WHERE x = $1"),
        parse("SELECT y, x FROM t WHERE y = $1"),
    );
    // A text given that is not the statement's (a front end's mistake);
    // the first kept once seen again.
    let mut describe = |stmt| s.describe(stmt, Some("the same text")).unwrap();
    let (pa, ca) = describe(&a);
    assert_eq!(describe(&a), (pa.clone(), ca.clone()));
    let (pb, cb) = describe(&b);
    assert_ne!(pa, pb);
    assert_eq!(ca.unwrap().len(), 1);
    assert_eq!(cb.unwrap().len(), 2);
    // A plan likewise.
    s.execute("INSERT INTO t VALUES (1, 'one')").unwrap();
    let (a, b) = (parse("SELECT x FROM t"), parse("SELECT y FROM t"));
    let mut run = |stmt| {
        s.note_text("the same text");
        match s.run(stmt, &[]).unwrap() {
            Output::Rows { rows, .. } => rows,
            other => panic!("{other:?}"),
        }
    };
    for _ in 0..2 {
        assert_eq!(run(&a), vec![vec![Value::Int(1)]]);
    }
    assert_eq!(run(&b), vec![vec![Value::Text("one".into())]]);
}

/// A text's statements are kept the second time it comes, as parsing it
/// gives them; a text that does not parse is refused each time.
#[test]
fn texts_parsed_again_are_parsed_alike() {
    let mut s = Session::new(db());
    let sql = "SELECT 1; select  2 AS two ;";
    let fresh = nucleus_sql::ext::parse_with_text(sql).unwrap();
    let (first, second, third) = (
        s.parse(sql).unwrap(),
        s.parse(sql).unwrap(),
        s.parse(sql).unwrap(),
    );
    for p in [&first, &second, &third] {
        assert_eq!(&p[..], &fresh[..]);
    }
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&second, &third));
    for _ in 0..3 {
        assert!(s.parse("SELEC 1").is_err());
    }
}

/// A statement's runs are counted under its normalized text, kept or not.
/// A database's statement statistics are its own: one opened after
/// another closed — often at the same address, which they were kept by
/// before (198 of 200 saw the others') — sees none of the other's text
/// (PLAN.md bug hunt 5).
#[test]
fn a_closed_databases_statements_are_not_anothers() {
    for i in 0..50 {
        let mut s = Session::new(db());
        s.execute(&format!("SELECT {i} AS marker_{i}")).unwrap();
        let seen = rows(
            &mut s,
            "SELECT query FROM nc_catalog.statements WHERE query LIKE '%marker%'",
        );
        assert_eq!(seen.len(), 1, "database {i}: {seen:?}");
    }
}

#[test]
fn statistics_count_a_kept_text() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE stk (id INT PRIMARY KEY)").unwrap();
    rows(&mut s, "SELECT nc_statements_reset()");
    for sql in [
        "SELECT * FROM stk WHERE id = 1",
        "SELECT * FROM stk WHERE id = 1",
        "SELECT * FROM stk WHERE id = 1",
        "select * from stk where id = 2",
    ] {
        rows(&mut s, sql);
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT query, calls FROM nc_catalog.statements WHERE query LIKE '%stk%' AND query NOT LIKE '%nc_catalog%'"
        ),
        vec![vec![
            Value::Text("SELECT * FROM stk WHERE id = $1".into()),
            Value::Int(4)
        ]]
    );
}

/// gh #53: a plan kept while other sessions' inserts make partitions
/// (`EVERY`) — each insert a new day's — is, in every snapshot, the plan
/// a text never seen gives.  Planning reads the statement's budget
/// settings in a transaction of its own; when that moved the cache to a
/// newer snapshot meanwhile, the plan read at the older one was kept
/// there, without the partition made between.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_kept_plan_sees_partitions_other_sessions_make() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let count = |s: &mut Session, sql: &str| match s.execute(sql) {
        Ok(mut o) => match o.pop() {
            Some(Output::Rows { rows, .. }) => Some(rows),
            _ => None,
        },
        Err(_) => None,
    };
    for round in 0..8u64 {
        let kv: Arc<dyn Kv> = Arc::new(
            Database::open_on(
                Arc::new(SimPlatform::new(round)),
                Path::new("/db"),
                Options::default(),
            )
            .unwrap(),
        );
        let mut s = Session::new(Arc::clone(&kv));
        s.execute(
            "CREATE TABLE r (id INT, at TIMESTAMP NOT NULL) \
             PARTITION BY RANGE (at) EVERY (interval '1 day'); \
             INSERT INTO r VALUES (0, timestamp '2026-12-10 01:00')",
        )
        .unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            for w in 0..3u64 {
                let (kv, stop) = (Arc::clone(&kv), &stop);
                sc.spawn(move || {
                    let mut s = Session::new(kv);
                    for i in 0..200u64 {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let day = i * 3 + w;
                        let _ = s.execute(&format!(
                            "INSERT INTO r VALUES ({}, timestamp '2026-12-09 01:00' - interval '{day} days')",
                            1000 + day
                        ));
                    }
                });
            }
            for k in 0..1500 {
                s.execute("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
                let fresh = count(&mut s, &format!("SELECT count(*) FROM r /* {k} */"));
                let kept = count(&mut s, "SELECT count(*) FROM r");
                s.execute("COMMIT").unwrap();
                if fresh.is_some() && kept.is_some() && fresh != kept {
                    stop.store(true, Ordering::SeqCst);
                    panic!("round {round}: the kept plan counts {kept:?}, a new one {fresh:?}");
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
    }
}
