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

/// A long list — an index's rows checked against it, a table's without
/// one, in a query and a write, on one thread and several — answers as a
/// join with its elements (gh #88).
#[test]
fn a_long_list_is_looked_up_and_answers_as_a_join() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE t (id uuid PRIMARY KEY, n bigint, s text, c char(8), d numeric, f float8, day date, at timestamptz)",
    );
    run(
        &mut s,
        "INSERT INTO t SELECT md5(i::text)::uuid, nullif(i, 7), 's' || i, 'c' || i, i + 0.5, i / 4.0, DATE '2020-01-01' + i, TIMESTAMPTZ '2020-01-01 00:00Z' + i * INTERVAL '1 hour' FROM generate_series(1, 20000) g(i); ANALYZE t",
    );
    // Every third row's, one of no row, and one twice.
    let array = |s: &mut Session, col: &str| {
        let q = format!("SELECT string_agg({col}::text, ',' ORDER BY n) FROM t WHERE n % 3 = 0");
        let l = rows(s, &q, &[]).remove(0);
        let first = l.split(',').next().unwrap().to_string();
        Value::Text(format!("{{{l},{first}}}"))
    };
    for (col, ty) in [
        ("id", "uuid"),
        ("n", "bigint"),
        ("s", "text"),
        ("c", "char(8)"),
        ("d", "numeric"),
        ("f", "float8"),
        ("day", "date"),
        ("at", "timestamptz"),
    ] {
        let l = array(&mut s, col);
        let l = match (l, ty) {
            // (A timestamp's text holds a space, a char's its blanks.)
            (Value::Text(l), "timestamptz") => Value::Text(
                l.replace('{', "{\"")
                    .replace(',', "\",\"")
                    .replace('}', "\"}"),
            ),
            (l, _) => l,
        };
        let count = |s: &mut Session, cond: &str| {
            let q = format!("SELECT count(*), sum(n) FROM t WHERE {cond}");
            rows(s, &q, std::slice::from_ref(&l)).remove(0)
        };
        // 3 + 6 + … + 19998.
        let want = format!("6666|{}", 3 * (6666i64 * 6667 / 2));
        assert_eq!(
            count(&mut s, &format!("{col} = ANY ($1::{ty}[])")),
            want,
            "{col}"
        );
        // Of the row that has none, unknown.
        let others = 20000 - 6666 - i64::from(col == "n");
        let got = count(&mut s, &format!("{col} <> ALL ($1::{ty}[])"));
        assert!(got.starts_with(&format!("{others}|")), "{col}: {got}");
        // With a NULL in it, what is not there is unknown.
        assert_eq!(
            count(
                &mut s,
                &format!("{col} = ANY (array_append($1::{ty}[], NULL))")
            ),
            want,
            "{col}"
        );
        assert_eq!(
            count(
                &mut s,
                &format!("{col} <> ALL (array_append($1::{ty}[], NULL))")
            ),
            "0|NULL",
            "{col}"
        );
        // An uncorrelated subquery's rows as the array.
        assert_eq!(
            count(
                &mut s,
                &format!(
                    "{col} = ANY (ARRAY(SELECT {col} FROM t WHERE n % 3 = 0)) AND $1 IS NOT NULL"
                )
            ),
            want,
            "{col}"
        );
    }
    // Two lists in one statement, and one run with another array after.
    let q = "SELECT count(*) FROM t WHERE n = ANY ($1::bigint[]) AND n <> ALL ($2::bigint[])";
    let to = |n: i64| ints(&(1..=n).map(Some).collect::<Vec<_>>());
    let stmt = nucleus_sql::parse(q).unwrap().remove(0);
    for (a, b, want) in [(100, 40, "60"), (40, 100, "0"), (3000, 10, "2990")] {
        let Output::Rows { rows, .. } = s.run(&stmt, &[to(a), to(b)]).unwrap() else {
            panic!("no rows");
        };
        assert_eq!(rows[0][0].render(), want, "{a} {b}");
    }
    // `IN` of as many parameters.
    let list: Vec<Value> = (1..=500).map(Value::Int).collect();
    let marks = (1..=500).map(|i| format!("${i}")).collect::<Vec<_>>();
    let q = format!(
        "SELECT count(*) FROM t WHERE n + 0 IN ({})",
        marks.join(",")
    );
    assert_eq!(rows(&mut s, &q, &list), ["499"]);
    // A write.
    let q = "UPDATE t SET s = 'x' WHERE n = ANY ($1::bigint[]) RETURNING 1";
    assert_eq!(rows(&mut s, q, &[to(300)]).len(), 299);
    let q = "DELETE FROM t WHERE id = ANY ($1::uuid[]) RETURNING 1";
    let l = array(&mut s, "id");
    assert_eq!(rows(&mut s, q, &[l]).len(), 6666);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t", &[]), ["13334"]);
}
