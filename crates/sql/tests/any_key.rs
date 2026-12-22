// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `part = ANY ($1)` of an array read through the key, a range an
//! element, as `part IN (…)` is (gh #59): a cache's `get_many`, an
//! ORM's `pk__in` sent as one array.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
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

/// The rows of `sql` given `params`, each rendered and joined by `|`.
fn rows(s: &mut Session, sql: &str, params: &[Value]) -> Vec<String> {
    let stmt = nucleus_sql::parse(sql).unwrap().remove(0);
    match s
        .run(&stmt, params)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        Output::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join("|"))
            .collect(),
        o => panic!("{o:?}"),
    }
}

fn ints(v: &[Option<i64>]) -> Value {
    Value::Array(
        v.iter()
            .map(|x| x.map_or(Value::Null, Value::Int))
            .collect(),
    )
}

fn plan(s: &mut Session, sql: &str, params: &[Value]) -> String {
    rows(s, &format!("EXPLAIN {sql}"), params).join("\n")
}

#[test]
fn any_of_an_array_reads_through_the_primary_key() {
    let mut s = Session::new(db());
    run(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(
        &mut s,
        "INSERT INTO t SELECT g, 'v' || g FROM generate_series(1, 2000) g; ANALYZE t",
    );
    let q = "SELECT id, v FROM t WHERE id = ANY ($1) ORDER BY id";
    let p = plan(&mut s, q, &[ints(&[Some(3), Some(7)])]);
    assert!(p.contains("primary key") && p.contains("= ANY"), "{p}");
    // Its elements, a duplicate read once, a NULL and one not there
    // matching nothing.
    assert_eq!(
        rows(
            &mut s,
            q,
            &[ints(&[Some(7), Some(3), Some(7), None, Some(5000)])]
        ),
        ["3|v3", "7|v7"]
    );
    // An empty array, a NULL one: no rows.
    assert!(rows(&mut s, q, &[ints(&[])]).is_empty());
    assert!(rows(&mut s, q, &[Value::Null]).is_empty());
    // With other conditions, still checked.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM t WHERE id = ANY ($1) AND v <> 'v4' ORDER BY id",
            &[ints(&[Some(4), Some(9)])]
        ),
        ["9"]
    );
    // `<> ANY`, `= ALL`: not ranges, the right answers still.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM t WHERE id <> ALL ($1)",
            &[ints(&[Some(1), Some(2)])]
        ),
        ["1998"]
    );
}

#[test]
fn any_of_an_array_after_a_key_prefix_and_on_an_index() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE kv (ns text, k int, v int, PRIMARY KEY (ns, k)); CREATE INDEX kv_v ON kv (v)",
    );
    run(
        &mut s,
        "INSERT INTO kv SELECT 'n' || (g % 4), g, g * 10 FROM generate_series(1, 4000) g; ANALYZE kv",
    );
    let q = "SELECT k FROM kv WHERE ns = 'n1' AND k = ANY ($1) ORDER BY k";
    let p = plan(&mut s, q, &[ints(&[Some(1), Some(5)])]);
    assert!(p.contains("primary key") && p.contains("= ANY"), "{p}");
    // 2 is in `n2`, not `n1`.
    assert_eq!(
        rows(&mut s, q, &[ints(&[Some(1), Some(2), Some(5)])]),
        ["1", "5"]
    );
    let q = "SELECT k FROM kv WHERE v = ANY ($1) ORDER BY k";
    let p = plan(&mut s, q, &[ints(&[Some(10)])]);
    assert!(p.contains("kv_v"), "{p}");
    assert_eq!(
        rows(&mut s, q, &[ints(&[Some(30), Some(10), Some(31)])]),
        ["1", "3"]
    );
}
