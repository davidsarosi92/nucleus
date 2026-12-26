// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Schemas (PLAN.md §M30 A3) beyond what the scripts say
//! (`110_schemas.slt`, and every script again inside one, in `slt.rs`):
//! privileges, statements kept by their text under a changing
//! `search_path`, stored references, and that nobody sees how a name is
//! kept inside.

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
            Options {
                history: 1_000_000,
                ..Options::default()
            },
        )
        .unwrap(),
    )
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message));
}

fn code(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(_) => "ok".into(),
        Err(e) => {
            assert!(!e.message.contains('\u{1F}'), "{sql}: {:?}", e.message);
            e.code.to_string()
        }
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| {
                    if v.is_null() {
                        "NULL".into()
                    } else {
                        v.render()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn as_user(kv: &Arc<dyn Kv>, user: &str) -> Session {
    let mut s = Session::new(Arc::clone(kv));
    s.login(user).unwrap();
    s
}

#[test]
fn a_schema_is_entered_by_usage_and_filled_by_create() {
    let kv = db();
    let mut su = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE ROLE ann LOGIN",
        "CREATE ROLE bob LOGIN",
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id int PRIMARY KEY, v text)",
        "INSERT INTO app.t VALUES (1, 'one')",
        "CREATE SEQUENCE app.s",
        "CREATE TYPE app.mood AS ENUM ('ok')",
        "GRANT SELECT ON app.t TO ann",
        "GRANT USAGE ON SEQUENCE app.s TO ann",
    ] {
        run(&mut su, sql);
    }
    let mut ann = as_user(&kv, "ann");
    // The table's privilege is not enough: the schema's USAGE too.
    assert_eq!(code(&mut ann, "SELECT * FROM app.t"), "42501");
    assert_eq!(code(&mut ann, "SELECT nextval('app.s')"), "42501");
    run(&mut ann, "SET search_path TO app, public");
    assert_eq!(text(&mut ann, "SELECT current_schemas(false)"), "{public}");
    assert_eq!(code(&mut ann, "SELECT * FROM t"), "42P01");
    run(&mut su, "GRANT USAGE ON SCHEMA app TO ann");
    assert_eq!(text(&mut ann, "SELECT * FROM t"), "1 one");
    assert_eq!(text(&mut ann, "SELECT nextval('s')"), "1");
    assert_eq!(code(&mut ann, "INSERT INTO t VALUES (2, 'x')"), "42501");
    // Making something there needs CREATE.
    assert_eq!(code(&mut ann, "CREATE TABLE app.mine (id int)"), "42501");
    assert_eq!(code(&mut ann, "CREATE SEQUENCE app.mine"), "42501");
    assert_eq!(
        code(&mut ann, "CREATE TYPE app.mine AS ENUM ('a')"),
        "42501"
    );
    run(&mut su, "GRANT CREATE ON SCHEMA app TO ann");
    run(&mut ann, "CREATE TABLE mine (id int PRIMARY KEY, m mood)");
    assert_eq!(
        text(
            &mut su,
            "SELECT schema_name, name, owner FROM nc_catalog.tables WHERE name = 'mine'"
        ),
        "app mine ann"
    );
    // A table moves where its owner may create.
    assert_eq!(
        code(&mut ann, "ALTER TABLE app.mine SET SCHEMA public"),
        "42501"
    );
    run(&mut su, "GRANT CREATE ON SCHEMA public TO ann");
    run(&mut ann, "ALTER TABLE app.mine SET SCHEMA public");
    assert_eq!(
        code(&mut ann, "ALTER TABLE app.t SET SCHEMA public"),
        "42501"
    );
    // Schemas themselves: CREATE on the database, and their owner.
    let mut bob = as_user(&kv, "bob");
    assert_eq!(code(&mut bob, "CREATE SCHEMA his"), "42501");
    assert_eq!(code(&mut bob, "DROP SCHEMA app CASCADE"), "42501");
    assert_eq!(code(&mut bob, "ALTER SCHEMA app RENAME TO x"), "42501");
    assert_eq!(code(&mut bob, "ALTER SCHEMA app OWNER TO bob"), "42501");
    run(&mut su, "CREATE SCHEMA bob AUTHORIZATION bob");
    // `$user`: his own schema is searched first, and made in.
    assert_eq!(text(&mut bob, "SELECT current_schema()"), "bob");
    run(&mut bob, "CREATE TABLE notes (id int PRIMARY KEY)");
    run(&mut bob, "INSERT INTO notes VALUES (7)");
    assert_eq!(text(&mut bob, "SELECT * FROM bob.notes"), "7");
    assert_eq!(code(&mut su, "SELECT * FROM notes"), "42P01");
    // A role that owns a schema is not dropped; its new name follows.
    assert_eq!(code(&mut su, "DROP ROLE bob"), "2BP01");
    run(&mut su, "ALTER ROLE bob RENAME TO rob");
    assert_eq!(
        text(
            &mut su,
            "SELECT owner FROM nc_catalog.schemas WHERE name = 'bob'"
        ),
        "rob"
    );
    // Its owner drops it, and what is in it.
    let mut rob = as_user(&kv, "rob");
    run(&mut rob, "DROP SCHEMA bob CASCADE");
    run(&mut su, "DROP ROLE rob");
}

#[test]
fn grants_on_all_tables_and_defaults_are_a_schemas() {
    let kv = db();
    let mut su = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE ROLE ann LOGIN",
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO ann",
        "CREATE TABLE app.a (id int)",
        "CREATE TABLE app.b (id int)",
        "CREATE TABLE c (id int)",
        "GRANT SELECT ON ALL TABLES IN SCHEMA app TO ann",
        "ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT INSERT ON TABLES TO ann",
        "CREATE TABLE app.later (id int)",
        "CREATE TABLE later (id int)",
    ] {
        run(&mut su, sql);
    }
    let mut ann = as_user(&kv, "ann");
    assert_eq!(code(&mut ann, "SELECT * FROM app.a"), "ok");
    assert_eq!(code(&mut ann, "SELECT * FROM app.b"), "ok");
    assert_eq!(code(&mut ann, "SELECT * FROM c"), "42501");
    assert_eq!(code(&mut ann, "INSERT INTO app.later VALUES (1)"), "ok");
    assert_eq!(code(&mut ann, "INSERT INTO later VALUES (1)"), "42501");
    assert_eq!(
        code(&mut su, "GRANT SELECT ON ALL TABLES IN SCHEMA no TO ann"),
        "3F000"
    );
    assert_eq!(
        code(
            &mut su,
            "ALTER DEFAULT PRIVILEGES IN SCHEMA no GRANT SELECT ON TABLES TO ann"
        ),
        "3F000"
    );
    // The defaults follow the schema's name, and end with it.
    run(&mut su, "ALTER SCHEMA app RENAME TO app2");
    run(&mut su, "CREATE TABLE app2.again (id int)");
    assert_eq!(code(&mut ann, "INSERT INTO app2.again VALUES (1)"), "ok");
    assert_eq!(code(&mut ann, "SELECT * FROM app2.a"), "ok");
    run(&mut su, "DROP SCHEMA app2 CASCADE");
    run(&mut su, "CREATE SCHEMA app2");
    run(&mut su, "GRANT USAGE ON SCHEMA app2 TO ann");
    run(&mut su, "CREATE TABLE app2.again (id int)");
    assert_eq!(code(&mut ann, "INSERT INTO app2.again VALUES (1)"), "42501");
}

