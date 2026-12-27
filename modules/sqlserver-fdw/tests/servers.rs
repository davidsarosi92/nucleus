// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `sqlserver` connector against a real server, where
//! `NUCLEUS_SQLSERVER` names it (`127.0.0.1:1433`, `sa`'s password
//! `NUCLEUS_SQLSERVER_PASSWORD`; `scripts/foreign-test.sh sqlserver` starts
//! one).
//! What is asked of a foreign table is asked of a local one with the same
//! rows too: the answers are to be the same.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::secrets::{StaticKey, set_keyring};
use nucleus_sql::ext::{Error, Output, Registry, Session};
use nucleus_testkit::foreign::Same;

fn servers() -> Vec<(String, u16)> {
    let Ok(all) = std::env::var("NUCLEUS_SQLSERVER") else {
        eprintln!("NUCLEUS_SQLSERVER names no server: the tests against real ones are skipped");
        return Vec::new();
    };
    all.split(',')
        .map(|s| {
            let (h, p) = s.rsplit_once(':').expect("host:port");
            (h.to_string(), p.parse().expect("a port"))
        })
        .collect()
}

fn password() -> String {
    std::env::var("NUCLEUS_SQLSERVER_PASSWORD").unwrap_or_else(|_| "nucleus".into())
}

fn encryption() -> nucleus_sqlserver_fdw::Encryption {
    use nucleus_client::Check;
    use nucleus_tls_client::ClientTls;
    nucleus_sqlserver_fdw::Encryption {
        verified: Some(Arc::new(|c: &Check| {
            Ok(Arc::new(match c {
                Check::Public => ClientTls::new(),
                Check::Authority(pem) => ClientTls::with_ca_pem(pem.as_bytes())?,
                Check::Pinned(sha256) => ClientTls::pinned(*sha256),
            }) as Arc<dyn nucleus_client::Tls>)
        })),
        unverified: Some(Arc::new(ClientTls::without_verification())),
    }
}

