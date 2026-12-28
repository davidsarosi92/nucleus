// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A database in the process: in memory and in a directory, its sessions
//! over the in-process pipe, the C API's calls (PLAN.md §M14.23).

// The C API is called as C would: through raw pointers.
#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char};
use std::io::{Read, Write};
use std::ptr;

use nucleus_client::{Client, Config, Format, Value};
use nucleus_embedded::{Database, MEMORY, ffi};
use nucleus_testkit::slt::{Cell, Connection, SqlError, run_script};

fn client(db: &Database) -> Client {
    Client::over(Box::new(db.connect().unwrap()), Config::default()).unwrap()
}

fn one(c: &mut Client, sql: &str) -> Value {
    c.rows(sql, &[]).unwrap().remove(0).remove(0)
}

/// A fresh directory under the OS temp dir, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let p = nucleus_platform::temp_dir().join(format!(
            "nucleus-embedded-{name}-{}",
            nucleus_platform::process_id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        Self(p)
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn in_memory_sessions_share_one_database() {
    let db = Database::open(MEMORY, "").unwrap();
    let mut a = client(&db);
    let mut b = client(&db);
    a.execute("CREATE TABLE t (id int PRIMARY KEY, v vector(3))", &[])
        .unwrap();
    a.execute("INSERT INTO t VALUES (1, '[1,2,3]'), (2, '[0,0,1]')", &[])
        .unwrap();
    assert_eq!(one(&mut b, "SELECT count(*) FROM t"), Value::Int(2));
    assert_eq!(
        one(&mut b, "SELECT id FROM t ORDER BY v <-> '[0,0,1]' LIMIT 1"),
        Value::Integer(2)
    );
    // Another in-memory database is another database.
    let other = Database::open(MEMORY, "").unwrap();
    let mut c = client(&other);
    assert!(c.execute("SELECT * FROM t", &[]).is_err());
    a.close().unwrap();
    drop(b);
    db.close().unwrap();
}

/// The bytes of the files under `dir`.
fn size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// gh #80: a cache rewritten again and again keeps to the log it is given,
/// and `CHECKPOINT` lets go of what there is.
#[test]
fn the_log_is_kept_to_its_option_and_let_go_of_when_asked() {
    let rounds = |c: &mut Client, n: usize| {
        for i in 0..n {
            let text = format!("{i:06}").repeat(60_000 / 6);
            c.execute(
                "INSERT INTO t VALUES (1, $1) ON CONFLICT (id) DO UPDATE SET v = excluded.v",
                &[Value::Text(text)],
            )
            .unwrap();
        }
    };
    let dir = TempDir::new("small-log");
    let db = Database::open(dir.path(), "checkpoint=1MB").unwrap();
    let mut c = client(&db);
    c.execute("CREATE TABLE t (id int PRIMARY KEY, v text)", &[])
        .unwrap();
    let mut most = 0;
    for _ in 0..10 {
        rounds(&mut c, 40);
        most = most.max(size(&dir.0));
    }
    // (24 MB were written.)
    assert!(most < 12 << 20, "{most} bytes on disk");
    drop(c);
    db.close().unwrap();

    let dir = TempDir::new("checkpoint");
    let db = Database::open(dir.path(), "checkpoint=256MB").unwrap();
    let mut c = client(&db);
    c.execute("CREATE TABLE t (id int PRIMARY KEY, v text)", &[])
        .unwrap();
    rounds(&mut c, 700);
    let before = size(&dir.0);
    c.execute("CHECKPOINT", &[]).unwrap();
    let after = size(&dir.0);
    assert!(before > 40 << 20, "{before}");
    assert!(after < 4 << 20, "{before} bytes, then {after}");
    // In a block too, and by a superuser alone.
    c.execute("BEGIN", &[]).unwrap();
    c.execute("CHECKPOINT", &[]).unwrap();
    c.execute("COMMIT", &[]).unwrap();
    c.execute("CREATE USER plain", &[]).unwrap();
    c.execute("SET ROLE plain", &[]).unwrap();
    let e = c.execute("CHECKPOINT", &[]).unwrap_err();
    assert!(e.to_string().contains("superuser"), "{e}");
    drop(c);
    db.close().unwrap();

    for (bad, says) in [
        ("checkpoint=512kB", "1MB or more"),
        ("checkpoint=x", "checkpoint"),
    ] {
        let e = Database::open(MEMORY, bad).err().unwrap();
        assert!(e.contains(says), "{e}");
    }
}

