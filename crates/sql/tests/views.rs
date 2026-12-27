// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Views (PLAN.md §M30 A9): whose rights count, what a hidden row may
//! give away, two sessions at once, statements kept across a change, and
//! the definitions a dump replays.  What a view answers is
//! `slt/114_views.slt`'s.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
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

/// A table of three rows, `bob` who reads, `ann` who owns nothing yet.
fn people() -> Session {
    let mut s = Session::new(db());
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, a text, secret int)",
        "INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20), (3, 'z', 30)",
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE ann LOGIN",
    ] {
        run(&mut s, sql);
    }
    s
}

#[test]
fn a_reader_needs_the_view_and_its_owner_what_is_beneath() {
    let mut s = people();
    run(&mut s, "CREATE VIEW v AS SELECT id, a FROM t");
    run(&mut s, "SET ROLE bob");
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42501");
    assert_eq!(code(&mut s, "SELECT count(*) FROM v"), "42501");
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT SELECT ON v TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(rows(&mut s, "SELECT * FROM v WHERE id = 2"), ["2 y"]);
    assert_eq!(code(&mut s, "SELECT * FROM t"), "42501");
    // A view of its own over it gives it no more than it has.
    assert_eq!(code(&mut s, "DROP VIEW v"), "42501");
    assert_eq!(code(&mut s, "ALTER VIEW v RENAME TO w"), "42501");
    assert_eq!(code(&mut s, "COMMENT ON VIEW v IS 'mine'"), "42501");
    assert_eq!(
        code(&mut s, "CREATE OR REPLACE VIEW v AS SELECT id, a FROM t"),
        "42501"
    );
    run(&mut s, "RESET ROLE");

    // Its owner's rights, as they are when it is read.
    run(&mut s, "ALTER VIEW v OWNER TO ann");
    run(&mut s, "SET ROLE bob");
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42501");
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT SELECT (id, a) ON t TO ann");
    run(&mut s, "SET ROLE bob");
    assert_eq!(rows(&mut s, "SELECT a FROM v WHERE id = 1"), ["x"]);
    run(&mut s, "RESET ROLE");
    run(&mut s, "REVOKE SELECT (a) ON t FROM ann");
    run(&mut s, "SET ROLE bob");
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(code(&mut s, "DROP ROLE ann"), "2BP01");
}

