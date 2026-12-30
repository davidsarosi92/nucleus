// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! Sync through the driver ([`nucleus_client::sync`]): a device and a
//! server, each a nucleus of its own in this process.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Error, Value, sync};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

fn serve(seed: u64, history: u64) -> Config {
    let options = Options {
        history,
        ..Options::default()
    };
    let platform = Arc::new(SimPlatform::new(seed));
    let db: Arc<dyn Kv> = Arc::new(Database::open_on(platform, Path::new("/db"), options).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || nucleus_server::serve(listener, db, Default::default()));
    Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    }
}

fn start(seed: u64, history: u64) -> Client {
    Client::connect(serve(seed, history)).unwrap()
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_round_goes_both_ways_and_takes_a_copy_in_parts() {
    let (mut server, mut device) = (start(1, 1_000_000), start(2, 0));
    let run = |c: &mut Client, sql: &str| c.execute(sql, &[]).unwrap().rows;
    run(&mut server, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    run(
        &mut server,
        "INSERT INTO t SELECT g, g FROM generate_series(1, 20) g",
    );
    // (Parts of a few rows, for tests: else a shape past 100,000 is.)
    run(&mut server, "SET sync_changes = 'parts'");
    run(&mut device, "SYNC SHAPE t AS SELECT * FROM t");
    sync::round(&mut device, &mut server, None).unwrap();
    let whole = "SELECT whole FROM nc_catalog.sync_shapes";
    assert_eq!(run(&mut device, whole), [[Value::Bool(true)]]);
    run(&mut device, "UPDATE t SET v = 0 WHERE id = 20");
    assert_eq!(sync::pending(&mut device).unwrap(), 1);
    assert!(sync::settle(&mut device, &mut server, 10).unwrap());
    let all = "SELECT * FROM t ORDER BY id";
    assert_eq!(run(&mut device, all).len(), 20);
    assert_eq!(run(&mut device, all), run(&mut server, all));
}

/// A `SYNC` that waits, and a live query's `CHANGES`, end with `57014` as
/// they are cancelled — at once, not at their next look — or as another
/// session cancels them; the session goes on, its next round as well.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_waiting_round_is_cancelled() {
    let config = serve(1, 1_000_000);
    let mut c = Client::connect(config.clone()).unwrap();
    let mut other = Client::connect(config).unwrap();
    let run = |c: &mut Client, sql: &str| c.execute(sql, &[]).unwrap().rows;
    run(&mut c, "CREATE TABLE t (id int PRIMARY KEY)");
    run(&mut c, "SUBSCRIBE w AS SELECT id FROM t");
    let ask = |position: &str, wait: u32| {
        Value::Text(format!(
            r#"{{"shapes": [{{"name": "t", "query": "SELECT id FROM t"{position}}}], "wait": {wait}}}"#
        ))
    };
    let answer = |c: &mut Client, position: &str, wait: u32| match c
        .rows("SYNC $1", &[ask(position, wait)])
        .unwrap()
        .remove(0)
        .remove(0)
    {
        Value::Json(a) => a,
        other => panic!("{other:?}"),
    };
    let first = answer(&mut c, "", 0);
    let at = first.split("\"position\": ").nth(1).unwrap();
    let at = at.split([',', '}']).next().unwrap();
    let at = format!(", \"position\": {at}");
    let me = run(&mut c, "SELECT nc_session_id()").remove(0).remove(0);
    let sync = ("SYNC $1", vec![ask(&at, 60_000)]);
    let changes = ("CHANGES w WAIT 60000", vec![]);
    let mut late = Vec::new();
    for (sql, params) in [&sync, &changes] {
        for _ in 0..5 {
            let token = c.cancel_token().unwrap();
            let t = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let at = Instant::now();
                assert!(token.cancel().unwrap());
                at
            });
            match c.execute(sql, params) {
                Err(Error::Server(e)) => assert_eq!(e.code, "57014", "{sql}"),
                other => panic!("{sql}: {other:?}"),
            }
            let ended = Instant::now();
            late.push(ended.saturating_duration_since(t.join().unwrap()));
        }
        // By the statement that another session names.
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                let sql = "SELECT nc_cancel_statement($1)";
                other.execute(sql, std::slice::from_ref(&me)).unwrap();
            });
            let started = Instant::now();
            assert!(c.execute(sql, params).is_err(), "{sql}");
            assert!(started.elapsed() < Duration::from_secs(20), "{sql}");
        });
    }
    // (Looked at once a second, half of them would come later than this.)
    late.sort();
    assert!(
        late[late.len() / 2] < Duration::from_millis(250),
        "{late:?}"
    );
    // The next round takes what came since.
    run(&mut other, "INSERT INTO t VALUES (7)");
    let next = answer(&mut c, &at, 60_000);
    assert!(next.contains(r#"[1, {"id": 7}]"#), "{next}");
    assert_eq!(run(&mut c, "CHANGES w WAIT 60000").len(), 1);
}
