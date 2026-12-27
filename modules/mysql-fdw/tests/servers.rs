// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `mysql` connector against real servers: MySQL and MariaDB, where
//! `NUCLEUS_MYSQL` names them (`127.0.0.1:3306,127.0.0.1:3307`, `root`'s
//! password `NUCLEUS_MYSQL_PASSWORD`; `scripts/foreign-test.sh` starts them).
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
    let Ok(all) = std::env::var("NUCLEUS_MYSQL") else {
        eprintln!("NUCLEUS_MYSQL names no server: the tests against real ones are skipped");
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
    std::env::var("NUCLEUS_MYSQL_PASSWORD").unwrap_or_else(|_| "nucleus".into())
}

fn encryption() -> nucleus_mysql_fdw::Encryption {
    use nucleus_client::Check;
    use nucleus_tls_client::ClientTls;
    nucleus_mysql_fdw::Encryption {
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
    r.add_connector(Arc::new(nucleus_mysql_fdw::connector(encryption())))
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
            "CREATE SERVER there FOREIGN DATA WRAPPER mysql
             OPTIONS (host '{}', port '{}', dbname '{db}');
             CREATE USER MAPPING FOR public SERVER there OPTIONS (user 'root', secret 'pw')",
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
    use nucleus_mysql_fdw::client::Client;
    use nucleus_sql_fdw::link::{Encrypt, Link, Target};
    let t = std::time::Duration::from_secs(60);
    let mut c = Client::connect(&Target {
        host: server.0.clone(),
        port: server.1,
        database: None,
        user: "root".into(),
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
    c.commit().unwrap();
}

/// Every type comes as itself.
#[test]
fn types() {
    for at in servers() {
        there(
            &at,
            &[
                "DROP DATABASE IF EXISTS n_types",
                "CREATE DATABASE n_types",
                "CREATE TABLE n_types.t (id INT PRIMARY KEY, b BOOL, bi BIT(1), bits BIT(12),
                    ti TINYINT, tu TINYINT UNSIGNED, si SMALLINT, su SMALLINT UNSIGNED,
                    mi MEDIUMINT, i INT, iu INT UNSIGNED, l BIGINT, lu BIGINT UNSIGNED,
                    n DECIMAL(20,3), f FLOAT, d DOUBLE, da DATE, tm TIME(6), dt DATETIME(6),
                    ts TIMESTAMP(6) NULL, y YEAR, c CHAR(5), v VARCHAR(50) NOT NULL,
                    x TEXT, latin VARCHAR(20) CHARACTER SET latin1, bin VARBINARY(20), bl BLOB,
                    j JSON, e ENUM('kis','nagy'), s SET('a','b')) DEFAULT CHARSET utf8mb4",
                "INSERT INTO n_types.t VALUES (1, 1, b'1', b'100000000010', -128, 255, -32768,
                    65535, -8388608, -2147483648, 4294967295, -9223372036854775808,
                    18446744073709551615, -12345678901234567.125, 16777217, 0.1, '1000-01-01',
                    '23:59:59.999999', '9999-12-31 23:59:59.999999', '2026-03-29 01:30:00.25',
                    2026, 'ab  ', 'it''s \\ 🦀  ', '', 'árvíz', X'00ff27', X'', '{\"a\": [1, 2.5]}',
                    'nagy', 'a,b')",
                "INSERT INTO n_types.t (id, v, f, d, ts) VALUES (2, '', 1e-30, 1.7976931348623157e308,
                    '2038-01-19 03:14:07')",
                "CREATE TABLE n_types.odd (id INT, b TINYINT, d DATE, h TIME)",
                "SET SESSION sql_mode = ''",
                "INSERT INTO n_types.odd VALUES (1, 2, '0000-00-00', '25:00:00')",
            ],
        );
        let mut s = session(&at, "n_types");
        run(
            &mut s,
            "IMPORT FOREIGN SCHEMA n_types FROM SERVER there INTO public",
        );
        assert_eq!(
            one(
                &mut s,
                "SELECT b, bi, bits, ti, tu, si, su, mi, i, iu, l, lu, n FROM t WHERE id = 1"
            ),
            "1|t|2050|-128|255|-32768|65535|-8388608|-2147483648|4294967295|\
             -9223372036854775808|18446744073709551615|-12345678901234567.125"
        );
        run(&mut s, "SET timezone = 'UTC'");
        assert_eq!(
            one(&mut s, "SELECT f, d, da, tm, dt, ts, y FROM t WHERE id = 1"),
            "1.6777216e+07|0.1|1000-01-01|23:59:59.999999|9999-12-31 23:59:59.999999|\
             2026-03-29 01:30:00.25+00|2026"
        );
        assert_eq!(
            one(
                &mut s,
                "SELECT c, v, x, latin, bin, bl, j::json ->> 'a', e, s FROM t WHERE id = 1"
            ),
            "ab|it's \\ 🦀  ||árvíz|\\x00ff27|\\x|[1, 2.5]|nagy|a,b"
        );
        assert_eq!(
            one(&mut s, "SELECT f, d, ts, x IS NULL FROM t WHERE id = 2"),
            "1e-30|1.7976931348623157e+308|2038-01-19 03:14:07+00|t"
        );
        // A date that is none is said, not made up.
        let e = fails(&mut s, "SELECT d FROM odd");
        assert!(
            e.hint.as_deref().is_some_and(|h| h.contains("as text")),
            "{e:?}"
        );
        run(
            &mut s,
            "CREATE FOREIGN TABLE odder (id int, b boolean, d text, h interval) SERVER there
             OPTIONS (table_name 'odd')",
        );
        assert_eq!(
            one(&mut s, "SELECT * FROM odder WHERE b"),
            "1|t|0000-00-00|25:00:00"
        );
        // The failed read took only the statement with it.
        run(&mut s, "BEGIN; SAVEPOINT a");
        fails(&mut s, "SELECT d FROM odd");
        run(&mut s, "ROLLBACK TO a");
        assert_eq!(one(&mut s, "SELECT id FROM odd"), "1");
        run(&mut s, "COMMIT");
        there(&at, &["DROP DATABASE n_types"]);
    }
}

