// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `trino` connector against a real server, where `NUCLEUS_TRINO` names it
//! (`host:port`, of its plain port; `scripts/foreign-test.sh` starts one).
//! What is asked of a foreign table is asked of a local one with the same
//! rows too: the answers are to be the same.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::secrets::{StaticKey, set_keyring};
use nucleus_sql::ext::{Error, Output, Registry, Session};
use nucleus_testkit::foreign::Same;

const USER: &str = "nucleus";

fn server() -> Option<(String, u16)> {
    let Ok(s) = std::env::var("NUCLEUS_TRINO") else {
        eprintln!("NUCLEUS_TRINO names no server: the tests against a real one are skipped");
        return None;
    };
    let (h, p) = s.rsplit_once(':').expect("host:port");
    Some((h.to_string(), p.parse().expect("a port")))
}

fn password() -> Option<String> {
    std::env::var("NUCLEUS_TRINO_PASSWORD").ok()
}

fn encryption() -> nucleus_trino_fdw::Encryption {
    nucleus_trino_fdw::Encryption {
        verified: None,
        unverified: Some(Arc::new(
            nucleus_tls_client::ClientTls::without_verification(),
        )),
    }
}

/// A session of a new database, with the server `there`.
fn session(server: &(String, u16), db: &str) -> Session {
    set_keyring(Some(Arc::new(StaticKey([3; 32]))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_trino_fdw::connector(encryption())))
        .unwrap();
    let kv: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(2)),
            Path::new("/local"),
            Options::default(),
        )
        .unwrap(),
    );
    let mut s = Session::with_registry(kv, Arc::new(r));
    let secret = match password() {
        Some(p) => {
            run(&mut s, &format!("CREATE SECRET pw VALUE '{p}'"));
            ", secret 'pw'"
        }
        None => "",
    };
    run(
        &mut s,
        &format!(
            "CREATE SERVER there FOREIGN DATA WRAPPER trino
             OPTIONS (host '{}', port '{}', dbname '{db}');
             CREATE USER MAPPING FOR public SERVER there OPTIONS (user '{USER}'{secret})",
            server.0, server.1
        ),
    );
    s
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| {
        let sql: String = sql.chars().take(500).collect();
        panic!("{sql}: {} {} {:?}", e.code, e.message, e.hint);
    });
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match s.execute(sql).map(|mut o| o.pop()) {
        Ok(Some(Output::Rows { rows, .. })) => rows
            .iter()
            .map(|r| r.iter().map(|v| v.render()).collect())
            .collect(),
        Ok(o) => panic!("{sql}: {o:?}"),
        Err(e) => panic!("{sql}: {} {} {:?}", e.code, e.message, e.hint),
    }
}

fn one(s: &mut Session, sql: &str) -> String {
    rows(s, sql).concat().join("|")
}

fn fails(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql) {
        Err(e) => e,
        Ok(o) => panic!("{sql}: {o:?}"),
    }
}

