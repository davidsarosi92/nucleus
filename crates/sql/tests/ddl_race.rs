// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! DDL that depends on a table's rows, and a write to them committed while
//! it runs.  The write was made under the old definition — the table's
//! definition it validated was still the old one, the new one committing
//! with the DDL — so the DDL's commit fails (`40001`) rather than keep an
//! index without the write's entries, a constraint the write breaks, or a
//! row of the old layout.  Run again, the DDL sees the write.  Found by
//! transfers between accounts running against `CREATE INDEX` and `ALTER
//! TABLE`: an index on `note` held entries for notes the rows no longer
//! had; then, two sessions at a time, a dropped column whose concurrent
//! insert kept it (its value read as the next column's), a `CHECK` and a
//! `NOT NULL` that rows broke, a column added whose new row had no default
//! (since, a default the same for every row is the rows' without reading
//! them, issue #18 — its case here is a volatile one's; and a column of a
//! table stored in rows is dropped where it is stored, its place left in
//! the rows).

use std::sync::Arc;

use nucleus_kv::{Database, Kv};
use nucleus_sql::{Output, Session, Value};

/// The DDL, the write committed under it, what the DDL run again gives
/// (`Ok` or an error code), and a query with its one value after.
type Case = (
    &'static str,
    &'static str,
    Result<(), &'static str>,
    Option<(&'static str, Value)>,
);

fn one(s: &mut Session, sql: &str) -> Value {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { mut rows, .. } => rows.remove(0).remove(0),
        o => panic!("{o:?}"),
    }
}

#[test]
fn ddl_fails_over_a_write_committed_under_it() {
    use Value::Int;
    let cases: Vec<Case> = vec![
        (
            "CREATE INDEX t_v ON t (v)",
            "UPDATE t SET v = 'new' WHERE id = 1",
            Ok(()),
            Some(("SELECT count(*) FROM t WHERE v = 'old'", Int(9))),
        ),
        (
            "CREATE INDEX t_e ON t ((k + 1))",
            "UPDATE t SET k = 50 WHERE id = 1",
            Ok(()),
            Some(("SELECT count(*) FROM t WHERE k + 1 = 51", Int(1))),
        ),
        (
            "CREATE UNIQUE INDEX t_u ON t (k)",
            "INSERT INTO t VALUES (100, 'x', 1)",
            Err("23505"),
            None,
        ),
        (
            "ALTER TABLE t ADD CONSTRAINT ck CHECK (v <> 'bad')",
            "UPDATE t SET v = 'bad' WHERE id = 1",
            Err("23514"),
            None,
        ),
        (
            "ALTER TABLE t ALTER COLUMN v SET NOT NULL",
            "UPDATE t SET v = NULL WHERE id = 1",
            Err("23502"),
            None,
        ),
        (
            "ALTER TABLE t ADD FOREIGN KEY (k) REFERENCES p (id)",
            "INSERT INTO t VALUES (100, 'x', 99)",
            Err("23503"),
            None,
        ),
        (
            "ALTER TABLE t ADD FOREIGN KEY (k) REFERENCES p (id)",
            "DELETE FROM p WHERE id = 3",
            Err("23503"),
            None,
        ),
        (
            "ALTER TABLE t ADD COLUMN w float NOT NULL DEFAULT random() + 7",
            "INSERT INTO t VALUES (100, 'x', 1)",
            Ok(()),
            Some(("SELECT w >= 7 FROM t WHERE id = 100", Value::Bool(true))),
        ),
        (
            "ALTER TABLE t ADD COLUMN g int GENERATED ALWAYS AS (k * 2) STORED",
            "INSERT INTO t VALUES (100, 'x', 21)",
            Ok(()),
            Some(("SELECT g FROM t WHERE id = 100", Int(42))),
        ),
        (
            "ALTER TABLE t DROP COLUMN v",
            "INSERT INTO t VALUES (100, 'x', 5)",
            Ok(()),
            Some(("SELECT k FROM t WHERE id = 100", Int(5))),
        ),
        (
            "ALTER TABLE t ALTER COLUMN k TYPE text",
            "INSERT INTO t VALUES (100, 'x', 5)",
            Ok(()),
            Some(("SELECT count(*) FROM t WHERE k = '5'", Int(2))),
        ),
    ];
    for kind in ["", "WITH (storage = column)", "WITH (engine = lsm)"] {
        for (ddl, write, again, after) in &cases {
            let kv: Arc<dyn Kv> =
                Arc::new(Database::open_in_memory(nucleus_kv::Options::in_memory()).unwrap());
            let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
            a.execute(&format!(
                "CREATE TABLE p (id INT PRIMARY KEY); \
                 INSERT INTO p SELECT i FROM generate_series(1, 20) i; \
                 CREATE TABLE t (id INT PRIMARY KEY, v TEXT, k INT) {kind}; \
                 INSERT INTO t SELECT i, 'old', i FROM generate_series(1, 10) i"
            ))
            .unwrap();
            let what = format!("{ddl} [{kind}] under {write}");
            a.execute(&format!("BEGIN ISOLATION LEVEL REPEATABLE READ; {ddl}"))
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            b.execute(write).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            let committed = a.execute("COMMIT").map(|_| ());
            // A column is dropped where it is stored, no row read (issue
            // #18; in rows or columns alike): the write's row, stored
            // under the old definition, keeps the column's place, which
            // readers pass over.
            if ddl.contains("DROP COLUMN") {
                assert_eq!(committed.map_err(|e| e.code), Ok(()), "{what}");
                if let Some((sql, want)) = after {
                    assert_eq!(one(&mut b, sql), *want, "{what}: {sql}");
                }
                continue;
            }
            let e = committed.unwrap_err();
            assert_eq!(e.code, "40001", "{what}: {e:?}");
            // Run again, it sees the write.
            let got = a.execute(ddl).map(|_| ()).map_err(|e| e.code);
            assert_eq!(got, *again, "{what}, again");
            if let Some((sql, want)) = after {
                assert_eq!(one(&mut b, sql), *want, "{what}: {sql}");
            }
        }
        // A column added with a default the same for every row reads no
        // row (issue #18): the write's row, stored under the old
        // definition, reads the default as the others do.
        let kv: Arc<dyn Kv> =
            Arc::new(Database::open_in_memory(nucleus_kv::Options::in_memory()).unwrap());
        let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
        a.execute(&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT, k INT) {kind}; \
             INSERT INTO t SELECT i, 'old', i FROM generate_series(1, 10) i"
        ))
        .unwrap();
        a.execute("BEGIN ISOLATION LEVEL REPEATABLE READ; ALTER TABLE t ADD COLUMN w int NOT NULL DEFAULT 7")
            .unwrap();
        b.execute("INSERT INTO t VALUES (100, 'x', 1)").unwrap();
        a.execute("COMMIT").unwrap();
        assert_eq!(one(&mut b, "SELECT sum(w) FROM t"), Int(77), "[{kind}]");
    }
}

