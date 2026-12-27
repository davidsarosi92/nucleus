// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What the client gives a server that is not what it should be: nothing.
//! Servers of a few scripted packets, on this machine.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use nucleus_client::{Secured, Tls};
use nucleus_mysql_fdw::client::Client;
use nucleus_sql::ext::Error;
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

const SSL: u32 = 1 << 11;

/// Encryption that encrypts nothing: what is said within it is seen.
#[derive(Debug)]
struct Plain;

impl Tls for Plain {
    fn connect(&self, tcp: TcpStream, _: &str) -> std::io::Result<Secured> {
        Ok(Secured {
            stream: Box::new(tcp),
            channel_binding: None,
            exporter: None,
        })
    }
}

fn packet(n: u8, body: &[u8]) -> Vec<u8> {
    let mut p = (body.len() as u32).to_le_bytes()[..3].to_vec();
    p.push(n);
    p.extend_from_slice(body);
    p
}

fn hello(caps: u32) -> Vec<u8> {
    let caps = caps | 1 << 9 | 1 << 15 | 1 << 19 | 1 << 21 | 1 << 24;
    let mut b = vec![10];
    b.extend_from_slice(b"8.4.0\0");
    b.extend_from_slice(&7u32.to_le_bytes());
    b.extend_from_slice(b"12345678\0");
    b.extend_from_slice(&(caps as u16).to_le_bytes());
    b.extend_from_slice(&[45, 2, 0]);
    b.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    b.push(21);
    b.extend_from_slice(&[0; 10]);
    b.extend_from_slice(b"abcdefghijkl\0caching_sha2_password\0");
    packet(0, &b)
}

/// A server that says `script`, a part after each packet it is sent; what
/// it was sent.
fn serve(script: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<Vec<Vec<u8>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut got = Vec::new();
        for part in script {
            if s.write_all(&part).is_err() {
                break;
            }
            let mut h = [0; 4];
            if s.read_exact(&mut h).is_err() {
                break;
            }
            let mut b = vec![0; u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize];
            s.read_exact(&mut b).unwrap();
            got.push(b);
        }
        got
    });
    (port, t)
}

fn connect(port: u16, encrypt: Encrypt, known: bool) -> Result<Client, Error> {
    let t = Duration::from_secs(10);
    Client::connect(&Target {
        host: "127.0.0.1".into(),
        port,
        database: None,
        user: "u".into(),
        password: Some("hunter2".into()),
        encrypt,
        known,
        addresses: Vec::new(),
        connect_timeout: t,
        read_timeout: t,
        progress: Default::default(),
    })
}

fn refused(r: Result<Client, Error>) -> Error {
    match r {
        Err(e) => e,
        Ok(_) => panic!("connected"),
    }
}

fn shown(got: &[Vec<u8>]) -> bool {
    got.iter().any(|p| p.windows(7).any(|w| w == b"hunter2"))
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn no_encryption_offered_nothing_said() {
    let (port, t) = serve(vec![hello(0)]);
    let e = refused(connect(port, Encrypt::Must(Arc::new(Plain)), true));
    assert_eq!(e.code, "08001", "{e}");
    assert!(t.join().unwrap().is_empty());
}

/// An answer sent before the encryption is not one from within it.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn an_answer_put_before_the_encryption() {
    let ok = packet(2, &[0, 0, 0, 2, 0, 0, 0]);
    let (port, t) = serve(vec![[hello(SSL), ok].concat()]);
    let e = refused(connect(port, Encrypt::Must(Arc::new(Plain)), true));
    assert_eq!(e.code, "08P01", "{e}");
    // The request for encryption alone, no name.
    assert_eq!(t.join().unwrap()[0].len(), 32);
}

/// The password itself is shown to a server known, within encryption,
/// alone.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_server_that_asks_for_the_password() {
    let switch = |n, plugin: &str| packet(n, &[b"\xfe", plugin.as_bytes(), b"\0nonce\0"].concat());
    // (Encrypted, known, how it asks; whether it gets it.)
    for (encrypted, known, plugin, gets) in [
        (false, true, "mysql_clear_password", false),
        (false, true, "sha256_password", false),
        (true, false, "mysql_clear_password", false),
        (true, true, "mysql_clear_password", true),
        (true, false, "sha256_password", true),
        (false, false, "caching_sha2_password", false),
    ] {
        let (first, encrypt) = match encrypted {
            true => (hello(SSL), Encrypt::Must(Arc::new(Plain) as Arc<dyn Tls>)),
            false => (hello(0), Encrypt::No),
        };
        let n = 2 + u8::from(encrypted);
        let ask = match plugin {
            // "Your proof is not enough: the password."
            "caching_sha2_password" => packet(n, &[1, 4]),
            _ => switch(n, plugin),
        };
        let mut script = vec![first];
        if encrypted {
            script.push(Vec::new());
        }
        script.push(ask);
        let (port, t) = serve(script);
        let e = refused(connect(port, encrypt, known));
        let got = t.join().unwrap();
        assert_eq!(shown(&got), gets, "{encrypted} {known} {plugin}: {e}");
        if !gets {
            assert_eq!(e.code, "42501", "{e}");
        }
    }
}

/// `LOAD DATA LOCAL` is the server's to ask for, of any file: it gets
/// none, and no other statement either.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_server_that_asks_for_a_file() {
    let ok = |n| packet(n, &[0, 0, 0, 2, 0, 0, 0]);
    let (port, t) = serve(vec![
        hello(0),
        ok(2),
        ok(1),
        ok(1),
        ok(1),
        packet(1, b"\xfb/etc/passwd"),
    ]);
    let mut c = connect(port, Encrypt::No, true).unwrap();
    let e = c.execute("SELECT 1").unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    assert_eq!(c.execute("SELECT 2").unwrap_err().code, "42501");
    drop(c);
    // The login, the session's three, the query; and nothing after it.
    assert_eq!(t.join().unwrap().len(), 5);
}

/// Answers cut short, of the wrong number, of lengths that are lies.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn answers_that_are_none() {
    for bad in [
        packet(0, &[10]),
        packet(0, &[]),
        packet(3, &[10, 0]),
        vec![0xff, 0xff, 0xff, 0, 10],
        packet(0, b"\xff\x15\x04#28000no"),
    ] {
        let (port, t) = serve(vec![bad.clone()]);
        let e = refused(connect(port, Encrypt::No, true));
        assert!(
            matches!(e.code, "08P01" | "08006" | "28P01"),
            "{bad:?}: {e}"
        );
        t.join().unwrap();
    }
}
