// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The vectorized executor (PLAN.md §M14.20 V2) against the row-at-a-time
//! one: every statement gives the same rows — or the same error — with
//! `batch_size` 0 (rows), 3 (batch boundaries everywhere) and the default.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Rng, SplitMix64};
use nucleus_sql::{Output, Session};

fn session(db: &Database, batch: usize) -> Session {
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    let mut s = Session::new(kv);
    s.execute(&format!("SET batch_size = {batch}")).unwrap();
    s
}

/// A statement's rows (rendered) or its error code and message.
fn outcome(s: &mut Session, sql: &str) -> Result<Vec<Vec<String>>, String> {
    match s.execute(sql) {
        Ok(mut out) => match out.pop() {
            Some(Output::Rows { rows, .. }) => Ok(rows
                .iter()
                .map(|r| r.iter().map(|v| v.render()).collect())
                .collect()),
            other => panic!("{sql}: {other:?}"),
        },
        Err(e) => Err(format!("{} {}", e.code, e.message)),
    }
}

/// Checks that `queries` agree across batch sizes; returns how many failed
/// (the same way in each).
fn agree(db: &Database, queries: &[String]) -> usize {
    let mut sessions: Vec<Session> = [0, 3, 1024].iter().map(|&b| session(db, b)).collect();
    let mut errors = 0;
    for q in queries {
        let want = outcome(&mut sessions[0], q);
        for (s, b) in sessions.iter_mut().zip([0, 3, 1024]).skip(1) {
            assert_eq!(outcome(s, q), want, "batch_size {b}: {q}");
        }
        errors += usize::from(want.is_err());
    }
    errors
}

fn database() -> Database {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(5)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 0);
    s.execute(
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy'); \
         CREATE TABLE t (id INT PRIMARY KEY, a INT, b BIGINT, f FLOAT, r REAL, ok BOOL, \
           s TEXT, n NUMERIC, d DATE, m mood, big TEXT); \
         INSERT INTO t SELECT i, \
           CASE WHEN i % 11 = 0 THEN NULL ELSE i % 23 - 11 END, \
           i::bigint * 7919 % 1000003, \
           CASE WHEN i % 13 = 0 THEN NULL ELSE (i % 50) / 7.0 END, \
           (i % 9)::real / 4, \
           CASE WHEN i % 5 = 0 THEN NULL ELSE i % 3 = 0 END, \
           'name ' || (i % 37), (i % 101) / 3.0, DATE '2026-01-01' + i % 400, \
           (ARRAY['sad', 'ok', 'happy'])[1 + i % 3]::mood, \
           CASE WHEN i % 500 = 0 THEN repeat('x', 20000) END \
           FROM generate_series(1, 3000) i",
    )
    .unwrap();
    db
}

#[test]
fn chosen_queries_agree() {
    let db = database();
    let queries: Vec<String> = [
        "SELECT * FROM t WHERE a > 3 ORDER BY id",
        "SELECT id, a + b, a * 2 - 1, b / 7, b % 5, -a FROM t WHERE ok ORDER BY id",
        "SELECT id, f * a, f + 1, f / 2, a < f, f = 2 FROM t WHERE f > 3.5 ORDER BY id",
        "SELECT count(*), count(a), sum(a), sum(b), avg(a), avg(f), min(a), max(b), min(f), \
           max(s), sum(n), avg(n), min(d), max(m), sum(r), string_agg(s, ',') FROM t WHERE id < 200",
        "SELECT a, count(*), sum(b), avg(f), max(s) FROM t GROUP BY a ORDER BY a",
        "SELECT s, m, count(*), sum(a) FROM t GROUP BY s, m ORDER BY s, m",
        "SELECT ok, count(*) FROM t GROUP BY ok ORDER BY ok",
        "SELECT f, count(*) FROM t GROUP BY f ORDER BY f",
        "SELECT a % 3, sum(b) FROM t WHERE a IS NOT NULL GROUP BY a % 3 ORDER BY 1",
        "SELECT count(*) FROM t WHERE a IS NULL OR f IS NULL",
        "SELECT count(*) FROM t WHERE NOT ok AND a BETWEEN -2 AND 5",
        "SELECT id FROM t WHERE s LIKE 'name 1%' AND m = 'ok' ORDER BY id",
        "SELECT id, s FROM t WHERE s = 'name 3' OR s < 'name 10' ORDER BY id",
        "SELECT count(*) FROM t WHERE s LIKE '%7' OR s NOT LIKE '%e 1%'",
        "SELECT count(*) FROM t WHERE s LIKE '%' AND s LIKE 'name 2' AND s LIKE '%me%'",
        "SELECT count(*) FROM t WHERE s LIKE 'name _' OR s ILIKE 'NAME 3%'",
        "SELECT id FROM t WHERE upper(s) LIKE 'NAME 3%' AND upper(s) >= 'NAME 35' ORDER BY id",
        "SELECT count(*) FROM t WHERE s > big OR s = s",
        "SELECT id, d FROM t WHERE d = DATE '2026-02-01' OR d BETWEEN DATE '2026-12-30' AND \
           DATE '2027-01-02' ORDER BY id",
        "SELECT count(*) FROM t WHERE d > now()::date - 1000 AND d + 1 > DATE '2026-03-01'",
        "SELECT d, count(*) FROM t GROUP BY d ORDER BY d LIMIT 5",
        "SELECT s, count(*), min(d), max(d) FROM t GROUP BY s ORDER BY s",
        "SELECT id, length(big) FROM t WHERE big IS NOT NULL ORDER BY id",
        "SELECT id, upper(s), coalesce(a, -100), CASE WHEN a > 0 THEN 'p' ELSE 'n' END \
           FROM t WHERE id % 97 = 1 ORDER BY id",
        "SELECT id, d + 1, n * 2, r * 2 FROM t WHERE d > DATE '2026-12-01' ORDER BY id",
        "SELECT id, (SELECT count(*) FROM t u WHERE u.a = t.a) FROM t WHERE id < 20 ORDER BY id",
        "SELECT sum(a) FROM t WHERE id IN (SELECT id FROM t WHERE b % 2 = 0)",
        "SELECT id FROM t WHERE a = 1 LIMIT 5",
        "SELECT * FROM t WHERE id > 2990",
        "SELECT * FROM t WHERE id > 5000",
        "SELECT count(*), sum(a) FROM t WHERE id > 5000",
        "SELECT a, sum(b) FROM t WHERE id > 5000 GROUP BY a",
        // Integers cast to integer types: a NULL kept, a row a filter
        // dropped not checked, one out of range failing as its cast does.
        "SELECT sum((a + 1)::smallint), sum((a * 2000)::smallint), sum(b::integer),            count((a - 1)::bigint) FROM t",
        "SELECT id, b::smallint FROM t WHERE b < 30000 ORDER BY id",
        "SELECT sum(b::smallint) FROM t WHERE b < 30000",
        // Errors: after the rows before them, and none past a LIMIT.
        "SELECT id, 100 / (id - 50) FROM t WHERE id > 0 ORDER BY id",
        "SELECT id, 100 / (id - 50) FROM t WHERE id > 0 LIMIT 10",
        "SELECT id FROM t WHERE id <> 50 AND 100 / (id - 50) > 1 ORDER BY id",
        "SELECT id FROM t WHERE id = 50 OR 100 / (id - 50) > 1 ORDER BY id",
        "SELECT sum(100 / (id - 50)) FROM t",
        "SELECT a, sum(100 / (id - 50)) FROM t GROUP BY a",
        "SELECT sum(b * 922337203685477) FROM t WHERE id < 3",
        "SELECT id FROM t WHERE s::int > 3",
        "SELECT sum(s) FROM t",
        "SELECT id FROM t WHERE a",
        "SELECT sum(b::smallint) FROM t",
        // A filter first, the other columns decoded for its rows only
        // (§M14.33 R3, late materialization): on an enum, a decimal, a
        // long value stored out of line, text; failing on some rows.
        "SELECT * FROM t WHERE m = 'ok' AND id % 7 = 0 ORDER BY id",
        "SELECT id, big, s FROM t WHERE n > 30 ORDER BY id",
        "SELECT id, s, m, n FROM t WHERE big IS NOT NULL ORDER BY id",
        "SELECT id, length(big), f FROM t WHERE s LIKE '%7' ORDER BY id LIMIT 20",
        "SELECT * FROM t WHERE 100 / a > 40 ORDER BY id",
        "SELECT * FROM t WHERE 1000 / (id - 2900) > 3 ORDER BY id",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    assert_eq!(agree(&db, &queries), 10, "the error cases fail");
}

#[test]
fn integer_sums_overflow_only_when_the_result_does() {
    let db = database();
    let mut s = session(&db, 0);
    s.execute(
        "CREATE TABLE big (id INT PRIMARY KEY, x BIGINT); \
         INSERT INTO big VALUES (1, 9000000000000000000), (2, 9000000000000000000), \
           (3, -9000000000000000000)",
    )
    .unwrap();
    let q = [
        "SELECT sum(x), avg(x) FROM big".to_string(),
        "SELECT sum(x) FROM big WHERE id < 3".to_string(),
    ];
    assert_eq!(agree(&db, &q), 1);
    assert_eq!(
        outcome(&mut s, &q[0]),
        Ok(vec![vec![
            "9000000000000000000".into(),
            "3000000000000000000".into()
        ]])
    );
}

#[test]
fn groups_past_work_mem_agree() {
    let db = database();
    let mut sessions: Vec<Session> = [0, 3, 1024].iter().map(|&b| session(&db, b)).collect();
    let q = "SELECT b % 2000, count(*), sum(a), max(s) FROM t GROUP BY b % 2000";
    let mut want = None;
    for s in &mut sessions {
        s.execute("SET work_mem = '64kB'").unwrap();
        let mut got = outcome(s, q).unwrap();
        got.sort();
        assert_eq!(*want.get_or_insert_with(|| got.clone()), got);
    }
}

/// A join that multiplies its rows (many to many) gives them a part of a
/// batch at a time — a batch's left rows whose matches pass a few batches
/// wait for the next step — and a parallel one whose morsel's rows pass
/// its share of work_mem goes on as they are read: the rows, their order
/// and the first error of the row-at-a-time join, never a batch's or a
/// morsel's matches held at once (a self-join of 60,000 rows on 12 values
/// held 1.8 GB).
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn joins_that_multiply_their_rows_give_them_a_part_at_a_time() {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(41)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE m (id INT PRIMARY KEY, k INT, v TEXT); \
         INSERT INTO m SELECT i, CASE WHEN i % 97 = 0 THEN NULL ELSE i % 6 END, 'v' || i \
           FROM generate_series(1, 40000) i; \
         CREATE TABLE few (k INT, w INT); \
         INSERT INTO few SELECT i % 4, i FROM generate_series(1, 200) i",
    )
    .unwrap();
    let queries = [
        // Inner, the rows themselves: their order is the probe's.
        "SELECT m.id, few.w FROM m JOIN few ON m.k = few.k WHERE m.id % 50 = 1",
        "SELECT count(*), sum(few.w), min(m.v) FROM m JOIN few ON m.k = few.k",
        "SELECT m.k, count(*) FROM m JOIN m m2 ON m.k = m2.k AND m2.id < 300 GROUP BY m.k",
        // Left, with a condition beyond the keys.
        "SELECT count(*), count(few.w) FROM m LEFT JOIN few ON m.k = few.k AND few.w % 7 > m.id % 5",
        "SELECT m.id, m.v, few.w FROM m JOIN few ON m.k = few.k",
        // A window over the join: the join's own rows handed over.
        "SELECT count(*), max(rn), sum(rn * w) FROM (SELECT few.w, \
           row_number() OVER (PARTITION BY m.k ORDER BY m.id, few.w) AS rn \
           FROM m JOIN few ON m.k = few.k) q",
        "SELECT m.id, few.w FROM m LEFT JOIN few ON m.k = few.k AND few.w < 9 WHERE m.id < 400",
        // Semi and anti: never more rows than the left side.
        "SELECT count(*) FROM m WHERE k IN (SELECT k FROM few)",
        "SELECT count(*) FROM m WHERE NOT EXISTS (SELECT 1 FROM few WHERE few.k = m.k)",
        // An error in a part after the first: the first error, the rows before it.
        "SELECT count(*) FROM m JOIN few ON m.k = few.k AND 1 / (m.id - 30000) > -5",
    ];
    let mut row = session(&db, 0);
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4; SET work_mem = '256kB'")
        .unwrap();
    let mut tiny = session(&db, 3);
    tiny.execute("SET parallel_workers = 4").unwrap();
    let (cuts, serial) = (
        nucleus_sql::vector::probe_cuts(),
        nucleus_sql::vector::serial_tails(),
    );
    for q in queries {
        let want = outcome(&mut row, q);
        assert_eq!(outcome(&mut one, q), want, "one worker: {q}");
        assert_eq!(outcome(&mut many, q), want, "workers: {q}");
        assert_eq!(outcome(&mut tiny, q), want, "batches of 3: {q}");
    }
    assert!(
        nucleus_sql::vector::probe_cuts() > cuts,
        "a batch's matches past the limit were left for the next step"
    );
    assert!(
        nucleus_sql::vector::serial_tails() > serial,
        "a morsel's rows past its share of work_mem were probed as read"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn many_groups_past_work_mem_spill_on_the_workers() {
    // Many groups in no order of their keys, past work_mem: the morsels
    // write their groups to scratch and the parts read them back on the
    // workers (no one thread partitioning) — the rows of one pass, and its
    // first error; a part at a time, each in the order first seen, so
    // whatever the morsels.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(31)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE g (id INT PRIMARY KEY, k BIGINT, v BIGINT, t TEXT) \
               WITH (storage = {storage}); \
             INSERT INTO g SELECT i, (i * 7919) % 20000, \
               CASE WHEN i % 9973 = 0 THEN 9223372036854775807 ELSE i END, \
               CASE WHEN i % 5 = 0 THEN NULL ELSE 'v' || (i % 3000) END \
               FROM generate_series(1, 60000) i; \
             ANALYZE"
        ))
        .unwrap();
        let queries = [
            "SELECT k, count(*), min(v), max(t) FROM g GROUP BY k",
            "SELECT k % 7000, t, count(*), sum(id) FROM g GROUP BY 1, 2",
            "SELECT k, avg(id), count(t) FROM g WHERE id % 3 <> 0 GROUP BY k",
            // Sums past a bigint: the first group a single pass finishes.
            "SELECT k, sum(v) FROM g GROUP BY k",
        ];
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut small = session(&db, 1024);
        small
            .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
            .unwrap();
        let mut two = session(&db, 1024);
        two.execute("SET parallel_workers = 2; SET work_mem = '64kB'")
            .unwrap();
        let sorted = |r: Result<Vec<Vec<String>>, String>| {
            r.map(|mut rows| {
                rows.sort();
                rows
            })
        };
        let before = nucleus_sql::vector::spilled_groupings();
        for q in queries {
            let want = outcome(&mut one, q);
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
            let spilled = outcome(&mut small, q);
            assert_eq!(outcome(&mut two, q), spilled, "{storage} order: {q}");
            assert_eq!(sorted(spilled), sorted(want), "{storage} work_mem: {q}");
        }
        assert!(
            outcome(&mut one, queries[3]).is_err(),
            "{storage}: an overflow"
        );
        // Few groups, each met by every morsel (in an order turning by one
        // each round): a worker done past half of work_mem writes its
        // groups to scratch, and the rows fit in memory — so they come in
        // the order a single pass first sees them.  A worker's groups fit
        // in that half, two workers' do not: the groups spill when two
        // workers take morsels, which the scheduler decides (on a machine
        // of few cores one may take them all) — so run until they do.
        let mut mid = session(&db, 1024);
        mid.execute("SET parallel_workers = 4; SET work_mem = '256kB'")
            .unwrap();
        let few = "SELECT (id % 1999 + id / 1999) % 1999, count(*) FROM g GROUP BY 1";
        let want = outcome(&mut one, few);
        let at = nucleus_sql::vector::spilled_groupings();
        let mut runs = 0;
        while nucleus_sql::vector::spilled_groupings() == at && runs < 50 {
            assert_eq!(outcome(&mut mid, few), want, "{storage}: {few}");
            runs += 1;
        }
        assert!(
            nucleus_sql::vector::spilled_groupings() > at,
            "{storage}: few groups spilled in {runs} runs"
        );
        assert!(
            nucleus_sql::vector::spilled_groupings() - before >= queries.len() as u64,
            "{storage}: the groups went to scratch on the workers"
        );
    }
}

