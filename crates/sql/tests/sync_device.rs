// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Sync on a device (PLAN.md §M16.7 Y4): `SYNC SHAPE`, `SYNC REQUEST`
//! and `SYNC APPLY` against a server's `SYNC` — a device's table made
//! from its shape, its writes sent and answered, the server's changes
//! applied, a refused write undone and kept for the application, an
//! answer lost.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::parser::parse;
use nucleus_sql::{Output, Session, Value};

fn db(seed: u64, history: u64) -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(seed)),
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

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn one(s: &mut Session, sql: &str, params: &[Value]) -> Value {
    let stmt = parse(sql).unwrap().remove(0);
    match s.run(&stmt, params).unwrap() {
        Output::Rows { mut rows, .. } => rows.remove(0).remove(0),
        other => panic!("{other:?}"),
    }
}

fn apply(d: &mut Session, answer: Value) {
    let stmt = parse("SYNC APPLY $1").unwrap().remove(0);
    d.run(&stmt, &[answer]).unwrap();
}

/// One exchange: the device's request run on the server, its answer
/// applied (the json as text, as a driver carries it).
fn round(d: &mut Session, server: &mut Session) {
    let req = one(d, "SYNC REQUEST", &[]);
    let ans = one(server, "SYNC $1", &[Value::Text(req.render())]);
    apply(d, Value::Text(ans.render()));
}

fn devices() -> (Session, Session) {
    let server = Session::new(db(1, 1_000_000));
    let device = Session::new(db(2, 0));
    (server, device)
}

/// A table in a schema: the exchange names it with its schema, and the
/// device makes both.
#[test]
fn a_table_in_a_schema_syncs() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE SCHEMA app; CREATE TABLE app.todos (id int PRIMARY KEY, title text); \
         CREATE TABLE todos (id int PRIMARY KEY); INSERT INTO todos VALUES (77); \
         INSERT INTO app.todos VALUES (1, 'milk')",
    );
    run(&mut d, "SYNC SHAPE mine AS SELECT * FROM app.todos");
    let req = one(&mut d, "SYNC REQUEST", &[]);
    assert!(!req.render().contains("u001f"), "{}", req.render());
    let ans = one(&mut s, "SYNC $1", &[Value::Text(req.render())]);
    assert!(!ans.render().contains("u001f"), "{}", ans.render());
    apply(&mut d, Value::Text(ans.render()));
    assert_eq!(texts(&mut d, "SELECT * FROM app.todos"), ["1 milk"]);
    run(&mut d, "INSERT INTO app.todos VALUES (2, 'eggs')");
    run(
        &mut s,
        "UPDATE app.todos SET title = 'oat milk' WHERE id = 1",
    );
    round(&mut d, &mut s);
    for x in [&mut s, &mut d] {
        assert_eq!(
            texts(x, "SELECT * FROM app.todos ORDER BY id"),
            ["1 oat milk", "2 eggs"]
        );
    }
    assert_eq!(texts(&mut s, "SELECT * FROM todos"), ["77"]);
}

#[test]
fn a_device_holds_its_shape_and_its_writes_reach_the_server() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE TABLE todos (id int PRIMARY KEY, list int NOT NULL, title text, done bool, v vector(2)); \
         INSERT INTO todos VALUES (1, 1, 'milk', false, '[1,2]'), (2, 1, 'eggs', false, NULL), \
                                  (3, 2, 'nails', false, NULL)",
    );
    run(
        &mut d,
        "SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1",
    );
    round(&mut d, &mut s);
    // The table made from the server's columns, the shape's rows in it.
    assert_eq!(
        texts(&mut d, "SELECT * FROM todos ORDER BY id"),
        ["1 1 milk f [1,2]", "2 1 eggs f NULL"]
    );
    assert_eq!(
        texts(
            &mut d,
            "SELECT name, type, nullable, in_primary_key FROM nc_catalog.columns \
             WHERE table_name = 'todos' ORDER BY position"
        ),
        [
            "id integer f t",
            "list integer f f",
            "title text t f",
            "done boolean t f",
            "v vector(2) t f"
        ]
    );
    // The device writes offline; the server writes too.
    run(
        &mut d,
        "INSERT INTO todos VALUES (10, 1, 'tea', false, NULL); \
         UPDATE todos SET done = true WHERE id = 1; DELETE FROM todos WHERE id = 2",
    );
    run(
        &mut s,
        "INSERT INTO todos VALUES (4, 1, 'bread', false, NULL); UPDATE todos SET list = 1 WHERE id = 3",
    );
    round(&mut d, &mut s);
    let want = [
        "1 1 milk t [1,2]",
        "3 1 nails f NULL",
        "4 1 bread f NULL",
        "10 1 tea f NULL",
    ];
    assert_eq!(texts(&mut s, "SELECT * FROM todos ORDER BY id"), want);
    assert_eq!(texts(&mut d, "SELECT * FROM todos ORDER BY id"), want);
    // Nothing left to send; nothing refused.
    assert_eq!(
        texts(&mut d, "SELECT count(*) FROM nc_catalog.sync_outbox"),
        ["0"]
    );
    assert_eq!(texts(&mut d, "SELECT count(*) FROM nc_sync_refused"), ["0"]);
    // A row moved out of the shape on the server leaves the device.
    run(&mut s, "UPDATE todos SET list = 2 WHERE id = 4");
    round(&mut d, &mut s);
    assert_eq!(
        texts(&mut d, "SELECT id FROM todos ORDER BY id"),
        ["1", "3", "10"]
    );
}

