// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `PREPARE`, `EXECUTE`, `DEALLOCATE` (PLAN.md §M30 A7) with transactions,
//! other sessions, schemas and rights.  What they mean is
//! `slt/122_prepare.slt`'s.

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
fn a_block_and_its_prepared_statements() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE TABLE t (n int PRIMARY KEY)");
    run(&mut s, "BEGIN");
    run(&mut s, "PREPARE put AS INSERT INTO t VALUES ($1)");
    run(&mut s, "EXECUTE put(1)");
    run(&mut s, "ROLLBACK");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), ["0"]);
    // Kept, whatever became of the block.
    run(&mut s, "EXECUTE put(2)");
    assert_eq!(rows(&mut s, "SELECT n FROM t"), ["2"]);
    for bad in [
        "EXECUTE put('x')",
        "EXECUTE nothing",
        "PREPARE put AS SELECT 1",
    ] {
        run(&mut s, "BEGIN");
        assert_ne!(code(&mut s, bad), "25P02");
        for after in ["SELECT 1", "EXECUTE put(3)", "PREPARE q AS SELECT 1"] {
            assert_eq!(code(&mut s, after), "25P02", "{bad}, {after}");
        }
        run(&mut s, "ROLLBACK");
    }
    // Arguments are evaluated in the block, and see its writes.
    run(&mut s, "BEGIN");
    run(&mut s, "EXECUTE put(3)");
    run(&mut s, "EXECUTE put((SELECT max(n) + 1 FROM t))");
    run(&mut s, "COMMIT");
    assert_eq!(rows(&mut s, "SELECT max(n) FROM t"), ["4"]);
    run(&mut s, "SET default_transaction_read_only = on");
    assert_eq!(code(&mut s, "EXECUTE put(9)"), "25006");
}

#[test]
fn seen_by_its_session_alone() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE TYPE mood AS ENUM ('sad', 'ok')");
    run(
        &mut a,
        "PREPARE q (int, mood) AS SELECT $1 + 1 AS n, $2 AS m",
    );
    assert_eq!(rows(&mut a, "EXECUTE q(1, 'ok')"), ["2 ok"]);
    assert_eq!(code(&mut a, "EXECUTE q(1, 'glad')"), "22P02");
    assert_eq!(
        rows(
            &mut a,
            "SELECT name, statement, parameter_types, result_types FROM \
             nc_catalog.prepared_statements WHERE name = 'q'"
        ),
        ["q PREPARE q (int, mood) AS SELECT $1 + 1 AS n, $2 AS m {integer,mood} {integer,mood}"]
    );
    assert_eq!(code(&mut b, "EXECUTE q(1, 'ok')"), "26000");
    assert_eq!(
        rows(
            &mut b,
            "SELECT count(*) FROM nc_catalog.prepared_statements"
        ),
        ["0"]
    );
}

#[test]
fn names_are_those_of_the_time_it_was_prepared() {
    let mut s = Session::new(db());
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TABLE a.t (n int)",
        "CREATE TABLE b.t (n int)",
        "INSERT INTO a.t VALUES (1)",
        "INSERT INTO b.t VALUES (2)",
        "SET search_path TO a",
        "PREPARE q AS SELECT n + $1 FROM t",
        "SET search_path TO b",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "EXECUTE q(10)"), ["11"]);
    assert_eq!(rows(&mut s, "EXECUTE q((SELECT n FROM t))"), ["3"]);
}

#[test]
fn as_the_role_that_executes() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE TABLE t (n int)");
    run(&mut s, "CREATE ROLE ann");
    run(&mut s, "PREPARE q AS SELECT count(*) FROM t");
    assert_eq!(rows(&mut s, "EXECUTE q"), ["0"]);
    run(&mut s, "SET ROLE ann");
    assert_eq!(code(&mut s, "EXECUTE q"), "42501");
}

#[test]
fn explained() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE TABLE t (n int PRIMARY KEY)");
    run(&mut s, "INSERT INTO t SELECT generate_series(1, 100)");
    run(&mut s, "PREPARE q AS SELECT n FROM t WHERE n = $1");
    let plan = rows(&mut s, "EXPLAIN EXECUTE q(5)").join("\n");
    assert!(plan.contains("(n = $1)"), "{plan}");
    let plan = rows(&mut s, "EXPLAIN ANALYZE EXECUTE q(5)").join("\n");
    assert!(plan.contains("rows=1"), "{plan}");
    assert_eq!(code(&mut s, "EXPLAIN EXECUTE q"), "42601");
}
