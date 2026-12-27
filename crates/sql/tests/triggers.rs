// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Triggers (PLAN.md §M30 A8 F3): what bounds them, who may make one and
//! whose rights it has, what `COPY`, a commit and a dump do with them, and
//! event triggers.  What they answer is `slt/128`–`130`'s.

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

/// A trigger that calls itself without end stops where the stack does, and
/// nothing of it stays; so does one past the statement's time.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn bounded() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE t (id bigint);
         CREATE FUNCTION again() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN INSERT INTO t VALUES (NEW.id + 1); RETURN NULL; END $$;
         CREATE TRIGGER again AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION again()",
    );
    let e = error(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(e.code, "54001", "{e:?}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), ["0"]);
    run(
        &mut s,
        "CREATE OR REPLACE FUNCTION again() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN LOOP NULL; END LOOP; END $$;
         SET statement_timeout = '100ms'",
    );
    assert_eq!(error(&mut s, "INSERT INTO t VALUES (1)").code, "57014");
    run(&mut s, "RESET statement_timeout");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), ["0"]);
    // How deep they run in one another.
    run(
        &mut s,
        "CREATE TABLE deep (n bigint);
         CREATE OR REPLACE FUNCTION again() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO deep VALUES (nc_trigger_depth());
           IF NEW.id < 3 THEN INSERT INTO t VALUES (NEW.id + 1); END IF; RETURN NULL; END $$;
         INSERT INTO t VALUES (1)",
    );
    assert_eq!(
        rows(&mut s, "SELECT n FROM deep ORDER BY n"),
        ["1", "2", "3"]
    );
    assert_eq!(rows(&mut s, "SELECT nc_trigger_depth()"), ["0"]);
}

/// Whoever writes the table runs its triggers, with their own rights but
/// for `SECURITY DEFINER`; making one takes the table's `TRIGGER`.
#[test]
fn rights() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE ROLE ann LOGIN; CREATE ROLE bob LOGIN;
         CREATE TABLE t (id int); CREATE TABLE lg (who text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN INSERT INTO lg VALUES (current_user); RETURN NEW; END $$;
         GRANT INSERT ON t TO ann, bob;
         GRANT CREATE ON SCHEMA public TO ann",
    );
    run(&mut s, "SET ROLE ann");
    let make = "CREATE TRIGGER a BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION note()";
    assert_eq!(error(&mut s, make).code, "42501");
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT TRIGGER ON t TO ann");
    run(&mut s, "SET ROLE ann");
    run(&mut s, make);
    // (Dropping it, switching it off is the table's owner's.)
    assert_eq!(error(&mut s, "DROP TRIGGER a ON t").code, "42501");
    assert_eq!(
        error(&mut s, "ALTER TABLE t DISABLE TRIGGER a").code,
        "42501"
    );
    run(&mut s, "RESET ROLE");
    run(&mut s, "SET ROLE bob");
    // Bob may write `t`, not the log.
    assert_eq!(error(&mut s, "INSERT INTO t VALUES (1)").code, "42501");
    run(&mut s, "RESET ROLE");
    run(&mut s, "ALTER FUNCTION note() SECURITY DEFINER");
    run(&mut s, "SET ROLE bob");
    run(&mut s, "INSERT INTO t VALUES (1)");
    // An event trigger is an administrator's.
    let event = "CREATE EVENT TRIGGER e ON sql_drop EXECUTE FUNCTION ev()";
    run(&mut s, "RESET ROLE");
    run(
        &mut s,
        "CREATE FUNCTION ev() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN END $$",
    );
    run(&mut s, "SET ROLE ann");
    assert_eq!(error(&mut s, event).code, "42501");
    run(&mut s, "RESET ROLE");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM lg"), ["1"]);
    // Its function is not run by a call, nor switched off in silence.
    assert_eq!(error(&mut s, "SELECT note()").code, "0A000");
    run(&mut s, "ALTER FUNCTION note() DISABLE");
    error(&mut s, "INSERT INTO t VALUES (2)");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), ["1"]);
}

/// What waits for the commit runs in it: an error takes the block back,
/// and what it writes is committed with the rest.
#[test]
fn at_the_commit() {
    let kv = db();
    let (mut s, mut other) = (Session::new(kv.clone()), Session::new(kv));
    run(
        &mut s,
        "CREATE TABLE t (id int); CREATE TABLE sums (n bigint);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF NEW.id < 0 THEN RAISE EXCEPTION 'negative'; END IF;
           INSERT INTO sums SELECT count(*) FROM t; RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER c AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW EXECUTE FUNCTION f()",
    );
    run(
        &mut s,
        "BEGIN; INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
    );
    assert_eq!(rows(&mut s, "SELECT count(*) FROM sums"), ["0"]);
    // (No change of a table whose triggers wait.)
    assert_eq!(
        error(&mut s, "ALTER TABLE t ADD COLUMN x int").code,
        "55006"
    );
    run(&mut s, "ROLLBACK");
    run(
        &mut s,
        "BEGIN; INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); COMMIT",
    );
    assert_eq!(rows(&mut other, "SELECT n FROM sums"), ["2", "2"]);
    run(&mut s, "BEGIN");
    run(&mut s, "INSERT INTO t VALUES (3)");
    run(&mut s, "INSERT INTO t VALUES (-1)");
    assert_eq!(error(&mut s, "COMMIT").code, "P0001");
    run(&mut s, "BEGIN; COMMIT");
    assert_eq!(rows(&mut other, "SELECT count(*) FROM t"), ["2"]);
}