/// Statements said to the server itself.
fn there(server: &(String, u16), statements: &[&str]) {
    use nucleus_sql_fdw::link::{Encrypt, Link, Target};
    use nucleus_trino_fdw::client::Client;
    let t = std::time::Duration::from_secs(60);
    let mut c = Client::connect(Target {
        host: server.0.clone(),
        port: server.1,
        database: Some("memory".into()),
        user: USER.into(),
        password: password(),
        encrypt: Encrypt::No,
        known: true,
        addresses: Vec::new(),
        connect_timeout: t,
        read_timeout: t,
        progress: Default::default(),
    })
    .unwrap();
    for sql in statements {
        c.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// What a number that is none, and those without end, are compared as.
const FLOATS: &str =
    "(1, 'NaN', 'NaN'), (2, 'Infinity', '-Infinity'), (3, '-Infinity', 'Infinity'),
     (4, 0.1, 0.1), (5, NULL, NULL), (6, '-0', 0), (7, 1e-300, 1e-30), (8, 5e-324, 3.4e38)";

fn floats(s: &mut Session) {
    run(s, "CREATE TABLE hf (id int, d float8, r real)");
    for t in ["hf", "ff"] {
        run(s, &format!("INSERT INTO {t} VALUES {FLOATS}"));
    }
    for c in ["d", "r"] {
        for op in ["=", "<>", "<", "<=", ">", ">="] {
            for v in ["0", "0.1", "1e30", "-5", "'NaN'", "'Infinity'", "1e-300"] {
                let ty = if c == "d" { "float8" } else { "real" };
                if c == "r" && v == "1e-300" {
                    continue;
                }
                let q = format!("SELECT id FROM $ WHERE {c} {op} {v}::{ty} ORDER BY {c}, id");
                let (h, f) = (q.replace('$', "hf"), q.replace('$', "ff"));
                assert_eq!(rows(s, &f), rows(s, &h), "{f}");
            }
        }
    }
    let q = "SELECT * FROM $ ORDER BY id";
    assert_eq!(
        rows(s, &q.replace('$', "ff")),
        rows(s, &q.replace('$', "hf"))
    );
}

#[test]
fn types() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP TABLE IF EXISTS default.types",
            "CREATE TABLE default.types (id integer, i8 tinyint, big bigint, dc decimal(20, 4),
                r real, d double, s varchar, c char(5), b boolean, day date, t time(9),
                ts timestamp(9), tz timestamp(9) with time zone, bin varbinary, u uuid,
                j json, a array(integer), m map(varchar, bigint))",
            "INSERT INTO default.types VALUES (1, -128, 9223372036854775807, DECIMAL '1.5', REAL '0.1',
                1e300, U&'\\+01F980 \"quoted\" \\005c', 'ab', true, DATE '0001-01-01',
                TIME '23:59:58.123456789', TIMESTAMP '2026-01-01 00:00:00.123456789',
                TIMESTAMP '2026-01-01 01:00:00.123456789 Europe/Budapest', X'00ff',
                UUID '12151fd2-7586-11e9-8f9e-2a86e4085a59', JSON '{\"k\": 1}', ARRAY[1, NULL],
                MAP(ARRAY['x'], ARRAY[9007199254740993]))",
        ],
    );
    let mut s = session(&at, "memory");
    run(
        &mut s,
        "SET timezone = 'UTC';
         IMPORT FOREIGN SCHEMA default LIMIT TO (types) FROM SERVER there INTO public",
    );
    assert_eq!(
        one(&mut s, "SELECT * FROM types"),
        "1|-128|9223372036854775807|1.5000|0.1|1e+300|\u{1f980} \"quoted\" \\|ab|t|0001-01-01|\
         23:59:58.123457|2026-01-01 00:00:00.123457|2026-01-01 00:00:00.123457+00|\\x00ff|\
         12151fd2-7586-11e9-8f9e-2a86e4085a59|{\"k\": 1}|[1, null]|{\"x\": 9007199254740993}"
    );
    for (cond, n) in [
        ("big = 9223372036854775807", 1),
        ("dc = 1.5", 1),
        ("dc < 1.50001", 1),
        ("c = 'ab'", 1),
        ("c = 'ab   '", 0),
        ("c > 'ab'", 0),
        ("c LIKE 'a_'", 1),
        ("s LIKE '_ \"%'", 1),
        // Read to the microsecond, compared so.
        ("ts = '2026-01-01 00:00:00.123457'", 1),
        ("ts < '2026-01-01 00:00:00.123457'", 0),
        ("tz = '2026-01-01 00:00:00.123457+00'", 1),
        ("t >= '23:59:58.123457'", 1),
        ("tz > '0001-01-01 00:00:00 BC'", 1),
        ("r = 0.1::real", 1),
        ("day <= '0001-01-01'", 1),
    ] {
        let sql = format!("SELECT count(*) FROM types WHERE {cond}");
        assert_eq!(one(&mut s, &sql), n.to_string(), "{cond}");
    }
    assert_eq!(
        one(
            &mut s,
            "SELECT max(i8), min(s), sum(big), sum(dc), count(d), count(*) FROM types WHERE id = 2"
        ),
        "NULL|NULL|NULL|NULL|0|0"
    );
    assert_eq!(
        one(&mut s, "SELECT max(tz), min(c) FROM types"),
        "2026-01-01 00:00:00.123457+00|ab"
    );
    let plan = one(
        &mut s,
        "EXPLAIN SELECT count(*), sum(dc) FROM types WHERE tz > '2026-01-01'",
    );
    assert!(plan.contains("Aggregate Sent"), "{plan}");
    there(&at, &["DROP TABLE default.types"]);
}

