// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Domains (PLAN.md §M30 A6): a condition changed while others write,
//! rights, loads, and the definitions a dump replays and a diff changes.
//! What a domain means is `slt/118_domains.slt`'s.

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
fn a_condition_added_meets_the_writes_beside_it() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE DOMAIN pos AS int");
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, n pos)");
    // Written under the old conditions, committed after the new one: one
    // of the two fails.
    run(&mut b, "BEGIN");
    run(&mut b, "INSERT INTO t VALUES (1, -1)");
    run(
        &mut a,
        "ALTER DOMAIN pos ADD CONSTRAINT p CHECK (VALUE > 0)",
    );
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    // The other way round.
    run(&mut a, "ALTER DOMAIN pos DROP CONSTRAINT p");
    run(&mut a, "BEGIN");
    run(
        &mut a,
        "ALTER DOMAIN pos ADD CONSTRAINT p CHECK (VALUE > 0)",
    );
    run(&mut b, "INSERT INTO t VALUES (1, -1)");
    assert_eq!(code(&mut a, "COMMIT"), "40001");
    assert_eq!(rows(&mut b, "SELECT * FROM t"), ["1 -1"]);
}

#[test]
fn a_statement_kept_obeys_the_domain_as_it_is_now() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE DOMAIN pos AS int CHECK (VALUE > 0)");
    run(&mut a, "CREATE TABLE t (n pos)");
    for _ in 0..3 {
        run(&mut b, "INSERT INTO t VALUES (5)");
        assert_eq!(rows(&mut b, "SELECT 5::pos"), ["5"]);
    }
    run(&mut a, "ALTER DOMAIN pos ADD CHECK (VALUE <> 5) NOT VALID");
    assert_eq!(code(&mut b, "INSERT INTO t VALUES (5)"), "23514");
    assert_eq!(code(&mut b, "SELECT 5::pos"), "23514");
}

#[test]
fn a_type_dropped_and_a_table_made_of_it_at_once() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    run(&mut a, "CREATE DOMAIN d AS int");
    run(&mut a, "CREATE TYPE mood AS ENUM ('ok')");
    for ty in ["d", "mood", "mood[]"] {
        let name = ty.trim_end_matches("[]");
        run(&mut a, "BEGIN");
        run(&mut a, &format!("CREATE TABLE t (v {ty})"));
        run(&mut b, "BEGIN");
        run(&mut b, &format!("DROP TYPE {name}"));
        run(&mut a, "COMMIT");
        assert_eq!(code(&mut b, "COMMIT"), "40001", "{ty}");
        run(&mut a, "DROP TABLE t");
        run(&mut b, "BEGIN");
        run(&mut b, &format!("DROP TYPE {name}"));
        run(&mut a, "BEGIN");
        run(&mut a, &format!("CREATE TABLE t (v {ty})"));
        run(&mut b, "COMMIT");
        assert_eq!(code(&mut a, "COMMIT"), "40001", "{ty}");
        run(&mut a, "CREATE DOMAIN IF_GONE AS int");
        run(&mut a, "DROP DOMAIN if_gone");
        run(
            &mut a,
            match name {
                "d" => "CREATE DOMAIN d AS int",
                _ => "CREATE TYPE mood AS ENUM ('ok')",
            },
        );
    }
}

