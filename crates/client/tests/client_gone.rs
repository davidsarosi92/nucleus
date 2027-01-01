// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client that goes away while its statement runs (`Config::client_check`,
//! gh #68): the statement is stopped, its write is not there, its session
//! ends; one that stays is left alone, however long its statement.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

const EVERY: Duration = Duration::from_millis(100);

/// Far longer than any test here waits.
const ENDLESS: &str = "INSERT INTO t SELECT count(*)::int FROM generate_series(1, 100000000000)";

fn start(client_check: Option<Duration>) -> SocketAddr {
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
    let config = nucleus_server::Config {
        client_check,
        ..nucleus_server::Config::default()
    };
    std::thread::spawn(move || nucleus_server::serve(listener, db, config));
    connect(addr)
        .execute("CREATE TABLE t (id INT PRIMARY KEY)", &[])
        .unwrap();
    addr
}

fn connect(addr: SocketAddr) -> Client {
    Client::connect(Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    })
    .unwrap()
}

/// A client's way to `addr` that can be cut as a killed client's is: the
/// server's end closed, after the bytes sent on `Sender` (what the client
/// sent and the server has not read).
fn through(addr: SocketAddr) -> (SocketAddr, Sender<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let (cut, was_cut) = channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let server = TcpStream::connect(addr).unwrap();
        for (mut from, mut to) in [
            (client.try_clone().unwrap(), server.try_clone().unwrap()),
            (server.try_clone().unwrap(), client.try_clone().unwrap()),
        ] {
            std::thread::spawn(move || {
                let mut b = [0; 4096];
                while let Ok(n @ 1..) = from.read(&mut b) {
                    if to.write_all(&b[..n]).is_err() {
                        break;
                    }
                }
            });
        }
        if let Ok(last) = was_cut.recv() {
            (&server).write_all(&last).unwrap();
            let _ = server.shutdown(Shutdown::Both);
            let _ = client.shutdown(Shutdown::Both);
        }
    });
    (at, cut)
}

fn int(c: &mut Client, sql: &str) -> i64 {
    match c.execute(sql, &[]).unwrap().rows[0][0] {
        Value::Integer(n) => n.into(),
        Value::Int(n) => n,
        ref v => panic!("{v:?}"),
    }
}

const SESSIONS: &str = "SELECT count(*) FROM nc_catalog.sessions";

