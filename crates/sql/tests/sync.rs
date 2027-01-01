// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Sync on the server (PLAN.md §M16.7 Y1): `SYNC <request>` answers a
//! shape whole, then its changes since the device's position, at one
//! snapshot; the whole shape again when the history no longer reaches
//! the position or the table was altered; waits for a commit to the
//! shape's table; reads as the session's user, under its policies.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

/// `SYNC` with a request of one shape at `position` (0: none), waiting
/// up to `wait` ms.
fn sync(s: &mut Session, query: &str, position: i64, wait: u64) -> Value {
    let pos = if position > 0 {
        position.to_string()
    } else {
        "null".into()
    };
    let req = format!(
        r#"{{"shapes": [{{"name": "s", "query": "{query}", "position": {pos}}}], "wait": {wait}}}"#
    );
    one(s, "SYNC $1", &[Value::Text(req)])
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

/// An answer's changes: `diff row`, as JSON text.
fn changes(s: &mut Session, answer: &Value) -> Vec<String> {
    texts(
        s,
        "SELECT (c ->> 0) || ' ' || (c -> 1)::text \
         FROM json_array_elements(($1::json) -> 'shapes' -> 0 -> 'changes') c",
        std::slice::from_ref(answer),
    )
}

fn position(s: &mut Session, answer: &Value) -> i64 {
    at(s, answer, "position").parse().unwrap()
}

#[test]
fn a_shape_comes_whole_then_as_its_changes() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv);
    run(
        &mut w,
        "CREATE TABLE todos (id int PRIMARY KEY, list int, title text, done bool); \
         INSERT INTO todos VALUES (1, 1, 'milk', false), (2, 1, 'eggs', false), \
                                  (3, 2, 'nails', false), (4, 1, 'bread', true)",
    );
    let q = "SELECT id, title, done FROM todos WHERE list = 1";
    let a = sync(&mut s, q, 0, 0);
    assert_eq!(at(&mut s, &a, "shapes,0,reset"), "true");
    assert_eq!(at(&mut s, &a, "shapes,0,table"), "todos");
    assert_eq!(at(&mut s, &a, "shapes,0,key"), r#"["id"]"#);
    assert_eq!(
        at(&mut s, &a, "shapes,0,columns"),
        r#"[{"name": "id", "type": "integer", "not_null": true}, {"name": "title", "type": "text", "not_null": false}, {"name": "done", "type": "boolean", "not_null": false}]"#
    );
    assert_eq!(
        changes(&mut s, &a),
        [
            r#"1 {"id": 1, "done": false, "title": "milk"}"#,
            r#"1 {"id": 2, "done": false, "title": "eggs"}"#,
            r#"1 {"id": 4, "done": true, "title": "bread"}"#,
        ]
    );
    let p1 = position(&mut s, &a);
    // Nothing since: nothing to send.
    let a = sync(&mut s, q, p1, 0);
    assert_eq!(at(&mut s, &a, "shapes,0,reset"), "false");
    assert!(changes(&mut s, &a).is_empty());
    run(
        &mut w,
        "UPDATE todos SET done = true WHERE id = 1; \
         UPDATE todos SET list = 2 WHERE id = 2; \
         DELETE FROM todos WHERE id = 4; \
         INSERT INTO todos VALUES (5, 1, 'tea', false); \
         UPDATE todos SET title = 'screws' WHERE id = 3; \
         UPDATE todos SET list = 1 WHERE id = 3",
    );
    let a = sync(&mut s, q, p1, 0);
    assert_eq!(at(&mut s, &a, "shapes,0,reset"), "false");
    assert_eq!(
        changes(&mut s, &a),
        [
            r#"-1 {"id": 2, "done": false, "title": "eggs"}"#,
            r#"-1 {"id": 4, "done": true, "title": "bread"}"#,
            r#"1 {"id": 1, "done": true, "title": "milk"}"#,
            r#"1 {"id": 3, "done": false, "title": "screws"}"#,
            r#"1 {"id": 5, "done": false, "title": "tea"}"#,
        ]
    );
    let p2 = position(&mut s, &a);
    assert!(p2 > p1);
    // A write that changes no row of the shape: nothing.
    run(&mut w, "UPDATE todos SET title = 'bolts' WHERE id = 2");
    let a = sync(&mut s, q, p2, 0);
    assert!(changes(&mut s, &a).is_empty());
    // From the first position again: the same changes (no state kept).
    let a = sync(&mut s, q, p1, 0);
    assert_eq!(changes(&mut s, &a).len(), 5);
}

#[test]
fn a_position_the_history_lost_or_an_altered_table_sends_it_whole() {
    let kv = db(3);
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv);
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 2)",
    );
    let q = "SELECT * FROM t";
    let a = sync(&mut s, q, 0, 0);
    let p = position(&mut s, &a);
    for i in 0..10 {
        run(&mut w, &format!("UPDATE t SET v = {i} WHERE id = 1"));
    }
    let a = sync(&mut s, q, p, 0);
    assert_eq!(at(&mut s, &a, "shapes,0,reset"), "true");
    assert_eq!(changes(&mut s, &a).len(), 2);
    // Altered: whole, in its new columns.
    let p = position(&mut s, &a);
    run(&mut w, "ALTER TABLE t ADD COLUMN note text");
    let a = sync(&mut s, q, p, 0);
    assert_eq!(at(&mut s, &a, "shapes,0,reset"), "true");
    assert_eq!(
        changes(&mut s, &a)[0],
        r#"1 {"v": 9, "id": 1, "note": null}"#
    );
    // A position from the future is refused.
    let err = {
        let stmt = parse("SYNC $1").unwrap().remove(0);
        let req = r#"{"shapes": [{"name": "s", "query": "SELECT * FROM t", "position": 999999}]}"#;
        s.run(&stmt, &[Value::Text(req.into())]).unwrap_err()
    };
    assert_eq!(err.code, "22023");
}