#[test]
fn a_right_on_one_column_of_a_view_is_that_columns() {
    let mut s = people();
    run(&mut s, "CREATE VIEW v AS SELECT id, a, secret FROM t");
    run(&mut s, "GRANT SELECT (id, a) ON v TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(rows(&mut s, "SELECT id, a FROM v WHERE id = 3"), ["3 z"]);
    for sql in [
        "SELECT secret FROM v",
        "SELECT * FROM v",
        "SELECT id FROM v WHERE secret = 30",
        "SELECT id FROM v ORDER BY secret",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
}

#[test]
fn an_invokers_view_reads_as_who_reads_it() {
    let mut s = people();
    run(
        &mut s,
        "CREATE VIEW v WITH (security_invoker) AS SELECT id, a FROM t",
    );
    run(&mut s, "CREATE VIEW over AS SELECT * FROM v");
    run(&mut s, "GRANT SELECT ON v, over TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42501");
    // Beneath another's view, who reads it is that one's owner.
    assert_eq!(rows(&mut s, "SELECT count(*) FROM over"), ["3"]);
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT SELECT ON t TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM v"), ["3"]);
}

#[test]
fn row_level_security_is_the_owners_or_the_invokers() {
    let mut s = people();
    for sql in [
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY anns ON t TO ann USING (id = 3)",
        "CREATE POLICY bobs ON t TO bob USING (id = 2)",
        "GRANT SELECT ON t TO ann, bob",
        "CREATE VIEW mine AS SELECT id FROM t",
        "CREATE VIEW anns AS SELECT id FROM t",
        "ALTER VIEW anns OWNER TO ann",
        "CREATE VIEW readers WITH (security_invoker) AS SELECT id FROM t",
        "GRANT SELECT ON mine, anns, readers TO bob",
        "SET ROLE bob",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(
        rows(&mut s, "SELECT * FROM mine ORDER BY id"),
        ["1", "2", "3"]
    );
    assert_eq!(rows(&mut s, "SELECT * FROM anns"), ["3"]);
    assert_eq!(rows(&mut s, "SELECT * FROM readers"), ["2"]);
    // (Read twice: a plan kept is not another role's.)
    run(&mut s, "RESET ROLE");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM readers"), ["3"]);
    run(&mut s, "SET ROLE ann");
    assert_eq!(rows(&mut s, "SELECT id FROM t"), ["3"]);
}

#[test]
fn a_write_through_a_view_needs_the_right_on_each() {
    let mut s = people();
    for sql in [
        "CREATE VIEW v AS SELECT id, a FROM t",
        "GRANT SELECT, INSERT, UPDATE (a), DELETE ON v TO bob",
        "SET ROLE bob",
        "INSERT INTO v VALUES (4, 'bobs')",
        "UPDATE v SET a = 'mine' WHERE id = 4",
        "DELETE FROM v WHERE id = 1",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(code(&mut s, "UPDATE v SET id = 9"), "42501");
    assert_eq!(code(&mut s, "UPDATE t SET a = 'x'"), "42501");
    assert_eq!(
        code(&mut s, "INSERT INTO v (id, secret) VALUES (5, 5)"),
        "42703"
    );
    run(&mut s, "RESET ROLE");
    // The owner's rights beneath, as they are now.
    run(&mut s, "GRANT SELECT, INSERT ON t TO ann");
    run(&mut s, "ALTER VIEW v OWNER TO ann");
    run(&mut s, "SET ROLE bob");
    run(&mut s, "INSERT INTO v VALUES (5, 'anns')");
    assert_eq!(code(&mut s, "UPDATE v SET a = 'x'"), "42501");
    assert_eq!(code(&mut s, "DELETE FROM v"), "42501");
    run(&mut s, "RESET ROLE");
    // As who writes.
    run(&mut s, "ALTER VIEW v SET (security_invoker)");
    run(&mut s, "GRANT SELECT ON t TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(code(&mut s, "INSERT INTO v VALUES (6, 'x')"), "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(
        rows(&mut s, "SELECT id, a FROM t ORDER BY id"),
        ["2 y", "3 z", "4 mine", "5 anns"]
    );
}

#[test]
fn a_write_through_a_view_keeps_to_the_policies_and_the_rows_shown() {
    let mut s = people();
    for sql in [
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY anns ON t TO ann USING (id < 3)",
        "GRANT ALL ON t TO ann",
        "CREATE VIEW v AS SELECT id, a, secret FROM t WHERE secret <> 20",
        "ALTER VIEW v OWNER TO ann",
        "GRANT ALL ON v TO bob",
        "SET ROLE bob",
    ] {
        run(&mut s, sql);
    }
    // Rows 2 (the view's condition) and 3 (the policy) are never asked.
    for sql in [
        "UPDATE v SET a = 'w' WHERE 1 / (secret - 20) < 9 AND 1 / (secret - 30) < 9 RETURNING id",
        "DELETE FROM v WHERE 1 / (secret - 20) > 9 OR 1 / (secret - 30) > 9 RETURNING id",
    ] {
        let r = s.execute(sql);
        assert!(r.is_ok(), "{sql}: {r:?}");
    }
    assert_eq!(code(&mut s, "INSERT INTO v VALUES (7, 'x', 1)"), "42501");
    assert_eq!(code(&mut s, "UPDATE v SET id = 8"), "42501");
    run(&mut s, "INSERT INTO v VALUES (0, 'x', 1)");
    run(&mut s, "RESET ROLE");
    assert_eq!(
        rows(&mut s, "SELECT id, a FROM t ORDER BY id"),
        ["0 x", "1 w", "2 y", "3 z"]
    );
}

/// `*` reads every column: `RETURNING *` gives no more than `SELECT` may.
#[test]
fn returning_everything_needs_the_right_to_read_it() {
    let mut s = people();
    run(&mut s, "CREATE VIEW v AS SELECT id, a FROM t");
    run(&mut s, "GRANT INSERT, UPDATE, DELETE ON t, v TO bob");
    run(&mut s, "SET ROLE bob");
    for sql in [
        "UPDATE t SET a = 'x' RETURNING *",
        "UPDATE t SET a = 'x' RETURNING t.*",
        "INSERT INTO t VALUES (9, 'x', 1) RETURNING *",
        "DELETE FROM t RETURNING *",
        "DELETE FROM t USING (VALUES (1)) x (i) RETURNING t.*",
        "UPDATE t SET a = 'x' FROM (VALUES (1)) x (i) RETURNING *",
        "UPDATE v SET a = 'x' RETURNING *",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT SELECT ON t, v TO bob");
    run(&mut s, "SET ROLE bob");
    assert_eq!(
        rows(&mut s, "DELETE FROM t WHERE id = 1 RETURNING *"),
        ["1 x 10"]
    );
    assert_eq!(
        rows(&mut s, "DELETE FROM v WHERE id = 2 RETURNING *"),
        ["2 y"]
    );
}

/// A write with parameters is described, and run, by the view's names.
#[test]
fn parameters_of_a_write_through_a_view() {
    let mut s = people();
    run(
        &mut s,
        "CREATE VIEW v (k, label) AS SELECT id, a FROM t WHERE id < 100",
    );
    let insert = "INSERT INTO v (label, k) VALUES ($1, $2) RETURNING k";
    let stmt = nucleus_sql::parser::parse_one(insert).unwrap();
    let (params, cols) = s.describe(&stmt, Some(insert)).unwrap();
    assert_eq!(
        params,
        [
            Some(nucleus_sql::DataType::Text),
            Some(nucleus_sql::DataType::Integer)
        ]
    );
    assert_eq!(cols.unwrap()[0].name, "k");
    s.run(&stmt, &[Value::Text("p".into()), Value::Int(8)])
        .unwrap();
    let update = "UPDATE v SET label = $1 WHERE k = $2 RETURNING *";
    let stmt = nucleus_sql::parser::parse_one(update).unwrap();
    let (params, cols) = s.describe(&stmt, Some(update)).unwrap();
    assert_eq!(params.len(), 2);
    assert_eq!(cols.unwrap().len(), 2);
    s.run(&stmt, &[Value::Text("q".into()), Value::Int(8)])
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE id = 8"), ["q"]);
}

#[test]
fn a_barrier_keeps_hidden_rows_from_a_readers_condition() {
    let mut s = people();
    for sql in [
        "CREATE VIEW open AS SELECT id, secret FROM t WHERE id <> 3",
        "CREATE VIEW shut WITH (security_barrier) AS SELECT id, secret FROM t WHERE id <> 3",
        "CREATE VIEW outer_shut AS SELECT * FROM shut",
        "GRANT SELECT ON open, shut, outer_shut TO bob",
        "SET ROLE bob",
    ] {
        run(&mut s, sql);
    }
    // Row 3's secret is 30: a division by zero would tell of it.
    for view in ["shut", "outer_shut"] {
        for probe in [
            "1 / (secret - 30) < 0",
            "secret > 0 AND 1 / (secret - 30) < 0",
            "CASE WHEN secret = 30 THEN 1 / 0 ELSE 1 END = 1",
        ] {
            let sql = format!("SELECT id FROM {view} WHERE {probe} ORDER BY id");
            let r = s.execute(&sql);
            assert!(r.is_ok(), "{sql}: {r:?}");
        }
    }
    assert_eq!(rows(&mut s, "SELECT id FROM shut WHERE id = 2"), ["2"]);
}

#[test]
fn of_a_view_made_and_its_table_dropped_at_once_one_fails() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, n int)");
    for change in [
        "DROP TABLE t",
        "ALTER TABLE t DROP COLUMN n",
        "ALTER TABLE t RENAME TO other",
        "ALTER TABLE t ALTER COLUMN n TYPE bigint",
    ] {
        run(&mut a, "BEGIN");
        run(&mut a, "CREATE VIEW v AS SELECT id, n FROM t");
        let changed = b.execute(change).map(|_| ());
        let made = a.execute("COMMIT").map(|_| ());
        assert!(
            changed.is_err() || made.is_err(),
            "{change}: both went through"
        );
        // Whichever stayed, the view can be read or is not there.
        let _ = a.execute("ROLLBACK");
        if made.is_ok() {
            assert_eq!(rows(&mut b, "SELECT count(*) FROM v"), ["0"], "{change}");
        } else {
            assert_eq!(code(&mut b, "SELECT count(*) FROM v"), "42P01", "{change}");
        }
        let _ = b.execute("DROP VIEW IF EXISTS v");
        let _ = b.execute("DROP TABLE IF EXISTS other");
        let _ = b.execute("DROP TABLE IF EXISTS t");
        run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, n int)");
    }
}

#[test]
fn a_drop_first_leaves_no_view_without_its_table() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY)");
    run(&mut a, "BEGIN");
    run(&mut a, "DROP TABLE t");
    let made = b.execute("CREATE VIEW v AS SELECT id FROM t").map(|_| ());
    let dropped = a.execute("COMMIT").map(|_| ());
    assert!(made.is_err() || dropped.is_err());
    let _ = a.execute("ROLLBACK");
    if made.is_ok() {
        assert_eq!(rows(&mut b, "SELECT count(*) FROM v"), ["0"]);
    }
}

#[test]
fn a_view_made_does_not_wait_for_writers_nor_fail_them() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY)");
    run(&mut a, "BEGIN");
    run(&mut a, "INSERT INTO t VALUES (1)");
    run(&mut b, "BEGIN");
    run(&mut b, "CREATE VIEW v AS SELECT id FROM t");
    run(&mut a, "COMMIT");
    run(&mut b, "COMMIT");
    assert_eq!(rows(&mut b, "SELECT * FROM v"), ["1"]);
}

