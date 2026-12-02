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
