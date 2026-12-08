// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The server's hybrid logical clock (PLAN.md §M16.7 Y1, Y3): it only
//! goes forward, past any device's clock seen, but no further than 5
//! minutes past its wall clock.  A test binary of its own, since the
//! clock is the process's.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::parser::parse;
use nucleus_sql::{Output, Session, Value};

fn db(history: u64) -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(7)),
            Path::new("/db"),
            Options {
                history,
                ..Options::default()
            },
        )
        .unwrap(),
    )
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap();
}

fn one(s: &mut Session, sql: &str, params: &[Value]) -> Value {
    let stmt = parse(sql).unwrap().remove(0);
    match s.run(&stmt, params).unwrap() {
        Output::Rows { mut rows, .. } => rows.remove(0).remove(0),
        other => panic!("{other:?}"),
    }
}

fn texts(s: &mut Session, sql: &str, params: &[Value]) -> Vec<String> {
    let stmt = parse(sql).unwrap().remove(0);
    match s.run(&stmt, params).unwrap() {
        Output::Rows { rows, .. } => rows.iter().map(|r| r[0].render()).collect(),
        other => panic!("{other:?}"),
    }
}

/// An answer's member, as text.
fn at(s: &mut Session, answer: &Value, path: &str) -> String {
    texts(
        s,
        &format!("SELECT ($1::json) #>> '{{{path}}}'"),
        std::slice::from_ref(answer),
    )
    .remove(0)
}

/// `SYNC` with a device's writes (JSON objects, in order) and one shape.
fn push(s: &mut Session, device: &str, query: &str, writes: &[String], acked: u64) -> Value {
    let req = format!(
        r#"{{"device": "{device}", "acked": {acked}, "clock": 1,
             "shapes": [{{"name": "s", "query": "{query}"}}],
             "writes": [{}]}}"#,
        writes.join(", ")
    );
    one(s, "SYNC $1", &[Value::Text(req)])
}

/// An answer's results: `seq outcome [code] row`.
fn results(s: &mut Session, answer: &Value) -> Vec<String> {
    texts(
        s,
        "SELECT concat_ws(' ', r ->> 'seq', r ->> 'outcome', r ->> 'code', (r -> 'row')::text) \
         FROM json_array_elements(($1::json) -> 'results') r",
        std::slice::from_ref(answer),
    )
}

#[test]
fn the_servers_clock_only_goes_forward_and_past_any_device_seen() {
    let kv = db(1_000);
    let mut s = Session::new(kv);
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY)");
    let clock = |s: &mut Session, req: &str| -> i64 {
        let a = one(s, "SYNC $1", &[Value::Text(req.into())]);
        at(s, &a, "clock").parse().unwrap()
    };
    let req = r#"{"shapes": [{"name": "s", "query": "SELECT * FROM t"}]}"#;
    let mut last = 0;
    for _ in 0..5 {
        let c = clock(&mut s, req);
        assert!(c > last, "{c} after {last}");
        last = c;
    }
    // A device's clock a minute ahead: the server's goes past it, so a
    // later write still orders after the device's.
    let ahead = last + 60_000_000;
    let req =
        format!(r#"{{"clock": {ahead}, "shapes": [{{"name": "s", "query": "SELECT * FROM t"}}]}}"#);
    let c = clock(&mut s, &req);
    assert!(c > ahead, "{c} not past {ahead}");
    assert!(clock(&mut s, r#"{"shapes": []}"#) > c);
    // A clock of the year 292277: taken no further than 5 minutes past
    // the server's wall clock.
    let req = format!(
        r#"{{"clock": {}, "shapes": [{{"name": "s", "query": "SELECT * FROM t"}}]}}"#,
        i64::MAX
    );
    let c = clock(&mut s, &req);
    assert!(c < last + 10 * 60_000_000, "{c}");
    // Under last writer wins, a write by such a clock is refused: it
    // would win the row for as long.
    run(
        &mut s,
        "ALTER TABLE t ADD COLUMN v int; ALTER TABLE t SET (sync_conflict = 'last_writer_wins')",
    );
    let w = format!(
        r#"{{"seq": 1, "table": "t", "op": "insert", "key": {{"id": 1}}, "after": {{"id": 1, "v": 1}}, "clock": {}}}"#,
        i64::MAX
    );
    let a = push(&mut s, "phone", "SELECT * FROM t", &[w], 0);
    assert_eq!(results(&mut s, &a), ["1 refused 22023 null"]);
}
