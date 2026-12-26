// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Partial indexes (PLAN.md §M30 A1) against twins without one: random
//! writes and queries over every storage, the consistency check after
//! them, plans that take the index where the condition implies its
//! predicate and only there, builds online, and its definition kept.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_platform::sim::SimPlatform;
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

fn outcome(s: &mut Session, sql: &str) -> Result<Vec<Vec<String>>, String> {
    match s.execute(sql) {
        Ok(mut out) => match out.pop() {
            Some(Output::Rows { rows, .. }) => Ok(rows
                .iter()
                .map(|r| r.iter().map(|v| v.render()).collect())
                .collect()),
            _ => Ok(Vec::new()),
        },
        Err(e) => Err(e.code.to_string()),
    }
}

fn run(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    outcome(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn check(kv: &Arc<dyn Kv>, s: &Session, what: &str) {
    let txn = kv.begin(TxnOptions::read_only()).unwrap();
    let problems = nucleus_sql::check::check(&*txn, s.registry()).unwrap();
    assert!(problems.is_empty(), "{what}: {problems:#?}");
}

fn plan(s: &mut Session, sql: &str) -> String {
    run(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// Random writes to a table with partial indexes and to its twin with
/// none, the same queries of both.
#[test]
fn as_a_twin_without_them() {
    for (seed, storage) in STORAGES.iter().enumerate() {
        let kv = open(seed as u64);
        let mut s = Session::new(Arc::clone(&kv));
        for t in ["a", "b"] {
            run(
                &mut s,
                &format!(
                    "CREATE TABLE {t} (id int PRIMARY KEY, k int, v int, gone date, f boolean) {storage}"
                ),
            );
        }
        for i in [
            "CREATE INDEX a_live ON a (k) WHERE gone IS NULL",
            "CREATE INDEX a_high ON a (v, k) WHERE k >= 10",
            "CREATE INDEX a_f ON a (v) WHERE f",
            "CREATE INDEX a_some ON a (id) WHERE k IN (1, 2, 3)",
            "CREATE INDEX a_set ON a (k) WHERE v IS NOT NULL",
            "CREATE INDEX a_expr ON a ((k + v)) WHERE k < 5 OR f",
        ] {
            run(&mut s, i);
        }
        let mut r = Rng(seed as u64 + 7);
        let value = |r: &mut Rng, n| match r.below(6) {
            0 => "NULL".to_string(),
            _ => r.below(n).to_string(),
        };
        let conditions = |r: &mut Rng| -> String {
            let n = r.below(20);
            let one = |r: &mut Rng| match r.below(14) {
                0 => "gone IS NULL".to_string(),
                1 => "gone IS NOT NULL".into(),
                2 => format!("k = {}", r.below(20)),
                3 => format!("k > {}", r.below(20)),
                4 => format!("k >= {}", r.below(20)),
                5 => format!("{} > k", r.below(20)),
                6 => "f".into(),
                7 => "NOT f".into(),
                8 => "f = true".into(),
                9 => format!("k IN ({}, {n})", r.below(5)),
                10 => format!("v = {}", r.below(20)),
                11 => format!("v < {}", r.below(20)),
                12 => format!("k + v = {}", r.below(30)),
                _ => format!("id < {}", r.below(300)),
            };
            let mut c = one(r);
            for _ in 0..r.below(3) {
                c = format!("{c} AND {}", one(r));
            }
            c
        };
        for step in 0..900 {
            let id = r.below(300);
            let (k, v) = (value(&mut r, 20), value(&mut r, 20));
            let gone = ["NULL", "'2026-01-01'"][r.below(2) as usize];
            let f = ["true", "false", "NULL"][r.below(3) as usize];
            let write = match r.below(8) {
                0..=3 => format!(
                    "INSERT INTO $t VALUES ({id}, {k}, {v}, {gone}, {f}) ON CONFLICT (id) DO UPDATE SET k = excluded.k, gone = excluded.gone"
                ),
                4 => format!(
                    "UPDATE $t SET gone = {gone}, f = {f} WHERE {}",
                    conditions(&mut r)
                ),
                5 => format!("UPDATE $t SET k = {k} WHERE id = {id}"),
                6 => format!("DELETE FROM $t WHERE id = {id}"),
                _ => format!(
                    "UPDATE $t SET v = {v} WHERE {} AND id < 100",
                    conditions(&mut r)
                ),
            };
            let (x, y) = (
                outcome(&mut s, &write.replace("$t", "a")),
                outcome(&mut s, &write.replace("$t", "b")),
            );
            assert_eq!(x, y, "{storage} {write}");
            // Without statistics, then with.
            if step == 300 || step == 600 {
                run(&mut s, "ANALYZE a");
            }
            let c = conditions(&mut r);
            let q = format!("SELECT * FROM $t WHERE {c} ORDER BY id");
            assert_eq!(
                run(&mut s, &q.replace("$t", "a")),
                run(&mut s, &q.replace("$t", "b")),
                "{storage} step {step}: {c}\n{}",
                plan(&mut s, &q.replace("$t", "a"))
            );
        }
        check(&kv, &s, storage);
    }
}

/// The plans that may take a partial index, and those that must not.
#[test]
fn taken_where_implied() {
    let kv = open(1);
    let mut s = Session::new(kv);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, k int, state text)",
    );
    run(
        &mut s,
        "INSERT INTO t SELECT g, g % 500, CASE WHEN g % 200 = 0 THEN 'new' ELSE 'old' END FROM generate_series(1, 20000) AS g",
    );
    run(&mut s, "CREATE INDEX t_new ON t (k) WHERE state = 'new'");
    for analyzed in [false, true] {
        if analyzed {
            run(&mut s, "ANALYZE t");
        }
        let p = plan(&mut s, "SELECT * FROM t WHERE state = 'new' AND k = 200");
        assert!(p.contains("t_new"), "{p}");
        for q in [
            "SELECT * FROM t WHERE k = 200",
            "SELECT * FROM t WHERE state = 'old' AND k = 200",
            "SELECT * FROM t WHERE state <> 'new' AND k = 200",
            "SELECT * FROM t WHERE (state = 'new' OR k = 3) AND k = 200",
        ] {
            let p = plan(&mut s, q);
            assert!(!p.contains("t_new"), "{q}: {p}");
        }
    }
    // Whole, where its predicate is all that is asked.
    let p = plan(&mut s, "SELECT id FROM t WHERE state = 'new'");
    assert!(p.contains("t_new"), "{p}");
    assert_eq!(
        run(&mut s, "SELECT count(*) FROM t WHERE state = 'new'"),
        [["100"]]
    );
}

/// Built online among writes, and by a transaction: the same entries.
#[test]
fn built_online() {
    let kv = open(2);
    let mut s = Session::new(Arc::clone(&kv));
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, k int, gone boolean)",
    );
    run(
        &mut s,
        "INSERT INTO t SELECT g, g % 3000, g > 3000 FROM generate_series(1, 6000) AS g",
    );
    let stmt =
        nucleus_sql::parser::parse("CREATE UNIQUE INDEX CONCURRENTLY t_k ON t (k) WHERE NOT gone")
            .unwrap()
            .remove(0);
    let mut w = Session::new(Arc::clone(&kv));
    let mut n = 10_000;
    let reg = s.registry().clone();
    nucleus_sql::online_index::create_watched(&kv, &reg, &stmt, false, &mut |_| {
        // A few only: rows added past the end at every part would keep the
        // build from ending.
        if n >= 10_010 {
            return;
        }
        n += 1;
        run(&mut w, &format!("INSERT INTO t VALUES ({n}, {n}, false)"));
        run(&mut w, &format!("INSERT INTO t VALUES (-{n}, {n}, true)"));
        run(
            &mut w,
            &format!("UPDATE t SET gone = true WHERE id = {}", n - 9_990),
        );
        run(&mut w, &format!("DELETE FROM t WHERE id = {}", n - 9_000));
    })
    .unwrap();
    check(&kv, &s, "built online");
    assert_eq!(
        outcome(&mut s, "INSERT INTO t VALUES (-1, 2500, false)"),
        Err("23505".into())
    );
    run(&mut s, "INSERT INTO t VALUES (-1, 2500, true)");
    // Duplicates among its rows refuse a build online too.
    assert_eq!(
        outcome(
            &mut s,
            "CREATE UNIQUE INDEX CONCURRENTLY t_all ON t (k) WHERE id <> 0"
        ),
        Err("23505".into())
    );
    check(&kv, &s, "refused");
}

