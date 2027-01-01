// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Statements that run in transactions of their own ask the same rights as
//! those in one, run as who asks them, and are seen by the event triggers
//! and the audit log (GHSA-32v3-m4qv-h6hg).

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session};

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(11)),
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
        Ok(_) => "done".into(),
        Err(e) => e.code.into(),
    }
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.render()).collect::<Vec<_>>().join("|"))
            .collect(),
        o => panic!("{o:?}"),
    }
}

/// Another's tables, and a role that may make its own.
const START: &str = "CREATE ROLE reader LOGIN; \
    GRANT CREATE ON SCHEMA public TO reader; \
    CREATE TABLE hidden (id int PRIMARY KEY, a text, n int); \
    INSERT INTO hidden VALUES (1, 'top', 1), (2, 'top', 2); \
    CREATE TABLE log (at timestamptz NOT NULL, v int) PARTITION BY RANGE (at) EVERY (INTERVAL '1 day'); \
    INSERT INTO log VALUES ('2001-01-01 00:00:00+00', 1)";

/// Every statement about a table that runs in transactions of its own.
const APART: &[&str] = &[
    "ALTER TABLE hidden SET (sync_conflict = 'last_writer_wins')",
    "ALTER TABLE hidden SET (engine = 'lsm')",
    "ALTER TABLE hidden SET STORAGE COLUMN",
    "ALTER TABLE hidden ALTER COLUMN n TYPE bigint CONCURRENTLY",
    "CREATE INDEX CONCURRENTLY i ON hidden (a)",
    "CREATE UNIQUE INDEX CONCURRENTLY u ON hidden (a)",
    "ALTER TABLE log SET STORAGE POLICY (COLUMN AFTER INTERVAL '30 days')",
    "ALTER TABLE log SET RETENTION (INTERVAL '30 days')",
    "ALTER TABLE log DROP RETENTION",
    "VACUUM hidden",
    "VACUUM ANALYZE hidden",
];

/// What only an administrator may ask.
const ADMINS: &[&str] = &[
    "CREATE BRANCH dev",
    "DROP BRANCH dev",
    "ROTATE KEY tokens",
    "CHECKPOINT",
    "BACKUP TO '/b'",
];

#[test]
fn a_role_without_rights_changes_no_table_of_anothers() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    run(&mut s, START);
    let defined = "SELECT definition FROM nc_catalog.definitions";
    let before = texts(&mut s, defined);
    for grants in [
        "",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON hidden, log TO reader",
    ] {
        if !grants.is_empty() {
            run(&mut s, grants);
        }
        // By `SET ROLE`, and logged in.
        let mut own = Session::new(kv.clone());
        own.login("reader").unwrap();
        run(&mut s, "SET ROLE reader");
        for s in [&mut s, &mut own] {
            for sql in APART.iter().chain(ADMINS) {
                let got = code(s, sql);
                assert!(got == "42501", "{sql}: {got}");
            }
        }
        run(&mut s, "RESET ROLE");
    }
    run(&mut s, "REVOKE ALL ON hidden, log FROM reader");
    assert_eq!(texts(&mut s, defined), before);
    assert_eq!(texts(&mut s, "SELECT count(*) FROM log"), ["1"]);
    // Refused, each is in the audit log, by who asked it.
    let refused = texts(
        &mut s,
        "SELECT detail FROM nc_catalog.audit WHERE kind = 'ddl' AND NOT ok \
         AND user_name = 'reader' AND code = '42501'",
    );
    for sql in &APART[..8] {
        assert!(
            refused.iter().any(|d| d.starts_with(&sql[..24])),
            "{sql}: {refused:?}"
        );
    }
    // The owner's all go through.
    run(
        &mut s,
        "ALTER TABLE hidden OWNER TO reader; ALTER TABLE log OWNER TO reader",
    );
    run(&mut s, "UPDATE hidden SET a = id::text");
    run(&mut s, "SET ROLE reader");
    for sql in APART {
        // (A table's engine, storage and type are each changed from rows.)
        if !sql.contains("lsm") && !sql.contains("bigint") {
            run(&mut s, sql);
        }
    }
    assert_eq!(texts(&mut s, "SELECT count(*) FROM log"), ["0"]);
}

/// A function that tells who it runs as, and what it may read.
const PEEK: &str = "CREATE FUNCTION peek(a text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$ \
      DECLARE r text; BEGIN SELECT max(h.a) INTO r FROM hidden h; RETURN r; END $$; \
    CREATE FUNCTION mine() RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$ \
      BEGIN RETURN current_user; END $$; \
    CREATE FUNCTION span() RETURNS interval LANGUAGE plpgsql AS $$ \
      BEGIN PERFORM * FROM hidden; RETURN INTERVAL '30 days'; END $$; \
    CREATE FUNCTION moment() RETURNS timestamptz LANGUAGE plpgsql AS $$ \
      BEGIN PERFORM * FROM hidden; RETURN now(); END $$; \
    CREATE TABLE own (id int PRIMARY KEY, a text); \
    INSERT INTO own VALUES (1, 'x'); \
    CREATE TABLE days (at timestamptz NOT NULL, v int) PARTITION BY RANGE (at) EVERY (INTERVAL '1 day')";