/// Random rows and questions: the foreign table's answers are the local
/// one's, whatever part of them the server worked out.
#[test]
fn answers_are_as_here() {
    for at in servers() {
        there(
            &at,
            &[
                "DROP DATABASE IF EXISTS n_same",
                "CREATE DATABASE n_same",
                "CREATE TABLE n_same.f (id INT PRIMARY KEY, a INT, big BIGINT, n DECIMAL(12,3),
                    r FLOAT, d DOUBLE, t VARCHAR(100), l VARCHAR(100) CHARACTER SET latin1,
                    day DATE, at DATETIME(6), z TIMESTAMP(6) NULL, tm TIME(6), b BOOL,
                    KEY (t), KEY (a)) DEFAULT CHARSET utf8mb4",
            ],
        );
        let mut s = session(&at, "n_same");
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
        // (Another number, other rows and questions.)
        let seed = std::env::var("NUCLEUS_SEED").map_or(7, |s| s.parse().expect("a number"));
        let mut same = Same::new(seed, &[]);
        for t in ["h", "f"] {
            run(&mut s, &same.insert(t));
        }
        same.compare(1500, &format!("{at:?}"), &mut |sql| rows(&mut s, sql));
        there(&at, &["DROP DATABASE n_same"]);
    }
}

/// What `UPDATE` computes there (§M30): from the row as it was, though
/// MySQL sets one column after the other.
#[test]
fn computed_there() {
    for at in servers() {
        there(
            &at,
            &[
                "DROP DATABASE IF EXISTS n_sums",
                "CREATE DATABASE n_sums",
                "CREATE TABLE n_sums.t (id INT PRIMARY KEY, a INT, b INT, c INT, s SMALLINT,
                    big BIGINT, n DECIMAL(12,2))",
                "INSERT INTO n_sums.t VALUES (1, 1, 2, 3, 4, 9007199254740993, 10.50),
                    (2, 2147483647, 5, 6, 32767, 9223372036854775807, 9999999999.99)",
            ],
        );
        let mut s = session(&at, "n_sums");
        run(
            &mut s,
            "IMPORT FOREIGN SCHEMA n_sums FROM SERVER there INTO public",
        );
        // `b` reads `a`, set before it; a constant set is read by none.
        run(
            &mut s,
            "UPDATE t SET a = a + 1, b = a, c = 100, s = s * 2, big = big + 1, n = n * 1.1 WHERE id = 1",
        );
        assert_eq!(
            one(&mut s, "SELECT * FROM t WHERE id = 1"),
            "1|2|1|100|8|9007199254740994|11.55"
        );
        run(&mut s, "UPDATE t SET c = 7, b = c, a = b - 1 WHERE id = 1");
        assert_eq!(one(&mut s, "SELECT a, b, c FROM t WHERE id = 1"), "0|100|7");
        assert_eq!(fails(&mut s, "UPDATE t SET a = b, b = a").code, "0A000");
        for q in ["a = a + 1", "s = s + 1", "big = big + 1", "n = n + 0.01"] {
            let e = fails(&mut s, &format!("UPDATE t SET {q} WHERE id = 2"));
            assert_eq!(e.code, "22003", "{q}: {e}");
        }
        assert_eq!(
            one(&mut s, "SELECT * FROM t WHERE id = 2"),
            "2|2147483647|5|6|32767|9223372036854775807|9999999999.99"
        );
        assert_eq!(fails(&mut s, "DELETE FROM t RETURNING id").code, "0A000");
        assert_eq!(one(&mut s, "SELECT count(*) FROM t"), "2");
        assert_eq!(
            fails(
                &mut s,
                "IMPORT FOREIGN SCHEMA n_nowhere FROM SERVER there INTO public"
            )
            .code,
            "3F000"
        );
        there(&at, &["DROP DATABASE n_sums"]);
    }
}

