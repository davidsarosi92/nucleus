// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The client against a real PostgreSQL: a throwaway cluster made with
//! `initdb` in a temporary directory, started on a free port, stopped and
//! removed at the end.  Every start and wait is bounded.
//!
//! The binaries are looked for in `NUCLEUS_PG_BIN`, then where Homebrew
//! and Debian's packages put them; without any the test says so and
//! passes.  `NUCLEUS_PG_TEST=0` skips it; `NUCLEUS_PG_TEST=1` fails it
//! when no binaries are found.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_pg_fdw::client::{Client, Config, Error, Isolation, QueryResult, SslMode, TxStatus};
use nucleus_pg_fdw::convert::{self, RowConverter};
use nucleus_pg_fdw::quote::{quote_ident, quote_literal};
use nucleus_sql::ext::{DataType, Value};

// ------------------------------------------------------------- the fixture

fn find_binaries() -> Option<PathBuf> {
    let has = |d: &Path| {
        ["initdb", "postgres", "pg_ctl"]
            .iter()
            .all(|b| d.join(b).is_file())
    };
    if let Ok(d) = std::env::var("NUCLEUS_PG_BIN") {
        let d = PathBuf::from(d);
        return has(&d).then_some(d);
    }
    let mut candidates = Vec::new();
    for v in (13..=19).rev() {
        candidates.push(PathBuf::from(format!(
            "/opt/homebrew/opt/postgresql@{v}/bin"
        )));
        candidates.push(PathBuf::from(format!("/usr/local/opt/postgresql@{v}/bin")));
        candidates.push(PathBuf::from(format!("/usr/lib/postgresql/{v}/bin")));
        candidates.push(PathBuf::from(format!("/usr/pgsql-{v}/bin")));
    }
    candidates.push(PathBuf::from("/usr/local/pgsql/bin"));
    candidates.into_iter().find(|d| has(d))
}

/// Runs `cmd` to its end, or kills it after `limit`.
fn run(cmd: &mut Command, limit: Duration) -> Result<(), String> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{cmd:?}: {e}"))?;
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if status.success() {
                return Ok(());
            }
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            return Err(format!("{cmd:?}: {status}: {err}"));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{cmd:?}: still running after {limit:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A PostgreSQL cluster of the test's own.
struct Pg {
    bin: PathBuf,
    dir: PathBuf,
    port: u16,
    child: Option<Child>,
    /// The CA that signed the server's certificate (PEM).
    ca: String,
    ipv6: bool,
}

fn write_private(path: &Path, data: &[u8]) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // PostgreSQL refuses a key file others can read.
        o.mode(0o600);
    }
    o.open(path).unwrap().write_all(data).unwrap();
}

/// A CA and a server certificate it signed for `localhost` and
/// 127.0.0.1: (the CA's PEM, the server's PEM, its key's PEM).
fn certificates() -> (String, String, String) {
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(rcgen::DnType::CommonName, "nucleus pg-fdw test CA");
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let mut p =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    p.distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = p.signed_by(&key, &ca_cert, &ca_key).unwrap();
    (ca_cert.pem(), cert.pem(), key.serialize_pem())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Pg {
    fn start(bin: PathBuf) -> Pg {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nucleus-pg-fdw-{}-{}",
            std::process::id(),
            nanos % 1_000_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join("data");
        let mut pg = Pg {
            bin,
            dir: dir.clone(),
            port: free_port(),
            child: None,
            ca: String::new(),
            ipv6: std::net::TcpListener::bind("[::1]:0").is_ok(),
        };
        run(
            Command::new(pg.bin.join("initdb"))
                .args(["-D"])
                .arg(&data)
                .args([
                    "-U",
                    "postgres",
                    "-A",
                    "trust",
                    "-E",
                    "UTF8",
                    "--locale=C",
                    "--no-sync",
                ])
                .env("LC_ALL", "en_US.UTF-8"),
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("initdb: {e}"));
        let mut hba = String::new();
        let mut nets = vec!["127.0.0.1/32"];
        if pg.ipv6 {
            nets.push("::1/128");
        }
        for net in &nets {
            for (user, method) in [
                ("postgres", "trust"),
                ("u_trust", "trust"),
                ("u_password", "password"),
                ("u_md5", "md5"),
                ("all", "scram-sha-256"),
            ] {
                hba.push_str(&format!("host all {user} {net} {method}\n"));
            }
        }
        std::fs::write(data.join("pg_hba.conf"), hba).unwrap();
        let (ca, cert, key) = certificates();
        std::fs::write(data.join("server.crt"), cert).unwrap();
        write_private(&data.join("server.key"), key.as_bytes());
        pg.ca = ca;
        let listen = if pg.ipv6 {
            "127.0.0.1,::1"
        } else {
            "127.0.0.1"
        };
        let log = std::fs::File::create(dir.join("postgres.log")).unwrap();
        let child = Command::new(pg.bin.join("postgres"))
            .arg("-D")
            .arg(&data)
            .args(["-p", &pg.port.to_string()])
            .args(["-c", &format!("listen_addresses={listen}")])
            .args(["-c", "unix_socket_directories="])
            .args(["-c", "ssl=on"])
            .args(["-c", "shared_buffers=16MB", "-c", "max_connections=30"])
            .args(["-c", "fsync=off", "-c", "synchronous_commit=off"])
            // Logical replication, for a live copy (§M24.5 Y10).
            .args(["-c", "wal_level=logical", "-c", "max_replication_slots=4"])
            .args(["-c", "max_wal_senders=4"])
            .env("LC_ALL", "en_US.UTF-8")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        pg.child = Some(child);
        // Ready when it takes a connection; bounded.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = pg.child.as_mut().unwrap().try_wait().unwrap() {
                let log = std::fs::read_to_string(dir.join("postgres.log")).unwrap_or_default();
                panic!("postgres exited ({status}):\n{log}");
            }
            match Client::connect(&pg.config("postgres", None)) {
                Ok(_) => break,
                Err(e) if Instant::now() > deadline => {
                    let log = std::fs::read_to_string(dir.join("postgres.log")).unwrap_or_default();
                    panic!("postgres did not start: {e}\n{log}");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        pg
    }

    fn config(&self, user: &str, password: Option<&str>) -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: self.port,
            user: user.into(),
            password: password.map(str::to_string),
            database: "postgres".into(),
            sslmode: SslMode::Disable,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            ..Config::default()
        }
    }

    fn superuser(&self) -> Client {
        Client::connect(&self.config("postgres", None)).unwrap()
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        let data = self.dir.join("data");
        let _ = run(
            Command::new(self.bin.join("pg_ctl"))
                .arg("-D")
                .arg(&data)
                .args(["-m", "fast", "-t", "30", "-w", "stop"])
                .env("LC_ALL", "en_US.UTF-8"),
            Duration::from_secs(45),
        );
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    _ if Instant::now() > deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    _ => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        }
        // The cluster's own directory, made by this test.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------- tests

fn one(r: &QueryResult) -> Option<&str> {
    r.rows.first()?.first()?.as_deref()
}

fn scalar(c: &mut Client, sql: &str) -> Option<String> {
    let r = c.query(sql, &[]).unwrap();
    one(&r).map(str::to_string)
}

#[test]
fn against_postgresql() {
    if std::env::var("NUCLEUS_PG_TEST").as_deref() == Ok("0") {
        eprintln!("NUCLEUS_PG_TEST=0: the PostgreSQL tests are skipped");
        return;
    }
    let Some(bin) = find_binaries() else {
        assert_ne!(
            std::env::var("NUCLEUS_PG_TEST").as_deref(),
            Ok("1"),
            "NUCLEUS_PG_TEST=1 but no PostgreSQL binaries found (set NUCLEUS_PG_BIN)"
        );
        eprintln!(
            "no PostgreSQL binaries found (NUCLEUS_PG_BIN): the PostgreSQL tests are skipped"
        );
        return;
    };
    let pg = Pg::start(bin);
    setup(&pg);
    logins(&pg);
    pinned_session(&pg);
    simple_and_extended(&pg);
    batches(&pg);
    copy_out(&pg);
    errors(&pg);
    transactions_and_snapshots(&pg);
    cancel(&pg);
    timeouts(&pg);
    tls(&pg);
    ipv6(&pg);
    values(&pg);
    quoting(&pg);
    connector(&pg);
}

fn setup(pg: &Pg) {
    let mut c = pg.superuser();
    c.simple_query(
        "CREATE ROLE u_trust LOGIN;
         CREATE ROLE u_password LOGIN PASSWORD 'pw-clear';
         CREATE ROLE u_scram LOGIN PASSWORD 'pw-scram';
         SET password_encryption = 'md5';
         CREATE ROLE u_md5 LOGIN PASSWORD 'pw-md5';
         RESET password_encryption;
         CREATE TABLE public.items (id int PRIMARY KEY, name text, price numeric(10,2));
         INSERT INTO public.items SELECT g, 'item ' || g, g * 1.5 FROM generate_series(1, 50) g;
         CREATE TABLE public.snap (id int);
         INSERT INTO public.snap SELECT generate_series(1, 10);
         GRANT ALL ON ALL TABLES IN SCHEMA public TO PUBLIC;
         GRANT CREATE ON SCHEMA public TO PUBLIC;",
    )
    .unwrap();
}

fn logins(pg: &Pg) {
    for (user, password) in [
        ("u_trust", None),
        ("u_password", Some("pw-clear")),
        ("u_md5", Some("pw-md5")),
        ("u_scram", Some("pw-scram")),
    ] {
        let mut c =
            Client::connect(&pg.config(user, password)).unwrap_or_else(|e| panic!("{user}: {e}"));
        assert_eq!(scalar(&mut c, "SELECT current_user").as_deref(), Some(user));
    }
    for user in ["u_password", "u_md5", "u_scram"] {
        let e = Client::connect(&pg.config(user, Some("wrong"))).unwrap_err();
        assert_eq!(e.code(), Some("28P01"), "{user}: {e}");
        let e = Client::connect(&pg.config(user, None)).unwrap_err();
        assert!(matches!(e, Error::Auth(_)), "{user}: {e}");
    }
    // SCRAM-SHA-256 stored, logged in by `password` (cleartext) and `md5`
    // lines alike is the server's business; the md5 line with an MD5
    // verifier is MD5 itself — checked above.
}

fn pinned_session(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    for (setting, want) in [
        ("TimeZone", "UTC"),
        ("DateStyle", "ISO, MDY"),
        ("IntervalStyle", "postgres"),
        ("extra_float_digits", "3"),
        ("search_path", "pg_catalog"),
        ("client_encoding", "UTF8"),
        ("bytea_output", "hex"),
        ("standard_conforming_strings", "on"),
        ("application_name", "nucleus"),
    ] {
        let r = c.simple_query(&format!("SHOW {setting}")).unwrap();
        assert_eq!(one(&r[0]), Some(want), "{setting}");
    }
    assert!(c.server_version().is_some());
    // A setting of the caller's wins over the pin, and is kept.
    let mut config = pg.config("u_scram", Some("pw-scram"));
    config.settings = vec![
        ("TimeZone".into(), "Europe/Budapest".into()),
        ("statement_timeout".into(), "5s".into()),
    ];
    let mut c = Client::connect(&config).unwrap();
    assert_eq!(
        scalar(&mut c, "SELECT current_setting('TimeZone')").as_deref(),
        Some("Europe/Budapest")
    );
    assert_eq!(
        scalar(&mut c, "SELECT current_setting('statement_timeout')").as_deref(),
        Some("5s")
    );
}

fn simple_and_extended(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let r = c
        .simple_query("SELECT 1 AS a; SELECT 'x' AS b, NULL AS c; UPDATE public.items SET name = name WHERE id <= 3")
        .unwrap();
    assert_eq!(r.len(), 3);
    assert_eq!(r[0].columns[0].name, "a");
    assert_eq!(r[0].columns[0].type_oid, convert::oid::INT4);
    assert_eq!(r[1].rows, vec![vec![Some("x".to_string()), None]]);
    assert_eq!(r[2].tag, "UPDATE 3");
    assert_eq!(r[2].rows_affected(), Some(3));
    assert_eq!(
        c.execute("DELETE FROM public.items WHERE id > 1000")
            .unwrap(),
        0
    );
    assert!(c.simple_query("").unwrap().is_empty());

    let r = c
        .query(
            "SELECT $1::int + 1, $2::text IS NULL, $3",
            &[Some("41"), None, Some("ő'\\")],
        )
        .unwrap();
    assert_eq!(
        r.rows,
        vec![vec![
            Some("42".into()),
            Some("t".into()),
            Some("ő'\\".into())
        ]]
    );
    assert_eq!(r.tag, "SELECT 1");
    let r = c
        .query_typed(
            "SELECT $1 + 1",
            &[convert::oid::INT8],
            &[Some("9000000000")],
        )
        .unwrap();
    assert_eq!(one(&r), Some("9000000001"));
    let r = c
        .query(
            "SELECT id, name, price FROM public.items WHERE id <= $1 ORDER BY id",
            &[Some("2")],
        )
        .unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.columns[2].type_oid, convert::oid::NUMERIC);
    assert_eq!(r.columns[2].type_modifier, (10 << 16 | 2) + 4);
    assert_eq!(
        r.rows[1],
        vec![Some("2".into()), Some("item 2".into()), Some("3.00".into())]
    );

    let (params, cols) = c
        .describe("SELECT id, name FROM public.items WHERE id > $1")
        .unwrap();
    assert_eq!(params, vec![convert::oid::INT4]);
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.type_oid))
            .collect::<Vec<_>>(),
        vec![("id", convert::oid::INT4), ("name", convert::oid::TEXT)]
    );
    assert!(cols[0].table_oid != 0 && cols[0].column_number == 1);

    // What the protocol cannot carry is refused here, the connection kept.
    assert!(matches!(
        c.query("SELECT $1", &[Some("a\0b")]),
        Err(Error::Argument(_))
    ));
    assert!(matches!(
        c.simple_query("SELECT '\0'"),
        Err(Error::Argument(_))
    ));
    assert_eq!(
        scalar(&mut c, "SELECT 'still here'").as_deref(),
        Some("still here")
    );

    // A notice reaches the handler.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    c.set_notice_handler(move |n| s.lock().unwrap().push(n.message.clone()));
    c.simple_query("DO $$BEGIN RAISE NOTICE 'hello %', 42; END$$")
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec!["hello 42".to_string()]);
}

