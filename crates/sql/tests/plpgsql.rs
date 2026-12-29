// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PL/pgSQL (PLAN.md §M30 A8 F4): what it says beside its result, where an
//! error came about, what ending a transaction within a statement keeps
//! and lets go of, and what stops it.  What it answers is
//! `slt/127_plpgsql.slt`'s.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::in_memory()).unwrap())
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn error(s: &mut Session, sql: &str) -> nucleus_sql::Error {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e,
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

fn said(s: &mut Session) -> Vec<String> {
    s.take_notices()
        .into_iter()
        .map(|n| format!("{} {} {}", n.level.name(), n.says.code, n.says.message))
        .collect()
}

#[test]
fn notices() {
    let mut s = Session::new(db());
    let all =
        "DO $$ BEGIN RAISE DEBUG 'd'; RAISE LOG 'l'; RAISE INFO 'i'; RAISE NOTICE 'n % %%', 1;
               RAISE WARNING 'w' USING ERRCODE = '01P01'; END $$";
    run(&mut s, all);
    assert_eq!(
        said(&mut s),
        ["INFO 00000 i", "NOTICE 00000 n 1 %", "WARNING 01P01 w"]
    );
    assert!(s.take_notices().is_empty(), "taken once");
    run(&mut s, "SET client_min_messages = error");
    run(&mut s, all);
    assert_eq!(said(&mut s), ["INFO 00000 i"]);
    run(&mut s, "SET client_min_messages = debug1");
    run(&mut s, all);
    assert_eq!(said(&mut s).len(), 5);
    assert_eq!(
        error(&mut s, "SET client_min_messages = loud").code,
        "22023"
    );
    run(&mut s, "RESET client_min_messages");
    // Not one of another statement's, and an error's too.
    run(&mut s, all);
    run(&mut s, "SELECT 1");
    assert!(s.take_notices().is_empty());
    error(
        &mut s,
        "DO $$ BEGIN RAISE NOTICE 'before'; PERFORM 1 / 0; END $$",
    );
    assert_eq!(said(&mut s), ["NOTICE 00000 before"]);
    // A query found to write runs again: said once.
    run(
        &mut s,
        "CREATE TABLE t (x integer);
         CREATE FUNCTION w() RETURNS integer LANGUAGE plpgsql AS
         $$ BEGIN RAISE NOTICE 'once'; INSERT INTO t VALUES (1); RETURN 1; END $$",
    );
    run(&mut s, "SELECT w()");
    assert_eq!(said(&mut s), ["NOTICE 00000 once"]);
    // As many as are of use are kept.
    run(
        &mut s,
        "DO $$ BEGIN FOR i IN 1..20000 LOOP RAISE NOTICE '%', i; END LOOP; END $$",
    );
    let all = said(&mut s);
    assert_eq!(all.len(), 10_001);
    assert!(
        all[10_000].contains("10000 more notices"),
        "{}",
        all[10_000]
    );
}

#[test]
fn where_an_error_came_about() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE FUNCTION inner_f(d integer) RETURNS integer LANGUAGE plpgsql AS $$
         BEGIN
           RETURN 1 / d;
         END $$;
         CREATE PROCEDURE outer_p() LANGUAGE plpgsql AS $$
         DECLARE x integer;
         BEGIN
           NULL;
           SELECT inner_f(0) INTO x;
         END $$",
    );
    let e = error(&mut s, "CALL outer_p()");
    assert_eq!(e.code, "22012");
    assert_eq!(
        e.context().unwrap().lines().collect::<Vec<_>>(),
        [
            "PL/pgSQL expression \"1 / d\"",
            "PL/pgSQL function inner_f(integer) line 3 at RETURN",
            "SQL statement \"SELECT inner_f(0)\"",
            "PL/pgSQL function outer_p() line 5 at SQL statement",
        ]
    );
    // Through a function in SQL, and as variables are made.
    run(
        &mut s,
        "CREATE FUNCTION middle_f() RETURNS integer LANGUAGE sql AS $$ SELECT 1; SELECT inner_f(0) $$;
         CREATE FUNCTION outer_f() RETURNS integer LANGUAGE plpgsql AS $$
         DECLARE x integer := middle_f();
         BEGIN
           RETURN x;
         END $$",
    );
    let e = error(&mut s, "SELECT outer_f()");
    assert_eq!(
        e.context().unwrap().lines().collect::<Vec<_>>(),
        [
            "PL/pgSQL expression \"1 / d\"",
            "PL/pgSQL function inner_f(integer) line 3 at RETURN",
            "SQL function \"middle_f\" statement 2",
            "PL/pgSQL expression \"middle_f()\"",
            "PL/pgSQL function outer_f() line 2 during statement block local variable initialization",
        ]
    );
    // (The stack is empty again after an error.)
    assert_eq!(
        rows(
            &mut s,
            "CREATE FUNCTION here() RETURNS text LANGUAGE plpgsql AS $$
             DECLARE s text; BEGIN GET DIAGNOSTICS s = PG_CONTEXT; RETURN s; END $$;
             SELECT here()"
        ),
        ["PL/pgSQL function here() line 2 at GET DIAGNOSTICS"]
    );
    run(
        &mut s,
        "CREATE TABLE p (id integer PRIMARY KEY, n integer CONSTRAINT small CHECK (n < 5) NOT NULL)",
    );
    run(&mut s, "INSERT INTO p VALUES (1, 1)");
    let of = |e: nucleus_sql::Error| {
        let m = *e.more.unwrap();
        (m.table.unwrap(), m.column.or(m.constraint).unwrap())
    };
    let named = |t: &str, c: &str| (t.to_string(), c.to_string());
    assert_eq!(
        of(error(&mut s, "INSERT INTO p VALUES (1, 1)")),
        named("p", "p_pkey")
    );
    assert_eq!(
        of(error(&mut s, "INSERT INTO p VALUES (2, 9)")),
        named("p", "small")
    );
    assert_eq!(
        of(error(&mut s, "INSERT INTO p VALUES (2, NULL)")),
        named("p", "n")
    );
}

