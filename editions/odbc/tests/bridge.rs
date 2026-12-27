// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The bridge as a program, and nucleus's foreign tables through it.  With
//! real drivers where `NUCLEUS_ODBC` gives connection strings, one a line:
//! `postgres|user|password|DRIVER=…;SERVER=…;DATABASE=…`
//! (`scripts/foreign-test.sh odbc`); what needs none is tried always.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use nucleus_kv::{Database, Kv, Options};
use nucleus_odbc_fdw::client::Client;
use nucleus_odbc_fdw::wire::{self, Ask, Tell};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::secrets::{StaticKey, set_keyring};
use nucleus_sql::ext::{Error, Output, Registry, Session};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};
use nucleus_testkit::foreign::Same;

struct Bridge {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn bridge(name: &str, config: &str) -> Bridge {
    let dir = std::env::temp_dir().join(format!("nucleus-odbc-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bridge.conf");
    std::fs::write(&path, format!("listen = 127.0.0.1:0\n{config}")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus-odbc"))
        .arg(&path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = (line.split([',', ' ']).nth(2))
        .and_then(|a| a.rsplit_once(':')?.1.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    Bridge { child, port, dir }
}

struct Source {
    kind: String,
    user: String,
    password: String,
    connection: String,
}

fn sources() -> Vec<Source> {
    let Ok(all) = std::env::var("NUCLEUS_ODBC") else {
        eprintln!("NUCLEUS_ODBC names no source: the tests with real drivers are skipped");
        return Vec::new();
    };
    (all.lines().filter(|l| !l.trim().is_empty()))
        .map(|l| {
            let mut p = l.trim().splitn(4, '|').map(str::to_string);
            let mut next = || p.next().expect("kind|user|password|connection");
            Source {
                kind: next(),
                user: next(),
                password: next(),
                connection: next(),
            }
        })
        .collect()
}

fn target(port: u16, source: &str, user: &str, password: &str) -> Target {
    let t = Duration::from_secs(30);
    Target {
        host: "127.0.0.1".into(),
        port,
        database: Some(source.into()),
        user: user.into(),
        password: Some(password.into()),
        encrypt: Encrypt::No,
        known: true,
        addresses: Vec::new(),
        connect_timeout: t,
        read_timeout: t,
        progress: Default::default(),
    }
}

/// Statements said to the source itself.
fn there(b: &Bridge, s: &Source, statements: &[&str]) {
    let mut c = Client::connect(&target(b.port, "it", &s.user, &s.password)).unwrap();
    for sql in statements {
        c.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c.commit().unwrap();
}

fn session(b: &Bridge, user: &str, password: &str) -> Session {
    set_keyring(Some(Arc::new(StaticKey([3; 32]))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_odbc_fdw::connector(Default::default())))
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
    run(&mut s, &format!("CREATE SECRET pw VALUE '{password}'"));
    run(
        &mut s,
        &format!(
            "CREATE SERVER there FOREIGN DATA WRAPPER odbc
             OPTIONS (host '127.0.0.1', port '{}', dbname 'it');
             CREATE USER MAPPING FOR public SERVER there OPTIONS (user '{user}', secret 'pw')",
            b.port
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

fn each(name: &str, f: impl Fn(&Bridge, &Source)) {
    for (i, s) in sources().iter().enumerate() {
        let b = bridge(
            &format!("{name}{i}"),
            &format!("[it]\nconnection = {}", s.connection),
        );
        f(&b, s);
    }
}

/// Every type comes as itself, and goes as itself.
#[test]
fn types() {
    each("types", |b, s| {
        let bytes = if s.kind == "postgres" {
            "bytea"
        } else {
            "blob"
        };
        there(
            b,
            s,
            &[
                "DROP TABLE IF EXISTS n_types",
                &format!(
                    "CREATE TABLE n_types (id int PRIMARY KEY, si smallint, l bigint,
                     n numeric(20,3), r real, d double precision, da date, tm time,
                     ts timestamp, c char(5), v varchar(200) NOT NULL, x text, bin {bytes})"
                ),
            ],
        );
        let mut q = session(b, &s.user, &s.password);
        run(
            &mut q,
            "CREATE FOREIGN TABLE t (id int, si smallint, l bigint, n numeric, r real, d float8,
             da date, tm time, ts timestamp, c text, v text, x text, bin bytea)
             SERVER there OPTIONS (table_name 'n_types')",
        );
        run(
            &mut q,
            "INSERT INTO t VALUES (1, -32768, -9223372036854775808, -12345678901234567.125,
             16777217, 0.1, '1000-01-01', '23:59:59', '9999-12-31 23:59:59.999999', 'ab',
             'it''s \\ ? {fn} 🦀 ő  ', '', '\\x00ff27');
             INSERT INTO t (id, v, x, bin) VALUES (2, 'x', repeat('ő', 30000),
             ('\\x' || repeat('79', 50000))::bytea)",
        );
        assert_eq!(
            one(
                &mut q,
                "SELECT si, l, n, r, d, da, tm, ts, trim(c), v, x, bin FROM t WHERE id = 1"
            ),
            format!(
                "-32768|-9223372036854775808|{}|ab|it's \\ ? {{fn}} 🦀 ő  ||\\x00ff27",
                match s.kind.as_str() {
                    // (It has no decimals, and its driver no microseconds.)
                    "sqlite" => {
                        "-12345678901234600|1.6777216e+07|0.1|1000-01-01|23:59:59|\
                         9999-12-31 23:59:59.999"
                    }
                    _ => {
                        "-12345678901234567.125|1.6777216e+07|0.1|1000-01-01|23:59:59|\
                         9999-12-31 23:59:59.999999"
                    }
                }
            ),
            "{}",
            s.kind
        );
        assert_eq!(
            one(
                &mut q,
                "SELECT x = repeat('ő', 30000), length(bin), si IS NULL, n IS NULL, r IS NULL,
                 da IS NULL, ts IS NULL FROM t WHERE id = 2"
            ),
            "t|50000|t|t|t|t|t"
        );
        // Its own description of the table.
        let schema = if s.kind == "postgres" { "public" } else { "" };
        if !schema.is_empty() {
            run(
                &mut q,
                "CREATE SCHEMA i; IMPORT FOREIGN SCHEMA public LIMIT TO (n_types) FROM SERVER there
                 INTO i",
            );
            assert_eq!(
                one(
                    &mut q,
                    "SELECT type FROM nc_catalog.foreign_columns WHERE table_name = 'n_types'
                     ORDER BY position"
                )
                .to_lowercase(),
                "integer|smallint|bigint|numeric|real|double precision|date|time without time zone|\
                 timestamp without time zone|text|\
                 text|text|bytea"
            );
        }
        there(b, s, &["DROP TABLE n_types"]);
    });
}

/// Random rows and questions: the answers are a local table's.
#[test]
fn answers_are_as_here() {
    each("same", |b, s| {
        // (SQLite keeps its numerics as floating point, and has no dates.)
        if s.kind == "sqlite" {
            return;
        }
        let but = ["z", "tm"];
        there(
            b,
            s,
            &[
                "DROP TABLE IF EXISTS n_same",
                "CREATE TABLE n_same (id int PRIMARY KEY, a int, big bigint, n numeric(12,3),
                 r real, d double precision, t varchar(100), l varchar(100), day date,
                 at timestamp, b smallint)",
            ],
        );
        let mut q = session(b, &s.user, &s.password);
        run(
            &mut q,
            &format!(
                "SET timezone = 'Europe/Budapest';
                 CREATE TABLE h ({});
                 CREATE FOREIGN TABLE f ({}) SERVER there OPTIONS (table_name 'n_same')",
                Same::columns(&but),
                Same::columns(&but)
            ),
        );
        let seed = std::env::var("NUCLEUS_SEED").map_or(7, |s| s.parse().expect("a number"));
        let mut same = Same::new(seed, &but);
        for t in ["h", "f"] {
            run(&mut q, &same.insert(t));
        }
        same.compare(600, &s.kind, &mut |sql| rows(&mut q, sql));
        there(b, s, &["DROP TABLE n_same"]);
    });
}

/// What is written there, and with what transaction.
#[test]
fn writes_and_transactions() {
    each("write", |b, s| {
        there(
            b,
            s,
            &[
                "DROP TABLE IF EXISTS n_write",
                "CREATE TABLE n_write (id int PRIMARY KEY, v varchar(20) NOT NULL, n int
                 CHECK (n < 100))",
            ],
        );
        let mut q = session(b, &s.user, &s.password);
        run(
            &mut q,
            "CREATE FOREIGN TABLE t (id int, v text, n int) SERVER there
             OPTIONS (table_name 'n_write');
             INSERT INTO t VALUES (1, 'a', 1), (2, 'A', 2), (3, '?'';--', NULL)",
        );
        assert_eq!(one(&mut q, "SELECT id FROM t WHERE v = 'a'"), "1");
        assert_eq!(one(&mut q, "SELECT id FROM t WHERE v = '?'';--'"), "3");
        assert_eq!(
            rows(
                &mut q,
                "SELECT id, n FROM t ORDER BY n DESC NULLS LAST, id LIMIT 2"
            ),
            [["2", "2"], ["1", "1"]]
        );
        run(
            &mut q,
            "BEGIN; UPDATE t SET n = 50 WHERE id = 1; SAVEPOINT a",
        );
        run(&mut q, "DELETE FROM t WHERE id = 2");
        assert_eq!(one(&mut q, "SELECT count(*) FROM t"), "2");
        run(&mut q, "ROLLBACK TO a");
        assert_eq!(one(&mut q, "SELECT count(*), max(n) FROM t"), "3|50");
        run(&mut q, "ROLLBACK");
        assert_eq!(one(&mut q, "SELECT max(n) FROM t"), "2");
        run(&mut q, "BEGIN; UPDATE t SET n = 9 WHERE id = 3; COMMIT");
        assert_eq!(one(&mut q, "SELECT n FROM t WHERE id = 3"), "9");
        for (sql, code) in [
            ("INSERT INTO t VALUES (1, 'b', 1)", "23"),
            ("INSERT INTO t VALUES (4, NULL, 1)", "23"),
            ("INSERT INTO t VALUES (4, 'b', 100)", "23"),
        ] {
            let e = fails(&mut q, sql);
            assert!(e.code.starts_with(code) || s.kind == "sqlite", "{sql}: {e}");
        }
        assert_eq!(one(&mut q, "SELECT count(*) FROM t"), "3");
        // More rows than one message has; a read left early.
        run(
            &mut q,
            "BEGIN; INSERT INTO t SELECT i, 'row ' || i, i % 100 FROM generate_series(10, 3009) i;
             COMMIT",
        );
        assert_eq!(
            one(
                &mut q,
                "SELECT count(*), sum(id), count(DISTINCT v) FROM t WHERE v LIKE 'row%'"
            ),
            "3000|4528500|3000"
        );
        assert_eq!(
            rows(&mut q, "SELECT v FROM t WHERE v LIKE 'row%' LIMIT 3").len(),
            3
        );
        run(&mut q, "BEGIN");
        assert_eq!(
            one(
                &mut q,
                "SELECT count(*) FROM t x WHERE EXISTS (SELECT 1 FROM t y WHERE y.id = x.id)"
            ),
            "3003"
        );
        run(&mut q, "COMMIT");
        there(b, s, &["DROP TABLE n_write"]);
    });
}

/// Who may not, what is not there, and what a driver leaves behind.
#[test]
fn refusals() {
    each("refuse", |b, s| {
        let e = Client::connect(&target(b.port, "other", &s.user, &s.password))
            .err()
            .unwrap();
        assert_eq!(e.code, "3D000", "{e}");
        if s.kind == "postgres" {
            // (A password that would go on as options of the connection's.)
            let e = Client::connect(&target(b.port, "it", "nobody", "x};DATABASE=other;{"))
                .err()
                .unwrap();
            assert_eq!(e.code, "28P01", "{e}");
            assert!(e.message.contains("braces"), "{e}");
        }
        let mut q = session(b, &s.user, &s.password);
        assert_eq!(
            one(&mut q, "SELECT secured FROM nc_catalog.foreign_servers"),
            "bridged"
        );
        let tried = one(
            &mut q,
            "SELECT reached, release <> '', tls FROM nc_try_server('there')",
        );
        assert_eq!(tried, "t|t|f");
        run(
            &mut q,
            "CREATE FOREIGN TABLE none (id int) SERVER there OPTIONS (table_name 'n_none')",
        );
        let e = fails(&mut q, "SELECT * FROM none");
        assert!(e.message.starts_with("ODBC: "), "{e}");
        run(
            &mut q,
            "ALTER DATABASE nucleus SET foreign_tls = 'verified'",
        );
        assert_eq!(fails(&mut q, "SELECT * FROM none").code, "42501");
    });
}

/// With no driver at all: an error, said; the bridge goes on.
#[test]
fn a_driver_that_is_not_there() {
    let b = bridge(
        "none",
        "driver-manager = /nowhere/libodbc.so\n[it]\nconnection = DRIVER=none",
    );
    for _ in 0..3 {
        let e = Client::connect(&target(b.port, "it", "u", "p"))
            .err()
            .unwrap();
        assert!(e.message.contains("driver manager"), "{e}");
    }
    let e = Client::connect(&target(b.port, "at", "u", "p"))
        .err()
        .unwrap();
    assert_eq!(e.code, "3D000");
}

/// Strangers: what is no message, a login too long, an older version.
#[test]
fn whoever_connects() {
    let b = bridge("any", "[it]\nconnection = DRIVER=none");
    let say = |bytes: &[u8]| {
        let mut s = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let _ = s.write_all(bytes);
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        out
    };
    for none in [
        &b""[..],
        b"GET / HTTP/1.1\r\n\r\n",
        &[22, 3, 1, 0, 1, 1],
        &[255, 255, 255, 127, 1],
        &Ask::Commit.encode(),
        &Ask::Query("SELECT 1".into()).encode(),
    ] {
        assert_eq!(say(none), b"", "{none:?}");
    }
    let old = Ask::Login {
        version: 0,
        source: "it".into(),
        user: String::new(),
        password: String::new(),
        wait: 0,
    };
    let b = say(&old.encode());
    let t = Tell::decode(&wire::receive(&mut &b[..], wire::LONGEST).unwrap()).unwrap();
    assert!(matches!(t, Tell::Failed { state, .. } if state == "08P01"));
}

/// A driver that brings its process down, brings down that connection
/// alone.
#[cfg(unix)]
#[test]
fn a_driver_that_falls() {
    each("fall", |b, s| {
        let connect = || Client::connect(&target(b.port, "it", &s.user, &s.password)).unwrap();
        let ask = |c: &mut Client| {
            c.query("SELECT 1")?;
            c.row(&[nucleus_sql::ext::DataType::Integer])
        };
        let workers = || {
            let o = Command::new("pgrep")
                .args(["-P", &b.child.id().to_string()])
                .output()
                .unwrap();
            let all = String::from_utf8(o.stdout).unwrap();
            all.lines().map(str::to_string).collect::<Vec<_>>()
        };
        let mut first = connect();
        let its = workers();
        assert_eq!(its.len(), 1);
        let mut second = connect();
        assert_eq!(workers().len(), 2);
        assert!(ask(&mut first).is_ok());
        let killed = Command::new("kill").args(["-9", &its[0]]).status().unwrap();
        assert!(killed.success());
        let e = ask(&mut first).unwrap_err();
        assert_eq!(e.code, "08006", "{e}");
        assert!(ask(&mut second).is_ok());
        assert!(ask(&mut connect()).is_ok());
        // Who hangs up leaves no process behind.
        drop((first, second));
        for n in 0.. {
            if workers().is_empty() {
                break;
            }
            assert!(n < 100, "{:?}", workers());
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/// Who hangs up while the source works: its process ends at once, not when
/// the answer comes.
#[cfg(unix)]
#[test]
fn hung_up() {
    each("gone", |b, s| {
        let long = if s.kind == "postgres" {
            "SELECT 1 FROM pg_sleep(60)"
        } else {
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT max(x) FROM n"
        };
        let mut l = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
        l.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let login = Ask::Login {
            version: wire::VERSION,
            source: "it".into(),
            user: s.user.clone(),
            password: s.password.clone(),
            wait: 60_000,
        };
        wire::send(&mut l, &login.encode()).unwrap();
        let t = Tell::decode(&wire::receive(&mut l, wire::LONGEST).unwrap()).unwrap();
        assert!(!matches!(t, Tell::Failed { .. }), "{t:?}");
        wire::send(&mut l, &Ask::Query(long.into()).encode()).unwrap();
        let workers = || {
            let o = Command::new("pgrep")
                .args(["-P", &b.child.id().to_string()])
                .output()
                .unwrap();
            o.stdout.iter().filter(|b| **b == b'\n').count()
        };
        // (It is asked, and does not answer.)
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(workers(), 1);
        drop(l);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(workers(), 0, "{}", s.kind);
    });
}

/// With a certificate: encrypted from the first byte, and what is not is
/// taken from this machine alone.
#[test]
fn encrypted() {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("nucleus-odbc-cert-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cert.pem"), made.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), made.key_pair.serialize_pem()).unwrap();
    let b = bridge(
        "tls",
        &format!(
            "tls-cert = {0}/cert.pem\ntls-key = {0}/key.pem\n[it]\nconnection = DRIVER=none",
            dir.display()
        ),
    );
    let connect = |tls: nucleus_tls::ClientTls| {
        let mut to = target(b.port, "other", "u", "p");
        to.host = "localhost".into();
        to.addresses = vec![([127, 0, 0, 1], b.port).into()];
        to.encrypt = Encrypt::Must(Arc::new(tls));
        Client::connect(&to).err().unwrap()
    };
    // (Told by the bridge: the link is there.)
    let ca = nucleus_tls::ClientTls::with_ca_pem(made.cert.pem().as_bytes()).unwrap();
    assert_eq!(connect(ca).code, "3D000");
    let e = connect(nucleus_tls::ClientTls::new());
    assert!(e.message.contains("TLS"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}