fn batches(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let mut stream = c
        .query_iter("SELECT g, g * 2 FROM generate_series(1, 1000) g", &[], 128)
        .unwrap();
    assert_eq!(stream.columns().len(), 2);
    let mut sizes = Vec::new();
    let mut last = 0;
    while let Some(batch) = stream.next_batch().unwrap() {
        sizes.push(batch.len());
        last = batch.last().unwrap()[0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap();
    }
    assert_eq!(sizes, [128, 128, 128, 128, 128, 128, 128, 104]);
    assert_eq!(last, 1000);
    assert_eq!(stream.tag(), Some("SELECT 104"), "the last batch's");
    assert_eq!(stream.rows_fetched(), 1000);
    drop(stream);
    assert_eq!(c.transaction_status(), TxStatus::Idle);

    // As an iterator, with parameters, and a batch boundary at the end.
    let rows: Vec<_> = c
        .query_iter(
            "SELECT g FROM generate_series(1, $1::int) g",
            &[Some("300")],
            100,
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 300);

    // Dropped half-way, the connection goes on — outside and inside a
    // transaction block.
    {
        let mut s = c
            .query_iter("SELECT g FROM generate_series(1, 100000) g", &[], 10)
            .unwrap();
        assert_eq!(s.next().unwrap().unwrap(), vec![Some("1".to_string())]);
    }
    assert_eq!(c.transaction_status(), TxStatus::Idle);
    assert_eq!(scalar(&mut c, "SELECT 7").as_deref(), Some("7"));
    c.begin(Isolation::RepeatableRead, true).unwrap();
    {
        let mut s = c
            .query_iter("SELECT id FROM public.items ORDER BY id", &[], 7)
            .unwrap();
        assert_eq!(s.next_batch().unwrap().unwrap().len(), 7);
        assert_eq!(s.next_batch().unwrap().unwrap().len(), 7);
    }
    assert_eq!(c.transaction_status(), TxStatus::InTransaction);
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM public.items").as_deref(),
        Some("50")
    );
    c.commit().unwrap();

    // An error during the fetch, after rows came.
    let mut s = c
        .query_iter("SELECT 10 / (5 - g) FROM generate_series(1, 10) g", &[], 2)
        .unwrap();
    assert_eq!(s.next_batch().unwrap().unwrap().len(), 2);
    let e = loop {
        match s.next_batch() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("no error"),
            Err(e) => break e,
        }
    };
    assert_eq!(e.code(), Some("22012"));
    drop(s);
    // An error at once.
    let e = c
        .query_iter("SELECT * FROM public.nope", &[], 10)
        .unwrap_err();
    assert_eq!(e.code(), Some("42P01"));
    assert_eq!(scalar(&mut c, "SELECT 8").as_deref(), Some("8"));
    // A statement without rows.
    let mut s = c
        .query_iter("UPDATE public.items SET name = name WHERE id = 1", &[], 10)
        .unwrap();
    assert!(s.columns().is_empty());
    assert!(s.next_batch().unwrap().is_none());
    assert_eq!(s.tag(), Some("UPDATE 1"));
}

