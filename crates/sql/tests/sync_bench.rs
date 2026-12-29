// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What sync sends and how long it takes (gh #79), run by hand:
//! `cargo test --release -p nucleus-sql --test sync_bench -- --ignored
//! --nocapture`; `SYNC_ROWS` (100000) is how many rows the first copy has.

use std::sync::Arc;
use std::time::Instant;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::parser::parse;
use nucleus_sql::{Output, Session, Value};

fn database(history: u64) -> Arc<dyn Kv> {
    let options = Options {
        history,
        ..Options::in_memory()
    };
    Arc::new(Database::open_in_memory(options).unwrap())
}

fn one(s: &mut Session, sql: &str, params: &[Value]) -> String {
    let stmt = parse(sql).unwrap().remove(0);
    match s.run(&stmt, params).unwrap() {
        Output::Rows { mut rows, .. } => rows.remove(0).remove(0).render(),
        Output::Command(c) => c,
    }
}

/// A round: the bytes asked and answered, and whether there is more.
fn round(d: &mut Session, s: &mut Session) -> (usize, usize, bool) {
    let req = one(d, "SYNC REQUEST", &[]);
    let ans = one(s, "SYNC $1", &[Value::Text(req.clone())]);
    let sizes = (req.len(), ans.len());
    let tag = one(d, "SYNC APPLY $1", &[Value::Text(ans)]);
    (sizes.0, sizes.1, tag.ends_with("MORE"))
}

#[test]
#[ignore = "a measurement"]
fn a_cell_changed() {
    for columns in [5usize, 20, 100] {
        let mut s = Session::new(database(1_000_000));
        let mut d = Session::new(database(0));
        let cols: Vec<String> = (1..columns).map(|c| format!("c{c} text")).collect();
        let vals: Vec<String> = (1..columns)
            .map(|c| format!("'value {c} of ' || g"))
            .collect();
        s.execute(&format!(
            "CREATE TABLE t (id int PRIMARY KEY, {}); \
             INSERT INTO t SELECT g, {} FROM generate_series(1, 1000) g",
            cols.join(", "),
            vals.join(", ")
        ))
        .unwrap();
        d.execute("SYNC SHAPE t AS SELECT * FROM t").unwrap();
        round(&mut d, &mut s);
        let quiet = round(&mut d, &mut s);
        s.execute("UPDATE t SET c1 = 'other' WHERE id = 7").unwrap();
        let down = round(&mut d, &mut s);
        d.execute("UPDATE t SET c1 = 'mine' WHERE id = 8").unwrap();
        let up = round(&mut d, &mut s);
        println!(
            "{columns:3} columns: the server's change {} bytes, the device's {} up and {} down",
            down.1 - quiet.1,
            up.0 - quiet.0,
            up.1 - quiet.1,
        );
    }
}

#[test]
#[ignore = "a measurement"]
fn the_first_copy() {
    let rows: usize = std::env::var("SYNC_ROWS").map_or(100_000, |n| n.parse().unwrap());
    let server = database(1_000_000);
    let mut s = Session::new(server.clone());
    let mut d = Session::new(database(0));
    s.execute(&format!(
        "CREATE TABLE t (id int PRIMARY KEY, a text, b int, c numeric, d timestamp); \
         INSERT INTO t SELECT g, 'the text of row ' || g, g % 100, g / 7.0, \
         '2026-01-01'::timestamp + g * interval '1 second' FROM generate_series(1, {rows}) g"
    ))
    .unwrap();
    d.execute("SYNC SHAPE t AS SELECT * FROM t").unwrap();
    let (mut n, mut bytes, mut most) = (0, 0, 0);
    let (mut ask, mut answer, mut apply) = (0.0, 0.0, 0.0);
    let mut slowest: f64 = 0.0;
    loop {
        let t = Instant::now();
        let req = one(&mut d, "SYNC REQUEST", &[]);
        ask += t.elapsed().as_secs_f64();
        let t = Instant::now();
        let ans = one(&mut s, "SYNC $1", &[Value::Text(req)]);
        slowest = slowest.max(t.elapsed().as_secs_f64());
        answer += t.elapsed().as_secs_f64();
        (n, bytes, most) = (n + 1, bytes + ans.len(), most.max(ans.len()));
        let t = Instant::now();
        let tag = one(&mut d, "SYNC APPLY $1", &[Value::Text(ans)]);
        apply += t.elapsed().as_secs_f64();
        if !tag.ends_with("MORE") {
            break;
        }
    }
    assert_eq!(one(&mut d, "SELECT count(*) FROM t", &[]), rows.to_string());
    println!(
        "{rows} rows: {n} rounds, {bytes} bytes ({most} the largest); asked {ask:.2} s, \
         answered {answer:.2} s ({slowest:.3} the slowest), applied {apply:.2} s"
    );
    // A session of its own, nothing changed: the shape compared.
    let t = Instant::now();
    let req = one(&mut d, "SYNC REQUEST", &[]);
    let mut other = Session::new(server);
    one(&mut other, "SYNC $1", &[Value::Text(req)]);
    println!("compared whole in {:.3} s", t.elapsed().as_secs_f64());
}