/// Event triggers: what a statement of definitions made and dropped, and
/// one that forbids it.
#[test]
fn of_definitions() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE lg (n serial, what text);
         CREATE FUNCTION ev() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO lg (what) VALUES (tg_event || ' ' || tg_tag);
           IF tg_event = 'ddl_command_end' THEN
             INSERT INTO lg (what) SELECT command_tag || ': ' || object_type || ' ' || object_identity
               FROM nc_ddl_commands();
           ELSIF tg_event = 'sql_drop' THEN
             INSERT INTO lg (what) SELECT 'gone: ' || object_type || ' ' || object_identity
               FROM nc_dropped_objects() WHERE original;
           END IF; END $$;
         CREATE EVENT TRIGGER a ON ddl_command_start EXECUTE FUNCTION ev();
         CREATE EVENT TRIGGER b ON ddl_command_end EXECUTE FUNCTION ev();
         CREATE EVENT TRIGGER c ON sql_drop EXECUTE FUNCTION ev()",
    );
    run(&mut s, "CREATE TABLE t (id int); DROP TABLE t");
    assert_eq!(
        rows(&mut s, "SELECT what FROM lg ORDER BY n"),
        [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE",
            "CREATE TABLE: table public.t",
            "ddl_command_start DROP TABLE",
            "sql_drop DROP TABLE",
            "gone: table public.t",
            "ddl_command_end DROP TABLE",
        ]
    );
    assert_eq!(
        error(&mut s, "SELECT * FROM nc_ddl_commands()").code,
        "39P03"
    );
    run(
        &mut s,
        "CREATE FUNCTION no() RETURNS event_trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'no % here', tg_tag; END $$;
         CREATE EVENT TRIGGER d ON ddl_command_start WHEN TAG IN ('DROP TABLE') EXECUTE FUNCTION no();
         CREATE TABLE kept (id int)",
    );
    assert_eq!(
        error(&mut s, "DROP TABLE kept").message,
        "no DROP TABLE here"
    );
    assert_eq!(rows(&mut s, "SELECT count(*) FROM kept"), ["0"]);
    // The way out: statements of event triggers run none.
    run(&mut s, "ALTER EVENT TRIGGER d DISABLE; DROP TABLE kept");
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, event, tags, function, is_enabled FROM nc_catalog.event_triggers WHERE name >= 'c' ORDER BY 1"
        ),
        [
            "c sql_drop {} ev t",
            "d ddl_command_start {\"DROP TABLE\"} no f"
        ]
    );
    // Its function stays while it does.
    let drop = error(&mut s, "DROP FUNCTION ev()");
    assert_eq!(drop.code, "2BP01");
    run(&mut s, "DROP FUNCTION ev() CASCADE");
    assert_eq!(
        rows(&mut s, "SELECT name FROM nc_catalog.event_triggers"),
        ["d"]
    );
}

/// The definitions make them again on an empty database, those switched
/// off too, and nothing runs meanwhile.
#[test]
fn defined_again() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE SCHEMA app; CREATE TABLE app.t (id int, v text);
         CREATE FUNCTION app.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER a BEFORE UPDATE OF v ON app.t FOR EACH ROW WHEN (old.v <> new.v) EXECUTE FUNCTION app.f('x');
         ALTER TABLE app.t DISABLE TRIGGER a; COMMENT ON TRIGGER a ON app.t IS 'why';
         CREATE FUNCTION app.ev() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'none'; END $$;
         CREATE EVENT TRIGGER z ON ddl_command_start WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION app.ev()",
    );
    let of = |s: &mut Session| {
        rows(
            s,
            "SELECT definition FROM nc_catalog.definitions ORDER BY position",
        )
    };
    let all = of(&mut s);
    let mut t = Session::new(db());
    run(&mut t, &all.join(";\n"));
    run(&mut t, "RESET ALL");
    assert_eq!(of(&mut t), all);
    assert_eq!(
        rows(
            &mut t,
            "SELECT schema_name, table_name, name, timing, events, columns, level, condition, function, arguments, is_enabled, comment FROM nc_catalog.triggers"
        ),
        ["app t a BEFORE {UPDATE} {v} ROW old.v <> new.v app.f {x} f why"]
    );
    assert_eq!(error(&mut t, "CREATE TABLE n (id int)").message, "none");
}