/// On the stack a release build gives a session.
#[test]
fn stopped() {
    // (WASI has no threads: on the stack there is.)
    if cfg!(target_os = "wasi") {
        return stops();
    }
    std::thread::Builder::new()
        .stack_size(nucleus_platform::SESSION_STACK.min(nucleus_platform::RELEASE_STACK))
        .spawn(stops)
        .unwrap()
        .join()
        .unwrap();
}

fn stops() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE FUNCTION down(n integer) RETURNS integer LANGUAGE plpgsql AS
         $$ BEGIN RETURN down(n + 1); END $$;
         CREATE PROCEDURE down_too() LANGUAGE plpgsql AS $$ BEGIN CALL down_too(); END $$",
    );
    assert_eq!(error(&mut s, "SELECT down(1)").code, "54001");
    assert_eq!(error(&mut s, "CALL down_too()").code, "54001");
    // Blocks in blocks, and an error handled at the bottom.
    let deep = "BEGIN ".repeat(80) + "PERFORM down(1); " + &"END; ".repeat(80);
    assert_eq!(
        error(&mut s, &format!("DO $$ BEGIN {deep} END $$")).code,
        "54001"
    );
    run(
        &mut s,
        "DO $$ BEGIN PERFORM down(1); EXCEPTION WHEN statement_too_complex THEN NULL; END $$",
    );
    // A timeout is nobody's to handle.
    run(&mut s, "SET statement_timeout = '200ms'");
    for body in [
        "LOOP NULL; END LOOP;",
        "LOOP BEGIN LOOP NULL; END LOOP; EXCEPTION WHEN OTHERS THEN NULL; END; END LOOP;",
        "FOR i IN 1..2000000000 LOOP END LOOP;",
        "LOOP BEGIN LOOP END LOOP; EXCEPTION WHEN query_canceled THEN NULL; END; END LOOP;",
    ] {
        let e = error(&mut s, &format!("DO $$ BEGIN {body} END $$"));
        assert_eq!(e.code, "57014", "{body}");
    }
}

#[test]
fn a_procedure_ends_its_transaction() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(
        &mut s,
        "CREATE TABLE p (id integer PRIMARY KEY);
         CREATE TABLE c (id integer PRIMARY KEY,
             of integer REFERENCES p (id) DEFERRABLE INITIALLY DEFERRED);
         CREATE PROCEDURE orphan(fixed boolean) LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO c VALUES (1, 7);
           IF fixed THEN INSERT INTO p VALUES (7); END IF;
           COMMIT;
           INSERT INTO c VALUES (2, 7);
         END $$",
    );
    // What waited for the commit is checked there.
    assert_eq!(error(&mut s, "CALL orphan(false)").code, "23503");
    assert!(rows(&mut s, "SELECT id FROM c").is_empty());
    run(&mut s, "CALL orphan(true)");
    assert_eq!(rows(&mut s, "SELECT id FROM c ORDER BY id"), ["1", "2"]);
    // In a block it does not end what it did not begin.
    run(&mut s, "BEGIN");
    assert_eq!(error(&mut s, "DO $$ BEGIN COMMIT; END $$").code, "2D000");
    run(&mut s, "ROLLBACK");
    // Claims and locks go with the transaction; time goes on.
    let mut other = Session::new(Arc::clone(&kv));
    run(
        &mut s,
        "CREATE TABLE seen (t timestamptz, free boolean);
         CREATE PROCEDURE holds() LANGUAGE plpgsql AS $$
         DECLARE a timestamptz := now();
         BEGIN
           PERFORM nc_advisory_xact_lock(5);
           PERFORM 1 FROM p FOR UPDATE;
           COMMIT;
           INSERT INTO seen VALUES (now(), now() >= a);
         END $$",
    );
    run(&mut s, "CALL holds()");
    assert_eq!(rows(&mut s, "SELECT free FROM seen"), ["t"]);
    assert_eq!(rows(&mut other, "SELECT nc_try_advisory_lock(5)"), ["t"]);
    run(
        &mut other,
        "BEGIN; SELECT * FROM p FOR UPDATE NOWAIT; COMMIT",
    );
    // Its last commit is the session's, though it failed after.
    let before = s.last_commit();
    error(
        &mut s,
        "DO $$ BEGIN INSERT INTO p VALUES (8); COMMIT; PERFORM 1 / 0; END $$",
    );
    assert!(s.last_commit() > before);
    assert_eq!(rows(&mut other, "SELECT id FROM p ORDER BY id"), ["7", "8"]);
    // Rows it goes through stay as they were read.
    run(
        &mut s,
        "DO $$ DECLARE r record; BEGIN
           FOR r IN SELECT id FROM p LOOP DELETE FROM c WHERE of = r.id; COMMIT; END LOOP;
         END $$",
    );
    assert!(rows(&mut s, "SELECT id FROM c").is_empty());
}

