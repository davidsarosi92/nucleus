// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! An `INSERT`, `UPDATE` or `DELETE` that comes again by the same text is
//! bound once (gh #74): it does what it would bound anew, whatever changed
//! between.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Rng, SplitMix64};
use nucleus_sql::{Output, Session};

fn db() -> Arc<dyn Kv> {
    let sim = Arc::new(SimPlatform::new(1));
    Arc::new(Database::open_on(sim, Path::new("/d"), Options::default()).unwrap())
}

/// What `sql` gives: its rows or its tag, or its error's code.
fn run(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(out) => match out.into_iter().last() {
            Some(Output::Rows { rows, .. }) => rows
                .iter()
                .map(|r| r.iter().map(|v| v.render()).collect::<Vec<_>>().join(","))
                .collect::<Vec<_>>()
                .join(";"),
            Some(Output::Command(t)) => t,
            None => String::new(),
        },
        Err(e) => e.code.to_string(),
    }
}

/// Writes run again and again among changes of what they were bound to —
/// columns, defaults, checks, indexes, triggers, policies, rights, the
/// role — do in one database, where they are kept, what they do in the
/// other, where each comes by a text of its own.
#[test]
fn a_write_kept_does_what_one_bound_anew_does() {
    let writes = [
        "INSERT INTO t (id, v) VALUES (7, 1)",
        "INSERT INTO t (id, v) VALUES (8, 2) ON CONFLICT (id) DO UPDATE SET v = t.v + excluded.v RETURNING *",
        "INSERT INTO t SELECT id + 100, v FROM t WHERE id < 5 ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (9, DEFAULT)",
        "UPDATE t SET v = v + 1 WHERE id = 3",
        "UPDATE t SET v = v + 1 WHERE v > 40 RETURNING id, v",
        "UPDATE t SET id = id + 50 WHERE id = 7",
        "DELETE FROM t WHERE id = 8",
        "DELETE FROM t WHERE v = 41 RETURNING *",
        "UPDATE t SET v = NULL WHERE id = 4",
        "INSERT INTO shown (id, v) VALUES (12, 5)",
        "UPDATE p SET v = v + 1 WHERE id = 15",
        "INSERT INTO p VALUES (15, 1) ON CONFLICT (id) DO UPDATE SET v = p.v + 1",
        "DELETE FROM p WHERE id = 15",
    ];
    let mut took = 0;
    for seed in 0..30 {
        let rng = SplitMix64::new(seed);
        let (kv, other) = (db(), db());
        let mut two = [Session::new(kv.clone()), Session::new(other.clone())];
        // Another session of each: what it commits the first must see.
        let mut beside = [Session::new(kv), Session::new(other)];
        for s in &mut two {
            let made = run(
                s,
                "CREATE TABLE t (id int PRIMARY KEY, v int DEFAULT 5); \
                 INSERT INTO t SELECT x, x * 10 FROM generate_series(1, 6) x; \
                 CREATE VIEW shown AS SELECT id, v FROM t WHERE v < 1000; \
                 CREATE TABLE log (what text); \
                 CREATE TABLE p (id int PRIMARY KEY, v int) PARTITION BY RANGE (id); \
                 CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10); \
                 CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS \
                   $$ BEGIN INSERT INTO log VALUES (TG_OP); RETURN COALESCE(NEW, OLD); END $$; \
                 CREATE FUNCTION odd() RETURNS trigger LANGUAGE plpgsql AS \
                   $$ BEGIN NEW.v := NEW.v + 1; RETURN NEW; END $$; \
                 CREATE ROLE ann; GRANT SELECT, INSERT, UPDATE, DELETE ON t, p, log TO ann; \
                 GRANT INSERT ON shown TO ann",
            );
            assert_eq!(made, "GRANT");
        }
        let mut n = 0;
        for _ in 0..220 {
            n += 1;
            let sql = match rng.below(50) {
                0 => format!("ALTER TABLE t ALTER COLUMN v SET DEFAULT {}", rng.below(60)),
                1 => format!("ALTER TABLE t ADD COLUMN c{n} int DEFAULT {n}"),
                2 => format!("ALTER TABLE t ADD CONSTRAINT k{n} CHECK (v < {})", 30 + rng.below(60)),
                3 => "ALTER TABLE t ALTER COLUMN v SET NOT NULL".into(),
                4 => "ALTER TABLE t ALTER COLUMN v DROP NOT NULL".into(),
                5 => format!("CREATE INDEX i{n} ON t (v)"),
                6 => format!("CREATE UNIQUE INDEX u{n} ON t (v)"),
                7 => "CREATE TRIGGER a AFTER INSERT OR UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION note()".into(),
                8 => "CREATE TRIGGER b BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION odd()".into(),
                9 => "DROP TRIGGER a ON t".into(),
                10 => "DROP TRIGGER b ON t".into(),
                11 => "ALTER TABLE t ENABLE ROW LEVEL SECURITY".into(),
                12 => "ALTER TABLE t DISABLE ROW LEVEL SECURITY".into(),
                13 => format!("CREATE POLICY y{n} ON t USING (v < {}) WITH CHECK (v < 70)", rng.below(90)),
                14 => "REVOKE UPDATE ON t FROM ann".into(),
                15 => "GRANT UPDATE ON t TO ann".into(),
                16 | 17 => "SET ROLE ann".into(),
                18 | 19 => "RESET ROLE".into(),
                20 => "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)".into(),
                21 => "DROP TABLE p2".into(),
                22 => "BEGIN".into(),
                23 => "COMMIT".into(),
                24 => "ROLLBACK".into(),
                _ => writes[rng.below(writes.len() as u64) as usize].to_string(),
            };
            let elsewhere = rng.below(3) == 0 && !sql.contains("ROLE") && sql.contains(' ');
            let mut got = Vec::new();
            for (i, s) in [&mut two, &mut beside][usize::from(elsewhere)]
                .iter_mut()
                .enumerate()
            {
                // (The second database's come each by its own text.)
                let own = if i == 1 {
                    format!("{sql} /* {n} */")
                } else {
                    sql.clone()
                };
                got.push(run(s, &own));
            }
            assert_eq!(got[0], got[1], "seed {seed}, {n}: {sql}");
            took +=
                usize::from(!got[0].chars().all(|c| c.is_ascii_digit()) && writes.contains(&&*sql));
        }
        for s in &mut two {
            run(s, "ROLLBACK");
            run(s, "RESET ROLE");
        }
        for q in [
            "SELECT * FROM t ORDER BY id",
            "SELECT * FROM p ORDER BY id",
            "SELECT what, count(*) FROM log GROUP BY what ORDER BY what",
        ] {
            let [a, b] = &mut two;
            assert_eq!(run(a, q), run(b, q), "seed {seed}: {q}");
        }
    }
    assert!(took > 1000, "{took} writes went through");
}