#[test]
fn a_limit_over_a_sort_keeps_its_rows_only() {
    // `ORDER BY … LIMIT n OFFSET m` keeps only the first n + m rows (a
    // heap, the rows built only when kept): rows m.. of the full sort —
    // ties in the input's order —, its first error; on one thread and on
    // workers, a row or a batch at a time, the heap past work_mem falling
    // back to the full sort.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(37)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE o (id INT PRIMARY KEY, k INT, t TEXT, x INT) \
               WITH (storage = {storage}); \
             INSERT INTO o SELECT i, CASE WHEN i % 17 = 0 THEN NULL ELSE (i * 7919) % 50 END, \
               't' || ((i * 31) % 997), CASE WHEN i = 23456 THEN 0 ELSE i % 13 + 1 END \
               FROM generate_series(1, 30000) i; \
             ANALYZE"
        ))
        .unwrap();
        // (A query, its rows with no LIMIT, and the slices taken.)
        let queries = [
            "SELECT id, k FROM o ORDER BY k",
            "SELECT id, k, t FROM o ORDER BY k DESC NULLS LAST, t",
            "SELECT * FROM o WHERE x > 3 ORDER BY t DESC",
            "SELECT k, count(*), min(id) FROM o GROUP BY k ORDER BY count(*) DESC",
            "SELECT t, count(*) AS c, sum(x) FROM o GROUP BY t ORDER BY c, t DESC",
            // An error in a key, at one row.
            "SELECT id FROM o ORDER BY 100 / x, id",
        ];
        let slices: [(usize, usize); 5] = [(0, 0), (10, 0), (7, 3), (100, 250), (6000, 20)];
        let mut sessions = Vec::new();
        for (batch, workers, mem) in [
            (0, 1, "64MB"),
            (3, 1, "64MB"),
            (1024, 1, "64MB"),
            (1024, 4, "64MB"),
            (1024, 4, "64kB"),
            (0, 1, "64kB"),
        ] {
            let mut s = session(&db, batch);
            s.execute(&format!(
                "SET parallel_workers = {workers}; SET work_mem = '{mem}'"
            ))
            .unwrap();
            sessions.push((
                format!("{storage} batch {batch} workers {workers} {mem}"),
                s,
            ));
        }
        let mut full = session(&db, 1024);
        full.execute("SET parallel_workers = 1").unwrap();
        for q in queries {
            let all = outcome(&mut full, q);
            for &(n, m) in &slices {
                let want = all
                    .clone()
                    .map(|rows| rows.into_iter().skip(m).take(n).collect::<Vec<_>>());
                let limited = format!("{q} LIMIT {n} OFFSET {m}");
                for (name, s) in &mut sessions {
                    assert_eq!(outcome(s, &limited), want, "{name}: {limited}");
                }
            }
        }
        assert!(
            outcome(&mut full, queries[5]).is_err(),
            "{storage}: a division by zero"
        );
    }
}