/// A session of a new database, with the server `there`, in its database
/// `db`.
fn session(server: &(String, u16), db: &str) -> Session {
    set_keyring(Some(Arc::new(StaticKey([3; 32]))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_sqlserver_fdw::connector(encryption())))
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
    run(&mut s, &format!("CREATE SECRET pw VALUE '{}'", password()));
    run(
        &mut s,
        &format!(
            "CREATE SERVER there FOREIGN DATA WRAPPER sqlserver
             OPTIONS (host '{}', port '{}', dbname '{db}');
             CREATE USER MAPPING FOR public SERVER there OPTIONS (user 'sa', secret 'pw')",
            server.0, server.1
        ),
    );
    s
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| {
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
    use nucleus_sqlserver_fdw::client::Client;
    let t = std::time::Duration::from_secs(60);
    let mut c = Client::connect(&Target {
        host: server.0.clone(),
        port: server.1,
        database: None,
        user: "sa".into(),
        password: Some(password()),
        encrypt: Encrypt::IfOffered(encryption().unverified.unwrap()),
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

/// A database of its own there, gone at the end.
fn fresh(at: &(String, u16), db: &str, more: &str, statements: &[&str]) {
    let drop = format!(
        "IF DB_ID('{db}') IS NOT NULL BEGIN ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK \
         IMMEDIATE; DROP DATABASE {db} END"
    );
    let create = format!("CREATE DATABASE {db} {more}");
    let mut all = vec![drop.as_str(), create.as_str()];
    let used = format!("USE {db}");
    if !statements.is_empty() {
        all.push(&used);
        all.extend(statements);
    }
    there(at, &all);
}

/// Every type comes as itself.
#[test]
fn types() {
    for at in servers() {
        fresh(
            &at,
            "n_types",
            "",
            &[
                "CREATE TABLE t (id int PRIMARY KEY, b bit, ti tinyint, si smallint, i int,
                    l bigint, n decimal(38,3), m money, sm smallmoney, r real, f float, da date,
                    tm time(7), dt datetime, d2 datetime2(7), sd smalldatetime,
                    o datetimeoffset(7), c char(5), v varchar(50) NOT NULL, x varchar(max),
                    nc nchar(4), nv nvarchar(50), nx nvarchar(max), old ntext, bin varbinary(20),
                    bx varbinary(max), im image, u uniqueidentifier, xm xml)",
                "INSERT INTO t VALUES (1, 1, 255, -32768, -2147483648, -9223372036854775808,
                    -12345678901234567890123456789012345.125, -922337203685477.5808, 214748.3647,
                    16777217, 0.1, '0001-01-01', '23:59:59.999999', '1753-01-01T00:00:00.003',
                    '9999-12-31T23:59:59.999999', '2026-03-29T01:30:00',
                    '2026-03-29T03:30:00.25+02:00', 'ab', 'it''s \\ x  ', '', N'é', N'🦀 őű', N'',
                    N'árvíz', 0x00ff27, 0x, 0x01, '6F9619FF-8B86-D011-B42D-00C04FC964FF',
                    N'<a>é</a>')",
                "INSERT INTO t (id, v, x, nx, bx) VALUES (2, '', REPLICATE(CAST('x' AS varchar(max)),
                    100000), REPLICATE(CAST(N'ő' AS nvarchar(max)), 50000),
                    CAST(REPLICATE(CAST('y' AS varchar(max)), 70000) AS varbinary(max)))",
            ],
        );
        let mut s = session(&at, "n_types");
        run(
            &mut s,
            "IMPORT FOREIGN SCHEMA dbo FROM SERVER there INTO public; SET timezone = 'UTC'",
        );
        assert_eq!(
            one(
                &mut s,
                "SELECT b, ti, si, i, l, n, m, sm, r, f FROM t WHERE id = 1"
            ),
            "t|255|-32768|-2147483648|-9223372036854775808|\
             -12345678901234567890123456789012345.125|-922337203685477.5808|214748.3647|\
             1.6777216e+07|0.1"
        );
        assert_eq!(
            one(&mut s, "SELECT da, tm, dt, d2, sd, o FROM t WHERE id = 1"),
            "0001-01-01|23:59:59.999999|1753-01-01 00:00:00.003333|9999-12-31 23:59:59.999999|\
             2026-03-29 01:30:00|2026-03-29 01:30:00.25+00"
        );
        assert_eq!(
            one(
                &mut s,
                "SELECT c, v, x, nc, nv, nx, old, bin, bx, im, u, xm FROM t WHERE id = 1"
            ),
            "ab   |it's \\ x  ||é   |🦀 őű||árvíz|\\x00ff27|\\x|\\x01|\
             6f9619ff-8b86-d011-b42d-00c04fc964ff|<a>é</a>"
        );
        assert_eq!(
            one(
                &mut s,
                "SELECT length(x), length(nx), nx = repeat('ő', 50000), length(bx), b IS NULL,
                    u IS NULL, xm IS NULL, m IS NULL FROM t WHERE id = 2"
            ),
            "100000|50000|t|70000|t|t|t|t"
        );
        // A column of another type read as text, compared with what is no
        // value of it.
        run(
            &mut s,
            "CREATE FOREIGN TABLE odd (id int, u text, xm text) SERVER there
             OPTIONS (schema_name 'dbo', table_name 't')",
        );
        assert_eq!(
            one(&mut s, "SELECT count(*) FROM odd WHERE u = 'none'"),
            "0"
        );
        run(&mut s, "BEGIN");
        assert_eq!(
            one(&mut s, "SELECT count(*) FROM odd WHERE u = 'none'"),
            "0"
        );
        run(&mut s, "COMMIT");
        assert_eq!(one(&mut s, "SELECT id FROM odd WHERE xm = '<a>é</a>'"), "1");
        fresh(&at, "n_types", "", &[]);
    }
}

/// Random rows and questions: the foreign table's answers are the local
/// one's, whatever part of them the server worked out.
#[test]
fn answers_are_as_here() {
    for at in servers() {
        // (Another number, other rows and questions.)
        let seed = std::env::var("NUCLEUS_SEED").map_or(7, |s| s.parse().expect("a number"));
        let db = &format!("n_same_{seed}");
        for collation in ["Latin1_General_100_CI_AS_SC", "Hungarian_CI_AI"] {
            fresh(
                &at,
                db,
                &format!("COLLATE {collation}"),
                &[
                    "CREATE TABLE f (id int PRIMARY KEY, a int, big bigint, n decimal(12,3),
                    r real, d float, t nvarchar(100), l varchar(100) COLLATE Latin1_General_CI_AS,
                    day date, at datetime2(6), z datetimeoffset(6), tm time(6), b bit,
                    INDEX t (t), INDEX a (a))",
                ],
            );
            let mut s = session(&at, db);
            run(
                &mut s,
                &format!(
                    "SET timezone = 'Europe/Budapest';
                     CREATE TABLE h ({});
                     CREATE FOREIGN TABLE f ({}) SERVER there OPTIONS (table_name 'f')",
                    Same::columns(&[]),
                    Same::columns(&[])
                ),
            );
            let mut same = Same::new(seed, &[]);
            for t in ["h", "f"] {
                run(&mut s, &same.insert(t));
            }
            same.compare(400, collation, &mut |sql| rows(&mut s, sql));
            // What a comparison there pads with is part of the value here.
            for t in ["h", "f"] {
                run(
                    &mut s,
                    &format!(
                        "DELETE FROM {t}; INSERT INTO {t} (id, t) VALUES (1, 'a'), (2, 'a '),
                         (3, 'A'), (4, 'á'), (5, ''), (6, ' '), (7, NULL), (8, 'ß'), (9, 'ss'),
                         (10, 'a\0'), (11, 'a\u{1}'), (12, 'a\0b'), (13, '\0\u{1}\u{2}\0')"
                    ),
                );
            }
            for q in [
                "SELECT id FROM $ WHERE t = 'a'",
                "SELECT id FROM $ WHERE t IN ('', 'ss')",
                "SELECT id FROM $ WHERE t = 'a\0'",
                "SELECT id, length(t) FROM $ ORDER BY t, id",
                "SELECT id FROM $ WHERE t > 'a' ORDER BY id",
                "SELECT t, count(*) FROM $ GROUP BY t ORDER BY t NULLS FIRST",
                "SELECT count(DISTINCT t), min(t), max(t) FROM $",
                "SELECT id FROM $ ORDER BY t DESC NULLS LAST LIMIT 5",
            ] {
                let ask = |t: &str| q.replace('$', t);
                assert_eq!(rows(&mut s, &ask("f")), rows(&mut s, &ask("h")), "{q}");
            }
            fresh(&at, db, "", &[]);
        }
    }
}

