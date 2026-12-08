// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Live queries over one table's rows (PLAN.md §M16.6 S4): after a
//! commit, the rows it wrote are read and run through the query's
//! filters, policies and projection — not the whole query — where the
//! commit is known key by key; else, and for other queries, it runs whole.
//! Each batch is the result at its commit either way.  The runs are
//! counted by the process's metrics: one test at a time.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use nucleus_kv::{Database, Kv, Options, WRITTEN_KEYS};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::metrics::{LIVE_APPLIED, LIVE_RUNS};
use nucleus_sql::{Output, Session, Value};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(11)),
            Path::new("/db"),
            Options {
                history: 1_000_000,
                ..Options::default()
            },
        )
        .unwrap(),
    )
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    }
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap();
}

/// Whole runs and applied runs since `from`.
fn since(from: (u64, u64)) -> (u64, u64) {
    (LIVE_RUNS.get() - from.0, LIVE_APPLIED.get() - from.1)
}

fn now() -> (u64, u64) {
    (LIVE_RUNS.get(), LIVE_APPLIED.get())
}

type Multiset = BTreeMap<Vec<String>, i64>;

fn add(state: &mut Multiset, row: &[Value], d: i64) {
    let k: Vec<String> = row.iter().map(Value::render).collect();
    let e = state.entry(k.clone()).or_default();
    *e += d;
    assert!(*e >= 0, "a row taken out it did not hold: {k:?}");
    if *e == 0 {
        state.remove(&k);
    }
}

/// The subscription's result kept by its batches, checked against the
/// query at each batch's commit.
struct Kept {
    q: String,
    state: Multiset,
}

impl Kept {
    fn new(s: &mut Session, name: &str, q: &str) -> Kept {
        let mut state = Multiset::new();
        for r in rows(s, &format!("SUBSCRIBE {name} AS {q}")) {
            add(&mut state, &r[2..], 1);
        }
        Kept {
            q: q.to_string(),
            state,
        }
    }

    /// The next batch applied and checked; its size.
    fn next(&mut self, s: &mut Session, check: &mut Session, name: &str) -> usize {
        let got = rows(s, &format!("CHANGES {name} WAIT 20"));
        if let Some(Value::Int(ts)) = got.first().map(|r| r[0].clone()) {
            for r in &got {
                let Value::Int(d) = r[1] else { panic!() };
                add(&mut self.state, &r[2..], d);
            }
            let mut at = Multiset::new();
            let q = self
                .q
                .replacen(" FROM t", &format!(" FROM t AS OF COMMIT {ts}"), 1);
            for r in rows(check, &q) {
                add(&mut at, &r, 1);
            }
            assert_eq!(self.state, at, "{} at commit {ts}", self.q);
        }
        got.len()
    }
}

/// A small generator, the same sequence each run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

#[test]
fn a_filter_and_projection_follow_each_commit_s_rows() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv.clone());
    let mut check = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int, v text, big text); \
         CREATE INDEX t_g ON t (g); \
         INSERT INTO t SELECT x, x % 5, 'v' || x, NULL FROM generate_series(1, 60) x",
    );
    let queries = [
        "SELECT v, g * 10 AS g10 FROM t WHERE g IN (1, 3)",
        "SELECT * FROM t",
        "SELECT id, length(big) FROM t WHERE g = 2",
        "SELECT g FROM t WHERE v LIKE 'v1%' ORDER BY g",
    ];
    let mut kept: Vec<Kept> = queries
        .iter()
        .enumerate()
        .map(|(i, q)| Kept::new(&mut s, &format!("q{i}"), q))
        .collect();
    let at = now();
    let mut rng = Lcg(5);
    let mut next_id = 1000;
    for round in 0..60 {
        // One to four commits, each of one to five writes.
        for _ in 0..=rng.below(4) {
            let mut sql = String::from("BEGIN; ");
            for _ in 0..=rng.below(5) {
                let id = 1 + rng.below(80);
                sql += &match rng.below(6) {
                    0 => {
                        next_id += 1;
                        format!(
                            "INSERT INTO t VALUES ({next_id}, {}, 'n{next_id}', NULL); ",
                            rng.below(5)
                        )
                    }
                    1 => format!("DELETE FROM t WHERE id = {id}; "),
                    2 => format!("UPDATE t SET g = {} WHERE id = {id}; ", rng.below(5)),
                    // The key itself changed.
                    3 => {
                        next_id += 1;
                        format!("UPDATE t SET id = {next_id} WHERE id = {id}; ")
                    }
                    // A value stored out of line.
                    4 => format!(
                        "UPDATE t SET big = repeat('x', {}) WHERE id = {id}; ",
                        20_000 + round
                    ),
                    _ => format!("UPDATE t SET v = 'u{round}' WHERE id = {id}; "),
                };
            }
            run(&mut w, &(sql + "COMMIT"));
        }
        for (i, k) in kept.iter_mut().enumerate() {
            k.next(&mut s, &mut check, &format!("q{i}"));
        }
    }
    let (whole, applied) = since(at);
    assert_eq!(whole, 0, "no run whole");
    assert!(applied >= 4 * 50, "{applied}");
}