#[test]
fn two_sessions_replacing_a_view_leave_one_of_them_whole() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut a, "CREATE VIEW v AS SELECT 1 AS x");
    run(&mut a, "BEGIN");
    run(&mut b, "BEGIN");
    run(&mut a, "CREATE OR REPLACE VIEW v AS SELECT 2 AS x");
    let second = b
        .execute("CREATE OR REPLACE VIEW v AS SELECT 3 AS x, 4 AS y")
        .map(|_| ());
    run(&mut a, "COMMIT");
    assert!(second.is_err() || b.execute("COMMIT").is_err());
    let _ = b.execute("ROLLBACK");
    assert_eq!(rows(&mut b, "SELECT * FROM v"), ["2"]);
}

#[test]
fn a_statement_kept_reads_the_view_as_it_is_now() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, n int)");
    run(&mut a, "INSERT INTO t VALUES (1, 10), (2, 20)");
    run(&mut a, "CREATE VIEW v AS SELECT id, n FROM t");
    let read = "SELECT * FROM v ORDER BY id";
    // (A text's plan is kept once it came again.)
    for _ in 0..4 {
        assert_eq!(rows(&mut a, read), ["1 10", "2 20"]);
    }
    run(
        &mut b,
        "CREATE OR REPLACE VIEW v AS SELECT id, n * 2 AS n, 'new' AS more FROM t WHERE id = 2",
    );
    for _ in 0..3 {
        assert_eq!(rows(&mut a, read), ["2 40 new"]);
    }
    run(&mut b, "ALTER TABLE t RENAME COLUMN n TO m");
    assert_eq!(rows(&mut a, read), ["2 40 new"]);
    run(&mut b, "DROP VIEW v");
    assert_eq!(code(&mut a, read), "42P01");
    run(&mut b, "CREATE TABLE v (id int)");
    assert!(rows(&mut a, read).is_empty());
}