/// Its definition: shown, and enough to make it again.
#[test]
fn its_definition() {
    let kv = open(3);
    let mut s = Session::new(kv);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, k int, gone date)",
    );
    run(
        &mut s,
        "CREATE UNIQUE INDEX t_k ON t (k) WHERE gone IS NULL AND k > 0",
    );
    assert_eq!(
        run(
            &mut s,
            "SELECT definition FROM nc_catalog.definitions WHERE name = 't_k'"
        ),
        [["CREATE UNIQUE INDEX t_k ON t (k) WHERE gone IS NULL AND k > 0"]]
    );
    assert_eq!(
        run(
            &mut s,
            "SELECT predicate FROM nc_catalog.indexes WHERE table_name = 't' ORDER BY index_id"
        ),
        [["NULL"], ["gone IS NULL AND k > 0"]]
    );
    run(&mut s, "ALTER TABLE t RENAME COLUMN gone TO \"Left At\"");
    assert_eq!(
        run(
            &mut s,
            "SELECT predicate FROM nc_catalog.indexes WHERE name = 't_k'"
        ),
        [["\"Left At\" IS NULL AND k > 0"]]
    );
}

/// A partitioned table's reaches its partitions.
#[test]
fn of_a_partitioned_table() {
    let kv = open(4);
    let mut s = Session::new(Arc::clone(&kv));
    run(
        &mut s,
        "CREATE TABLE t (id int, k int, gone boolean, PRIMARY KEY (id)) PARTITION BY RANGE (id)",
    );
    run(
        &mut s,
        "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (100)",
    );
    run(
        &mut s,
        "CREATE UNIQUE INDEX t_u ON t (id, k) WHERE NOT gone",
    );
    run(&mut s, "CREATE INDEX t_k ON t (k) WHERE NOT gone");
    run(
        &mut s,
        "CREATE TABLE t2 PARTITION OF t FOR VALUES FROM (100) TO (200)",
    );
    run(
        &mut s,
        "INSERT INTO t SELECT g, g % 10, g % 3 = 0 FROM generate_series(0, 199) AS g",
    );
    assert_eq!(
        run(&mut s, "SELECT count(*) FROM t WHERE NOT gone AND k = 4"),
        [["14"]]
    );
    assert_eq!(
        outcome(&mut s, "CREATE UNIQUE INDEX t_bad ON t (k) WHERE NOT gone"),
        Err("0A000".into())
    );
    check(&kv, &s, "partitioned");
}