/// The same in a routine: its statements are kept across its calls, and
/// what changes between two of them, or between two rounds of its loop,
/// is seen.
#[test]
fn a_routines_writes_see_what_changed() {
    let mut s = Session::new(db());
    for sql in [
        "CREATE TABLE t (id serial PRIMARY KEY, v int, w int DEFAULT 1)",
        "CREATE PROCEDURE put(x int) LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t (v) VALUES (x); \
         UPDATE t SET v = v + 1 WHERE v = x; END $$",
        "CALL put(1)",
        "CALL put(2)",
        "CALL put(3)",
        "ALTER TABLE t ALTER COLUMN w SET DEFAULT 2",
        "CALL put(10)",
        "ALTER TABLE t ADD CHECK (v < 100)",
    ] {
        assert!(
            !run(&mut s, sql).chars().all(|c| c.is_ascii_digit()),
            "{sql}"
        );
    }
    assert_eq!(run(&mut s, "CALL put(99)"), "23514");
    assert_eq!(
        run(&mut s, "SELECT v, w FROM t ORDER BY id"),
        "4,1;4,1;4,1;11,2"
    );
    // The definition changed by the loop itself.
    let r = run(
        &mut s,
        "DO $$ BEGIN FOR i IN 20..25 LOOP \
           INSERT INTO t (v) VALUES (i); \
           IF i = 23 THEN ALTER TABLE t ALTER COLUMN w SET DEFAULT 9; END IF; \
         END LOOP; END $$",
    );
    assert_eq!(r, "DO");
    assert_eq!(
        run(
            &mut s,
            "SELECT v, w FROM t WHERE v BETWEEN 20 AND 25 ORDER BY v"
        ),
        "20,2;21,2;22,2;23,2;24,9;25,9"
    );
}

