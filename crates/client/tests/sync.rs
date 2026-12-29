// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! Sync through the driver ([`nucleus_client::sync`]): a device and a
//! server, each a nucleus of its own in this process.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;

use nucleus_client::{Client, Config, Value, sync};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

fn start(seed: u64, history: u64) -> Client {
    let options = Options {
        history,
        ..Options::default()
    };
    let platform = Arc::new(SimPlatform::new(seed));
    let db: Arc<dyn Kv> = Arc::new(Database::open_on(platform, Path::new("/db"), options).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || nucleus_server::serve(listener, db, Default::default()));
    let config = Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    };
    Client::connect(config).unwrap()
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
