// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `nucleus` connector against a real nucleus server, started in this
//! process on a free port, read by a local session with the connector
//! registered.  Every wait is bounded.

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;

use nucleus_client::{Client, Config};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::secrets::{StaticKey, set_keyring};
use nucleus_sql::ext::{Error, Output, Registry, Session, Value};

/// A nucleus server on a free port of 127.0.0.1 (user and password
/// `nucleus`).
fn server() -> SocketAddr {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/remote"),
            Options::default(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        nucleus_server::serve(listener, db, nucleus_server::Config::default())
    });
    addr
}

fn remote(addr: SocketAddr) -> Client {
    Client::connect(Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        read_timeout: Some(std::time::Duration::from_secs(60)),
        ..Config::default()
    })
    .unwrap()
}

/// A local session with the `nucleus` connector.
fn session() -> Session {
    set_keyring(Some(Arc::new(StaticKey([3; 32]))));
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(nucleus_ncp_fdw::Nucleus::new(None)))
        .unwrap();
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(2)),
            Path::new("/local"),
            Options::default(),
        )
        .unwrap(),
    );
    Session::with_registry(db, Arc::new(r))
}

fn values(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
    {
        Some(Output::Rows { rows, .. }) => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    values(s, sql)
        .iter()
        .map(|r| r.iter().map(|v| v.render()).collect())
        .collect()
}

fn fails(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql) {
        Err(e) => e,
        Ok(out) => panic!("{sql}: {out:?}"),
    }
}

fn plan(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}")).concat().join("\n")
}

/// Every column type nucleus has, in one table.
const EVERY_TYPE: &str = "CREATE TABLE every (
    id integer PRIMARY KEY, b boolean, i2 smallint, i8 bigint, r real, f double precision,
    t text, vc varchar(10), c char(5), by bytea, n numeric(12,3), d date, tm time,
    ts timestamp, tz timestamptz, iv interval, ip inet, net cidr, ints integer[], texts text[],
    u uuid, j json, v vector(3), sv sparsevec(5), m mood)";

const EVERY_ROW: &str = "INSERT INTO every VALUES
    (1, true, -2, 9000000000, 1.5, -0.125, 'héllo ''q''', 'short', 'ab', '\\x00ff10', -12.345,
     '2026-03-01', '23:59:59.5', '2026-03-01 10:11:12.000013', '2026-03-01 10:11:12+02',
     '1 mon 2 days 00:00:03', '10.1.2.3/8', '192.168.0.0/16', ARRAY[1, NULL, 3], ARRAY['a', 'b c'],
     'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{\"k\": [1, 2]}', '[1, 2.5, -3]', '{1:0.5,4:2}/5', 'ok'),
    (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
     NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)";

