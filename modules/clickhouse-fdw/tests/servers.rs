// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `clickhouse` connector against a real server, where `NUCLEUS_CLICKHOUSE` names it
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
    let Ok(s) = std::env::var("NUCLEUS_CLICKHOUSE") else {
        eprintln!("NUCLEUS_CLICKHOUSE names no server: the tests against a real one are skipped");
        return None;
    };
    let (h, p) = s.rsplit_once(':').expect("host:port");
    Some((h.to_string(), p.parse().expect("a port")))
}

fn password() -> Option<String> {
    std::env::var("NUCLEUS_CLICKHOUSE_PASSWORD").ok()
}

fn encryption() -> nucleus_clickhouse_fdw::Encryption {
    nucleus_clickhouse_fdw::Encryption {
        verified: Some(Arc::new(|c: &nucleus_client::Check| {
            use nucleus_client::Check;
            use nucleus_tls_client::ClientTls;
            Ok(Arc::new(match c {
                Check::Public => ClientTls::new(),
                Check::Authority(pem) => ClientTls::with_ca_pem(pem.as_bytes())?,
                Check::Pinned(sha256) => ClientTls::pinned(*sha256),
            }) as Arc<dyn nucleus_client::Tls>)
        })),
        unverified: Some(Arc::new(
            nucleus_tls_client::ClientTls::without_verification(),
        )),
    }
}

/// A session of a new database, with the server `there`.
fn session(server: &(String, u16), db: &str) -> Session {
    set_keyring(Some(Arc::new(StaticKey([3; 32]))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_clickhouse_fdw::connector(encryption())))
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
            "CREATE SERVER there FOREIGN DATA WRAPPER clickhouse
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
    use nucleus_clickhouse_fdw::client::Client;
    use nucleus_sql_fdw::link::{Encrypt, Link, Target};
    let t = std::time::Duration::from_secs(60);
    let mut c = Client::connect(Target {
        host: server.0.clone(),
        port: server.1,
        database: Some("default".into()),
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
            "DROP DATABASE IF EXISTS n_types",
            "CREATE DATABASE n_types",
            "CREATE TABLE n_types.t (id Int32, i8 Int8, u8 UInt8, u16 UInt16, u32 UInt32, u64 UInt64,
                i128 Int128, f32 Float32, f64 Float64, dc Decimal(20, 4), s String,
                lc LowCardinality(Nullable(String)), f FixedString(4), b Bool, d Date, d32 Date32,
                dt DateTime('Asia/Tokyo'), d9 DateTime64(9), u UUID, e Enum8('zeta' = 1, 'alfa' = 2),
                a Array(Nullable(Int32)), m Map(String, Int32), n Nullable(Int64), ip IPv4)
                ENGINE = MergeTree ORDER BY id",
            "INSERT INTO n_types.t VALUES (1, -128, 255, 65535, 4294967295, 18446744073709551615,
                -17014118346046923173168730371588410572, 0.1, 1e300, 1.5, 'tab\\tline\\nend\\\\',
                'low', 'ab', true, '2149-06-06', '1900-01-01',
                toDateTime('2026-01-01 00:00:00', 'UTC'),
                toDateTime64('2026-01-01 00:00:00.123456789', 9, 'UTC'),
                '12151fd2-7586-11e9-8f9e-2a86e4085a59', 'zeta', [1, NULL], {'k': 1}, NULL, '10.0.0.1')",
        ],
    );
    let mut s = session(&at, "n_types");
    run(
        &mut s,
        "SET timezone = 'UTC'; IMPORT FOREIGN SCHEMA n_types FROM SERVER there INTO public",
    );
    assert_eq!(
        one(&mut s, "SELECT * FROM t"),
        "1|-128|255|65535|4294967295|18446744073709551615|\
         -17014118346046923173168730371588410572|0.1|1e+300|1.5000|tab\tline\nend\\|low|\
         \\x61620000|t|2149-06-06|1900-01-01|2026-01-01 00:00:00+00|2026-01-01 00:00:00.123456+00|\
         12151fd2-7586-11e9-8f9e-2a86e4085a59|zeta|[1,NULL]|{'k':1}|NULL|10.0.0.1"
    );
    for (cond, n) in [
        ("u64 = 18446744073709551615", 1),
        ("u64 < 18446744073709551615", 0),
        ("u64 > 1.5", 1),
        ("dc = 1.5", 1),
        ("dc < 1.50001", 1),
        ("i128 < 0", 1),
        // By its text, not by its number; and none of its values.
        ("e > 'beta'", 1),
        ("e = 'none'", 0),
        ("e <> 'none'", 1),
        ("ip = '10.0.0.1'", 1),
        ("ip = 'no address'", 0),
        ("lc LIKE 'l_w'", 1),
        // Read without its nanoseconds, compared without them.
        ("d9 = '2026-01-01 00:00:00.123456+00'", 1),
        ("d9 > '2026-01-01 00:00:00.123456+00'", 0),
        ("d9 <= '2026-01-01 00:00:00.123456+00'", 1),
        ("dt = '2026-01-01 00:00:00+00'", 1),
        ("d9 < '9000-01-01 00:00:00+00'", 1),
        ("d32 < '0001-01-01'", 0),
        ("d32 > '0001-01-01'", 1),
        ("n IS NULL", 1),
        ("a = '[1,NULL]'", 1),
    ] {
        let sql = format!("SELECT count(*) FROM t WHERE {cond}");
        assert_eq!(one(&mut s, &sql), n.to_string(), "{cond}");
    }
    // Of no rows, and past a type's end.
    assert_eq!(
        one(
            &mut s,
            "SELECT max(i8), min(s), sum(u8), sum(dc), count(n), count(*) FROM t WHERE id = 2"
        ),
        "NULL|NULL|NULL|NULL|0|0"
    );
    there(
        &at,
        &["INSERT INTO n_types.t (id, u64) VALUES (2, 18446744073709551615)"],
    );
    assert_eq!(
        one(&mut s, "SELECT sum(u64) FROM t"),
        "36893488147419103230"
    );
    let plan = one(
        &mut s,
        "EXPLAIN SELECT count(*), sum(dc) FROM t WHERE d9 > '2026-01-01'",
    );
    assert!(plan.contains("Aggregate Sent"), "{plan}");
    there(&at, &["DROP DATABASE n_types"]);
}