/// A session keeps statements, plans and results' shapes by their text:
/// the path is part of what a text means.
#[test]
fn a_kept_statement_follows_the_path() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TABLE a.t (id int PRIMARY KEY, who text)",
        "CREATE TABLE b.t (id int PRIMARY KEY, who text, more int)",
        "INSERT INTO a.t VALUES (1, 'a')",
        "INSERT INTO b.t VALUES (1, 'b', 9)",
    ] {
        run(&mut s, sql);
    }
    let point = "SELECT who FROM t WHERE id = 1";
    for _ in 0..4 {
        for who in ["a", "b"] {
            run(&mut s, &format!("SET search_path TO {who}"));
            for _ in 0..3 {
                assert_eq!(text(&mut s, point), who);
                assert_eq!(text(&mut s, "SELECT count(*) FROM t"), "1");
            }
            let parsed = s.parse("SELECT * FROM t").unwrap();
            let (stmt, sql) = &parsed[0];
            let d = s.describe(stmt, Some(sql)).unwrap();
            let columns = d.1.as_ref().expect("a query's").len();
            assert_eq!(columns, if who == "a" { 2 } else { 3 });
        }
        run(&mut s, "RESET search_path");
        assert_eq!(code(&mut s, point), "42P01");
    }
    // A table made in front of another on the path is found from then on.
    run(&mut s, "CREATE SCHEMA front");
    run(&mut s, "SET search_path TO front, a");
    assert_eq!(text(&mut s, point), "a");
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, who text)");
    run(&mut s, "INSERT INTO t VALUES (1, 'front')");
    assert_eq!(text(&mut s, point), "front");
    run(&mut s, "DROP TABLE t");
    assert_eq!(text(&mut s, point), "a");
}