#[test]
fn another_nucleus() {
    let addr = server();
    let port = addr.port();
    let mut c = remote(addr);
    c.execute(
        "CREATE TABLE orders (id bigint PRIMARY KEY, customer text, total numeric(10,2), placed date, note text)",
        &[],
    )
    .unwrap();
    c.execute(
        "INSERT INTO orders SELECT g, 'c' || (g % 7), g * 2.5, date '2026-01-01' + g::int, \
         CASE WHEN g % 10 = 0 THEN NULL ELSE 'n' || g END FROM generate_series(1, 2500) g",
        &[],
    )
    .unwrap();
    for sql in [
        "CREATE SCHEMA archive",
        "CREATE TABLE archive.orders (id bigint PRIMARY KEY, note text)",
        "INSERT INTO archive.orders VALUES (-1, 'old')",
        "CREATE VIEW archive.notes AS SELECT note, id FROM archive.orders",
    ] {
        c.execute(sql, &[]).unwrap();
    }
    c.execute("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')", &[])
        .unwrap();
    c.execute(EVERY_TYPE, &[]).unwrap();
    c.execute(EVERY_ROW, &[]).unwrap();
    c.execute("CREATE TABLE \"Mixed Case\" (\"Key\" integer, v text)", &[])
        .unwrap();
    c.execute(
        "INSERT INTO \"Mixed Case\" VALUES (1, 'b'), (2, 'B'), (3, 'a')",
        &[],
    )
    .unwrap();
    c.execute("CREATE TABLE nums (k integer)", &[]).unwrap();
    c.execute(
        "INSERT INTO nums SELECT g FROM generate_series(1, 20) g",
        &[],
    )
    .unwrap();

    let mut s = session();
    s.execute(&format!(
        "CREATE SERVER hq FOREIGN DATA WRAPPER nucleus OPTIONS (host '127.0.0.1', tls 'off', port '{port}', fetch_size '100')"
    ))
    .unwrap();
    // An option it does not take: refused.
    let e = fails(
        &mut s,
        "CREATE SERVER other FOREIGN DATA WRAPPER nucleus OPTIONS (host 'h', sslmode 'require')",
    );
    assert_eq!(e.code, "22023", "{e}");
    s.execute("CREATE SECRET hq_pw VALUE 'nucleus'").unwrap();
    s.execute("CREATE USER MAPPING FOR PUBLIC SERVER hq OPTIONS (user 'nucleus', secret 'hq_pw')")
        .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA public FROM SERVER hq INTO public")
        .unwrap();

    // Another schema of the remote's, its table of a name there is twice.
    s.execute("CREATE SCHEMA remote").unwrap();
    s.execute("IMPORT FOREIGN SCHEMA archive FROM SERVER hq INTO remote")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT * FROM remote.orders"),
        vec![vec!["-1", "old"]]
    );
    // Its views are imported too.
    assert_eq!(
        rows(&mut s, "SELECT * FROM remote.notes"),
        vec![vec!["old", "-1"]]
    );
    let e = fails(
        &mut s,
        "IMPORT FOREIGN SCHEMA nowhere FROM SERVER hq INTO remote",
    );
    assert_eq!(e.code, "3F000", "{e}");

    // Every row, over 25 batches, its values typed.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(total), min(placed), count(note) FROM orders"
        ),
        vec![vec!["2500", "7815625.00", "2026-01-02", "2250"]]
    );

    // Every type round-trips: the foreign table's rows are the rows of
    // the same table made here (the enum, imported as text, by its label).
    s.execute("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')")
        .unwrap();
    s.execute(&EVERY_TYPE.replace("CREATE TABLE every", "CREATE TABLE here"))
        .unwrap();
    s.execute(&EVERY_ROW.replace("INSERT INTO every", "INSERT INTO here"))
        .unwrap();
    let there = values(&mut s, "SELECT * FROM every ORDER BY id");
    let here = values(&mut s, "SELECT * FROM here ORDER BY id");
    assert_eq!(there.len(), 2);
    for (a, b) in there.iter().zip(&here) {
        let n = a.len();
        assert_eq!(a[..n - 1], b[..n - 1]);
        assert_eq!(a[n - 1].render(), b[n - 1].render());
    }
    // Conditions on each kind of value, sent as parameters.
    for cond in [
        "b = true",
        "i2 = -2",
        "i8 > 8000000000",
        "r = 1.5",
        "f < 0",
        "t LIKE 'h%'",
        "vc = 'short'",
        "c = 'ab'",
        "by = '\\x00ff10'",
        "n = -12.345",
        "d = '2026-03-01'",
        "tm > '23:00'",
        "ts = '2026-03-01 10:11:12.000013'",
        "tz = '2026-03-01 08:11:12+00'",
        "iv = '1 mon 2 days 3 seconds'",
        "ip = '10.1.2.3/8'",
        "net = '192.168.0.0/16'",
        "u = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'",
        "m = 'ok'",
        "m IN ('happy', 'ok')",
        "j IS NOT NULL",
        "v IS NOT NULL",
    ] {
        let q = format!("SELECT id FROM every WHERE {cond}");
        assert_eq!(rows(&mut s, &q), vec![vec!["1"]], "{q}");
        let p = plan(&mut s, &q);
        assert!(p.contains("Sent:") && !p.contains("Filter:"), "{q}: {p}");
    }

    // Conditions sent (EXPLAIN shows them), the answer as nucleus's own.
    let q = "SELECT id, customer FROM orders WHERE id BETWEEN 10 AND 12 AND customer <> 'c3' ORDER BY id";
    assert_eq!(rows(&mut s, q), vec![vec!["11", "c4"], vec!["12", "c5"]]);
    let p = plan(&mut s, q);
    assert!(
        p.contains("Foreign Scan on orders using nucleus Sent:"),
        "{p}"
    );
    assert!(!p.contains("Filter:"), "{p}");
    // A limit with exact conditions: sent.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (SELECT id FROM orders WHERE placed >= '2026-06-01' LIMIT 5) t"
        ),
        vec![vec!["5"]]
    );
    let p = plan(
        &mut s,
        "SELECT id FROM orders WHERE placed >= '2026-06-01' LIMIT 5",
    );
    assert!(p.contains("Limit Sent: 5"), "{p}");
    assert_eq!(
        rows(&mut s, "SELECT id FROM orders ORDER BY id LIMIT 3"),
        vec![vec!["1"], vec!["2"], vec!["3"]]
    );
    // A top-n sent whole (the same engine there): ORDER BY … LIMIT.
    let q = "SELECT id, customer FROM orders ORDER BY customer DESC, total LIMIT 3 OFFSET 2";
    let p = plan(&mut s, q);
    assert!(
        p.contains("Order Sent: customer DESC, total Limit Sent: 5"),
        "{p}"
    );
    assert_eq!(
        rows(&mut s, q),
        vec![vec!["20", "c6"], vec!["27", "c6"], vec!["34", "c6"]]
    );
    // Only some columns read: the others are not asked for.
    assert_eq!(
        rows(&mut s, "SELECT note FROM orders WHERE id = 7"),
        vec![vec!["n7"]]
    );
    // Many conditions together, an IN list among them.
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM orders WHERE id IN (3, 70, 700, 7000) AND note IS NULL AND customer LIKE 'c%'"
        ),
        vec![vec!["70"], vec!["700"]]
    );
    // Quoted names; text ranges by bytes.
    assert_eq!(
        rows(
            &mut s,
            "SELECT \"Key\" FROM \"Mixed Case\" WHERE v < 'a' ORDER BY 1"
        ),
        vec![vec!["2"]]
    );
    // A column declared as another type than the remote one: compared as
    // declared (text order: '1', '10' … '19').
    s.execute("CREATE FOREIGN TABLE nums_as_text (k text) SERVER hq OPTIONS (table_name 'nums')")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM nums_as_text WHERE k < '2'"),
        vec![vec!["11"]]
    );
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
    // More local keys than an IN takes (§M24.5 Y9): their range and a
    // Bloom filter of them, tested there by bloom_contains — the remote
    // returns the rows that join (and the filter's few others), not all.
    s.execute("CREATE TABLE picked (id bigint)").unwrap();
    s.execute("INSERT INTO picked SELECT g * 2 FROM generate_series(1, 1500) g")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(o.total) FROM picked p JOIN orders o ON o.id = p.id"
        ),
        vec![vec!["1250", "3909375.00"]]
    );
    s.execute(
        "CREATE FOREIGN TABLE their_statements SERVER hq OPTIONS (schema_name 'nc_catalog', table_name 'statements')",
    )
    .unwrap();
    let sent = rows(
        &mut s,
        "SELECT rows_returned FROM their_statements WHERE query LIKE '%bloom' || '_contains($%\"id\")%'",
    );
    assert_eq!(sent.len(), 1, "{sent:?}");
    let n: i64 = sent[0][0].parse().unwrap();
    assert!((1250..1400).contains(&n), "{n} rows came back");
    // A table made by naming it: its columns asked of the remote catalog.
    s.execute("CREATE FOREIGN TABLE o2 SERVER hq OPTIONS (table_name 'orders')")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM o2 WHERE note IS NULL"),
        vec![vec!["250"]]
    );
    // A schema named; a remote catalog view read (its columns by a
    // statement's result).
    s.execute("CREATE FOREIGN TABLE o3 SERVER hq OPTIONS (table 'public.orders')")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), min(total) FROM o3 WHERE total > 6000 AND id < 2450"
        ),
        vec![vec!["49", "6002.50"]]
    );
    s.execute(
        "CREATE FOREIGN TABLE their_tables SERVER hq OPTIONS (schema_name 'nc_catalog', table_name 'tables')",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM their_tables WHERE name IN ('orders', 'every') AND schema_name = 'public'"
        ),
        vec![vec!["2"]]
    );
    // A remote error keeps its SQLSTATE.
    s.execute("CREATE FOREIGN TABLE gone (x int) SERVER hq OPTIONS (table_name 'nosuch')")
        .unwrap();
    assert_eq!(fails(&mut s, "SELECT * FROM gone").code, "42P01");

    // A wrong password: the remote's SQLSTATE.
    s.execute("CREATE SECRET bad_pw VALUE 'nope'").unwrap();
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER hq OPTIONS (SET secret 'bad_pw')")
        .unwrap();
    let e = fails(&mut s, "SELECT count(*) FROM orders");
    assert_eq!(e.code, "28P01", "{e}");
    s.execute("ALTER USER MAPPING FOR PUBLIC SERVER hq OPTIONS (SET secret 'hq_pw')")
        .unwrap();

    // A role other than an administrator: 127.0.0.1 only when listed.
    s.execute("CREATE ROLE analyst LOGIN").unwrap();
    s.execute("GRANT SELECT ON orders TO analyst").unwrap();
    s.execute("SET ROLE analyst").unwrap();
    let e = fails(&mut s, "SELECT count(*) FROM orders");
    assert_eq!(e.code, "42501", "{e}");
    s.execute("RESET ROLE").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_urls = 'nucleus://127.0.0.1:{port}/nucleus'"
    ))
    .unwrap();
    s.execute("SET ROLE analyst").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM orders"),
        vec![vec!["2500"]]
    );
    s.execute("RESET ROLE").unwrap();
    c.close().unwrap();
}