/// Random rows and questions: the foreign table's answers are the local
/// one's, whatever part of them the server worked out.
#[test]
fn answers_are_as_here() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP DATABASE IF EXISTS n_same",
            "CREATE DATABASE n_same",
            "CREATE TABLE n_same.f (id Int32, a Nullable(Int32), big Nullable(Int64),
                n Nullable(Decimal(12, 3)), r Nullable(Float32), d Nullable(Float64),
                t Nullable(String), l LowCardinality(Nullable(String)), day Nullable(Date),
                at Nullable(DateTime64(9, 'UTC')), z Nullable(DateTime64(6, 'Europe/Budapest')),
                b Nullable(Bool)) ENGINE = MergeTree ORDER BY (day, t) SETTINGS allow_nullable_key = 1",
            "CREATE TABLE n_same.ff (id Int32, d Nullable(Float64), r Nullable(Float32))
                ENGINE = MergeTree ORDER BY id",
        ],
    );
    let mut s = session(&at, "n_same");
    run(
        &mut s,
        &format!(
            "SET timezone = 'Europe/Budapest';
             CREATE TABLE h ({});
             CREATE FOREIGN TABLE f ({}) SERVER there OPTIONS (table_name 'f');
             CREATE FOREIGN TABLE ff (id int, d float8, r real) SERVER there OPTIONS (table_name 'ff')",
            Same::columns(&["tm"]),
            Same::columns(&["tm"])
        ),
    );
    floats(&mut s);
    // (Another number, other rows and questions.)
    let seed = std::env::var("NUCLEUS_SEED").map_or(7, |s| s.parse().expect("a number"));
    let mut same = Same::new(seed, &["tm"]);
    for t in ["h", "f"] {
        run(&mut s, &same.insert(t));
    }
    same.compare(800, "ClickHouse", &mut |sql| rows(&mut s, sql));
    there(&at, &["DROP DATABASE n_same"]);
}