/// What a statement stores names its schema: no later path changes it.
#[test]
fn stored_references_do_not_depend_on_the_path() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE ROLE ann LOGIN",
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO ann",
        // Decoys in `public`.
        "CREATE TABLE allowed (who text)",
        "CREATE SEQUENCE ids START 1000",
        "CREATE TABLE parent (id int PRIMARY KEY)",
        "SET search_path TO app",
        "CREATE TABLE allowed (who text)",
        "INSERT INTO allowed VALUES ('ann')",
        "CREATE SEQUENCE ids",
        "CREATE TABLE parent (id int PRIMARY KEY)",
        "INSERT INTO parent VALUES (1)",
        "CREATE TABLE t (id int PRIMARY KEY DEFAULT nextval('ids'), p int REFERENCES parent)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON t USING (EXISTS (SELECT 1 FROM allowed WHERE who = current_user))",
        "GRANT SELECT ON t, allowed TO ann",
        "CREATE MATERIALIZED VIEW mv AS SELECT p, count(*) AS n FROM t GROUP BY p",
        "SET search_path TO public",
        "INSERT INTO app.t (p) VALUES (1), (1)",
        "REFRESH MATERIALIZED VIEW app.mv",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(text(&mut s, "SELECT * FROM app.t ORDER BY id"), "1 1, 2 1");
    assert_eq!(text(&mut s, "SELECT * FROM app.mv"), "1 2");
    assert_eq!(code(&mut s, "INSERT INTO app.t (p) VALUES (2)"), "23503");
    let mut ann = as_user(&kv, "ann");
    assert_eq!(text(&mut ann, "SELECT count(*) FROM app.t"), "2");
    // The tables moved and renamed: the texts follow.
    run(&mut s, "ALTER TABLE app.allowed RENAME TO members");
    assert_eq!(text(&mut ann, "SELECT count(*) FROM app.t"), "2");
    run(&mut s, "ALTER TABLE app.t RENAME TO things");
    run(&mut s, "REFRESH MATERIALIZED VIEW app.mv");
    run(&mut s, "ALTER SCHEMA app RENAME TO app2");
    assert_eq!(text(&mut ann, "SELECT count(*) FROM app2.things"), "2");
    run(&mut s, "INSERT INTO app2.things (p) VALUES (1)");
    run(&mut s, "REFRESH MATERIALIZED VIEW app2.mv");
    assert_eq!(text(&mut s, "SELECT * FROM app2.mv"), "1 3");
    assert_eq!(
        code(&mut s, "INSERT INTO app2.things (p) VALUES (2)"),
        "23503"
    );
    run(&mut s, "ALTER TABLE app2.members SET SCHEMA public");
    assert_eq!(text(&mut ann, "SELECT count(*) FROM app2.things"), "3");
}