fn copy_out(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let query = "SELECT * FROM (VALUES (1, 'plain', 1.5::numeric), \
                 (2, E'tab\\there\\nnew line \\\\ back', NULL), \
                 (3, '\\N', 0), (4, 'ünïcödé', -2)) v(a, b, c)";
    let mut rows = Vec::new();
    let n = c
        .copy_out_rows(&format!("COPY ({query}) TO STDOUT"), |r| {
            rows.push(r);
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(n, 4);
    let want = c.query(query, &[]).unwrap().rows;
    assert_eq!(rows, want);
    assert_eq!(rows[1][1].as_deref(), Some("tab\there\nnew line \\ back"));
    assert_eq!(rows[2][1].as_deref(), Some("\\N"));

    // Streamed: many rows, counted as they come.
    let mut count = 0u64;
    let mut bytes = 0usize;
    let n = c
        .copy_out(
            "COPY (SELECT g, md5(g::text) FROM generate_series(1, 100000) g) TO STDOUT",
            |d| {
                count += 1;
                bytes += d.len();
                Ok::<_, std::io::Error>(())
            },
        )
        .unwrap();
    assert_eq!(n, 100_000);
    assert!(count >= 1 && bytes > 3_000_000);

    // A callback that fails: the COPY is cancelled, its error returned,
    // the connection usable.
    let started = Instant::now();
    let mut seen = 0;
    let e = c
        .copy_out_rows(
            "COPY (SELECT g FROM generate_series(1, 50000000) g) TO STDOUT",
            |_| {
                seen += 1;
                if seen == 1000 { Err("enough") } else { Ok(()) }
            },
        )
        .unwrap_err();
    assert!(
        matches!(&e, Error::Callback(b) if b.to_string() == "enough"),
        "{e}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(scalar(&mut c, "SELECT 9").as_deref(), Some("9"));

    // Not a COPY, and a COPY that fails.
    assert!(matches!(
        c.copy_out("SELECT 1", |_| Ok::<_, Error>(())),
        Err(Error::Argument(_))
    ));
    let e = c
        .copy_out("COPY public.nope TO STDOUT", |_| Ok::<_, Error>(()))
        .unwrap_err();
    assert_eq!(e.code(), Some("42P01"));
    // COPY … FROM STDIN is refused without hanging.
    assert!(c.simple_query("COPY public.snap FROM STDIN").is_err());
    assert_eq!(scalar(&mut c, "SELECT 10").as_deref(), Some("10"));
}

fn errors(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let e = c.simple_query("SELECT 1/0").unwrap_err();
    let s = e.server().unwrap();
    assert_eq!((s.severity.as_str(), s.code.as_str()), ("ERROR", "22012"));
    assert_eq!(s.message, "division by zero");
    let e = c.query("SELECT * FROM public.nope", &[]).unwrap_err();
    let s = e.server().unwrap();
    assert_eq!(s.code, "42P01");
    assert_eq!(s.position, Some(15));
    let e = c
        .simple_query("INSERT INTO public.items VALUES (1, 'dup', 0)")
        .unwrap_err();
    let s = e.server().unwrap();
    assert_eq!(s.code, "23505");
    assert_eq!(s.table.as_deref(), Some("items"));
    assert_eq!(s.constraint.as_deref(), Some("items_pkey"));
    assert!(s.detail.as_deref().unwrap().contains("(id)=(1)"));
    let e = c.query("SELECT pg_catalog.no_such_fn(1)", &[]).unwrap_err();
    assert!(e.server().unwrap().hint.is_some(), "{e}");
    assert_eq!(c.transaction_status(), TxStatus::Idle);
    // In a transaction: failed, and COMMIT rolls back.
    c.begin(Isolation::ReadCommitted, false).unwrap();
    c.execute("INSERT INTO public.snap VALUES (-1)").unwrap();
    assert!(c.execute("SELECT 1/0").is_err());
    assert_eq!(c.transaction_status(), TxStatus::Failed);
    assert!(matches!(c.commit(), Err(Error::RolledBack)));
    assert_eq!(c.transaction_status(), TxStatus::Idle);
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM public.snap WHERE id = -1").as_deref(),
        Some("0")
    );
    // A FATAL one ends the session.
    let mut victim = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let pid = victim.cancel_token().unwrap().process_id();
    let mut admin = pg.superuser();
    admin
        .query(
            "SELECT pg_terminate_backend($1::int)",
            &[Some(&pid.to_string())],
        )
        .unwrap();
    let e = victim.simple_query("SELECT 1").unwrap_err();
    assert!(
        matches!(e, Error::Server(_) | Error::Closed | Error::Io(_)),
        "{e}"
    );
    assert!(victim.is_broken());
    assert!(matches!(
        victim.simple_query("SELECT 1"),
        Err(Error::Broken)
    ));
}

fn transactions_and_snapshots(pg: &Pg) {
    let config = pg.config("u_scram", Some("pw-scram"));
    let mut a = Client::connect(&config).unwrap();
    let mut b = Client::connect(&config).unwrap();
    let mut writer = Client::connect(&config).unwrap();
    let count = |c: &mut Client| scalar(c, "SELECT count(*) FROM public.snap").unwrap();

    assert!(matches!(a.export_snapshot(), Err(Error::Argument(_))));
    a.begin(Isolation::RepeatableRead, true).unwrap();
    assert_eq!(a.transaction_status(), TxStatus::InTransaction);
    let before = count(&mut a);
    let snapshot = a.export_snapshot().unwrap();
    writer
        .execute("INSERT INTO public.snap VALUES (100)")
        .unwrap();
    b.begin_with_snapshot(Isolation::RepeatableRead, &snapshot)
        .unwrap();
    assert_eq!(count(&mut b), before, "b sees a's snapshot");
    assert_eq!(
        count(&mut writer),
        (before.parse::<u64>().unwrap() + 1).to_string()
    );
    b.commit().unwrap();
    a.commit().unwrap();
    assert_ne!(count(&mut b), before);
    // A snapshot that does not exist.
    b.begin(Isolation::RepeatableRead, true).unwrap();
    assert!(b.set_snapshot("00000003-0000001B-1").is_err());
    b.rollback().unwrap();
    // SERIALIZABLE too.
    a.begin(Isolation::Serializable, true).unwrap();
    let s = a.export_snapshot().unwrap();
    b.begin_with_snapshot(Isolation::Serializable, &s).unwrap();
    b.rollback().unwrap();
    a.rollback().unwrap();

    // Savepoints.
    a.begin(Isolation::ReadCommitted, false).unwrap();
    a.execute("INSERT INTO public.snap VALUES (200)").unwrap();
    a.savepoint("sp 1").unwrap();
    a.execute("INSERT INTO public.snap VALUES (201)").unwrap();
    a.rollback_to_savepoint("sp 1").unwrap();
    a.savepoint("sp2").unwrap();
    assert!(a.execute("SELECT 1/0").is_err());
    assert_eq!(a.transaction_status(), TxStatus::Failed);
    a.rollback_to_savepoint("sp2").unwrap();
    a.release_savepoint("sp2").unwrap();
    a.commit().unwrap();
    assert_eq!(
        scalar(
            &mut a,
            "SELECT string_agg(id::text, ',' ORDER BY id) FROM public.snap WHERE id >= 200"
        )
        .as_deref(),
        Some("200")
    );
}

fn cancel(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        token.cancel()
    });
    let started = Instant::now();
    let e = c.simple_query("SELECT pg_sleep(20)").unwrap_err();
    t.join().unwrap().unwrap();
    assert_eq!(e.code(), Some("57014"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        scalar(&mut c, "SELECT 'after the cancel'").as_deref(),
        Some("after the cancel")
    );
}

fn timeouts(pg: &Pg) {
    let mut config = pg.config("u_scram", Some("pw-scram"));
    config.read_timeout = Duration::from_millis(500);
    let mut c = Client::connect(&config).unwrap();
    let started = Instant::now();
    let e = c
        .simple_query("SELECT pg_sleep(5), 'nucleus-timeout-probe'")
        .unwrap_err();
    assert!(matches!(e, Error::Timeout), "{e}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(c.is_broken());
    assert!(matches!(c.simple_query("SELECT 1"), Err(Error::Broken)));
    // The statement was cancelled on the server, not left running.
    let mut admin = pg.superuser();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let n = scalar(
            &mut admin,
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
             AND query LIKE '%nucleus-timeout-probe%' AND pid <> pg_backend_pid()",
        )
        .unwrap();
        if n == "0" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the timed-out statement still runs"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // set_read_timeout on a live connection.
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    c.set_read_timeout(Duration::from_millis(300)).unwrap();
    assert!(matches!(
        c.simple_query("SELECT pg_sleep(3)"),
        Err(Error::Timeout)
    ));
}

fn tls(pg: &Pg) {
    use nucleus_tls::ClientTls;
    let ssl = |c: &mut Client| {
        scalar(
            c,
            "SELECT ssl::text FROM pg_catalog.pg_stat_ssl WHERE pid = pg_catalog.pg_backend_pid()",
        )
        .unwrap()
    };
    // require: encrypted, not verified.
    let mut config = pg.config("u_scram", Some("pw-scram"));
    config.sslmode = SslMode::Require;
    config.tls = Some(Arc::new(ClientTls::without_verification()));
    let mut c = Client::connect(&config).unwrap();
    assert_eq!(ssl(&mut c), "true");
    // Cancel over TLS.
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        token.cancel()
    });
    assert_eq!(
        c.simple_query("SELECT pg_sleep(20)").unwrap_err().code(),
        Some("57014")
    );
    t.join().unwrap().unwrap();
    // COPY and batches over TLS.
    let n = c
        .copy_out("COPY (SELECT generate_series(1, 20000)) TO STDOUT", |_| {
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(n, 20_000);

    // verify-full: the CA's certificate, the name checked.
    let mut config = pg.config("u_md5", Some("pw-md5"));
    config.sslmode = SslMode::VerifyFull;
    config.tls = Some(Arc::new(ClientTls::with_ca_pem(pg.ca.as_bytes()).unwrap()));
    let mut c = Client::connect(&config).unwrap();
    assert_eq!(ssl(&mut c), "true");
    config.host = "localhost".into();
    if Client::connect(&config).is_ok() {
        // localhost resolves to an address PostgreSQL listens on.
    }
    // … refused by a client that trusts other roots.
    config.host = "127.0.0.1".into();
    config.tls = Some(Arc::new(ClientTls::new()));
    let e = Client::connect(&config).unwrap_err();
    assert!(matches!(e, Error::Tls(_)), "{e}");
    // require without a TLS implementation: refused before connecting.
    config.tls = None;
    assert!(matches!(Client::connect(&config), Err(Error::Tls(_))));
    // prefer without one: plain.
    config.sslmode = SslMode::Prefer;
    let mut c = Client::connect(&config).unwrap();
    assert_eq!(ssl(&mut c), "false");
    // prefer with one: TLS.
    config.tls = Some(Arc::new(ClientTls::without_verification()));
    let mut c = Client::connect(&config).unwrap();
    assert_eq!(ssl(&mut c), "true");
}

fn ipv6(pg: &Pg) {
    if !pg.ipv6 {
        eprintln!("no ::1 here: IPv6 not tested");
        return;
    }
    for host in ["::1", "[::1]"] {
        let mut config = pg.config("u_scram", Some("pw-scram"));
        config.host = host.into();
        let mut c = Client::connect(&config).unwrap_or_else(|e| panic!("{host}: {e}"));
        assert_eq!(
            scalar(&mut c, "SELECT family(inet_client_addr())::text").as_deref(),
            Some("6")
        );
    }
}

fn values(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let r = c
        .query(
            "SELECT true, 32767::int2, 2147483647::int4, '-9223372036854775808'::int8, \
             0.1::float4, 0.1::float8, 'NaN'::float8, 123456789.000123::numeric, \
             'tëxt'::text, 'v'::varchar(5), 'c'::char(3), 'pg_class'::name, \
             '\\x00ff'::bytea, '2024-02-29'::date, '13:14:15.5'::time, \
             '2024-02-29 13:14:15.123456'::timestamp, \
             '2024-02-29 13:14:15.5+01'::timestamptz, \
             '1 year 2 months 3 days 04:05:06.7'::interval, '-1 day 2 hours'::interval, \
             'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, '{\"a\": [1, 2]}'::json, \
             '{\"b\": null}'::jsonb, ARRAY[1, NULL, 3]::int4[], \
             ARRAY['a b', 'c\"d', NULL, 'NULL']::text[], \
             ARRAY['2024-01-01'::date], ARRAY[1.5, 2.25]::numeric[], \
             1259::oid, '192.168.0.1/24'::inet, '13:00+02'::timetz, \
             ARRAY[decode('0102', 'hex')]::bytea[], ARRAY['ab'::char(2)]",
            &[],
        )
        .unwrap();
    let conv = RowConverter::new(&r.columns);
    let types: Vec<DataType> = conv.types().to_vec();
    let row = conv.convert(r.rows[0].clone()).unwrap();
    let render: Vec<String> = row.iter().map(Value::render).collect();
    let text = |i: usize| r.rows[0][i].clone().unwrap();
    assert_eq!(row[0], Value::Bool(true));
    assert_eq!(row[1], Value::Int(32767));
    assert_eq!(types[1], DataType::SmallInt);
    assert_eq!(row[3], Value::Int(i64::MIN));
    assert_eq!(row[4], Value::Real(0.1));
    assert_eq!(row[5], Value::Float(0.1));
    assert!(matches!(row[6], Value::Float(f) if f.is_nan()));
    assert_eq!(render[7], "123456789.000123");
    assert_eq!(row[8], Value::Text("tëxt".into()));
    assert_eq!(row[9], Value::Text("v".into()));
    assert_eq!(row[10], Value::Char("c  ".into()));
    assert_eq!(row[11], Value::Text("pg_class".into()));
    assert_eq!(row[12], Value::Bytea(vec![0, 255].into()));
    assert_eq!(render[13], "2024-02-29");
    assert_eq!(render[14], "13:14:15.5");
    assert_eq!(render[15], "2024-02-29 13:14:15.123456");
    assert_eq!(text(16), "2024-02-29 12:14:15.5+00");
    assert_eq!(
        row[16],
        Value::Text("2024-02-29 13:14:15.5+01".into())
            .cast(DataType::TimestampTz)
            .unwrap()
    );
    assert_eq!(text(17), "1 year 2 mons 3 days 04:05:06.7");
    assert_eq!(
        row[17],
        Value::Text("1 year 2 months 3 days 04:05:06.7".into())
            .cast(DataType::Interval)
            .unwrap()
    );
    assert_eq!(text(18), "-1 days +02:00:00");
    assert_eq!(
        row[18],
        Value::Text("-1 day 2 hours".into())
            .cast(DataType::Interval)
            .unwrap()
    );
    assert_eq!(render[19], "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
    assert!(matches!(types[20], DataType::Ext(t) if t.name() == "json"));
    assert!(matches!(types[21], DataType::Ext(t) if t.name() == "json"));
    assert_eq!(
        row[22],
        Value::Array(vec![Value::Int(1), Value::Null, Value::Int(3)])
    );
    assert_eq!(
        row[23],
        Value::Array(vec![
            Value::Text("a b".into()),
            Value::Text("c\"d".into()),
            Value::Null,
            Value::Text("NULL".into())
        ])
    );
    assert_eq!(types[24], DataType::Array(&DataType::Date));
    assert_eq!(types[25], DataType::Array(&DataType::Numeric));
    assert_eq!(row[26], Value::Int(1259));
    assert_eq!(types[27], DataType::Inet);
    assert_eq!(render[27], "192.168.0.1/24");
    assert_eq!(types[28], DataType::Text, "timetz: text");
    assert_eq!(row[29], Value::Array(vec![Value::Bytea(vec![1, 2].into())]));
    assert_eq!(row[30], Value::Array(vec![Value::Char("ab".into())]));

    // Special values.
    let r = c
        .query(
            "SELECT 'infinity'::float8, '-Infinity'::float4, '-0'::float8, \
             1e300::float8, 1.0000001::float4, 0.30000000000000004::float8",
            &[],
        )
        .unwrap();
    let row = RowConverter::new(&r.columns)
        .convert(r.rows[0].clone())
        .unwrap();
    assert_eq!(row[0], Value::Float(f64::INFINITY));
    assert_eq!(row[1], Value::Real(f32::NEG_INFINITY));
    assert_eq!(row[3], Value::Float(1e300));
    assert_eq!(row[4], Value::Real(1.000_000_1));
    assert_eq!(row[5], Value::Float(0.300_000_000_000_000_04));
    // Values nucleus cannot hold are errors, not wrong values.
    for (sql, what) in [
        ("SELECT 'infinity'::date", "an infinite date"),
        ("SELECT 'NaN'::numeric", "a NaN numeric"),
        ("SELECT '{{1,2},{3,4}}'::int[]", "a 2-D array"),
    ] {
        let r = c.query(sql, &[]).unwrap();
        let got = RowConverter::new(&r.columns).convert(r.rows[0].clone());
        assert!(got.is_err(), "{what}: read as {got:?}");
    }
}

fn quoting(pg: &Pg) {
    let mut c = Client::connect(&pg.config("u_scram", Some("pw-scram"))).unwrap();
    let table = format!("public.{}", quote_ident("we\"ird Tab"));
    let column = quote_ident("Select");
    c.simple_query(&format!("CREATE TABLE {table} ({column} text)"))
        .unwrap();
    let nasty = "it's a 'test' \\ with \\' backslashes'); DROP TABLE public.items; --";
    c.simple_query(&format!(
        "INSERT INTO {table} VALUES ({})",
        quote_literal(nasty)
    ))
    .unwrap();
    let r = c
        .query(&format!("SELECT {column} FROM {table}"), &[])
        .unwrap();
    assert_eq!(one(&r), Some(nasty));
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM public.items").as_deref(),
        Some("50")
    );
}

/// Connecting to a server that takes the connection and says nothing is
/// bounded by `connect_timeout` (no PostgreSQL needed).
#[test]
fn connect_timeout_on_a_silent_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hold = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        drop(s);
    });
    let started = Instant::now();
    let e = Client::connect(&Config {
        port,
        sslmode: SslMode::Disable,
        connect_timeout: Duration::from_millis(500),
        ..Config::default()
    })
    .unwrap_err();
    assert!(matches!(e, Error::Timeout), "{e}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    hold.join().unwrap();
}