/// As deep as views may go, each query as deep as one may be, at the
/// bottom of the deepest statement: refused or run on the stack of a
/// release server's session, never past it.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn views_read_views_only_so_deep() {
    nucleus_platform::session_thread("views")
        .stack_size(nucleus_platform::SESSION_STACK.min(nucleus_platform::RELEASE_STACK))
        .spawn(|| {
            for wrap in [0, 10, 40, 400] {
                let mut s = Session::new(db());
                run(&mut s, "CREATE VIEW v0 AS SELECT 1 AS x");
                let mut last = 0;
                let refused = (1..200).find_map(|i| {
                    let (open, close) = ("(".repeat(wrap), ")".repeat(wrap));
                    let sql = format!(
                        "CREATE VIEW v{i} AS SELECT {open}x{close} AS x FROM v{}",
                        i - 1
                    );
                    match s.execute(&sql) {
                        Ok(_) => {
                            last = i;
                            None
                        }
                        Err(e) => Some(e.code.to_string()),
                    }
                });
                assert_eq!(refused.as_deref(), Some("54001"), "{wrap}");
                if wrap == 0 {
                    assert!(last >= 20, "only {last} deep");
                }
                // Read at the bottom of ever deeper statements.
                for n in [0, 50, 100, 110, 115, 120, 125] {
                    let sql = format!(
                        "SELECT {}(SELECT x FROM v{last}){}",
                        "(SELECT ".repeat(n),
                        ")".repeat(n)
                    );
                    match s.execute(&sql) {
                        Ok(_) => {}
                        Err(e) => assert_eq!(e.code, "54001", "{wrap} {n}: {e:?}"),
                    }
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn views_that_double_at_every_one_are_refused() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE VIEW v0 AS SELECT 1 AS x");
    let refused = (1..25).find_map(|i| {
        let sql = format!(
            "CREATE VIEW v{i} AS SELECT a.x FROM v{0} a JOIN v{0} b ON a.x = b.x",
            i - 1
        );
        s.execute(&sql).err().map(|e| (i, e.code.to_string()))
    });
    assert_eq!(refused, Some((12, "54001".to_string())));
}

/// Every form replays from its definitions, after renames beneath too.
#[test]
fn the_definitions_replay() {
    let mut s = Session::new(db());
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id int PRIMARY KEY, a text, n int)",
        "CREATE TABLE u (id int PRIMARY KEY, b text)",
        "CREATE VIEW z AS SELECT app.t.id, app.t.a, u.b FROM app.t JOIN u USING (id)",
        "CREATE VIEW a WITH (security_barrier, security_invoker) AS SELECT * FROM z WHERE b <> 'it''s'",
        "CREATE MATERIALIZED VIEW m AS SELECT a, count(*) AS c FROM a GROUP BY a",
        "CREATE VIEW \"Odd Name\" (\"A b\") AS SELECT c FROM m",
        "CREATE RECURSIVE VIEW r (n) AS VALUES (1) UNION ALL SELECT n + 1 FROM r WHERE n < 3",
        "CREATE VIEW stars AS SELECT x.*, y.id AS other FROM app.t x, u AS y",
        "COMMENT ON VIEW z IS 'both'",
    ] {
        run(&mut s, sql);
    }
    let read = |s: &mut Session| {
        rows(
            s,
            "SELECT definition FROM nc_catalog.definitions ORDER BY position",
        )
    };
    let replays = |s: &mut Session| {
        let defs = read(s);
        let mut again = Session::new(db());
        for d in &defs {
            run(&mut again, d);
        }
        assert_eq!(read(&mut again), defs);
    };
    replays(&mut s);
    for sql in [
        "ALTER TABLE app.t RENAME COLUMN a TO aa",
        "ALTER TABLE app.t ADD COLUMN late int",
        "ALTER TABLE u RENAME TO u2",
        "ALTER VIEW z RENAME TO zz",
        "ALTER VIEW zz RENAME COLUMN b TO bb",
        "ALTER SCHEMA app RENAME TO app2",
    ] {
        run(&mut s, sql);
        // What reads them still does.
        for v in ["zz", "a", "m", "\"Odd Name\"", "r", "stars"] {
            if v == "zz" && !sql.contains("zz") && !sql.contains("app2") {
                continue;
            }
            rows(&mut s, &format!("SELECT * FROM {v}"));
        }
    }
    replays(&mut s);
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM nc_catalog.view_columns WHERE view_name = 'stars'"
        ),
        ["4"]
    );
}