#[test]
fn random_queries_agree() {
    let db = database();
    let rng = SplitMix64::new(3);
    let cols = ["a", "b", "f", "id", "r", "n"];
    let ops = ["+", "-", "*", "/", "%"];
    let cmps = ["<", "<=", ">", ">=", "=", "<>"];
    let pick = |xs: &[&'static str]| xs[rng.below(xs.len() as u64) as usize];
    let term = || -> String {
        match rng.below(3) {
            0 => pick(&cols).to_string(),
            1 => format!("{}", rng.below(20) as i64 - 5),
            _ => format!(
                "({} {} {})",
                pick(&cols),
                pick(&ops),
                rng.below(9) as i64 - 2
            ),
        }
    };
    let pred = || -> String {
        let one = || format!("{} {} {}", term(), pick(&cmps), term());
        match rng.below(4) {
            0 => one(),
            1 => format!("{} AND {}", one(), one()),
            2 => format!("{} OR NOT ({})", one(), one()),
            _ => format!("{} IS NULL OR {}", pick(&cols), one()),
        }
    };
    let mut queries = Vec::new();
    for _ in 0..150 {
        queries.push(match rng.below(3) {
            0 => format!(
                "SELECT id, {}, {} FROM t WHERE {} ORDER BY id",
                term(),
                term(),
                pred()
            ),
            1 => format!(
                "SELECT count(*), sum({}), min({}), max({}), avg({}) FROM t WHERE {}",
                term(),
                term(),
                term(),
                pick(&cols),
                pred()
            ),
            _ => format!(
                "SELECT {} AS k, count(*), sum({}) FROM t WHERE {} GROUP BY 1 ORDER BY 1",
                term(),
                term(),
                pred()
            ),
        });
    }
    let failed = agree(&db, &queries);
    assert!(failed < queries.len() / 2, "{failed} of the queries failed");
}

/// The split law (PLAN.md §M14.27 S1): a sum or mean of doubles is the
/// exact sum rounded once, the same bits however its rows are split among
/// workers and batches — checked against an integer reference.
#[test]
fn double_sums_are_exact_under_any_split() {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(9)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    // k · 2^e: |k| ≤ 1000, e in [−20, 20] — exact doubles whose sum is
    // an integer in units of 2⁻²⁰.
    s.execute(
        "CREATE TABLE fs (id INT PRIMARY KEY, g INT, f FLOAT); \
         INSERT INTO fs SELECT i, i % 7, \
           ((i::bigint * 7919) % 2001 - 1000)::float8 * power(2::float8, (i % 41) - 20) \
           FROM generate_series(1, 50000) i",
    )
    .unwrap();
    let units = |i: i64| -> i128 { i128::from((i * 7919) % 2001 - 1000) << ((i % 41) as u32) };
    let rounded = |u: i128| u as f64 / f64::from(1u32 << 20);
    let total: i128 = (1..=50000).map(units).sum();
    let group: Vec<i128> = (0..7)
        .map(|g| (1..=50000).filter(|i| i % 7 == g).map(units).sum())
        .collect();
    let num = |v: &str| v.parse::<f64>().unwrap();
    for workers in [1, 2, 8, 32] {
        for batch in [0, 3, 1024] {
            let mut x = session(&db, batch);
            x.execute(&format!("SET parallel_workers = {workers}"))
                .unwrap();
            let r = outcome(&mut x, "SELECT sum(f), avg(f) FROM fs").unwrap();
            assert_eq!(num(&r[0][0]), rounded(total), "{workers} {batch}");
            assert_eq!(num(&r[0][1]), rounded(total) / 50000.0, "{workers} {batch}");
            let r = outcome(&mut x, "SELECT g, sum(f) FROM fs GROUP BY g ORDER BY g").unwrap();
            for (g, row) in r.iter().enumerate() {
                assert_eq!(num(&row[1]), rounded(group[g]), "{workers} {batch} {g}");
            }
        }
    }
}

/// Moments under any split (PLAN.md §M14.27 S2): variances, standard
/// deviations, skewness and kurtosis of doubles, integers and decimals,
/// the same bits at every worker count and batch size; a double variance
/// the exact one rounded once.
#[test]
fn moments_are_the_same_under_any_split() {
    use nucleus_sql::bigint::BigInt;
    let db = Database::open_on(
        Arc::new(SimPlatform::new(10)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE ms (id INT PRIMARY KEY, g INT, f FLOAT, i BIGINT, d NUMERIC(12, 3)); \
         INSERT INTO ms SELECT i, i % 5, \
           ((i::bigint * 7919) % 2001 - 1000)::float8 * power(2::float8, (i % 41) - 20), \
           (i::bigint * 2654435761) % 1000003 - 500000, \
           ((i::bigint * 40503) % 65537 - 32768) / 1000.0 \
           FROM generate_series(1, 30000) i",
    )
    .unwrap();
    let queries = [
        "SELECT variance(f), var_pop(f), stddev(f), stddev_pop(f), skewness(f), kurtosis(f) FROM ms",
        "SELECT variance(i), var_pop(i), stddev(i), stddev_pop(i), skewness(i), kurtosis(i) FROM ms",
        "SELECT variance(d), var_pop(d), stddev(d), stddev_pop(d), skewness(d), kurtosis(d) FROM ms",
        "SELECT g, variance(f), stddev(i), var_pop(d), skewness(f), kurtosis(i) FROM ms GROUP BY g ORDER BY g",
        "SELECT g, stddev(f) FROM ms WHERE id % 7 = 3 GROUP BY g ORDER BY g",
    ];
    let mut want: Vec<Result<Vec<Vec<String>>, String>> = Vec::new();
    for workers in [1, 2, 8, 32] {
        for batch in [0, 3, 1024] {
            let mut x = session(&db, batch);
            x.execute(&format!("SET parallel_workers = {workers}"))
                .unwrap();
            for (k, q) in queries.iter().enumerate() {
                let got = outcome(&mut x, q);
                assert!(got.is_ok(), "{q}: {got:?}");
                if want.len() <= k {
                    want.push(got);
                } else {
                    assert_eq!(got, want[k], "{workers} workers, batch {batch}: {q}");
                }
            }
        }
    }
    // The double variance: (n·Σx² − (Σx)²) / (n(n − 1)) exactly, in units
    // of 2⁻⁴⁰ for x² (2⁻²⁰ for x), rounded once.
    let n = 30000u128;
    let (mut s1, mut s2) = (BigInt::zero(), BigInt::zero());
    for i in 1..=30000i64 {
        let k = i128::from((i * 7919) % 2001 - 1000);
        let e = (i % 41) as u64; // x = k · 2^(e − 20)
        s1 = s1.add(&BigInt::from_i128(k).shl(e));
        s2 = s2.add(&BigInt::from_i128(k * k).shl(2 * e));
    }
    let num = BigInt::from_u128(n).mul(&s2).sub(&s1.mul(&s1));
    let (q, r) = num.shl(64).divmod_mag(n * (n - 1));
    let exact = q.to_f64(-40 - 64, r != 0);
    let got: f64 = want[0].as_ref().unwrap()[0][0].parse().unwrap();
    assert_eq!(got, exact);
}

#[test]
fn regressions_are_the_same_under_any_split() {
    use nucleus_sql::bigint::BigInt;
    let db = Database::open_on(
        Arc::new(SimPlatform::new(10)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    // x = k · 2^(e − 20), y = 3x + j · 2^−10: spread over 2⁴⁰, a line
    // with noise.
    s.execute(
        "CREATE TABLE rs (id INT PRIMARY KEY, g INT, x FLOAT, y FLOAT, b BIGINT); \
         INSERT INTO rs SELECT i, i % 5, \
           ((i::bigint * 7919) % 2001 - 1000)::float8 * power(2::float8, (i % 41) - 20), \
           3 * ((i::bigint * 7919) % 2001 - 1000)::float8 * power(2::float8, (i % 41) - 20) \
             + ((i::bigint * 104729) % 1001 - 500)::float8 / 1024, \
           (i::bigint * 2654435761) % 1000003 \
           FROM generate_series(1, 30000) i; \
         UPDATE rs SET x = NULL WHERE id % 97 = 0; \
         UPDATE rs SET y = NULL WHERE id % 89 = 0",
    )
    .unwrap();
    let all = "corr(y, x), covar_pop(y, x), covar_samp(y, x), regr_slope(y, x), \
               regr_intercept(y, x), regr_r2(y, x), regr_count(y, x), regr_avgx(y, x), \
               regr_avgy(y, x), regr_sxx(y, x), regr_syy(y, x), regr_sxy(y, x)";
    let queries = [
        format!("SELECT {all} FROM rs"),
        format!("SELECT g, {all} FROM rs GROUP BY g ORDER BY g"),
        "SELECT corr(b, id), regr_slope(b, x) FROM rs".to_string(),
        "SELECT g, corr(y, x) FROM rs WHERE id % 7 = 3 GROUP BY g ORDER BY g".to_string(),
    ];
    let mut want: Vec<Result<Vec<Vec<String>>, String>> = Vec::new();
    for workers in [1, 2, 8, 32] {
        for batch in [0, 3, 1024] {
            let mut z = session(&db, batch);
            z.execute(&format!("SET parallel_workers = {workers}"))
                .unwrap();
            for (k, q) in queries.iter().enumerate() {
                let got = outcome(&mut z, q);
                assert!(got.is_ok(), "{q}: {got:?}");
                if want.len() <= k {
                    want.push(got);
                } else {
                    assert_eq!(got, want[k], "{workers} workers, batch {batch}: {q}");
                }
            }
        }
    }
    // The slope Cxy / Cxx, exactly in units of 2⁻²⁰ (x) and 2⁻¹⁰ (y's
    // noise), rounded once.
    let (mut n, mut sx, mut sy, mut sxx, mut sxy) = (
        0u128,
        BigInt::zero(),
        BigInt::zero(),
        BigInt::zero(),
        BigInt::zero(),
    );
    for i in 1..=30000i64 {
        if i % 97 == 0 || i % 89 == 0 {
            continue;
        }
        let k = i128::from((i * 7919) % 2001 - 1000);
        let e = (i % 41) as u64;
        let j = i128::from((i * 104729) % 1001 - 500);
        // x in units of 2^−20; y = 3x + j·2^−10, in units of 2^−20.
        let x = BigInt::from_i128(k).shl(e);
        let y = BigInt::from_i128(3 * k)
            .shl(e)
            .add(&BigInt::from_i128(j).shl(10));
        n += 1;
        sxx = sxx.add(&x.mul(&x));
        sxy = sxy.add(&x.mul(&y));
        sx = sx.add(&x);
        sy = sy.add(&y);
    }
    let nb = BigInt::from_u128(n);
    let cxx = nb.mul(&sxx).sub(&sx.mul(&sx));
    let cxy = nb.mul(&sxy).sub(&sx.mul(&sy));
    let t = (cxx.bits() + 60).saturating_sub(cxy.bits());
    let (q, r) = cxy.abs().shl(t).div_big(&cxx);
    let exact = q.to_f64(-(t as i64), !r.is_zero());
    let got: f64 = want[0].as_ref().unwrap()[0][3].parse().unwrap();
    assert_eq!(got, exact);
    assert_eq!(want[0].as_ref().unwrap()[0][6], n.to_string());
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_aggregates_agree() {
    // Big enough to split into morsels; the simulation offers one CPU, so
    // the workers are asked for.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(8)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE p (id INT PRIMARY KEY, g INT, x BIGINT, f FLOAT, s TEXT, ok BOOL); \
         INSERT INTO p SELECT i, i % 37, i::bigint * 7919 % 100003 - 50000, \
           CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 1000) * 0.1 + 1e-9 * i END, \
           'name ' || (i % 101), i % 3 = 0 FROM generate_series(1, 60000) i",
    )
    .unwrap();
    let queries = [
        "SELECT count(*), sum(x), avg(x), min(x), max(x), sum(f), avg(f), min(s), max(s) FROM p",
        "SELECT count(*), sum(x) FROM p WHERE x % 7 = 3 AND s LIKE 'name 1%'",
        "SELECT g, count(*), sum(x), avg(f), min(s), bool_and(ok), bool_or(ok) FROM p GROUP BY g",
        "SELECT s, count(*), sum(f), max(x) FROM p GROUP BY s",
        "SELECT ok, array_agg(id) FROM p WHERE id % 1000 = 7 GROUP BY ok",
        "SELECT g % 5, sum(x * 2), count(f) FROM p WHERE f > 50 GROUP BY 1",
        "SELECT count(*) FROM p WHERE id > 59990",
        "SELECT string_agg(s, ',') FROM p WHERE id < 5",
        "SELECT sum(100 / (id - 45000)) FROM p",
        "SELECT sum(x * 9223372036854775) FROM p",
        "SELECT * FROM p WHERE x % 7 = 3",
        "SELECT id, s FROM p WHERE s LIKE '%7' LIMIT 25",
        "SELECT id, 100 / (id - 45000) FROM p WHERE id > 0",
        "SELECT id, 100 / (id - 45000) FROM p WHERE id > 0 LIMIT 10",
        "SELECT id FROM p WHERE id BETWEEN 20000 AND 40000 AND ok",
        "SELECT g, count(*) FROM (SELECT * FROM p WHERE f < 10) q GROUP BY g ORDER BY g",
    ];
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    for q in queries {
        assert_eq!(outcome(&mut many, q), outcome(&mut one, q), "{q}");
    }
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 10,
        "the aggregates ran in parallel"
    );
}

/// A table function lateral to each row — `JSON_TABLE`'s rows,
/// `json_path_query`, `generate_series`, `unnest` — runs on the workers
/// with the scan below it, a left row at a time: the same rows, in the
/// same order, as on one thread.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_lateral_functions_agree() {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(9)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE d (id INT PRIMARY KEY, doc JSON, n INT); \
         INSERT INTO d SELECT i, json_build_object('a', json_build_array(i % 7, i % 5, \
           CASE WHEN i % 11 = 0 THEN 'x' ELSE (i % 3)::text END), 'k', i), i % 6 \
           FROM generate_series(1, 40000) i",
    )
    .unwrap();
    let queries = [
        "SELECT count(*), sum(t.v) FROM d, JSON_TABLE(d.doc, '$.a[*]' COLUMNS (v int PATH '$' \
           NULL ON ERROR)) t",
        "SELECT d.id, t.o, t.v FROM d, JSON_TABLE(d.doc, '$.a[*]' COLUMNS (o FOR ORDINALITY, \
           v text PATH '$')) t WHERE d.id % 997 = 1",
        "SELECT count(*) FROM d, LATERAL json_path_query(d.doc, '$.a[*] ? (@ > 2)') p",
        "SELECT sum(g) FROM d, LATERAL generate_series(1, d.n) g",
        "SELECT d.id, u FROM d, LATERAL unnest(ARRAY[d.n, d.id]) u WHERE d.id < 30",
        "SELECT sum(t.v) FROM d, JSON_TABLE(d.doc, '$.a[*]' COLUMNS (v int PATH '$')) t",
    ];
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    for q in queries {
        assert_eq!(outcome(&mut many, q), outcome(&mut one, q), "{q}");
    }
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 4,
        "the lateral calls ran in parallel"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_groups_in_key_order_past_work_mem_agree() {
    // Grouped by a prefix of the primary key, the morsels' groups meet only
    // at their edges: merged without a table of every group, so past
    // work_mem the parallel run still holds.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(9)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE q (a INT, b INT, v BIGINT, t TEXT, PRIMARY KEY (a, b)); \
         INSERT INTO q SELECT i / 3, i % 3, i::bigint * 7919 % 100003, 'v' || (i % 7) \
         FROM generate_series(1, 60000) i",
    )
    .unwrap();
    let queries = [
        "SELECT a, count(*), sum(v), min(t) FROM q GROUP BY a ORDER BY a",
        "SELECT a, b % 2, sum(v) FROM q GROUP BY a, b % 2 ORDER BY 1, 2",
        "SELECT b, a, max(v) FROM q WHERE v % 5 <> 0 GROUP BY b, a ORDER BY 2, 1",
        "SELECT a, b, sum(v) FROM q GROUP BY a, b HAVING sum(v) > 99000 ORDER BY 1, 2",
        "SELECT count(*), sum(c) FROM (SELECT a, count(*) AS c FROM q GROUP BY a) x",
    ];
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1; SET work_mem = '64kB'")
        .unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4; SET work_mem = '64kB'")
        .unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    for q in queries {
        assert_eq!(outcome(&mut many, q), outcome(&mut one, q), "{q}");
    }
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 4,
        "the aggregates ran in parallel"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_joins_and_sorts_agree() {
    // Hash joins probed by morsels of the larger side, sorts of morsels
    // merged: the rows, their order and errors those of one thread and of
    // the row-at-a-time executor.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(10)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE f (id INT PRIMARY KEY, d INT, x BIGINT, s TEXT); \
         CREATE TABLE dim (id INT PRIMARY KEY, name TEXT, k INT); \
         INSERT INTO f SELECT i, i % 500, i::bigint * 7919 % 100003, 'v' || (i % 13) \
         FROM generate_series(1, 60000) i; \
         INSERT INTO dim SELECT i, 'd' || i, i % 7 FROM generate_series(0, 400) i",
    )
    .unwrap();
    let queries = [
        "SELECT f.id, dim.name FROM f JOIN dim ON f.d = dim.id WHERE f.x % 11 = 3",
        "SELECT count(*), sum(f.x) FROM f JOIN dim ON f.d = dim.id AND dim.k <> f.d % 7",
        "SELECT f.id, dim.name FROM f LEFT JOIN dim ON f.d = dim.id WHERE f.id % 97 = 1",
        "SELECT count(*) FROM f WHERE EXISTS (SELECT 1 FROM dim WHERE dim.id = f.d AND dim.k = 3)",
        "SELECT count(*) FROM f WHERE NOT EXISTS (SELECT 1 FROM dim WHERE dim.id = f.d)",
        "SELECT f.s, dim.name FROM f JOIN dim ON f.s = dim.name || '' WHERE f.id < 100",
        "SELECT f.id, 100 / (f.id - 30000) FROM f JOIN dim ON f.d = dim.id WHERE f.x > 50",
        "SELECT id, x FROM f WHERE x % 3 = 0 ORDER BY x DESC, id LIMIT 50",
        "SELECT s, x FROM f WHERE id % 5 = 0 ORDER BY s, x NULLS FIRST",
        "SELECT id FROM f WHERE x > 10 ORDER BY 100 / (id - 45000)",
        // Both sides large: the table made by workers too — each key's
        // rows in order, a key's error after the scan's.
        "SELECT count(*), sum(a.x), sum(b.x) FROM f a JOIN f b ON a.id = b.x",
        "SELECT a.id, b.id FROM f a JOIN f b ON a.id = b.d WHERE a.id < 30",
        "SELECT count(*) FROM f a JOIN f b ON a.id = b.x AND a.s = b.s",
        "SELECT count(*), count(b.id) FROM f a LEFT JOIN f b ON a.id = b.x * 2",
        "SELECT count(*) FROM f a JOIN f b ON a.id = 100 / (b.id - 30000)",
        "SELECT count(*) FROM f a JOIN f b ON 100 / (a.id - 30000) = b.x",
    ];
    let mut row = session(&db, 0);
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    // A table past work_mem: stashed, not made by workers — and a join
    // that spills partitions its rows, so their order is its own.
    let sorted = |r: Result<Vec<Vec<String>>, String>| {
        r.map(|mut rows| {
            rows.sort();
            rows
        })
    };
    let mut small = session(&db, 1024);
    small
        .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
        .unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    for q in queries {
        let want = outcome(&mut row, q);
        assert_eq!(outcome(&mut one, q), want, "one thread: {q}");
        assert_eq!(outcome(&mut many, q), want, "workers: {q}");
        assert_eq!(
            sorted(outcome(&mut small, q)),
            sorted(want.clone()),
            "past work_mem: {q}"
        );
    }
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 8,
        "the joins and sorts ran in parallel"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn exact_vector_searches_run_on_the_workers() {
    // `ORDER BY distance LIMIT k` without an index: a top-k per morsel,
    // merged (PLAN.md §M14.12 V7) — the rows and their order one
    // thread's, dense and sparse alike.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(12)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE e (id INT PRIMARY KEY, v vector(3), sv sparsevec(30000)); \
         INSERT INTO e SELECT i, ('[' || (i % 13) || ',' || (i % 17) || ',1]')::vector, \
           ('{' || (i % 1000 + 1) || ':' || (i % 7 + 1) || ',' || (i % 977 + 1001) \
             || ':0.5}/30000')::sparsevec \
         FROM generate_series(1, 40000) i",
    )
    .unwrap();
    let queries = [
        "SELECT id, v <-> '[3,4,1]' FROM e ORDER BY v <-> '[3,4,1]', id LIMIT 10",
        "SELECT id FROM e ORDER BY v <=> '[1,1,1]', id LIMIT 5",
        "SELECT id, sv <#> '{5:1,1010:2}/30000' FROM e \
           ORDER BY sv <#> '{5:1,1010:2}/30000', id LIMIT 10",
        "SELECT id FROM e WHERE id % 3 = 0 ORDER BY sv <-> '{5:7}/30000', id LIMIT 10",
    ];
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    for q in queries {
        let want = outcome(&mut one, q);
        let before = nucleus_sql::vector::parallel_runs();
        assert_eq!(outcome(&mut many, q), want, "{q}");
        assert!(
            nucleus_sql::vector::parallel_runs() > before,
            "on the workers: {q}"
        );
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_writes_agree() {
    // `UPDATE` and `DELETE` find their rows through the vectorized scan, in
    // parallel on a large table: what they change, what they return and
    // their errors are those of one thread and of the row-at-a-time
    // executor — inside a transaction too, its own writes seen.
    fn database(seed: u64) -> Database {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(seed)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        session(&db, 0)
            .execute(
                "CREATE TABLE w (id INT PRIMARY KEY, g INT, x BIGINT, s TEXT); \
                 CREATE INDEX w_x ON w (x); \
                 CREATE TABLE h (a INT, b TEXT); \
                 INSERT INTO w SELECT i, i % 37, i::bigint * 7919 % 100003, 'v' || (i % 13) \
                 FROM generate_series(1, 60000) i; \
                 INSERT INTO h SELECT i % 100, 'h' || i FROM generate_series(1, 20000) i",
            )
            .unwrap();
        db
    }
    let statements = [
        "DELETE FROM w WHERE id % 10 = 0",
        "UPDATE w SET x = x + 1 WHERE id % 4 = 0 AND s LIKE 'v1%'",
        "DELETE FROM w WHERE 100 / (id - 45001) > 1",
        "UPDATE w SET s = s || '!' WHERE 100 / (id - 30001) > 0",
        "DELETE FROM w WHERE g = 5 RETURNING id, x",
        "BEGIN; UPDATE w SET g = 99 WHERE id % 7 = 1; \
         DELETE FROM w WHERE g = 99 AND id % 2 = 0 RETURNING id; COMMIT",
        "BEGIN; INSERT INTO w SELECT i, 98, i, 'new' FROM generate_series(70000, 80000) i; \
         UPDATE w SET x = -x WHERE g = 98 AND id % 3 = 0 RETURNING id, x; COMMIT",
        "DELETE FROM h WHERE a % 3 = 0",
        "UPDATE h SET b = upper(b) WHERE a < 10",
        "SELECT count(*), sum(id), sum(x), min(s), max(s), sum(g) FROM w",
        "SELECT id, x FROM w WHERE x BETWEEN 1000 AND 1100 ORDER BY id",
        "SELECT a, count(*), min(b), max(b) FROM h GROUP BY a ORDER BY a",
    ];
    // Any output, rendered.
    fn run(s: &mut Session, sql: &str) -> String {
        match s.execute(sql) {
            Ok(out) => format!("{out:?}"),
            Err(e) => format!("{} {}", e.code, e.message),
        }
    }
    let (a, b, c) = (database(11), database(11), database(11));
    let mut row = session(&a, 0);
    let mut one = session(&b, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&c, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    let mut errors = 0;
    for q in statements {
        let want = run(&mut row, q);
        assert_eq!(run(&mut one, q), want, "one thread: {q}");
        assert_eq!(run(&mut many, q), want, "workers: {q}");
        errors += usize::from(want.starts_with("22012"));
    }
    assert_eq!(errors, 2, "both divisions by zero failed");
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 6,
        "the writes found their rows in parallel"
    );
}

/// `char(n)` columns as char vectors, against text and themselves; `IN`
/// lists, `substr` and `LIKE` over them; an uncorrelated subquery in a
/// filter — the same in row and column tables at every batch size.
#[test]
fn dates_against_timestamps_and_decimals_agree() {
    // A date compared with a timestamp (TPC-H Q6's `l_shipdate < date …
    // + interval '1' year`) by the kernel, as microseconds; decimals read
    // from rows whatever their mantissa's width and scale; a filter on
    // three columns tested before the fourth (a decimal) is read.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(14)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 0);
        s.execute(&format!(
            "CREATE TABLE w (id INT PRIMARY KEY, d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, \
               q NUMERIC(15,2), p NUMERIC, x NUMERIC(38,0)) WITH (storage = {storage}); \
             INSERT INTO w SELECT i, \
               CASE WHEN i % 17 = 0 THEN NULL ELSE DATE '1993-12-01' + i % 500 END, \
               CASE WHEN i % 19 = 0 THEN NULL \
                 ELSE TIMESTAMP '1994-01-01 00:00' + (i % 700) * interval '13 hours' END, \
               TIMESTAMPTZ '1994-06-01 00:00+00' + (i % 300) * interval '1 day', \
               CASE WHEN i % 23 = 0 THEN NULL ELSE (i % 5000) / 100.0 END, \
               CASE WHEN i % 3 = 0 THEN (i % 97) / 7.0 ELSE (i % 89) / 4.0 END, \
               CASE WHEN i % 7 = 0 THEN 1000000000000000000000000000000::numeric + i ELSE i END \
             FROM generate_series(1, 4000) i"
        ))
        .unwrap();
        let queries: Vec<String> = [
            "SELECT count(*) FROM w WHERE d < DATE '1994-01-01' + interval '1' year",
            "SELECT count(*) FROM w WHERE d >= TIMESTAMP '1994-03-01 12:00'",
            "SELECT count(*) FROM w WHERE d = TIMESTAMP '1994-03-01 00:00'",
            "SELECT count(*) FROM w WHERE d <> TIMESTAMP '1994-03-01 00:00'",
            "SELECT count(*) FROM w WHERE TIMESTAMP '1994-03-01 12:00' > d",
            "SELECT count(*) FROM w WHERE d <= tz",
            "SELECT count(*) FROM w WHERE ts > d",
            "SELECT count(*) FROM w WHERE ts < DATE '1994-04-01'",
            "SELECT count(*) FROM w WHERE tz >= DATE '1994-09-01'",
            "SELECT count(*), sum(p), sum(x) FROM w WHERE d >= DATE '1994-01-01' \
               AND d < DATE '1994-01-01' + interval '1' year AND q BETWEEN 5 AND 30",
            "SELECT sum(p * q) FROM w WHERE d >= DATE '1994-01-01' \
               AND d < DATE '1994-01-01' + interval '1' year \
               AND q BETWEEN 0.06 - 0.01 AND 30 + 0.01 AND id < 3000",
            "SELECT id, p, x FROM w WHERE q < 2 ORDER BY id",
        ]
        .iter()
        .map(|q| q.to_string())
        .collect();
        assert_eq!(agree(&db, &queries), 0, "{storage}");
    }
}

#[test]
fn char_text_in_lists_and_substr_agree() {
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(12)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 0);
        s.execute(&format!(
            "CREATE TABLE c (id INT PRIMARY KEY, k char(6), j char(3), t TEXT, n INT) \
             WITH (storage = {storage}); \
             INSERT INTO c SELECT i, \
               CASE WHEN i % 17 = 0 THEN NULL WHEN i % 5 = 0 THEN 'é' || (i % 7) \
                 ELSE 'ab' || (i % 9) END, \
               CASE WHEN i % 4 = 0 THEN '' ELSE (i % 3)::text END, \
               CASE WHEN i % 13 = 0 THEN NULL WHEN i % 3 = 0 THEN 'ab' || (i % 9) || ' ' \
                 ELSE 'ab' || (i % 9) END, \
               CASE WHEN i % 11 = 0 THEN NULL ELSE i % 6 END \
             FROM generate_series(1, 2500) i"
        ))
        .unwrap();
        let queries: Vec<String> = [
            "SELECT id, k || '|' FROM c WHERE k = 'ab3' ORDER BY id",
            "SELECT count(*) FROM c WHERE k = 'ab3   '",
            "SELECT count(*) FROM c WHERE k <> 'ab3' AND k > 'ab1' AND k <= 'é4'",
            "SELECT count(*) FROM c WHERE k = 'ab3'::char(2)",
            "SELECT count(*) FROM c WHERE k = t",
            "SELECT count(*) FROM c WHERE t = k OR k < t",
            "SELECT count(*) FROM c WHERE k = j OR j = ''",
            "SELECT count(*) FROM c WHERE k IN ('ab1', 'ab2 ', 'é3')",
            "SELECT count(*) FROM c WHERE k NOT IN ('ab1', 'ab2')",
            "SELECT count(*) FROM c WHERE k IN ('ab1', NULL)",
            "SELECT count(*) FROM c WHERE k NOT IN ('ab1', NULL)",
            "SELECT count(*) FROM c WHERE t IN ('ab3', 'ab3 ', 'ab4')",
            "SELECT count(*) FROM c WHERE t IN ('ab3'::char(4), 'ab4')",
            "SELECT count(*) FROM c WHERE n IN (1, 3, 5)",
            "SELECT count(*) FROM c WHERE n NOT IN (1, 3, 5)",
            "SELECT count(*) FROM c WHERE n IN (1, 2.0)",
            "SELECT count(*) FROM c WHERE n IN (1, id % 4)",
            "SELECT count(*) FROM c WHERE id IN (n, n + 1, 7)",
            "SELECT substr(k, 1, 2), count(*) FROM c GROUP BY 1 ORDER BY 1",
            "SELECT id, substring(k from 2 for 1) || '|', substr(t, 3) || '|', substr(k, 0, 2), \
               substr(k, -1), substr(t, 2, 0), substr(k, 3, 100) || '|' FROM c \
               WHERE id % 7 = 1 ORDER BY id",
            "SELECT count(*) FROM c WHERE substring(k from 1 for 1) IN ('a', 'é')",
            "SELECT count(*) FROM c WHERE substr(k, 1, 2) IN ('ab') AND substr(t, 1, 2) = 'ab'",
            "SELECT id, substr(k, 1, n) FROM c WHERE id < 40 ORDER BY id",
            "SELECT id, substr(k, 1, -1) FROM c WHERE id < 40 ORDER BY id",
            "SELECT count(*) FROM c WHERE k LIKE 'ab%' OR k LIKE '%3' OR k LIKE 'ab3'",
            "SELECT count(*) FROM c WHERE k LIKE 'ab3   '",
            "SELECT count(*) FROM c WHERE n > (SELECT avg(n) FROM c WHERE k IN ('ab1', 'ab2'))",
            "SELECT count(*) FROM c WHERE n = (SELECT n FROM c WHERE id < 3)",
            "SELECT count(*) FROM c WHERE id < 0 AND n = (SELECT n FROM c WHERE id < 3)",
            "SELECT count(*) FROM c WHERE EXISTS (SELECT 1 FROM c WHERE k = 'zz') OR n = 1",
            "SELECT k, j, count(*) FROM c GROUP BY k, j ORDER BY k, j",
            "SELECT max(k) || '|', min(j) || '|' FROM c",
        ]
        .iter()
        .map(|q| q.to_string())
        .collect();
        let errors = agree(&db, &queries);
        assert_eq!(
            errors, 2,
            "{storage}: the subquery of rows and substr's negative count"
        );
    }
}