/// What is written there, and with what transaction.
#[test]
fn writes_and_transactions() {
    for at in servers() {
        there(
            &at,
            &[
                "DROP DATABASE IF EXISTS n_write",
                "CREATE DATABASE n_write",
                "CREATE TABLE n_write.t (id INT PRIMARY KEY AUTO_INCREMENT, v VARCHAR(20) DEFAULT 'alap',
                    n INT, bin VARBINARY(9), CHECK (n < 100)) DEFAULT CHARSET utf8mb4",
                "CREATE TABLE n_write.big (id INT PRIMARY KEY, pad VARCHAR(200))",
            ],
        );
        let mut s = session(&at, "n_write");
        run(
            &mut s,
            "IMPORT FOREIGN SCHEMA n_write FROM SERVER there INTO public",
        );
        run(&mut s, "CREATE TABLE here (n int)");
        run(
            &mut s,
            "INSERT INTO t (id, v, n, bin) VALUES (0, 'it''s \\', 1, '\\x00ff'), (5, NULL, 2, NULL)",
        );
        assert_eq!(
            rows(&mut s, "SELECT * FROM t ORDER BY id"),
            [["0", "it's \\", "1", "\\x00ff"], ["5", "NULL", "2", "NULL"]]
        );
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
        // The rows found are counted, changed or not.
        for (sql, n) in [
            ("UPDATE t SET n = 2 WHERE n >= 1", 2),
            ("UPDATE t SET n = 2", 2),
            ("DELETE FROM t WHERE v = 'nothing'", 0),
            ("DELETE FROM t WHERE id = 5", 1),
        ] {
            match s.execute(sql).unwrap().pop() {
                Some(Output::Command(c)) => {
                    assert!(c.ends_with(&format!(" {n}")), "{sql}: {c}")
                }
                o => panic!("{sql}: {o:?}"),
            }
        }
        for (sql, code) in [
            ("INSERT INTO t (id, n) VALUES (7, 100)", "23514"),
            ("INSERT INTO t (id, v) VALUES (7, repeat('x', 21))", "22001"),
            ("INSERT INTO big VALUES (NULL, 'x')", "23502"),
        ] {
            assert_eq!(fails(&mut s, sql).code, code, "{sql}");
        }
        // Rows of many statements, read while others are: the one's are
        // set aside; and a read left early does not end the transaction.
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
                 WHERE pad ILIKE 'P%' LIMIT 3"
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
        there(&at, &["DROP DATABASE n_write"]);
    }
}

