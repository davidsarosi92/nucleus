// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Continuous materialized views (PLAN.md §M17 TS5) beyond
//! `slt/100_time_series.slt`: writers inserting, updating and deleting in
//! a table partitioned by day while refreshes run — a read of the
//! real-time view is, in any snapshot, the view's query; the view
//! refreshed at the end is it; on every storage.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::types::Value;
use nucleus_sql::{Output, Session};

const STORAGES: &[&str] = &["", "WITH (storage = column)", "WITH (engine = lsm)"];

const QUERY: &str = "SELECT time_bucket(interval '1 hour', at) AS hour, dev, count(*) AS n, \
                     sum(v) AS total FROM r GROUP BY hour, dev";

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("{sql}: {o:?}"),
    }
}

fn retried(s: &mut Session, sql: &str) {
    loop {
        match s.execute(sql) {
            Ok(_) => return,
            Err(e) if e.code == "40001" => {
                let _ = s.execute("ROLLBACK");
            }
            Err(e) => panic!("{sql}: {} {}", e.code, e.message),
        }
    }
}

/// The view's rows and its query's, read in one snapshot.
fn both(s: &mut Session, view: &str) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    loop {
        s.execute("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let v = s.execute(&format!("SELECT * FROM {view} ORDER BY 1, 2"));
        let q = s.execute(&format!("{QUERY} ORDER BY 1, 2"));
        let _ = s.execute("COMMIT");
        match (v, q) {
            (Ok(mut v), Ok(mut q)) => {
                let take = |o: Option<Output>| match o {
                    Some(Output::Rows { rows, .. }) => rows,
                    o => panic!("{o:?}"),
                };
                return (take(v.pop()), take(q.pop()));
            }
            (Err(e), _) | (_, Err(e)) if e.code == "40001" => {}
            (Err(e), _) | (_, Err(e)) => panic!("{} {}", e.code, e.message),
        }
    }
}

fn run(storage: &str, seed: u64) {
    const WRITERS: u64 = 4;
    const EACH: u64 = 80;
    let kv: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(seed)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let mut s = Session::new(Arc::clone(&kv));
    s.execute(&format!(
        "CREATE TABLE r (id INT, at TIMESTAMP NOT NULL, dev INT, v INT) \
         PARTITION BY RANGE (at) EVERY (interval '1 day') {storage}; CREATE INDEX r_id ON r (id)"
    ))
    .unwrap();
    s.execute(
        "INSERT INTO r SELECT i, timestamp '2026-12-10 00:00' + i * interval '17 minutes', i % 3, i \
         FROM generate_series(1, 200) AS g (i)",
    )
    .unwrap();
    s.execute(&format!(
        "CREATE MATERIALIZED VIEW live WITH (continuous) AS {QUERY}"
    ))
    .unwrap();
    s.execute(&format!(
        "CREATE MATERIALIZED VIEW kept WITH (continuous, realtime = false) AS {QUERY}"
    ))
    .unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let mut writers = Vec::new();
        for w in 0..WRITERS {
            let kv = Arc::clone(&kv);
            writers.push(sc.spawn(move || {
                let mut s = Session::new(kv);
                let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(w + 1);
                for i in 0..EACH {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let id = (x >> 33) % 300;
                    let minutes = (x >> 13) % (4 * 24 * 60);
                    let sql = match (x >> 20) % 5 {
                        0 | 1 => format!(
                            "INSERT INTO r VALUES ({}, timestamp '2026-12-09 00:00' + interval '{minutes} minutes', {}, {i})",
                            1000 + w * 1000 + i,
                            w % 3
                        ),
                        2 => format!(
                            "UPDATE r SET at = at + interval '{minutes} seconds', v = v + 1 WHERE id = {id}"
                        ),
                        3 => format!("DELETE FROM r WHERE id = {id}"),
                        _ => format!(
                            "BEGIN; UPDATE r SET dev = dev + 1 WHERE id = {id}; \
                             DELETE FROM r WHERE id = {}; COMMIT",
                            id + 1
                        ),
                    };
                    retried(&mut s, &sql);
                }
            }));
        }
        // Refreshes and checked reads while they write.
        let kv = Arc::clone(&kv);
        let stop = &stop;
        let checker = sc.spawn(move || {
            let mut s = Session::new(kv);
            let mut checks = 0;
            while !stop.load(Ordering::SeqCst) {
                let (v, q) = both(&mut s, "live");
                assert_eq!(
                    v, q,
                    "the real-time view is its query ({storage}, seed {seed})"
                );
                checks += 1;
                for view in ["live", "kept"] {
                    retried(&mut s, &format!("REFRESH MATERIALIZED VIEW {view}"));
                }
            }
            checks
        });
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        assert!(checker.join().unwrap() > 0);
    });
    let (v, q) = both(&mut s, "live");
    assert_eq!(v, q);
    retried(&mut s, "REFRESH MATERIALIZED VIEW kept");
    let (v, q) = both(&mut s, "kept");
    assert_eq!(
        v, q,
        "refreshed, the view is its query ({storage}, seed {seed})"
    );
    // Refreshed, its log is empty: a refresh again changes nothing.
    retried(&mut s, "REFRESH MATERIALIZED VIEW live");
    let before = rows(&mut s, "SELECT * FROM live ORDER BY 1, 2");
    retried(&mut s, "REFRESH MATERIALIZED VIEW live");
    assert_eq!(before, rows(&mut s, "SELECT * FROM live ORDER BY 1, 2"));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_continuous_view_is_its_query_while_writers_run() {
    for storage in STORAGES {
        for seed in 1..=3 {
            run(storage, seed);
        }
    }
}