#[test]
fn a_directory_keeps_its_data_and_is_shared_in_the_process() {
    let dir = TempDir::new("keeps");
    {
        let db = Database::open(dir.path(), "cache=16MB").unwrap();
        let mut c = client(&db);
        c.execute("CREATE TABLE t (id int PRIMARY KEY, body text)", &[])
            .unwrap();
        c.execute("INSERT INTO t VALUES (1, 'kept')", &[]).unwrap();
        // Opened again in the process: the same database, not a lock error.
        let again = Database::open(dir.path(), "").unwrap();
        let mut d = client(&again);
        assert_eq!(
            one(&mut d, "SELECT body FROM t"),
            Value::Text("kept".into())
        );
        drop(d);
        again.close().unwrap();
        // Still open through the first handle.
        assert_eq!(one(&mut c, "SELECT count(*) FROM t"), Value::Int(1));
        db.close().unwrap();
    }
    // Closed: the directory is free, and holds the table.
    let db = Database::open(dir.path(), "").unwrap();
    let mut c = client(&db);
    assert_eq!(
        one(&mut c, "SELECT body FROM t"),
        Value::Text("kept".into())
    );
}

#[test]
fn closing_the_database_ends_its_sessions() {
    let db = Database::open(MEMORY, "").unwrap();
    let mut c = client(&db);
    assert_eq!(one(&mut c, "SELECT 1"), Value::Integer(1));
    db.close().unwrap();
    assert!(c.execute("SELECT 1", &[]).is_err());
}

#[test]
fn a_large_result_streams_through_the_pipe() {
    let db = Database::open(MEMORY, "").unwrap();
    let mut c = client(&db);
    // Far more than the pipe holds: the session waits for the reader.
    let rows = c
        .rows(
            "SELECT repeat('x', 1000) FROM generate_series(1, 20000)",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 20000);
}