/// Random rows and questions: the foreign table's answers are the local
/// one's, whatever part of them the server worked out.
#[test]
fn answers_are_as_here() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP TABLE IF EXISTS default.f",
            "CREATE TABLE default.f (id integer, a integer, big bigint, n decimal(12, 3), r real,
                d double, t varchar, l varchar(9), day date, at timestamp(9),
                z timestamp(6) with time zone, tm time(6), b boolean)",
            "DROP TABLE IF EXISTS default.ff",
            "CREATE TABLE default.ff (id integer, d double, r real)",
        ],
    );
    let mut s = session(&at, "memory");
    run(
        &mut s,
        &format!(
            "SET timezone = 'Europe/Budapest';
             CREATE TABLE h ({});
             CREATE FOREIGN TABLE f ({}) SERVER there OPTIONS (table 'default.f');
             CREATE FOREIGN TABLE ff (id int, d float8, r real) SERVER there OPTIONS (table 'default.ff')",
            Same::columns(&[]),
            Same::columns(&[])
        ),
    );
    floats(&mut s);
    // (Another number, other rows and questions.)
    let seed = std::env::var("NUCLEUS_SEED").map_or(7, |s| s.parse().expect("a number"));
    let mut same = Same::new(seed, &[]);
    for t in ["h", "f"] {
        run(&mut s, &same.insert(t));
    }
    same.compare(250, "Trino", &mut |sql| rows(&mut s, sql));
    there(&at, &["DROP TABLE default.f", "DROP TABLE default.ff"]);
}

#[test]
fn writes() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP TABLE IF EXISTS default.w",
            "CREATE TABLE default.w (id integer, i8 tinyint, dc decimal(5, 2), s varchar(100),
                bin varbinary, u uuid, tz timestamp(6) with time zone)",
        ],
    );
    let mut s = session(&at, "memory");
    run(
        &mut s,
        "SET timezone = 'UTC'; CREATE TABLE here (n int);
         CREATE FOREIGN TABLE w (id int, i8 int, dc numeric, s text, bin bytea, u uuid,
             tz timestamptz) SERVER there OPTIONS (table 'default.w')",
    );
    run(
        &mut s,
        "INSERT INTO w VALUES (1, -128, 1.235, 'it''s \\', '\\x00ff',
            '12151fd2-7586-11e9-8f9e-2a86e4085a59', '2026-01-02 03:04:05.000001+02'),
            (2, NULL, NULL, NULL, NULL, NULL, NULL)",
    );
    assert_eq!(
        one(&mut s, "SELECT * FROM w ORDER BY id"),
        "1|-128|1.24|it's \\|\\x00ff|12151fd2-7586-11e9-8f9e-2a86e4085a59|\
         2026-01-02 01:04:05.000001+00|2|NULL|NULL|NULL|NULL|NULL|NULL"
    );
    for (sql, code) in [
        ("INSERT INTO w (id, i8) VALUES (3, 128)", "22003"),
        ("INSERT INTO w (id, dc) VALUES (3, 1000)", "22003"),
        (
            "INSERT INTO w (id, s) VALUES (3, repeat('x', 101))",
            "22P02",
        ),
        // (Tables in memory: rows are added alone.)
        ("DELETE FROM w WHERE id = 1", "0A000"),
    ] {
        assert_eq!(fails(&mut s, sql).code, code, "{sql}");
    }
    run(&mut s, "BEGIN; INSERT INTO here VALUES (1)");
    assert_eq!(fails(&mut s, "INSERT INTO w (id) VALUES (5)").code, "25001");
    run(&mut s, "ROLLBACK");
    run(
        &mut s,
        "INSERT INTO w (id, s) SELECT i, repeat('p', 90) FROM generate_series(10, 20009) i",
    );
    assert_eq!(
        one(&mut s, "SELECT count(*), max(id) FROM w"),
        "20002|20009"
    );
    // (Many pages; and a read left early.)
    assert_eq!(
        one(&mut s, "SELECT count(s) FROM w WHERE s ILIKE 'P%'"),
        "20000"
    );
    assert_eq!(
        rows(&mut s, "SELECT s FROM w WHERE s ILIKE 'P%' LIMIT 1").len(),
        1
    );
    assert!(one(&mut s, "SELECT release FROM nc_try_server('there')").starts_with("Trino "));
    assert_eq!(
        fails(
            &mut s,
            "CREATE FOREIGN TABLE none SERVER there OPTIONS (table 'default.none')"
        )
        .code,
        "42P01"
    );
    there(&at, &["DROP TABLE default.w"]);
}