#[test]
fn a_silent_server_is_given_up() {
    // Connections are taken (the backlog) but never answered.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut s = session();
    s.execute(&format!(
        "CREATE SERVER mute FOREIGN DATA WRAPPER nucleus OPTIONS (host '127.0.0.1', tls 'off', port '{port}')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE t (x int) SERVER mute OPTIONS (table_name 't')")
        .unwrap();
    s.execute("SET statement_timeout = 300").unwrap();
    let started = std::time::Instant::now();
    let e = fails(&mut s, "SELECT * FROM t");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(["08006", "57014"].contains(&e.code), "{e}");
    drop(listener);
}

/// A login goes where its server says (PLAN.md §M30 A13): a role that may
/// use a server cannot make a table, a mapping or an attachment of it that
/// sends another's login elsewhere — nor will one made before be read, an
/// administrator least of all.
#[test]
fn a_login_is_not_sent_elsewhere() {
    let (addr, elsewhere) = (server(), TcpListener::bind("127.0.0.1:0").unwrap());
    let away = elsewhere.local_addr().unwrap().port();
    elsewhere.set_nonblocking(true).unwrap();
    remote(addr).execute("CREATE TABLE t (x int)", &[]).unwrap();
    let mut s = session();
    let port = addr.port();
    for sql in [
        &format!("ALTER DATABASE nucleus SET external_urls = 'nucleus://127.0.0.1:{port}'"),
        "CREATE SECRET pw VALUE 'nucleus'",
        &format!(
            "CREATE SERVER hq FOREIGN DATA WRAPPER nucleus \
             OPTIONS (host '127.0.0.1', port '{port}', tls 'off')"
        ),
        "CREATE USER MAPPING FOR PUBLIC SERVER hq OPTIONS (user 'nucleus', secret 'pw')",
        "CREATE ROLE bob LOGIN",
        "GRANT USAGE ON FOREIGN SERVER hq TO bob",
        "GRANT CREATE ON SCHEMA public TO bob",
        "SET ROLE bob",
        "CREATE FOREIGN TABLE t (x int) SERVER hq OPTIONS (table_name 't')",
    ] {
        s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert!(rows(&mut s, "SELECT * FROM t").is_empty());
    for sql in [
        &format!(
            "CREATE FOREIGN TABLE u (x int) SERVER hq OPTIONS (table_name 't', port '{away}')"
        ),
        "CREATE FOREIGN TABLE u (x int) SERVER hq OPTIONS (table_name 't', host 'localhost')",
        "CREATE FOREIGN TABLE u SERVER hq OPTIONS (table_name 't', tls 'on')",
        &format!("ATTACH SERVER hq AS far OPTIONS (port '{away}')"),
        &format!("IMPORT FOREIGN SCHEMA public FROM SERVER hq INTO public OPTIONS (port '{away}')"),
        "CREATE USER MAPPING FOR bob SERVER hq OPTIONS (user 'bob', host 'localhost')",
    ] {
        let e = fails(&mut s, sql);
        assert_eq!(e.code, "42501", "{sql}: {e}");
    }
    // An administrator's too: the server is altered, not gone round.
    s.execute("RESET ROLE").unwrap();
    let e = fails(
        &mut s,
        "CREATE FOREIGN TABLE u (x int) SERVER hq OPTIONS (table_name 't', host 'localhost')",
    );
    assert_eq!(e.code, "42501", "{e}");
    // One that was made while the server said so, and says so no more.
    s.execute(&format!(
        "CREATE FOREIGN TABLE old (x int) SERVER hq OPTIONS (table_name 't', port '{port}'); \
         ALTER SERVER hq OPTIONS (SET port '{away}')"
    ))
    .unwrap();
    let e = fails(&mut s, "SELECT * FROM old");
    assert_eq!(e.code, "42501", "{e}");
    assert!(elsewhere.accept().is_err(), "somebody called");
}

/// A link tried from here (PLAN.md §M30 A12): whether the other answers,
/// or where it failed; as the role that asks.
#[test]
fn a_link_tried() {
    let addr = server();
    let port = addr.port();
    // One that takes connections and says nothing, one that is not there,
    // one that speaks something else.
    let mute = TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = other.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in other.incoming() {
            let mut c = c.unwrap();
            let _ = std::io::Write::write_all(&mut c, b"HTTP/1.1 400 Bad Request\r\n\r\n");
            // (What it was sent is read, till the other goes: closed with
            // some of it unread, a socket is reset and the answer lost.)
            let _ = c.shutdown(std::net::Shutdown::Write);
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let _ = std::io::copy(&mut c, &mut std::io::sink());
        }
    });
    let mut s = session();
    let silent = mute.local_addr().unwrap().port();
    let new = |name: &str, host: &str, port: u16| {
        format!(
            "CREATE SERVER {name} FOREIGN DATA WRAPPER nucleus OPTIONS (host '{host}', \
             port '{port}', tls 'off', connect_timeout '1');
             CREATE USER MAPPING FOR PUBLIC SERVER {name} OPTIONS (user 'nucleus', secret 'pw')"
        )
    };
    for sql in [
        "CREATE SECRET pw VALUE 'nucleus'; CREATE SECRET bad VALUE 'wrong'; CREATE ROLE bob LOGIN",
        &new("hq", "127.0.0.1", port),
        &new("gone", "127.0.0.1", gone),
        &new("silent", "127.0.0.1", silent),
        &new("web", "127.0.0.1", web),
        "CREATE USER MAPPING FOR bob SERVER hq OPTIONS (user 'nucleus', secret 'bad')",
        "GRANT USAGE ON FOREIGN SERVER hq, gone TO bob",
        // (Checked where it is encrypted: this session has no TLS.)
        "CREATE SERVER sealed FOREIGN DATA WRAPPER nucleus OPTIONS (host '127.0.0.1')",
    ] {
        s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let started = std::time::Instant::now();
    let all = "SELECT f.name, t.reached, t.failed_at, t.time_ms IS NOT NULL, t.tls \
               FROM nc_catalog.foreign_servers f, nc_try_server(f.name) t ORDER BY f.name";
    assert_eq!(
        rows(&mut s, all),
        [
            ["gone", "f", "network", "t", "f"],
            ["hq", "t", "NULL", "t", "f"],
            ["sealed", "f", "refused", "f", "t"],
            ["silent", "f", "protocol", "t", "f"],
            ["web", "f", "protocol", "t", "f"],
        ]
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let one = rows(&mut s, "SELECT address, release FROM nc_try_server('hq')");
    assert_eq!(one[0][0], format!("nucleus://127.0.0.1:{port}/nucleus"));
    assert!(one[0][1].contains('.'), "{one:?}");
    assert_eq!(
        fails(&mut s, "SELECT * FROM nc_try_server('nope')").code,
        "42704"
    );

    // An address: what it is, without a login.
    let mut ask = |what: String| {
        rows(
            &mut s,
            &format!("SELECT reached, failed_at, tls FROM nc_try_address('{what}')"),
        )
        .remove(0)
    };
    assert_eq!(ask(format!("127.0.0.1:{port}")), ["t", "NULL", "f"]);
    assert_eq!(ask(format!("127.0.0.1:{gone}")), ["f", "network", "NULL"]);
    assert_eq!(ask(format!("127.0.0.1:{web}")), ["f", "protocol", "NULL"]);
    assert_eq!(
        fails(&mut s, "SELECT * FROM nc_try_address('a b')").code,
        "22023"
    );

    // Another role: with its own mapping, where the administrator lets it
    // go, and nowhere else.
    s.execute("SET ROLE bob").unwrap();
    let of = |s: &mut Session, name: &str| {
        rows(
            s,
            &format!("SELECT failed_at, code FROM nc_try_server('{name}')"),
        )
        .remove(0)
    };
    assert_eq!(of(&mut s, "hq"), ["refused", "42501"]);
    assert_eq!(
        fails(&mut s, "SELECT * FROM nc_try_server('web')").code,
        "42501"
    );
    let e = fails(
        &mut s,
        &format!("SELECT * FROM nc_try_address('127.0.0.1:{port}')"),
    );
    assert_eq!(e.code, "42501");
    s.execute(&format!(
        "RESET ROLE; ALTER DATABASE nucleus SET external_urls = 'nucleus://127.0.0.1:{port}'; SET ROLE bob"
    ))
    .unwrap();
    assert_eq!(of(&mut s, "hq"), ["login", "28P01"]);
    // A routine that may not reach so far.
    s.execute(
        "RESET ROLE; CREATE FUNCTION near() RETURNS boolean LANGUAGE sql REACH server \
         AS 'SELECT reached FROM nc_try_server(''hq'')'",
    )
    .unwrap();
    assert_eq!(fails(&mut s, "SELECT near()").code, "2F004");
    drop(mute);
}