/// What is written there, and with what transaction; with the rows' older
/// versions kept there, and without.
#[test]
fn writes_and_transactions() {
    for at in servers() {
        for versions in ["OFF", "ON"] {
            let set = format!("ALTER DATABASE n_write SET ALLOW_SNAPSHOT_ISOLATION {versions}");
            fresh(
                &at,
                "n_write",
                "",
                &[
                    &set,
                    "CREATE TABLE t (id int PRIMARY KEY, v nvarchar(20) DEFAULT 'alap',
                        n int CHECK (n < 100), bin varbinary(9), l varchar(20)
                        COLLATE Latin1_General_CI_AS)",
                    "CREATE TABLE big (id int PRIMARY KEY, pad varchar(200))",
                    "CREATE TABLE own (id int IDENTITY PRIMARY KEY, v int)",
                ],
            );
            let mut s = session(&at, "n_write");
            run(
                &mut s,
                "IMPORT FOREIGN SCHEMA dbo FROM SERVER there INTO public; CREATE TABLE here (n int)",
            );
            run(
                &mut s,
                "INSERT INTO t (id, v, n, bin) VALUES (0, 'it''s \\ ő', 1, '\\x00ff'),
                 (5, NULL, 2, NULL)",
            );
            assert_eq!(
                rows(&mut s, "SELECT id, v, n, bin FROM t ORDER BY id"),
                [
                    ["0", "it's \\ ő", "1", "\\x00ff"],
                    ["5", "NULL", "2", "NULL"]
                ]
            );
            run(&mut s, "INSERT INTO own (v) VALUES (7)");
            assert_eq!(one(&mut s, "SELECT * FROM own"), "1|7");
            // Its own writes are seen; undone with a savepoint, and with all.
            run(
                &mut s,
                "BEGIN; INSERT INTO t (id, n) VALUES (6, 3); INSERT INTO here VALUES (1)",
            );
            assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "3");
            run(&mut s, "SAVEPOINT a; UPDATE t SET n = 50 WHERE v = 'ALAP'");
            run(&mut s, "UPDATE t SET n = 50 WHERE id < 6");
            assert_eq!(
                fails(&mut s, "INSERT INTO t (id, n) VALUES (5, 1)").code,
                "23505"
            );
            run(&mut s, "ROLLBACK TO a");
            assert_eq!(one(&mut s, "SELECT sum(n) FROM t"), "6");
            run(&mut s, "ROLLBACK");
            assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "2");
            for (sql, n) in [
                ("UPDATE t SET n = 2 WHERE n >= 1", 2),
                ("UPDATE t SET n = 2", 2),
                ("DELETE FROM t WHERE v = 'nothing'", 0),
                ("DELETE FROM t WHERE id = 5", 1),
                // Computed there, from the row as it was (§M30).
                ("UPDATE t SET n = n + 40", 1),
                ("UPDATE t SET n = n * 2, id = n", 1),
                ("UPDATE t SET n = n - 82, id = 0", 1),
            ] {
                match s.execute(sql).unwrap().pop() {
                    Some(Output::Command(c)) => {
                        assert!(c.ends_with(&format!(" {n}")), "{sql}: {c}")
                    }
                    o => panic!("{sql}: {o:?}"),
                }
            }
            assert_eq!(one(&mut s, "SELECT id, n FROM t"), "0|2");
            for (sql, code) in [
                ("UPDATE t SET n = n + 2147483647", "22003"),
                ("DELETE FROM t RETURNING id", "0A000"),
                (
                    "IMPORT FOREIGN SCHEMA nowhere FROM SERVER there INTO public",
                    "3F000",
                ),
                ("INSERT INTO t (id, n) VALUES (7, 100)", "23514"),
                ("INSERT INTO t (id, v) VALUES (7, repeat('x', 21))", "22001"),
                ("INSERT INTO big VALUES (NULL, 'x')", "23502"),
                // A character its code page lacks.
                ("INSERT INTO t (id, l) VALUES (7, 'ő')", "22P05"),
                ("UPDATE t SET l = 'é🦀'", "22P05"),
            ] {
                assert_eq!(fails(&mut s, sql).code, code, "{sql}");
            }
            run(&mut s, "UPDATE t SET l = 'é €'");
            assert_eq!(one(&mut s, "SELECT l FROM t"), "é €");
            // Rows of many statements, read while others are; and a read left
            // early does not end the transaction.
            run(
                &mut s,
                "INSERT INTO big SELECT i, repeat('p', 200) FROM generate_series(1, 20000) i",
            );
            assert_eq!(
                one(&mut s, "SELECT count(*), max(id) FROM big"),
                "20000|20000"
            );
            run(&mut s, "BEGIN; INSERT INTO t (id, n) VALUES (9, 9)");
            assert_eq!(
                rows(
                    &mut s,
                    "SELECT id, (SELECT count(*) FROM t WHERE t.id <= big.id) FROM big
                     WHERE pad ILIKE 'P%' ORDER BY id LIMIT 3"
                ),
                [["1", "1"], ["2", "1"], ["3", "1"]]
            );
            assert_eq!(
                rows(&mut s, "SELECT pad FROM big WHERE pad ILIKE 'P%' LIMIT 1").len(),
                1
            );
            assert_eq!(one(&mut s, "SELECT count(*) FROM big WHERE id <= 9"), "9");
            run(&mut s, "COMMIT");
            assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "2");
            run(&mut s, "ANALYZE big");
            fresh(&at, "n_write", "", &[]);
        }
    }
}