/// What is written is what was said, or it is refused; and it is not
/// written where a `ROLLBACK` would be thought to undo it.
#[test]
fn written_as_said_or_not_at_all() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP DATABASE IF EXISTS n_write",
            "CREATE DATABASE n_write",
            "CREATE TABLE n_write.t (id Int32, u8 UInt8 DEFAULT 7, d Date, dc Decimal(5, 2),
                s Nullable(String), bin String, dt DateTime, c Int8, CONSTRAINT small CHECK c < 100)
                ENGINE = MergeTree ORDER BY id",
        ],
    );
    let mut s = session(&at, "n_write");
    run(
        &mut s,
        "SET timezone = 'UTC'; CREATE TABLE here (n int);
         CREATE FOREIGN TABLE t (id int, u8 int, d date, dc numeric, s text, bin bytea,
             dt timestamptz, c int) SERVER there OPTIONS (table_name 't')",
    );
    match s
        .execute(
            "INSERT INTO t VALUES (1, 255, '2026-01-02', 1.235, 'it''s \\ \u{e1}', '\\x00ff0a',
                '2026-01-02 03:04:05+02', 5),
                (2, 0, '1970-01-01', -999.99, NULL, '\\x', '1970-01-01 00:00:00+00', -1)",
        )
        .unwrap()
        .pop()
    {
        Some(Output::Command(c)) => assert!(c.ends_with(" 2"), "{c}"),
        o => panic!("{o:?}"),
    }
    run(
        &mut s,
        "INSERT INTO t (id, d, dt) VALUES (3, '2026-01-01', '2026-01-01')",
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM t ORDER BY id"),
        [
            [
                "1",
                "255",
                "2026-01-02",
                "1.24",
                "it's \\ \u{e1}",
                "\\x00ff0a",
                "2026-01-02 01:04:05+00",
                "5"
            ],
            [
                "2",
                "0",
                "1970-01-01",
                "-999.99",
                "NULL",
                "\\x",
                "1970-01-01 00:00:00+00",
                "-1"
            ],
            [
                "3",
                "7",
                "2026-01-01",
                "0.00",
                "NULL",
                "\\x",
                "2026-01-01 00:00:00+00",
                "0"
            ],
        ]
    );
    for (sql, code) in [
        ("INSERT INTO t (id, u8) VALUES (4, 256)", "22003"),
        ("INSERT INTO t (id, u8) VALUES (4, -1)", "22003"),
        ("INSERT INTO t (id, d) VALUES (4, '1969-12-31')", "22003"),
        ("INSERT INTO t (id, dt) VALUES (4, '2200-01-01')", "22003"),
        ("INSERT INTO t (id, dc) VALUES (4, 1000)", "22003"),
        ("INSERT INTO t (id, u8) VALUES (4, NULL)", "23502"),
        ("INSERT INTO t (id, c) VALUES (4, 100)", "23514"),
        ("UPDATE t SET c = 1", "0A000"),
        ("DELETE FROM t", "0A000"),
    ] {
        assert_eq!(fails(&mut s, sql).code, code, "{sql}");
    }
    run(&mut s, "BEGIN; INSERT INTO here VALUES (1)");
    let e = fails(&mut s, "INSERT INTO t (id) VALUES (5)");
    assert_eq!(e.code, "25001", "{e}");
    run(&mut s, "ROLLBACK");
    assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "3");
    run(
        &mut s,
        "INSERT INTO t (id, s) SELECT i, repeat('p', 100) FROM generate_series(10, 50009) i",
    );
    assert_eq!(
        one(&mut s, "SELECT count(*), max(id) FROM t"),
        "50003|50009"
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM t WHERE s ILIKE 'P%' ORDER BY id LIMIT 2"
        ),
        [["10"], ["11"]]
    );
    // (Two reads at once, each its own connection.)
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM t x, t y WHERE x.id = y.id + 1 AND x.s ILIKE 'P%' AND y.s ILIKE 'p%'"
        ),
        "49999"
    );
    run(&mut s, "ANALYZE t");
    there(&at, &["DROP DATABASE n_write"]);
}