/// `AS OF`: the view as it was, over what was; a branch's views are its
/// own.
#[test]
fn a_view_of_the_past_and_of_a_branch() {
    use std::time::Duration;
    let p = Arc::new(SimPlatform::new(1));
    let kv: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::clone(&p) as Arc<dyn nucleus_platform::Platform>,
            Path::new("/db"),
            Options {
                history_time: Duration::from_secs(3600),
                ..Options::default()
            },
        )
        .unwrap(),
    );
    let tick = || nucleus_platform::Platform::clock(&*p).sleep(Duration::from_secs(5));
    let mut s = Session::new(kv.clone());
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, a text)");
    run(&mut s, "INSERT INTO t VALUES (1, 'old')");
    run(&mut s, "CREATE VIEW v AS SELECT id, a FROM t");
    run(&mut s, "CREATE ROLE bob LOGIN");
    run(&mut s, "GRANT SELECT ON v TO bob");
    tick();
    let then = rows(&mut s, "SELECT now()").remove(0);
    tick();
    run(&mut s, "UPDATE t SET a = 'new'");
    run(
        &mut s,
        "CREATE OR REPLACE VIEW v AS SELECT id, upper(a) AS a FROM t",
    );
    assert_eq!(rows(&mut s, "SELECT * FROM v"), ["1 NEW"]);
    assert_eq!(
        rows(&mut s, &format!("SELECT * FROM v AS OF TIMESTAMP '{then}'")),
        ["1 old"]
    );
    run(&mut s, "CREATE BRANCH dev");
    let mut dev = Session::new(kv.branch("dev").unwrap());
    run(
        &mut dev,
        "CREATE OR REPLACE VIEW v AS SELECT id, a || '?' AS a FROM t",
    );
    run(&mut dev, "CREATE VIEW only AS SELECT 1 AS x");
    assert_eq!(rows(&mut dev, "SELECT * FROM v"), ["1 new?"]);
    assert_eq!(rows(&mut s, "SELECT * FROM v"), ["1 NEW"]);
    assert_eq!(code(&mut s, "SELECT * FROM only"), "42P01");
    // As the view reads: bob has no right on the table, then or now.
    run(&mut s, "SET ROLE bob");
    assert_eq!(
        rows(&mut s, &format!("SELECT a FROM v AS OF TIMESTAMP '{then}'")),
        ["old"]
    );
    assert_eq!(
        code(&mut s, &format!("SELECT a FROM t AS OF TIMESTAMP '{then}'")),
        "42501"
    );
}