/// What the system does by itself runs a table's triggers with the rights
/// of its owner, never with the system's; one table's trigger that fails
/// does not keep the others' rows.
#[test]
fn by_the_system() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    run(
        &mut s,
        "CREATE ROLE ann LOGIN; GRANT CREATE ON SCHEMA public TO ann;
         CREATE TABLE secret (v text); INSERT INTO secret VALUES ('x');
         SET ROLE ann;
         CREATE TABLE a (id int, until timestamptz); CREATE TABLE who (u text);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO who VALUES (current_user); RETURN OLD; END $$;
         CREATE TRIGGER f BEFORE DELETE ON a FOR EACH ROW EXECUTE FUNCTION f();
         ALTER TABLE a SET EXPIRY (until);
         ALTER TABLE a ENABLE ROW LEVEL SECURITY; ALTER TABLE a FORCE ROW LEVEL SECURITY;
         RESET ROLE;
         CREATE TABLE b (id int, until timestamptz); ALTER TABLE b SET EXPIRY (until);
         INSERT INTO a VALUES (1, '2020-01-01'); INSERT INTO b VALUES (1, '2020-01-01')",
    );
    let now = nucleus_sql::datetime::from_system(kv.wall_clock());
    let reg = nucleus_sql::ext::Registry::builtin();
    let expire = || nucleus_sql::expiry::expire(&kv, &reg, None, now);
    assert_eq!(expire().unwrap(), 2);
    assert_eq!(rows(&mut s, "SELECT u FROM who"), ["ann"]);
    // It reads nothing its owner may not.
    run(
        &mut s,
        "INSERT INTO a VALUES (2, '2020-01-01'); INSERT INTO b VALUES (2, '2020-01-01');
         CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO who SELECT v FROM secret; RETURN OLD; END $$",
    );
    let e = expire().unwrap_err();
    assert_eq!(e.code, "42501", "{e:?}");
    assert!(e.message.starts_with("table \"a\": "), "{e:?}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM b"), ["0"]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM a"), ["1"]);
    // One that keeps the row ends the run all the same.
    run(
        &mut s,
        "CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RETURN NULL; END $$",
    );
    assert_eq!(expire().unwrap(), 0);
}

/// A materialized view is refreshed with its owner's rights, whoever asks.
#[test]
fn a_view_refreshed() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE ROLE ann LOGIN; GRANT CREATE ON SCHEMA public TO ann;
         CREATE TABLE secret (v text); INSERT INTO secret VALUES ('x');
         SET ROLE ann;
         CREATE FUNCTION f() RETURNS text LANGUAGE sql AS 'SELECT current_user';
         CREATE MATERIALIZED VIEW m AS SELECT f() AS u;
         RESET ROLE; REFRESH MATERIALIZED VIEW m",
    );
    assert_eq!(rows(&mut s, "SELECT u FROM m"), ["ann"]);
    run(
        &mut s,
        "CREATE OR REPLACE FUNCTION f() RETURNS text LANGUAGE sql AS 'SELECT v FROM secret'",
    );
    assert_eq!(error(&mut s, "REFRESH MATERIALIZED VIEW m").code, "42501");
}

/// `FORGET SUBJECT` erases all or nothing: not where a trigger keeps a
/// row, nor where one writes it into another table of subjects.
#[test]
fn forgotten() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE copies (who text, v text); ALTER TABLE copies SET SUBJECT (who);
         CREATE TABLE notes (who text, v text); ALTER TABLE notes SET SUBJECT (who);
         INSERT INTO notes VALUES ('alice', 'a'), ('bob', 'b');
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF TG_ARGV[0] = 'keep' THEN RETURN NULL; END IF;
           INSERT INTO copies VALUES (OLD.who, OLD.v); RETURN OLD; END $$;
         CREATE TRIGGER f BEFORE DELETE ON notes FOR EACH ROW EXECUTE FUNCTION f('keep')",
    );
    let e = error(&mut s, "FORGET SUBJECT 'alice'");
    assert!(e.message.contains("\"notes\""), "{e:?}");
    run(
        &mut s,
        "CREATE OR REPLACE TRIGGER f BEFORE DELETE ON notes FOR EACH ROW EXECUTE FUNCTION f('copy')",
    );
    let e = error(&mut s, "FORGET SUBJECT 'alice'");
    assert!(e.message.contains("\"copies\""), "{e:?}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), ["2"]);
    run(&mut s, "ALTER TABLE notes DISABLE TRIGGER f");
    run(&mut s, "FORGET SUBJECT 'alice'");
    assert_eq!(rows(&mut s, "SELECT who FROM notes"), ["bob"]);
}
