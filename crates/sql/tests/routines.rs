// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Stored routines (PLAN.md §M30 A8): whose rights they run with, what a
//! statement and its transaction make of what they write, how deep they
//! go.  What one gives is `slt/125_routines.slt`'s.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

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

#[test]
fn whose_rights() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE ROLE owner; CREATE ROLE clerk; GRANT CREATE ON SCHEMA public TO owner;
         SET ROLE owner;
         CREATE TABLE pay (who text, sum integer); INSERT INTO pay VALUES ('a', 5), ('b', 7);
         CREATE FUNCTION total() RETURNS bigint LANGUAGE sql AS 'SELECT sum(sum) FROM pay';
         CREATE FUNCTION total_for_all() RETURNS bigint LANGUAGE sql SECURITY DEFINER
             AS 'SELECT sum(sum) FROM pay';
         CREATE FUNCTION me() RETURNS text LANGUAGE sql SECURITY DEFINER AS 'SELECT current_user';
         CREATE FUNCTION through() RETURNS bigint LANGUAGE sql SECURITY DEFINER AS 'SELECT total()';
         SET ROLE clerk",
    );
    assert_eq!(code(&mut s, "SELECT total()"), "42501");
    for _ in 0..3 {
        assert_eq!(rows(&mut s, "SELECT total_for_all(), me()"), ["12 owner"]);
        assert_eq!(rows(&mut s, "SELECT through(), current_user"), ["12 clerk"]);
    }
    // Not its to change, drop or replace.
    for sql in [
        "DROP FUNCTION total()",
        "ALTER FUNCTION total() STABLE",
        "ALTER FUNCTION total() RENAME TO t2",
        "COMMENT ON FUNCTION total() IS 'x'",
        "CREATE OR REPLACE FUNCTION total() RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint'",
        "CREATE FUNCTION mine() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(
        &mut s,
        "SET ROLE owner; REVOKE EXECUTE ON FUNCTION total_for_all() FROM PUBLIC; SET ROLE clerk",
    );
    assert_eq!(code(&mut s, "SELECT total_for_all()"), "42501");
    run(
        &mut s,
        "SET ROLE owner; GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO clerk; SET ROLE clerk",
    );
    assert_eq!(rows(&mut s, "SELECT total_for_all()"), ["12"]);
    // A new owner's rights, from then on.
    run(
        &mut s,
        "RESET ROLE; GRANT CREATE ON SCHEMA public TO clerk;
         ALTER FUNCTION total_for_all() OWNER TO clerk",
    );
    assert_eq!(code(&mut s, "SELECT total_for_all()"), "42501");
    // One of the name dropped and made again has none of its grants.
    run(
        &mut s,
        "REVOKE EXECUTE ON FUNCTION me() FROM PUBLIC; DROP FUNCTION me();
         CREATE FUNCTION me() RETURNS text LANGUAGE sql AS 'SELECT current_user'; SET ROLE clerk",
    );
    assert_eq!(rows(&mut s, "SELECT me()"), ["clerk"]);
}