/// A view's select list may call set-returning functions; such a view is
/// read, not written through.
#[test]
fn a_view_of_a_set() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, tags text[])");
    run(&mut s, "INSERT INTO t VALUES (1, '{a,b}'), (2, '{}')");
    run(
        &mut s,
        "CREATE VIEW v AS SELECT id, unnest(tags) AS tag FROM t",
    );
    assert_eq!(rows(&mut s, "SELECT * FROM v"), ["1 a", "1 b"]);
    assert_eq!(code(&mut s, "UPDATE v SET id = 3"), "55000");
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM nc_catalog.views WHERE NOT updatable"
        ),
        ["v"]
    );
}

/// `ALTER TABLE … OWNER TO` (§M30): with the table its sequences, and
/// nothing left to the one it was taken from; of a view too.
#[test]
fn a_table_changes_hands() {
    let mut s = people();
    for sql in [
        "CREATE TABLE o (id int GENERATED ALWAYS AS IDENTITY, n serial, a text)",
        "ALTER TABLE o OWNER TO ann",
        "SET ROLE ann",
        "GRANT SELECT ON o TO bob",
        "INSERT INTO o (a) VALUES ('hers')",
        "ALTER TABLE o ADD COLUMN more int",
        "ALTER TABLE o OWNER TO CURRENT_USER",
    ] {
        run(&mut s, sql);
    }
    // To a role she is no member of, and of a table that is not hers.
    assert_eq!(code(&mut s, "ALTER TABLE o OWNER TO bob"), "42501");
    assert_eq!(code(&mut s, "ALTER TABLE t OWNER TO ann"), "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(code(&mut s, "ALTER TABLE o OWNER TO nobody"), "42704");
    assert_eq!(code(&mut s, "ALTER TABLE nothing OWNER TO bob"), "42P01");
    run(&mut s, "ALTER TABLE o OWNER TO bob");
    run(&mut s, "SET ROLE ann");
    for sql in [
        "SELECT * FROM o",
        "INSERT INTO o (a) VALUES ('no longer')",
        "SELECT nextval('o_n_seq')",
        "DROP TABLE o",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(&mut s, "RESET ROLE");
    run(&mut s, "SET ROLE bob");
    run(&mut s, "INSERT INTO o (a) VALUES ('his')");
    assert_eq!(
        rows(&mut s, "SELECT id, n, a FROM o"),
        ["1 1 hers", "2 2 his"]
    );
    // A view given away keeps nothing for who had it.
    run(&mut s, "RESET ROLE");
    for sql in [
        "CREATE VIEW v AS SELECT id FROM t",
        "GRANT SELECT ON t TO ann, bob",
        "ALTER TABLE v OWNER TO ann",
        "SET ROLE ann",
        "GRANT SELECT ON v TO PUBLIC",
        "REVOKE SELECT ON v FROM PUBLIC",
        "RESET ROLE",
        "ALTER VIEW v OWNER TO bob",
        "SET ROLE ann",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(code(&mut s, "SELECT * FROM v"), "42501");
}

/// `LIKE` reads a table's definition: who may not read it takes none.
#[test]
fn like_needs_select() {
    let mut s = people();
    run(&mut s, "GRANT CREATE ON SCHEMA public TO bob; SET ROLE bob");
    assert_eq!(code(&mut s, "CREATE TABLE mine (LIKE t)"), "42501");
    run(&mut s, "RESET ROLE; GRANT SELECT ON t TO bob; SET ROLE bob");
    run(&mut s, "CREATE TABLE mine (LIKE t INCLUDING ALL)");
    run(&mut s, "INSERT INTO mine VALUES (1, 'x', 1)");
}

/// `CURRENT_USER` is who runs a statement, not who was there when its
/// text was read.
#[test]
fn current_user_is_who_runs_it() {
    let mut s = people();
    for sql in [
        "CREATE ROLE eve SUPERUSER",
        "CREATE SCHEMA own",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE TYPE ty AS ENUM ('a')",
        "CREATE DOMAIN dom AS int",
        "CREATE VIEW v AS SELECT 1 AS n",
    ] {
        run(&mut s, sql);
    }
    let give = "ALTER TABLE t OWNER TO CURRENT_USER; ALTER VIEW v OWNER TO CURRENT_USER;
         ALTER SCHEMA own OWNER TO CURRENT_USER; ALTER FUNCTION f() OWNER TO CURRENT_USER;
         ALTER TYPE ty OWNER TO CURRENT_USER; ALTER DOMAIN dom OWNER TO CURRENT_USER";
    // (The same texts, by two roles.)
    run(&mut s, give);
    run(&mut s, "SET ROLE eve");
    run(&mut s, give);
    run(&mut s, "CREATE SCHEMA AUTHORIZATION CURRENT_USER");
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, owner FROM nc_catalog.schemas WHERE name IN ('own', 'eve') ORDER BY 1"
        ),
        ["eve eve", "own eve"]
    );
    run(&mut s, "ALTER ROLE eve NOSUPERUSER");
    for sql in [
        "ALTER TABLE t ADD COLUMN more int",
        "ALTER VIEW v RENAME TO w",
        "ALTER FUNCTION f() RENAME TO g",
        "ALTER TYPE ty RENAME TO tz",
        "ALTER DOMAIN dom RENAME TO dam",
    ] {
        run(&mut s, sql);
    }
}

/// What a release before 0.5.0 would miss raises the database to the level
/// they refuse, when the first is made and not before (`compat::SQL_OBJECTS`).
#[test]
fn what_an_older_release_would_miss_raises_the_level() {
    let raising = [
        "CREATE VIEW v AS SELECT id FROM p",
        "CREATE SCHEMA s",
        "CREATE DOMAIN d AS int CHECK (VALUE > 0)",
        "CREATE TYPE c AS (a int)",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE TABLE r (p int REFERENCES p DEFERRABLE)",
        "ALTER TABLE q ADD CONSTRAINT k CHECK (p > 0) NOT VALID",
        "CREATE SCHEDULE e EVERY '1 day' AS SELECT 1",
        "ALTER ROLE ALL SET work_mem = '8MB'",
        "CREATE TOKEN t FOR worker IN DATABASE nucleus",
    ];
    for sql in raising {
        let db = Database::open_in_memory(Options::in_memory()).unwrap();
        let kv: Arc<dyn Kv> = Arc::new(db.clone());
        let mut s = Session::new(kv);
        for plain in [
            "CREATE ROLE worker",
            "CREATE TABLE p (id int PRIMARY KEY)",
            "CREATE TABLE q (p int REFERENCES p, CHECK (p > 1))",
            "CREATE TYPE mood AS ENUM ('ok')",
            "CREATE INDEX part ON p (id) WHERE id > 5",
        ] {
            s.execute(plain).unwrap();
            assert_eq!(db.versions().level, 1, "{plain}");
        }
        s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(db.versions().level, 2, "{sql}");
    }
}
