// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `LISTEN` and `NOTIFY` (PLAN.md §M30 A7) between sessions: what is
//! heard, when and in which order.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

/// (By the system's clock, which a statement's timeout is told by.)
fn db() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::in_memory()).unwrap())
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e.code.to_string(),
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

/// What came: `channel payload`.
fn heard(s: &mut Session, wait: u32) -> Vec<String> {
    rows(s, &format!("NOTIFICATIONS WAIT {wait}"))
        .into_iter()
        .map(|r| r.rsplit_once(' ').unwrap().0.to_string())
        .collect()
}

#[test]
fn sent_at_the_commit() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    assert_eq!(code(&mut a, "NOTIFICATIONS"), "55000");
    run(&mut a, "LISTEN x");
    run(&mut b, "NOTIFY x, 'one'");
    run(&mut b, "NOTIFY y, 'not mine'");
    assert_eq!(heard(&mut a, 0), ["x one"]);
    assert!(heard(&mut a, 0).is_empty());
    // In a block: at its end, each once, in their order.
    run(&mut b, "BEGIN");
    for p in ["2", "1", "2", "3"] {
        rows(&mut b, &format!("SELECT nc_notify('x', '{p}')"));
    }
    run(&mut b, "SAVEPOINT s");
    run(&mut b, "NOTIFY x, 'undone'");
    run(&mut b, "ROLLBACK TO s");
    run(&mut b, "NOTIFY x");
    assert!(heard(&mut a, 0).is_empty());
    run(&mut b, "COMMIT");
    assert_eq!(heard(&mut a, 0), ["x 2", "x 1", "x 3", "x "]);
    // Rolled back, and failed: none.
    for last in ["ROLLBACK", "COMMIT"] {
        run(&mut b, "BEGIN");
        run(&mut b, "NOTIFY x, 'never'");
        assert_eq!(code(&mut b, "SELECT 1 / 0"), "22012");
        run(&mut b, last);
    }
    assert!(heard(&mut a, 0).is_empty());
    // Of the rows a statement reads.
    rows(
        &mut b,
        "SELECT nc_notify('x', i::text) FROM generate_series(1, 3) i",
    );
    assert_eq!(heard(&mut a, 0), ["x 1", "x 2", "x 3"]);
}

#[test]
fn channels_are_the_transactions_too() {
    let kv = db();
    let (mut a, mut b) = (Session::new(Arc::clone(&kv)), Session::new(kv));
    let mine = "SELECT name FROM nc_catalog.listening_channels ORDER BY name";
    run(&mut a, "BEGIN");
    run(&mut a, "LISTEN x");
    run(&mut b, "NOTIFY x, 'too early'");
    run(&mut a, "NOTIFY x, 'own'");
    assert_eq!(code(&mut a, "NOTIFICATIONS"), "25001");
    run(&mut a, "ROLLBACK");
    assert!(rows(&mut a, mine).is_empty());
    run(&mut a, "BEGIN");
    run(&mut a, "LISTEN x");
    run(&mut a, "LISTEN x");
    run(&mut a, "LISTEN y");
    run(&mut a, "NOTIFY x, 'own'");
    run(&mut a, "COMMIT");
    assert_eq!(rows(&mut a, mine), ["x", "y"]);
    assert_eq!(heard(&mut a, 0), ["x own"]);
    run(&mut a, "BEGIN");
    run(&mut a, "UNLISTEN *");
    run(&mut b, "NOTIFY y, 'still'");
    run(&mut a, "ROLLBACK");
    run(&mut a, "UNLISTEN x");
    run(&mut b, "NOTIFY x, 'no more'");
    assert_eq!(heard(&mut a, 0), ["y still"]);
    // What `DISCARD ALL` leaves: nothing.
    run(&mut b, "NOTIFY y, 'unread'");
    run(&mut a, "DISCARD ALL");
    assert_eq!(code(&mut a, "NOTIFICATIONS"), "55000");
    run(&mut a, "LISTEN y");
    assert!(heard(&mut a, 0).is_empty());
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_wait_is_ended_by_what_comes() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    run(&mut a, "LISTEN x");
    let requests = Arc::clone(a.requests());
    let waits = std::thread::spawn(move || {
        let first = heard(&mut a, 30_000);
        (first, code(&mut a, "NOTIFICATIONS WAIT 30000"))
    });
    std::thread::sleep(std::time::Duration::from_millis(20));
    run(&mut Session::new(kv), "NOTIFY x, 'now'");
    std::thread::sleep(std::time::Duration::from_millis(50));
    requests.client_gone();
    let start = std::time::Instant::now();
    let (first, then) = waits.join().unwrap();
    assert_eq!(
        (first.as_slice(), then.as_str()),
        (&["x now".to_string()][..], "57014")
    );
    assert!(start.elapsed().as_secs() < 20);
}

/// Sessions that count one row up, each saying what it wrote: heard as
/// the commits were, 1 to the last, whoever was quicker to say so.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn in_the_order_of_the_commits() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    run(&mut a, "CREATE TABLE t (n int)");
    run(&mut a, "INSERT INTO t VALUES (0)");
    run(&mut a, "LISTEN x");
    const EACH: usize = 60;
    let all: Vec<_> = (0..4)
        .map(|_| {
            let mut s = Session::new(Arc::clone(&kv));
            std::thread::spawn(move || {
                let mut done = 0;
                while done < EACH {
                    let sql = "WITH w AS (UPDATE t SET n = n + 1 RETURNING n) \
                               SELECT nc_notify('x', n::text) FROM w";
                    match s.execute(sql) {
                        Ok(_) => done += 1,
                        Err(e) => assert_eq!(e.code, "40001"),
                    }
                }
            })
        })
        .collect();
    for t in all {
        t.join().unwrap();
    }
    let want: Vec<String> = (1..=4 * EACH).map(|n| format!("x {n}")).collect();
    assert_eq!(heard(&mut a, 0), want);
}

#[test]
fn refused() {
    let mut s = Session::new(db());
    let long = "x".repeat(8000);
    for (sql, want) in [
        (format!("NOTIFY x, '{long}'"), "22023"),
        ("SELECT nc_notify('', 'x')".into(), "22023"),
        ("SELECT nc_notify(NULL, 'x')".into(), "22023"),
        (format!("SELECT nc_notify('{}', '')", &long[..64]), "22023"),
        ("LISTEN 'x'".into(), "42601"),
        ("NOTIFY x, 1".into(), "42601"),
        ("NOTIFICATIONS WAIT soon".into(), "42601"),
    ] {
        assert_eq!(code(&mut s, &sql), want, "{}", &sql[..sql.len().min(60)]);
    }
    run(&mut s, &format!("NOTIFY x, '{}'", &long[1..]));
}