#[test]
fn what_it_writes_is_the_statements() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE log (id serial PRIMARY KEY, n integer UNIQUE);
         CREATE FUNCTION put(n integer) RETURNS bigint LANGUAGE sql
             AS 'INSERT INTO log (n) VALUES (n); SELECT count(*) FROM log'",
    );
    let count = "SELECT count(*) FROM log";
    // Again and again, its plan kept.
    for i in 1..=4 {
        assert_eq!(rows(&mut s, &format!("SELECT put({i})")), [i.to_string()]);
    }
    for i in 5..=8 {
        let sql = "SELECT put((SELECT coalesce(max(n), 0) + 1 FROM log)::integer)";
        assert_eq!(rows(&mut s, sql), [i.to_string()]);
    }
    // A failure takes all of it back; in a block, what came before too.
    assert_eq!(
        code(&mut s, "SELECT put(x) FROM (VALUES (20), (1)) v (x)"),
        "23505"
    );
    assert_eq!(rows(&mut s, count), ["8"]);
    run(&mut s, "BEGIN; SELECT put(30); SAVEPOINT a; SELECT put(31)");
    assert_eq!(rows(&mut s, count), ["10"]);
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(rows(&mut s, count), ["9"]);
    run(&mut s, "COMMIT");
    assert_eq!(rows(&mut s, count), ["9"]);
    // One that may only read.
    run(&mut s, "BEGIN READ ONLY");
    assert_eq!(code(&mut s, "SELECT put(40)"), "25006");
    run(&mut s, "ROLLBACK; SET default_transaction_read_only = on");
    assert_eq!(code(&mut s, "SELECT put(40)"), "25006");
    run(&mut s, "SET default_transaction_read_only = off");
    // Two of one statement meet.
    assert_eq!(code(&mut s, "SELECT put(50), put(50)"), "23505");
    // The writes of a function the statement's own writes follow.
    run(
        &mut s,
        "CREATE TABLE other (k integer PRIMARY KEY, c bigint)",
    );
    run(
        &mut s,
        "INSERT INTO other SELECT x, put(x) FROM (VALUES (60), (61)) v (x)",
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM other ORDER BY k"),
        ["60 10", "61 11"]
    );
    assert_eq!(rows(&mut s, count), ["11"]);
    assert_eq!(
        rows(&mut s, "DELETE FROM other RETURNING put(k::integer + 10)"),
        ["12", "13"]
    );
    // DDL within one, and what is made there read by the next.
    run(
        &mut s,
        "CREATE FUNCTION make() RETURNS void LANGUAGE sql AS 'CREATE TABLE made (x integer)';
         SELECT make(); INSERT INTO made VALUES (1)",
    );
    assert_eq!(rows(&mut s, "SELECT x FROM made"), ["1"]);
}

#[test]
fn a_row_the_statement_writes_too() {
    let mut s = Session::new(db());
    for storage in ["row", "column"] {
        run(
            &mut s,
            &format!(
                "DROP TABLE IF EXISTS t; CREATE TABLE t (id integer PRIMARY KEY, n integer) WITH (storage = '{storage}');
                 INSERT INTO t SELECT x, x FROM generate_series(1, 50) x;
                 CREATE INDEX ON t (n);
                 CREATE OR REPLACE FUNCTION bump(i integer) RETURNS integer LANGUAGE sql
                     AS 'UPDATE t SET n = n + 100 WHERE id = i RETURNING n'"
            ),
        );
        assert_eq!(
            code(&mut s, "UPDATE t SET n = bump(id) WHERE id < 4"),
            "27000"
        );
        assert_eq!(code(&mut s, "DELETE FROM t WHERE bump(id) > 0"), "27000");
        assert_eq!(rows(&mut s, "SELECT sum(n) FROM t"), ["1275"], "{storage}");
        if storage == "row" {
            // Another row is another matter.
            run(&mut s, "UPDATE t SET n = bump(id + 10) WHERE id < 4");
            let sql = "SELECT id, n FROM t WHERE n > 100 ORDER BY id";
            assert_eq!(
                rows(&mut s, sql),
                ["1 111", "2 112", "3 113", "11 111", "12 112", "13 113"]
            );
        }
        run(&mut s, "DROP TABLE t");
    }
}

/// In a block, over rows it has not committed; a catalog read again after
/// one is replaced, switched off, or dropped.
#[test]
fn replaced_and_switched_off() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(
        &mut a,
        "CREATE FUNCTION f(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x + 1'",
    );
    for _ in 0..3 {
        assert_eq!(rows(&mut b, "SELECT f(1)"), ["2"]);
    }
    run(
        &mut a,
        "CREATE OR REPLACE FUNCTION f(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x + 2'",
    );
    assert_eq!(rows(&mut b, "SELECT f(1)"), ["3"]);
    run(&mut a, "ALTER FUNCTION f(integer) DISABLE");
    let e = b.execute("SELECT f(1)").unwrap_err();
    assert_eq!(
        (e.code, &*e.message),
        ("55000", "function f(integer) is disabled")
    );
    run(&mut a, "ALTER FUNCTION f ENABLE");
    assert_eq!(rows(&mut b, "SELECT f(1)"), ["3"]);
    run(&mut a, "DROP FUNCTION f");
    assert_eq!(code(&mut b, "SELECT f(1)"), "42883");
}

