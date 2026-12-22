// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A table without a primary key: its hidden row ids handed out ahead of
//! the transactions using them (gh #60), so concurrent inserts neither
//! conflict nor reuse an id — a row given an id twice would overwrite
//! another, so the counts below are exact.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session};

fn open_on(p: &Arc<SimPlatform>) -> Arc<dyn Kv> {
    Arc::new(Database::open_on(p.clone(), Path::new("/db"), Options::default()).unwrap())
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn one(s: &mut Session, sql: &str) -> String {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows[0][0].render(),
        o => panic!("{o:?}"),
    }
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn concurrent_inserts_into_a_table_without_a_key_do_not_conflict() {
    let p = Arc::new(SimPlatform::new(7));
    let kv = open_on(&p);
    run(&mut Session::new(kv.clone()), "CREATE TABLE t (n int)");
    std::thread::scope(|scope| {
        for w in 0..8 {
            let kv = kv.clone();
            scope.spawn(move || {
                let mut s = Session::new(kv);
                for i in 0..50 {
                    // Autocommit, one row; then a transaction of several.
                    run(&mut s, &format!("INSERT INTO t VALUES ({})", w * 1000 + i));
                }
                run(
                    &mut s,
                    &format!(
                        "BEGIN; INSERT INTO t SELECT {w} FROM generate_series(1, 100); COMMIT"
                    ),
                );
            });
        }
    });
    let mut s = Session::new(kv);
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "1200");
    // Every autocommit row there (the transactions' values 0–7 among them).
    assert_eq!(one(&mut s, "SELECT count(DISTINCT n) FROM t"), "400");
}

#[test]
fn hidden_row_ids_are_never_handed_out_twice() {
    let p = Arc::new(SimPlatform::new(8));
    let kv = open_on(&p);
    let (mut s, mut other) = (Session::new(kv.clone()), Session::new(kv.clone()));
    run(&mut s, "CREATE TABLE t (n int)");
    // Two sessions' transactions open at once, each with rows.
    run(&mut s, "BEGIN; INSERT INTO t VALUES (1), (2)");
    run(&mut other, "BEGIN; INSERT INTO t VALUES (3)");
    run(&mut other, "COMMIT");
    run(&mut s, "COMMIT");
    // A transaction rolled back leaves its ids unused, not handed out again
    // to rows that would then overwrite others; a batch past a run.
    run(&mut s, "BEGIN; INSERT INTO t VALUES (-1), (-2); ROLLBACK");
    run(
        &mut s,
        "INSERT INTO t SELECT -3 FROM generate_series(1, 5000)",
    );
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "5003");
    drop((s, other));
    drop(kv);
    // Reopened: the ids go on past what was reserved.
    let kv = open_on(&p);
    let mut s = Session::new(kv);
    run(
        &mut s,
        "INSERT INTO t SELECT -4 FROM generate_series(1, 100)",
    );
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "5103");
    run(&mut s, "TRUNCATE t; INSERT INTO t VALUES (1), (2)");
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "2");
}