/// An error that comes after the first rows is an error, not a short
/// table; and a login that is none.
#[test]
fn never_cut_short() {
    let Some(at) = server() else { return };
    there(
        &at,
        &[
            "DROP DATABASE IF EXISTS n_cut",
            "CREATE DATABASE n_cut",
            "CREATE VIEW n_cut.v AS SELECT number AS n, throwIf(number = 3000000, 'enough') AS x
                FROM numbers(4000000)",
        ],
    );
    let mut s = session(&at, "n_cut");
    run(
        &mut s,
        "CREATE FOREIGN TABLE v (n bigint, x int) SERVER there OPTIONS (table_name 'v')",
    );
    let e = fails(&mut s, "SELECT count(*) FROM v WHERE x::text ILIKE '%'");
    assert!(e.message.contains("enough"), "{e}");
    assert_eq!(
        one(&mut s, "SELECT n FROM v WHERE n::text ILIKE '7' LIMIT 1"),
        "7"
    );
    let e = fails(&mut s, "SELECT * FROM nc_try_server('nowhere')");
    assert_eq!(e.code, "42704", "{e}");
    assert!(one(&mut s, "SELECT release FROM nc_try_server('there')").starts_with("ClickHouse "));
    run(&mut s, "CREATE SECRET wrong VALUE 'not it'");
    run(
        &mut s,
        "ALTER USER MAPPING FOR public SERVER there OPTIONS (SET secret 'wrong')",
    );
    assert_eq!(fails(&mut s, "SELECT n FROM v LIMIT 1").code, "28P01");
    there(&at, &["DROP DATABASE n_cut"]);
}

/// Encrypted from the first byte, and for whom.
#[test]
fn encrypted_or_not() {
    let (Some(plain), Ok(tls)) = (server(), std::env::var("NUCLEUS_CLICKHOUSE_TLS")) else {
        return;
    };
    let pin = std::env::var("NUCLEUS_CLICKHOUSE_PIN").expect("its certificate's SHA-256");
    let port = tls.rsplit_once(':').expect("host:port").1;
    let mut s = session(&plain, "system");
    run(
        &mut s,
        "CREATE FOREIGN TABLE o (dummy int) SERVER there OPTIONS (table_name 'one')",
    );
    let read = "SELECT dummy FROM o";
    let tried = "SELECT tls, failed_at FROM nc_try_server('there')";
    let secured = "SELECT secured FROM nc_catalog.foreign_servers";
    assert_eq!(one(&mut s, read), "0");
    assert_eq!(one(&mut s, tried), "f|NULL");
    assert_eq!(one(&mut s, secured), "local");
    run(
        &mut s,
        &format!("ALTER SERVER there OPTIONS (SET port '{port}', ADD tls 'unverified')"),
    );
    assert_eq!(one(&mut s, read), "0");
    assert_eq!(one(&mut s, tried), "t|NULL");
    assert_eq!(one(&mut s, secured), "unverified");
    run(&mut s, "ALTER SERVER there OPTIONS (SET tls 'verify')");
    let e = fails(&mut s, read);
    assert!(e.message.contains("TLS"), "{e}");
    assert_eq!(one(&mut s, tried), "NULL|tls");
    run(
        &mut s,
        &format!("ALTER SERVER there OPTIONS (ADD tls_pin '{pin}')"),
    );
    assert_eq!(one(&mut s, read), "0");
    assert_eq!(one(&mut s, secured), "pinned");
    let other = pin.replace(['A', '1'], "0");
    run(
        &mut s,
        &format!("ALTER SERVER there OPTIONS (SET tls_pin '{other}')"),
    );
    assert!(fails(&mut s, read).message.contains("TLS"));
}