/// On the stack a release build gives a session.
#[test]
fn as_deep_as_it_may() {
    let deep = || {
        let mut s = Session::new(db());
        run(
            &mut s,
            "CREATE FUNCTION down(n integer) RETURNS integer LANGUAGE sql AS 'SELECT 0'",
        );
        // (Half of it on 32 bits, as the stack is.)
        let high = match () {
            () if cfg!(target_os = "wasi") => 40,
            () if cfg!(target_pointer_width = "32") => 200,
            () => 400,
        };
        let nested = "(".repeat(high) + "down(n - 1)" + &" + 0)".repeat(high);
        run(
            &mut s,
            &format!(
                "CREATE OR REPLACE FUNCTION down(n integer) RETURNS integer LANGUAGE sql
                     AS 'SELECT CASE WHEN n = 0 THEN 0 ELSE {nested} + 1 END'"
            ),
        );
        // (Where the system does not say how large the stack is, a body
        // this high may call itself less.)
        if !cfg!(target_os = "wasi") {
            assert_eq!(rows(&mut s, "SELECT down(2)"), ["2"]);
        }
        assert_eq!(code(&mut s, "SELECT down(1000000)"), "54001");
        assert_eq!(rows(&mut s, "SELECT down(0)"), ["0"]);
        run(
            &mut s,
            "CREATE OR REPLACE FUNCTION down(n integer) RETURNS integer LANGUAGE sql
                 AS 'SELECT CASE WHEN n = 0 THEN 0 ELSE down(n - 1) + 1 END'",
        );
        let deep = if cfg!(target_os = "wasi") { 20 } else { 150 };
        let sql = format!("SELECT down({deep})");
        assert_eq!(rows(&mut s, &sql), [deep.to_string()]);
        assert_eq!(code(&mut s, "SELECT down(1000000)"), "54001");
    };
    // (WASI has no threads: on the stack there is.)
    if cfg!(target_os = "wasi") {
        return deep();
    }
    std::thread::Builder::new()
        .stack_size(nucleus_platform::SESSION_STACK.min(nucleus_platform::RELEASE_STACK))
        .spawn(deep)
        .unwrap()
        .join()
        .unwrap();
}

/// A scan many threads would share, and one cancelled by its timeout.
#[test]
fn of_many_rows() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE big (id integer PRIMARY KEY); INSERT INTO big SELECT * FROM generate_series(1, 20000);
         CREATE FUNCTION odd(x integer) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT x % 2 = 1';
         CREATE FUNCTION slow(x integer) RETURNS bigint LANGUAGE sql AS 'SELECT count(*) + x FROM big a, big b'",
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM big WHERE odd(id)"),
        ["10000"]
    );
    run(&mut s, "SET statement_timeout = '200ms'");
    assert_eq!(code(&mut s, "SELECT slow(1)"), "57014");
}

