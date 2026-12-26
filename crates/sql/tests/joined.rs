// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `UPDATE … FROM`, `DELETE … USING` and `MERGE` (PLAN.md §M30 A2) against
//! the statements that say the same without them, over every storage, by
//! each way of matching; what policies, privileges and read-only sessions
//! allow; parameters; the columns described.  (The forms themselves:
//! `slt/109_merge.slt`.)

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::types::Value;
use nucleus_sql::{Output, Session};

const STORAGES: &[&str] = &["", "WITH (storage = column)", "WITH (engine = lsm)"];

fn open(seed: u64) -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(seed)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn outcome(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    match s.execute(sql) {
        Ok(mut out) => Ok(match out.pop() {
            Some(Output::Rows { rows, .. }) => {
                let mut rows: Vec<String> = rows
                    .iter()
                    .map(|r| r.iter().map(|v| v.render()).collect::<Vec<_>>().join("|"))
                    .collect();
                rows.sort();
                rows
            }
            _ => Vec::new(),
        }),
        Err(e) => Err(e.code.to_string()),
    }
}

fn run(s: &mut Session, sql: &str) -> Vec<String> {
    outcome(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Random targets and sources; each statement on `t`, what says the same
/// on its twin `u`, by keys an index finds and by ones it does not, before
/// and after `ANALYZE` (a scan and a hash table, then), in chunks of one
/// source row and of all.
#[test]
fn joined_writes_are_what_subqueries_write() {
    for (n, storage) in STORAGES.iter().enumerate() {
        for seed in 1..=6u64 {
            let mut rng = Rng(seed * 7919 + n as u64);
            let mut s = Session::new(open(seed));
            for t in ["t", "u"] {
                run(
                    &mut s,
                    &format!("CREATE TABLE {t} (k int PRIMARY KEY, g int, v int) {storage}"),
                );
            }
            run(&mut s, "CREATE INDEX t_g ON t (g)");
            run(&mut s, "CREATE TABLE src (k int, g int, d int)");
            for round in 0..12 {
                run(&mut s, "DELETE FROM src");
                let rows = 1 + rng.below(30);
                let null = |rng: &mut Rng, n: u64| match rng.below(9) {
                    0 => "NULL".to_string(),
                    _ => rng.below(n).to_string(),
                };
                for _ in 0..rows {
                    let (k, g, d) = (null(&mut rng, 40), null(&mut rng, 6), rng.below(5));
                    run(&mut s, &format!("INSERT INTO src VALUES ({k}, {g}, {d})"));
                }
                for _ in 0..10 {
                    let (k, g) = (rng.below(40), null(&mut rng, 6));
                    for t in ["t", "u"] {
                        run(
                            &mut s,
                            &format!("INSERT INTO {t} VALUES ({k}, {g}, 0) ON CONFLICT DO NOTHING"),
                        );
                    }
                }
                if round % 3 == 2 {
                    run(&mut s, "ANALYZE");
                }
                let mem = ["64kB", "64MB"][rng.below(2) as usize];
                run(&mut s, &format!("SET work_mem = '{mem}'"));
                let col = ["k", "g"][rng.below(2) as usize];
                let extra = ["", " AND s.d > 1", " AND t.v < s.d + 3"][rng.below(3) as usize];
                let on = format!("s.{col} = t.{col}{extra}");
                let on_u = on.replace("t.", "u.");
                let (did, twin) = match rng.below(4) {
                    0 => (
                        // One value a row, whichever match is taken.
                        format!("UPDATE t SET v = t.v + 1, g = t.g FROM src s WHERE {on}"),
                        format!("UPDATE u SET v = v + 1 WHERE EXISTS (SELECT 1 FROM src s WHERE {on_u})"),
                    ),
                    1 => (
                        format!("DELETE FROM t USING src s WHERE {on}"),
                        format!("DELETE FROM u WHERE EXISTS (SELECT 1 FROM src s WHERE {on_u})"),
                    ),
                    2 => (
                        "MERGE INTO t USING (SELECT k, max(g) AS g, sum(d) AS d FROM src WHERE k IS NOT NULL GROUP BY k) s ON s.k = t.k \
                         WHEN MATCHED THEN UPDATE SET (g, v) = (s.g, t.v + s.d) \
                         WHEN NOT MATCHED THEN INSERT VALUES (s.k, s.g, s.d)"
                            .to_string(),
                        "INSERT INTO u SELECT k, max(g), sum(d) FROM src WHERE k IS NOT NULL GROUP BY k \
                         ON CONFLICT (k) DO UPDATE SET g = excluded.g, v = u.v + excluded.v"
                            .to_string(),
                    ),
                    _ => (
                        "MERGE INTO t USING (SELECT DISTINCT k FROM src) s ON s.k = t.k \
                         WHEN NOT MATCHED BY SOURCE THEN DELETE"
                            .to_string(),
                        "DELETE FROM u WHERE NOT EXISTS (SELECT 1 FROM src s WHERE s.k = u.k)"
                            .to_string(),
                    ),
                };
                run(&mut s, &did);
                run(&mut s, &twin);
                assert_eq!(
                    run(&mut s, "SELECT * FROM t"),
                    run(&mut s, "SELECT * FROM u"),
                    "storage {storage:?} seed {seed} round {round} work_mem {mem}: {did}"
                );
                // The index says what the table does.
                assert_eq!(
                    run(&mut s, "SELECT k FROM t WHERE g = 3"),
                    run(&mut s, "SELECT k FROM u WHERE g = 3"),
                    "the index after {did}"
                );
            }
        }
    }
}

/// How the rows are found: by the key for a few source rows, by a scan
/// and a hash table for many.
#[test]
fn few_rows_are_looked_up_many_are_hashed() {
    let mut s = Session::new(open(1));
    run(&mut s, "CREATE TABLE t (k int PRIMARY KEY, v int)");
    run(
        &mut s,
        "INSERT INTO t SELECT i, i FROM generate_series(1, 5000) i",
    );
    run(&mut s, "CREATE TABLE few (k int)");
    run(&mut s, "INSERT INTO few VALUES (7), (9)");
    run(&mut s, "CREATE TABLE many (k int)");
    run(
        &mut s,
        "INSERT INTO many SELECT i FROM generate_series(1, 5000) i",
    );
    run(&mut s, "ANALYZE");
    let mut plan = |sql: &str| match s.execute(sql).unwrap().pop() {
        Some(Output::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r[0].render())
            .collect::<Vec<_>>()
            .join("\n"),
        o => panic!("{o:?}"),
    };
    let p = plan("EXPLAIN UPDATE t SET v = 0 FROM few WHERE few.k = t.k");
    assert!(p.contains("looked up by each source row"), "{p}");
    let p = plan("EXPLAIN UPDATE t SET v = 0 FROM many WHERE many.k = t.k");
    assert!(p.contains("hash table"), "{p}");
    let p = plan("EXPLAIN DELETE FROM t USING few WHERE few.k < t.k - 4990");
    assert!(p.contains("compared with"), "{p}");
    let p = plan("EXPLAIN MERGE INTO t USING few ON few.k = t.k WHEN MATCHED THEN DELETE");
    assert!(p.starts_with("Merge on t"), "{p}");
    // Nothing ran.
    assert_eq!(
        run(&mut s, "SELECT count(*), sum(v) FROM t"),
        ["5000|12502500"]
    );
}

/// Row policies: what is not seen is not matched, what may not be written
/// refuses; `MERGE` says so instead of passing over it.
#[test]
fn policies_hold() {
    let mut s = Session::new(open(2));
    for sql in [
        "CREATE TABLE docs (id int PRIMARY KEY, tenant text, v int)",
        "INSERT INTO docs VALUES (1, 'a', 0), (2, 'b', 0), (3, 'a', 0)",
        "CREATE TABLE src (id int, v int)",
        "INSERT INTO src VALUES (1, 10), (2, 20), (9, 90)",
        "CREATE ROLE app",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON docs TO app",
        "GRANT SELECT ON src TO app",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON docs TO app USING (tenant = 'a')",
        "SET ROLE app",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(
        run(
            &mut s,
            "UPDATE docs SET v = src.v FROM src WHERE src.id = docs.id RETURNING docs.id"
        ),
        ["1"]
    );
    // An error of the condition's (row 2's) tells nothing of a hidden
    // row; row 3 matches.
    assert_eq!(
        outcome(
            &mut s,
            "UPDATE docs SET v = 1 FROM src WHERE 1 / (docs.id - 2) = src.id"
        ),
        Ok(vec![])
    );
    assert_eq!(
        outcome(
            &mut s,
            "UPDATE docs SET tenant = 'b' FROM src WHERE src.id = docs.id"
        ),
        Err("42501".into())
    );
    assert_eq!(
        run(
            &mut s,
            "DELETE FROM docs USING src WHERE src.id = docs.id RETURNING docs.id"
        ),
        ["1"]
    );
    // Row 2 is there, unseen: not matched, so inserted — and refused.
    let merge = |v: &str| {
        format!(
            "MERGE INTO docs USING src ON src.id = docs.id WHEN MATCHED THEN UPDATE SET v = src.v \
             WHEN NOT MATCHED AND src.id > {v} THEN INSERT VALUES (src.id, 'a', src.v)"
        )
    };
    assert_eq!(outcome(&mut s, &merge("1")), Err("23505".into()));
    run(&mut s, &merge("2"));
    assert_eq!(
        outcome(
            &mut s,
            "MERGE INTO docs USING src ON false WHEN NOT MATCHED THEN INSERT VALUES (src.id + 100, 'b', 1)"
        ),
        Err("42501".into())
    );
    run(&mut s, "RESET ROLE");
    // Seen, but not to be changed.
    run(&mut s, "DROP POLICY mine ON docs");
    run(
        &mut s,
        "CREATE POLICY see ON docs FOR SELECT TO app USING (true)",
    );
    run(
        &mut s,
        "CREATE POLICY change ON docs FOR UPDATE TO app USING (tenant = 'a')",
    );
    run(&mut s, "SET ROLE app");
    assert_eq!(
        run(
            &mut s,
            "UPDATE docs SET v = 5 FROM src WHERE src.id = docs.id RETURNING docs.id"
        ),
        ["9"]
    );
    assert_eq!(
        outcome(
            &mut s,
            "MERGE INTO docs USING src ON src.id = docs.id WHEN MATCHED THEN UPDATE SET v = 6"
        ),
        Err("42501".into())
    );
    run(&mut s, "RESET ROLE");
    assert_eq!(
        run(&mut s, "SELECT * FROM docs"),
        ["2|b|0", "3|a|1", "9|a|5"]
    );
}

/// Each action's privilege, and `SELECT` on what is read.
#[test]
fn privileges_are_asked_for() {
    let mut s = Session::new(open(3));
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, v int)",
        "CREATE TABLE src (id int, v int)",
        "INSERT INTO t VALUES (1, 1)",
        "INSERT INTO src VALUES (1, 2), (3, 4)",
        "CREATE ROLE app",
    ] {
        run(&mut s, sql);
    }
    let cases = [
        (
            "UPDATE t SET v = src.v FROM src WHERE src.id = t.id",
            &["UPDATE (v) ON t", "SELECT ON t", "SELECT ON src"][..],
        ),
        (
            "DELETE FROM t USING src WHERE src.id = t.id AND false",
            &["DELETE ON t", "SELECT ON t", "SELECT ON src"],
        ),
        (
            "MERGE INTO t USING src ON src.id = t.id WHEN MATCHED AND false THEN DELETE \
             WHEN MATCHED THEN UPDATE SET v = 1 WHEN NOT MATCHED AND false THEN INSERT (id) VALUES (src.id)",
            &[
                "DELETE ON t",
                "UPDATE (v) ON t",
                "INSERT (id) ON t",
                "SELECT ON t",
                "SELECT ON src",
            ],
        ),
    ];
    for (sql, needs) in cases {
        for missing in 0..=needs.len() {
            for (i, need) in needs.iter().enumerate() {
                if i != missing {
                    run(&mut s, &format!("GRANT {need} TO app"));
                }
            }
            run(&mut s, "SET ROLE app");
            let got = outcome(&mut s, sql);
            run(&mut s, "RESET ROLE");
            match needs.get(missing) {
                None => assert_eq!(got, Ok(vec![]), "{sql}"),
                Some(m) => assert_eq!(got, Err("42501".into()), "{sql} without {m}"),
            }
            for need in needs {
                run(&mut s, &format!("REVOKE {need} FROM app"));
            }
        }
    }
}

/// A read-only session refuses each; a table's own statement runs in a
/// transaction and goes with it.
#[test]
fn read_only_and_rolled_back() {
    let mut s = Session::new(open(4));
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    run(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    let all = [
        "UPDATE t SET v = 0 FROM (VALUES (1)) s(id) WHERE s.id = t.id",
        "DELETE FROM t USING (VALUES (1)) s(id) WHERE s.id = t.id",
        "MERGE INTO t USING (VALUES (1), (5)) s(id) ON s.id = t.id WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (s.id, 0)",
    ];
    for sql in all {
        run(&mut s, "SET default_transaction_read_only = on");
        assert_eq!(outcome(&mut s, sql), Err("25006".into()), "{sql}");
        run(&mut s, "SET default_transaction_read_only = off");
        run(&mut s, "BEGIN");
        run(&mut s, sql);
        assert_ne!(run(&mut s, "SELECT * FROM t"), ["1|1", "2|2"], "{sql}");
        run(&mut s, "ROLLBACK");
        assert_eq!(run(&mut s, "SELECT * FROM t"), ["1|1", "2|2"], "{sql}");
    }
}

/// Parameters take their columns' types; what comes back is described
/// before it runs.
#[test]
fn prepared_and_described() {
    let mut s = Session::new(open(5));
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, name text, at date)",
    );
    run(&mut s, "INSERT INTO t VALUES (1, 'a', NULL)");
    let sql = "MERGE INTO t USING (SELECT $1::int AS id) s ON s.id = t.id \
               WHEN MATCHED THEN UPDATE SET at = $2 \
               WHEN NOT MATCHED THEN INSERT (id, at, name) VALUES (s.id, $2, $3) \
               RETURNING merge_action(), t.id, t.at AS day";
    let stmt = nucleus_sql::parser::parse_one(sql).unwrap();
    let (params, columns) = s.describe(&stmt, Some(sql)).unwrap();
    let params: Vec<String> = params.iter().map(|t| t.unwrap().to_string()).collect();
    assert_eq!(params, ["integer", "date", "text"]);
    let cols: Vec<String> = columns
        .as_ref()
        .unwrap()
        .iter()
        .map(|c| format!("{} {}", c.name, c.ty))
        .collect();
    assert_eq!(cols, ["merge_action text", "id integer", "day date"]);
    for (id, action) in [(1, "UPDATE"), (2, "INSERT")] {
        let params = [
            Value::Int(id),
            Value::Text("2026-12-26".into()),
            Value::Text("n".into()),
        ];
        match s.run(&stmt, &params).unwrap() {
            Output::Rows { rows, .. } => assert_eq!(
                rows[0].iter().map(Value::render).collect::<Vec<_>>(),
                [action, &id.to_string(), "2026-12-26"]
            ),
            o => panic!("{o:?}"),
        }
    }
}