/// Until `c`'s is the only session.
fn alone_within(c: &mut Client, within: Duration) -> bool {
    let t0 = Instant::now();
    while int(c, SESSIONS) != 1 {
        if t0.elapsed() > within {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// `before`, then a statement without end whose client is cut off, with
/// `unread` still on the socket: it stops, and nothing of it is kept.
fn cut_off(before: &[&str], unread: &[u8]) {
    let addr = start(Some(EVERY));
    let mut watching = connect(addr);
    let (at, cut) = through(addr);
    let mut c = connect(at);
    for sql in before {
        c.execute(sql, &[]).unwrap();
    }
    let running = std::thread::spawn(move || c.execute(ENDLESS, &[]).map(|_| ()));
    std::thread::sleep(EVERY * 5);
    assert_eq!(
        int(&mut watching, SESSIONS),
        2,
        "it runs while its client is there"
    );
    cut.send(unread.to_vec()).unwrap();
    assert!(running.join().unwrap().is_err());
    assert!(
        alone_within(&mut watching, Duration::from_secs(20)),
        "the statement goes on without its client"
    );
    assert_eq!(int(&mut watching, "SELECT count(*) FROM t"), 0);
}

#[test]
fn a_statement_stops_when_its_client_is_gone() {
    cut_off(&[], b"");
}

#[test]
fn a_transaction_is_rolled_back_when_its_client_is_gone() {
    cut_off(&["BEGIN", "INSERT INTO t VALUES (7)"], b"");
}

/// What the client had sent after it: neither hides the close, nor runs.
#[test]
fn requests_sent_after_it_do_not_run() {
    let sql = b"INSERT INTO t VALUES (9)";
    let mut body = (sql.len() as u32).to_le_bytes().to_vec();
    body.extend_from_slice(sql);
    body.extend_from_slice(&[0; 7]); // typed, fetched whole, no parameters
    let next = nucleus_wire::frame(nucleus_wire::kind::QUERY, &body);
    cut_off(&[], &next);
}

/// A device whose connection breaks while its `SYNC` runs: nothing is
/// recorded of it, and its writes apply when it sends them again (gh #89).
#[test]
fn a_devices_writes_are_not_refused_when_it_is_gone() {
    let addr = start(Some(EVERY));
    let mut watching = connect(addr);
    for sql in [
        "CREATE TABLE slow (id INT PRIMARY KEY)",
        "INSERT INTO slow VALUES (1)",
        "CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF NEW.id = 2 AND EXISTS (SELECT 1 FROM slow) THEN \
         PERFORM count(*) FROM generate_series(1, 100000000000); END IF; \
         RETURN NEW; END $$",
        "CREATE TRIGGER w BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION wait()",
    ] {
        watching.execute(sql, &[]).unwrap();
    }
    let writes: Vec<String> = (1..=3)
        .map(|n| {
            format!(
                r#"{{"seq": {n}, "table": "t", "op": "insert", "key": {{"id": {n}}}, "after": {{"id": {n}}}}}"#
            )
        })
        .collect();
    let request = [Value::Text(format!(
        r#"{{"device": "d", "acked": 0, "clock": 1, "shapes": [{{"name": "t", "query": "SELECT id FROM t"}}], "writes": [{}]}}"#,
        writes.join(", ")
    ))];
    let (at, cut) = through(addr);
    let mut c = connect(at);
    let again = request.clone();
    let running = std::thread::spawn(move || c.execute("SYNC $1", &request).map(|_| ()));
    std::thread::sleep(EVERY * 5);
    cut.send(Vec::new()).unwrap();
    assert!(running.join().unwrap().is_err());
    assert!(alone_within(&mut watching, Duration::from_secs(20)));
    assert_eq!(int(&mut watching, "SELECT count(*) FROM t"), 0);
    watching.execute("DELETE FROM slow", &[]).unwrap();
    match &connect(addr).execute("SYNC $1", &again).unwrap().rows[0][0] {
        Value::Json(a) => {
            assert!(!a.contains("refused"), "{a}");
            assert_eq!(a.matches(r#""outcome": "applied""#).count(), 3, "{a}");
        }
        v => panic!("{v:?}"),
    }
    assert_eq!(int(&mut watching, "SELECT count(*) FROM t"), 3);
}

#[test]
fn a_client_that_stays_is_left_alone() {
    let addr = start(Some(Duration::from_millis(5)));
    let mut c = connect(addr);
    let t0 = Instant::now();
    let mut n = 1_000_000;
    // Long enough for many looks, on any machine.
    while t0.elapsed() < Duration::from_secs(1) {
        let sql = format!("SELECT count(*) FROM generate_series(1, {n})");
        assert_eq!(int(&mut c, &sql), n);
        n *= 2;
    }
    // Idle, and on again.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(int(&mut c, "SELECT 1"), 1);
}

#[test]
fn without_the_check_a_statement_goes_on() {
    let addr = start(None);
    let mut watching = connect(addr);
    let (at, cut) = through(addr);
    let mut c = connect(at);
    let running = std::thread::spawn(move || {
        c.execute(
            "INSERT INTO t SELECT count(*)::int FROM generate_series(1, 20000000)",
            &[],
        )
        .map(|_| ())
    });
    std::thread::sleep(Duration::from_millis(100));
    cut.send(Vec::new()).unwrap();
    let _ = running.join().unwrap();
    assert!(alone_within(&mut watching, Duration::from_secs(120)));
    assert_eq!(int(&mut watching, "SELECT count(*) FROM t"), 1);
}

#[cfg(unix)]
#[test]
fn a_unix_sockets_client_is_looked_for_too() {
    use std::os::unix::net::{UnixListener, UnixStream};
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let dir = std::env::temp_dir().join(format!("nc-gone-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let config = nucleus_server::Config {
        client_check: Some(EVERY),
        ..nucleus_server::Config::default()
    };
    std::thread::spawn(move || nucleus_server::serve_local(listener, db, config));
    let open = |path: &Path| {
        Client::connect(Config {
            host: path.to_str().unwrap().into(),
            ..Config::default()
        })
        .unwrap()
    };
    let mut watching = open(&path);
    watching
        .execute("CREATE TABLE t (id INT PRIMARY KEY)", &[])
        .unwrap();
    // A socket between, to cut.
    let between = dir.join("b");
    let _ = std::fs::remove_file(&between);
    let l = UnixListener::bind(&between).unwrap();
    let (tell, told) = channel();
    std::thread::spawn(move || {
        let (client, _) = l.accept().unwrap();
        let server = UnixStream::connect(&path).unwrap();
        tell.send(server.try_clone().unwrap()).unwrap();
        for (mut from, mut to) in [
            (client.try_clone().unwrap(), server.try_clone().unwrap()),
            (server, client),
        ] {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Both);
            });
        }
    });
    let mut c = open(&between);
    let cut = told.recv().unwrap();
    let running = std::thread::spawn(move || c.execute(ENDLESS, &[]).map(|_| ()));
    std::thread::sleep(EVERY * 5);
    cut.shutdown(Shutdown::Both).unwrap();
    assert!(running.join().unwrap().is_err());
    assert!(alone_within(&mut watching, Duration::from_secs(20)));
    let _ = std::fs::remove_dir_all(&dir);
}