#[test]
fn a_refused_write_is_undone_and_kept_for_the_application() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int CHECK (v < 100)); INSERT INTO t VALUES (1, 1), (2, 2)",
    );
    run(&mut d, "SYNC SHAPE all_t AS SELECT * FROM t");
    round(&mut d, &mut s);
    // Both change row 1 offline: the server's write wins. A value the
    // server's check refuses.
    run(&mut s, "UPDATE t SET v = 50 WHERE id = 1");
    run(
        &mut d,
        "UPDATE t SET v = 10 WHERE id = 1; UPDATE t SET v = 200 WHERE id = 2",
    );
    round(&mut d, &mut s);
    assert_eq!(
        texts(&mut d, "SELECT * FROM t ORDER BY id"),
        ["1 50", "2 2"]
    );
    assert_eq!(
        texts(
            &mut d,
            "SELECT seq, table_name, op, code FROM nc_sync_refused ORDER BY seq"
        ),
        ["1 t update 23N01", "2 t update 23514"]
    );
    // The application handles them and deletes them.
    run(&mut d, "DELETE FROM nc_sync_refused");
    round(&mut d, &mut s);
    assert_eq!(texts(&mut d, "SELECT count(*) FROM nc_sync_refused"), ["0"]);
}

#[test]
fn a_lost_answer_is_asked_again_and_nothing_is_applied_twice() {
    let (mut s, mut d) = devices();
    run(&mut s, "CREATE TABLE c (id int PRIMARY KEY, n int)");
    run(&mut d, "SYNC SHAPE c AS SELECT * FROM c");
    round(&mut d, &mut s);
    run(&mut d, "INSERT INTO c VALUES (1, 1)");
    // Sent, applied, the answer lost on the way back.
    let req = one(&mut d, "SYNC REQUEST", &[]);
    one(&mut s, "SYNC $1", &[Value::Text(req.render())]);
    // The device writes on, then reaches the server again.
    run(&mut d, "UPDATE c SET n = n + 1 WHERE id = 1");
    round(&mut d, &mut s);
    assert_eq!(texts(&mut s, "SELECT * FROM c"), ["1 2"]);
    assert_eq!(texts(&mut d, "SELECT * FROM c"), ["1 2"]);
    // A request applied twice on the device (a doubled answer): no harm.
    let req = one(&mut d, "SYNC REQUEST", &[]);
    let ans = one(&mut s, "SYNC $1", &[Value::Text(req.render())]);
    apply(&mut d, Value::Text(ans.render()));
    apply(&mut d, Value::Text(ans.render()));
    assert_eq!(texts(&mut d, "SELECT * FROM c"), ["1 2"]);
}

#[test]
fn a_write_made_while_an_exchange_is_on_the_way_is_kept() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1)",
    );
    run(&mut d, "SYNC SHAPE t AS SELECT * FROM t");
    round(&mut d, &mut s);
    // The request leaves; the server and the device change the row; the
    // answer (with the server's change) arrives after the device's write.
    let req = one(&mut d, "SYNC REQUEST", &[]);
    run(&mut s, "UPDATE t SET v = 5");
    let ans = one(&mut s, "SYNC $1", &[Value::Text(req.render())]);
    run(&mut d, "UPDATE t SET v = 7");
    apply(&mut d, Value::Text(ans.render()));
    // The device's own write stays until its answer: then the server's.
    assert_eq!(texts(&mut d, "SELECT v FROM t"), ["7"]);
    round(&mut d, &mut s);
    assert_eq!(texts(&mut d, "SELECT v FROM t"), ["5"]);
    assert_eq!(texts(&mut d, "SELECT code FROM nc_sync_refused"), ["23N01"]);
}