/// Index nested loops on worker threads give a single pass's rows, in its
/// order, and its errors: inner, left, semi and anti joins, by the primary
/// key and by a secondary index, on row and column tables.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn parallel_lookups_agree() {
    // (A column table's lookups cost more: fewer left rows look up.)
    for (storage, few) in [("row", 1000), ("column", 120)] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(13)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE big (id INT PRIMARY KEY, g INT, v INT, s char(4)) \
             WITH (storage = {storage}); \
             CREATE TABLE few (k INT PRIMARY KEY, ref INT, w INT); \
             INSERT INTO big SELECT i, i % 997, i * 7 % 1000, (i % 5)::text \
               FROM generate_series(1, 40000) i; \
             INSERT INTO few SELECT i, CASE WHEN i % 9 = 0 THEN NULL ELSE i * 37 % 45000 END, \
               i % 4 FROM generate_series(1, {few}) i; \
             CREATE INDEX big_g ON big (g); \
             ANALYZE"
        ))
        .unwrap();
        let queries = [
            "SELECT few.k, big.v, big.s FROM few JOIN big ON big.id = few.ref ORDER BY few.k",
            "SELECT few.k, big.v FROM few JOIN big ON big.id = few.ref",
            "SELECT few.k, big.v FROM few LEFT JOIN big ON big.id = few.ref AND big.v > 300",
            "SELECT k FROM few WHERE EXISTS (SELECT 1 FROM big WHERE big.id = few.ref AND v < 500)",
            "SELECT k FROM few WHERE NOT EXISTS (SELECT 1 FROM big WHERE big.id = few.ref)",
            "SELECT few.k, count(*) FROM few JOIN big ON big.g = few.k WHERE few.k < 60 \
               GROUP BY few.k ORDER BY few.k",
            "SELECT few.k, big.id FROM few JOIN big ON big.g = few.k AND big.s IN ('1', '3') \
               WHERE few.k < 40",
            "SELECT few.k, big.v / (big.v - 700) FROM few JOIN big ON big.id = few.ref",
            "SELECT few.k, big.v FROM few JOIN big ON big.id = few.ref LIMIT 7",
        ];
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let looked_up = queries
            .iter()
            .filter(|q| {
                let plan = outcome(&mut many, &format!("EXPLAIN {q}")).unwrap();
                plan.iter().any(|l| l[0].contains("Index Nested Loop"))
            })
            .count();
        assert!(looked_up >= 3, "{storage}: {looked_up} index nested loops");
        let before = nucleus_sql::vector::parallel_runs();
        for q in queries {
            assert_eq!(
                outcome(&mut many, q),
                outcome(&mut one, q),
                "{storage}: {q}"
            );
        }
        assert!(
            nucleus_sql::vector::parallel_runs() - before >= looked_up as u64,
            "{storage}: the lookups ran on workers"
        );
    }
}

/// A lookup join whose right side is read by a key — the whole primary
/// key (a `get`), a prefix of it, or a secondary index — reads each left
/// row's rows without its plan built (PLAN.md, the perf phase's reads by
/// key, steps 2 and 3), and gives what the same join of a copy without
/// the keys gives: inner, left (its condition on the right
/// row), semi and anti joins, a filter and a projection on the right
/// side, `NULL` and missing keys, key values no `int` holds (too big, or
/// with a fraction: read as the plan would), a two-column key (and its
/// first column alone, a range), and the transaction's own changes; on
/// row and column tables, on one worker and on four.  `EXPLAIN ANALYZE`
/// counts the lookups as the plan's.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn lookups_by_key_read_without_their_plan() {
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(19)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE big (id INT PRIMARY KEY, v INT, s TEXT, g INT, t TEXT) \
               WITH (storage = {storage}); \
             CREATE TABLE plain (id INT, v INT, s TEXT, g INT, t TEXT); \
             CREATE TABLE pair (a INT, b INT, v INT, PRIMARY KEY (a, b)) \
               WITH (storage = {storage}); \
             CREATE TABLE pair_plain (a INT, b INT, v INT); \
             CREATE TABLE few (k INT PRIMARY KEY, ref BIGINT, half NUMERIC, w INT); \
             INSERT INTO big SELECT i, i * 7 % 1000, 's' || (i % 13), i * 7919 % 30011, \
               't' || (i * 7919 % 30011) FROM generate_series(1, 40000) i; \
             CREATE INDEX big_g ON big (g); \
             CREATE INDEX big_t ON big (t); \
             INSERT INTO plain SELECT * FROM big; \
             INSERT INTO pair SELECT i % 200, i / 200, i FROM generate_series(1, 40000) i; \
             INSERT INTO pair_plain SELECT * FROM pair; \
             INSERT INTO few SELECT i, CASE WHEN i % 9 = 0 THEN NULL \
               WHEN i % 31 = 0 THEN 5000000000 + i ELSE i * 137 % 45000 END, \
               i * 137 % 45000 + CASE WHEN i % 5 = 0 THEN 0.5 ELSE 0 END, i % 4 \
               FROM generate_series(1, 300) i; \
             ANALYZE"
        ))
        .unwrap();
        // `{t}` the keyed table, `{p}` the two-column keyed one.
        let queries = [
            "SELECT few.k, x.v * 2, x.s FROM few JOIN {t} x ON x.id = few.ref",
            "SELECT few.k, x.v FROM few LEFT JOIN {t} x ON x.id = few.ref AND x.v > 300",
            "SELECT few.k, x.v FROM few LEFT JOIN {t} x ON x.id = few.ref AND x.v + few.w > 400",
            "SELECT few.k, x.v FROM few JOIN {t} x ON x.id = few.half WHERE few.k < 40",
            "SELECT few.k, x.s FROM few JOIN {t} x ON x.id = few.ref WHERE x.v % 3 = 0",
            "SELECT k FROM few WHERE EXISTS (SELECT 1 FROM {t} x WHERE x.id = few.ref AND x.v < 500)",
            "SELECT * FROM few WHERE EXISTS (SELECT 1 FROM {t} x WHERE x.id = few.ref)",
            "SELECT k FROM few WHERE NOT EXISTS (SELECT 1 FROM {t} x WHERE x.id = few.ref AND x.v < 500)",
            "SELECT few.k, x.v FROM few JOIN {p} x ON x.a = few.w AND x.b = few.k",
            // A secondary index: a key's rows, one or two.
            "SELECT few.k, x.id, x.s FROM few JOIN {t} x ON x.g = few.ref",
            "SELECT few.k, x.id FROM few LEFT JOIN {t} x ON x.g = few.ref AND x.v > 300",
            "SELECT k FROM few WHERE EXISTS (SELECT 1 FROM {t} x WHERE x.g = few.ref AND x.v < 500)",
            "SELECT k FROM few WHERE NOT EXISTS (SELECT 1 FROM {t} x WHERE x.g = few.ref AND x.v < 500)",
            // A text key.
            "SELECT few.k, x.id FROM few JOIN {t} x ON x.t = 't' || few.ref",
            "SELECT few.k, count(*) FROM few JOIN {p} x ON x.a = few.k WHERE few.k < 20 GROUP BY few.k",
        ];
        let sorted = |s: &mut Session, q: &str| {
            let mut rows = outcome(s, q).unwrap();
            rows.sort();
            rows
        };
        // (The planner may join a column table's few rows by a hash.)
        let mut loops = 0;
        for workers in [1, 4] {
            let mut s = session(&db, 1024);
            s.execute(&format!("SET parallel_workers = {workers}"))
                .unwrap();
            for changed in [false, true] {
                if changed {
                    s.execute(
                        "BEGIN; \
                         UPDATE big SET v = v + 1 WHERE id % 10 = 0; \
                         UPDATE plain SET v = v + 1 WHERE id % 10 = 0; \
                         DELETE FROM big WHERE id % 11 = 0; \
                         DELETE FROM plain WHERE id % 11 = 0; \
                         INSERT INTO big VALUES (45001, 1, 'new'); \
                         INSERT INTO plain VALUES (45001, 1, 'new'); \
                         UPDATE few SET ref = 45001 WHERE k = 5",
                    )
                    .unwrap();
                }
                for q in queries {
                    let keyed = q.replace("{t}", "big").replace("{p}", "pair");
                    let plain = q.replace("{t}", "plain").replace("{p}", "pair_plain");
                    let plan = outcome(&mut s, &format!("EXPLAIN {keyed}")).unwrap();
                    let looked_up = plan.iter().any(|l| l[0].contains("Index Nested Loop"));
                    loops += usize::from(looked_up);
                    let before = nucleus_sql::exec::key_lookups();
                    let got = sorted(&mut s, &keyed);
                    let read = nucleus_sql::exec::key_lookups() - before;
                    assert_eq!(
                        got,
                        sorted(&mut s, &plain),
                        "{storage}, {workers} workers, changed {changed}: {keyed}"
                    );
                    assert!(!got.is_empty(), "{keyed}");
                    // A numeric key is not an `int` column's exactly.
                    if looked_up && !keyed.contains("half") {
                        assert!(read > 0, "{storage}: {keyed}: read by a get");
                    }
                }
                if changed {
                    s.execute("ROLLBACK").unwrap();
                }
            }
        }
        // Profiled, the plan built a left row, its rows counted.
        let profiled = outcome(
            &mut s,
            "EXPLAIN ANALYZE SELECT few.k, x.v FROM few JOIN big x ON x.id = few.ref",
        )
        .unwrap();
        let scan = profiled
            .iter()
            .find(|l| l[0].contains("Index Scan using primary key on big"))
            .map(|l| l[0].clone());
        if let Some(scan) = scan {
            assert!(scan.contains("loops=300"), "{storage}: {scan}");
            assert!(!scan.contains("actual rows=0 "), "{storage}: {scan}");
        }
        let want = if storage == "row" { 56 } else { 8 };
        assert!(loops >= want, "{storage}: {loops} index nested loops");
    }
}

/// A pipeline whose rows each cost a lookup (an index nested loop) is
/// cut into morsels of a few pages' rows: a few thousand left rows — a
/// scan too small for morsels of its own — run on the workers once, not
/// a batch at a time (each batch's lookups started their threads again).
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn lookup_pipelines_cut_few_rows_into_morsels() {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(23)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE big (id INT PRIMARY KEY, v INT); \
         CREATE TABLE few (k INT PRIMARY KEY, ref INT); \
         INSERT INTO big SELECT i, i % 1000 FROM generate_series(1, 200000) i; \
         INSERT INTO few SELECT i, i * 67 % 200000 + 1 FROM generate_series(1, 3000) i; \
         ANALYZE",
    )
    .unwrap();
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    for q in [
        "SELECT count(*), sum(big.v) FROM few JOIN big ON big.id = few.ref",
        "SELECT few.k, big.v FROM few JOIN big ON big.id = few.ref WHERE big.v < 10 ORDER BY 1",
    ] {
        let plan = outcome(&mut many, &format!("EXPLAIN {q}")).unwrap();
        assert!(
            plan.iter().any(|l| l[0].contains("Index Nested Loop")),
            "{q}: {plan:?}"
        );
        let before = nucleus_sql::vector::parallel_runs_here();
        let got = outcome(&mut many, q);
        let runs = nucleus_sql::vector::parallel_runs_here() - before;
        assert_eq!(got, outcome(&mut one, q), "{q}");
        assert_eq!(runs, 1, "{q}: the lookups ran on the workers once");
    }
}

/// A recursive query's rounds of one row run on the calling thread (each
/// started threads once); an index nested loop's few left rows give the
/// rows and the errors they would on workers.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn few_lookups_start_no_threads() {
    let db = Database::open_on(
        Arc::new(SimPlatform::new(17)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE e (id INT PRIMARY KEY, parent INT, v INT); \
         INSERT INTO e SELECT i, i / 2, i % 50 FROM generate_series(1, 20000) i; \
         CREATE INDEX e_parent ON e (parent); \
         CREATE TABLE few (k INT PRIMARY KEY); \
         INSERT INTO few SELECT i FROM generate_series(1, 12) i; \
         ANALYZE",
    )
    .unwrap();
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let small = [
        // A node's ancestors: rounds of one row.
        "WITH RECURSIVE a (id, p) AS (SELECT id, parent FROM e WHERE id = 19999 \
           UNION ALL SELECT e.id, e.parent FROM e JOIN a ON e.id = a.p) SELECT id FROM a",
        "SELECT few.k, e.id FROM few JOIN e ON e.parent = few.k ORDER BY 1, 2",
        "SELECT few.k, 100 / (e.v - 3) FROM few JOIN e ON e.parent = few.k",
    ];
    for q in small {
        // (A recursive query's rounds: an adaptive join's lookups.)
        let plan = outcome(&mut many, &format!("EXPLAIN {q}")).unwrap();
        assert!(
            plan.iter()
                .any(|l| l[0].contains("Index Nested Loop") || l[0].contains("or lookups up to")),
            "{q}: {plan:?}"
        );
        let want = outcome(&mut one, q);
        let before = nucleus_sql::vector::parallel_runs_here();
        assert_eq!(outcome(&mut many, q), want, "{q}");
        // Rounds of one row: never threads (one row is worth a thread's
        // start only past 80 µs).  The joins' 12 rows: threads as their
        // measured cost says (gh #31) — on a debug build, musl's
        // allocator and a busy runner (CI's), 12 lookups can be worth two.
        if q.starts_with("WITH RECURSIVE") {
            assert_eq!(
                nucleus_sql::vector::parallel_runs_here(),
                before,
                "{q}: rounds of one row started threads"
            );
        }
    }
    // A node's descendants: the large rounds go to workers.
    let q = "WITH RECURSIVE d (id) AS (SELECT 1 UNION ALL \
             SELECT e.id FROM e JOIN d ON e.parent = d.id) SELECT count(*), sum(id) FROM d";
    let before = nucleus_sql::vector::parallel_runs_here();
    assert_eq!(outcome(&mut many, q), outcome(&mut one, q));
    assert!(nucleus_sql::vector::parallel_runs_here() > before);
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn columnar_join_tables_agree() {
    // A hash join's table made by workers holds its rows a column at a
    // time: every kind of value, NULLs, a column of only NULLs and
    // constants come back as a row-at-a-time join gives them.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(14)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TYPE tone AS ENUM ('low', 'mid', 'high'); \
         CREATE TABLE f (id INT PRIMARY KEY, k INT, b BIGINT, x FLOAT, r REAL, ok BOOL, \
           s TEXT, c char(3), n NUMERIC, d DATE, ts TIMESTAMP, t tone, bin BYTEA, z INT); \
         INSERT INTO f SELECT i, \
           CASE WHEN i % 7 = 0 THEN NULL ELSE i % 25000 END, \
           i::bigint * 7919 % 100003, \
           CASE WHEN i % 11 = 0 THEN NULL ELSE i / 8.0 END, (i % 9)::real / 4, \
           CASE WHEN i % 5 = 0 THEN NULL ELSE i % 3 = 0 END, \
           CASE WHEN i % 13 = 0 THEN NULL ELSE 'é' || (i % 41) END, \
           CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 6)::text END, \
           (i % 101) / 3.0, DATE '2026-01-01' + i % 400, \
           TIMESTAMP '2026-01-01 00:00:00' + (i % 1000) * INTERVAL '1 minute', \
           (ARRAY['low', 'mid', 'high'])[1 + i % 3]::tone, \
           CASE WHEN i % 19 = 0 THEN NULL ELSE ('k' || (i % 255))::bytea END, \
           NULL \
         FROM generate_series(1, 50000) i",
    )
    .unwrap();
    let queries = [
        "SELECT a.id, b.* FROM f a JOIN f b ON a.id = b.k WHERE a.id % 997 = 1",
        "SELECT a.id, b.id, b.s, b.c, b.z FROM f a LEFT JOIN f b ON a.id = b.k * 3 \
           WHERE a.id % 499 = 2",
        "SELECT count(*), count(b.x), sum(b.n), min(b.ts), max(b.c) FROM f a \
           JOIN f b ON a.id = b.k",
        "SELECT a.id, b.id, b.t FROM f a JOIN f b ON a.s = b.s AND a.c = b.c \
           WHERE a.id < 4 AND b.id % 101 = 0",
        "SELECT a.id, b.id FROM f a JOIN f b ON a.c = b.c AND a.d = b.d WHERE a.id < 30",
        "SELECT a.id, b.one, b.k FROM f a JOIN (SELECT k, 1 AS one, 'x' AS s FROM f) b \
           ON a.id = b.k WHERE a.id % 1999 = 0",
        "SELECT count(*) FROM f a LEFT JOIN f b ON a.id = b.z",
    ];
    let mut row = session(&db, 0);
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let before = nucleus_sql::vector::parallel_runs();
    for q in queries {
        let want = outcome(&mut row, q);
        assert!(want.is_ok(), "{q}: {want:?}");
        assert_eq!(outcome(&mut one, q), want, "one thread: {q}");
        assert_eq!(outcome(&mut many, q), want, "workers: {q}");
    }
    assert!(
        nucleus_sql::vector::parallel_runs() - before >= 5,
        "the tables were made by workers"
    );
}