/// Schedules run while a database is open with `schedules=on`, and only
/// then; closed, what runs is stopped and told of.
#[test]
fn schedules_run_only_where_asked() {
    let dir = TempDir::new("schedules");
    let runs = "SELECT count(*) FROM nc_catalog.schedule_runs";
    let db = Database::open(dir.path(), "").unwrap();
    let mut c = client(&db);
    c.execute("CREATE TABLE t (x int)", &[]).unwrap();
    c.execute(
        "CREATE PROCEDURE add() LANGUAGE plpgsql AS
           $$ BEGIN INSERT INTO t VALUES (1); COMMIT; LOOP PERFORM 1; END LOOP; END $$",
        &[],
    )
    .unwrap();
    c.execute("CREATE SCHEDULE q EVERY '1 second' AS CALL add()", &[])
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(one(&mut c, runs), Value::Int(0));
    drop(c);
    db.close().unwrap();

    let db = Database::open(dir.path(), "schedules=on").unwrap();
    let mut c = client(&db);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while one(&mut c, "SELECT count(*) FROM t") != Value::Int(1) {
        assert!(std::time::Instant::now() < until, "no run in 30 s");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(c);
    db.close().unwrap();

    let db = Database::open(dir.path(), "schedules=off").unwrap();
    let mut c = client(&db);
    assert_eq!(
        one(
            &mut c,
            "SELECT error_code FROM nc_catalog.schedule_runs WHERE run = 1"
        ),
        Value::Text("57P01".into())
    );
}

#[test]
fn options_are_checked() {
    assert!(Database::open(MEMORY, "cache=nonsense").is_err());
    assert!(Database::open(MEMORY, "colour=blue").is_err());
    assert!(Database::open(MEMORY, "sync").is_err());
    assert!(Database::open(MEMORY, "sync=full; wal=full, cache=8MB").is_ok());
    // How a database a newer release opens is upgraded (PLAN.md §M29 U2).
    assert!(
        Database::open(
            MEMORY,
            "upgrade=hold; upgrade-backup=off; upgrade-backup-keep=7d"
        )
        .is_ok()
    );
    assert!(Database::open(MEMORY, "upgrade=later").is_err());
    assert!(Database::open(MEMORY, "upgrade-backup-keep=soon").is_err());
    assert!(Database::open("", "").is_err());
}

/// Frames one message as the protocol does: kind, length, body.
fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut f = vec![kind];
    f.extend_from_slice(&(body.len() as u32).to_le_bytes());
    f.extend_from_slice(body);
    f
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

#[test]
fn the_c_api_opens_connects_and_carries_bytes() {
    unsafe {
        let mut err: *mut c_char = ptr::null_mut();
        let bad = CString::new("colour=blue").unwrap();
        let path = CString::new(MEMORY).unwrap();
        assert!(ffi::nce_open(path.as_ptr(), bad.as_ptr(), &mut err).is_null());
        assert!(CStr::from_ptr(err).to_str().unwrap().contains("colour"));
        ffi::nce_free_error(err);

        let db = ffi::nce_open(path.as_ptr(), ptr::null(), ptr::null_mut());
        assert!(!db.is_null());
        let c = ffi::nce_connect(db, ptr::null_mut());
        assert!(!c.is_null());
        // Nothing sent yet: the wait runs out.
        let mut buf = [0u8; 4096];
        assert_eq!(ffi::nce_recv(c, buf.as_mut_ptr(), buf.len(), 20), -1);
        // Hello: the version, user, database, password (none), client.
        let mut hello = nucleus_client::PROTOCOL_VERSION.to_le_bytes().to_vec();
        for s in ["nucleus", "nucleus", "", "test"] {
            put_str(&mut hello, s);
        }
        let h = frame(b'H', &hello);
        assert_eq!(ffi::nce_send(c, h.as_ptr(), h.len()), 0);
        let n = ffi::nce_recv(c, buf.as_mut_ptr(), buf.len(), -1);
        assert!(n > 0);
        // Welcome first: no login in the process.
        assert_eq!(buf[0], b'W');
        // Bye; the session ends, and so does what it sends.
        let bye = frame(b'X', &[]);
        assert_eq!(ffi::nce_send(c, bye.as_ptr(), bye.len()), 0);
        while ffi::nce_recv(c, buf.as_mut_ptr(), buf.len(), -1) > 0 {}
        ffi::nce_disconnect(c);
        assert_eq!(ffi::nce_close(db, ptr::null_mut()), 0);
        assert!(!CStr::from_ptr(ffi::nce_version()).to_bytes().is_empty());
    }
}

/// The slt connection over the in-process pipe (text results, as the
/// scripts compare text).
struct Ncp(Client);

impl Connection for Ncp {
    fn run(&mut self, sql: &str) -> Result<Option<Vec<Vec<Cell>>>, SqlError> {
        let mut replies = self.0.query(sql, &[], Format::Text).expect("connection");
        match replies.pop() {
            Some(Ok(r)) if r.has_rows => Ok(Some(
                r.rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|v| match v {
                                Value::Null => None,
                                Value::Text(s) => Some(s),
                                v => Some(v.to_string()),
                            })
                            .collect()
                    })
                    .collect(),
            )),
            Some(Ok(_)) | None => Ok(None),
            Some(Err(e)) => Err(SqlError {
                code: e.code,
                message: e.message,
            }),
        }
    }
}