/// A host name that does not resolve fails, bounded too.
#[test]
fn unknown_host() {
    let started = Instant::now();
    let e = Client::connect(&Config {
        host: "no-such-host.invalid".into(),
        connect_timeout: Duration::from_secs(3),
        ..Config::default()
    })
    .unwrap_err();
    assert!(matches!(e, Error::Io(_) | Error::Timeout), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// The `postgres` connector through a nucleus session (PLAN.md §M24 X6):
/// a server, a user mapping with a secret, IMPORT FOREIGN SCHEMA, what is
/// sent, joins with a local table, private addresses.
fn connector(pg: &Pg) {
    use nucleus_sql::ext::Registry;
    use nucleus_sql::{Output, Session};

    let mut c = pg.superuser();
    c.simple_query(
        "CREATE SCHEMA shop;
         CREATE TABLE shop.orders (id int8 PRIMARY KEY, customer text, total numeric(10,2), placed date, note text);
         INSERT INTO shop.orders SELECT g, 'c' || (g % 7), g * 2.5, date '2026-01-01' + g, CASE WHEN g % 10 = 0 THEN NULL ELSE 'n' || g END
           FROM generate_series(1, 2500) g;
         CREATE TABLE shop.\"Mixed Case\" (\"Key\" int4, v text COLLATE \"en_US\");
         INSERT INTO shop.\"Mixed Case\" VALUES (1, 'b'), (2, 'B'), (3, 'a');
         GRANT USAGE ON SCHEMA shop TO u_scram;
         GRANT SELECT ON ALL TABLES IN SCHEMA shop TO u_scram;",
    )
    .unwrap();
    nucleus_sql::ext::secrets::set_keyring(Some(Arc::new(nucleus_sql::ext::secrets::StaticKey(
        [3; 32],
    ))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_pg_fdw::Postgres::new(None, None)))
        .unwrap();
    let db: Arc<dyn nucleus_kv::Kv> = Arc::new(
        nucleus_kv::Database::open_on(
            Arc::new(nucleus_platform::sim::SimPlatform::new(1)),
            Path::new("/db"),
            nucleus_kv::Options::default(),
        )
        .unwrap(),
    );
    let mut s = Session::with_registry(db, Arc::new(r));
    let rows = |s: &mut Session, sql: &str| -> Vec<Vec<String>> {
        match s
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .pop()
        {
            Some(Output::Rows { rows, .. }) => rows
                .iter()
                .map(|r| r.iter().map(|v| v.render()).collect())
                .collect(),
            other => panic!("{other:?}"),
        }
    };
    let port = pg.port;
    s.execute(&format!(
        "CREATE SERVER shop FOREIGN DATA WRAPPER postgres OPTIONS (host '127.0.0.1', port '{port}', dbname 'postgres', sslmode 'disable', fetch_size '1000')"
    ))
    .unwrap();
    s.execute("CREATE SECRET shop_pw VALUE 'pw-scram'").unwrap();
    s.execute(
        "CREATE USER MAPPING FOR PUBLIC SERVER shop OPTIONS (user 'u_scram', secret 'shop_pw')",
    )
    .unwrap();
    // The link tried: as it is, with a wrong password, with nobody there.
    s.execute(
        "CREATE SECRET no_pw VALUE 'wrong';
         CREATE SERVER nobody FOREIGN DATA WRAPPER postgres OPTIONS (host '127.0.0.1', port '1', sslmode 'disable');
         CREATE SERVER bad FOREIGN DATA WRAPPER postgres OPTIONS (host 'no-such-host.invalid', sslmode 'disable')",
    )
    .unwrap();
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER shop OPTIONS (SET secret 'no_pw')")
        .unwrap();
    let tried = |s: &mut Session, name: &str| {
        rows(
            s,
            &format!(
                "SELECT reached, failed_at, code, tls, release LIKE 'PostgreSQL %' FROM nc_try_server('{name}')"
            ),
        )
        .remove(0)
    };
    assert_eq!(
        tried(&mut s, "shop"),
        ["f", "login", "28P01", "NULL", "NULL"]
    );
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER shop OPTIONS (SET secret 'shop_pw')")
        .unwrap();
    assert_eq!(tried(&mut s, "shop"), ["t", "NULL", "NULL", "f", "t"]);
    assert_eq!(tried(&mut s, "nobody")[..3], ["f", "network", "08006"]);
    assert_eq!(tried(&mut s, "bad")[..2], ["f", "name"]);
    s.execute("IMPORT FOREIGN SCHEMA shop FROM SERVER shop INTO public")
        .unwrap();

    // Every row, over several fetches, its values typed.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(total), min(placed), count(note) FROM orders"
        ),
        vec![vec!["2500", "7815625.00", "2026-01-02", "2250"]]
    );
    // The same schema attached (§M24.5 Y8): its tables by name, nothing
    // imported; groups computed there as a foreign table's are.
    s.execute("ATTACH SERVER shop AS lake OPTIONS (schema 'shop')")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(total), min(placed), count(note) FROM lake.orders"
        ),
        vec![vec!["2500", "7815625.00", "2026-01-02", "2250"]]
    );
    let plan = rows(
        &mut s,
        "EXPLAIN SELECT customer, count(*) FROM lake.orders GROUP BY customer",
    )
    .concat()
    .join("\n");
    assert!(plan.contains("Aggregate Sent:"), "{plan}");
    s.execute("DETACH lake").unwrap();
    // Groups and aggregates computed there (§M24.5 Y4): EXPLAIN shows
    // them sent, the answer a local copy's.
    s.execute("CREATE TABLE orders_here AS SELECT * FROM orders")
        .unwrap();
    let explain = |s: &mut Session, q: &str| -> String {
        let p: Vec<Vec<String>> = rows(s, &format!("EXPLAIN {q}"));
        p.concat().join("\n")
    };
    for q in [
        "SELECT customer, count(*), sum(total), min(placed), max(note) FROM orders WHERE id > 100 GROUP BY customer ORDER BY customer",
        "SELECT count(*), count(note), sum(id), max(customer) FROM orders WHERE placed < '2026-03-01'",
        "SELECT customer, count(*) FROM orders GROUP BY customer HAVING count(*) > 357 ORDER BY 1",
        "SELECT placed, count(*) FROM orders WHERE id <= 10 GROUP BY placed ORDER BY placed LIMIT 3",
        "SELECT count(*), sum(total) FROM orders WHERE id > 5000",
        "SELECT customer, count(*) FROM orders WHERE id > 5000 GROUP BY customer",
        "SELECT note IS NULL, n FROM (SELECT note, count(*) AS n FROM orders GROUP BY note) t WHERE n > 1",
    ] {
        let plan = explain(&mut s, q);
        assert!(plan.contains("Aggregate Sent:"), "{q}: {plan}");
        assert_eq!(
            rows(&mut s, q),
            rows(&mut s, &q.replace("FROM orders", "FROM orders_here")),
            "{q}"
        );
    }
    // Not sent: what PostgreSQL would compute otherwise, or nucleus
    // cannot say.
    for q in [
        "SELECT avg(total) FROM orders",
        "SELECT count(DISTINCT customer) FROM orders",
        "SELECT sum(id * 2) FROM orders",
        "SELECT customer, count(*) FROM orders WHERE note LIKE '%5' OR id = 3 GROUP BY 1 ORDER BY 1",
    ] {
        let plan = explain(&mut s, q);
        assert!(!plan.contains("Aggregate Sent:"), "{q}: {plan}");
        assert_eq!(
            rows(&mut s, q),
            rows(&mut s, &q.replace("FROM orders", "FROM orders_here")),
            "{q}"
        );
    }
    // A join of two of the server's tables sent to it (§M24.5 Y4), the
    // answer a local copy's.
    c.simple_query(
        "CREATE TABLE shop.customers (name text PRIMARY KEY, region text, since date);
         INSERT INTO shop.customers VALUES ('c0', 'north', '2020-01-01'), ('c1', 'south', '2021-05-01'),
           ('c2', 'north', NULL), ('c3', 'east', '2019-03-03'), ('c4', 'south', '2022-02-02'), ('c6', 'west', '2018-08-08');
         GRANT SELECT ON shop.customers TO u_scram;",
    )
    .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (customers) FROM SERVER shop INTO public")
        .unwrap();
    s.execute("CREATE TABLE customers_here AS SELECT * FROM customers")
        .unwrap();
    let here = |q: &str| {
        q.replace("FROM orders", "FROM orders_here")
            .replace("JOIN customers", "JOIN customers_here")
    };
    for q in [
        "SELECT o.id, c.region FROM orders o JOIN customers c ON c.name = o.customer WHERE o.id <= 20 AND c.region = 'north' ORDER BY o.id",
        "SELECT o.id, c.region, c.since FROM orders o LEFT JOIN customers c ON c.name = o.customer AND c.region <> 'south' WHERE o.id <= 15 ORDER BY 1",
        "SELECT count(*), count(c.region) FROM orders o LEFT JOIN customers c ON o.customer = c.name",
        "SELECT c.region, count(*), sum(o.total) FROM orders o JOIN customers c ON c.name = o.customer GROUP BY 1 ORDER BY 1",
        "SELECT o.id, c.name FROM orders o JOIN customers c ON c.name = o.customer AND o.id > length(c.region) * 3 WHERE o.id <= 40 ORDER BY 1",
    ] {
        let plan = explain(&mut s, q);
        assert!(plan.contains("Join Sent:"), "{q}: {plan}");
        assert_eq!(rows(&mut s, q), rows(&mut s, &here(q)), "{q}");
    }
    // A top-n over the join, sent with it.
    let q = "SELECT o.id, c.region FROM orders o JOIN customers c ON c.name = o.customer ORDER BY o.id DESC LIMIT 3";
    let plan = explain(&mut s, q);
    assert!(
        plan.contains("Join Sent:") && plan.contains("Limit Sent: 3"),
        "{plan}"
    );
    assert_eq!(rows(&mut s, q), rows(&mut s, &here(q)));
    // ANALYZE of a foreign table (§M24.5 Y4): PostgreSQL's sample, its
    // statistics the planner's.  Before: the rows of the last whole read,
    // a tenth a condition.
    let q = "SELECT id FROM orders WHERE customer = 'c3' AND id > 2000";
    assert!(
        explain(&mut s, q).contains("(rows=25)"),
        "{}",
        explain(&mut s, q)
    );
    s.execute("ANALYZE orders").unwrap();
    let plan = explain(&mut s, q);
    // 2500 rows, a seventh of them c3, a fifth of the ids above 2000:
    // about 71 (every row read: the table is small).
    let est: f64 = plan
        .split("(rows=")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{plan}"));
    assert!((40.0..=110.0).contains(&est), "{plan}");
    // A large table: sampled there (its count from PostgreSQL's catalog).
    c.simple_query(
        "CREATE TABLE shop.wide AS SELECT g AS id, g % 100 AS bucket FROM generate_series(1, 200000) g;
         ANALYZE shop.wide;
         GRANT SELECT ON shop.wide TO u_scram;",
    )
    .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (wide) FROM SERVER shop INTO public")
        .unwrap();
    s.execute("ANALYZE wide").unwrap();
    let plan = explain(&mut s, "SELECT id FROM wide WHERE bucket < 10");
    let est: f64 = plan
        .split("(rows=")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{plan}"));
    assert!((14_000.0..=26_000.0).contains(&est), "{plan}");
    // Its rows read once more: all of them, not the sample.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM wide"),
        vec![vec!["200000"]]
    );
    // Dropped with the table.
    s.execute("DROP FOREIGN TABLE wide").unwrap();
    s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (wide) FROM SERVER shop INTO public")
        .unwrap();
    assert!(!explain(&mut s, "SELECT id FROM wide WHERE bucket < 10").contains("(rows="));
    // Writes (§M24.5 Y4): INSERT's rows made here, UPDATE and DELETE sent
    // whole, in the remote transaction the local one holds.
    c.simple_query(
        "CREATE TABLE shop.notes (id int8 PRIMARY KEY, body text, at date DEFAULT '2026-01-01', tags jsonb);
         GRANT ALL ON shop.notes TO u_scram;",
    )
    .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (notes) FROM SERVER shop INTO public")
        .unwrap();
    let tag = |s: &mut Session, sql: &str| -> String {
        match s
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .pop()
        {
            Some(Output::Command(t)) => t,
            other => panic!("{sql}: {other:?}"),
        }
    };
    assert_eq!(
        tag(
            &mut s,
            "INSERT INTO notes (id, body, tags) VALUES (1, 'one', '{\"a\": 1}'), (2, 'it''s two', NULL)"
        ),
        "INSERT 0 2"
    );
    assert_eq!(
        tag(
            &mut s,
            "INSERT INTO notes (id, body) SELECT id, customer FROM orders WHERE id BETWEEN 10 AND 12"
        ),
        "INSERT 0 3"
    );
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM shop.notes").as_deref(),
        Some("5")
    );
    // The remote default for a column not given; the values as written.
    assert_eq!(
        scalar(
            &mut c,
            "SELECT at || ' ' || body || ' ' || (tags->>'a') FROM shop.notes WHERE id = 1"
        )
        .as_deref(),
        Some("2026-01-01 one 1")
    );
    assert_eq!(
        scalar(&mut c, "SELECT body FROM shop.notes WHERE id = 2").as_deref(),
        Some("it's two")
    );
    assert_eq!(
        tag(
            &mut s,
            "UPDATE notes SET body = 'eleven', at = '2026-02-02' WHERE id = 11"
        ),
        "UPDATE 1"
    );
    assert_eq!(
        tag(
            &mut s,
            "DELETE FROM notes WHERE id >= 10 AND body <> 'eleven'"
        ),
        "DELETE 2"
    );
    assert_eq!(
        rows(&mut s, "SELECT id, body, at FROM notes ORDER BY id"),
        vec![
            vec!["1", "one", "2026-01-01"],
            vec!["2", "it's two", "2026-01-01"],
            vec!["11", "eleven", "2026-02-02"],
        ]
    );
    // With the local transaction: its own writes seen, others' not until
    // it commits; rolled back with it; savepoints its own.
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO notes (id, body) VALUES (3, 'three')")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), vec![vec!["4"]]);
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM shop.notes").as_deref(),
        Some("3")
    );
    s.execute("ROLLBACK").unwrap();
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM shop.notes").as_deref(),
        Some("3")
    );
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO notes (id, body) VALUES (3, 'three')")
        .unwrap();
    s.execute("SAVEPOINT a").unwrap();
    s.execute("DELETE FROM notes WHERE id = 1").unwrap();
    s.execute("ROLLBACK TO a").unwrap();
    s.execute("SAVEPOINT b").unwrap();
    s.execute("UPDATE notes SET body = 'uno' WHERE id = 1")
        .unwrap();
    s.execute("RELEASE b").unwrap();
    s.execute("COMMIT").unwrap();
    assert_eq!(
        scalar(
            &mut c,
            "SELECT string_agg(id || ':' || body, ',' ORDER BY id) FROM shop.notes"
        )
        .as_deref(),
        Some("1:uno,2:it's two,3:three,11:eleven")
    );
    // One snapshot for a block's reads: a change made there after its
    // first read is not seen until it ends.
    s.execute("BEGIN").unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), vec![vec!["4"]]);
    c.simple_query("INSERT INTO shop.notes (id, body) VALUES (4, 'four')")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), vec![vec!["4"]]);
    s.execute("COMMIT").unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), vec![vec!["5"]]);
    // A remote failure fails the block; ROLLBACK ends both.
    s.execute("BEGIN").unwrap();
    s.execute("INSERT INTO notes (id, body) VALUES (5, 'five')")
        .unwrap();
    let e = s
        .execute("INSERT INTO notes (id, body) VALUES (1, 'again')")
        .unwrap_err();
    assert_eq!(e.code, "23505", "{e}");
    assert_eq!(s.execute("SELECT 1").unwrap_err().code, "25P02");
    s.execute("ROLLBACK").unwrap();
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM shop.notes WHERE id = 5").as_deref(),
        Some("0")
    );
    // Computed there from the row as it was, and RETURNING (§M30).
    c.simple_query(
        "CREATE TABLE shop.sums (id int4 PRIMARY KEY, a int4, b int4, s int2, big int8,
             n numeric(12,2), t text DEFAULT 'there');
         INSERT INTO shop.sums VALUES (1, 1, 2, 3, 4, 10.50), (2, 2147483647, 5, 32767, 9, 1);
         GRANT ALL ON shop.sums TO u_scram;",
    )
    .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (sums) FROM SERVER shop INTO public")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "UPDATE sums AS x SET a = b, b = a, s = s - 1, big = 2 * big, n = n * 1.1, t = 'here'
             WHERE x.id = 1 RETURNING *, x.a + x.b AS sum, (SELECT count(*) FROM notes) > 0"
        ),
        vec![vec!["1", "2", "1", "2", "8", "11.55", "here", "3", "t"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "INSERT INTO sums (id, a) SELECT i, i FROM generate_series(10, 1200) i RETURNING t, id"
        )
        .len(),
        1191
    );
    assert_eq!(
        rows(&mut s, "INSERT INTO sums (id) VALUES (3) RETURNING t, a"),
        vec![vec!["there", "NULL"]]
    );
    assert_eq!(
        rows(&mut s, "DELETE FROM sums WHERE id >= 1199 RETURNING 7, id"),
        vec![vec!["7", "1199"], vec!["7", "1200"]]
    );
    assert_eq!(
        rows(&mut s, "DELETE FROM sums WHERE id = 1198 RETURNING 'gone'"),
        vec![vec!["gone"]]
    );
    // In a WITH, and a parameter in what is computed.
    assert_eq!(
        rows(
            &mut s,
            "WITH u AS (UPDATE sums SET a = a + 5 WHERE id IN (3, 11) RETURNING id, a)
             SELECT * FROM u ORDER BY id"
        ),
        vec![vec!["3", "NULL"], vec!["11", "16"]]
    );
    s.execute(
        "PREPARE more (int8, int4) AS UPDATE sums SET big = big + $1 WHERE id = $2 RETURNING big",
    )
    .unwrap();
    assert_eq!(rows(&mut s, "EXECUTE more (5, 1)"), vec![vec!["13"]]);
    // Past its type's end: PostgreSQL's error, nothing changed.
    for q in [
        "UPDATE sums SET a = a + 1 WHERE id = 2",
        "UPDATE sums SET s = s + 1 WHERE id = 2",
    ] {
        assert_eq!(s.execute(q).unwrap_err().code, "22003", "{q}");
    }
    // A RETURNING that fails here undoes what was written there.
    assert_eq!(
        s.execute("UPDATE sums SET b = 0 WHERE id = 2 RETURNING 1 / b")
            .unwrap_err()
            .code,
        "22012"
    );
    assert_eq!(
        scalar(
            &mut c,
            "SELECT a || ' ' || b || ' ' || s FROM shop.sums WHERE id = 2"
        )
        .as_deref(),
        Some("2147483647 5 32767")
    );
    for (q, code) in [
        ("UPDATE sums SET a = 1, a = a + 1", "42601"),
        ("UPDATE sums SET a = big", "0A000"),
        ("UPDATE sums SET a = a + b", "0A000"),
        ("UPDATE sums SET a = 1 - a", "0A000"),
        ("UPDATE sums SET a = a / 2", "0A000"),
        ("UPDATE sums SET a = a + 3000000000", "0A000"),
        ("UPDATE sums SET a = 1 RETURNING nothing", "42703"),
        ("UPDATE sums SET a = 1 RETURNING other.*", "42P01"),
    ] {
        assert_eq!(s.execute(q).unwrap_err().code, code, "{q}");
    }
    // A schema that is not there, and one with no tables.
    c.simple_query("CREATE SCHEMA nothing_in; GRANT USAGE ON SCHEMA nothing_in TO u_scram")
        .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA nothing_in FROM SERVER shop INTO public")
        .unwrap();
    assert_eq!(
        s.execute("IMPORT FOREIGN SCHEMA nowhere FROM SERVER shop INTO public")
            .unwrap_err()
            .code,
        "3F000"
    );
    // Not sent, refused, nothing written.
    for q in [
        "UPDATE notes SET body = body || '!' WHERE id = 1",
        "DELETE FROM notes WHERE length(body) > 3",
        "INSERT INTO notes (id, body) VALUES (9, 'x') ON CONFLICT DO NOTHING",
    ] {
        let e = s.execute(q).unwrap_err();
        assert_eq!(e.code, "0A000", "{q}: {e}");
    }
    assert_eq!(
        scalar(&mut c, "SELECT count(*) FROM shop.notes").as_deref(),
        Some("5")
    );
    // An attached schema's tables (gh #77): only read, unless attached to
    // be written; then as an imported table is, with the transaction.
    s.execute("ATTACH SERVER shop AS lake OPTIONS (schema 'shop')")
        .unwrap();
    for q in [
        "INSERT INTO lake.notes (id, body) VALUES (70, 'x')",
        "UPDATE lake.notes SET body = 'x'",
        "DELETE FROM lake.notes",
    ] {
        let e = s.execute(q).unwrap_err();
        assert_eq!(e.code, "0A000", "{q}: {e}");
        let hint = e.hint.unwrap_or_default();
        assert!(
            hint.contains("writable 'true'")
                && hint.contains("IMPORT FOREIGN SCHEMA shop LIMIT TO (notes) FROM SERVER shop"),
            "{hint}"
        );
    }
    s.execute("DETACH lake; ATTACH SERVER shop AS lake OPTIONS (schema 'shop', writable 'true')")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "INSERT INTO lake.notes (id, body) VALUES (70, 'here'), (71, 'there') RETURNING id, at"
        ),
        [["70", "2026-01-01"], ["71", "2026-01-01"]]
    );
    s.execute("BEGIN; UPDATE lake.notes SET body = 'gone' WHERE id = 70")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT body FROM lake.notes WHERE id = 70"),
        [["gone"]]
    );
    s.execute("ROLLBACK").unwrap();
    assert_eq!(
        scalar(
            &mut c,
            "SELECT string_agg(body, ',' ORDER BY id) FROM shop.notes WHERE id >= 70"
        )
        .as_deref(),
        Some("here,there")
    );
    assert_eq!(
        tag(
            &mut s,
            "UPDATE lake.notes AS n SET body = 'both' WHERE n.id >= 70"
        ),
        "UPDATE 2"
    );
    assert_eq!(
        rows(
            &mut s,
            "PREPARE gone AS DELETE FROM lake.notes WHERE id >= $1 RETURNING notes.body; EXECUTE gone(70)"
        ),
        [["both"], ["both"]]
    );
    // Not from a routine; not without the server's USAGE.
    let e = s
        .execute("CREATE PROCEDURE w() LANGUAGE sql AS 'DELETE FROM lake.notes'; CALL w()")
        .unwrap_err();
    assert!(
        e.code == "0A000" && e.message.contains("only read other systems"),
        "{e}"
    );
    s.execute("CREATE ROLE stranger LOGIN; SET ROLE stranger")
        .unwrap();
    assert_eq!(
        s.execute("DELETE FROM lake.notes").unwrap_err().code,
        "42501"
    );
    // (With it, all that the login there may.)
    s.execute(&format!(
        "RESET ROLE; ALTER DATABASE nucleus SET external_urls = 'postgres://127.0.0.1:{port}'; \
         GRANT USAGE ON FOREIGN SERVER shop TO stranger; SET ROLE stranger"
    ))
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "INSERT INTO lake.notes (id, body) VALUES (80, 'a'); \
             UPDATE lake.notes SET body = 'b' WHERE notes.id = 80 RETURNING lake.notes.body"
        ),
        [["b"]]
    );
    assert_eq!(
        tag(&mut s, "DELETE FROM lake.notes n WHERE n.body = 'b'"),
        "DELETE 1"
    );
    s.execute("RESET ROLE; ALTER DATABASE nucleus RESET external_urls; REVOKE USAGE ON FOREIGN SERVER shop FROM stranger; DROP ROLE stranger; DETACH lake")
        .unwrap();
    // Privileges: a role without INSERT is refused.
    s.execute("CREATE ROLE clerk LOGIN").unwrap();
    s.execute("GRANT SELECT ON notes TO clerk").unwrap();
    s.execute("SET ROLE clerk").unwrap();
    let e = s
        .execute("INSERT INTO notes (id, body) VALUES (8, 'eight')")
        .unwrap_err();
    assert!(e.code == "42501" && e.message.contains("notes"), "{e}");
    s.execute("RESET ROLE; GRANT UPDATE, INSERT ON sums TO clerk; SET ROLE clerk")
        .unwrap();
    s.execute("UPDATE sums SET a = 9 WHERE false").unwrap_err();
    for q in [
        "UPDATE sums SET a = a + 1",
        "UPDATE sums SET a = 1 RETURNING a",
        "INSERT INTO sums (id) VALUES (5000) RETURNING id",
    ] {
        let e = s.execute(q).unwrap_err();
        assert!(e.code == "42501" && e.message.contains("sums"), "{q}: {e}");
    }
    s.execute("RESET ROLE").unwrap();
    // Text's extremes by bytes, whatever the remote column's collation.
    assert_eq!(
        rows(&mut s, "SELECT min(v), max(v) FROM \"Mixed Case\""),
        vec![vec!["B", "b"]]
    );
    // Conditions sent (EXPLAIN shows them), the answer as nucleus's own.
    let q = "SELECT id, customer FROM orders WHERE id BETWEEN 10 AND 12 AND customer <> 'c3' ORDER BY id";
    assert_eq!(
        rows(&mut s, q),
        vec![vec!["10", "c3"], vec!["11", "c4"], vec!["12", "c5"]]
            .into_iter()
            .filter(|r| r[1] != "c3")
            .collect::<Vec<_>>()
    );
    let plan: String = rows(&mut s, &format!("EXPLAIN {q}")).concat().join("\n");
    assert!(
        plan.contains("Foreign Scan on orders using postgres Sent:"),
        "{plan}"
    );
    assert!(!plan.contains("Filter:"), "{plan}");
    // A limit with exact conditions: sent.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (SELECT id FROM orders WHERE placed >= '2026-06-01' LIMIT 5) t"
        ),
        vec![vec!["5"]]
    );
    // Text ranges by bytes (the remote column's collation is not ours).
    assert_eq!(
        rows(
            &mut s,
            "SELECT \"Key\" FROM \"Mixed Case\" WHERE v < 'a' ORDER BY 1"
        ),
        vec![vec!["2"]]
    );
    // A top-n sent: ORDER BY … LIMIT there, sorted here again.
    let q = "SELECT id FROM orders WHERE id <= 100 ORDER BY customer DESC, id LIMIT 3";
    let plan: String = rows(&mut s, &format!("EXPLAIN {q}")).concat().join("\n");
    assert!(
        plan.contains("Order Sent: customer DESC, id Limit Sent: 3"),
        "{plan}"
    );
    assert_eq!(rows(&mut s, q), vec![vec!["6"], vec!["13"], vec!["20"]]);
    // pgvector: the nearest rows found there (where its index is).
    if c.simple_query("CREATE EXTENSION IF NOT EXISTS vector")
        .is_ok()
    {
        c.simple_query(
            "CREATE TABLE shop.items (id int8 PRIMARY KEY, embedding vector(3));
             INSERT INTO shop.items SELECT g, ARRAY[g % 10, g % 7, g % 3]::real[]::vector FROM generate_series(1, 500) g;
             GRANT SELECT ON shop.items TO u_scram;",
        )
        .unwrap();
        s.execute("IMPORT FOREIGN SCHEMA shop LIMIT TO (items) FROM SERVER shop INTO public")
            .unwrap();
        let q = "SELECT id, embedding <-> '[3,3,1]' AS d FROM items ORDER BY embedding <-> '[3,3,1]', id LIMIT 4";
        let plan: String = rows(&mut s, &format!("EXPLAIN {q}")).concat().join("\n");
        assert!(
            plan.contains("Order Sent: embedding <-> [3,3,1], id Limit Sent: 4"),
            "{plan}"
        );
        let got = rows(&mut s, q);
        // The same as a local copy's answer.
        s.execute("CREATE TABLE items_here AS SELECT * FROM items")
            .unwrap();
        let want = rows(&mut s, &q.replace("FROM items", "FROM items_here"));
        assert_eq!(got, want);
        assert_eq!(got[0][1], "0");
        eprintln!("pgvector: nearest rows sent and checked");
    } else {
        eprintln!("pgvector: not installed, its part skipped");
    }
    // A table named without its schema: public's (the session's
    // search_path is pg_catalog alone).
    c.simple_query("CREATE TABLE public.plain_t (k int4); INSERT INTO public.plain_t VALUES (7); GRANT SELECT ON public.plain_t TO u_scram;")
        .unwrap();
    s.execute("CREATE FOREIGN TABLE plain_t (k int) SERVER shop OPTIONS (table_name 'plain_t')")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT k FROM plain_t"), vec![vec!["7"]]);
    // Joined with a local table.
    s.execute("CREATE TABLE vip (customer text)").unwrap();
    s.execute("INSERT INTO vip VALUES ('c1'), ('c2')").unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM orders o JOIN vip v ON v.customer = o.customer WHERE o.id <= 70"
        ),
        vec![vec!["20"]]
    );
    // A wrong password: the remote error, its SQLSTATE.
    s.execute("CREATE SECRET bad_pw VALUE 'nope'").unwrap();
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER shop OPTIONS (SET secret 'bad_pw')")
        .unwrap();
    let e = s.execute("SELECT count(*) FROM orders").unwrap_err();
    assert_eq!(e.code, "28P01", "{e}");
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER shop OPTIONS (SET secret 'shop_pw')")
        .unwrap();
    // A role other than an administrator: 127.0.0.1 only when listed.
    s.execute("CREATE ROLE analyst LOGIN").unwrap();
    s.execute("GRANT SELECT ON orders TO analyst").unwrap();
    s.execute("SET ROLE analyst").unwrap();
    let e = s.execute("SELECT count(*) FROM orders").unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    s.execute("RESET ROLE").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_urls = 'postgres://127.0.0.1:{port}/postgres'"
    ))
    .unwrap();
    s.execute("SET ROLE analyst").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM orders"),
        vec![vec!["2500"]]
    );
    s.execute("RESET ROLE").unwrap();

    // A live copy (§M24.5 Y10): the table read once, then its changes by
    // logical replication; reads within the freshness ask nothing.
    c.simple_query(
        "CREATE TABLE shop.stock (id int4 PRIMARY KEY, name text, qty int4, note text);
         INSERT INTO shop.stock VALUES (1, 'apple', 3, NULL), (2, 'pear', 5, 'ripe'), (3, 'fig', 1, NULL);
         GRANT SELECT, INSERT ON shop.stock TO u_scram;
         CREATE PUBLICATION stock_pub FOR TABLE shop.stock;
         ALTER ROLE u_scram REPLICATION;",
    )
    .unwrap();
    // (Logical decoding reads the WAL written: this server's
    // synchronous_commit = off would hold a commit back until its WAL
    // writer runs.)
    c.simple_query("SET synchronous_commit = on").unwrap();
    s.execute(
        "CREATE FOREIGN TABLE stock (id int, name text, qty int, note text) SERVER shop \
         OPTIONS (table 'shop.stock', live_slot 'nucleus_stock', publication 'stock_pub', freshness_ms '0')",
    )
    .unwrap();
    let all = |s: &mut Session| rows(s, "SELECT id, name, qty, note FROM stock ORDER BY id");
    assert_eq!(
        all(&mut s),
        vec![
            vec!["1", "apple", "3", "NULL"],
            vec!["2", "pear", "5", "ripe"],
            vec!["3", "fig", "1", "NULL"]
        ]
    );
    // Inserts, updates (a key changed too), deletes there: here at the
    // next read.
    c.simple_query(
        "INSERT INTO shop.stock VALUES (4, 'kiwi', 9, 'new');
         UPDATE shop.stock SET qty = qty + 10 WHERE id = 1;
         UPDATE shop.stock SET id = 30, note = 'moved' WHERE id = 3;
         DELETE FROM shop.stock WHERE id = 2;",
    )
    .unwrap();
    // (A transaction rolled back: nothing of it.)
    c.simple_query("BEGIN").unwrap();
    c.simple_query("INSERT INTO shop.stock VALUES (5, 'lime', 0, NULL)")
        .unwrap();
    c.simple_query("ROLLBACK").unwrap();
    assert_eq!(
        all(&mut s),
        vec![
            vec!["1", "apple", "13", "NULL"],
            vec!["4", "kiwi", "9", "new"],
            vec!["30", "fig", "1", "moved"]
        ]
    );
    // Conditions, a join, an aggregate: on the copy, here.
    assert_eq!(
        rows(&mut s, "SELECT count(*), sum(qty) FROM stock WHERE qty > 5"),
        vec![vec!["2", "22"]]
    );
    let plan = rows(&mut s, "EXPLAIN SELECT count(*) FROM stock")
        .concat()
        .join("\n");
    assert!(!plan.contains("Aggregate Sent"), "{plan}");
    // Within its freshness a read asks nothing: a change there is not
    // seen until the freshness is past.
    s.execute("DROP FOREIGN TABLE stock").unwrap();
    s.execute(
        "CREATE FOREIGN TABLE stock (id int, name text, qty int, note text) SERVER shop \
         OPTIONS (table 'shop.stock', live_slot 'nucleus_stock', publication 'stock_pub', freshness_ms '600000')",
    )
    .unwrap();
    assert_eq!(all(&mut s).len(), 3);
    c.simple_query("INSERT INTO shop.stock VALUES (6, 'plum', 2, NULL)")
        .unwrap();
    assert_eq!(all(&mut s).len(), 3);
    // A write through nucleus: the next read takes the changes.
    s.execute("INSERT INTO stock VALUES (7, 'date', 4, NULL)")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id FROM stock ORDER BY id"),
        vec![vec!["1"], vec!["4"], vec!["6"], vec!["7"], vec!["30"]]
    );
    // TRUNCATE there empties it.
    s.execute("DROP FOREIGN TABLE stock").unwrap();
    s.execute(
        "CREATE FOREIGN TABLE stock (id int, name text, qty int, note text) SERVER shop \
         OPTIONS (table 'shop.stock', live_slot 'nucleus_stock', publication 'stock_pub', freshness_ms '0')",
    )
    .unwrap();
    c.simple_query("TRUNCATE shop.stock").unwrap();
    assert!(all(&mut s).is_empty());
    c.simple_query("INSERT INTO shop.stock VALUES (8, 'yuzu', 1, NULL)")
        .unwrap();
    assert_eq!(all(&mut s), vec![vec!["8", "yuzu", "1", "NULL"]]);
    // A table without a primary key, a publication without a slot.
    c.simple_query("CREATE TABLE shop.nokey (a int4); GRANT SELECT ON shop.nokey TO u_scram;")
        .unwrap();
    s.execute(
        "CREATE FOREIGN TABLE nokey (a int) SERVER shop \
         OPTIONS (table 'shop.nokey', live_slot 'nucleus_nokey', publication 'stock_pub')",
    )
    .unwrap();
    assert_eq!(s.execute("SELECT * FROM nokey").unwrap_err().code, "0A000");
    assert_eq!(
        s.execute(
            "CREATE FOREIGN TABLE bad (a int) SERVER shop OPTIONS (table 'shop.nokey', publication 'p')"
        )
        .unwrap_err()
        .code,
        "22023"
    );
    c.simple_query(
        "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name LIKE 'nucleus_%'",
    )
    .unwrap();
}