#[test]
fn like_patterns_and_in_subqueries_agree() {
    // `%` inside a pattern (a kernel of its own), `IN (subquery)` as a
    // list — hashed when long, NULLs in it, text against char(n) — on
    // row and column tables; and the subqueries run once, before workers
    // look up or scan with them.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(15)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE w (id INT PRIMARY KEY, g INT, s TEXT, c char(6)) \
               WITH (storage = {storage}); \
             CREATE TABLE few (k INT PRIMARY KEY, ref INT, s TEXT); \
             INSERT INTO w SELECT i, CASE WHEN i % 10 = 0 THEN NULL ELSE i % 300 END, \
               CASE WHEN i % 23 = 0 THEN NULL \
                 ELSE (ARRAY['ab', 'xaybz', 'ñaña', 'a%b', 'zzab', ''])[1 + i % 6] || (i % 7) END, \
               CASE WHEN i % 29 = 0 THEN NULL ELSE 'c' || (i % 9) END \
             FROM generate_series(1, 30000) i; \
             INSERT INTO few SELECT i, i * 37 % 31000, 'c' || (i % 12) \
               FROM generate_series(1, 400) i; \
             ANALYZE"
        ))
        .unwrap();
        let queries: Vec<String> = [
            "SELECT id, s FROM w WHERE s LIKE '%a%b%' ORDER BY id LIMIT 40",
            "SELECT count(*) FROM w WHERE s NOT LIKE '%a%b%'",
            "SELECT count(*) FROM w WHERE s LIKE 'x%y%z%'",
            "SELECT count(*) FROM w WHERE s LIKE 'ñ%a%3'",
            "SELECT count(*) FROM w WHERE s LIKE 'a%%b%' OR s LIKE '%%'",
            "SELECT count(*) FROM w WHERE c LIKE 'c%3%'",
            "SELECT count(*) FROM w WHERE c LIKE '%c%'",
            "SELECT count(*) FROM w WHERE g IN (SELECT k FROM few WHERE k < 5)",
            "SELECT count(*) FROM w WHERE g IN (SELECT k * 2 FROM few)",
            "SELECT count(*) FROM w WHERE g NOT IN (SELECT k FROM few)",
            "SELECT count(*) FROM w WHERE g NOT IN (SELECT CASE WHEN k = 3 THEN NULL ELSE k END \
               FROM few)",
            "SELECT count(*) FROM w WHERE c IN (SELECT s FROM few)",
            "SELECT count(*) FROM w WHERE s IN (SELECT 'ab' || k FROM few WHERE k < 20)",
            "SELECT count(*) FROM w WHERE g IN (SELECT 100 / (k - 7) FROM few)",
            "SELECT few.k, w.s FROM few JOIN w ON w.id = few.ref \
               AND w.g NOT IN (SELECT k FROM few WHERE k % 3 = 0) ORDER BY few.k",
        ]
        .iter()
        .map(|q| q.to_string())
        .collect();
        assert_eq!(agree(&db, &queries), 1, "{storage}: one division by zero");
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        for q in &queries {
            assert_eq!(
                outcome(&mut many, q),
                outcome(&mut one, q),
                "{storage}: {q}"
            );
        }
    }
}

#[test]
fn key_filters_agree() {
    // A hash join's keys narrow the scans below its probe side: the rows
    // and errors of every executor stay the same — a row at a time, by
    // batches, on workers, past work_mem — and EXPLAIN ANALYZE says so.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(17)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE fact (id INT PRIMARY KEY, d INT, e INT, v INT, s TEXT) \
               WITH (storage = {storage}); \
             CREATE TABLE dim (id INT PRIMARY KEY, k INT, name TEXT); \
             CREATE TABLE p (id INT, g INT) PARTITION BY RANGE (id); \
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (20000); \
             CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (20000) TO (90000); \
             INSERT INTO fact SELECT i, CASE WHEN i % 13 = 0 THEN NULL ELSE i % 5000 END, \
               i % 97, i % 1000, 'v' || (i % 7) FROM generate_series(1, 40000) i; \
             INSERT INTO dim SELECT i, i % 10, 'd' || i FROM generate_series(0, 4999) i; \
             INSERT INTO p SELECT i, i % 300 FROM generate_series(0, 50000) i; \
             ANALYZE"
        ))
        .unwrap();
        let queries: Vec<String> = [
            // A few keys (a list), many (a Bloom filter), none.
            "SELECT f.id, dim.name FROM fact f JOIN dim ON f.d = dim.id WHERE dim.k = 3 \
               AND dim.id < 200",
            "SELECT count(*), sum(f.v) FROM fact f JOIN dim ON f.d = dim.id WHERE dim.k <> 3",
            "SELECT count(*) FROM fact f JOIN dim ON f.d = dim.id WHERE dim.k > 100",
            // An error on a row that joins, and one on rows the key filter
            // drops (no error then): the same in every executor.
            "SELECT f.id, 100 / (f.v - 503) FROM fact f JOIN dim ON f.d = dim.id \
               WHERE dim.k = 3 AND dim.id < 1000",
            "SELECT count(*) FROM fact f JOIN dim ON f.d = dim.id WHERE dim.k = 1 \
               AND 100 / (f.v - 500) > 0",
            // Through another join, a projection, a sort; two keys; a semi join.
            "SELECT f.id, a.name, b.name FROM fact f JOIN dim a ON f.d = a.id \
               JOIN dim b ON f.e = b.id WHERE a.k = 2 AND b.k = 7 ORDER BY f.id",
            "SELECT x.id FROM (SELECT id, d FROM fact ORDER BY v) x JOIN dim ON x.d = dim.id \
               WHERE dim.k = 4 ORDER BY x.id LIMIT 20",
            "SELECT count(*) FROM fact f JOIN dim ON f.d = dim.id AND f.e = dim.k \
               WHERE dim.name LIKE 'd1%'",
            "SELECT count(*) FROM fact f WHERE f.d IN (SELECT id FROM dim WHERE k = 5)",
            // Not narrowed: a left join, an anti join, a whole table.
            "SELECT count(*), count(dim.id) FROM fact f LEFT JOIN dim ON f.d = dim.id \
               AND dim.k = 3",
            "SELECT count(*) FROM fact f WHERE NOT EXISTS (SELECT 1 FROM dim WHERE dim.id = f.d \
               AND dim.k = 3)",
            "SELECT count(*) FROM fact f JOIN dim ON f.d = dim.id",
            // Partitions, and a correlated subquery that joins once per row.
            "SELECT count(*) FROM p JOIN dim ON p.g = dim.id WHERE dim.k = 6",
            "SELECT dim.id, (SELECT count(*) FROM fact f JOIN dim d2 ON f.d = d2.id \
               WHERE d2.k = dim.k AND d2.id < 300) FROM dim WHERE dim.id < 12",
        ]
        .iter()
        .map(|q| q.to_string())
        .collect();
        assert_eq!(agree(&db, &queries), 1, "{storage}: one division by zero");
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut small = session(&db, 1024);
        small
            .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
            .unwrap();
        let sorted = |r: Result<Vec<Vec<String>>, String>| {
            r.map(|mut rows| {
                rows.sort();
                rows
            })
        };
        for q in &queries {
            let want = outcome(&mut one, q);
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
            assert_eq!(
                sorted(outcome(&mut small, q)),
                sorted(want),
                "{storage} work_mem: {q}"
            );
        }
        let plan = outcome(&mut many, &format!("EXPLAIN ANALYZE {}", queries[0])).unwrap();
        assert!(
            plan.iter()
                .any(|l| l[0].contains("Scan on fact") && l[0].contains("join key filter")),
            "{storage}: {plan:?}"
        );
        let plan = outcome(&mut many, &format!("EXPLAIN ANALYZE {}", queries[9])).unwrap();
        assert!(
            !plan.iter().any(|l| l[0].contains("join key filter")),
            "{storage}: a left join filters nothing: {plan:?}"
        );
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn eager_aggregates_and_parallel_merges_agree() {
    // A grouping by a join's left key aggregated on the right side first
    // (eager aggregation), and many groups merged on the workers — in key
    // order or not: the rows, their order and the errors of a single pass.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(23)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE c (id INT PRIMARY KEY, name TEXT, k INT); \
             CREATE TABLE u (id INT UNIQUE, name TEXT); \
             CREATE TABLE o (id INT PRIMARY KEY, cid INT, amt BIGINT, f FLOAT, n NUMERIC, \
               s TEXT, ok BOOL, big BIGINT) WITH (storage = {storage}); \
             CREATE TABLE q (a INT, b INT, v BIGINT, big BIGINT, PRIMARY KEY (a, b)) \
               WITH (storage = {storage}); \
             INSERT INTO c SELECT i, 'c' || i, i % 10 FROM generate_series(1, 3000) i; \
             INSERT INTO u SELECT i, 'u' || i FROM generate_series(1, 3000) i; \
             INSERT INTO u VALUES (NULL, 'none'), (NULL, 'none again'); \
             INSERT INTO o SELECT i, CASE WHEN i % 17 = 0 THEN NULL ELSE i % 2400 END, \
               i::bigint * 7919 % 100003, CASE WHEN i % 13 = 0 THEN NULL ELSE i * 0.25 END, \
               (i % 101) / 3.0, 's' || (i % 41), i % 3 = 0, \
               CASE WHEN i % 50 = 0 THEN 5000000000000000000 ELSE i END \
               FROM generate_series(1, 60000) i; \
             INSERT INTO q SELECT i / 3, i % 3, i::bigint * 7919 % 100003, \
               CASE WHEN i / 3 % 7000 = 999 THEN 5000000000000000000 ELSE i END \
               FROM generate_series(1, 60000) i; \
             ANALYZE"
        ))
        .unwrap();
        let eager = [
            "SELECT c.id, count(o.id) FROM c LEFT JOIN o ON c.id = o.cid GROUP BY c.id",
            "SELECT c.id, c.name, count(*), count(o.f), min(o.s), max(o.amt), bool_and(o.ok), \
               bool_or(o.ok) FROM c LEFT JOIN o ON c.id = o.cid GROUP BY c.id, c.name \
               ORDER BY c.id",
            "SELECT c.id, count(*), min(o.f) FROM c JOIN o ON o.cid = c.id \
               GROUP BY c.id ORDER BY 2 DESC, 1",
            "SELECT n, count(*) FROM (SELECT c.id, count(o.id) AS n FROM c LEFT JOIN o \
               ON c.id = o.cid AND o.s NOT LIKE 's1%' GROUP BY c.id) x GROUP BY n ORDER BY 1",
        ];
        let not_eager = [
            // Not the left side's key; an aggregate that can fail; a unique
            // index's NULLs (a group of their own); more than the keys; a
            // join that keeps few of the rows (its key filter narrows them).
            "SELECT c.id, count(*), min(o.f) FROM c JOIN o ON o.cid = c.id WHERE c.k = 3 \
               GROUP BY c.id ORDER BY 2 DESC, 1",
            "SELECT c.k, count(o.id) FROM c LEFT JOIN o ON c.id = o.cid GROUP BY c.k ORDER BY 1",
            "SELECT c.id, sum(o.amt) FROM c LEFT JOIN o ON c.id = o.cid GROUP BY c.id",
            "SELECT u.id, count(o.id) FROM u LEFT JOIN o ON u.id = o.cid GROUP BY u.id",
            "SELECT c.id, count(o.id) FROM c LEFT JOIN o ON c.id = o.cid AND o.amt > c.k * 1000 \
               GROUP BY c.id",
        ];
        let merges = [
            // Many groups in no key order (merged a hash part a worker),
            // with and without an order.
            "SELECT amt % 30011, count(*), count(f), sum(amt), sum(n), sum(f), min(s), max(f), \
               bool_or(ok) FROM o GROUP BY 1",
            "SELECT cid, s, count(*), max(amt) FROM o GROUP BY cid, s ORDER BY 3 DESC, 1, 2 \
               LIMIT 50",
            // A bigint sum past its range: the first group a single pass
            // finishes fails.
            "SELECT id % 20000, sum(big) FROM o GROUP BY 1",
            // In key order: the morsels' edge groups merged, the others
            // finished on the workers.
            "SELECT a, count(*), sum(v), min(v) FROM q GROUP BY a",
            "SELECT a, b, sum(v) FROM q GROUP BY a, b HAVING sum(v) > 99000",
            "SELECT a, sum(big) FROM q GROUP BY a",
            "SELECT id, count(*), sum(n) FROM o GROUP BY id",
        ];
        let queries: Vec<String> = eager
            .iter()
            .chain(&not_eager)
            .chain(&merges)
            .map(|q| q.to_string())
            .collect();
        assert_eq!(agree(&db, &queries), 2, "{storage}: two bigint overflows");
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut small = session(&db, 1024);
        small
            .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
            .unwrap();
        // (Past work_mem, partitioned: the rows of a query with no order
        // in another.)
        let sorted = |r: Result<Vec<Vec<String>>, String>| {
            r.map(|mut rows| {
                rows.sort();
                rows
            })
        };
        let before = nucleus_sql::vector::parallel_runs();
        for q in &queries {
            let want = outcome(&mut one, q);
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
            assert_eq!(
                sorted(outcome(&mut small, q)),
                sorted(want),
                "{storage} work_mem: {q}"
            );
        }
        assert!(
            nucleus_sql::vector::parallel_runs() - before >= 10,
            "{storage}: the aggregates ran in parallel"
        );
        // Rewritten: the join over an aggregate (not only an aggregate over
        // the join).
        let mut aggregated_below = |q: &str| {
            let plan = outcome(&mut many, &format!("EXPLAIN {q}")).unwrap();
            let join = plan.iter().position(|l| l[0].contains("Join")).unwrap();
            plan[join..].iter().any(|l| l[0].contains("Aggregate"))
        };
        for q in eager {
            assert!(aggregated_below(q), "{storage} eager: {q}");
        }
        for q in not_eager {
            assert!(!aggregated_below(q), "{storage} not eager: {q}");
        }
    }
}

#[test]
fn join_and_group_tables_agree() {
    // The tables a join and a grouping keep: two integer keys hashed as a
    // pair, a join's output gathered as a build side in columns (spilled
    // when it outgrows work_mem), groups found by a salted hash of the
    // batch's own vectors or by a direct index over a narrow integer
    // range — the rows and errors of the row-at-a-time executor.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(29)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE a (id INT PRIMARY KEY, x INT, y INT, t TEXT, c CHAR(6), v BIGINT) \
               WITH (storage = {storage}); \
             CREATE TABLE b (id INT PRIMARY KEY, x INT, y INT, w INT); \
             INSERT INTO a SELECT i, CASE WHEN i % 19 = 0 THEN NULL ELSE i % 300 END, i % 7, \
               't' || (i % 53), CASE WHEN i % 4 = 0 THEN 'ab' ELSE 'ab' || (i % 3) END, \
               CASE WHEN i % 1000 = 0 THEN -9223372036854775807 + i ELSE i % 400 - 200 END \
               FROM generate_series(1, 30000) i; \
             INSERT INTO b SELECT i, i % 350, i % 5, i % 11 FROM generate_series(1, 4000) i; \
             INSERT INTO b VALUES (5001, NULL, 1, 1), (5002, 3, NULL, 2); \
             ANALYZE"
        ))
        .unwrap();
        let queries: Vec<String> = [
            // Two integer keys: alone (the pair decides), with more to check.
            "SELECT count(*), sum(b.w) FROM a JOIN b ON a.x = b.x AND a.y = b.y",
            "SELECT count(*), sum(b.w) FROM a JOIN b ON a.x = b.x AND a.y = b.y AND b.w > a.v",
            "SELECT a.id, b.id FROM a LEFT JOIN b ON a.x = b.x AND a.y = b.y WHERE a.id < 60 \
               ORDER BY 1, 2",
            "SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.x = a.x AND b.y = a.y)",
            // A join's output as a build side; an error in its rows, and in
            // a key computed from them.
            "SELECT count(*), sum(j.w) FROM a JOIN (SELECT b.x, b.y, b.w FROM b JOIN b b2 \
               ON b.id = b2.id + 1) j ON a.x = j.x AND a.y = j.y",
            "SELECT count(*), sum(j.q) FROM a JOIN (SELECT b.x, 10 / (b.w - 4) AS q FROM b \
               JOIN b b2 ON b.id = b2.id) j ON a.x = j.x",
            "SELECT count(*) FROM a JOIN (SELECT b.x, b.w FROM b JOIN b b2 ON b.id = b2.id) j \
               ON a.x = j.x + 100 / (j.w - 6)",
            // Groups: text, char (its blanks), several keys, a narrow integer
            // range that widens to the extremes.
            "SELECT t, count(*), min(v) FROM a GROUP BY t",
            "SELECT c, count(*) FROM a GROUP BY c",
            "SELECT x, t, c, count(*), max(v) FROM a GROUP BY x, t, c",
            "SELECT y, count(*) FROM a GROUP BY y",
            "SELECT v, count(*) FROM a GROUP BY v",
            "SELECT v % 1000, count(*) FROM a GROUP BY 1 HAVING count(*) > 70",
            "SELECT x, count(*) FROM a GROUP BY x",
        ]
        .iter()
        .map(|q| q.to_string())
        .collect();
        assert_eq!(agree(&db, &queries), 2, "{storage}: two divisions by zero");
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut small = session(&db, 1024);
        small
            .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
            .unwrap();
        let sorted = |r: Result<Vec<Vec<String>>, String>| {
            r.map(|mut rows| {
                rows.sort();
                rows
            })
        };
        for q in &queries {
            let want = outcome(&mut one, q);
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
            assert_eq!(
                sorted(outcome(&mut small, q)),
                sorted(want),
                "{storage} work_mem: {q}"
            );
        }
    }
}

