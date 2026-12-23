// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! The pool (`src/pool.rs`), against a server in this process.

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nucleus_client::{Config, Error, Pool, PoolOptions, TxnStatus, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::serve;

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
    std::thread::spawn(move || serve(listener, db, nucleus_server::Config::default()));
    addr
}

fn pool(addr: SocketAddr, max_size: usize) -> Pool {
    let config = Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    };
    Pool::new(
        config,
        PoolOptions {
            max_size,
            timeout: Duration::from_secs(10),
            ..PoolOptions::default()
        },
    )
}

fn code(e: Error) -> String {
    match e {
        Error::Server(e) => e.code,
        e => panic!("{e}"),
    }
}

#[test]
fn a_connection_is_lent_again_left_as_its_login_left_it() {
    let p = pool(start(), 2);
    let first = {
        let mut c = p.get().unwrap();
        c.execute("SET statement_timeout = '5s'", &[]).unwrap();
        c.execute("BEGIN", &[]).unwrap();
        c.session_id()
    };
    let mut c = p.get().unwrap();
    assert_eq!(c.session_id(), first, "the idle connection lent again");
    assert_eq!(c.status(), TxnStatus::Idle, "its transaction rolled back");
    assert_eq!(
        code(c.execute("SHOW statement_timeout", &[]).unwrap_err()),
        "42704"
    );
    drop(c);
    let s = p.stats();
    assert_eq!((s.size, s.idle, s.lent), (1, 1, 0));
}

#[test]
fn a_transaction_commits_or_rolls_back() {
    let p = pool(start(), 4);
    p.execute("CREATE TABLE t (id int PRIMARY KEY)", &[])
        .unwrap();
    p.transaction(|c| c.execute("INSERT INTO t VALUES (1)", &[]).map(|_| ()))
        .unwrap();
    let e = p
        .transaction(|c| {
            c.execute("INSERT INTO t VALUES (2)", &[])?;
            c.execute("SELECT 1/0", &[]).map(|_| ())
        })
        .unwrap_err();
    assert_eq!(code(e), "22012");
    assert_eq!(
        p.rows("SELECT count(*) FROM t", &[]).unwrap()[0][0],
        Value::Int(1)
    );
    // A panic in the transaction: rolled back as its connection goes back.
    let p2 = p.clone();
    let _ = std::thread::spawn(move || {
        p2.transaction(|c| -> Result<(), Error> {
            c.execute("INSERT INTO t VALUES (3)", &[])?;
            panic!("no");
        })
    })
    .join();
    assert_eq!(
        p.rows("SELECT count(*) FROM t", &[]).unwrap()[0][0],
        Value::Int(1)
    );
}

#[test]
fn threads_share_no_more_than_max_size_and_a_wait_times_out() {
    let p = pool(start(), 3);
    p.execute("CREATE TABLE n (n int PRIMARY KEY)", &[])
        .unwrap();
    let most = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|s| {
        for w in 0..8i64 {
            let (p, most) = (p.clone(), most.clone());
            s.spawn(move || {
                for i in 0..25i64 {
                    let mut c = p.get().unwrap();
                    most.fetch_max(p.stats().size, Ordering::Relaxed);
                    c.execute("INSERT INTO n VALUES ($1)", &[Value::Int(w * 100 + i)])
                        .unwrap();
                }
            });
        }
    });
    assert!(most.load(Ordering::Relaxed) <= 3, "{most:?}");
    assert_eq!(
        p.rows("SELECT count(*) FROM n", &[]).unwrap()[0][0],
        Value::Int(200)
    );
    let held: Vec<_> = (0..3).map(|_| p.get().unwrap()).collect();
    assert_eq!(
        code(p.get_timeout(Duration::from_millis(100)).unwrap_err()),
        "53300"
    );
    let p2 = p.clone();
    // A wait without a limit (`Duration::MAX` overflowed the deadline).
    let waiter = std::thread::spawn(move || p2.get_timeout(Duration::MAX).map(|c| c.session_id()));
    std::thread::sleep(Duration::from_millis(50));
    drop(held);
    assert!(
        waiter.join().unwrap().unwrap() > 0,
        "a connection given back ends the wait"
    );
    assert!(p.stats().size <= 3);
    p.close();
    assert_eq!(code(p.get().unwrap_err()), "08003");
}