/// A row read by its whole key is read as a scan would: a value the key's
/// type does not hold, `NULL`, none there, and one another commits between
/// ends a serializable transaction.
#[test]
fn one_row_by_its_whole_key() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    run(
        &mut a,
        "CREATE TABLE t (a int, b text, v int, PRIMARY KEY (a, b)); INSERT INTO t VALUES (1, 'x', 1), (1, 'xy', 2), (2, '', 3)",
    );
    for (sql, want) in [
        ("SELECT v FROM t WHERE a = 1 AND b = 'x'", "1"),
        ("SELECT v FROM t WHERE a = 2 AND b = ''", "3"),
        ("SELECT v FROM t WHERE a = 1 AND b = 'x' AND v > 1", ""),
        ("SELECT v FROM t WHERE a = 1 AND b = NULL", ""),
        ("SELECT v FROM t WHERE a = 1.5 AND b = 'x'", ""),
        ("SELECT v FROM t WHERE a = 1.0 AND b = 'x'", "1"),
        ("SELECT v FROM t WHERE a = 3000000000 AND b = 'x'", ""),
        ("SELECT count(*) FROM t WHERE a = 1 AND b = 'z'", "0"),
        ("UPDATE t SET v = 9 WHERE a = 1 AND b = 'z'", "UPDATE 0"),
        (
            "UPDATE t SET v = v + 1 WHERE a = 1 AND b = 'xy'",
            "UPDATE 1",
        ),
        ("SELECT * FROM t WHERE a = 1 AND b = 'xy'", "1,xy,3"),
    ] {
        assert_eq!(run(&mut a, sql), want, "{sql}");
    }
    // Neither saw the other's row: one of the two must end.
    for s in [&mut a, &mut b] {
        run(s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
    }
    assert_eq!(run(&mut a, "SELECT v FROM t WHERE a = 5 AND b = 'x'"), "");
    assert_eq!(run(&mut b, "SELECT v FROM t WHERE a = 6 AND b = 'x'"), "");
    assert_eq!(
        run(&mut a, "INSERT INTO t VALUES (6, 'x', 0)"),
        "INSERT 0 1"
    );
    assert_eq!(
        run(&mut b, "INSERT INTO t VALUES (5, 'x', 0)"),
        "INSERT 0 1"
    );
    let ends = [run(&mut a, "COMMIT"), run(&mut b, "COMMIT")];
    assert_eq!(ends, ["COMMIT", "40001"]);
}

