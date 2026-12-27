// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What comes from a server that breaks off, or is none: an error each
//! time, never rows that are not all.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use nucleus_clickhouse_fdw::client::Client;
use nucleus_sql::ext::{DataType, Row, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

/// A server that gives each request the next of `answers`.
fn server(answers: Vec<String>) -> Target {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for a in answers {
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
            let _ = s.write_all(a.as_bytes());
        }
    });
    Target {
        host: "127.0.0.1".into(),
        port,
        database: None,
        user: "u".into(),
        password: Some("p".into()),
        encrypt: Encrypt::No,
        known: true,
        addresses: Vec::new(),
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        progress: Default::default(),
    }
}

fn whole(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The rows of a query answered so, or the error's code.
fn read(answer: String, types: &[DataType]) -> Result<Vec<Row>, String> {
    let mut c = Client::connect(server(vec![whole("25.8.1.1\n\\e\n"), answer])).unwrap();
    assert_eq!(c.release(), "ClickHouse 25.8.1.1");
    let mut out = Vec::new();
    c.query("SELECT 1").map_err(|e| e.code.to_string())?;
    while let Some(r) = c.row(types).map_err(|e| e.code.to_string())? {
        out.push(r);
    }
    Ok(out)
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn an_answer_is_whole_or_an_error() {
    use DataType::{Integer, Text};
    let error = "Code: 60. DB::Exception: No such table. (UNKNOWN_TABLE) (version 25)\n";
    let text = |s: &str| vec![Value::Text(s.into())];
    assert_eq!(
        read(whole("a\nb\\nc\n\\e\n"), &[Text]),
        Ok(vec![text("a"), text("b\nc")])
    );
    assert_eq!(read(whole("\\e\n"), &[Text]), Ok(vec![]));
    // A value that only looks like an error.
    let like = "Code: 1. DB::Exception: x";
    assert_eq!(
        read(whole(&format!("{like}\n\\e\n")), &[Text]),
        Ok(vec![text(like)])
    );
    let chunked =
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\na\nb\n\r\n".to_string();
    for (answer, code) in [
        // No end mark, though the length is right; or something after it.
        (whole("a\nb\n"), "08006"),
        (whole("a\nb"), "08006"),
        (whole("a\n\\e\nb\n"), "08006"),
        // An error after rows: in either form servers have, and with the
        // answer's end like any other's.
        (whole(&format!("a\n{error}")), "42P01"),
        (whole(&format!("a\n\r\n__exception__\r\n{error}")), "42P01"),
        (
            format!("{chunked}{:x}\r\n{error}\r\n", error.len()),
            "42P01",
        ),
        // The connection's end.
        (chunked.clone(), "08006"),
        (
            whole("a\nb\n\\e\n").replace("Length: ", "Length: 9"),
            "08006",
        ),
        // Not its protocol.
        (whole("a\tb\n\\e\n"), "08006"),
        (whole("a\\x\n\\e\n"), "08P01"),
        (
            "HTTP/1.1 302 Go\r\nLocation: http://other/\r\nContent-Length: 0\r\n\r\n".into(),
            "08P01",
        ),
        (
            "HTTP/1.1 502 No\r\nContent-Length: 2\r\n\r\nno".into(),
            "08P01",
        ),
        ("SSH-2.0-x\r\n".into(), "08006"),
        (String::new(), "08006"),
    ] {
        assert_eq!(
            read(answer.clone(), &[Text]),
            Err(code.to_string()),
            "{answer:?}"
        );
    }
    assert_eq!(
        read(whole(&format!("1\n{error}")), &[Integer]),
        Err("42P01".into())
    );
    assert_eq!(read(whole("1\nx\n\\e\n"), &[Integer]), Err("22P02".into()));
}