#[test]
fn a_domain_is_its_owners() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE ROLE bob LOGIN");
    run(&mut s, "CREATE ROLE ann LOGIN");
    run(&mut s, "GRANT CREATE ON SCHEMA public TO bob, ann");
    run(&mut s, "SET ROLE bob");
    run(&mut s, "CREATE DOMAIN d AS int CHECK (VALUE > 0)");
    run(&mut s, "SET ROLE ann");
    for sql in [
        "ALTER DOMAIN d DROP NOT NULL",
        "ALTER DOMAIN d RENAME TO e",
        "DROP DOMAIN d",
        "COMMENT ON DOMAIN d IS 'x'",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(&mut s, "SELECT 1::d");
    run(&mut s, "RESET ROLE");
    run(&mut s, "REVOKE USAGE ON TYPE d FROM PUBLIC");
    run(&mut s, "SET ROLE ann");
    assert_eq!(code(&mut s, "CREATE TABLE t (v d)"), "42501");
    assert_eq!(code(&mut s, "CREATE DOMAIN e AS d"), "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(code(&mut s, "DROP ROLE bob"), "2BP01");
    run(&mut s, "ALTER ROLE bob RENAME TO rob");
    assert_eq!(
        rows(&mut s, "SELECT name, owner FROM nc_catalog.domains"),
        ["d rob"]
    );
    run(&mut s, "ALTER DOMAIN d OWNER TO ann");
    run(&mut s, "REVOKE CREATE ON SCHEMA public FROM rob");
    run(&mut s, "DROP ROLE rob");
    run(&mut s, "SET ROLE ann");
    run(&mut s, "CREATE TABLE t (v d)");
    run(&mut s, "RESET ROLE");
    // A schema's too.
    run(&mut s, "CREATE ROLE bob LOGIN");
    run(&mut s, "CREATE SCHEMA x AUTHORIZATION bob");
    run(&mut s, "GRANT USAGE ON SCHEMA x TO PUBLIC");
    run(&mut s, "ALTER SCHEMA x OWNER TO ann");
    run(&mut s, "DROP ROLE bob");
    run(&mut s, "SET ROLE ann");
    run(&mut s, "CREATE TABLE x.t (id int)");
}

#[test]
fn a_load_holds_a_domain() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE DOMAIN pos AS int DEFAULT 9 CHECK (VALUE > 0)",
    );
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, n pos)");
    let mut load = |sql: &str, data: &str| {
        s.run_copy(
            &nucleus_sql::parse(sql).unwrap()[0],
            &[],
            &mut data.as_bytes(),
        )
        .map(|_| ())
        .map_err(|e| e.code.to_string())
    };
    assert_eq!(load("COPY t FROM STDIN", "1\t5\n2\t6\n"), Ok(()));
    assert_eq!(load("COPY t (id) FROM STDIN", "3\n"), Ok(()));
    assert_eq!(
        load("COPY t FROM STDIN", "4\t0\n"),
        Err("23514".to_string())
    );
    assert_eq!(rows(&mut s, "SELECT * FROM t"), ["1 5", "2 6", "3 9"]);
}

fn diffed(from: &[&str], to: &[&str]) -> Vec<String> {
    let make = |sql: &[&str]| {
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        for q in sql {
            run(&mut s, q);
        }
        kv
    };
    let (a, b) = (make(from), make(to));
    let d = nucleus_sql::schema_diff::between(&*a, &*b).unwrap();
    let mut s = Session::new(Arc::clone(&a));
    for q in &d.statements {
        run(&mut s, q);
    }
    assert!(
        nucleus_sql::schema_diff::between(&*a, &*b)
            .unwrap()
            .statements
            .is_empty()
    );
    d.statements
}

#[test]
fn a_changed_domain_is_altered() {
    let table = "CREATE TABLE t (v d)";
    assert_eq!(
        diffed(
            &[
                "CREATE DOMAIN d AS int CONSTRAINT a CHECK (VALUE > 0)",
                table
            ],
            &[
                "CREATE DOMAIN d AS int DEFAULT 3 NOT NULL CONSTRAINT b CHECK (VALUE > 1)",
                table
            ],
        ),
        [
            "ALTER DOMAIN d SET DEFAULT 3",
            "ALTER DOMAIN d SET NOT NULL",
            "ALTER DOMAIN d DROP CONSTRAINT a",
            "ALTER DOMAIN d ADD CONSTRAINT b CHECK (VALUE > 1)",
        ]
    );
    let not_valid = "ALTER DOMAIN d ADD CONSTRAINT a CHECK (VALUE > 0) NOT VALID";
    assert_eq!(
        diffed(
            &["CREATE DOMAIN d AS int", table, not_valid],
            &[
                "CREATE DOMAIN d AS int CONSTRAINT a CHECK (VALUE > 0)",
                table
            ],
        ),
        ["ALTER DOMAIN d VALIDATE CONSTRAINT a"]
    );
    // Of a domain in the place of its base type.
    diffed(
        &["CREATE TABLE t (v int)"],
        &["CREATE DOMAIN d AS int CHECK (VALUE > 0)", table],
    );
    diffed(
        &["CREATE DOMAIN d AS int", table],
        &["CREATE TABLE t (v int)"],
    );
}

#[test]
fn a_column_of_a_domain_shows_both() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE SCHEMA shop");
    run(&mut s, "CREATE DOMAIN shop.price AS numeric(8, 2)");
    run(&mut s, "CREATE TABLE t (id int, p shop.price)");
    assert_eq!(
        rows(
            &mut s,
            "SELECT type, domain FROM nc_catalog.columns WHERE domain <> ''"
        ),
        ["numeric(8,2) shop.price"]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT definition FROM nc_catalog.definitions WHERE kind IN ('domain', 'table')"
        ),
        [
            "CREATE DOMAIN shop.price AS numeric(8,2)",
            "CREATE TABLE t (id integer, p shop.price)"
        ]
    );
    assert_eq!(code(&mut s, "DROP SCHEMA shop"), "2BP01");
    run(&mut s, "DROP SCHEMA shop CASCADE");
    assert_eq!(rows(&mut s, "SELECT name FROM nc_catalog.columns"), ["id"]);
}