#[test]
fn only_one_tables_plain_columns_with_its_key_are_a_shape() {
    let kv = db(1_000);
    let mut s = Session::new(kv);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int); CREATE TABLE u (id int PRIMARY KEY); \
         CREATE TABLE nokey (v int)",
    );
    for q in [
        "SELECT * FROM nc_catalog.t",
        "SELECT * FROM t AS x (id, w)",
        "SELECT v FROM t",
        "SELECT id, v + 1 FROM t",
        "SELECT id AS k FROM t",
        "SELECT * FROM t JOIN u USING (id)",
        "SELECT * FROM t ORDER BY id",
        "SELECT * FROM t LIMIT 3",
        "SELECT DISTINCT * FROM t",
        "SELECT id, count(*) FROM t GROUP BY id",
        "SELECT * FROM nokey",
        "SELECT * FROM t WHERE v < random()",
        "INSERT INTO t VALUES (1, 1)",
    ] {
        let stmt = parse("SYNC $1").unwrap().remove(0);
        let req = format!(r#"{{"shapes": [{{"name": "s", "query": "{q}"}}]}}"#);
        let err = s.run(&stmt, &[Value::Text(req)]).unwrap_err();
        assert_eq!(err.code, "0A000", "{q}: {err:?}");
    }
    // The schema named: public's.
    let stmt = parse("SYNC $1").unwrap().remove(0);
    let req = r#"{"shapes": [{"name": "s", "query": "SELECT * FROM public.t"}]}"#;
    s.run(&stmt, &[Value::Text(req.into())]).unwrap();
    // A stream, a table with subject columns.
    run(
        &mut s,
        "CREATE STREAM st (x int); CREATE TABLE people (id int PRIMARY KEY, who text); \
         ALTER TABLE people SET SUBJECT (who)",
    );
    for q in ["SELECT * FROM st", "SELECT * FROM people"] {
        let stmt = parse("SYNC $1").unwrap().remove(0);
        let req = format!(r#"{{"shapes": [{{"name": "s", "query": "{q}"}}]}}"#);
        let err = s.run(&stmt, &[Value::Text(req)]).unwrap_err();
        assert_eq!(err.code, "0A000", "{q}: {err:?}");
    }
    // At most 64 shapes.
    let mut shapes = Vec::new();
    for i in 0..65 {
        run(&mut s, &format!("CREATE TABLE m{i} (id int PRIMARY KEY)"));
        shapes.push(format!(
            r#"{{"name": "m{i}", "query": "SELECT * FROM m{i}"}}"#
        ));
    }
    let stmt = parse("SYNC $1").unwrap().remove(0);
    let req = format!(r#"{{"shapes": [{}]}}"#, shapes[..64].join(", "));
    s.run(&stmt, &[Value::Text(req)]).unwrap();
    let req = format!(r#"{{"shapes": [{}]}}"#, shapes.join(", "));
    assert_eq!(s.run(&stmt, &[Value::Text(req)]).unwrap_err().code, "54000");
    // A position of 0, a wait below 0.
    for req in [
        r#"{"shapes": [{"name": "s", "query": "SELECT * FROM t", "position": 0}]}"#,
        r#"{"shapes": [], "wait": -1}"#,
    ] {
        assert_eq!(
            s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
            "22023",
            "{req}"
        );
    }
    // Two shapes of one table, two of one name.
    let req = r#"{"shapes": [{"name": "a", "query": "SELECT * FROM t"},
                             {"name": "a", "query": "SELECT * FROM u"}]}"#;
    assert_eq!(
        s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
        "0A000"
    );
    // Two shapes of one table.
    let stmt = parse("SYNC $1").unwrap().remove(0);
    let req = r#"{"shapes": [{"name": "a", "query": "SELECT * FROM t"},
                             {"name": "b", "query": "SELECT * FROM t WHERE v = 1"}]}"#;
    assert_eq!(
        s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
        "0A000"
    );
    // Not in a transaction block.
    run(&mut s, "BEGIN");
    let req = r#"{"shapes": []}"#;
    assert_eq!(
        s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
        "25001"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_quiet_shape_waits_for_a_commit_to_its_table() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv);
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int); CREATE TABLE other (id int); \
         INSERT INTO t VALUES (1, 1)",
    );
    let q = "SELECT * FROM t WHERE v > 0";
    let a = sync(&mut s, q, 0, 0);
    let p = position(&mut s, &a);
    // Nothing comes: the wait ends empty.
    let started = Instant::now();
    let a = sync(&mut s, q, p, 300);
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(changes(&mut s, &a).is_empty());
    // A commit elsewhere, then one to the table that leaves the shape as
    // it was, then one that changes it: answered then.
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            run(&mut w, "INSERT INTO other VALUES (1)");
            std::thread::sleep(Duration::from_millis(100));
            run(&mut w, "INSERT INTO t VALUES (2, -1)");
            std::thread::sleep(Duration::from_millis(100));
            run(&mut w, "INSERT INTO t VALUES (3, 3)");
        });
        let started = Instant::now();
        let a = sync(&mut s, q, p, 20_000);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(changes(&mut s, &a), [r#"1 {"v": 3, "id": 3}"#]);
    });
}