/// DDL from many sessions at once (PLAN.md bug hunt 8): `CREATE … IF NOT
/// EXISTS` of what is there changes nothing, so none of them fails — its
/// audit record was the only write of its transaction, and sixteen at
/// once conflicted on the audit chain's head past their retries (a
/// Celery worker's connections each declaring its queue); tables of
/// their own from every session at once, all made — DDL goes one at a
/// time in a process (`audit::ddl_turn`): with eight, CI's musl runners
/// still lost forty tries a few times in 160.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn ddl_from_many_sessions_at_once() {
    const SESSIONS: usize = 16;
    const OWN: usize = SESSIONS;
    const EACH: usize = 20;
    let kv: Arc<dyn Kv> =
        Arc::new(Database::open_in_memory(nucleus_kv::Options::in_memory()).unwrap());
    let mut s = Session::new(Arc::clone(&kv));
    s.execute("CREATE TABLE t (id INT PRIMARY KEY); CREATE QUEUE q (m JSON)")
        .unwrap();
    let go = Arc::new(std::sync::Barrier::new(SESSIONS));
    let workers: Vec<_> = (0..SESSIONS)
        .map(|w| {
            let (kv, go) = (Arc::clone(&kv), Arc::clone(&go));
            std::thread::spawn(move || {
                let mut s = Session::new(kv);
                go.wait();
                let mut failed = Vec::new();
                for i in 0..EACH {
                    let mut sqls = vec![
                        "CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY)".to_string(),
                        "CREATE QUEUE IF NOT EXISTS q (m JSON)".to_string(),
                    ];
                    // Tables of their own (each writes the table ids'
                    // sequence and the audit chain's head: in turn).
                    if w < OWN {
                        sqls.push(format!("CREATE TABLE own_{w}_{i} (id INT PRIMARY KEY)"));
                    }
                    for sql in sqls {
                        if let Err(e) = s.execute(&sql) {
                            failed.push(format!("{sql}: {}", e.code));
                        }
                    }
                }
                failed
            })
        })
        .collect();
    let failed: Vec<String> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();
    assert!(
        failed.is_empty(),
        "{} failed: {:?}",
        failed.len(),
        &failed[..failed.len().min(5)]
    );
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM nc_catalog.tables WHERE name LIKE 'own_%'"
        ),
        Value::Int((OWN * EACH) as i64)
    );
}
