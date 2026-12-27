// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What comes from a server that breaks off, or is none: an error each
//! time, never rows that are not all; and the login goes to it alone.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nucleus_sql::ext::{DataType, Row};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};
use nucleus_trino_fdw::client::Client;

/// A server that gives each request the next of `answers`.
fn server(answers: Vec<String>, seen: Arc<Mutex<String>>) -> Target {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let slow = answers.len() > 50;
        for a in answers {
            if slow {
                std::thread::sleep(Duration::from_millis(5));
            }
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut got = Vec::new();
            let mut b = [0; 4096];
            loop {
                let whole = got
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .is_some_and(|at| {
                        let head = String::from_utf8_lossy(&got[..at]).to_ascii_lowercase();
                        let n = head.split("content-length: ").nth(1).map_or(0, |n| {
                            n.split("\r\n").next().unwrap().parse::<usize>().unwrap()
                        });
                        got.len() >= at + 4 + n
                    });
                if whole {
                    break;
                }
                match s.read(&mut b) {
                    Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                    _ => return,
                }
            }
            seen.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&got));
            let _ = s.write_all(a.as_bytes());
        }
    });
    Target {
        host: "127.0.0.1".into(),
        port,
        database: Some("memory".into()),
        user: "u".into(),
        password: Some("p".into()),
        encrypt: Encrypt::No,
        known: true,
        addresses: Vec::new(),
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(1),
        progress: Default::default(),
    }
}

fn whole(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

const VERSION: &str = r#"{"columns":[{"name":"v","type":"varchar"}],"data":[["484"]]}"#;

/// The rows of a query answered so, or the error's code; what the server
/// was sent.
fn read(pages: &[&str]) -> (Result<Vec<Row>, String>, String) {
    let answers = [VERSION]
        .iter()
        .chain(pages)
        .map(|p| match p.starts_with("HTTP") {
            true => p.to_string(),
            false => whole(p),
        });
    let seen = Arc::new(Mutex::new(String::new()));
    let mut c = Client::connect(server(answers.collect(), Arc::clone(&seen))).unwrap();
    assert_eq!(c.release(), "Trino 484");
    let mut rows = || {
        let mut out = Vec::new();
        c.query("SELECT x")?;
        while let Some(r) = c.row(&[DataType::Text])? {
            out.push(r);
        }
        Ok::<_, nucleus_sql::ext::Error>(out)
    };
    let r = rows().map_err(|e| e.code.to_string());
    let seen = seen.lock().unwrap().clone();
    (r, seen)
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn an_answer_is_whole_or_an_error() {
    let columns = r#""columns":[{"name":"x","type":"varchar"}]"#;
    let next = r#""nextUri":"http://elsewhere:1/v1/next/1?slug=a""#;
    let first = format!(r#"{{{columns},"data":[["a"]],{next}}}"#);
    let (r, seen) = read(&[&first, &format!("{{{next}}}"), r#"{"data":[["b"],[null]]}"#]);
    assert_eq!(r.unwrap().len(), 3);
    // The pages were asked of the server connected to.
    assert_eq!(
        seen.matches("GET /v1/next/1?slug=a HTTP/1.1\r\nHost: 127.0.0.1:")
            .count(),
        2
    );
    assert_eq!(seen.matches("Authorization: Basic dTpw\r\n").count(), 4);
    for (last, code) in [
        (
            r#"{"error":{"message":"no","errorName":"TABLE_NOT_FOUND"}}"#,
            "42P01",
        ),
        (r#"{"data":[["b"]"#, "08P01"),
        (r#"{"data":[["b","c"]]}"#, "08P01"),
        (r#"{"data":["b"]}"#, "08P01"),
        (r#"{"nextUri":"/v1"}"#, "08P01"),
        ("", "08P01"),
        ("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{}", "08006"),
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n",
            "08006",
        ),
        ("HTTP/1.1 401 No\r\nContent-Length: 0\r\n\r\n", "28P01"),
        (
            "HTTP/1.1 302 Go\r\nLocation: http://other/\r\nContent-Length: 0\r\n\r\n",
            "08P01",
        ),
        ("HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n", "08P01"),
        ("HTTP", "08006"),
    ] {
        let (r, _) = read(&[&first, last]);
        assert_eq!(r, Err(code.to_string()), "{last}");
    }
}

/// A query that never comes to rows ends when an answer's time is over.
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn not_waited_for_without_end() {
    let next = r#"{"nextUri":"http://x/v1/a"}"#;
    let from = std::time::Instant::now();
    let mut pages = vec![next; 1000];
    assert_eq!(read(&pages).0, Err("57014".into()));
    pages = vec!["HTTP/1.1 503 Later\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"; 100];
    assert_eq!(read(&pages).0, Err("57P03".into()));
    assert!(from.elapsed() < Duration::from_secs(8));
}
