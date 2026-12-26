// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Composite types (PLAN.md §M30 A6): a type changed while others write,
//! kept statements, every storage, rights, a schema renamed, the diff.
//! What one means is `slt/119_composites.slt`'s.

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

#[test]
fn a_type_changed_beside_a_write() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE TYPE c AS (x int, y text)");
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, v c)");
    // A value of the type as it was, committed after an attribute came.
    run(&mut b, "BEGIN");
    run(&mut b, "INSERT INTO t VALUES (1, '(1,a)')");
    run(&mut a, "ALTER TYPE c ADD ATTRIBUTE z int");
    let _ = b.execute("COMMIT");
    run(&mut b, "INSERT INTO t VALUES (2, '(1,a,)') ");
    for r in rows(&mut b, "SELECT v FROM t") {
        assert_eq!(r, "(1,a,)");
    }
    // A table made of a type whose attribute goes: one of them fails.
    run(&mut a, "DROP TABLE t");
    run(&mut b, "BEGIN");
    run(&mut b, "CREATE TABLE t (id int PRIMARY KEY, v c)");
    run(&mut b, "INSERT INTO t VALUES (1, '(1,a,3)')");
    run(&mut a, "ALTER TYPE c DROP ATTRIBUTE y");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    run(&mut a, "BEGIN");
    run(&mut a, "ALTER TYPE c DROP ATTRIBUTE z");
    run(&mut b, "CREATE TABLE t (id int PRIMARY KEY, v c)");
    assert_eq!(code(&mut a, "COMMIT"), "40001");
    run(&mut b, "INSERT INTO t VALUES (1, '(1,3)')");
}

#[test]
fn a_statement_kept_sees_the_attributes_as_they_are_now() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE TYPE c AS (x int, y int)");
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, v c)");
    run(&mut a, "INSERT INTO t VALUES (1, '(1,2)')");
    for _ in 0..3 {
        assert_eq!(rows(&mut b, "SELECT (v).y FROM t"), ["2"]);
        assert_eq!(rows(&mut b, "SELECT (v).* FROM t"), ["1 2"]);
    }
    run(&mut a, "ALTER TYPE c RENAME ATTRIBUTE y TO w");
    run(&mut a, "ALTER TYPE c RENAME ATTRIBUTE x TO y");
    assert_eq!(rows(&mut b, "SELECT (v).y FROM t"), ["1"]);
    run(&mut a, "ALTER TYPE c ADD ATTRIBUTE z int");
    assert_eq!(rows(&mut b, "SELECT (v).* FROM t"), ["1 2 NULL"]);
}

#[test]
fn values_in_every_storage() {
    for storage in ["row", "column"] {
        let mut s = Session::new(db());
        run(&mut s, "CREATE TYPE mood AS ENUM ('sad', 'ok')");
        run(&mut s, "CREATE TYPE c AS (x int, m mood)");
        run(
            &mut s,
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, v c, l c[]) WITH (storage = '{storage}')"
            ),
        );
        run(
            &mut s,
            "INSERT INTO t SELECT g, ROW(g % 3, CASE WHEN g % 2 = 0 THEN 'ok' ELSE 'sad' END)::c, \
             ARRAY[ROW(g, 'ok')::c] FROM generate_series(1, 6000) AS g",
        );
        run(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'");
        run(&mut s, "ALTER TYPE c ADD ATTRIBUTE n text");
        run(&mut s, "INSERT INTO t VALUES (6001, '(0,fine,)', NULL)");
        assert_eq!(
            rows(&mut s, "SELECT v, count(*) FROM t GROUP BY v ORDER BY v"),
            [
                "(0,sad,) 1000",
                "(0,fine,) 1001",
                "(1,sad,) 1000",
                "(1,fine,) 1000",
                "(2,sad,) 1000",
                "(2,fine,) 1000"
            ],
            "{storage}"
        );
        assert_eq!(
            rows(
                &mut s,
                "SELECT count(*), sum((v).x) FROM t WHERE (v).m = 'fine' AND v >= '(1,sad,)'"
            ),
            ["2000 3000"],
            "{storage}"
        );
        assert_eq!(
            rows(&mut s, "SELECT l FROM t WHERE id = 5999"),
            ["{\"(5999,fine,)\"}"],
            "{storage}"
        );
    }
}