#[test]
fn dictionary_filters_agree() {
    // A filter's leading tests of a text column against constants, on a
    // column table's dictionary segments, tested on the dictionary's
    // entries: the rows and errors of the same filter on a row table —
    // segments and delta rows, NULLs, char(n), and a conjunct after them
    // that fails on rows they drop (no error) or keep (the error).
    let db = Database::open_on(
        Arc::new(SimPlatform::new(31)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    for (t, storage) in [("r", "row"), ("c", "column")] {
        s.execute(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, mode TEXT, kind CHAR(8), v INT) \
               WITH (storage = {storage}); \
             INSERT INTO {t} SELECT i, \
               CASE WHEN i % 23 = 0 THEN NULL ELSE (ARRAY['AIR', 'MAIL', 'SHIP', 'TRUCK', \
                 'RAIL', 'FOB', 'REG AIR'])[1 + i % 7] END, \
               CASE WHEN i % 5 = 0 THEN 'big' ELSE 'small' || (i % 3) END, i % 1000 \
               FROM generate_series(1, 70000) i; \
             UPDATE {t} SET mode = 'MAIL!' WHERE id % 1000 = 1; \
             DELETE FROM {t} WHERE id % 997 = 0; \
             INSERT INTO {t} SELECT i, 'late', 'late', 7 FROM generate_series(70001, 70500) i"
        ))
        .unwrap();
    }
    let segments = outcome(
        &mut s,
        "SELECT count(*) FROM nc_catalog.segments WHERE table_name = 'c'",
    )
    .unwrap();
    assert!(segments[0][0].parse::<i64>().unwrap() >= 2, "{segments:?}");
    let filters = [
        "mode = 'MAIL'",
        "mode <> 'MAIL'",
        "mode IN ('AIR', 'REG AIR', 'late')",
        "mode NOT IN ('AIR', 'SHIP')",
        "mode LIKE '%AI%'",
        "mode NOT LIKE 'R%'",
        "mode ILIKE 'mail%'",
        "mode IS NULL",
        "mode IS NOT NULL AND kind = 'big'",
        "NOT (mode = 'SHIP' OR mode = 'FOB')",
        "mode > 'M' AND mode <= 'SHIP'",
        "mode = NULL",
        "kind = 'big'",
        "kind IN ('small1', 'late')",
        "kind LIKE 'small%' AND mode = 'TRUCK'",
        // A conjunct after them that fails: on rows they drop (no error),
        // on rows they keep (the error).
        // (`v = 1`'s rows are all 'MAIL!'.)
        "mode = 'MAIL' AND 100 / (v - 1) > 0",
        "mode = 'TRUCK' AND 100 / (v - 3) > 0",
        "mode IS NULL AND 100 / (v - 46) > 0",
        // First, it decides alone.
        "100 / (v - 3) > 0 AND mode = 'MAIL'",
        "mode = 'AIR' AND v > 500",
    ];
    let mut queries = Vec::new();
    for f in filters {
        for t in ["r", "c"] {
            queries.push(format!(
                "SELECT count(*), min(id), max(id) FROM {t} WHERE {f}"
            ));
            queries.push(format!(
                "SELECT id, mode, kind FROM {t} WHERE {f} AND id % 101 = 0"
            ));
        }
    }
    let before = nucleus_sql::vector::dictionary_tests();
    let errors = agree(&db, &queries);
    assert_eq!(
        errors,
        3 * 2 * 2,
        "three failing filters, two tables, two queries"
    );
    assert!(
        nucleus_sql::vector::dictionary_tests() - before >= 20,
        "the dictionaries' entries were tested"
    );
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    // (A filter's queries: on r, count and rows; then on c.)
    for four in queries.chunks(4) {
        for (r, c) in [(&four[0], &four[2]), (&four[1], &four[3])] {
            let want = outcome(&mut s, r);
            assert_eq!(outcome(&mut s, c), want, "{c}");
            assert_eq!(outcome(&mut many, c), want, "workers: {c}");
        }
    }
}

#[test]
fn decimal_kernels_agree() {
    // Decimal arithmetic and comparisons on one scale's mantissas, and sums
    // and averages straight from them: the rows and errors of the same
    // statements a row at a time — column segments and delta rows, row
    // tables, NULLs, integers among them, mixed scales, overflows (past 38
    // digits; a product's scale past 38) on rows in play or not, and
    // comparisons too far apart in scale to align.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(37)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    for (t, storage) in [("r", "row"), ("c", "column")] {
        s.execute(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, g INT, k INT, p NUMERIC(12, 2), \
               d NUMERIC(4, 2), q NUMERIC(10, 0), h NUMERIC(38, 0), u NUMERIC) \
               WITH (storage = {storage}); \
             INSERT INTO {t} SELECT i, i % 7, CASE WHEN i % 9 = 0 THEN NULL ELSE i % 100 END, \
               CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 100000) / 100.0 END::numeric(12, 2), \
               ((i % 11) / 100.0)::numeric(4, 2), (i % 1000)::numeric(10, 0), \
               10000000000000000000000000000000000000::numeric(38, 0) + i, \
               CASE WHEN i % 2 = 0 THEN 1.5 ELSE 2.25 END \
               FROM generate_series(1, 70000) i; \
             UPDATE {t} SET p = 0.01 WHERE id % 1000 = 1; \
             DELETE FROM {t} WHERE id % 997 = 0; \
             INSERT INTO {t} SELECT i, 1, 2, 3.5, 0.5, 7, 9, 0.125 FROM generate_series(70001, 70300) i"
        ))
        .unwrap();
    }
    let segments = outcome(
        &mut s,
        "SELECT count(*) FROM nc_catalog.segments WHERE table_name = 'c'",
    )
    .unwrap();
    assert!(segments[0][0].parse::<i64>().unwrap() >= 2, "{segments:?}");
    let big = "10000000000000000000000000000000";
    let selects = [
        "sum(p), avg(p), min(p), max(p), count(p)".to_string(),
        "sum(p * (1 - d)), sum(p * (1 - d) * (1 + d)), avg(d)".to_string(),
        "sum(p + id), sum(id * d), sum(p - k), sum(k * p), sum(q - p)".to_string(),
        "sum(u), sum(u * d), sum(u + p)".to_string(),
        "max(h + h), min(h - p), sum(h - h)".to_string(),
        // Errors: past 38 digits, on every row or some.
        "sum(h)".to_string(),
        "max(h * 10)".to_string(),
        format!("sum(p * {big})"),
        "sum(d * d * d * d * d * d * d * d * d * d * d * d * d * d * d * d * d * d * d * d)"
            .to_string(),
    ];
    let filters = [
        "true",
        "d BETWEEN 0.05 AND 0.07",
        "p > 500 AND p <= 600.5",
        "d = 0.04 OR p < 1",
        "p - d > 999",
        "p >= q",
        "p * 2 = q",
        "k < p",
        "h > 5",
        "h > 0.000001",
        "u = 1.50",
        "p IS NULL",
        // An overflow on rows the filter drops (none), and on rows it keeps.
        &format!("id < 5 AND p * {big} > 0"),
        &format!("id > 1500 AND p * {big} > 0"),
    ];
    let mut queries = Vec::new();
    for f in filters {
        for sel in &selects {
            for t in ["r", "c"] {
                queries.push(format!("SELECT {sel} FROM {t} WHERE {f}"));
            }
        }
        for t in ["r", "c"] {
            queries.push(format!(
                "SELECT g, sum(p * (1 - d)), avg(p), count(*) FROM {t} WHERE {f} \
                 GROUP BY g ORDER BY g"
            ));
        }
        for t in ["r", "c"] {
            queries.push(format!(
                "SELECT id, p * (1 - d), p + d, d - 1 FROM {t} WHERE {f} AND id % 701 = 0 \
                 ORDER BY id"
            ));
        }
    }
    let errors = agree(&db, &queries);
    assert!(errors > 0, "the overflows were met");
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    // The same statement on r and on c.
    for pair in queries.chunks(2) {
        let want = outcome(&mut s, &pair[0]);
        assert_eq!(outcome(&mut s, &pair[1]), want, "{}", pair[1]);
        assert_eq!(outcome(&mut many, &pair[1]), want, "workers: {}", pair[1]);
    }
}