#[test]
fn a_table_the_server_altered_is_made_again() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1)",
    );
    run(&mut d, "SYNC SHAPE t AS SELECT * FROM t");
    round(&mut d, &mut s);
    run(
        &mut s,
        "ALTER TABLE t ADD COLUMN note text; UPDATE t SET note = 'x'",
    );
    round(&mut d, &mut s);
    assert_eq!(texts(&mut d, "SELECT * FROM t"), ["1 1 x"]);
    // Its writes are captured still.
    run(&mut d, "UPDATE t SET note = 'y'");
    round(&mut d, &mut s);
    assert_eq!(texts(&mut s, "SELECT * FROM t"), ["1 1 y"]);
}

#[test]
fn shapes_are_kept_dropped_and_refused() {
    let (mut s, mut d) = devices();
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 2)",
    );
    assert_eq!(d.execute("SYNC REQUEST").unwrap_err().code, "55000");
    run(&mut d, "SYNC SHAPE a AS SELECT * FROM t WHERE v = 1");
    assert_eq!(
        d.execute("SYNC SHAPE b AS SELECT * FROM t")
            .unwrap_err()
            .code,
        "0A000"
    );
    assert_eq!(
        d.execute("SYNC SHAPE c AS SELECT v FROM t GROUP BY v")
            .unwrap_err()
            .code,
        "0A000"
    );
    round(&mut d, &mut s);
    assert_eq!(texts(&mut d, "SELECT id FROM t"), ["1"]);
    // The same name, another query: the shape is sent whole again.
    run(&mut d, "SYNC SHAPE a AS SELECT * FROM t WHERE v = 2");
    round(&mut d, &mut s);
    assert_eq!(texts(&mut d, "SELECT id FROM t"), ["2"]);
    assert_eq!(
        texts(
            &mut d,
            "SELECT name, table_name, position > 0 FROM nc_catalog.sync_shapes"
        ),
        ["a t t"]
    );
    // Dropped: its writes no longer sent, its table kept.
    run(&mut d, "UPDATE t SET v = 3; SYNC DROP SHAPE a");
    assert_eq!(
        texts(&mut d, "SELECT count(*) FROM nc_catalog.sync_outbox"),
        ["0"]
    );
    assert_eq!(texts(&mut d, "SELECT * FROM t"), ["2 3"]);
    run(&mut d, "UPDATE t SET v = 4");
    assert_eq!(
        texts(&mut d, "SELECT count(*) FROM nc_catalog.sync_outbox"),
        ["0"]
    );
    assert_eq!(d.execute("SYNC DROP SHAPE a").unwrap_err().code, "42704");
    assert_eq!(d.execute("BEGIN; SYNC REQUEST").unwrap_err().code, "25001");
}

/// A round given and taken by hand: the request, the answer.
fn half(d: &mut Session, server: &mut Session) -> (String, String) {
    let req = one(d, "SYNC REQUEST", &[]).render();
    let ans = one(server, "SYNC $1", &[Value::Text(req.clone())]).render();
    (req, ans)
}

