// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A page's session ended from another one (gh #69): let go at once, its
//! transaction with it, and the page logged out.

#![cfg(not(target_os = "wasi"))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;

use nucleus_console::Console;
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::{Config, serve_front_end};
use nucleus_sql::ext::Session;

fn post(addr: SocketAddr, path: &str, cookie: &str, body: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nX-Nucleus-Console: 1\r\nConnection: close\r\n\
         Cookie: {cookie}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn a_page_whose_session_was_ended_is_logged_out() {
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
    let kv = Arc::clone(&db);
    std::thread::spawn(move || {
        serve_front_end(Arc::new(Console::new()), listener, kv, Config::trust())
    });
    let r = post(addr, "/api/login", "", r#"{"user": "nucleus"}"#);
    let at = r.find("nucleus_console=").expect(&r);
    let cookie = r[at..].split(';').next().unwrap().to_string();
    let r = post(addr, "/api/query", &cookie, r#"{"sql": "BEGIN; SELECT 1"}"#);
    assert!(r.contains("in transaction"), "{r}");
    let mut admin = Session::new(db);
    admin
        .execute(
            "SELECT nc_end_session(id) FROM nc_catalog.sessions WHERE state = 'in transaction'",
        )
        .unwrap();
    let left = admin
        .execute("SELECT count(*) FROM nc_catalog.sessions")
        .unwrap();
    assert!(format!("{left:?}").contains("Int(0)"), "{left:?}");
    let r = post(addr, "/api/query", &cookie, r#"{"sql": "SELECT 1"}"#);
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
}
