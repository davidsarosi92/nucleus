// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What each session runs, seen from another, and stopped from there
//! (gh #69): `nc_catalog.sessions`, `nc_session_id`,
//! `nc_cancel_statement`, `nc_end_session` — who may, and that a
//! cancellation stops the statement it names and no other.

#![cfg(not(target_os = "wasi"))]

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

/// Far longer than any test here waits.
const ENDLESS: &str = "INSERT INTO t SELECT count(*)::int FROM generate_series(1, 100000000000)";

fn start() -> SocketAddr {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        nucleus_server::serve(listener, db, nucleus_server::Config::trust())
    });
    let mut c = connect(addr, "nucleus", "nucleus");
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "CREATE ROLE root LOGIN SUPERUSER",
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE watcher LOGIN",
        "GRANT SELECT, INSERT ON t TO alice, bob",
    ] {
        run(&mut c, sql);
    }
    addr
}

fn connect(addr: SocketAddr, user: &str, database: &str) -> Client {
    Client::connect(Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: user.into(),
        database: database.into(),
        ..Config::default()
    })
    .unwrap()
}

fn run(c: &mut Client, sql: &str) -> Vec<Vec<Value>> {
    c.execute(sql, &[])
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
}

/// The rows as text, cells by `|`, `NULL` as `-`.
fn text(c: &mut Client, sql: &str) -> Vec<String> {
    run(c, sql)
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Null => "-".to_string(),
                    v => v.to_string(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn code<T: std::fmt::Debug>(r: Result<T, nucleus_client::Error>) -> String {
    match r.unwrap_err() {
        nucleus_client::Error::Server(e) => e.code.to_string(),
        e => format!("{e:?}"),
    }
}

fn id(c: &mut Client) -> String {
    text(c, "SELECT nc_session_id()").remove(0)
}

/// `sql`'s only row, once it is `want`.
fn until(c: &mut Client, sql: &str, want: &str) {
    let t0 = Instant::now();
    loop {
        let got = text(c, sql).join("\n");
        if got == want {
            return;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "{sql}: {got}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

type Running = std::thread::JoinHandle<(Client, Result<(), nucleus_client::Error>)>;

/// `c` runs `sql`, seen running by `watching` as session `of`.
fn running(mut c: Client, sql: &'static str, watching: &mut Client, of: &str) -> Running {
    let t = std::thread::spawn(move || {
        let r = c.execute(sql, &[]).map(|_| ());
        (c, r)
    });
    until(
        watching,
        &format!(
            "SELECT state FROM nc_catalog.sessions WHERE id = {of} AND statement LIKE '%100000000000%'"
        ),
        "active",
    );
    t
}

#[test]
fn a_session_shows_what_it_does() {
    let addr = start();
    let mut root = connect(addr, "root", "nucleus");
    let mut a = connect(addr, "alice", "nucleus");
    let mine = id(&mut a);
    let of = |what: &str| format!("SELECT {what} FROM nc_catalog.sessions WHERE id = {mine}");
    let doing = of(
        "state, statement_number, statement, statement_started IS NULL, transaction_started IS NULL, branch, node",
    );
    until(
        &mut root,
        &doing,
        "idle|1|SELECT nc_session_id()|f|t|main|-",
    );
    run(&mut a, "BEGIN");
    until(&mut root, &doing, "in transaction|2|BEGIN|f|f|main|-");
    let began = text(&mut root, &of("transaction_started")).remove(0);
    run(&mut a, "SELECT 7");
    until(&mut root, &doing, "in transaction|3|SELECT 7|f|f|main|-");
    assert_eq!(text(&mut root, &of("transaction_started")), [began]);
    a.execute("SELECT 1 / 0", &[]).unwrap_err();
    until(
        &mut root,
        &doing,
        "failed transaction|4|SELECT 1 / 0|f|f|main|-",
    );
    run(&mut a, "ROLLBACK");
    until(&mut root, &doing, "idle|5|ROLLBACK|f|t|main|-");
    // The one that asks sees itself at it.
    assert_eq!(
        text(
            &mut root,
            "SELECT state, transaction_started = statement_started FROM nc_catalog.sessions \
             WHERE id = nc_session_id()",
        ),
        ["active|t"]
    );
    // A password in a statement is not shown.
    run(&mut root, "ALTER ROLE bob PASSWORD 'hunter2'");
    let mut other = connect(addr, "root", "nucleus");
    assert_eq!(
        text(
            &mut other,
            "SELECT statement FROM nc_catalog.sessions WHERE statement LIKE 'ALTER ROLE%'",
        ),
        ["ALTER ROLE bob PASSWORD '***'"]
    );
}

#[test]
fn others_sessions_are_an_administrators_and_a_monitors() {
    let addr = start();
    let mut root = connect(addr, "root", "nucleus");
    let mut a = connect(addr, "alice", "nucleus");
    let mut b = connect(addr, "bob", "nucleus");
    let mut w = connect(addr, "watcher", "nucleus");
    run(&mut a, "SELECT 'secret of alice'");
    let alice = id(&mut a);
    run(&mut a, "SELECT 'secret of alice'");
    let seen = format!("SELECT statement FROM nc_catalog.sessions WHERE id = {alice}");
    for c in [&mut b, &mut w] {
        assert!(text(c, &seen).is_empty());
        for sql in [
            format!("SELECT nc_cancel_statement({alice})"),
            format!("SELECT nc_end_session({alice})"),
        ] {
            assert_eq!(code(c.execute(&sql, &[])), "42501", "{sql}");
        }
    }
    // alice's other session: her own.
    let mut a2 = connect(addr, "alice", "nucleus");
    assert_eq!(text(&mut a2, &seen), ["SELECT 'secret of alice'"]);
    // A monitoring role sees, and stops nothing.
    run(
        &mut root,
        "ALTER DATABASE nucleus SET monitor_roles = 'watcher'",
    );
    assert_eq!(text(&mut w, &seen), ["SELECT 'secret of alice'"]);
    assert_eq!(
        code(w.execute(&format!("SELECT nc_end_session({alice})"), &[])),
        "42501"
    );
    assert!(text(&mut b, &seen).is_empty());
    // A login shared by two tokens is not one person: each sees the
    // other there, and neither what it runs nor a way to stop it.
    let mut token = |sql: &str| {
        let login = run(&mut root, sql)[0][1].to_string();
        connect(addr, &login, "nucleus")
    };
    let mut one = token("CREATE TOKEN one FOR alice");
    let mut two = token("CREATE TOKEN two FOR alice");
    let mut narrow = token("CREATE TOKEN narrow FOR alice READ ONLY");
    run(&mut one, "SELECT 'secret of one'");
    let first = id(&mut one);
    let theirs = format!("SELECT state, statement FROM nc_catalog.sessions WHERE id = {first}");
    assert_eq!(text(&mut two, &theirs), ["idle|-"]);
    assert_eq!(text(&mut a2, &theirs), ["idle|SELECT nc_session_id()"]);
    let end = format!("SELECT nc_end_session({first})");
    assert_eq!(code(two.execute(&end, &[])), "42501");
    assert_eq!(code(narrow.execute(&end, &[])), "25006");
    assert_eq!(text(&mut a2, &end), ["t"]);
    // No such session, NULL, a number of none.
    assert_eq!(
        text(
            &mut root,
            "SELECT nc_end_session(999999999), nc_cancel_statement(999999999), \
             nc_end_session(NULL), nc_end_session(-1)",
        ),
        ["f|f|-|f"]
    );
    // One that is another node's is said to be.
    let e = root
        .execute("SELECT nc_end_session((3::bigint << 40) + 1)", &[])
        .unwrap_err();
    assert!(e.to_string().contains("node 3"), "{e}");
}

#[test]
fn a_branchs_administrator_is_none_of_the_main_ones() {
    let addr = start();
    let mut root = connect(addr, "root", "nucleus");
    run(&mut root, "CREATE BRANCH dev");
    let mut on_dev = connect(addr, "root", "dev");
    let there = id(&mut on_dev);
    let here = id(&mut root);
    assert_eq!(
        text(
            &mut on_dev,
            "SELECT id, branch FROM nc_catalog.sessions ORDER BY id",
        ),
        [format!("{there}|dev")]
    );
    assert_eq!(
        code(on_dev.execute(&format!("SELECT nc_end_session({here})"), &[])),
        "42501"
    );
    let sees = format!("SELECT branch FROM nc_catalog.sessions WHERE id = {there}");
    assert_eq!(text(&mut root, &sees), ["dev"]);
    assert_eq!(
        text(&mut root, &format!("SELECT nc_end_session({there})")),
        ["t"]
    );
    until(&mut root, &sees, "");
}

#[test]
fn a_statement_is_cancelled_from_another_session() {
    let addr = start();
    let mut root = connect(addr, "root", "nucleus");
    let mut a = connect(addr, "alice", "nucleus");
    let mine = id(&mut a);
    let mut a2 = connect(addr, "alice", "nucleus");
    // By her other session, then by an administrator, the statement named.
    let t = running(a, ENDLESS, &mut a2, &mine);
    assert_eq!(
        text(&mut a2, &format!("SELECT nc_cancel_statement({mine})")),
        ["t"]
    );
    let (mut a, r) = t.join().unwrap();
    assert_eq!(code(r), "57014");
    assert_eq!(text(&mut a, "SELECT count(*) FROM t"), ["0"]);

    let t = running(a, ENDLESS, &mut root, &mine);
    let n = text(
        &mut root,
        &format!("SELECT statement_number FROM nc_catalog.sessions WHERE id = {mine}"),
    )
    .remove(0);
    let before = n.parse::<u64>().unwrap() - 1;
    // Late, for the statement before: nothing is stopped.
    assert_eq!(
        text(
            &mut root,
            &format!("SELECT nc_cancel_statement({mine}, {before})")
        ),
        ["f"]
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(!t.is_finished(), "the statement after it was stopped");
    assert_eq!(
        text(
            &mut root,
            &format!("SELECT nc_cancel_statement({mine}, {n})")
        ),
        ["t"]
    );
    let (mut a, r) = t.join().unwrap();
    assert_eq!(code(r), "57014");
    // Idle: nothing to stop, and the next statement runs.
    assert_eq!(
        text(&mut root, &format!("SELECT nc_cancel_statement({mine})")),
        ["f"]
    );
    run(&mut a, "SELECT 1");
    // In the audit log, by whom.
    assert_eq!(
        text(
            &mut root,
            "SELECT user_name, ok, detail FROM nc_catalog.audit WHERE kind = 'session' ORDER BY seq",
        ),
        [
            format!("alice|t|cancelled statement 2 of session {mine} (alice)"),
            format!("root|t|cancelled statement {n} of session {mine} (alice)"),
        ]
    );
}

#[test]
fn a_session_is_ended_from_another() {
    let addr = start();
    let mut root = connect(addr, "root", "nucleus");
    let gone = |root: &mut Client, id: &str| {
        until(
            root,
            &format!("SELECT count(*) FROM nc_catalog.sessions WHERE id = {id}"),
            "0",
        );
    };
    // Idle in a transaction: rolled back, its client told at its next word.
    let mut a = connect(addr, "alice", "nucleus");
    let mine = id(&mut a);
    run(&mut a, "BEGIN");
    run(&mut a, "INSERT INTO t VALUES (1)");
    let end = format!("SELECT nc_end_session({mine})");
    assert_eq!(text(&mut root, &end), ["t"]);
    gone(&mut root, &mine);
    assert!(a.execute("COMMIT", &[]).is_err());
    assert_eq!(text(&mut root, &end), ["f"]);
    // At a statement: that ends with 57P01, then the connection.
    let mut b = connect(addr, "bob", "nucleus");
    let his = id(&mut b);
    let t = running(b, ENDLESS, &mut root, &his);
    assert_eq!(
        text(&mut root, &format!("SELECT nc_end_session({his})")),
        ["t"]
    );
    let (mut b, r) = t.join().unwrap();
    assert_eq!(code(r), "57P01");
    gone(&mut root, &his);
    assert!(b.execute("SELECT 1", &[]).is_err());
    assert_eq!(text(&mut root, "SELECT count(*) FROM t"), ["0"]);
    assert_eq!(
        text(
            &mut root,
            "SELECT detail FROM nc_catalog.audit WHERE kind = 'session' ORDER BY seq",
        ),
        [
            format!("ended session {mine} (alice)"),
            format!("ended session {his} (bob)"),
        ]
    );
}