/// The engine's own form of a name is in no catalog view and no plan.
#[test]
fn nobody_sees_the_separator() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE SCHEMA app",
        "SET search_path TO app",
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE p (id serial PRIMARY KEY, m mood DEFAULT 'ok' CHECK (m <> 'sad'), ms int UNIQUE)",
        "CREATE TABLE c (id int PRIMARY KEY, p int REFERENCES p, body text)",
        "INSERT INTO p (ms) SELECT * FROM generate_series(1, 200)",
        "INSERT INTO c SELECT i, i, 'text' FROM generate_series(1, 200) g(i)",
        "CREATE INDEX c_p ON c (p)",
        "CREATE STATISTICS st ON id, p FROM c",
        "ANALYZE",
        "CREATE TABLE parts (id int PRIMARY KEY) PARTITION BY RANGE (id)",
        "CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM (0) TO (10)",
        "CREATE STREAM events (kind text)",
        "CREATE QUEUE jobs (what text)",
        "CREATE COLLECTION docs",
        "CREATE PROPERTY GRAPH g VERTEX TABLES (p) EDGE TABLES (c SOURCE KEY (id) REFERENCES p (id) DESTINATION p)",
        "CREATE MATERIALIZED VIEW mv AS SELECT count(*) AS n FROM c",
        "CREATE ROLE ann LOGIN",
        "GRANT SELECT ON c TO ann",
        "ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT SELECT ON TABLES TO ann",
        "ALTER TABLE c ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON c USING (EXISTS (SELECT 1 FROM p WHERE p.id = c.p))",
    ] {
        run(&mut s, sql);
    }
    let views = rows(
        &mut s,
        "SELECT DISTINCT name FROM (VALUES ('tables'), ('columns'), ('indexes'), ('constraints'), ('foreign_keys'), ('sequences'), ('enums'), ('definitions'), ('partitions'), ('policies'), ('grants'), ('streams'), ('queues'), ('collections'), ('property_graphs'), ('statistics'), ('statistics_objects'), ('column_groups'), ('dependencies'), ('schemas'), ('statements'), ('sessions'), ('audit'), ('segments'), ('casts'), ('types'), ('consumers'), ('embedding_jobs'), ('tokens'), ('index_advice'), ('ranges'), ('orderings')) v(name)",
    );
    for v in views {
        let v = v[0].render();
        for row in rows(&mut s, &format!("SELECT * FROM nc_catalog.{v}")) {
            for value in row {
                assert!(
                    value.is_null() || !value.render().contains('\u{1F}'),
                    "nc_catalog.{v}: {value:?}"
                );
            }
        }
    }
    for sql in [
        "EXPLAIN SELECT * FROM c JOIN p ON p.id = c.p WHERE c.id = 3",
        "EXPLAIN ANALYZE SELECT * FROM c WHERE p = 3",
        "EXPLAIN UPDATE c SET body = 'x' WHERE id = 3",
        "EXPLAIN DELETE FROM c USING p WHERE p.id = c.p",
        "ANALYZE QUERY SELECT * FROM c WHERE body = 'x'",
        "DESCRIBE SELECT * FROM p",
        "SUMMARIZE p",
        "SELECT pg_typeof(m) FROM p LIMIT 1",
    ] {
        if let Ok(mut out) = s.execute(sql) {
            let Some(Output::Rows { rows, columns }) = out.pop() else {
                panic!("{sql}")
            };
            assert!(!format!("{columns:?}").contains("u{1f}"), "{sql}");
            for v in rows.into_iter().flatten() {
                assert!(
                    v.is_null() || !v.render().contains('\u{1F}'),
                    "{sql}: {v:?}"
                );
            }
        }
    }
    // Errors, of every part of the engine (`code` looks).
    for (sql, want) in [
        ("INSERT INTO p (id, ms) VALUES (1, 900)", "23505"),
        ("INSERT INTO p (m) VALUES ('sad')", "23514"),
        ("INSERT INTO p (m) VALUES ('glad')", "22P02"),
        ("INSERT INTO c VALUES (900, 900, '')", "23503"),
        ("DELETE FROM p WHERE id = 1", "23503"),
        ("DROP TABLE p", "2BP01"),
        ("DROP TYPE mood", "2BP01"),
        ("DROP SEQUENCE p_id_seq", "2BP01"),
        ("CREATE TABLE p (id int)", "42P07"),
        ("CREATE TYPE mood AS ENUM ('a')", "42710"),
        ("SELECT nope FROM p", "42703"),
        ("SELECT p.nope FROM p", "42703"),
        ("SELECT m + 1 FROM p", "42883"),
        ("ALTER TABLE p ADD COLUMN m int", "42701"),
        ("DROP MATERIALIZED VIEW p", "42809"),
        ("SELECT * FROM stream_wait('p', 0, 0)", "42809"),
    ] {
        assert_eq!(code(&mut s, sql), want, "{sql}");
    }
    assert_eq!(
        text(
            &mut s,
            "SELECT schema_name, table_name, name, referenced_schema, referenced_table FROM nc_catalog.foreign_keys"
        ),
        "app c c_p_fkey app p"
    );
    assert_eq!(
        text(
            &mut s,
            "SELECT schema_name, table_name, name FROM nc_catalog.indexes WHERE table_name = 'c' ORDER BY index_id"
        ),
        "app c c_pkey, app c c_p"
    );
    assert_eq!(
        text(
            &mut s,
            "SELECT type FROM nc_catalog.columns WHERE table_name = 'p' AND name = 'm'"
        ),
        "app.mood"
    );
}