#[test]
fn a_roles_own_function_never_runs_with_the_systems_rights() {
    let mut s = Session::new(db());
    run(&mut s, START);
    run(&mut s, "SET ROLE reader");
    run(&mut s, PEEK);
    for sql in [
        "ALTER TABLE own ALTER COLUMN a TYPE varchar USING peek(a) CONCURRENTLY",
        "ALTER TABLE days SET RETENTION (span())",
        "PREPARE p AS SELECT * FROM own AS OF TIMESTAMP moment()",
        "SELECT * FROM own AS OF TIMESTAMP moment()",
    ] {
        assert_eq!(code(&mut s, sql), "42501", "{sql}");
    }
    run(
        &mut s,
        "ALTER TABLE own ALTER COLUMN a TYPE varchar USING mine() CONCURRENTLY",
    );
    assert_eq!(texts(&mut s, "SELECT a FROM own"), ["reader"]);
}

#[test]
fn event_triggers_run_around_them() {
    let mut s = Session::new(db());
    run(&mut s, START);
    run(
        &mut s,
        "CREATE TABLE seen (n serial, e text, tag text, what text); \
         CREATE FUNCTION note() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN \
           IF tg_event = 'ddl_command_end' THEN \
             INSERT INTO seen (e, tag, what) SELECT tg_event, tg_tag, object_identity FROM nc_ddl_commands(); \
           ELSE INSERT INTO seen (e, tag) VALUES (tg_event, tg_tag); END IF; END $$; \
         CREATE EVENT TRIGGER a ON ddl_command_start EXECUTE FUNCTION note(); \
         CREATE EVENT TRIGGER b ON ddl_command_end EXECUTE FUNCTION note()",
    );
    run(&mut s, "DELETE FROM seen");
    run(&mut s, "CREATE INDEX CONCURRENTLY i ON hidden (a)");
    assert_eq!(
        texts(&mut s, "SELECT e, tag, what FROM seen ORDER BY n"),
        [
            "ddl_command_start|CREATE INDEX|NULL",
            "ddl_command_end|CREATE INDEX|public.i"
        ]
    );
    run(&mut s, "DELETE FROM seen");
    run(
        &mut s,
        "ALTER TABLE hidden SET (sync_conflict = 'last_writer_wins')",
    );
    let seen = texts(&mut s, "SELECT e FROM seen ORDER BY n");
    assert_eq!(seen[0], "ddl_command_start", "{seen:?}");
    // One that refuses, refuses these.
    run(
        &mut s,
        "DROP EVENT TRIGGER a; DROP EVENT TRIGGER b; \
         CREATE FUNCTION no() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
           BEGIN RAISE EXCEPTION 'not now'; END $$; \
         CREATE EVENT TRIGGER keep ON ddl_command_start EXECUTE FUNCTION no()",
    );
    for sql in &APART[..9] {
        assert_eq!(code(&mut s, sql), "P0001", "{sql}");
    }
    run(&mut s, "DROP EVENT TRIGGER keep");
    run(&mut s, "CREATE INDEX CONCURRENTLY j ON hidden (n)");
    // Both in the audit log: the one that ran, the one refused.
    let log = texts(
        &mut s,
        "SELECT ok, detail FROM nc_catalog.audit WHERE detail LIKE 'CREATE INDEX CONC%' ORDER BY seq",
    );
    assert_eq!(log.len(), 3, "{log:?}");
}

/// A type's change cut short is finished by the server itself: its
/// function runs with the table owner's rights, not the system's.
#[test]
fn what_the_server_finishes_runs_as_the_owner() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    run(&mut s, START);
    run(&mut s, "SET ROLE reader");
    run(
        &mut s,
        "CREATE TABLE own (id int PRIMARY KEY, a text); \
         INSERT INTO own VALUES (1, 'x'); \
         CREATE TABLE stop (id int PRIMARY KEY); \
         INSERT INTO stop VALUES (1); \
         CREATE FUNCTION mine() RETURNS text LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN \
           IF EXISTS (SELECT 1 FROM stop) THEN RAISE EXCEPTION 'later' USING ERRCODE = '57014'; END IF; \
           RETURN current_user; END $$",
    );
    let change = "ALTER TABLE own ALTER COLUMN a TYPE varchar USING mine() CONCURRENTLY";
    assert_eq!(code(&mut s, change), "57014");
    assert_eq!(code(&mut s, "ALTER TABLE own ADD COLUMN b int"), "55006");
    run(&mut s, "DELETE FROM stop");
    let done = nucleus_sql::retype::resume_all(&kv, s.registry()).unwrap();
    assert_eq!(done, ["own"]);
    assert_eq!(texts(&mut s, "SELECT a FROM own"), ["reader"]);
}