#[test]
fn an_update_goes_as_its_changed_columns_to_a_server_that_takes_them() {
    let (mut server, mut d) = devices();
    run(
        &mut server,
        "CREATE TABLE w (id int PRIMARY KEY, a text, b text, n int GENERATED ALWAYS AS (length(a)) STORED); \
         INSERT INTO w (id, a, b) VALUES (1, 'a', 'b'), (2, 'a', 'b')",
    );
    run(&mut d, "SYNC SHAPE w AS SELECT * FROM w");
    round(&mut d, &mut server);
    run(&mut d, "UPDATE w SET b = 'mine' WHERE id = 1");
    let (req, _) = half(&mut d, &mut server);
    assert!(req.contains(r#""changed": {"b": "mine"}"#), "{req}");
    assert!(!req.contains(r#""after""#), "{req}");
    // The answer was lost; the next one's server may be another: whole.
    let (req, ans) = half(&mut d, &mut server);
    assert!(req.contains(r#""after""#), "{req}");
    assert!(!req.contains(r#""changed""#), "{req}");
    // The server has it as it was written, and says no more.
    assert!(ans.contains(r#""same": true"#), "{ans}");
    assert!(!ans.contains(r#""row""#), "{ans}");
    apply(&mut d, Value::Text(ans));
    // Not as it was written (a generated column): it says how it is.
    run(&mut d, "UPDATE w SET a = 'aaa' WHERE id = 2");
    let (req, ans) = half(&mut d, &mut server);
    assert!(req.contains(r#""changed": {"a": "aaa"}"#), "{req}");
    assert!(ans.contains(r#""row""#), "{ans}");
    apply(&mut d, Value::Text(ans));
    let all = "SELECT * FROM w ORDER BY id";
    assert_eq!(texts(&mut d, all), ["1 a mine 1", "2 aaa b 3"]);
    assert_eq!(texts(&mut d, all), texts(&mut server, all));
}

#[test]
fn an_answer_to_another_request_is_let_go() {
    let (mut server, mut d) = devices();
    run(
        &mut server,
        "CREATE TABLE w (id int PRIMARY KEY, v int, x int); INSERT INTO w VALUES (1, 1, 1), (2, 2, 2)",
    );
    run(&mut d, "SYNC SHAPE w AS SELECT * FROM w WHERE id = 1");
    let (_, late) = half(&mut d, &mut server);
    // Another query meanwhile, held at no commit either.
    run(&mut d, "SYNC SHAPE w AS SELECT * FROM w WHERE id = 2");
    apply(&mut d, Value::Text(late));
    round(&mut d, &mut server);
    assert_eq!(texts(&mut d, "SELECT * FROM w"), ["2 2 2"]);
    // One overtaken: what it says changed is no longer so.
    run(&mut server, "UPDATE w SET v = 20 WHERE id = 2");
    let (_, late) = half(&mut d, &mut server);
    run(&mut server, "UPDATE w SET v = 2, x = 20 WHERE id = 2");
    round(&mut d, &mut server);
    apply(&mut d, Value::Text(late));
    round(&mut d, &mut server);
    assert_eq!(texts(&mut d, "SELECT * FROM w"), ["2 2 20"]);
}

#[test]
fn a_copy_in_parts_goes_on_where_it_was() {
    let (mut server, mut d) = devices();
    run(
        &mut server,
        "SET sync_changes = 'parts'; CREATE TABLE w (id int PRIMARY KEY, v int); \
         INSERT INTO w SELECT g, g FROM generate_series(1, 8) g",
    );
    run(&mut d, "SYNC SHAPE w AS SELECT * FROM w");
    let state = |d: &mut Session| texts(d, "SELECT whole FROM nc_catalog.sync_shapes");
    let mut tag = |d: &mut Session| {
        let (_, ans) = half(d, &mut server);
        match d
            .run(
                &parse("SYNC APPLY $1").unwrap().remove(0),
                &[Value::Text(ans)],
            )
            .unwrap()
        {
            Output::Command(c) => c,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(state(&mut d), ["f"]);
    assert_eq!(tag(&mut d), "SYNC APPLY MORE");
    assert_eq!(state(&mut d), ["f"]);
    assert_eq!(texts(&mut d, "SELECT count(*), max(id) FROM w"), ["3 3"]);
    // A write of its own past the part: sent, answered, and there.
    run(&mut d, "INSERT INTO w VALUES (100, 1)");
    assert_eq!(tag(&mut d), "SYNC APPLY MORE");
    assert_eq!(texts(&mut d, "SELECT count(*), max(id) FROM w"), ["7 100"]);
    assert_eq!(tag(&mut d), "SYNC APPLY");
    assert_eq!(state(&mut d), ["t"]);
    assert_eq!(texts(&mut d, "SELECT count(*), max(id) FROM w"), ["9 100"]);
    // The device's table dropped: asked whole again, not its changes.
    run(&mut d, "DROP TABLE w");
    tag(&mut d);
    assert_eq!(state(&mut d), ["f"]);
    while tag(&mut d).ends_with("MORE") {}
    assert_eq!(texts(&mut d, "SELECT count(*), max(id) FROM w"), ["9 100"]);
}