/// A table made in a schema dropped meanwhile would be nowhere.
#[test]
fn a_schema_dropped_meanwhile_takes_no_table() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    let mut b = Session::new(Arc::clone(&kv));
    run(&mut a, "CREATE SCHEMA app");
    run(&mut a, "BEGIN");
    run(&mut a, "CREATE TABLE app.t (id int)");
    run(&mut b, "DROP SCHEMA app");
    assert_eq!(code(&mut a, "COMMIT"), "40001");
    assert_eq!(text(&mut b, "SELECT count(*) FROM nc_catalog.tables"), "0");
    run(&mut b, "CREATE SCHEMA app");
    run(&mut a, "BEGIN");
    run(&mut a, "DROP SCHEMA app");
    run(&mut b, "CREATE TABLE app.t (id int)");
    assert_eq!(code(&mut a, "COMMIT"), "40001");
    assert_eq!(text(&mut b, "SELECT count(*) FROM app.t"), "0");
}

/// A schema of another time, and of a branch.
#[test]
fn a_past_schema_is_read_and_a_branch_has_its_own() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, "CREATE SCHEMA app");
    run(&mut s, "CREATE TABLE app.t (id int PRIMARY KEY)");
    run(&mut s, "INSERT INTO app.t VALUES (1)");
    let at = text(&mut s, "SELECT nc_last_commit()");
    run(&mut s, "DROP SCHEMA app CASCADE");
    assert_eq!(code(&mut s, "SELECT * FROM app.t"), "42P01");
    let past = format!("SELECT * FROM app.t AS OF COMMIT {at}");
    assert_eq!(text(&mut s, &past), "1");
}

/// A backup keeps the schemas, and what is in them.
#[test]
fn a_backup_has_the_schemas() {
    let p = Arc::new(SimPlatform::new(3));
    let open = |dir: &str| -> Arc<dyn Kv> {
        Arc::new(Database::open_on(p.clone(), Path::new(dir), Options::default()).unwrap())
    };
    let mut s = Session::new(open("/db"));
    for sql in [
        "CREATE ROLE ann",
        "CREATE SCHEMA app AUTHORIZATION ann",
        "CREATE TABLE app.t (id serial PRIMARY KEY, v text)",
        "CREATE INDEX t_v ON app.t (v)",
        "INSERT INTO app.t (v) VALUES ('a'), ('b')",
        "BACKUP TO '/backups/one'",
    ] {
        run(&mut s, sql);
    }
    let restored = open("/restored");
    nucleus_sql::backup::restore(&restored, s.registry(), "/backups/one").unwrap();
    let mut t = Session::new(restored);
    assert_eq!(text(&mut t, "SELECT id FROM app.t WHERE v = 'b'"), "2");
    run(&mut t, "INSERT INTO app.t (v) VALUES ('c')");
    assert_eq!(
        text(
            &mut t,
            "SELECT owner FROM nc_catalog.schemas WHERE name = 'app'"
        ),
        "ann"
    );
    assert_eq!(code(&mut t, "SELECT * FROM t"), "42P01");
}

/// A branch's schemas are its own.
#[test]
fn a_branch_makes_its_own_schemas() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, "CREATE SCHEMA app");
    run(&mut s, "CREATE TABLE app.t (id int)");
    run(&mut s, "CREATE BRANCH dev");
    let mut d = Session::new(kv.branch("dev").unwrap());
    run(&mut d, "CREATE SCHEMA other");
    run(&mut d, "ALTER TABLE app.t SET SCHEMA other");
    run(&mut d, "INSERT INTO other.t VALUES (1)");
    assert_eq!(text(&mut d, "SELECT * FROM other.t"), "1");
    assert_eq!(code(&mut s, "SELECT * FROM other.t"), "42P01");
    assert_eq!(text(&mut s, "SELECT count(*) FROM app.t"), "0");
}

