// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What comes from a bridge that breaks off, or is none: an error each
//! time, never rows that are not all.

use std::io::Write;
use std::net::TcpListener;
use std::time::Duration;

use nucleus_odbc_fdw::client::Client;
use nucleus_odbc_fdw::wire::{self, Cell, Tell};
use nucleus_sql::ext::{DataType, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

/// A bridge that says the next of `answers` to whatever it is asked.
fn bridge(answers: Vec<Vec<u8>>) -> Target {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        for a in answers {
            if wire::receive(&mut s, wire::LONGEST).is_err() || s.write_all(&a).is_err() {
                return;
            }
        }
    });
    Target {
        host: "127.0.0.1".into(),
        port,
        database: Some("it".into()),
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

fn ready() -> Vec<u8> {
    Tell::Ready {
        release: "Some 1".into(),
        transactions: true,
    }
    .encode()
}

fn rows(last: bool, cells: &[&str]) -> Vec<u8> {
    Tell::Rows {
        last,
        width: 1,
        cells: cells.iter().map(|c| Cell::Text((*c).into())).collect(),
    }
    .encode()
}

/// The rows of a query answered so, or the error's code; and whether the
/// link is of use after.
fn read(answers: &[Vec<u8>]) -> (Result<usize, String>, bool) {
    let all = [&[ready()], answers].concat();
    let mut c = Client::connect(&bridge(all)).unwrap();
    let mut read = || {
        c.query("SELECT 1")?;
        let mut n = 0;
        while let Some(r) = c.row(&[DataType::Integer])? {
            assert!(r.len() == 1 && r[0] != Value::Null);
            n += 1;
        }
        Ok::<_, nucleus_sql::ext::Error>(n)
    };
    let r = read().map_err(|e| e.code.to_string());
    (r, c.commit().is_ok())
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn an_answer_is_whole_or_an_error() {
    let done = Tell::Done(0).encode();
    let failed = |gone| {
        Tell::Failed {
            state: "42S02".into(),
            number: 0,
            message: "no such table".into(),
            gone,
        }
        .encode()
    };
    let (some, end) = (rows(false, &["1", "2"]), rows(true, &["3"]));
    let of = |a: &[&Vec<u8>]| read(&a.iter().map(|a| a.to_vec()).collect::<Vec<_>>());
    assert_eq!(of(&[&some, &end, &done]), (Ok(3), true));
    assert_eq!(of(&[&rows(true, &[]), &done]), (Ok(0), true));
    let is = |a: &[&Vec<u8>], code: &str, after| {
        assert_eq!(of(a), (Err(code.into()), after), "{a:?}");
    };
    // An error after rows; one after which the link is of use, or not.
    is(&[&some, &failed(false), &done], "42P01", true);
    is(&[&some, &failed(true), &done], "42P01", false);
    // Its end, between two answers and within one.
    is(&[&some], "08006", false);
    is(&[&some, &end[..end.len() - 1].to_vec()], "08006", false);
    // None, and more to come; another answer than the one asked for.
    is(&[&rows(false, &[]), &done], "08P01", false);
    is(&[&done, &done], "08P01", false);
    is(&[&some, &ready(), &done], "08P01", false);
    // No message of the protocol's; one longer than any.
    is(&[&vec![1, 0, 0, 0, 99], &done], "08P01", false);
    is(
        &[&b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec()],
        "08P01",
        false,
    );
    // Not a number; two columns where one was asked for.
    is(&[&rows(true, &["x"]), &done], "22P02", true);
    let two = Tell::Rows {
        last: true,
        width: 2,
        cells: vec![Cell::Null, Cell::Null],
    };
    is(&[&two.encode(), &done], "08P01", true);
}

/// What is none is found out before anything is told it but the login.
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn no_bridge() {
    for (answer, code) in [
        (Tell::Done(0).encode(), "08P01"),
        (b"SSH-2.0-OpenSSH_9.9\r\n".to_vec(), "08P01"),
        (Vec::new(), "08006"),
    ] {
        let e = Client::connect(&bridge(vec![answer])).err().unwrap();
        assert_eq!(e.code, code, "{e}");
    }
}