/// `ALTER DEFAULT PRIVILEGES … ON FUNCTIONS`: what a new one starts with.
#[test]
fn new_ones_nobody_calls() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE ROLE owner; CREATE ROLE clerk; CREATE ROLE guest;
         CREATE SCHEMA app AUTHORIZATION owner; GRANT USAGE ON SCHEMA app TO clerk, guest;
         SET ROLE owner;
         CREATE FUNCTION app.before() RETURNS integer LANGUAGE sql AS 'SELECT 1';
         ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
         ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT EXECUTE ON ROUTINES TO clerk;
         CREATE FUNCTION app.after() RETURNS integer LANGUAGE sql AS 'SELECT 2';
         CREATE OR REPLACE FUNCTION app.before() RETURNS integer LANGUAGE sql AS 'SELECT 3'",
    );
    assert_eq!(rows(&mut s, "SELECT app.after()"), ["2"]);
    run(&mut s, "RESET ROLE; SET ROLE clerk");
    assert_eq!(rows(&mut s, "SELECT app.before(), app.after()"), ["3 2"]);
    run(&mut s, "RESET ROLE; SET ROLE guest");
    assert_eq!(rows(&mut s, "SELECT app.before()"), ["3"]);
    assert_eq!(code(&mut s, "SELECT app.after()"), "42501");
    run(
        &mut s,
        "RESET ROLE; SET ROLE owner; ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON FUNCTIONS TO PUBLIC;
         CREATE FUNCTION app.later() RETURNS integer LANGUAGE sql AS 'SELECT 4';
         RESET ROLE; SET ROLE guest",
    );
    assert_eq!(rows(&mut s, "SELECT app.later()"), ["4"]);
    // The role is not dropped from under them; renamed, they follow it.
    run(&mut s, "RESET ROLE");
    let e = s.execute("DROP ROLE owner").unwrap_err();
    assert_eq!(e.code, "2BP01");
    assert!(e.message.contains("function app.later()"), "{}", e.message);
    run(
        &mut s,
        "ALTER ROLE owner RENAME TO boss; SET ROLE boss; DROP FUNCTION app.later()",
    );
}

/// What a `CALL` gives, asked before it runs; its `OUT` arguments' row.
#[test]
fn a_call_described() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE t (n integer);
         CREATE PROCEDURE none(x integer) LANGUAGE sql AS 'INSERT INTO t VALUES (x)';
         CREATE PROCEDURE some(x integer, OUT total bigint, OUT last integer) LANGUAGE sql
             AS 'INSERT INTO t VALUES (x); SELECT count(*), max(n) FROM t'",
    );
    let described = |s: &mut Session, sql: &str| {
        let stmt = nucleus_sql::parser::parse_one(sql).unwrap();
        let (types, columns) = s.describe(&stmt, None).unwrap();
        let columns: Vec<String> = (columns.unwrap_or_default().iter())
            .map(|c| format!("{} {}", c.name, c.ty))
            .collect();
        (types, columns)
    };
    let int = Some(nucleus_sql::DataType::Integer);
    assert_eq!(described(&mut s, "CALL none($1)"), (vec![int], vec![]));
    let two = vec!["total bigint".to_string(), "last integer".to_string()];
    assert_eq!(
        described(&mut s, "CALL some($1, NULL, NULL)"),
        (vec![int], two)
    );
    assert_eq!(rows(&mut s, "CALL some(4, NULL, NULL)"), ["1 4"]);
    assert_eq!(
        rows(&mut s, "CALL some(x => 9, last => 1 / 0, total => 0)"),
        ["2 9"]
    );
    assert_eq!(code(&mut s, "CALL some(4)"), "42883");
}