#[test]
fn sql_scripts_in_the_process() {
    let mut failures = Vec::new();
    let scripts = nucleus_testkit::core_scripts();
    for (name, script) in scripts.iter().filter(|(n, _)| nucleus_testkit::picked(n)) {
        let db = Database::open(MEMORY, "").unwrap();
        let mut connect = || -> Box<dyn Connection> { Box::new(Ncp(client(&db))) };
        failures.extend(run_script(script, name, &mut connect));
    }
    assert!(scripts.len() >= 19);
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// A session stepped by its bytes ([`Database::exchange`], as the browser
/// drives it): what the client wrote is fed when it reads.
struct Stepped {
    exchange: nucleus_server::Exchange,
    sent: Vec<u8>,
    back: VecDeque<u8>,
}

impl Write for Stepped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.sent.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Read for Stepped {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.back.is_empty() && !self.sent.is_empty() {
            let sent = std::mem::take(&mut self.sent);
            self.back.extend(self.exchange.feed(&sent));
        }
        let n = buf.len().min(self.back.len());
        for (b, v) in buf.iter_mut().zip(self.back.drain(..n)) {
            *b = v;
        }
        Ok(n)
    }
}

fn stepped(db: &Database) -> Client {
    let s = Stepped {
        exchange: db.exchange().unwrap(),
        sent: Vec::new(),
        back: VecDeque::new(),
    };
    Client::over(Box::new(s), Config::default()).unwrap()
}

#[test]
fn sql_scripts_through_a_stepped_session() {
    let mut failures = Vec::new();
    let scripts = nucleus_testkit::core_scripts();
    for (name, script) in scripts.iter().filter(|(n, _)| nucleus_testkit::picked(n)) {
        let db = Database::open(MEMORY, "").unwrap();
        let mut connect = || -> Box<dyn Connection> { Box::new(Ncp(stepped(&db))) };
        failures.extend(run_script(script, name, &mut connect));
    }
    assert!(scripts.len() >= 19);
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn a_stepped_session_takes_copy_data_only_with_the_copy() {
    let db = Database::open(MEMORY, "").unwrap();
    let mut c = stepped(&db);
    c.query("CREATE TABLE t (a int)", &[], Format::Text)
        .unwrap();
    // The data comes after the COPY asked for it: too late — the COPY
    // fails (57014), the data that follows is dropped, the session goes on.
    let e = c
        .copy_in("COPY t FROM STDIN", &mut &b"1\n2\n"[..])
        .unwrap_err()
        .to_string();
    assert!(e.contains("no data came with it"), "{e}");
    assert_eq!(one(&mut c, "SELECT count(*) FROM t"), Value::Int(0));
    // A result fetched in batches comes whole, no batch waiting to be
    // asked for.
    let cur = c
        .cursor("SELECT i FROM generate_series(1, 2500) i", &[], 100)
        .unwrap();
    assert_eq!(cur.map(Result::unwrap).count(), 2500);
    assert_eq!(one(&mut c, "SELECT 7"), Value::Integer(7));
}

/// The tutorial's steps (docs/tutorial.sql, PLAN.md §M14.17 E5) as the
/// playground reads them (playground/tutorial.js): a step begins at a line
/// `-- ## Title`, its comment lines are its text, the rest its SQL.
fn tutorial_steps(text: &str) -> Vec<(String, String)> {
    let mut steps: Vec<(String, String)> = Vec::new();
    let mut in_text = false;
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("-- ## ") {
            steps.push((title.trim().to_string(), String::new()));
            in_text = true;
            continue;
        }
        let Some(step) = steps.last_mut() else {
            continue;
        };
        if in_text && (line == "--" || line.starts_with("-- ")) {
            continue;
        }
        in_text = false;
        step.1.push_str(line);
        step.1.push('\n');
    }
    steps
}