#[test]
fn other_queries_run_whole() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv.clone());
    let mut check = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int, v text); \
         CREATE TABLE u (g int PRIMARY KEY, name text); \
         CREATE TABLE nokey (g int, v text); \
         CREATE TABLE docs (id int PRIMARY KEY, body text); \
         CREATE INDEX docs_body ON docs USING text (body); \
         INSERT INTO docs VALUES (1, 'red apple'), (2, 'green pear'), (3, 'red pear'); \
         INSERT INTO t SELECT x, x % 4, 'v' || (x % 7) FROM generate_series(1, 40) x; \
         INSERT INTO u VALUES (0, 'zero'), (1, 'one'), (2, 'two'), (3, 'three')",
    );
    for q in [
        "SELECT g, count(*) FROM t GROUP BY g",
        "SELECT DISTINCT v FROM t",
        "SELECT id FROM t ORDER BY id LIMIT 5",
        "SELECT t.id, u.name FROM t JOIN u ON u.g = t.g WHERE t.id < 10",
        "SELECT id FROM t WHERE g = (SELECT min(g) FROM u)",
        "SELECT id, row_number() OVER (ORDER BY id) FROM t WHERE g = 1",
    ] {
        let mut k = Kept::new(&mut s, "q", q);
        let at = now();
        run(
            &mut w,
            "UPDATE t SET g = (g + 1) % 4, v = v || 'x' WHERE id % 3 = 0",
        );
        run(&mut w, "DELETE FROM t WHERE id = (SELECT min(id) FROM t)");
        k.next(&mut s, &mut check, "q");
        let (whole, applied) = since(at);
        assert_eq!((whole > 0, applied), (true, 0), "{q}");
        run(&mut s, "UNSUBSCRIBE q");
    }
    // Rows a text index finds: its condition is not in the scan's filter.
    let mut k = Kept::new(&mut s, "q", "SELECT id FROM docs WHERE body @@ 'red'");
    let at = now();
    run(
        &mut w,
        "INSERT INTO docs VALUES (4, 'blue plum'), (5, 'red plum')",
    );
    assert_eq!(k.next(&mut s, &mut check, "q"), 1);
    assert_eq!(since(at), (1, 0));
    run(&mut s, "UNSUBSCRIBE q");
    // A table without a primary key.
    let mut k = Kept::new(&mut s, "q", "SELECT g FROM nokey WHERE g > 1");
    let at = now();
    run(
        &mut w,
        "INSERT INTO nokey VALUES (2, 'a'), (3, 'b'), (1, 'c')",
    );
    let got = rows(&mut s, "CHANGES q WAIT 1000");
    assert_eq!(got.len(), 2);
    assert_eq!(since(at), (1, 0));
    k.state.clear();
}