#[test]
fn a_device_holds_only_what_its_policies_let_it_read() {
    let kv = db(1_000_000);
    let mut admin = Session::new(kv.clone());
    let mut s = Session::new(kv);
    run(
        &mut admin,
        "CREATE TABLE notes (id int PRIMARY KEY, owner text, body text); \
         CREATE USER alice; GRANT SELECT ON notes TO alice; \
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY mine ON notes USING (owner = current_user); \
         INSERT INTO notes VALUES (1, 'alice', 'a'), (2, 'bob', 'b'), (3, 'alice', 'c')",
    );
    s.login("alice").unwrap();
    let q = "SELECT * FROM notes";
    let a = sync(&mut s, q, 0, 0);
    assert_eq!(
        changes(&mut s, &a),
        [
            r#"1 {"id": 1, "body": "a", "owner": "alice"}"#,
            r#"1 {"id": 3, "body": "c", "owner": "alice"}"#,
        ]
    );
    let p = position(&mut s, &a);
    // A row given to bob leaves; one given to alice comes.
    run(
        &mut admin,
        "UPDATE notes SET owner = 'bob' WHERE id = 3; UPDATE notes SET owner = 'alice' WHERE id = 2",
    );
    let a = sync(&mut s, q, p, 0);
    assert_eq!(
        changes(&mut s, &a),
        [
            r#"-1 {"id": 3, "body": "c", "owner": "alice"}"#,
            r#"1 {"id": 2, "body": "b", "owner": "alice"}"#,
        ]
    );
    // The policy itself changed: the rows it no longer lets in leave.
    let p = position(&mut s, &a);
    run(
        &mut admin,
        "DROP POLICY mine ON notes; CREATE POLICY mine ON notes USING (owner = current_user AND id > 1)",
    );
    let a = sync(&mut s, q, p, 0);
    assert_eq!(
        changes(&mut s, &a),
        [r#"-1 {"id": 1, "body": "a", "owner": "alice"}"#]
    );
    // A table not granted.
    run(&mut admin, "CREATE TABLE secret (id int PRIMARY KEY)");
    let stmt = parse("SYNC $1").unwrap().remove(0);
    let req = r#"{"shapes": [{"name": "x", "query": "SELECT * FROM secret"}]}"#;
    assert_eq!(
        s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
        "42501"
    );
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

fn write(seq: u64, op: &str, key: &str, after: &str, before: &str) -> String {
    let mut w = format!(r#"{{"seq": {seq}, "table": "t", "op": "{op}", "key": {key}"#);
    if !after.is_empty() {
        w += &format!(r#", "after": {after}"#);
    }
    if !before.is_empty() {
        w += &format!(r#", "before": {before}"#);
    }
    w + "}"
}

#[test]
fn a_devices_writes_apply_once_and_each_answers_its_row() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv.clone());
    let mut w = Session::new(kv);
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int CHECK (v >= 0), note text); \
         INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'), (4, 4, 'd')",
    );
    let q = "SELECT * FROM t";
    let ws = [
        write(
            1,
            "insert",
            r#"{"id": 10}"#,
            r#"{"id": 10, "v": 10, "note": "new"}"#,
            "",
        ),
        write(
            2,
            "update",
            r#"{"id": 1}"#,
            r#"{"id": 1, "v": 11, "note": "a"}"#,
            r#"{"id": 1, "v": 1, "note": "a"}"#,
        ),
        write(
            3,
            "delete",
            r#"{"id": 4}"#,
            "",
            r#"{"id": 4, "v": 4, "note": "d"}"#,
        ),
        // Not as the server holds it: the server wins.
        write(
            4,
            "update",
            r#"{"id": 2}"#,
            r#"{"id": 2, "v": 22, "note": "b"}"#,
            r#"{"id": 2, "v": 3, "note": "b"}"#,
        ),
        // A constraint refuses it; the next goes on.
        write(
            5,
            "update",
            r#"{"id": 10}"#,
            r#"{"id": 10, "v": -1, "note": "new"}"#,
            r#"{"id": 10, "v": 10, "note": "new"}"#,
        ),
        write(
            6,
            "insert",
            r#"{"id": 1}"#,
            r#"{"id": 1, "v": 0, "note": "dup"}"#,
            "",
        ),
        write(
            7,
            "delete",
            r#"{"id": 99}"#,
            "",
            r#"{"id": 99, "v": 0, "note": "x"}"#,
        ),
    ];
    let a = push(&mut s, "phone", q, &ws, 0);
    let expect = [
        r#"1 applied {"v": 10, "id": 10, "note": "new"}"#,
        r#"2 applied {"v": 11, "id": 1, "note": "a"}"#,
        "3 applied null",
        r#"4 refused 23N01 {"v": 2, "id": 2, "note": "b"}"#,
        r#"5 refused 23514 {"v": 10, "id": 10, "note": "new"}"#,
        r#"6 refused 23505 {"v": 11, "id": 1, "note": "a"}"#,
        "7 applied null",
    ];
    assert_eq!(results(&mut s, &a), expect);
    let table = texts(&mut w, "SELECT id || ':' || v FROM t ORDER BY id", &[]);
    assert_eq!(table, ["1:11", "2:2", "10:10"]);
    // The answer lost, the request sent again: nothing applied twice, the
    // same outcomes.
    let a = push(&mut s, "phone", q, &ws, 0);
    assert_eq!(results(&mut s, &a), expect);
    assert_eq!(
        texts(&mut w, "SELECT id || ':' || v FROM t ORDER BY id", &[]),
        table
    );
    // Acknowledged: the refusals are dropped; new writes go on from 8.
    let more = [write(
        8,
        "update",
        r#"{"id": 2}"#,
        r#"{"id": 2, "v": 3, "note": "b"}"#,
        r#"{"id": 2, "v": 2, "note": "b"}"#,
    )];
    let a = push(&mut s, "phone", q, &more, 7);
    assert_eq!(
        results(&mut s, &a),
        [r#"8 applied {"v": 3, "id": 2, "note": "b"}"#]
    );
    // Another device of the same user counts from its own start.
    let a = push(
        &mut s,
        "tablet",
        q,
        &[write(
            1,
            "delete",
            r#"{"id": 2}"#,
            "",
            r#"{"id": 2, "v": 3, "note": "b"}"#,
        )],
        0,
    );
    assert_eq!(results(&mut s, &a), ["1 applied null"]);
    // A write to a table no shape reads, a request with writes and no
    // device, writes out of order: refused whole.
    for req in [
        r#"{"device": "d", "shapes": [], "writes": [{"seq": 1, "table": "t", "op": "delete", "key": {"id": 1}, "before": {"id": 1}}]}"#,
        r#"{"shapes": [{"name": "s", "query": "SELECT * FROM t"}], "writes": [{"seq": 1, "table": "t", "op": "delete", "key": {"id": 1}, "before": {"id": 1}}]}"#,
        r#"{"device": "d", "shapes": [{"name": "s", "query": "SELECT * FROM t"}], "writes": [{"seq": 2, "table": "t", "op": "delete", "key": {"id": 1}, "before": {"id": 1}}, {"seq": 1, "table": "t", "op": "delete", "key": {"id": 1}, "before": {"id": 1}}]}"#,
    ] {
        let stmt = parse("SYNC $1").unwrap().remove(0);
        assert_eq!(
            s.run(&stmt, &[Value::Text(req.into())]).unwrap_err().code,
            "22023",
            "{req}"
        );
    }
}

#[test]
fn a_devices_writes_go_through_its_privileges_and_policies() {
    let kv = db(1_000_000);
    let mut admin = Session::new(kv.clone());
    let mut s = Session::new(kv);
    run(
        &mut admin,
        "CREATE TABLE notes (id int PRIMARY KEY, owner text, body text); \
         CREATE USER alice; GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO alice; \
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY mine ON notes USING (owner = current_user) WITH CHECK (owner = current_user); \
         INSERT INTO notes VALUES (1, 'alice', 'a'), (2, 'bob', 'b')",
    );
    s.login("alice").unwrap();
    let w = |seq: u64, op: &str, key: &str, after: &str, before: &str| {
        write(seq, op, key, after, before).replace(r#""table": "t""#, r#""table": "notes""#)
    };
    let a = push(
        &mut s,
        "phone",
        "SELECT * FROM notes",
        &[
            w(
                1,
                "insert",
                r#"{"id": 3}"#,
                r#"{"id": 3, "owner": "bob", "body": "x"}"#,
                "",
            ),
            w(
                2,
                "update",
                r#"{"id": 2}"#,
                r#"{"id": 2, "owner": "bob", "body": "y"}"#,
                r#"{"id": 2, "owner": "bob", "body": "b"}"#,
            ),
            w(
                3,
                "update",
                r#"{"id": 1}"#,
                r#"{"id": 1, "owner": "alice", "body": "z"}"#,
                r#"{"id": 1, "owner": "alice", "body": "a"}"#,
            ),
        ],
        0,
    );
    let r = results(&mut s, &a);
    assert_eq!(r[0], "1 refused 42501 null");
    assert_eq!(r[1], "2 refused 23N01 null");
    assert_eq!(
        r[2],
        r#"3 applied {"id": 1, "body": "z", "owner": "alice"}"#
    );
    assert_eq!(
        texts(
            &mut admin,
            "SELECT id || owner || body FROM notes ORDER BY id",
            &[]
        ),
        ["1alicez", "2bobb"]
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn devices_writing_at_once_apply_each_write_once() {
    const DEVICES: u64 = 4;
    const ROUNDS: u64 = 30;
    let kv = db(1_000_000);
    let mut w = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int, note text); INSERT INTO t VALUES (0, 0, 'shared')",
    );
    let applied = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|sc| {
        for d in 0..DEVICES {
            let kv = kv.clone();
            let applied = &applied;
            sc.spawn(move || {
                let mut s = Session::new(kv);
                let mut seq = 0;
                for r in 0..ROUNDS {
                    // The shared row as this device last saw it.
                    let v: i64 = texts(&mut s, "SELECT v FROM t WHERE id = 0", &[])[0]
                        .parse()
                        .unwrap();
                    seq += 1;
                    let ins = write(
                        seq,
                        "insert",
                        &format!(r#"{{"id": {}}}"#, 1000 * (d + 1) + r),
                        &format!(
                            r#"{{"id": {}, "v": 1, "note": "d{d}"}}"#,
                            1000 * (d + 1) + r
                        ),
                        "",
                    );
                    seq += 1;
                    let upd = write(
                        seq,
                        "update",
                        r#"{"id": 0}"#,
                        &format!(r#"{{"id": 0, "v": {}, "note": "shared"}}"#, v + 1),
                        &format!(r#"{{"id": 0, "v": {v}, "note": "shared"}}"#),
                    );
                    let ws = [ins, upd];
                    // Sent twice: the second answers the same, applies nothing.
                    let a = push(&mut s, &format!("dev{d}"), "SELECT * FROM t", &ws, 0);
                    let b = push(&mut s, &format!("dev{d}"), "SELECT * FROM t", &ws, 0);
                    let ra = results(&mut s, &a);
                    let rb = results(&mut s, &b);
                    assert!(ra[0].contains(" applied "), "{ra:?}");
                    let ok = ra[1].contains(" applied ");
                    assert_eq!(ok, rb[1].contains(" applied "), "{ra:?} {rb:?}");
                    if ok {
                        applied.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            });
        }
    });
    let n = applied.load(std::sync::atomic::Ordering::SeqCst);
    assert!(n > 0);
    assert_eq!(
        texts(
            &mut w,
            "SELECT count(*) - 1 || ' ' || max(v) FILTER (WHERE id = 0) FROM t",
            &[]
        ),
        [format!("{} {n}", DEVICES * ROUNDS)]
    );
}

/// A write with its clock, to table `t` with columns `(id, v, note)`.
fn clocked(seq: u64, op: &str, id: i64, v: i64, before: Option<i64>, clock: i64) -> String {
    let mut w = format!(
        r#"{{"seq": {seq}, "table": "t", "op": "{op}", "key": {{"id": {id}}}, "clock": {clock}"#
    );
    if op != "delete" {
        w += &format!(r#", "after": {{"id": {id}, "v": {v}, "note": "x"}}"#);
    }
    if let Some(b) = before {
        w += &format!(r#", "before": {{"id": {id}, "v": {b}, "note": "x"}}"#);
    }
    w + "}"
}

fn outcome(s: &mut Session, device: &str, seq: u64, w: String) -> String {
    let a = push(s, device, "SELECT * FROM t", &[w], seq - 1);
    let r = results(s, &a).remove(0);
    let words: Vec<&str> = r.split(' ').collect();
    let n = if words[1] == "refused" { 3 } else { 2 };
    words[..n].join(" ")
}

#[test]
fn the_last_writer_by_its_clock_wins_whatever_the_order_of_arrival() {
    let lww = || {
        let kv = db(1_000_000);
        let mut w = Session::new(kv.clone());
        run(
            &mut w,
            "CREATE TABLE t (id int PRIMARY KEY, v int, note text); INSERT INTO t VALUES (1, 0, 'x'); \
             ALTER TABLE t SET (sync_conflict = 'last_writer_wins')",
        );
        (Session::new(kv), w)
    };
    // Two devices wrote the row offline: a at 100, b at 200.
    for (first, second) in [("a", "b"), ("b", "a")] {
        let (mut s, mut w) = lww();
        let write = |d: &str| {
            let (v, clock) = if d == "a" { (1, 100) } else { (2, 200) };
            clocked(1, "update", 1, v, Some(0), clock)
        };
        let one = outcome(&mut s, first, 1, write(first));
        let two = outcome(&mut s, second, 1, write(second));
        if first == "a" {
            assert_eq!((one.as_str(), two.as_str()), ("1 applied", "1 applied"));
        } else {
            assert_eq!(
                (one.as_str(), two.as_str()),
                ("1 applied", "1 refused 23N01")
            );
        }
        assert_eq!(texts(&mut w, "SELECT v FROM t", &[]), ["2"]);
    }
    let (mut s, mut w) = lww();
    assert_eq!(
        outcome(&mut s, "a", 1, clocked(1, "delete", 1, 0, Some(0), 300)),
        "1 applied"
    );
    // Older than the delete: the tombstone holds.
    assert_eq!(
        outcome(&mut s, "b", 1, clocked(1, "update", 1, 5, Some(0), 250)),
        "1 refused 23N01"
    );
    assert!(texts(&mut w, "SELECT v FROM t", &[]).is_empty());
    // Newer: the row is back.
    assert_eq!(
        outcome(&mut s, "b", 2, clocked(2, "insert", 1, 7, None, 400)),
        "2 applied"
    );
    // The same clock: the device's id decides.
    assert_eq!(
        outcome(&mut s, "z", 1, clocked(1, "update", 1, 8, Some(7), 500)),
        "1 applied"
    );
    assert_eq!(
        outcome(&mut s, "y", 1, clocked(1, "update", 1, 9, Some(7), 500)),
        "1 refused 23N01"
    );
    // A row deleted that was never there keeps the delete too.
    assert_eq!(
        outcome(&mut s, "a", 2, clocked(2, "delete", 2, 0, Some(0), 600)),
        "2 applied"
    );
    assert_eq!(
        outcome(&mut s, "b", 3, clocked(3, "insert", 2, 1, None, 550)),
        "3 refused 23N01"
    );
    // A write on the server is later than the devices' older clocks.
    run(&mut w, "UPDATE t SET v = 10 WHERE id = 1");
    assert_eq!(
        outcome(&mut s, "a", 3, clocked(3, "update", 1, 11, Some(10), 700)),
        "3 refused 23N01"
    );
    let a = sync(&mut s, "SELECT * FROM t", 0, 0);
    let now: i64 = at(&mut s, &a, "clock").parse().unwrap();
    assert_eq!(
        outcome(
            &mut s,
            "a",
            4,
            clocked(4, "update", 1, 12, Some(10), now + 1_000_000)
        ),
        "4 applied"
    );
    assert_eq!(texts(&mut w, "SELECT v FROM t", &[]), ["12"]);
    // The rule's names.
    for (sql, code) in [
        ("ALTER TABLE t SET (sync_conflict = 'newest')", "22023"),
        (
            "ALTER TABLE t SET (sync_conflict = 'merge:no_such')",
            "42883",
        ),
    ] {
        assert_eq!(w.execute(sql).unwrap_err().code, code);
    }
    run(&mut w, "ALTER TABLE t SET (sync_conflict = 'server_wins')");
    assert_eq!(
        outcome(
            &mut s,
            "a",
            5,
            clocked(5, "update", 1, 13, Some(0), i64::MAX)
        ),
        "5 refused 23N01"
    );
}

/// `counts(before, server, device)`: the device's row with `v` moved by
/// what the device added to it; a delete loses to the server's row; a
/// note `'bad'` refused.
struct Counts;

impl nucleus_sql::ext::ScalarFunction for Counts {
    fn name(&self) -> &str {
        "counts"
    }
    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        3..=3
    }
    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        let json = nucleus_sql::json::data_type();
        Ok(nucleus_sql::ext::Signature::new(
            vec![nucleus_sql::ext::Arg::Untyped(json); 3],
            nucleus_sql::ext::Returns::Type(Some(json)),
        ))
    }
    fn call(
        &self,
        _: &nucleus_sql::ext::CallContext<'_>,
        args: &[Value],
    ) -> nucleus_sql::Result<Value> {
        use nucleus_sql::json::{bytes, ops, value};
        // An absent row is json's null.
        let n = |v: &Value| -> i64 {
            ops::field(bytes(v).unwrap(), "v")
                .unwrap()
                .and_then(|b| ops::as_text(b).unwrap())
                .map_or(0, |t| t.parse().unwrap())
        };
        let (before, server, device) = (&args[0], &args[1], &args[2]);
        if ops::as_text(bytes(device)?)?.is_none() {
            return Ok(server.clone());
        }
        let d = bytes(device)?;
        if ops::field(d, "note")?
            .and_then(|b| ops::as_text(b).unwrap())
            .as_deref()
            == Some("bad")
        {
            return Err(nucleus_sql::Error::check_violation("counts: a bad note"));
        }
        let total = n(server) + n(device) - n(before);
        let set = ops::set(
            d,
            &[Some("v".to_string())],
            &ops::from_value(&Value::Int(total))?,
            false,
        )?;
        Ok(value(set))
    }
}

struct CountsModule;

impl nucleus_sql::ext::Module for CountsModule {
    fn name(&self) -> &str {
        "counts"
    }
    fn register(&self, r: &mut nucleus_sql::ext::Registry) -> nucleus_sql::Result<()> {
        r.add_function(&["counts"], Arc::new(Counts))
    }
}

#[test]
fn a_merge_function_resolves_what_conflicts() {
    let mut registry = nucleus_sql::ext::Registry::builtin();
    registry.add(&CountsModule).unwrap();
    let registry = Arc::new(registry);
    let kv = db(1_000_000);
    let mut w = Session::with_registry(kv.clone(), registry.clone());
    let mut s = Session::with_registry(kv, registry);
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int, note text); INSERT INTO t VALUES (1, 10, 'x'); \
         ALTER TABLE t SET (sync_conflict = 'merge:counts')",
    );
    // No conflict: applied as it is.
    assert_eq!(
        outcome(&mut s, "a", 1, clocked(1, "update", 1, 12, Some(10), 1)),
        "1 applied"
    );
    // The server added 5 meanwhile, the device 3 to what it saw.
    run(&mut w, "UPDATE t SET v = v + 5");
    assert_eq!(
        outcome(&mut s, "a", 2, clocked(2, "update", 1, 15, Some(12), 2)),
        "2 applied"
    );
    assert_eq!(texts(&mut w, "SELECT v FROM t", &[]), ["20"]);
    // A delete that conflicts keeps the server's row.
    assert_eq!(
        outcome(&mut s, "a", 3, clocked(3, "delete", 1, 0, Some(15), 3)),
        "3 applied"
    );
    assert_eq!(texts(&mut w, "SELECT v FROM t", &[]), ["20"]);
    // The function refuses: the write is refused with its code.
    let bad = clocked(4, "update", 1, 1, Some(0), 4)
        .replace(r#""note": "x"}, "before""#, r#""note": "bad"}, "before""#);
    assert_eq!(outcome(&mut s, "a", 4, bad), "4 refused 23514");
    assert_eq!(texts(&mut w, "SELECT v FROM t", &[]), ["20"]);
}

/// The columns of a row changed here and there, merged (DOCS.md's
/// example): two that changed one column, and a row deleted on one side,
/// are refused.
const MERGE_COLUMNS: &str = include_str!("merge_columns.sql");

/// A write of device `a` to `t`'s row 1, `(v, note)` before and after.
fn both(seq: u64, before: Option<(i64, &str)>, after: Option<(i64, &str)>) -> String {
    let row = |r: (i64, &str)| format!(r#"{{"id": 1, "v": {}, "note": "{}"}}"#, r.0, r.1);
    let op = match (before, after) {
        (None, _) => "insert",
        (_, Some(_)) => "update",
        _ => "delete",
    };
    let mut w =
        format!(r#"{{"seq": {seq}, "table": "t", "op": "{op}", "key": {{"id": 1}}, "clock": 1"#);
    for (name, r) in [("before", before), ("after", after)] {
        if let Some(r) = r {
            w += &format!(r#", "{name}": {}"#, row(r));
        }
    }
    w + "}"
}

#[test]
fn a_stored_function_resolves_what_conflicts() {
    let kv = db(1_000_000);
    let (mut w, mut s) = (Session::new(kv.clone()), Session::new(kv));
    run(&mut w, MERGE_COLUMNS);
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v int, note text, twice int GENERATED ALWAYS AS (v * 2) STORED); \
         INSERT INTO t VALUES (1, 10, 'x'); \
         ALTER TABLE t SET (sync_conflict = 'merge:merge_columns')",
    );
    let q = "SELECT id, v, note FROM t";
    let go = |s: &mut Session, seq: u64, w: String| {
        let a = push(s, "a", q, &[w], seq - 1);
        results(s, &a).remove(0)
    };
    let row =
        |w: &mut Session| texts(w, "SELECT concat_ws(' ', v, note, twice) FROM t", &[]).join("");
    // Another column there: both kept.
    run(&mut w, "UPDATE t SET note = 'there'");
    let r = go(&mut s, 1, both(1, Some((10, "x")), Some((11, "x"))));
    assert!(r.starts_with("1 applied"), "{r}");
    assert_eq!(row(&mut w), "11 there 22");
    // The same column, the same value: nothing to choose.
    let r = go(&mut s, 2, both(2, Some((11, "x")), Some((12, "there"))));
    assert!(r.starts_with("2 applied"), "{r}");
    assert_eq!(row(&mut w), "12 there 24");
    // The same column, two values: the whole write is refused.
    let r = go(&mut s, 3, both(3, Some((9, "there")), Some((8, "here"))));
    assert!(r.starts_with("3 refused 23N01"), "{r}");
    assert_eq!(row(&mut w), "12 there 24");
    // Deleted here, changed there; and the other way round.
    let r = go(&mut s, 4, both(4, Some((9, "there")), None));
    assert!(r.starts_with("4 refused 23N01"), "{r}");
    run(&mut w, "DELETE FROM t");
    let r = go(&mut s, 5, both(5, Some((12, "there")), Some((13, "there"))));
    assert!(r.starts_with("5 refused 23N01"), "{r}");
    assert_eq!(row(&mut w), "");
}

/// The writes a device made one after another, the server's row changed
/// meanwhile, end the same however they are cut into requests.
#[test]
fn a_merge_does_not_depend_on_how_the_writes_are_cut() {
    use nucleus_platform::{Rng, SplitMix64};
    let rng = SplitMix64::new(75);
    let mut refused = 0;
    for round in 0..40 {
        let word = |n: u64| ["x", "y", "z"][n as usize];
        let there = (rng.below(3) as i64, word(rng.below(3)));
        let mut now = (0, "x");
        let writes: Vec<String> = (1..=6)
            .map(|seq| {
                let before = now;
                match rng.below(3) {
                    0 => now.0 = rng.below(4) as i64,
                    1 => now.1 = word(rng.below(3)),
                    _ => now = (rng.below(4) as i64, word(rng.below(3))),
                }
                both(seq, Some(before), Some(now))
            })
            .collect();
        let ends: Vec<(String, Vec<String>)> = [6, 1, 2, 4]
            .map(|cut| {
                let kv = db(1_000_000);
                let (mut w, mut s) = (Session::new(kv.clone()), Session::new(kv));
                run(&mut w, MERGE_COLUMNS);
                run(
                    &mut w,
                    &format!(
                        "CREATE TABLE t (id int PRIMARY KEY, v int, note text); \
                         INSERT INTO t VALUES (1, {}, '{}'); \
                         ALTER TABLE t SET (sync_conflict = 'merge:merge_columns')",
                        there.0, there.1
                    ),
                );
                let mut said = Vec::new();
                for (i, part) in writes.chunks(cut).enumerate() {
                    let a = push(&mut s, "a", "SELECT * FROM t", part, (i * cut) as u64);
                    said.extend(
                        results(&mut s, &a)
                            .iter()
                            .map(|r| r.split(' ').take(2).collect::<Vec<_>>().join(" ")),
                    );
                }
                let end = texts(&mut w, "SELECT v || ' ' || note FROM t", &[]).remove(0);
                (end, said)
            })
            .into();
        refused += ends[0].1.iter().filter(|r| r.ends_with("refused")).count();
        assert!(
            ends.iter().all(|e| *e == ends[0]),
            "round {round}: {ends:?}"
        );
    }
    assert!((20..220).contains(&refused), "{refused} of 240 refused");
}

#[test]
fn a_rule_keeps_the_function_it_calls() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv.clone());
    let err = |s: &mut Session, sql: &str| s.execute(sql).unwrap_err();
    run(
        &mut s,
        "CREATE SCHEMA app; CREATE TABLE app.t (id int PRIMARY KEY, v int); \
         CREATE FUNCTION app.\"Mine\"(before json, server json, device json) RETURNS json \
         LANGUAGE sql AS 'SELECT server'; \
         CREATE FUNCTION app.\"Mine\"(x json) RETURNS json LANGUAGE sql AS 'SELECT x'; \
         CREATE FUNCTION wrong(json, json, json) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION many(json, json, json) RETURNS SETOF json LANGUAGE sql AS 'SELECT $1'",
    );
    for (f, code) in [
        ("nothing", "42883"),
        ("app.nothing", "42883"),
        ("wrong", "42P17"),
        ("many", "42P17"),
    ] {
        let e = err(
            &mut s,
            &format!("ALTER TABLE app.t SET (sync_conflict = 'merge:{f}')"),
        );
        assert_eq!(e.code, code, "{f}: {e}");
    }
    run(
        &mut s,
        "ALTER TABLE app.t SET (sync_conflict = 'merge:app.\"Mine\"')",
    );
    let rule = |kv: &Arc<dyn Kv>| {
        let t = kv.begin(nucleus_kv::TxnOptions::read_only()).unwrap();
        nucleus_sql::definitions::all(&*t)
            .unwrap()
            .into_iter()
            .filter(|d| {
                ["sync", "function"].contains(&d.kind)
                    && d.sql.contains("Mine") | (d.kind == "sync")
            })
            .map(|d| d.sql)
            .collect::<Vec<_>>()
    };
    let r = rule(&kv);
    // Written after the function it calls.
    assert_eq!(
        r.last().unwrap(),
        "ALTER TABLE app.t SET (sync_conflict = 'merge:app.\"Mine\"')",
        "{r:?}"
    );
    // The other one of the name is not it.
    run(&mut s, "DROP FUNCTION app.\"Mine\"(json)");
    let e = err(&mut s, "DROP FUNCTION app.\"Mine\"(json, json, json)");
    assert_eq!(e.code, "2BP01", "{e}");
    assert!(e.message.contains("sync_conflict of table app.t"), "{e}");
    // It follows a new name, its own and its schema's.
    run(
        &mut s,
        "ALTER FUNCTION app.\"Mine\"(json, json, json) RENAME TO ours; ALTER SCHEMA app RENAME TO lib",
    );
    assert_eq!(
        rule(&kv).last().unwrap(),
        "ALTER TABLE lib.t SET (sync_conflict = 'merge:lib.ours')"
    );
    run(&mut s, "DROP FUNCTION lib.ours CASCADE");
    assert!(rule(&kv).iter().all(|r| !r.contains("sync_conflict")));
}

/// What the server makes itself — a generated column, an identity — a
/// device's row holds as it saw it: not written, under any rule.
#[test]
fn a_devices_write_leaves_the_servers_own_columns() {
    for rule in ["server_wins", "last_writer_wins", "merge:merge_columns"] {
        let kv = db(1_000_000);
        let (mut w, mut s) = (Session::new(kv.clone()), Session::new(kv));
        run(&mut w, MERGE_COLUMNS);
        run(
            &mut w,
            &format!(
                "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v int, \
                                 twice int GENERATED ALWAYS AS (v * 2) STORED); \
                 INSERT INTO t (v) VALUES (1); \
                 ALTER TABLE t SET (sync_conflict = '{rule}')"
            ),
        );
        let clock = r#""clock": 900000000000000000"#;
        let row =
            |id: i64, v: i64, twice: i64| format!(r#"{{"id": {id}, "v": {v}, "twice": {twice}}}"#);
        let mut go = |seq: u64, op: &str, id: i64, after: String, before: &str| {
            let w = write(seq, op, &format!(r#"{{"id": {id}}}"#), &after, before)
                .replacen('{', &format!("{{{clock}, "), 1)
                .replace("900000000000000000", &format!("{}", 1_000_000 * seq));
            let a = push(&mut s, "a", "SELECT * FROM t", &[w], seq - 1);
            results(&mut s, &a).remove(0)
        };
        // (The server's clock would win over the device's: its own row.)
        let r = go(1, "insert", 7, row(7, 3, 6), "");
        assert!(r.starts_with("1 applied"), "{rule}: {r}");
        let r = go(2, "update", 7, row(7, 5, 6), &row(7, 3, 6));
        assert!(r.starts_with("2 applied"), "{rule}: {r}");
        assert_eq!(
            texts(
                &mut w,
                "SELECT concat_ws(' ', id, v, twice) FROM t ORDER BY id",
                &[]
            ),
            ["1 1 2", "7 5 10"],
            "{rule}"
        );
    }
}

/// Both ways of finding a shape's changes (gh #76) answer the same: from
/// the rows written since the device's position, and by comparing the
/// whole — rows moved in and out by the `WHERE` and by a policy, keys
/// changed, answers lost, the table altered, rights and settings changed,
/// more written than is kept key by key.
#[test]
fn the_changes_by_the_keys_written_are_those_of_the_whole() {
    use nucleus_platform::{Rng, SplitMix64};
    let (mut by_keys, mut rounds) = (0, 0);
    for seed in 0..12 {
        let rng = SplitMix64::new(seed);
        let kv = db(1_000_000);
        let mut w = Session::new(kv.clone());
        run(
            &mut w,
            "CREATE TABLE t (id int PRIMARY KEY, g int, v text, owner text); CREATE INDEX t_g ON t (g); \
             INSERT INTO t SELECT x, x % 5, 'v', CASE WHEN x % 2 = 0 THEN 'ann' ELSE 'bob' END \
               FROM generate_series(1, 200) x; \
             CREATE ROLE ann LOGIN; GRANT SELECT ON t TO ann; ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY own ON t USING (owner = current_user OR owner = current_setting('app.also', true))",
        );
        let login = |how: &str| {
            let mut s = Session::new(kv.clone());
            s.login("ann").unwrap();
            run(&mut s, &format!("SET sync_changes = '{how}'"));
            s
        };
        let (mut auto, mut whole, mut keys) = (login("auto"), login("whole"), login("keys"));
        let q = [
            "SELECT id, v FROM t WHERE g < 3",
            "SELECT * FROM t",
            "SELECT * FROM t WHERE g = 2 AND v <> 'z'",
        ][seed as usize % 3];
        let answer = |s: &mut Session, at: i64| {
            let a = sync(s, q, at, 0);
            let mut c = changes(s, &a);
            c.sort();
            (
                position(s, &a),
                self::at(s, &a, "shapes,0,reset"),
                self::at(s, &a, "shapes,0,columns"),
                c,
            )
        };
        let mut held = 0;
        let mut more = 0;
        for _ in 0..60 {
            for _ in 0..rng.below(4) {
                let (k, n) = (rng.below(220), rng.below(6));
                let sql = match rng.below(40) {
                    0..=9 => format!("UPDATE t SET g = {n} WHERE id = {k}"),
                    10..=17 => format!("UPDATE t SET v = '{}' WHERE id = {k}", ["v", "z", "w"][n as usize % 3]),
                    18..=22 => format!("DELETE FROM t WHERE id = {k}"),
                    23..=28 => format!(
                        "INSERT INTO t (id, g, v, owner) VALUES ({k}, {n}, 'n', 'ann') ON CONFLICT DO NOTHING"
                    ),
                    29..=31 => format!("UPDATE t SET owner = '{}' WHERE id = {k}", ["ann", "bob", "eve"][n as usize % 3]),
                    32 => format!("UPDATE t SET id = 1000 + id WHERE id = {k} AND NOT EXISTS (SELECT 1 FROM t WHERE id = 1000 + {k})"),
                    33 => "UPDATE t SET v = v || '.' WHERE g < 3".into(),
                    34 => {
                        more += 1;
                        format!("ALTER TABLE t ADD COLUMN c{more} int DEFAULT {n}")
                    }
                    35 => format!(
                        "DROP POLICY own ON t; CREATE POLICY own ON t USING (owner = current_user OR g = {n})"
                    ),
                    36 => "REVOKE SELECT ON t FROM ann; GRANT SELECT ON t TO ann".into(),
                    37 if seed == 3 => {
                        "INSERT INTO t (id, g, v, owner) SELECT x, 9, 'many', 'ann' FROM generate_series(2000, 7000) x \
                         ON CONFLICT (id) DO UPDATE SET v = t.v || '+'"
                            .into()
                    }
                    38 => {
                        // The device's own setting, which the policy reads.
                        let also = ["bob", "eve"][n as usize % 2];
                        for s in [&mut auto, &mut whole, &mut keys] {
                            run(s, &format!("SET app.also = '{also}'"));
                        }
                        continue;
                    }
                    _ => "ANALYZE t".into(),
                };
                run(&mut w, &sql);
            }
            let a = answer(&mut auto, held);
            let b = answer(&mut whole, held);
            assert_eq!(a, b, "seed {seed}, at {held}: {q}");
            // (Said to do without, it says when it cannot.)
            let req = format!(
                r#"{{"shapes": [{{"name": "s", "query": "{q}", "position": {}}}]}}"#,
                if held > 0 {
                    held.to_string()
                } else {
                    "null".into()
                }
            );
            match keys.run(&parse("SYNC $1").unwrap().remove(0), &[Value::Text(req)]) {
                Ok(_) if held > 0 => by_keys += 1,
                Ok(_) => {}
                Err(e) => {
                    assert_eq!(e.code, "55000", "{e}");
                    // It begins again.
                    sync(&mut keys, q, 0, 0);
                }
            }
            rounds += 1;
            // An answer lost now and then: asked again from where it was.
            if rng.below(5) > 0 {
                held = a.0;
            }
        }
    }
    println!("{by_keys} of {rounds} by keys");
    assert!(by_keys * 2 > rounds, "{by_keys} of {rounds} by keys");
}

/// What is answered from the keys written, and what cannot be.
#[test]
fn a_connected_device_is_answered_from_what_was_written() {
    let kv = db(1_000_000);
    let (mut w, mut s) = (Session::new(kv.clone()), Session::new(kv.clone()));
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int); INSERT INTO t SELECT x, x % 2 FROM generate_series(1, 100) x; \
         CREATE TABLE other (g int); \
         CREATE FUNCTION wanted(x int) RETURNS bool LANGUAGE sql STABLE AS \
           'SELECT NOT EXISTS (SELECT 1 FROM other o WHERE o.g = x)'",
    );
    run(&mut s, "SET sync_changes = 'keys'");
    let q = "SELECT * FROM t WHERE g = 1";
    let refused = |s: &mut Session, q: &str, at: i64| {
        let req = format!(r#"{{"shapes": [{{"name": "s", "query": "{q}", "position": {at}}}]}}"#);
        let e = s
            .run(&parse("SYNC $1").unwrap().remove(0), &[Value::Text(req)])
            .unwrap_err();
        assert_eq!(e.code, "55000", "{e}");
    };
    let a = sync(&mut s, q, 0, 0);
    let first = position(&mut s, &a);
    run(
        &mut w,
        "UPDATE t SET g = 1 WHERE id = 2; UPDATE t SET g = 0 WHERE id = 1",
    );
    let both = [r#"-1 {"g": 1, "id": 1}"#, r#"1 {"g": 1, "id": 2}"#];
    let a = sync(&mut s, q, first, 0);
    assert_eq!(changes(&mut s, &a), both);
    // The answer was lost, and another commit came: both from there.
    run(&mut w, "DELETE FROM t WHERE id = 3");
    let a = sync(&mut s, q, first, 0);
    assert_eq!(
        changes(&mut s, &a),
        [both[0], r#"-1 {"g": 1, "id": 3}"#, both[1]]
    );
    let at = position(&mut s, &a);
    // Taken: nothing more; and nothing of a row outside the shape.
    run(&mut w, "UPDATE t SET g = 2 WHERE id = 4");
    let a = sync(&mut s, q, at, 0);
    assert!(changes(&mut s, &a).is_empty());
    // The device kept its old position (nothing had come).
    run(&mut w, "INSERT INTO t VALUES (500, 1)");
    let a = sync(&mut s, q, at, 0);
    assert_eq!(changes(&mut s, &a), [r#"1 {"g": 1, "id": 500}"#]);
    // From before what this session answered: not known.
    refused(&mut s, q, first);
    // The catalog changed; a condition that reads another table.
    let a = sync(&mut s, q, 0, 0);
    let at = position(&mut s, &a);
    run(&mut w, "CREATE ROLE somebody");
    refused(&mut s, q, at);
    for q in [
        "SELECT * FROM t WHERE wanted(g)",
        "SELECT * FROM t WHERE g NOT IN (SELECT g FROM other)",
    ] {
        let a = sync(&mut s, q, 0, 0);
        let at = position(&mut s, &a);
        refused(&mut s, q, at);
    }
    run(&mut s, "SET sync_changes = 'perhaps'");
    let e = s.execute("SYNC '{}'").unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
    // The session's end, or its return to a pool, ends the watches.
    run(&mut s, "RESET sync_changes");
    sync(&mut s, q, 0, 0);
    assert_eq!(kv.write_watches(), 1);
    s.discard_all().unwrap();
    assert_eq!(kv.write_watches(), 0);
}

/// A device answered while others commit all the time: no commit falls
/// between what is watched and what is read.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn no_commit_is_missed_while_others_write() {
    let kv = db(1_000_000);
    let (mut w, mut s) = (Session::new(kv.clone()), Session::new(kv));
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int); INSERT INTO t SELECT x, 0 FROM generate_series(1, 50) x",
    );
    let writer = std::thread::spawn(move || {
        for i in 0..3000 {
            let sql = match i % 7 {
                0 => format!("DELETE FROM t WHERE id = {}", i % 50),
                1 => format!(
                    "INSERT INTO t VALUES ({}, {i}) ON CONFLICT DO NOTHING",
                    i % 50
                ),
                _ => format!("UPDATE t SET g = {i} WHERE id = {}", i * 13 % 50),
            };
            run(&mut w, &sql);
        }
        w
    });
    let mut held = std::collections::BTreeSet::new();
    let mut at = 0;
    loop {
        let over = writer.is_finished();
        let a = sync(&mut s, "SELECT * FROM t", at, 0);
        at = position(&mut s, &a);
        let mut keys = std::collections::BTreeMap::new();
        for r in held {
            let r: String = r;
            keys.insert(r.split("\"id\": ").nth(1).unwrap().to_string(), r);
        }
        for c in changes(&mut s, &a) {
            let (d, r) = c.split_once(' ').unwrap();
            let k = r.split("\"id\": ").nth(1).unwrap().to_string();
            match d {
                "1" => keys.insert(k, r.to_string()),
                _ => keys.remove(&k),
            };
        }
        held = keys.into_values().collect();
        if over {
            break;
        }
    }
    let mut w = writer.join().unwrap();
    let now = texts(
        &mut w,
        "SELECT json_build_object('g', g, 'id', id)::text FROM t",
        &[],
    );
    assert_eq!(held, now.into_iter().collect());
}

/// Asks as a device that knows form 1 (gh #79): a shape held at
/// `position` (0: not at all), up to `upto` if its copy is not whole.
fn asked(s: &mut Session, query: &str, position: i64, upto: Option<&str>) -> Value {
    let at = match position {
        0 => "null".into(),
        n => n.to_string(),
    };
    let upto = upto.map_or(String::new(), |u| format!(r#", "upto": "{u}""#));
    let req = format!(
        r#"{{"form": 1, "shapes": [{{"name": "s", "query": "{query}", "position": {at}{upto}}}]}}"#
    );
    one(s, "SYNC $1", &[Value::Text(req)])
}

#[test]
fn a_changed_row_comes_as_its_changed_columns() {
    let mut s = Session::new(db(1_000_000));
    run(
        &mut s,
        "CREATE TABLE t (a int, b text, c numeric, d text, PRIMARY KEY (a, b)); \
         INSERT INTO t VALUES (1, 'x', 1.0, 'one'), (2, 'y', 2.0, 'two'), (3, 'z', 3.0, 'three')",
    );
    let q = "SELECT * FROM t";
    let first = asked(&mut s, q, 0, None);
    assert_eq!(at(&mut s, &first, "form"), "1");
    assert_eq!(at(&mut s, &first, "shapes,0,reset"), "true");
    assert_eq!(at(&mut s, &first, "shapes,0,query"), q);
    assert_eq!(changes(&mut s, &first).len(), 3);
    let held = position(&mut s, &first);
    run(
        &mut s,
        "UPDATE t SET d = 'zwei' WHERE a = 2; UPDATE t SET c = 1.5, d = 'eins' WHERE a = 1; \
         DELETE FROM t WHERE a = 3; INSERT INTO t VALUES (4, 'w', 4, 'four')",
    );
    for how in ["auto", "whole"] {
        run(&mut s, &format!("SET sync_changes = '{how}'"));
        let next = asked(&mut s, q, held, None);
        assert_eq!(
            changes(&mut s, &next),
            [
                r#"-1 {"a": 3, "b": "z", "c": 3, "d": "three"}"#,
                r#"1 {"a": 1, "b": "x", "c": 1.5, "d": "eins"}"#,
                r#"2 {"a": 2, "b": "y", "d": "zwei"}"#,
                r#"1 {"a": 4, "b": "w", "c": 4, "d": "four"}"#,
            ],
            "{how}"
        );
        // What the device has it is not told again; to what it is an
        // answer, it is.
        assert_eq!(at(&mut s, &next, "shapes,0,since"), held.to_string());
        for none in ["columns", "key", "reset", "upto", "from"] {
            assert_eq!(at(&mut s, &next, &format!("shapes,0,{none}")), "NULL");
        }
        // A device that did not say so is answered as before.
        let old = sync(&mut s, q, held, 0);
        assert_eq!(at(&mut s, &old, "form"), "NULL");
        assert_eq!(at(&mut s, &old, "shapes,0,reset"), "false");
        assert!(at(&mut s, &old, "shapes,0,columns").contains("numeric"));
        assert!(
            changes(&mut s, &old)
                .contains(&r#"1 {"a": 2, "b": "y", "c": 2, "d": "zwei"}"#.to_string())
        );
    }
}

/// The ids of an answer's rows now there.
fn ids(s: &mut Session, answer: &Value) -> Vec<i64> {
    let sql = "SELECT (c -> 1 ->> 'id')::int FROM json_array_elements($1::json #> '{shapes,0,changes}') c \
               WHERE c ->> 0 <> '-1'";
    let texts = texts(s, sql, std::slice::from_ref(answer));
    texts.iter().map(|t| t.parse().unwrap()).collect()
}

#[test]
fn a_large_shape_is_copied_in_parts() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv.clone());
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int, owner text); \
         INSERT INTO t SELECT g, 0, CASE WHEN g % 20 = 0 THEN 'bob' ELSE 'ann' END \
           FROM generate_series(1, 110000) g; \
         CREATE ROLE ann LOGIN; GRANT SELECT ON t TO ann; ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY own ON t USING (owner = current_user)",
    );
    let q = "SELECT id, v FROM t";
    let login = || {
        let mut s = Session::new(kv.clone());
        s.login("ann").unwrap();
        s
    };
    let mut ann = login();
    let refused = |s: &mut Session, req: &str| {
        s.run(
            &parse("SYNC $1").unwrap().remove(0),
            &[Value::Text(req.into())],
        )
        .unwrap_err()
    };
    let old = format!(r#"{{"shapes": [{{"name": "s", "query": "{q}"}}]}}"#);
    assert_eq!(refused(&mut ann, &old).code, "54000");
    let mut held = std::collections::BTreeMap::new();
    let (mut from, mut upto, mut parts) = (0, None::<String>, 0);
    loop {
        let a = asked(&mut ann, q, from, upto.as_deref());
        parts += 1;
        let got = ids(&mut s, &a);
        assert!(got.len() <= 10_010, "{}", got.len());
        if parts == 3 {
            // Row 1 changed below, and 9 was let go of: told with the part.
            let c = changes(&mut s, &a);
            assert_eq!(
                c[..2],
                [r#"-1 {"v": 0, "id": 9}"#, r#"1 {"v": 5, "id": 1}"#]
            );
            held.remove(&9);
        }
        for id in got {
            held.insert(id, ());
        }
        from = position(&mut s, &a);
        let next = at(&mut s, &a, "shapes,0,upto");
        if next == "NULL" {
            break;
        }
        // The key it ends with is of the last row sent (`id` is the key's
        // last bytes): never one ann may not read.
        let last = i64::from_str_radix(&next[next.len() - 8..], 16).unwrap() & 0x7fff_ffff;
        assert_eq!(Some(&last), held.keys().last(), "{next}");
        upto = Some(next);
        match parts {
            2 => run(
                &mut s,
                "UPDATE t SET v = 5 WHERE id IN (1, 100001); UPDATE t SET owner = 'bob' WHERE id IN (9, 100009)",
            ),
            // Another session knows nothing of the keys written: it merges.
            4 => {
                run(&mut s, "UPDATE t SET v = 6 WHERE id = 2");
                ann = login();
            }
            _ => {}
        }
    }
    assert_eq!(parts, 11);
    let there = texts(
        &mut s,
        "SELECT id FROM t WHERE owner = 'ann' ORDER BY id",
        &[],
    );
    let held: Vec<String> = held.keys().map(|k| k.to_string()).collect();
    assert!(held == there);
    // Whole now: compared as it is, by a session that followed and not.
    run(&mut s, "UPDATE t SET v = 7 WHERE id = 100011");
    for mut one in [ann, login()] {
        let a = asked(&mut one, q, from, None);
        assert_eq!(changes(&mut s, &a), [r#"1 {"v": 7, "id": 100011}"#]);
        assert_eq!(at(&mut s, &a, "shapes,0,upto"), "NULL");
    }
    // A key no server told, and one without its position.
    let mut ann = login();
    for (position, upto) in [("7", "zz"), ("7", ""), ("null", "00")] {
        let req = format!(
            r#"{{"form": 1, "shapes": [{{"name": "s", "query": "{q}", "position": {position}, "upto": "{upto}"}}]}}"#
        );
        assert_eq!(refused(&mut ann, &req).code, "22023", "{upto}");
    }
}

#[test]
fn a_large_shape_needs_the_history() {
    let mut s = Session::new(db(0));
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t SELECT g FROM generate_series(1, 100001) g",
    );
    let req = r#"{"form": 1, "shapes": [{"name": "s", "query": "SELECT * FROM t"}]}"#;
    let e = s
        .run(
            &parse("SYNC $1").unwrap().remove(0),
            &[Value::Text(req.into())],
        )
        .unwrap_err();
    assert_eq!(e.code, "54000");
    assert!(e.hint.as_ref().unwrap().contains("--history"), "{e:?}");
}

/// What an error says of the moment and not of the write ends the whole
/// request with nothing recorded (gh #89): sent again, its writes apply.
/// The write's own errors refuse it, and the next goes on.
#[test]
fn only_a_writes_own_error_refuses_it() {
    let kv = db(1_000_000);
    let mut s = Session::new(kv);
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int); \
         CREATE TABLE trouble (code text PRIMARY KEY); \
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ \
         DECLARE c text; BEGIN \
           SELECT code INTO c FROM trouble; \
           IF c IS NOT NULL AND NEW.v = 2 THEN RAISE EXCEPTION 'now' USING ERRCODE = c; END IF; \
           RETURN NEW; END $$; \
         CREATE TRIGGER b BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
    );
    let q = "SELECT id, v FROM t";
    let three = |from: u64| -> Vec<String> {
        (0..3)
            .map(|i| {
                let id = from + i;
                let row = format!(r#"{{"id": {id}, "v": {}}}"#, i + 1);
                write(id, "insert", &format!(r#"{{"id": {id}}}"#), &row, "")
            })
            .collect()
    };
    let mut from = 1;
    for code in [
        "57014", "57P01", "53000", "53100", "53200", "53300", "53400", "58000", "58030", "08006",
        "40P01", "40001", "55P03", "55006", "72000", "25006", "XX001",
    ] {
        run(&mut s, &format!("INSERT INTO trouble VALUES ('{code}')"));
        let req = format!(
            r#"{{"device": "d", "acked": 0, "clock": 1, "shapes": [{{"name": "s", "query": "{q}"}}], "writes": [{}]}}"#,
            three(from).join(", ")
        );
        let stmt = parse("SYNC $1").unwrap().remove(0);
        let e = s.run(&stmt, &[Value::Text(req)]).unwrap_err();
        assert_eq!(e.code, code);
        run(&mut s, "DELETE FROM trouble");
        let a = push(&mut s, "d", q, &three(from), 0);
        let got = results(&mut s, &a);
        assert!(
            got.iter().all(|r| r.contains(" applied ")),
            "{code}: {got:?}"
        );
        from += 3;
    }
    for code in [
        "23505", "23514", "42501", "22003", "P0001", "40002", "54000",
    ] {
        run(&mut s, &format!("INSERT INTO trouble VALUES ('{code}')"));
        for _ in 0..2 {
            // (Sent again, it is answered as it was.)
            let a = push(&mut s, "d", q, &three(from), 0);
            let got = results(&mut s, &a);
            assert!(got[0].contains(" applied "), "{got:?}");
            assert!(got[1].contains(&format!(" refused {code}")), "{got:?}");
            assert!(got[2].contains(" applied "), "{got:?}");
            run(&mut s, "DELETE FROM trouble");
        }
        from += 3;
    }
}