/// Every step of the tutorial runs, in order, without an error — on a
/// database in memory with an hour of history, as the playground opens it.
#[test]
fn the_tutorial_runs() {
    let text = include_str!("../../../docs/tutorial.sql");
    let steps = tutorial_steps(text);
    assert!(steps.len() >= 10, "{} steps", steps.len());
    let db = Database::open(MEMORY, "history=1h").unwrap();
    let mut c = client(&db);
    for (title, sql) in &steps {
        assert!(!sql.trim().is_empty(), "step {title:?} has no SQL");
        let replies = c.query(sql, &[], Format::Text).expect("connection");
        assert!(!replies.is_empty(), "step {title:?}: no result");
        for r in replies {
            match r {
                Ok(r) => {
                    if std::env::var_os("NUCLEUS_SHOW_TUTORIAL").is_some() {
                        println!("-- {title}: {} {:?}", r.command, r.rows);
                    }
                }
                Err(e) => panic!("step {title:?}: {} {}", e.code, e.message),
            }
        }
    }
    drop(c);
    db.close().unwrap();
}

/// A statement no one waits for the end of.
const LONG: &str = "SELECT count(*) FROM generate_series(1, 1000000) a, \
                    generate_series(1, 1000000) b WHERE a <> b";

/// A statement cancelled in the process, by a client's token and by the
/// connection's own call: that one alone, and the session goes on.
#[test]
fn a_statement_is_cancelled_in_the_process() {
    let db = std::sync::Arc::new(Database::open(MEMORY, "").unwrap());
    let of = std::sync::Arc::clone(&db);
    let mut c = Client::over_dialed(
        move || {
            let c = of.connect().map_err(std::io::Error::other)?;
            Ok(Box::new(c))
        },
        Config::default(),
    )
    .unwrap();
    let late = c.cancel_token().unwrap();
    assert_eq!(one(&mut c, "SELECT 1"), Value::Integer(1));
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        // The first statement's stops nothing, though one runs.
        (late.cancel().unwrap(), token.cancel().unwrap())
    });
    let e = c.execute(LONG, &[]).unwrap_err();
    assert!(e.to_string().contains("user request"), "{e}");
    assert_eq!(t.join().unwrap(), (false, true));
    assert_eq!(one(&mut c, "SELECT 2"), Value::Integer(2));
}

/// The same by the C API, from another thread than the one that reads.
#[test]
fn the_c_api_cancels_a_request() {
    /// A connection as another thread holds it.
    #[derive(Clone, Copy)]
    struct Conn(*mut ffi::NcConnection);
    // SAFETY: `nce_cancel` may be called from any thread.
    unsafe impl Send for Conn {}
    impl Conn {
        fn cancel(self, n: u64) -> i32 {
            // SAFETY: disconnected at the test's end only.
            unsafe { ffi::nce_cancel(self.0, n) }
        }
        fn send(self, kind: u8, body: &[u8]) {
            let f = frame(kind, body);
            // SAFETY: as above.
            assert_eq!(unsafe { ffi::nce_send(self.0, f.as_ptr(), f.len()) }, 0);
        }
        fn query(self, sql: &str) {
            let mut q = Vec::new();
            put_str(&mut q, sql);
            q.push(0); // text
            q.extend_from_slice(&0u32.to_le_bytes()); // every row
            q.extend_from_slice(&0u16.to_le_bytes()); // no parameters
            self.send(b'Q', &q);
        }
        /// Everything up to the next Ready.
        fn ready(self) -> Vec<u8> {
            let (mut got, mut b, mut at) = (Vec::new(), [0u8; 4096], 0);
            loop {
                while got.len() >= at + 5 {
                    let n = u32::from_le_bytes(got[at + 1..at + 5].try_into().unwrap());
                    let end = at + 5 + n as usize;
                    if got.len() < end {
                        break;
                    }
                    if got[at] == b'R' {
                        return got;
                    }
                    at = end;
                }
                // SAFETY: as above.
                let n = unsafe { ffi::nce_recv(self.0, b.as_mut_ptr(), b.len(), 10_000) };
                assert!(n > 0, "no answer: {n}, after {got:?}");
                got.extend_from_slice(&b[..n as usize]);
            }
        }
    }
    let path = CString::new(MEMORY).unwrap();
    // SAFETY: as the C API asks.
    let (db, c) = unsafe {
        let db = ffi::nce_open(path.as_ptr(), ptr::null(), ptr::null_mut());
        (db, Conn(ffi::nce_connect(db, ptr::null_mut())))
    };
    assert_eq!(c.cancel(1), 0, "no Welcome yet");
    let mut hello = nucleus_client::PROTOCOL_VERSION.to_le_bytes().to_vec();
    for s in ["nucleus", "nucleus", "", "test"] {
        put_str(&mut hello, s);
    }
    c.send(b'H', &hello);
    c.ready();
    let stopped = |got: &[u8]| got.windows(5).any(|w| w == b"57014");
    c.query(LONG);
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        c.cancel(1)
    });
    assert!(stopped(&c.ready()));
    assert_eq!(t.join().unwrap(), 1);
    assert_eq!(c.cancel(1), 0, "answered already");
    c.query("SELECT 1");
    assert!(!stopped(&c.ready()), "the next was stopped");
    // SAFETY: a null connection is refused; the others are used no more.
    unsafe {
        assert_eq!(ffi::nce_cancel(ptr::null_mut(), 1), 0);
        ffi::nce_disconnect(c.0);
        assert_eq!(ffi::nce_close(db, ptr::null_mut()), 0);
    }
}

