// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Deleted rows swept by their table (`Kv::vacuum_garbage`, what the
//! server's maintenance thread runs): a dropped, truncated or emptied
//! table's tombstones and the versions under them, and a queue's taken
//! jobs, gone without a whole `VACUUM` — nothing writes their leaves
//! again, so before they stayed under every scan till one.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::Session;

fn open() -> Arc<Database> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(3)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn versions(db: &Database) -> u64 {
    db.engine().version_count().unwrap()
}

/// The maintenance thread's turn, as often as it finds work.
fn sweep(db: &Database) -> u64 {
    let mut removed = 0;
    while db.garbage_due() {
        removed += db.vacuum_garbage(&mut || true).unwrap();
    }
    removed
}

fn load(s: &mut Session, table: &str, rows: u32) {
    run(
        s,
        &format!("CREATE TABLE {table} (id int PRIMARY KEY, tag text, n int)"),
    );
    run(s, &format!("CREATE INDEX ON {table} (tag)"));
    run(
        s,
        &format!(
            "INSERT INTO {table} SELECT i, 'tag' || (i % 50), i FROM generate_series(1, {rows}) AS g(i)"
        ),
    );
}

#[test]
fn a_dropped_or_emptied_table_is_swept_alone() {
    let db = open();
    let kv: Arc<dyn Kv> = db.clone();
    let mut s = Session::new(kv);
    load(&mut s, "kept", 3000);
    let base = versions(&db);
    for how in ["DROP TABLE t", "TRUNCATE t", "DELETE FROM t"] {
        load(&mut s, "t", 5000);
        run(&mut s, how);
        if how != "DROP TABLE t" {
            run(&mut s, "DROP TABLE t");
        }
        assert!(db.garbage_due(), "{how}");
        assert!(sweep(&db) >= 2 * 2 * 5000, "{how}: rows and index entries");
        // What is left: the other table, and the catalog's few deletes
        // (under the thousand a group waits for).
        let left = versions(&db);
        assert!(left < base + 200, "{how}: {left} versions, {base} before");
    }
    // The other table untouched.
    match s
        .execute("SELECT count(*), count(DISTINCT tag) FROM kept")
        .unwrap()
        .pop()
        .unwrap()
    {
        nucleus_sql::Output::Rows { rows, .. } => {
            assert_eq!(rows[0][0].render(), "3000");
            assert_eq!(rows[0][1].render(), "50");
        }
        o => panic!("{o:?}"),
    }
}

#[test]
fn small_dropped_tables_are_swept_too() {
    // Under the thousand a table's deletes wait for — but each dropped
    // whole, so swept at once (its sweep reads only what it left).
    let db = open();
    let kv: Arc<dyn Kv> = db.clone();
    let mut s = Session::new(kv);
    let base = versions(&db);
    // All made first: no later write to their leaves drops what the
    // drops left there.
    for i in 0..30 {
        load(&mut s, &format!("small{i}"), 20);
    }
    for i in 0..30 {
        run(&mut s, &format!("DROP TABLE small{i}"));
    }
    sweep(&db);
    let left = versions(&db);
    // The catalog's deletes (its own group, under its thousand) left.
    assert!(left < base + 30 * 12, "{left} versions, {base} before");
    // Their records went with their sweeps: what is left is the catalog's
    // groups, their tombstones waiting.
    assert!(
        db.engine().garbage_groups() < 10,
        "{}",
        db.engine().garbage_groups()
    );
    // A table emptied by DELETE is not dropped whole: it waits.
    load(&mut s, "t", 20);
    run(&mut s, "DELETE FROM t");
    assert!(!db.garbage_due());
}

#[test]
fn a_queue_stays_small() {
    // Jobs put at the end and taken from the front: the keys taken are
    // never written again.
    let db = open();
    let kv: Arc<dyn Kv> = db.clone();
    let mut s = Session::new(kv);
    run(&mut s, "CREATE TABLE q (id bigint PRIMARY KEY, body text)");
    let mut most = 0;
    for round in 0..40 {
        let from = round * 500;
        run(
            &mut s,
            &format!(
                "INSERT INTO q SELECT i, repeat('x', 100) FROM generate_series({}, {}) AS g(i)",
                from,
                from + 499
            ),
        );
        run(&mut s, &format!("DELETE FROM q WHERE id < {}", from + 250));
        sweep(&db);
        most = most.max(versions(&db));
    }
    // 250 jobs left at each round's end; a thousand tombstones (and the
    // rows under them) wait for a sweep at most.
    assert!(most < 3000, "{most} versions at most");
}
