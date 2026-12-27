// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What comes from a server that breaks off, lies, or is none: an error
//! each time, and the password shown to nobody over a link that is not
//! what was asked for.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nucleus_client::Tls;
use nucleus_sql::ext::{DataType, Row, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};
use nucleus_sqlserver_fdw::client::Client;
use nucleus_testkit::laws::Gen;

const SECRET: &str = "hunter2";

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn packet(payload: &[u8]) -> Vec<u8> {
    let mut p = vec![4, 1];
    p.extend(((payload.len() + 8) as u16).to_be_bytes());
    p.extend([0, 0, 1, 0]);
    p.extend_from_slice(payload);
    p
}

fn token(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut t = vec![kind];
    t.extend((body.len() as u16).to_le_bytes());
    t.extend_from_slice(body);
    t
}

fn error(number: i32, said: &str) -> Vec<u8> {
    let mut b = number.to_le_bytes().to_vec();
    b.extend([1, 16]);
    b.extend((said.len() as u16).to_le_bytes());
    b.extend(utf16(said));
    b.extend([0, 0, 1, 0, 0, 0]);
    token(0xaa, &b)
}

const DONE: [u8; 13] = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

fn prelogin(encryption: u8) -> Vec<u8> {
    packet(&[1, 0, 6, 0, 1, 0xff, encryption])
}

fn welcome() -> Vec<u8> {
    let mut b = vec![1, 0x74, 0, 0, 4, 1];
    b.extend(utf16("x"));
    b.extend([16, 0, 4, 1]);
    packet(&[token(0xad, &b), DONE.to_vec()].concat())
}

/// A column `n` of `int`.
const INT: [u8; 13] = [0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x38, 1, b'n', 0];

fn ints(all: &[i32]) -> Vec<u8> {
    let mut b = INT.to_vec();
    for n in all {
        b.push(0xd1);
        b.extend(n.to_le_bytes());
    }
    b
}

/// The answers a server gives, message for message, to who connects first
/// (then it hangs up); what it was sent.  Of a link to be encrypted, the
/// first connection is TLS from its first byte: hung up on, as a server
/// older than TDS 8.0 does.
fn server(answers: Vec<Vec<u8>>, encrypt: Encrypt) -> (Target, Arc<Mutex<Vec<u8>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sees = Arc::clone(&seen);
    let older = matches!(encrypt, Encrypt::Must(_));
    std::thread::spawn(move || {
        if older {
            let Ok((mut s, _)) = l.accept() else { return };
            let mut hello = [0; 6];
            // (A TLS record: a client's hello.)
            assert!(s.read_exact(&mut hello).is_ok() && hello[0] == 22 && hello[5] == 1);
        }
        let Ok((mut s, _)) = l.accept() else { return };
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        for a in answers {
            if message(&mut s, &sees).is_none() || s.write_all(&a).is_err() {
                return;
            }
        }
        // (Nothing more comes; what does still come from the client is read.)
        let _ = s.shutdown(std::net::Shutdown::Write);
        let _ = message(&mut s, &sees);
    });
    let t = Duration::from_secs(5);
    let to = Target {
        host: "127.0.0.1".into(),
        port,
        database: None,
        user: "sa".into(),
        password: Some(SECRET.into()),
        encrypt,
        known: true,
        addresses: Vec::new(),
        connect_timeout: t,
        read_timeout: t,
        progress: Default::default(),
    };
    (to, seen)
}

/// A message from the client.
fn message(s: &mut TcpStream, seen: &Mutex<Vec<u8>>) -> Option<()> {
    loop {
        let mut h = [0; 8];
        s.read_exact(&mut h).ok()?;
        let n = usize::from(u16::from_be_bytes([h[2], h[3]])).checked_sub(8)?;
        let mut b = vec![0; n];
        s.read_exact(&mut b).ok()?;
        seen.lock().unwrap().extend_from_slice(&b);
        if h[1] & 1 == 1 {
            return Some(());
        }
    }
}

fn shown(seen: &Mutex<Vec<u8>>) -> bool {
    let disguised: Vec<u8> = (utf16(SECRET).iter())
        .map(|b| b.rotate_left(4) ^ 0xa5)
        .collect();
    let seen = seen.lock().unwrap();
    seen.windows(disguised.len()).any(|w| w == disguised)
}

fn tls() -> Arc<dyn Tls> {
    Arc::new(nucleus_tls_client::ClientTls::without_verification())
}

fn until_logged_in() -> Vec<Vec<u8>> {
    vec![
        prelogin(2),
        welcome(),
        packet(&DONE),
        packet(&[ints(&[1]), DONE.to_vec()].concat()),
    ]
}