#[test]
fn rights_on_a_type() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE ROLE ann LOGIN");
    run(&mut s, "GRANT CREATE ON SCHEMA public TO ann");
    run(&mut s, "CREATE TYPE c AS (x int)");
    run(&mut s, "CREATE SCHEMA closed");
    run(&mut s, "SET ROLE ann");
    for sql in [
        "ALTER TYPE c ADD ATTRIBUTE y int",
        "ALTER TYPE c RENAME TO d",
        "ALTER TYPE c OWNER TO ann",
        "COMMENT ON TYPE c IS 'x'",
        "DROP TYPE c",
        "CREATE TYPE closed.c AS (x int)",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(&mut s, "CREATE TYPE own AS (x c)");
    assert_eq!(code(&mut s, "ALTER TYPE own SET SCHEMA closed"), "42501");
    run(&mut s, "RESET ROLE");
    run(&mut s, "REVOKE USAGE ON TYPE c FROM PUBLIC");
    run(&mut s, "SET ROLE ann");
    assert_eq!(code(&mut s, "CREATE TYPE d AS (x c)"), "42501");
    assert_eq!(code(&mut s, "CREATE TABLE t (x c[])"), "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(code(&mut s, "DROP ROLE ann"), "2BP01");
    // A field of a column is the column's to read.
    run(&mut s, "CREATE TABLE secret (id int, v c)");
    run(&mut s, "GRANT SELECT (id) ON secret TO ann");
    run(&mut s, "SET ROLE ann");
    assert_eq!(code(&mut s, "SELECT (v).x FROM secret"), "42501");
    assert_eq!(code(&mut s, "SELECT (v).* FROM secret"), "42501");
}

#[test]
fn a_schema_renamed_with_its_types() {
    let mut s = Session::new(db());
    for sql in [
        "CREATE SCHEMA a",
        "CREATE TYPE a.mood AS ENUM ('sad', 'ok')",
        "CREATE TYPE a.c AS (m a.mood, n int)",
        "CREATE DOMAIN a.d AS a.c CHECK ((VALUE).n > 0)",
        "CREATE TABLE a.t (m a.mood, v a.c, d a.d, l a.mood[])",
        "INSERT INTO a.t VALUES ('ok', '(sad,1)', '(ok,2)', '{ok,sad}')",
        "CREATE VIEW a.w AS SELECT m, (v).n AS n FROM a.t",
        "ALTER SCHEMA a RENAME TO b",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(
        rows(&mut s, "SELECT * FROM b.t"),
        ["ok (sad,1) (ok,2) {ok,sad}"]
    );
    assert_eq!(rows(&mut s, "SELECT * FROM b.w WHERE m = 'ok'"), ["ok 1"]);
    assert_eq!(
        code(&mut s, "INSERT INTO b.t (d) VALUES ('(ok,0)')"),
        "23514"
    );
    assert_eq!(rows(&mut s, "SELECT ('(ok,1)'::b.c).m"), ["ok"]);
    assert_eq!(code(&mut s, "SELECT 'ok'::a.mood"), "3F000");
    // A view that writes a type's name keeps it.
    run(&mut s, "CREATE VIEW b.x AS SELECT 'ok'::b.mood AS m");
    assert_eq!(code(&mut s, "ALTER SCHEMA b RENAME TO c"), "2BP01");
    run(&mut s, "DROP SCHEMA b CASCADE");
    assert_eq!(
        rows(
            &mut s,
            "SELECT (SELECT count(*) FROM nc_catalog.composites) + \
             (SELECT count(*) FROM nc_catalog.domains) + (SELECT count(*) FROM nc_catalog.enums)"
        ),
        ["0"]
    );
}

#[test]
fn a_diff_alters_a_type() {
    let make = |sql: &[&str]| {
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        for q in sql {
            run(&mut s, q);
        }
        kv
    };
    let steps = |a: &Arc<dyn Kv>, b: &Arc<dyn Kv>| {
        let d = nucleus_sql::schema_diff::between(&**a, &**b).unwrap();
        d.statements
    };
    let a = make(&["CREATE TYPE c AS (x int, y text)", "CREATE TABLE t (v c)"]);
    let b = make(&[
        "CREATE TYPE c AS (x int, y text, z numeric(4,1))",
        "COMMENT ON TYPE c IS 'three'",
        "CREATE TABLE t (v c)",
    ]);
    let up = steps(&a, &b);
    assert_eq!(
        up,
        [
            "ALTER TYPE c ADD ATTRIBUTE z numeric(4,1)",
            "COMMENT ON TYPE c IS 'three'"
        ]
    );
    let mut s = Session::new(Arc::clone(&a));
    up.iter().for_each(|q| run(&mut s, q));
    assert!(steps(&a, &b).is_empty());
}