#[test]
fn a_commit_not_known_key_by_key_runs_it_whole() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv.clone());
    let mut check = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int, v text); \
         INSERT INTO t SELECT x, x % 4, 'v' || x FROM generate_series(1, 40) x",
    );
    let q = "SELECT id, v FROM t WHERE g = 1";
    let mut k = Kept::new(&mut s, "q", q);
    // A commit known key by key: applied.
    let at = now();
    run(&mut w, "UPDATE t SET v = 'a' WHERE id = 5");
    assert_eq!(k.next(&mut s, &mut check, "q"), 2);
    assert_eq!(since(at), (0, 1));
    // More keys than a watch keeps: whole, then applied again.
    let at = now();
    run(
        &mut w,
        &format!(
            "INSERT INTO t SELECT x, x % 4, 'b' FROM generate_series(100, {})  x",
            100 + WRITTEN_KEYS
        ),
    );
    assert!(k.next(&mut s, &mut check, "q") > 1000);
    assert_eq!(since(at), (1, 0));
    let at = now();
    run(&mut w, "DELETE FROM t WHERE id = 9");
    assert_eq!(k.next(&mut s, &mut check, "q"), 1);
    assert_eq!(since(at), (0, 1));
    // The catalog changed (an index, a column): whole, then applied.
    let at = now();
    run(&mut w, "CREATE INDEX t_v ON t (v)");
    run(&mut w, "ALTER TABLE t ADD COLUMN extra int");
    run(&mut w, "UPDATE t SET v = 'c' WHERE id = 13");
    k.next(&mut s, &mut check, "q");
    assert_eq!(since(at).0, 1);
    let at = now();
    run(&mut w, "UPDATE t SET v = 'd', extra = 1 WHERE id = 13");
    assert_eq!(k.next(&mut s, &mut check, "q"), 2);
    assert_eq!(since(at), (0, 1));
    // A commit it does not see: no batch, and no row read.
    let at = now();
    run(&mut w, "UPDATE t SET v = 'e' WHERE id = 2");
    assert_eq!(k.next(&mut s, &mut check, "q"), 0);
    assert_eq!(since(at), (0, 1));
    // The table made again under its name: whole, its rows watched anew.
    run(&mut w, "DROP TABLE t");
    assert_eq!(
        s.execute("CHANGES q WAIT 1000")
            .unwrap_err()
            .code
            .to_string(),
        "42P01"
    );
    run(&mut w, "CREATE TABLE t (id int PRIMARY KEY, g int, v text)");
    let mut k = Kept::new(&mut s, "q", q);
    let at = now();
    run(&mut w, "INSERT INTO t VALUES (1, 1, 'new')");
    assert_eq!(k.next(&mut s, &mut check, "q"), 1);
    assert_eq!(since(at), (0, 1));
}

/// Rows applied past the most a result may hold end the subscription, as
/// a run whole does.
#[test]
fn rows_applied_past_the_limit_end_it() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv.clone());
    let most = nucleus_sql::live::ROWS as i64;
    run(
        &mut w,
        &format!(
            "CREATE TABLE t (id int PRIMARY KEY, g int); \
             INSERT INTO t SELECT x, 1 FROM generate_series(1, {}) x",
            most - 1
        ),
    );
    assert_eq!(
        rows(&mut s, "SUBSCRIBE q AS SELECT id FROM t WHERE g = 1").len() as i64,
        most - 1
    );
    let at = now();
    run(&mut w, &format!("INSERT INTO t VALUES ({most}, 1)"));
    assert_eq!(rows(&mut s, "CHANGES q WAIT 1000").len(), 1);
    run(
        &mut w,
        &format!("INSERT INTO t VALUES ({}, 1), ({}, 2)", most + 1, most + 2),
    );
    assert_eq!(
        s.execute("CHANGES q WAIT 1000")
            .unwrap_err()
            .code
            .to_string(),
        "54000"
    );
    assert_eq!(since(at), (0, 2));
    assert_eq!(
        s.execute("CHANGES q").unwrap_err().code.to_string(),
        "42704"
    );
}