/// What a queue's name and dead letters', a graph's and a stream's are
/// when their schema is named by the path or by text.
#[test]
fn names_given_as_text_follow_the_path() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    for sql in [
        "CREATE SCHEMA app",
        "CREATE STREAM events (kind text)",
        "SET search_path TO app",
        "CREATE STREAM \"Events\" (kind text)",
        "CREATE STREAM events (kind text)",
        "INSERT INTO events (kind) VALUES ('a'), ('b')",
        "CREATE SEQUENCE \"S\" START 5",
        "CREATE TABLE names (seq text)",
        "INSERT INTO names VALUES ('\"S\"')",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(text(&mut s, "SELECT stream_wait('events', 0, 0)"), "2");
    assert_eq!(text(&mut s, "SELECT stream_wait('Events', 0, 0)"), "0");
    assert_eq!(
        text(&mut s, "SELECT stream_wait('public.events', 0, 0)"),
        "0"
    );
    // A name that is not a literal is looked up as the statement runs.
    assert_eq!(text(&mut s, "SELECT nextval(seq) FROM names"), "5");
    assert_eq!(text(&mut s, "SELECT currval('\"S\"')"), "5");
    run(&mut s, "RESET search_path");
    assert_eq!(text(&mut s, "SELECT nextval('app.\"S\"')"), "6");
    assert_eq!(code(&mut s, "SELECT nextval('\"S\"')"), "42P01");
}

/// The separator is no character of a name.
#[test]
fn a_name_cannot_hold_the_separator() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE SCHEMA app");
    run(&mut s, "CREATE TABLE app.t (id int)");
    assert_eq!(code(&mut s, "SELECT * FROM \"app\u{1F}t\""), "42602");
    assert_eq!(
        code(&mut s, "CREATE TABLE \"app\u{1F}u\" (id int)"),
        "42602"
    );
}

/// Names the engine makes up are plain ones, as in `public`.
#[test]
fn names_made_up_are_the_same_in_a_schema() {
    let made = |schema: &str| -> String {
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        run(&mut s, "CREATE SCHEMA app");
        run(&mut s, &format!("SET search_path TO {schema}"));
        for sql in [
            "CREATE TABLE p (id serial PRIMARY KEY, a int UNIQUE, b int CHECK (b > 0), CHECK (a > b), UNIQUE (a, b))",
            "ALTER TABLE p ADD CHECK (a <> 7)",
            "ALTER TABLE p ADD COLUMN c int CHECK (c > 1)",
            "ALTER TABLE p ADD UNIQUE (c)",
            "ALTER TABLE p ADD CHECK (c <> 9) NOT VALID",
            "CREATE TABLE q (p int REFERENCES p, x int GENERATED ALWAYS AS IDENTITY)",
            "ALTER TABLE q ADD FOREIGN KEY (x) REFERENCES p",
            "CREATE INDEX ON q (p)",
            "CREATE TABLE r (id int, v int) PARTITION BY RANGE (id)",
            "CREATE INDEX ON r (v)",
            "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10)",
            "CREATE INDEX r_two ON r (id, v)",
            "CREATE STATISTICS ON a, b FROM p",
            "CREATE QUEUE jobs (what text)",
        ] {
            // (What one refuses the other does.)
            if let Err(e) = s.execute(sql) {
                assert!(
                    e.code == "0A000" || e.code == "42601",
                    "{sql}: {} {}",
                    e.code,
                    e.message
                );
            }
        }
        run(&mut s, "ALTER TABLE p RENAME TO p2");
        // Each is dropped by the name it is shown with.
        run(
            &mut s,
            "CREATE TABLE w (a int UNIQUE, b int CHECK (b > 0), CHECK (a > b))",
        );
        run(&mut s, "ALTER TABLE w ADD CHECK (a <> 7)");
        run(&mut s, "ALTER TABLE w ADD COLUMN p int REFERENCES w (a)");
        for c in rows(
            &mut s,
            "SELECT name FROM nc_catalog.constraints WHERE table_name = 'w' ORDER BY kind = 'unique'",
        ) {
            run(
                &mut s,
                &format!("ALTER TABLE w DROP CONSTRAINT {}", c[0].render()),
            );
        }
        text(
            &mut s,
            "SELECT 'c', schema_name, table_name, name FROM nc_catalog.constraints \
             UNION ALL SELECT 'i', schema_name, table_name, name FROM nc_catalog.indexes \
             UNION ALL SELECT 's', schema_name, '', name FROM nc_catalog.sequences \
             UNION ALL SELECT 't', schema_name, '', name FROM nc_catalog.tables ORDER BY 1, 2, 3, 4",
        )
    };
    assert_eq!(made("app").replace(" app ", " public "), made("public"));
}