#[test]
fn a_changed_catalog_is_seen() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "DO $$
         DECLARE r record; n integer := 0;
         BEGIN
           FOR i IN 1..3 LOOP
             EXECUTE format('CREATE TABLE made (c%s integer DEFAULT %s, %I text)', i, i, 'x' || i);
             INSERT INTO made DEFAULT VALUES;
             SELECT * INTO r FROM made;
             n := n + (to_jsonb(r) ->> ('c' || i))::integer;
             ALTER TABLE made ADD COLUMN more integer DEFAULT 10;
             SELECT * INTO r FROM made;
             n := n + r.more;
             DROP TABLE made;
           END LOOP;
           CREATE TABLE sum (n integer);
           INSERT INTO sum VALUES (n);
         END $$",
    );
    assert_eq!(rows(&mut s, "SELECT n FROM sum"), ["36"]);
    // A routine kept is read anew once what it names is another.
    run(
        &mut s,
        "CREATE TABLE t (a integer); INSERT INTO t VALUES (1);
         CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS
         $$ DECLARE r t%ROWTYPE; BEGIN SELECT * INTO r FROM t; RETURN r::text; END $$",
    );
    assert_eq!(rows(&mut s, "SELECT f()"), ["(1)"]);
    run(&mut s, "ALTER TABLE t ADD COLUMN b text DEFAULT 'x'");
    assert_eq!(rows(&mut s, "SELECT f()"), ["(1,x)"]);
}

/// What is planned once is planned for the types it has.
#[test]
fn a_record_of_another_type() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE n (x integer PRIMARY KEY); INSERT INTO n VALUES (1), (2);
         CREATE TABLE got (what text);
         CREATE FUNCTION twice() RETURNS void LANGUAGE plpgsql AS $$
         DECLARE r record; c bigint;
         BEGIN
           FOR i IN 1..8 LOOP
             IF i % 2 = 0 THEN SELECT 2 AS v INTO r; ELSE SELECT '1' || i AS v INTO r; END IF;
             INSERT INTO got SELECT r.v || '/' FROM n WHERE x = 1;
             SELECT count(*) INTO c FROM n WHERE x::text = r.v::text;
             INSERT INTO got VALUES (c);
           END LOOP;
         END $$",
    );
    for sql in ["SELECT twice()", "SELECT twice()"] {
        run(&mut s, "DELETE FROM got");
        run(&mut s, sql);
        assert_eq!(
            rows(
                &mut s,
                "SELECT what, count(*) FROM got GROUP BY what ORDER BY what"
            ),
            ["0 4", "1 4", "11/ 1", "13/ 1", "15/ 1", "17/ 1", "2/ 4"]
        );
    }
}

#[test]
fn whose_rights() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE ROLE owner; CREATE ROLE clerk; GRANT CREATE ON SCHEMA public TO owner;
         SET ROLE owner;
         CREATE TABLE pay (sum integer); INSERT INTO pay VALUES (5);
         CREATE FUNCTION mine() RETURNS integer LANGUAGE plpgsql AS
         $$ BEGIN RETURN (SELECT sum FROM pay); END $$;
         CREATE FUNCTION lent() RETURNS integer LANGUAGE plpgsql SECURITY DEFINER AS
         $$ BEGIN EXECUTE 'UPDATE pay SET sum = sum + 1'; RETURN (SELECT sum FROM pay); END $$;
         SET ROLE clerk",
    );
    assert_eq!(error(&mut s, "SELECT mine()").code, "42501");
    assert_eq!(rows(&mut s, "SELECT lent()"), ["6"]);
    // A block's error leaves the rights as they were.
    assert_eq!(
        error(
            &mut s,
            "DO $$ BEGIN PERFORM lent(); BEGIN PERFORM mine(); EXCEPTION WHEN insufficient_privilege
             THEN NULL; END; PERFORM sum FROM pay; END $$"
        )
        .code,
        "42501"
    );
}