/// A body of one expression stands in place of the call (PostgreSQL's
/// inlining): where it does and does not, and that the answers are those
/// of the call.
#[test]
fn a_body_in_place_of_its_call() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE t (id integer PRIMARY KEY, name text, n integer);
         INSERT INTO t SELECT g, 'N' || g, nullif(g % 7, 0) FROM generate_series(1, 500) g;
         CREATE FUNCTION low(x text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT lower(x)';
         CREATE FUNCTION low_too(x text) RETURNS text LANGUAGE sql AS 'SELECT lower(x)';
         CREATE FUNCTION plus(a integer, b integer) RETURNS integer LANGUAGE sql STRICT AS 'SELECT a * 0 + b';
         CREATE FUNCTION square(x double precision) RETURNS double precision LANGUAGE sql AS 'SELECT x * x';
         CREATE FUNCTION seven() RETURNS integer LANGUAGE sql AS 'SELECT 7';
         CREATE FUNCTION ping(n integer) RETURNS integer LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION pong(n integer) RETURNS integer LANGUAGE sql AS 'SELECT CASE WHEN n = 0 THEN 0 ELSE ping(n - 1) + 1 END';
         CREATE OR REPLACE FUNCTION ping(n integer) RETURNS integer LANGUAGE sql AS 'SELECT CASE WHEN n = 0 THEN 0 ELSE pong(n - 1) + 1 END';
         CREATE INDEX t_low ON t (low(name)); ANALYZE t",
    );
    let plan = |s: &mut Session, sql: &str| rows(s, &format!("EXPLAIN {sql}")).join("\n");
    // An index, however the function that says the same is declared.
    for f in ["low", "low_too"] {
        let sql = format!("SELECT id FROM t WHERE {f}(name) = 'n42'");
        let p = plan(&mut s, &sql);
        assert!(p.contains("t_low"), "{p}");
        assert_eq!(rows(&mut s, &sql), ["42"]);
    }
    let p = plan(&mut s, "SELECT n FROM t WHERE id = seven()");
    assert!(!p.contains("seven"), "{p}");
    // What an index is made of stays what it was; its declaration counts.
    let e = "CREATE OR REPLACE FUNCTION low(x text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT upper(x)'";
    assert_eq!(code(&mut s, e), "2BP01");
    run(&mut s, &e.replace("upper", "lower"));
    assert_eq!(code(&mut s, "CREATE INDEX ON t (low_too(name))"), "42P17");
    // NULLs of a STRICT one, whichever argument.
    let sql = "SELECT count(plus(id, n)), count(plus(n, id)), sum(plus(id, n)) FROM t";
    let want = rows(&mut s, "SELECT count(n), count(n), sum(n) FROM t");
    assert_eq!(rows(&mut s, sql), want);
    // An argument with an effect is evaluated once.
    let sql = "SELECT count(*) FROM (SELECT square(random()) AS q FROM t) x WHERE q < 0 OR q > 1";
    assert_eq!(rows(&mut s, sql), ["0"]);
    run(&mut s, "CREATE SEQUENCE q");
    assert_eq!(rows(&mut s, "SELECT square(nextval('q'))"), ["1"]);
    assert_eq!(rows(&mut s, "SELECT square(nextval('q'))"), ["4"]);
    // Through each other: calls, to the end.
    assert_eq!(rows(&mut s, "SELECT ping(9), pong(10)"), ["9 10"]);
    // (Plans kept for one role are not another's, nor outlive a REVOKE.)
    for _ in 0..3 {
        assert_eq!(rows(&mut s, "SELECT low('A')"), ["a"]);
    }
    // The rights are looked at where the body stands.
    run(
        &mut s,
        "CREATE ROLE guest; REVOKE EXECUTE ON FUNCTION low(text) FROM PUBLIC;
         CREATE FUNCTION via(x text) RETURNS text LANGUAGE sql AS 'SELECT low(x)'; SET ROLE guest",
    );
    assert_eq!(code(&mut s, "SELECT low('A')"), "42501");
    assert_eq!(code(&mut s, "SELECT via('A')"), "42501");
    run(
        &mut s,
        "RESET ROLE; GRANT EXECUTE ON FUNCTION low(text) TO guest; SET ROLE guest",
    );
    for _ in 0..3 {
        assert_eq!(rows(&mut s, "SELECT low('A'), via('B')"), ["a b"]);
    }
    run(
        &mut s,
        "RESET ROLE; REVOKE EXECUTE ON FUNCTION low(text) FROM guest; SET ROLE guest",
    );
    assert_eq!(code(&mut s, "SELECT low('A'), via('B')"), "42501");
}

/// A column is named after the function, its schema left out.
#[test]
fn the_columns_name() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE SCHEMA app; SET search_path = app;
         CREATE FUNCTION one() RETURNS integer LANGUAGE sql AS 'SELECT 1';
         CREATE VIEW v AS SELECT one()",
    );
    for sql in [
        "SELECT one()",
        "SELECT app.one()",
        "SELECT * FROM one()",
        "SELECT * FROM v",
    ] {
        match s.execute(sql).unwrap().remove(0) {
            Output::Rows { columns, .. } => assert_eq!(columns[0].name, "one", "{sql}"),
            _ => panic!("{sql}"),
        }
    }
}
