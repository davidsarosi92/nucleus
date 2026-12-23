// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A connection's login deadline (`Config::login_timeout`, PLAN.md bug
//! hunt 4): one that says nothing, or a byte at a time, is shut down when
//! it runs out; one logged in is not, however long it idles.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

const LIMIT: Duration = Duration::from_millis(800);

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
    let config = nucleus_server::Config {
        login_timeout: Some(LIMIT),
        ..nucleus_server::Config::default()
    };
    std::thread::spawn(move || nucleus_server::serve(listener, db, config));
    addr
}

/// How long until the server ends `s` (reading it, with a bound).
fn ended_after(s: &mut TcpStream, from: Instant) -> Duration {
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut b = [0u8; 64];
    loop {
        match s.read(&mut b) {
            Ok(0) | Err(_) => return from.elapsed(),
            Ok(_) => {}
        }
    }
}

#[test]
fn a_silent_connection_is_ended_at_its_deadline() {
    let addr = start();
    let t0 = Instant::now();
    let mut silent: Vec<TcpStream> = (0..20).map(|_| TcpStream::connect(addr).unwrap()).collect();
    for s in &mut silent {
        let took = ended_after(s, t0);
        assert!(took >= LIMIT && took < LIMIT * 6, "{took:?}");
    }
}

#[test]
fn a_byte_at_a_time_does_not_hold_it_open() {
    let addr = start();
    let mut s = TcpStream::connect(addr).unwrap();
    let t0 = Instant::now();
    // A Hello's first bytes, one every 100 ms: each read is quick, the
    // login is not.
    let hello = [b'H', 200, 0, 0, 0, 13, 0, 4, 0, 0, 0];
    let mut ended = None;
    for b in hello.iter().cycle().take(100) {
        if s.write_all(&[*b]).is_err() {
            ended = Some(t0.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        s.set_nonblocking(true).unwrap();
        let r = s.read(&mut [0u8; 1]);
        s.set_nonblocking(false).unwrap();
        if matches!(r, Ok(0)) || matches!(&r, Err(e) if e.kind() != std::io::ErrorKind::WouldBlock)
        {
            ended = Some(t0.elapsed());
            break;
        }
    }
    let took = ended.expect("still open after 10 s");
    assert!(took >= LIMIT && took < LIMIT * 6, "{took:?}");
}

#[test]
fn a_logged_in_connection_idles_past_it() {
    let addr = start();
    let mut c = Client::connect(Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    })
    .unwrap();
    std::thread::sleep(LIMIT * 3);
    let rows = c.rows("SELECT 1", &[]).unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
}
