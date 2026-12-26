// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Range types (PLAN.md §M30 A6) in every storage, partitioned and by an
//! index.  What they mean is `slt/120_ranges.slt`'s.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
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

#[test]
fn ranges_in_every_storage() {
    for storage in ["row", "column"] {
        let mut s = Session::new(db());
        run(
            &mut s,
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, r int4range, n numrange) WITH (storage = '{storage}')"
            ),
        );
        run(
            &mut s,
            "INSERT INTO t SELECT g, int4range(g, g + g % 5), \
             CASE WHEN g % 4 > 0 THEN numrange(g % 4, NULL) END FROM generate_series(1, 6000) AS g",
        );
        let check = |s: &mut Session, when: &str| {
            for (sql, want) in [
                ("SELECT count(*) FROM t WHERE isempty(r)", vec!["1200"]),
                ("SELECT count(*) FROM t WHERE r @> 100", vec!["2"]),
                (
                    "SELECT id FROM t WHERE r && '[2999,3001)' ORDER BY id",
                    vec!["2998", "2999"],
                ),
                ("SELECT id FROM t WHERE r = '[7,9)'", vec!["7"]),
                (
                    "SELECT n, count(*) FROM t GROUP BY n ORDER BY n",
                    vec!["[1,) 1500", "[2,) 1500", "[3,) 1500", "NULL 1500"],
                ),
                (
                    "SELECT count(*) FROM t a JOIN t b ON a.r = b.r WHERE NOT isempty(a.r)",
                    vec!["4800"],
                ),
                ("SELECT max(upper(r)), min(lower(r)) FROM t", vec!["6003 1"]),
            ] {
                assert_eq!(rows(s, sql), want, "{storage} {when}: {sql}");
            }
        };
        check(&mut s, "as written");
        run(&mut s, "CREATE INDEX ON t (r)");
        check(&mut s, "indexed");
    }
}

#[test]
fn partitions_by_a_range_column() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE p (d daterange, n int) PARTITION BY LIST (d)",
    );
    run(
        &mut s,
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN ('[2024-01-01,2024-01-31]')",
    );
    run(
        &mut s,
        "INSERT INTO p VALUES ('[2024-01-01,2024-02-01)', 1)",
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM p1"),
        ["[2024-01-01,2024-02-01) 1"]
    );
    assert_eq!(code(&mut s, "INSERT INTO p VALUES ('empty', 1)"), "23514");
}