/// How the link is secured, against a certificate nobody vouches for.
#[test]
fn encrypted_or_not() {
    for at in servers() {
        let mut s = session(&at, "master");
        run(
            &mut s,
            "CREATE FOREIGN TABLE u (name text) SERVER there
             OPTIONS (schema_name 'sys', table_name 'databases')",
        );
        let count = "SELECT count(*) > 0 FROM u";
        assert_eq!(one(&mut s, count), "t");
        run(&mut s, "ALTER SERVER there OPTIONS (ADD tls 'unverified')");
        assert_eq!(one(&mut s, count), "t");
        run(&mut s, "ALTER SERVER there OPTIONS (SET tls 'verify')");
        let e = fails(&mut s, count);
        assert!(e.message.contains("TLS"), "{e}");
        // The server's own certificate, by its SHA-256: then it takes TLS
        // from the first byte, where it can.
        if let Ok(pin) = std::env::var("NUCLEUS_SQLSERVER_PIN") {
            run(
                &mut s,
                &format!(
                    "ALTER SERVER there OPTIONS (ADD tls_pin '{pin}');
                     CREATE FOREIGN TABLE c (session_id int, encrypt_option text,
                        protocol_version bigint) SERVER there
                     OPTIONS (schema_name 'sys', table_name 'dm_exec_connections')"
                ),
            );
            assert_eq!(one(&mut s, count), "t");
            // (2022 on Linux has no TDS 8.0 yet: Microsoft's own client is
            // refused it there too.)
            let release = one(&mut s, "SELECT release FROM nc_try_server('there')");
            assert_eq!(
                one(
                    &mut s,
                    "SELECT count(*) > 0 FROM c
                     WHERE protocol_version = 134217728 AND encrypt_option = 'TRUE'"
                ),
                if release.as_str() < "SQL Server 17" {
                    "f"
                } else {
                    "t"
                },
                "{release}"
            );
            run(
                &mut s,
                &format!(
                    "ALTER SERVER there OPTIONS (SET tls_pin '{}')",
                    "ab".repeat(32)
                ),
            );
            let e = fails(&mut s, count);
            assert!(e.message.contains("TLS"), "{e}");
            run(&mut s, "ALTER SERVER there OPTIONS (DROP tls_pin)");
        }
        run(
            &mut s,
            "ALTER SERVER there OPTIONS (SET tls 'unverified'); CREATE SECRET wrong VALUE 'not it';
             ALTER USER MAPPING FOR public SERVER there OPTIONS (SET secret 'wrong')",
        );
        assert_eq!(fails(&mut s, count).code, "28P01");
    }
}