/// How the link is secured, against a certificate nobody vouches for.
#[test]
fn encrypted_or_not() {
    for at in servers() {
        let mut s = session(&at, "mysql");
        run(
            &mut s,
            "CREATE FOREIGN TABLE u (user text) SERVER there OPTIONS (table_name 'user')",
        );
        // Nothing said, to this machine; whoever answers; nobody known.
        let count = "SELECT count(*) > 0 FROM u";
        assert_eq!(one(&mut s, count), "t");
        run(&mut s, "ALTER SERVER there OPTIONS (ADD tls 'unverified')");
        assert_eq!(one(&mut s, count), "t");
        run(&mut s, "ALTER SERVER there OPTIONS (SET tls 'verify')");
        let e = fails(&mut s, count);
        assert!(e.message.contains("TLS"), "{e}");
        run(
            &mut s,
            &format!(
                "ALTER SERVER there OPTIONS (ADD tls_pin '{}')",
                "ab".repeat(32)
            ),
        );
        let e = fails(&mut s, count);
        assert!(e.message.contains("TLS"), "{e}");
        // The least the server's setting takes, whoever says less.
        run(
            &mut s,
            "ALTER SERVER there OPTIONS (DROP tls_pin, SET tls 'unverified');
             ALTER DATABASE nucleus SET foreign_tls = 'encrypted'",
        );
        assert_eq!(one(&mut s, count), "t");
        run(
            &mut s,
            "ALTER DATABASE nucleus SET foreign_tls = 'verified'",
        );
        let e = fails(&mut s, count);
        assert_eq!(e.code, "42501");
        assert!(e.message.contains("foreign_tls"), "{e}");
        run(&mut s, "ALTER DATABASE nucleus RESET foreign_tls");
        run(&mut s, "CREATE SECRET wrong VALUE 'not it'");
        run(
            &mut s,
            "ALTER USER MAPPING FOR public SERVER there OPTIONS (SET secret 'wrong')",
        );
        assert_eq!(fails(&mut s, count).code, "28P01");
    }
}

/// A deadlock there rolls one of the two back whole: what its transaction
/// does after, back at a savepoint, does not commit without what it did
/// before.
#[test]
fn a_transaction_the_server_ended() {
    for at in servers() {
        there(
            &at,
            &[
                "DROP DATABASE IF EXISTS n_dead",
                "CREATE DATABASE n_dead",
                "CREATE TABLE n_dead.t (id INT PRIMARY KEY, n INT)",
                "INSERT INTO n_dead.t VALUES (1, 0), (2, 0), (3, 0), (4, 0)",
            ],
        );
        let both = std::sync::Barrier::new(2);
        let one_of = |mine: i32, other: i32| {
            let mut s = session(&at, "n_dead");
            run(
                &mut s,
                "CREATE FOREIGN TABLE t (id int, n int) SERVER there OPTIONS (table_name 't')",
            );
            run(
                &mut s,
                &format!("BEGIN; UPDATE t SET n = {mine} WHERE id = {mine}; SAVEPOINT a"),
            );
            both.wait();
            let r = s.execute(&format!("UPDATE t SET n = {mine} WHERE id = {other}"));
            if let Err(e) = &r {
                assert_eq!(e.code, "40001", "{e}");
                let _ = s.execute("ROLLBACK TO a");
                let _ = s.execute(&format!("UPDATE t SET n = 9 WHERE id = {}", mine + 2));
            }
            let committed = match s.execute("COMMIT") {
                Ok(o) => matches!(o.last(), Some(Output::Command(c)) if c == "COMMIT"),
                Err(_) => false,
            };
            assert_eq!(committed, r.is_ok());
            committed
        };
        let won = std::thread::scope(|scope| {
            let a = scope.spawn(|| one_of(1, 2));
            let b = scope.spawn(|| one_of(2, 1));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(won.0 != won.1, "{won:?}");
        let n = if won.0 { "1" } else { "2" };
        let mut s = session(&at, "n_dead");
        run(
            &mut s,
            "IMPORT FOREIGN SCHEMA n_dead FROM SERVER there INTO public",
        );
        assert_eq!(
            rows(&mut s, "SELECT n FROM t ORDER BY id").concat(),
            [n, n, "0", "0"]
        );
        there(&at, &["DROP DATABASE n_dead"]);
    }
}