/// Two sessions of one database, `b` ended by `a` (gh #70).
fn ended_while_idle(connect: impl Fn(&Database) -> Client) {
    let db = Database::open(MEMORY, "").unwrap();
    let mut a = connect(&db);
    a.execute("CREATE TABLE t (id int PRIMARY KEY, n int)", &[])
        .unwrap();
    a.execute("INSERT INTO t VALUES (1, 1)", &[]).unwrap();
    for in_transaction in [true, false] {
        let mut b = connect(&db);
        let Value::Int(id) = one(&mut b, "SELECT nc_session_id()") else {
            panic!("an embedded session has a number");
        };
        if in_transaction {
            b.execute("BEGIN", &[]).unwrap();
            b.execute("UPDATE t SET n = 2 WHERE id = 1", &[]).unwrap();
        }
        let end = format!("SELECT nc_end_session({id})");
        assert_eq!(one(&mut a, &end), Value::Bool(true));
        let t0 = std::time::Instant::now();
        while one(&mut a, "SELECT count(*) FROM nc_catalog.sessions") != Value::Int(1) {
            assert!(t0.elapsed().as_secs() < 10, "it stays: {in_transaction}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // Gone, rolled back; its client is told at its next word.
        assert_eq!(one(&mut a, &end), Value::Bool(false));
        assert_eq!(one(&mut a, "SELECT n FROM t"), Value::Integer(1));
        assert!(b.execute("COMMIT", &[]).is_err());
        assert!(b.execute("SELECT 1", &[]).is_err());
    }
    // One that ends itself has its answer first, an error.
    let mut c = connect(&db);
    let e = c
        .execute("SELECT nc_end_session(nc_session_id())", &[])
        .unwrap_err();
    assert!(e.to_string().contains("ended"), "{e}");
    assert!(c.execute("SELECT 1", &[]).is_err());
    drop(c);
    let t0 = std::time::Instant::now();
    while one(&mut a, "SELECT count(*) FROM nc_catalog.sessions") != Value::Int(1) {
        assert!(t0.elapsed().as_secs() < 10, "it stays");
    }
    db.close().unwrap();
}

#[test]
fn an_idle_session_is_ended_in_the_process() {
    ended_while_idle(client);
}

#[test]
fn an_idle_stepped_session_is_ended() {
    ended_while_idle(stepped);
}