/// The rows of a query answered so, or the error's code.
fn read(answer: Vec<u8>) -> Result<Vec<Row>, String> {
    let mut answers = until_logged_in();
    answers.push(answer);
    let mut c = Client::connect(&server(answers, Encrypt::No).0).unwrap();
    assert_eq!(c.release(), "SQL Server 16.0.1025");
    let mut out = Vec::new();
    c.query("SELECT n FROM t").map_err(|e| e.code.to_string())?;
    while let Some(r) = c
        .row(&[DataType::Integer])
        .map_err(|e| e.code.to_string())?
    {
        out.push(r);
    }
    Ok(out)
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn an_answer_is_whole_or_an_error() {
    let done = DONE.to_vec();
    let whole = packet(&[ints(&[7, -8]), done.clone()].concat());
    assert_eq!(
        read(whole.clone()),
        Ok(vec![vec![Value::Int(7)], vec![Value::Int(-8)]])
    );
    // The same in packets that end in the middle of a value.
    let all = [ints(&[7, -8]), done.clone()].concat();
    let (mut a, b) = (packet(&all[..16]), packet(&all[16..]));
    a[1] = 0;
    assert_eq!(read([a.clone(), b].concat()).unwrap().len(), 2);
    for (answer, code) in [
        // No end, though the message ends; the connection's end.
        (packet(&ints(&[7])), "08P01"),
        (a, "08006"),
        (whole[..whole.len() - 5].to_vec(), "08006"),
        (
            packet(&[ints(&[7]), error(208, "none"), done.clone()].concat()),
            "42P01",
        ),
        (
            packet(&[error(208, "none"), done.clone()].concat()),
            "42P01",
        ),
        (packet(&done), "08P01"),
        (packet(&[0x55]), "08P01"),
        (packet(&[]), "08P01"),
        (vec![4, 1, 0, 3, 0, 0, 0, 0], "08006"),
        (b"HTTP/1.1 400 Bad\r\n\r\n".to_vec(), "08P01"),
        (Vec::new(), "08006"),
    ] {
        assert_eq!(read(answer.clone()), Err(code.to_string()), "{answer:?}");
    }
}

/// Bytes at random, and an answer with some of its own changed: rows or an
/// error, no panic, no wait without end.
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn any_bytes_at_all() {
    let mut g = Gen::new(11);
    let whole = [ints(&[1, 2, 3]), error(50000, "x"), DONE.to_vec()].concat();
    for n in 0..400 {
        let mut b = whole.clone();
        if n % 4 == 0 {
            b = (0..g.below(60)).map(|_| g.below(256) as u8).collect();
            b.splice(0..0, INT);
        }
        for _ in 0..1 + g.below(3) {
            let at = g.below(b.len() as u64) as usize;
            b[at] = g.below(256) as u8;
        }
        let _ = read(packet(&b));
    }
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn the_password_is_shown_to_nobody_else() {
    // Asked for encryption, the server says it has none, or none for the
    // whole session, or talks something else instead.
    for answer in [
        prelogin(2),
        prelogin(0),
        packet(&[0xff]),
        packet(&[]),
        welcome(),
    ] {
        let (to, seen) = server(vec![answer.clone(), welcome()], Encrypt::Must(tls()));
        let e = Client::connect(&to).err().expect("refused");
        assert!(matches!(e.code, "08006" | "08P01"), "{e}");
        assert!(!shown(&seen), "{answer:?}");
        // (It got as far as its first message in the older form.)
        assert_eq!(seen.lock().unwrap()[0], 0);
        assert!(seen.lock().unwrap().len() > 20);
    }
    // `off` is for this machine.
    let (mut to, seen) = server(until_logged_in(), Encrypt::No);
    to.addresses = vec![([127, 0, 0, 1], to.port).into()];
    to.host = "db.example".into();
    assert_eq!(Client::connect(&to).err().unwrap().code, "22023");
    assert!(!shown(&seen));
    to.host = "127.0.0.1".into();
    Client::connect(&to).unwrap();
    assert!(shown(&seen));
}

#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn a_transaction_that_ended_is_not_committed() {
    let change = |kind: u8, new: &[u8]| {
        let mut b = vec![kind, new.len() as u8];
        b.extend_from_slice(new);
        b.push(0);
        token(0xe3, &b)
    };
    let mut answers = until_logged_in();
    answers.push(packet(&[change(8, &[9; 8]), DONE.to_vec()].concat()));
    // A deadlock's loser: rolled back whole.
    answers.push(packet(
        &[error(1205, "deadlock"), change(10, &[]), DONE.to_vec()].concat(),
    ));
    let (to, seen) = server(answers, Encrypt::No);
    let mut c = Client::connect(&to).unwrap();
    c.begin(false).unwrap();
    assert_eq!(c.execute("UPDATE t SET n = 1").unwrap_err().code, "40001");
    // The statement named the transaction the server had given it.
    assert!(seen.lock().unwrap().windows(8).any(|w| w == [9; 8]));
    for r in [
        c.execute("UPDATE t SET n = 2").map(|_| ()),
        c.rollback_to("a"),
        c.commit(),
    ] {
        assert_eq!(r.unwrap_err().code, "40001");
    }
}