#[test]
fn typed_aggregate_states_agree() {
    // Sums and means of integers and of decimals kept as exact sums and
    // row counts, least and greatest values as values (§M14.20 W6): the
    // rows and errors of a row at a time — and of the general states they
    // turn into when a sum meets another scale or kind, on one worker or
    // across workers' partial states, kept or spilled past work_mem.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(41)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    for (t, storage) in [("r", "row"), ("c", "column")] {
        s.execute(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, g INT, k INT, a INT, b BIGINT, \
               p NUMERIC(12, 2), d NUMERIC(4, 2), u NUMERIC, f FLOAT, s TEXT, ok BOOL, \
               iv INTERVAL) WITH (storage = {storage}); \
             INSERT INTO {t} SELECT i, i % 7, (i * 7919) % 9000, \
               CASE WHEN i % 11 = 0 THEN NULL ELSE i % 23 - 11 END, \
               CASE WHEN i % 4999 = 0 THEN 9223372036854775807 ELSE i END, \
               CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 100000) / 100.0 END::numeric(12, 2), \
               ((i % 11) / 100.0)::numeric(4, 2), \
               CASE WHEN i % 2 = 0 THEN 1.5 ELSE 2.25 END, \
               CASE WHEN i % 13 = 0 THEN NULL ELSE (i % 50) / 7.0 END, \
               CASE WHEN i % 5 = 0 THEN NULL ELSE 'v' || (i % 300) END, \
               CASE WHEN i % 3 = 0 THEN NULL ELSE i % 4 = 0 END, \
               (i % 90) * INTERVAL '1 minute' \
               FROM generate_series(1, 40000) i; \
             DELETE FROM {t} WHERE id % 997 = 0; \
             INSERT INTO {t} SELECT i, i % 7, i % 9000, 5, 6, 7.25, 0.5, 0.125, 1.0, 'w', true, \
               INTERVAL '1 hour' FROM generate_series(40001, 40300) i"
        ))
        .unwrap();
    }
    let selects = [
        "sum(a), avg(a), min(a), max(a), count(a)",
        "sum(p), avg(p), min(p), max(p), sum(d), avg(d)",
        "sum(u), avg(u), min(u), max(u)",
        "sum(f), avg(f), min(s), max(s), bool_and(ok), bool_or(ok)",
        "avg(iv), min(iv), max(iv), sum(iv)",
        "sum(a * p), avg(p - a), sum(p * d)",
        // Past a bigint: an error, but the mean's (a numeric).
        "sum(b)",
        "avg(b), min(b), max(b)",
    ];
    // One aggregate fed sums of two kinds or scales: integers then
    // decimals, decimals at two scales, integers or decimals then values
    // (a batch a row at a time: its division by zero guarded).
    let mixed = [
        "SELECT k % 50, sum(x), avg(x) FROM (SELECT k, CASE WHEN a = 0 THEN 0 ELSE 100 / a END \
           AS x FROM {t}) q GROUP BY 1",
        "SELECT g, sum(x), avg(x) FROM (SELECT g, a::bigint AS x FROM {t} WHERE id > 20000 \
           UNION ALL SELECT g, CASE WHEN id % 2 = 0 THEN a ELSE b END FROM {t} WHERE id < 3000) q \
           GROUP BY g",
        "SELECT g, sum(x), avg(x) FROM (SELECT g, a::numeric AS x FROM {t} \
           UNION ALL SELECT g, p FROM {t}) q GROUP BY g",
        "SELECT k, sum(x), avg(x), min(x) FROM (SELECT k, p AS x FROM {t} \
           UNION ALL SELECT k, p * d FROM {t} WHERE id % 3 = 0) q GROUP BY k",
        "SELECT g, sum(x), avg(x) FROM (SELECT g, p AS x FROM {t} WHERE id > 20000 \
           UNION ALL SELECT g, CASE WHEN id % 2 = 0 THEN p ELSE u END FROM {t} WHERE id < 3000) q \
           GROUP BY g",
    ];
    let mut queries = Vec::new();
    for t in ["r", "c"] {
        for sel in selects {
            queries.push(format!("SELECT {sel} FROM {t}"));
            queries.push(format!("SELECT g, {sel} FROM {t} GROUP BY g"));
            queries.push(format!("SELECT k, {sel} FROM {t} GROUP BY k"));
        }
        for q in mixed {
            queries.push(q.replace("{t}", t));
        }
    }
    let sorted = |r: Result<Vec<Vec<String>>, String>| {
        r.map(|mut rows| {
            rows.sort();
            rows
        })
    };
    let mut one = session(&db, 0);
    let mut three = session(&db, 3);
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let mut small = session(&db, 3);
    small
        .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
        .unwrap();
    let mut errors = 0;
    for q in &queries {
        let want = sorted(outcome(&mut one, q));
        assert_eq!(sorted(outcome(&mut s, q)), want, "batches: {q}");
        assert_eq!(sorted(outcome(&mut three, q)), want, "batches of 3: {q}");
        assert_eq!(sorted(outcome(&mut many, q)), want, "workers: {q}");
        assert_eq!(sorted(outcome(&mut small, q)), want, "work_mem: {q}");
        errors += usize::from(want.is_err());
    }
    assert_eq!(errors, 6, "sum(b) overflows, on r and c, grouped or not");
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn distinct_aggregates_as_groupings_agree() {
    // `count(DISTINCT x)` and the aggregates beside it planned as two
    // groupings (§M14.20 W6): the rows and errors of the same call with an
    // `ORDER BY` inside, which keeps the set of values a group — a row or a
    // batch at a time, on workers, past work_mem; NULLs, equal numerics of
    // other scales, no rows, errors in an argument and in a sum.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(43)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    for (t, storage) in [("r", "row"), ("c", "column")] {
        s.execute(&format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, g INT, k INT, a INT, b BIGINT, \
               u NUMERIC, f FLOAT, s TEXT) WITH (storage = {storage}); \
             INSERT INTO {t} SELECT i, i % 7, (i * 7919) % 6000, \
               CASE WHEN i % 11 = 0 THEN NULL ELSE i % 23 - 11 END, \
               CASE WHEN i % 4999 = 0 THEN 9223372036854775807 ELSE i END, \
               CASE WHEN i % 3 = 0 THEN 1.5 WHEN i % 3 = 1 THEN 1.50 ELSE 2.25 END, \
               (i % 50) / 7.0, \
               CASE WHEN i % 5 = 0 THEN NULL ELSE 'v' || (i % 300) END \
               FROM generate_series(1, 30000) i; \
             DELETE FROM {t} WHERE id % 997 = 0"
        ))
        .unwrap();
    }
    // Each with `{o}` where the reference has its ORDER BY.
    let calls = [
        "SELECT count(DISTINCT k{o}) FROM {t}",
        "SELECT g, count(DISTINCT k{o}) FROM {t} GROUP BY g",
        "SELECT k % 100, count(DISTINCT s{o}), count(*) FROM {t} GROUP BY 1",
        "SELECT g, sum(a), count(*), avg(f), count(DISTINCT k{o}), min(s), max(u) \
           FROM {t} GROUP BY g",
        "SELECT g, sum(DISTINCT a{o}), count(DISTINCT a{o}), avg(DISTINCT a{o}) FROM {t} GROUP BY g",
        "SELECT count(DISTINCT u{o}), sum(DISTINCT u{o}), min(DISTINCT u{o}) FROM {t}",
        // Not two groupings: DISTINCT calls of other arguments, an
        // aggregate whose values come in the rows' order.
        "SELECT g, count(DISTINCT a{o}), count(DISTINCT k{o}) FROM {t} GROUP BY g",
        "SELECT g, count(DISTINCT a{o}), array_agg(id) FROM {t} WHERE id < 200 GROUP BY g",
        // Over a join: one grouping.
        "SELECT y.g, count(DISTINCT x.k{o}) FROM {t} x JOIN {t} y ON x.id = y.k \
           WHERE y.id < 3000 GROUP BY y.g",
        "SELECT count(DISTINCT k{o}), sum(a) FROM {t} WHERE id < 0",
        "SELECT g, count(DISTINCT k{o}) FROM {t} WHERE id < 0 GROUP BY g",
        "SELECT g, count(DISTINCT k{o}) FROM {t} GROUP BY g HAVING count(DISTINCT k{o}) > 800",
        "SELECT g, (SELECT count(DISTINCT x.k{o}) FROM {t} x WHERE x.g = y.g AND x.id < 900) \
           FROM {t} y WHERE y.id < 20",
        // Errors: in the DISTINCT call's argument, in a sum beside it.
        "SELECT g, count(DISTINCT 100 / (id - 500){o}) FROM {t} GROUP BY g",
        "SELECT g, sum(b), count(DISTINCT k{o}) FROM {t} GROUP BY g",
        "SELECT count(DISTINCT k{o}), sum(100 / (id - 20000)) FROM {t}",
    ];
    let sorted = |r: Result<Vec<Vec<String>>, String>| {
        r.map(|mut rows| {
            rows.sort();
            rows
        })
    };
    let mut sessions: Vec<(String, Session)> = Vec::new();
    for (name, batch, set) in [
        ("rows", 0, ""),
        ("batches of 3", 3, ""),
        ("batches", 1024, ""),
        ("workers", 1024, "SET parallel_workers = 4"),
        (
            "work_mem",
            1024,
            "SET parallel_workers = 4; SET work_mem = '64kB'",
        ),
    ] {
        let mut s = session(&db, batch);
        if !set.is_empty() {
            s.execute(set).unwrap();
        }
        sessions.push((name.to_string(), s));
    }
    let mut errors = 0;
    let before = nucleus_sql::vector::parallel_runs();
    for t in ["r", "c"] {
        for call in calls {
            let q = call.replace("{t}", t);
            let reference = q.replace("{o}", " ORDER BY 1");
            let reference = reference
                .replace("x.k ORDER BY 1", "x.k ORDER BY x.k")
                .replace("k ORDER BY 1", "k ORDER BY k")
                .replace("s ORDER BY 1", "s ORDER BY s")
                .replace("a ORDER BY 1", "a ORDER BY a")
                .replace("u ORDER BY 1", "u ORDER BY u")
                .replace(
                    "(id - 500) ORDER BY 1",
                    "(id - 500) ORDER BY 100 / (id - 500)",
                );
            let q = q.replace("{o}", "");
            let want = sorted(outcome(&mut sessions[0].1, &reference));
            for (name, s) in &mut sessions {
                assert_eq!(sorted(outcome(s, &q)), want, "{name}: {q}");
            }
            errors += usize::from(want.is_err());
        }
    }
    assert_eq!(errors, 6, "the three errors, on r and c");
    assert!(
        nucleus_sql::vector::parallel_runs() > before,
        "DISTINCT calls ran on the workers"
    );
    let plan = outcome(
        &mut sessions[0].1,
        "EXPLAIN SELECT g, sum(a), count(DISTINCT k) FROM c GROUP BY g",
    )
    .unwrap();
    assert!(
        format!("{plan:?}").contains("partial sum"),
        "two groupings: {plan:?}"
    );
    let plan = outcome(
        &mut sessions[0].1,
        "EXPLAIN SELECT y.g, count(DISTINCT x.k) FROM c x JOIN c y ON x.id = y.k GROUP BY y.g",
    )
    .unwrap();
    assert!(
        format!("{plan:?}").contains("DISTINCT"),
        "one grouping over a join: {plan:?}"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn column_lookups_on_workers_agree() {
    // TPC-H Q19's shape: an outer table split into morsels, each row
    // looking up a column table's rows by a secondary index — each row
    // found through the table's segment directory on a worker (the shared
    // reads' `first`, §M14.20 W6): the rows of one thread, and with rows
    // deleted from the segments and some in the delta store.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(47)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE o (id INT PRIMARY KEY, k INT, pad TEXT); \
         CREATE TABLE c (id INT PRIMARY KEY, g INT, v INT) WITH (storage = column); \
         INSERT INTO o SELECT i, i * 37 % 4000, repeat('x', 60) FROM generate_series(1, 20000) i; \
         INSERT INTO c SELECT i, i % 4000, i * 7 % 1000 FROM generate_series(1, 40000) i; \
         DELETE FROM c WHERE id % 13 = 0; \
         INSERT INTO c VALUES (40001, 3, 1), (40002, 37, 2); \
         CREATE INDEX c_g ON c (g); \
         ANALYZE",
    )
    .unwrap();
    let segments = outcome(
        &mut s,
        "SELECT count(*) FROM nc_catalog.segments WHERE table_name = 'c'",
    )
    .unwrap();
    assert!(segments[0][0].parse::<i64>().unwrap() >= 1, "{segments:?}");
    let q = "SELECT o.id, c.id, c.v FROM o JOIN c ON c.g = o.k WHERE o.k < 4";
    let plan = outcome(&mut s, &format!("EXPLAIN {q}")).unwrap();
    assert!(
        plan.iter().any(|l| l[0].contains("Index Nested Loop")),
        "{plan:?}"
    );
    let mut one = session(&db, 1024);
    one.execute("SET parallel_workers = 1").unwrap();
    let mut many = session(&db, 1024);
    many.execute("SET parallel_workers = 4").unwrap();
    let sorted = |r: Result<Vec<Vec<String>>, String>| {
        r.map(|mut rows| {
            rows.sort();
            rows
        })
    };
    let before = nucleus_sql::vector::parallel_runs();
    let want = sorted(outcome(&mut one, q));
    assert!(want.as_ref().is_ok_and(|r| r.len() > 100), "{want:?}");
    assert_eq!(sorted(outcome(&mut many, q)), want, "{q}");
    assert!(
        nucleus_sql::vector::parallel_runs() > before,
        "the lookups ran on workers"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn scalar_aggregate_subqueries_unnest() {
    // TPC-H Q20's `ps_availqty > (SELECT 0.5 * sum(l_quantity) … WHERE
    // l_partkey = ps_partkey AND l_suppkey = ps_suppkey …)`: a comparison
    // with an aggregate of the rows matching the row's own key becomes a
    // join and a grouping (no subquery left in the plan) — the rows of the
    // same query whose equality is on an expression of the row (`k + 0`,
    // so the subquery runs per row), with rows matching none, NULLs in the
    // table's columns, the subquery on either side, on workers.  `count`,
    // and a row's columns that repeat, keep the subquery.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(67)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE o (a INT, b INT, q INT, w TEXT, PRIMARY KEY (a, b)) \
               WITH (storage = {storage}); \
             CREATE TABLE l (id INT PRIMARY KEY, a INT, b INT, x NUMERIC(10,2), y FLOAT, \
               d DATE) WITH (storage = {storage}); \
             INSERT INTO o SELECT i % 300, i / 300, i % 97, 'w' || (i % 7) \
               FROM generate_series(0, 2999) i; \
             INSERT INTO l SELECT i, CASE WHEN i % 41 = 0 THEN NULL ELSE i * 7 % 320 END, \
               i % 11, CASE WHEN i % 13 = 0 THEN NULL ELSE (i % 500) / 10.0 END, \
               (i % 77) / 3.0, DATE '2020-01-01' + i % 700 \
               FROM generate_series(1, 30000) i; \
             CREATE INDEX l_ab ON l (a, b); \
             ANALYZE"
        ))
        .unwrap();
        let queries = [
            "SELECT a, b, w FROM o WHERE q > (SELECT 0.5 * sum(x) FROM l \
               WHERE l.a = o.a AND l.b = o.b AND d >= DATE '2020-06-01') ORDER BY a, b",
            "SELECT count(*), sum(q) FROM o WHERE (SELECT avg(y) FROM l \
               WHERE l.a = o.a AND l.b = o.b) < q / 2",
            "SELECT a, b FROM o WHERE q = (SELECT max(id) % 97 FROM l \
               WHERE l.b = o.b AND l.a = o.a) ORDER BY a, b",
            "SELECT count(*) FROM o WHERE w <> 'w3' AND q <= (SELECT min(x) + max(y) FROM l \
               WHERE l.a = o.a AND l.b = o.b AND y > 1)",
        ];
        let reference = |q: &str| q.replace("= o.a", "= o.a + 0");
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        for q in queries {
            let plan = outcome(&mut s, &format!("EXPLAIN {q}")).unwrap();
            assert!(
                !plan.iter().any(|l| l[0].contains("Subquery")),
                "{storage}: {plan:?}"
            );
            let r = reference(q);
            let rplan = outcome(&mut s, &format!("EXPLAIN {r}")).unwrap();
            assert!(
                rplan.iter().any(|l| l[0].contains("Subquery")),
                "{storage}: {rplan:?}"
            );
            let want = outcome(&mut s, &r);
            // Rows, or a count of some.
            assert!(
                want.as_ref()
                    .is_ok_and(|r| r.len() > 1 || r.first().is_some_and(|x| x[0] != "0")),
                "{storage}: {want:?}"
            );
            assert_eq!(outcome(&mut s, q), want, "{storage}: {q}");
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
        }
        // These keep the subquery.
        for q in [
            "SELECT count(*) FROM o WHERE q > (SELECT count(*) FROM l \
               WHERE l.a = o.a AND l.b = o.b)",
            "SELECT count(*) FROM o WHERE q > (SELECT sum(x) FROM l WHERE l.a = o.a)",
            "SELECT count(*) FROM o WHERE q > (SELECT coalesce(sum(x), 0) FROM l \
               WHERE l.a = o.a AND l.b = o.b)",
            "SELECT count(*) FROM o WHERE q > (SELECT 5 FROM l \
               WHERE l.a = o.a AND l.b = o.b LIMIT 1)",
            "SELECT count(*) FROM o WHERE q > (SELECT sum(x) / 0 FROM l \
               WHERE l.a = o.a AND l.b = o.b)",
        ] {
            let plan = outcome(&mut s, &format!("EXPLAIN {q}")).unwrap();
            assert!(
                plan.iter().any(|l| l[0].contains("Subquery")),
                "{storage}: {plan:?}"
            );
        }
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn semi_joins_on_a_unique_side_look_up() {
    // TPC-H Q20's subquery (issue #1): a semi join whose inner side has
    // each key once (its primary key) runs as an inner join looking the
    // outer table up by its index — the rows of the same query whose key
    // is an expression (so a semi join hashed), with NULL keys, `on`
    // beyond the keys, on workers.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(59)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE b (id INT PRIMARY KEY, k INT, v INT) WITH (storage = {storage}); \
             CREATE TABLE u (id INT PRIMARY KEY, name TEXT, w INT); \
             INSERT INTO b SELECT i, CASE WHEN i % 11 = 0 THEN NULL ELSE i * 37 % 3000 END, \
               i % 100 FROM generate_series(1, 30000) i; \
             INSERT INTO u SELECT i, 'n' || (i % 97), i % 50 FROM generate_series(0, 2999) i; \
             CREATE INDEX b_k ON b (k); \
             ANALYZE"
        ))
        .unwrap();
        let queries = [
            (
                "SELECT b.id, b.v FROM b WHERE b.k IN (SELECT id FROM u WHERE name = 'n5') \
                   ORDER BY b.id",
                "SELECT b.id, b.v FROM b WHERE b.k IN (SELECT id + 0 FROM u WHERE name = 'n5') \
                   ORDER BY b.id",
            ),
            (
                "SELECT count(*), sum(b.v) FROM b WHERE EXISTS (SELECT 1 FROM u \
                   WHERE u.id = b.k AND u.name = 'n7' AND u.w > b.v % 50)",
                "SELECT count(*), sum(b.v) FROM b WHERE EXISTS (SELECT 1 FROM u \
                   WHERE u.id + 0 = b.k AND u.name = 'n7' AND u.w > b.v % 50)",
            ),
        ];
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        for (q, reference) in queries {
            // A column table's rows found by an index cost more than its
            // scan hashed: the semi join stays.
            let plan = outcome(&mut s, &format!("EXPLAIN {q}")).unwrap();
            assert_eq!(
                plan.iter().any(|l| l[0].contains("Index Nested Loop")),
                storage == "row",
                "{storage}: {plan:?}"
            );
            let want = outcome(&mut s, reference);
            assert!(
                want.as_ref().is_ok_and(|r| r[0][0] != "0"),
                "{storage}: {want:?}"
            );
            assert_eq!(outcome(&mut s, q), want, "{storage}: {q}");
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
        }
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn correlated_subqueries_on_workers_agree() {
    // TPC-H Q20's shape (§M14.20 W6): a filter, or a projection, whose
    // subquery runs for each row — over a join's rows, or a pipeline's —
    // evaluated on workers: the rows of one thread, its first error where
    // it stops, and no error from the rows a LIMIT stops short of.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(53)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE o (id INT PRIMARY KEY, k INT, v INT, pad TEXT); \
             CREATE TABLE p (id INT PRIMARY KEY, name TEXT); \
             CREATE TABLE c (id INT PRIMARY KEY, g INT, v INT) WITH (storage = {storage}); \
             INSERT INTO o SELECT i, i * 37 % 700, i % 400, repeat('x', 60) \
               FROM generate_series(1, 20000) i; \
             INSERT INTO p SELECT i, 'p' || i FROM generate_series(0, 49) i; \
             INSERT INTO c SELECT i, i % 700, i * 7 % 1000 FROM generate_series(1, 20000) i; \
             DELETE FROM c WHERE id % 17 = 0; \
             CREATE INDEX c_g ON c (g); \
             ANALYZE"
        ))
        .unwrap();
        // (`id % 10 = 0` first: the subqueries run for a tenth of the rows.)
        let queries = [
            // Over a join's rows (TPC-H Q20's: a semi join's): a filter, a
            // projection.
            "SELECT id, k FROM o WHERE id % 10 = 0 AND k IN (SELECT id * 10 FROM p) \
               AND v > (SELECT 0.002 * sum(c.v) FROM c WHERE c.g = o.k)",
            "SELECT o.id, (SELECT count(*) FROM c WHERE c.g = o.k AND c.v < o.v) \
               FROM o JOIN p ON p.id = o.k % 50 WHERE o.id % 10 = 0 ORDER BY o.id",
            // A pipeline's.
            "SELECT id FROM o WHERE id % 10 = 0 AND v > (SELECT avg(v) FROM c WHERE c.g = o.k)",
            "SELECT id, (SELECT max(c.v) FROM c WHERE c.g = o.k) FROM o WHERE id % 10 = 0",
            // Nested: the inner one reads the row of the outer subquery.
            "SELECT id FROM o WHERE id % 10 = 0 AND v > (SELECT avg(c.v) FROM c \
               WHERE c.g = o.k AND c.v < (SELECT max(c2.v) FROM c c2 WHERE c2.g = c.g + 1))",
            // Errors: of the subquery's rows, after the subquery, and the
            // first in row order of two.
            "SELECT id FROM o WHERE id % 10 = 0 AND k IN (SELECT id * 10 FROM p) \
               AND (SELECT sum(c.v / (c.v - 300)) FROM c WHERE c.g = o.k) > 0",
            "SELECT id FROM o WHERE id % 10 = 0 \
               AND (SELECT count(*) FROM c WHERE c.g = o.k) / (id - 19000) >= 0",
            "SELECT o.id, (SELECT count(*) FROM c WHERE c.g = o.k) / (o.id - 19000), \
               CAST(CASE WHEN o.id = 12000 THEN 'x' ELSE '1' END AS INT) \
               FROM o JOIN p ON p.id = o.k % 50 WHERE o.id % 10 = 0",
            "SELECT id FROM o WHERE (SELECT count(*) FROM c WHERE c.g = o.k) / (6 - id) >= 0 \
               LIMIT 3",
            "SELECT id FROM o WHERE k IN (SELECT id * 37 FROM p) \
               AND (SELECT count(*) FROM c WHERE c.g = o.k) / (6 - id) >= 0 LIMIT 3",
            // A CTE's rows, which only the statement's thread has.
            "WITH w AS (SELECT g, v FROM c WHERE v < 100) \
               SELECT id FROM o WHERE id % 10 = 0 AND k IN (SELECT id * 10 FROM p) \
               AND v > (SELECT coalesce(sum(w.v), 0) FROM w WHERE w.g = o.k)",
        ];
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut row = session(&db, 0);
        let mut failed = Vec::new();
        let mut parallel = 0;
        for q in queries {
            let want = outcome(&mut one, q);
            let before = nucleus_sql::vector::parallel_runs();
            assert_eq!(outcome(&mut many, q), want, "{storage}: {q}");
            parallel += usize::from(nucleus_sql::vector::parallel_runs() > before);
            assert_eq!(outcome(&mut row, q), want, "{storage} rows: {q}");
            if let Err(e) = want {
                failed.push(e);
            }
        }
        assert_eq!(failed.len(), 3, "{storage}: {failed:?}");
        assert!(failed[2].contains("invalid input syntax"), "{failed:?}");
        // All but the CTE's, and the LIMITs' over a pipeline (its morsels
        // in parallel after the first's rows only, which suffice).
        assert!(parallel >= 9, "{storage}: {parallel} ran on workers");
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn joins_in_pipelines_agree() {
    // Hash joins probed as steps of the pipeline below them (§M14.20 W6):
    // joins over joins, the groupings and sorts above them, on workers —
    // the rows, their order and the first error of the row-at-a-time
    // executor and of one thread; a build side past work_mem leaves the
    // chain to the row-at-a-time join with the tables already made; a
    // recursive CTE's term makes its tables again each round.
    for storage in ["row", "column"] {
        let db = Database::open_on(
            Arc::new(SimPlatform::new(61)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap();
        let mut s = session(&db, 1024);
        s.execute(&format!(
            "CREATE TABLE f (id INT PRIMARY KEY, d INT, e INT, x BIGINT, s TEXT) \
               WITH (storage = {storage}); \
             CREATE TABLE d1 (id INT PRIMARY KEY, name TEXT, k INT, c CHAR(4)); \
             CREATE TABLE d2 (id INT PRIMARY KEY, label TEXT, w FLOAT); \
             INSERT INTO f SELECT i, i % 500, i % 61, i::bigint * 7919 % 100003, \
               CASE WHEN i % 9 = 0 THEN NULL ELSE 'v' || (i % 13) END \
               FROM generate_series(1, 40000) i; \
             INSERT INTO d1 SELECT i, 'd' || i, i % 7, 'c' || (i % 5) \
               FROM generate_series(0, 450) i WHERE i % 10 <> 3; \
             INSERT INTO d1 SELECT 1000 + i, 'dup', i % 7, NULL FROM generate_series(0, 20) i; \
             INSERT INTO d2 SELECT i, CASE WHEN i % 4 = 0 THEN NULL ELSE 'l' || i END, i / 4.0 \
               FROM generate_series(0, 50) i WHERE i <> 17; \
             ANALYZE"
        ))
        .unwrap();
        let queries = [
            // Joins over joins, a grouping above (TPC-H Q5's, Q9's shape).
            "SELECT d2.label, count(*), sum(f.x) FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON d1.k * 7 + f.e % 7 = d2.id GROUP BY d2.label",
            "SELECT d1.k, d2.w, sum(f.x * d2.w), min(f.s) FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON f.e = d2.id WHERE f.x % 3 <> 1 GROUP BY d1.k, d2.w",
            // Rows in order: a projection, a filter on both sides' columns.
            "SELECT f.id, d1.name, d2.label FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON f.e = d2.id WHERE f.id % 37 = 1 AND d2.w > d1.k",
            // Fan-out: a key matching many rows (`dup`).
            "SELECT f.id, a.id, b.id FROM f JOIN d1 a ON f.e % 7 = a.k \
               JOIN d1 b ON a.name = b.name WHERE f.id < 40",
            // Left joins: unmatched rows with NULLs, `on` beyond the keys.
            "SELECT f.id, d1.name, d2.label FROM f LEFT JOIN d1 ON f.d = d1.id \
               LEFT JOIN d2 ON f.e = d2.id AND d2.w < 10 WHERE f.id % 53 = 2",
            "SELECT count(*), count(d1.id), count(d2.id) FROM f \
               LEFT JOIN d1 ON f.d = d1.id AND d1.c <> 'c1' JOIN d2 ON f.e = d2.id",
            "SELECT f.id, d1.name, d2.id FROM f JOIN d1 ON f.d = d1.id \
               LEFT JOIN d2 ON f.e = d2.id AND d2.w > f.id % 7 WHERE f.id % 29 = 4",
            // Semi and anti joins in the chain, with `on` beyond the keys.
            "SELECT d2.id, count(*) FROM f JOIN d2 ON f.e = d2.id \
               WHERE f.d IN (SELECT id FROM d1 WHERE k = 3) GROUP BY d2.id",
            "SELECT count(*), sum(f.x) FROM f JOIN d2 ON f.e = d2.id \
               WHERE NOT EXISTS (SELECT 1 FROM d1 WHERE d1.id = f.d AND d1.k > f.e % 5)",
            "SELECT count(*) FROM f WHERE EXISTS (SELECT 1 FROM d1 WHERE d1.id = f.d \
               AND d1.name <> f.s) AND f.e IN (SELECT id FROM d2 WHERE w > 3)",
            // Text keys, NULL keys.
            "SELECT f.s, d1.c, count(*) FROM f JOIN d1 ON f.s = 'v' || d1.k \
               JOIN d2 ON f.e = d2.id GROUP BY f.s, d1.c",
            // Errors: in a join's `on`, in the projection above, the first
            // of two in row order (a batch run again a row at a time).
            "SELECT count(*) FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON f.e = d2.id AND 100 / (d2.id - 20) > f.e - 100",
            "SELECT f.id, 100 / (f.id - 31000) FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON f.e = d2.id",
            "SELECT f.id, CAST(CASE WHEN f.id = 24400 THEN 'x' ELSE '1' END AS INT), \
               10 / (f.id - 30000) FROM f JOIN d1 ON f.d = d1.id JOIN d2 ON f.e = d2.id",
            // Sorted, limited.
            "SELECT f.id, d1.name FROM f JOIN d1 ON f.d = d1.id JOIN d2 ON f.e = d2.id \
               ORDER BY d2.w DESC, f.id LIMIT 25",
            "SELECT f.id FROM f JOIN d1 ON f.d = d1.id JOIN d2 ON f.e = d2.id \
               WHERE 10 / (40000 - f.id) >= 0 LIMIT 5",
            // A build side that is itself joins (made by its own pipeline).
            "SELECT count(*), sum(f.x) FROM f JOIN (SELECT d1.id, d2.w FROM d1 \
               JOIN d2 ON d1.k = d2.id) j ON f.d = j.id",
            // A correlated subquery whose plan holds the joins.
            "SELECT d2.id, (SELECT count(*) FROM f JOIN d1 ON f.d = d1.id \
               WHERE f.e = d2.id AND d1.k = 2) FROM d2 ORDER BY d2.id",
            // A recursive CTE's term: its tables made again each round.
            "WITH RECURSIVE r(n, v) AS (SELECT 0, 5 UNION ALL \
               SELECT r.n + 1, (f.x % 50)::int FROM f JOIN r ON f.e = r.v \
               JOIN d2 ON f.e = d2.id WHERE r.n < 4 AND f.id % 101 = r.n) \
               SELECT n, count(*), sum(v) FROM r GROUP BY n ORDER BY n",
        ];
        let mut one = session(&db, 1024);
        one.execute("SET parallel_workers = 1").unwrap();
        let mut many = session(&db, 1024);
        many.execute("SET parallel_workers = 4").unwrap();
        let mut row = session(&db, 0);
        let mut tiny = session(&db, 3);
        let mut small = session(&db, 1024);
        small
            .execute("SET parallel_workers = 4; SET work_mem = '64kB'")
            .unwrap();
        let mut failed = Vec::new();
        let mut parallel = 0;
        for q in queries {
            let want = outcome(&mut row, q);
            assert_eq!(outcome(&mut one, q), want, "{storage} one thread: {q}");
            assert_eq!(outcome(&mut tiny, q), want, "{storage} batches of 3: {q}");
            let before = nucleus_sql::vector::parallel_runs();
            assert_eq!(outcome(&mut many, q), want, "{storage} workers: {q}");
            parallel += usize::from(nucleus_sql::vector::parallel_runs() > before);
            // Past work_mem a grouping's or a join's order may be its own.
            let sorted = |r: Result<Vec<Vec<String>>, String>| {
                r.map(|mut rows| {
                    rows.sort();
                    rows
                })
            };
            assert_eq!(
                sorted(outcome(&mut small, q)),
                sorted(want.clone()),
                "{storage} past work_mem: {q}"
            );
            if let Err(e) = want {
                failed.push(e);
            }
        }
        assert_eq!(failed.len(), 3, "{storage}: {failed:?}");
        assert!(failed[2].contains("invalid input syntax"), "{failed:?}");
        assert!(parallel >= 12, "{storage}: {parallel} ran on workers");
        // A build side past work_mem in the middle of the chain: the joins
        // above it made once, its rows taken by the row-at-a-time join.
        let q = "SELECT d2.id, count(*), sum(a.x) FROM f a JOIN f b ON a.id = b.x \
                 JOIN d2 ON a.e = d2.id GROUP BY d2.id";
        let want = outcome(&mut row, q);
        assert_eq!(
            outcome(&mut small, q).map(|mut r| {
                r.sort();
                r
            }),
            want.map(|mut r| {
                r.sort();
                r
            }),
            "{storage}: a stashed side"
        );
        // EXPLAIN ANALYZE: one thread, every node measured.
        let mut s = session(&db, 1024);
        let plan = outcome(
            &mut s,
            "EXPLAIN ANALYZE SELECT d2.label, count(*) FROM f JOIN d1 ON f.d = d1.id \
               JOIN d2 ON f.e = d2.id GROUP BY d2.label",
        )
        .unwrap();
        let text: Vec<String> = plan.into_iter().flatten().collect();
        assert!(text.iter().any(|l| l.contains("Hash Join")), "{text:?}");
        assert!(
            text.iter()
                .all(|l| l.starts_with("Execution") || l.contains("actual rows=")),
            "{text:?}"
        );
    }
}

#[test]
fn case_by_batches_agrees() {
    // `CASE` a batch at a time (§M14.20 W6): each `WHEN` over the rows no
    // earlier one took, a `THEN` over the rows it takes — so an error in
    // a branch no row takes does not come —, `ELSE` over the rest; and the
    // expressions still evaluated a row at a time reading only their
    // columns.
    let db = database();
    let queries: Vec<String> = [
        "SELECT id, CASE WHEN a > 5 THEN 'big' WHEN a > 0 THEN 'small' WHEN a IS NULL \
           THEN NULL ELSE 'neg' END FROM t ORDER BY id",
        "SELECT id, CASE WHEN a > 5 THEN a * 10 WHEN f > 3 THEN f END FROM t ORDER BY id",
        "SELECT id, CASE WHEN ok THEN n WHEN NOT ok THEN a ELSE 0 END FROM t ORDER BY id",
        "SELECT id, CASE a WHEN 1 THEN 'one' WHEN 2 THEN 'two' WHEN NULL THEN 'null' \
           ELSE s END FROM t ORDER BY id",
        "SELECT id, CASE m WHEN 'ok' THEN d ELSE d + 1 END FROM t ORDER BY id",
        "SELECT id, CASE WHEN id = 50 THEN 0 ELSE 100 / (id - 50) END FROM t ORDER BY id",
        "SELECT id, CASE WHEN a > 0 THEN CASE WHEN b % 2 = 0 THEN 'pe' ELSE 'po' END \
           ELSE CASE WHEN ok THEN 'nt' END END FROM t ORDER BY id",
        "SELECT count(*) FROM t WHERE CASE WHEN a > 0 THEN f > 2 ELSE ok END",
        "SELECT CASE WHEN a > 0 THEN 'p' ELSE 'n' END, count(*), sum(b) FROM t GROUP BY 1 \
           ORDER BY 1",
        "SELECT sum(CASE WHEN m = 'happy' THEN b ELSE 0 END), \
           sum(CASE WHEN m = 'sad' THEN n END) FROM t",
        "SELECT id, CASE WHEN big IS NOT NULL THEN length(big) END FROM t ORDER BY id",
        // A row at a time, their columns only.
        "SELECT id, s ILIKE 'NAME 1%', s LIKE '%' || (id % 10) FROM t WHERE id % 7 = 3 \
           ORDER BY id",
        "SELECT id, (SELECT max(u.b) FROM t u WHERE u.a = t.a AND u.id < 40) FROM t \
           WHERE id % 50 = 1 ORDER BY id",
        // Errors: in a branch taken, in a WHEN past those that took the
        // row, in the ELSE.
        "SELECT id, CASE WHEN id > 2000 THEN 100 / (id - 2500) ELSE 1 END FROM t ORDER BY id",
        "SELECT id, CASE WHEN id < 100 THEN 1 WHEN 100 / (id - 700) > 0 THEN 2 END \
           FROM t ORDER BY id",
        "SELECT id, CASE WHEN id < 2990 THEN 1 ELSE s::int END FROM t ORDER BY id",
    ]
    .iter()
    .map(|q| q.to_string())
    .collect();
    assert_eq!(agree(&db, &queries), 3, "the error cases fail");
}

#[test]
fn index_entries_fetch_their_rows_a_group_at_a_time() {
    // A secondary index's entries fetch their rows by primary key a group
    // at a time (issue #1): the rows, in the index's order, are what a
    // scan finds — many to a value (several groups), some deleted and
    // updated, a transaction's own uncommitted changes, `LIMIT`.
    let db = Database::open_on(
        Arc::new(SimPlatform::new(68)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let mut s = session(&db, 1024);
    s.execute(
        "CREATE TABLE g (id INT PRIMARY KEY, a INT, t TEXT); \
         INSERT INTO g SELECT i, i % 40, repeat('x', i % 300) FROM generate_series(1, 4000) i; \
         CREATE INDEX g_a ON g (a); \
         DELETE FROM g WHERE id % 9 = 0; \
         UPDATE g SET t = 'updated' WHERE id % 5 = 0; \
         ANALYZE",
    )
    .unwrap();
    let plan = outcome(&mut s, "EXPLAIN SELECT id, t FROM g WHERE a = 7").unwrap();
    assert!(plan.iter().any(|l| l[0].contains("g_a")), "{plan:?}");
    let check = |s: &mut Session| {
        for a in [0, 7, 13, 39, 41] {
            for tail in ["", " LIMIT 1", " LIMIT 11"] {
                let q = format!("SELECT id, t FROM g WHERE a = {a} ORDER BY id{tail}");
                let r = format!("SELECT id, t FROM g WHERE a + 0 = {a} ORDER BY id{tail}");
                assert_eq!(outcome(s, &q).unwrap(), outcome(s, &r).unwrap(), "{q}");
            }
        }
    };
    check(&mut s);
    s.execute("BEGIN; UPDATE g SET t = 'mine' WHERE id % 7 = 0; DELETE FROM g WHERE id % 11 = 0")
        .unwrap();
    check(&mut s);
    s.execute("ROLLBACK").unwrap();
    check(&mut s);
}

/// A filter's conjunctions — terms of NULL truth among them, a later term
/// that fails — agree row at a time and by batches: the batch narrows its
/// rows a term at a time, a term evaluated where none before it was FALSE
/// (as a row's `AND` evaluates it), so its error is raised where a row's is.
#[test]
fn conjunctions_narrow_as_a_rows_and_does() {
    let db = database();
    let queries: Vec<String> = [
        "SELECT id FROM t WHERE a > 0 AND ok AND f < 3 ORDER BY id",
        "SELECT id FROM t WHERE ok AND a < 5 AND n > 10 AND d < DATE '2026-06-01' ORDER BY id",
        "SELECT count(*) FROM t WHERE a IS NULL AND b > 100 AND s LIKE 'name 1%'",
        "SELECT id FROM t WHERE (a > 0 AND f > 1) AND (ok OR a < -5) ORDER BY id",
        // FALSE everywhere: the division is never reached.
        "SELECT id FROM t WHERE id < 0 AND 10 / (b - b) > 1",
        // NULL where `a` is: the division is reached there, and fails.
        "SELECT id FROM t WHERE a > 100 AND 10 / (b - b) > 1",
        "SELECT id FROM t WHERE id > 0 AND f > 100 AND 10 / (b - b) > 1",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(agree(&db, &queries), 2);
}

/// A narrow decimal column against a constant — on either side, of
/// either scale, and past 64 bits — compares as a row compares it.
#[test]
fn narrow_decimals_compare_with_constants_as_rows_do() {
    let db = database();
    let mut queries = Vec::new();
    for op in ["=", "<>", "<", "<=", ">", ">="] {
        for c in [
            "10",
            "10.5",
            "16.67",
            "-3",
            "123456789012345678901234567890",
        ] {
            queries.push(format!(
                "SELECT count(*) FROM t WHERE n {op} {c} AND id % 2 = 0"
            ));
            queries.push(format!(
                "SELECT id FROM t WHERE {c} {op} n ORDER BY id LIMIT 7"
            ));
        }
    }
    assert_eq!(agree(&db, &queries), 0);
}

/// Rows read by columns far apart — values passed over by the bytes of
/// their tags, `NULL`s, short and long texts among them — read as a row
/// reads them.
#[test]
fn columns_passed_over_read_as_a_row_reads_them() {
    let db = database();
    let queries: Vec<String> = [
        "SELECT id, big IS NULL FROM t WHERE id % 97 = 1 ORDER BY id",
        "SELECT sum(b), count(m) FROM t WHERE d > DATE '2026-03-01'",
        "SELECT id, m FROM t WHERE a IS NULL ORDER BY id",
        "SELECT count(*) FROM t WHERE m = 'ok' AND length(big) > 10",
        "SELECT r, d FROM t WHERE s LIKE 'name 3%' ORDER BY id LIMIT 20",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(agree(&db, &queries), 0);
}

/// Distinct aggregates over the same arguments, grouped twice by batches
/// (the distinct values first, then each group's): the rows a row at a
/// time gives, in its order — NULLs among the values and the keys, no
/// rows, no groups; others (different arguments, `ORDER BY` inside)
/// a row at a time as before.
#[test]
fn distinct_aggregates_answer_as_rows_do() {
    let db = database();
    let queries: Vec<String> = [
        "SELECT a, count(DISTINCT b % 7) FROM t GROUP BY a",
        "SELECT m, s, count(DISTINCT a), sum(DISTINCT a), min(DISTINCT a) FROM t GROUP BY m, s",
        "SELECT count(DISTINCT a), sum(DISTINCT a) FROM t",
        "SELECT count(DISTINCT a) FROM t WHERE id < 0",
        "SELECT a, count(DISTINCT a) FROM t WHERE id < 0 GROUP BY a",
        "SELECT ok, count(DISTINCT s) FROM t GROUP BY ok",
        "SELECT d, count(DISTINCT n) FROM t WHERE id % 3 = 0 GROUP BY d",
        "SELECT a, count(DISTINCT b % 5 + CASE WHEN ok THEN 10 ELSE 0 END) FROM t GROUP BY a",
        "SELECT m, count(DISTINCT a), count(DISTINCT s) FROM t GROUP BY m",
        "SELECT m, count(DISTINCT a), count(*) FROM t GROUP BY m",
        "SELECT m, string_agg(DISTINCT s, ',' ORDER BY s) FROM t GROUP BY m",
        "SELECT a, avg(DISTINCT f) FROM t GROUP BY a",
        "SELECT a, count(DISTINCT b), max(DISTINCT b) FROM t WHERE id > 5 GROUP BY a",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(agree(&db, &queries), 0);
}
