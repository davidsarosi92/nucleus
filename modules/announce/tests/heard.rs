// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A server announced and asked for as a plain DNS client does it, on a
//! port of the test's own: the system's responder has nothing to do with
//! it.  Over loopback alone: a test machine may have no network.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nucleus_announce::{Said, announce, dns, start};

fn free_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.local_addr().unwrap().port()
}

fn has(m: &[u8], what: &[u8]) -> bool {
    m.windows(what.len()).any(|w| w == what)
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn heard() {
    let port = free_port();
    let shown = Arc::new(AtomicBool::new(false));
    let said = {
        let shown = Arc::clone(&shown);
        move || Said {
            oldest: 1,
            newest: 18,
            tls: true,
            release: (shown.load(Ordering::Relaxed)).then(|| "0.5.0".to_string()),
        }
    };
    let group = SocketAddrV4::new(*nucleus_announce::GROUP.ip(), port);
    let one = match start(20035, vec![Ipv4Addr::LOCALHOST], Box::new(said), group) {
        Ok(a) => a,
        // (A machine without multicast on loopback, as some CI's.)
        Err(e) => return eprintln!("no multicast here: {e}"),
    };
    let me = UdpSocket::bind("127.0.0.1:0").unwrap();
    me.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let ask = |name: &str, ty| {
        me.send_to(
            &dns::question(77, &dns::name(name), ty),
            ("127.0.0.1", port),
        )
        .unwrap();
        let mut b = [0; 9000];
        let n = me.recv(&mut b).unwrap();
        b[..n].to_vec()
    };
    // One question gets it all: the instance, where, what.
    let m = ask(nucleus_announce::SERVICE, dns::PTR);
    assert_eq!(m[..2], 77_u16.to_be_bytes());
    assert_eq!(m[6..12], [0, 1, 0, 0, 0, 3], "{m:?}");
    for what in [
        one.name().as_bytes(),
        &20035_u16.to_be_bytes(),
        &[127, 0, 0, 1],
        b"\x0dprotocol=1-18\x05tls=1",
    ] {
        assert!(has(&m, what), "{what:?} in {m:?}");
    }
    assert!(!has(&m, b"release"));
    // As the setting is now.
    shown.store(true, Ordering::Relaxed);
    let its = format!("{}.{}", one.name(), nucleus_announce::SERVICE);
    assert!(has(&ask(&its, dns::TXT), b"release=0.5.0"));
    assert!(has(
        &ask("_services._dns-sd._udp.local", dns::PTR),
        b"_nucleus"
    ));
    // Others' names, and nobody's messages: no answer.
    me.set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    for m in [
        dns::question(1, &dns::name("_http._tcp.local"), dns::PTR),
        vec![0xFF; 40],
        Vec::new(),
    ] {
        me.send_to(&m, ("127.0.0.1", port)).unwrap();
    }
    assert!(me.recv(&mut [0; 9000]).is_err());
    one.stop();
    me.send_to(
        &dns::question(1, &dns::name(nucleus_announce::SERVICE), dns::PTR),
        ("127.0.0.1", port),
    )
    .unwrap();
    assert!(me.recv(&mut [0; 9000]).is_err());
}

#[test]
fn nothing_to_announce() {
    let said = || Said {
        oldest: 1,
        newest: 1,
        tls: false,
        release: None,
    };
    for at in ["127.0.0.1:1", "[::1]:1", "[2001:db8::1]:1"] {
        let at: SocketAddr = at.parse().unwrap();
        assert!(announce(&[at], Box::new(said)).is_err(), "{at}");
    }
}