/// A definition another session changes while a transaction has written by
/// what was bound of it before: that transaction does not commit.
#[test]
fn a_write_kept_does_not_commit_over_a_definition_changed() {
    let writes = [
        "INSERT INTO t VALUES (50, 1)",
        "UPDATE t SET v = v + 1 WHERE id = 1",
        "DELETE FROM t WHERE id = 2",
        "INSERT INTO p VALUES (3, 1)",
    ];
    for sql in writes {
        let kv = db();
        let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
        run(
            &mut a,
            "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 2); \
             CREATE TABLE p (id int PRIMARY KEY, v int) PARTITION BY RANGE (id); \
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        );
        // Kept: it came before.
        for _ in 0..3 {
            run(&mut a, "BEGIN");
            assert!(run(&mut a, sql).contains(' '), "{sql}");
            run(&mut a, "ROLLBACK");
        }
        run(&mut a, "BEGIN");
        assert!(run(&mut a, sql).contains(' '), "{sql}");
        let change = match sql.contains(" p ") {
            true => "ALTER TABLE p ALTER COLUMN v SET DEFAULT 7",
            false => "ALTER TABLE t ADD CONSTRAINT k CHECK (v < 90)",
        };
        assert_eq!(run(&mut b, change), "ALTER TABLE");
        assert_eq!(run(&mut a, "COMMIT"), "40001", "{sql}");
    }
}

/// What a routine's expressions were bound to is kept from one call to the
/// next: another session's change of it, its own, one taken back, and one
/// made while it runs are seen, and a call within a call has its own.
#[test]
fn a_routines_expressions_see_what_changed() {
    let kv = db();
    let (mut a, mut b) = (Session::new(kv.clone()), Session::new(kv));
    let one = |n: i32| {
        format!(
            "CREATE OR REPLACE FUNCTION one(x int) RETURNS int LANGUAGE plpgsql IMMUTABLE \
             AS $$ BEGIN RETURN x + {n}; END $$"
        )
    };
    for sql in [
        one(1).as_str(),
        "CREATE FUNCTION f(x int) RETURNS int LANGUAGE plpgsql AS $$ DECLARE r int; \
         BEGIN r := one(x) * 10; RETURN r + 1; END $$",
        "CREATE FUNCTION fact(n int) RETURNS bigint LANGUAGE plpgsql AS $$ \
         BEGIN IF n < 2 THEN RETURN 1; END IF; RETURN n * fact(n - 1); END $$",
        // (One expression, before the change and after.)
        "CREATE FUNCTION two(x bigint) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 2; END $$",
        // (One expression, before a function that fits it better and after.)
        "CREATE PROCEDURE g(OUT p text) LANGUAGE plpgsql AS $$ BEGIN p := ''; \
         FOR i IN 1..2 LOOP p := p || two(0) || ';'; \
         IF i = 1 THEN EXECUTE 'CREATE OR REPLACE FUNCTION two(x int) RETURNS int \
         LANGUAGE plpgsql AS ''BEGIN RETURN 7; END'''; END IF; \
         END LOOP; END $$",
    ] {
        assert!(run(&mut a, sql).starts_with("CREATE"), "{sql}");
    }
    let f = "SELECT f(1)";
    for _ in 0..3 {
        assert_eq!(run(&mut a, f), "21");
        assert_eq!(run(&mut a, "SELECT fact(10), fact(3)"), "3628800,6");
    }
    // Another session's.
    run(&mut b, &one(2));
    assert_eq!(run(&mut a, f), "31");
    // Its own, taken back.
    run(&mut a, "BEGIN");
    assert_eq!(run(&mut a, f), "31");
    run(&mut a, &one(3));
    assert_eq!(run(&mut a, f), "41");
    run(&mut a, "ROLLBACK");
    assert_eq!(run(&mut a, f), "31");
    // Made by the routine as it runs, and taken back with it.
    for _ in 0..2 {
        run(&mut a, "BEGIN");
        assert_eq!(run(&mut a, "CALL g(NULL)"), "2;7;");
        run(&mut a, "ROLLBACK");
        assert_eq!(run(&mut a, f), "31");
    }
    assert_eq!(run(&mut a, "CALL g(NULL)"), "2;7;");
    assert_eq!(run(&mut a, "CALL g(NULL)"), "7;7;");
    assert_eq!(run(&mut b, f), "31");
    // A right taken away from who calls it.
    run(&mut a, "CREATE ROLE ann");
    run(&mut a, "SET ROLE ann");
    assert_eq!(run(&mut a, f), "31");
    run(&mut b, "REVOKE EXECUTE ON FUNCTION one(int) FROM PUBLIC");
    assert_eq!(run(&mut a, f), "42501");
}

/// Each run notes the buckets it changes for the table's continuous views,
/// also one noted by the run before: a view is its query after each.
#[test]
fn a_continuous_view_follows_writes_that_come_again() {
    for parted in ["", " PARTITION BY RANGE (at) EVERY (interval '1 day')"] {
        let kv = db();
        let mut s = Session::new(kv);
        run(
            &mut s,
            &format!("CREATE TABLE r (id INT, at TIMESTAMP NOT NULL, v INT){parted}"),
        );
        let query = "SELECT time_bucket(interval '1 hour', at) AS hour, count(*) AS n, \
                     sum(v) AS total FROM r GROUP BY hour";
        for (name, with) in [("live", ""), ("kept", ", realtime = false")] {
            run(
                &mut s,
                &format!("CREATE MATERIALIZED VIEW {name} WITH (continuous{with}) AS {query}"),
            );
        }
        for round in 0..5 {
            for write in [
                "INSERT INTO r VALUES (1, timestamp '2026-12-10 08:10', 1)",
                "UPDATE r SET v = v + 1 WHERE id = 1",
                "INSERT INTO r VALUES (2, timestamp '2026-12-10 08:20', 5)",
                "DELETE FROM r WHERE id = 2",
            ] {
                let wrote = run(&mut s, write);
                assert!(!wrote.ends_with(" 0") && wrote.contains(' '), "{wrote}");
                let want = run(&mut s, &format!("{query} ORDER BY 1"));
                for name in ["live", "kept"] {
                    if name == "kept" {
                        run(&mut s, "REFRESH MATERIALIZED VIEW kept");
                    }
                    let got = run(&mut s, &format!("SELECT * FROM {name} ORDER BY 1"));
                    assert_eq!(got, want, "{name}, round {round}, after {write}{parted}");
                    run(&mut s, &format!("REFRESH MATERIALIZED VIEW {name}"));
                }
            }
        }
    }
}
