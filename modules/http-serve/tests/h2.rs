// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! HTTP/2 served (PLAN.md §M16.6b P1): a raw client's frames against the
//! server — requests and answers, flow control, a reset seen, the limits,
//! and the protocol errors that end a connection.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nucleus_http_serve::Request;
use nucleus_http_serve::h2::{self, Body, Limits, Response, code};
use nucleus_http_serve::hpack;

/// A server whose handler echoes: the body `x-repeat` times, then
/// trailers (`x-pause`: so many milliseconds before them; `x-hold`: its
/// frames held); `x-wait`: until the stream is reset (then `RESET` is
/// set); `x-echo`: each part of the body sent back as it comes (`RESET`
/// set if the reading fails).
fn start(limits: Limits, reset: Arc<AtomicBool>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler: h2::Handler =
        Arc::new(move |mut req: Request, mut body: Body, mut res: Response| {
            if req.header("x-echo").is_some() {
                // Each part answered as it comes, the request still open.
                res.headers(&[(":status", "200")], false).unwrap();
                loop {
                    match body.part() {
                        Ok(Some(part)) => res.data(&part, false).unwrap(),
                        Ok(None) => break,
                        // Reset, or the connection gone: nothing more is
                        // sent (and `RESET` is set).
                        Err(_) => {
                            reset.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                }
                res.headers(&[("grpc-status", "0")], true).unwrap();
                return;
            }
            req.body = match body.whole() {
                Ok(b) => b,
                Err(_) => return,
            };
            if req.header("x-drop").is_some() {
                // Dropped unanswered: the stream is reset.
                return;
            }
            if let Some(n) = req.header("x-big") {
                let big = "v".repeat(n.parse().unwrap());
                res.headers(&[(":status", "200"), ("x-big", &big)], true)
                    .unwrap();
                return;
            }
            if req.header("x-wait").is_some() {
                res.headers(&[(":status", "200")], false).unwrap();
                while !res.cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                reset.store(true, Ordering::SeqCst);
                assert!(res.data(b"late", true).is_err());
                return;
            }
            if req.header("x-hold").is_some() {
                res.hold();
            }
            let n: usize = req.header("x-repeat").map_or(1, |v| v.parse().unwrap());
            let mut body = Vec::new();
            for _ in 0..n {
                body.extend_from_slice(&req.body);
            }
            let path = req.target.clone();
            res.headers(
                &[
                    (":status", "200"),
                    ("x-path", &path),
                    ("x-method", &req.method),
                ],
                false,
            )
            .unwrap();
            if res.data(&body, false).is_err() {
                return;
            }
            if let Some(ms) = req.header("x-pause") {
                std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
            }
            res.headers(&[("grpc-status", "0")], true).unwrap();
        });
    std::thread::spawn(move || {
        for tcp in listener.incoming() {
            let tcp = tcp.unwrap();
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let control = tcp.try_clone().unwrap();
                let _ = h2::serve(Box::new(tcp), control, limits, handler);
            });
        }
    });
    addr
}

struct Client {
    tcp: TcpStream,
    decoder: hpack::Decoder,
}

#[derive(Debug)]
struct Frame {
    kind: u8,
    flags: u8,
    id: u32,
    payload: Vec<u8>,
}

impl Client {
    /// Connected, the preface and `settings` sent, the server's SETTINGS
    /// and WINDOW_UPDATE read.
    fn connect(addr: SocketAddr, settings: &[(u16, u32)]) -> Client {
        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tcp.write_all(h2::PREFACE).unwrap();
        let mut c = Client {
            tcp,
            decoder: hpack::Decoder::new(4096),
        };
        let mut p = Vec::new();
        for (k, v) in settings {
            p.extend_from_slice(&k.to_be_bytes());
            p.extend_from_slice(&v.to_be_bytes());
        }
        c.send(4, 0, 0, &p);
        let s = c.next().unwrap();
        assert_eq!((s.kind, s.flags), (4, 0));
        // Its stream limit (as the server's limits say), a window of
        // 1 MiB, header lists of 64 KiB.
        assert_eq!(&s.payload[..2], [0, 3]);
        assert_eq!(&s.payload[6..], [0, 4, 0, 16, 0, 0, 0, 6, 0, 1, 0, 0]);
        let w = c.next().unwrap();
        assert_eq!(
            (w.kind, w.payload),
            (8, ((16u32 << 20) - 65_535).to_be_bytes().to_vec())
        );
        let ack = c.next().unwrap();
        assert_eq!((ack.kind, ack.flags), (4, 1));
        c
    }

    fn send(&mut self, kind: u8, flags: u8, id: u32, payload: &[u8]) {
        let mut f = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        f.push(kind);
        f.push(flags);
        f.extend_from_slice(&id.to_be_bytes());
        f.extend_from_slice(payload);
        self.tcp.write_all(&f).unwrap();
    }

    fn next(&mut self) -> Option<Frame> {
        let mut h = [0u8; 9];
        if self.tcp.read_exact(&mut h).is_err() {
            return None;
        }
        let len = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
        let mut payload = vec![0u8; len];
        self.tcp.read_exact(&mut payload).unwrap();
        Some(Frame {
            kind: h[3],
            flags: h[4],
            id: u32::from_be_bytes([h[5], h[6], h[7], h[8]]),
            payload,
        })
    }

    fn request(&mut self, id: u32, extra: &[(&str, &str)], body: &[u8]) {
        let mut fields = vec![
            (":method", "POST"),
            (":scheme", "http"),
            (":path", "/echo"),
            (":authority", "test"),
        ];
        fields.extend_from_slice(extra);
        let mut block = Vec::new();
        hpack::encode(&fields, &mut block);
        if body.is_empty() {
            self.send(1, 0x4 | 0x1, id, &block);
        } else {
            self.send(1, 0x4, id, &block);
            self.send(0, 0x1, id, body);
        }
    }

    /// The headers of a HEADERS frame.
    fn fields(&mut self, f: &Frame) -> Vec<(String, String)> {
        assert_eq!(f.kind, 1, "{f:?}");
        self.decoder.decode(&f.payload, 1 << 16).unwrap()
    }

    /// Frames until the connection ends: the last GOAWAY's code.
    fn goaway(&mut self) -> u32 {
        let mut code = None;
        while let Some(f) = self.next() {
            if f.kind == 7 {
                code = Some(u32::from_be_bytes(f.payload[4..8].try_into().unwrap()));
            }
        }
        code.expect("a GOAWAY")
    }
}

fn header(fields: &[(String, String)], name: &str) -> Option<String> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

#[test]
fn a_request_and_its_answer() {
    let addr = start(Limits::default(), Arc::default());
    let mut c = Client::connect(addr, &[]);
    c.request(1, &[("x-repeat", "3")], b"abc");
    // No window given back for so small a body: the answer first.
    let h = c.next().unwrap();
    let fields = c.fields(&h);
    assert_eq!(header(&fields, ":status").as_deref(), Some("200"));
    assert_eq!(header(&fields, "x-path").as_deref(), Some("/echo"));
    assert_eq!(header(&fields, "x-method").as_deref(), Some("POST"));
    assert_eq!(h.flags, 0x4);
    let d = c.next().unwrap();
    assert_eq!(
        (d.kind, d.id, d.payload.as_slice(), d.flags),
        (0, 1, &b"abcabcabc"[..], 0)
    );
    let t = c.next().unwrap();
    assert_eq!(t.flags, 0x4 | 0x1);
    assert_eq!(header(&c.fields(&t), "grpc-status").as_deref(), Some("0"));

    // RFC 7541 C.4.1's block (Huffman) split by CONTINUATION, with a
    // priority and padding; a padded body.
    let block = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    let mut first = vec![2u8, 0, 0, 0, 0, 16];
    first.extend_from_slice(&block[..5]);
    first.extend_from_slice(&[0, 0]);
    c.send(1, 0x8 | 0x20 | 0x1, 3, &first);
    c.send(9, 0, 3, &block[5..10]);
    c.send(9, 0x4, 3, &block[10..]);
    let h = c.next().unwrap();
    let fields = c.fields(&h);
    assert_eq!(header(&fields, "x-method").as_deref(), Some("GET"));
    assert_eq!(header(&fields, "x-path").as_deref(), Some("/"));
    let d = c.next().unwrap();
    assert_eq!((d.kind, d.payload.len()), (0, 0));
    c.next().unwrap();

    c.send(1, 0x4, 5, &{
        let mut b = Vec::new();
        hpack::encode(
            &[(":method", "POST"), (":path", "/p"), (":scheme", "http")],
            &mut b,
        );
        b
    });
    c.send(0, 0x8 | 0x1, 5, &[3, b'x', b'y', 0, 0, 0]);
    loop {
        let f = c.next().unwrap();
        if f.kind == 0 {
            assert_eq!(f.payload, b"xy");
            break;
        }
    }
    // PING answered.
    c.send(6, 0, 0, b"12345678");
    loop {
        let f = c.next().unwrap();
        if f.kind == 6 {
            assert_eq!((f.flags, f.payload.as_slice()), (1, &b"12345678"[..]));
            break;
        }
    }
}

#[test]
fn an_answer_waits_for_the_peers_windows() {
    let addr = start(Limits::default(), Arc::default());
    // A stream window of 10 bytes, frames of 16384.
    // Its frames held: what is held goes before the wait.
    let mut c = Client::connect(addr, &[(0x4, 10)]);
    c.request(1, &[("x-repeat", "8"), ("x-hold", "")], b"abcd");
    let mut got = Vec::new();
    let mut sizes = Vec::new();
    while sizes.is_empty() {
        let f = c.next().unwrap();
        if f.kind == 0 {
            sizes.push(f.payload.len());
            got.extend_from_slice(&f.payload);
        }
    }
    assert_eq!(sizes, [10]);
    // Nothing more until a window opens.
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(c.next().is_none());
    c.tcp
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    c.send(8, 0, 1, &15u32.to_be_bytes());
    let f = c.next().unwrap();
    assert_eq!((f.kind, f.payload.len()), (0, 15));
    got.extend_from_slice(&f.payload);
    // A larger initial window (by SETTINGS) lets the rest go.
    c.send(4, 0, 0, &[0, 4, 0, 0, 0, 100]);
    loop {
        let f = c.next().unwrap();
        if f.kind == 0 {
            got.extend_from_slice(&f.payload);
            assert_eq!(f.payload.len(), 7, "{f:?}");
            break;
        }
    }
    assert_eq!(got, b"abcd".repeat(8));
    // The connection's window counts too: 65,535 at first, used up by a
    // body of 70,000 bytes until it is given back.
    let mut c = Client::connect(addr, &[(0x4, 1 << 20)]);
    c.request(1, &[("x-repeat", "70000"), ("x-hold", "")], b"z");
    let mut n = 0;
    while n < 65_535 {
        let f = c.next().unwrap();
        if f.kind == 0 {
            assert!(f.payload.len() <= 16_384);
            n += f.payload.len();
        }
    }
    assert_eq!(n, 65_535);
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(c.next().is_none());
    c.tcp
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    c.send(8, 0, 0, &10_000u32.to_be_bytes());
    while n < 70_000 {
        let f = c.next().unwrap();
        if f.kind == 0 {
            n += f.payload.len();
        }
    }
    assert_eq!(n, 70_000);
}

#[test]
fn a_reset_reaches_the_handler() {
    let reset = Arc::new(AtomicBool::new(false));
    let addr = start(Limits::default(), Arc::clone(&reset));
    let mut c = Client::connect(addr, &[]);
    c.request(1, &[("x-wait", "1")], b"");
    let h = c.next().unwrap();
    assert_eq!(h.kind, 1);
    c.send(3, 0, 1, &code::CANCEL.to_be_bytes());
    for _ in 0..200 {
        if reset.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reset.load(Ordering::SeqCst));
    // The connection goes on.
    c.request(3, &[], b"ok");
    loop {
        let f = c.next().unwrap();
        if f.kind == 0 && f.id == 3 {
            assert_eq!(f.payload, b"ok");
            break;
        }
    }
}

#[test]
fn a_stream_answered_is_let_go_before_its_end_is_read() {
    // One stream at a time: the next, opened the moment the last one's
    // END_STREAM is read, is never refused (an answer with a body, and
    // one of headers alone).
    let addr = start(
        Limits {
            streams: 1,
            ..Limits::default()
        },
        Arc::default(),
    );
    let mut c = Client::connect(addr, &[]);
    for i in 0..400u32 {
        let id = 2 * i + 1;
        if i % 2 == 0 {
            c.request(id, &[], b"x");
        } else {
            c.request(id, &[("x-big", "1")], b"");
        }
        loop {
            let f = c.next().unwrap();
            assert!(
                !(f.kind == 3 && f.id == id),
                "stream {id} refused: {:?}",
                f.payload
            );
            if f.id == id && f.flags & 0x1 != 0 && (f.kind == 0 || f.kind == 1) {
                break;
            }
        }
    }
}

/// What a client sends, and the GOAWAY's code it brings.
type Case = (&'static str, Box<dyn Fn(&mut Client)>, u32);

#[test]
fn what_is_not_taken() {
    // Streams past the limit are refused; a body past it reset.
    let addr = start(
        Limits {
            streams: 1,
            body: 8,
            ..Limits::default()
        },
        Arc::default(),
    );
    let mut c = Client::connect(addr, &[]);
    c.request(1, &[("x-wait", "1")], b"");
    c.request(3, &[], b"");
    loop {
        let f = c.next().unwrap();
        if f.kind == 3 {
            assert_eq!(f.id, 3);
            assert_eq!(f.payload, code::REFUSED_STREAM.to_be_bytes());
            break;
        }
    }
    c.send(3, 0, 1, &code::CANCEL.to_be_bytes());
    std::thread::sleep(Duration::from_millis(100));
    c.request(5, &[], b"123456789");
    loop {
        let f = c.next().unwrap();
        if f.kind == 3 && f.id == 5 {
            assert_eq!(f.payload, code::ENHANCE_YOUR_CALM.to_be_bytes());
            break;
        }
    }
    // A request without its :path.
    let mut b = Vec::new();
    hpack::encode(&[(":method", "GET")], &mut b);
    c.send(1, 0x5, 7, &b);
    loop {
        let f = c.next().unwrap();
        if f.kind == 3 && f.id == 7 {
            assert_eq!(f.payload, code::PROTOCOL_ERROR.to_be_bytes());
            break;
        }
    }

    // Each of these ends the connection with a GOAWAY.
    let addr = start(Limits::default(), Arc::default());
    let cases: Vec<Case> = vec![
        (
            "an even stream",
            Box::new(|c| c.request(2, &[], b"")),
            code::PROTOCOL_ERROR,
        ),
        (
            "a stream id going back",
            Box::new(|c| {
                c.request(5, &[], b"");
                c.request(3, &[], b"");
            }),
            code::PROTOCOL_ERROR,
        ),
        (
            "a window increment of 0",
            Box::new(|c| c.send(8, 0, 0, &[0, 0, 0, 0])),
            code::PROTOCOL_ERROR,
        ),
        (
            "a connection window past 2^31 - 1",
            Box::new(|c| c.send(8, 0, 0, &0x7fff_ffffu32.to_be_bytes())),
            code::FLOW_CONTROL_ERROR,
        ),
        (
            "CONTINUATION alone",
            Box::new(|c| c.send(9, 0x4, 1, &[0x82])),
            code::PROTOCOL_ERROR,
        ),
        (
            "a frame too large",
            Box::new(|c| c.send(0, 0, 1, &[0u8; 16_385])),
            code::FRAME_SIZE_ERROR,
        ),
        (
            "a block that does not decode",
            Box::new(|c| c.send(1, 0x5, 1, &[0x80])),
            code::COMPRESSION_ERROR,
        ),
        (
            "DATA on an idle stream",
            Box::new(|c| c.send(0, 1, 9, b"x")),
            code::PROTOCOL_ERROR,
        ),
        (
            "a block interrupted",
            Box::new(|c| {
                c.send(1, 0, 1, &[0x82]);
                c.send(6, 0, 0, b"12345678");
            }),
            code::PROTOCOL_ERROR,
        ),
        (
            "a malformed SETTINGS",
            Box::new(|c| c.send(4, 0, 0, &[0, 4, 0])),
            code::FRAME_SIZE_ERROR,
        ),
        (
            "a frame size out of range",
            Box::new(|c| c.send(4, 0, 0, &[0, 5, 0, 0, 0x10, 0])),
            code::PROTOCOL_ERROR,
        ),
        (
            "an initial window past 2^31 - 1",
            Box::new(|c| c.send(4, 0, 0, &[0, 4, 0x80, 0, 0, 0])),
            code::FLOW_CONTROL_ERROR,
        ),
        (
            "PUSH_PROMISE",
            Box::new(|c| c.send(5, 0x4, 1, &[0, 0, 0, 2])),
            code::PROTOCOL_ERROR,
        ),
        (
            "padding past its frame",
            Box::new(|c| c.send(0, 0x8, 1, &[10, 1, 2])),
            code::PROTOCOL_ERROR,
        ),
    ];
    for (what, send, want) in cases {
        let mut c = Client::connect(addr, &[]);
        send(&mut c);
        assert_eq!(c.goaway(), want, "{what}");
    }
    // Not HTTP/2: closed.
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut rest = Vec::new();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _ = tcp.read_to_end(&mut rest);
    assert!(rest.is_empty());
}

#[test]
fn frames_as_the_peer_sets_them() {
    let reset = Arc::new(AtomicBool::new(false));
    let addr = start(Limits::default(), Arc::clone(&reset));
    // Frames up to 32 KiB, as the peer allows.
    let mut c = Client::connect(addr, &[(0x5, 32_768), (0x4, 1 << 20)]);
    c.request(1, &[("x-repeat", "40000")], b"z");
    let mut largest = 0;
    let mut n = 0;
    while n < 40_000 {
        let f = c.next().unwrap();
        if f.kind == 0 {
            largest = largest.max(f.payload.len());
            n += f.payload.len();
        }
    }
    assert_eq!(largest, 32_768);
    // A PING that is an ACK is not answered.
    c.send(6, 1, 0, b"AAAAAAAA");
    c.send(6, 0, 0, b"BBBBBBBB");
    loop {
        let f = c.next().unwrap();
        if f.kind == 6 {
            assert_eq!(f.payload, b"BBBBBBBB");
            break;
        }
    }
    // A body in parts: the stream's window given back half a window
    // (512 KiB) at a time, the connection's a megabyte at a time.
    let mut c = Client::connect(addr, &[]);
    let mut block = Vec::new();
    hpack::encode(
        &[
            (":method", "POST"),
            (":path", "/p"),
            (":scheme", "http"),
            ("x-repeat", "0"),
        ],
        &mut block,
    );
    c.send(1, 0x4, 3, &block);
    let part = vec![7u8; 16_384];
    for _ in 0..31 {
        c.send(0, 0, 3, &part);
    }
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(c.next().is_none(), "nothing given back yet");
    c.tcp
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    c.send(0, 0, 3, &part);
    let stream = (8, 3, (512u32 << 10).to_be_bytes().to_vec());
    let connection = (8, 0, (1u32 << 20).to_be_bytes().to_vec());
    let f = c.next().unwrap();
    assert_eq!((f.kind, f.id, f.payload), stream);
    for _ in 0..2 {
        for _ in 0..32 {
            c.send(0, 0, 3, &part);
        }
        // The connection's (the reader's) and the stream's (its handler's,
        // as it reads), in either order.
        let mut two: Vec<_> = (0..2)
            .map(|_| {
                let f = c.next().unwrap();
                (f.kind, f.id, f.payload)
            })
            .collect();
        two.sort();
        assert_eq!(two, [connection.clone(), stream.clone()]);
        for _ in 0..32 {
            c.send(0, 0, 3, &part);
        }
        let f = c.next().unwrap();
        assert_eq!((f.kind, f.id, f.payload), stream);
    }
    c.send(0, 1, 3, b"c");
    loop {
        let f = c.next().unwrap();
        if f.id == 3 && f.flags & 1 == 1 {
            assert_eq!(f.kind, 1, "the trailers end it");
            break;
        }
    }
    // A header block past a frame: HEADERS, then CONTINUATION.
    let mut c = Client::connect(addr, &[]);
    c.request(1, &[("x-big", "40000")], b"");
    let mut frames = Vec::new();
    loop {
        let f = c.next().unwrap();
        if f.kind == 1 || f.kind == 9 {
            let end = f.flags & 0x4 != 0;
            frames.push(f);
            if end {
                break;
            }
        }
    }
    assert_eq!(frames[0].kind, 1);
    assert!(frames.len() >= 3 && frames[1..].iter().all(|f| f.kind == 9));
    assert!(frames.iter().all(|f| f.payload.len() <= 16_384));
    let block: Vec<u8> = frames.iter().flat_map(|f| f.payload.clone()).collect();
    let fields = c.decoder.decode(&block, 1 << 20).unwrap();
    assert_eq!(header(&fields, "x-big").map(|v| v.len()), Some(40_000));
    // A handler that answers nothing: the stream reset.
    c.request(3, &[("x-drop", "1")], b"");
    loop {
        let f = c.next().unwrap();
        if f.kind == 3 && f.id == 3 {
            assert_eq!(f.payload, code::INTERNAL_ERROR.to_be_bytes());
            break;
        }
    }
    // The connection gone: its handlers see it.
    c.request(5, &[("x-wait", "1")], b"");
    let h = c.next().unwrap();
    assert_eq!((h.kind, h.id), (1, 5));
    drop(c);
    for _ in 0..200 {
        if reset.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reset.load(Ordering::SeqCst));
}

#[test]
fn an_answer_held_goes_out_together() {
    let addr = start(Limits::default(), Arc::default());
    let mut c = Client::connect(addr, &[]);
    // Held: nothing until the trailers, then the head, data and trailers.
    c.request(1, &[("x-hold", ""), ("x-pause", "400")], b"abc");
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert!(c.next().is_none(), "held until the end");
    c.tcp
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let kinds: Vec<(u8, u8)> = (0..3)
        .map(|_| {
            let f = c.next().unwrap();
            (f.kind, f.flags)
        })
        .collect();
    assert_eq!(kinds, [(1, 4), (0, 0), (1, 5)]);
    // 64 KiB held go out at once: the data before the pause ends.
    let mut c = Client::connect(addr, &[(0x4, 1 << 20)]);
    c.send(8, 0, 0, &(1u32 << 20).to_be_bytes());
    c.request(
        1,
        &[("x-hold", ""), ("x-pause", "2000"), ("x-repeat", "70000")],
        b"z",
    );
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(1000)))
        .unwrap();
    let mut n = 0;
    while let Some(f) = c.next() {
        if f.kind == 0 {
            n += f.payload.len();
        }
        if n >= 65_536 {
            break;
        }
    }
    assert!(n >= 65_536, "{n} bytes before the pause ended");
}

#[test]
fn a_body_read_as_it_comes() {
    let reset = Arc::new(AtomicBool::new(false));
    let addr = start(Limits::default(), Arc::clone(&reset));
    let mut c = Client::connect(addr, &[]);
    let mut block = Vec::new();
    hpack::encode(
        &[
            (":method", "POST"),
            (":path", "/s"),
            (":scheme", "http"),
            ("x-echo", ""),
        ],
        &mut block,
    );
    // The handler has the request at its headers: the answer's head
    // comes before any body.
    c.send(1, 0x4, 1, &block);
    let h = c.next().unwrap();
    assert_eq!((h.kind, h.id), (1, 1));
    // Each part answered before the next is sent.
    for part in [&b"one"[..], b"two", b"three"] {
        c.send(0, 0, 1, part);
        let f = c.next().unwrap();
        assert_eq!((f.kind, f.id, f.payload.as_slice()), (0, 1, part));
    }
    // Padding is not the body's; an empty frame ends it.
    c.send(0, 0x8, 1, &[2, b'x', 0, 0]);
    let f = c.next().unwrap();
    assert_eq!(f.payload, b"x");
    // A frame of padding only is no part.
    c.send(0, 0x8, 1, &[3, 0, 0, 0]);
    c.send(0, 0, 1, b"y");
    assert_eq!(c.next().unwrap().payload, b"y");
    c.send(0, 1, 1, b"");
    let t = c.next().unwrap();
    assert_eq!((t.kind, t.flags), (1, 5));
    // Trailers end the body too.
    c.send(1, 0x4, 3, &block);
    assert_eq!(c.next().unwrap().kind, 1);
    c.send(0, 0, 3, b"a");
    assert_eq!(c.next().unwrap().payload, b"a");
    let mut trailers = Vec::new();
    hpack::encode(&[("x-done", "1")], &mut trailers);
    c.send(1, 0x5, 3, &trailers);
    let t = c.next().unwrap();
    assert_eq!((t.kind, t.flags, t.id), (1, 5, 3));
    // A reset ends the body's reading: the handler's next read fails, its
    // answer is not sent.
    let set = |reset: &AtomicBool| {
        for _ in 0..400 {
            if reset.load(Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    };
    c.send(1, 0x4, 5, &block);
    assert_eq!(c.next().unwrap().kind, 1);
    c.send(3, 0, 5, &code::CANCEL.to_be_bytes());
    assert!(set(&reset), "the reset reached the handler");
    c.tcp
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    if let Some(f) = c.next() {
        panic!(
            "nothing after the reset: kind {}, stream {}, {:?}",
            f.kind, f.id, f.payload
        );
    }
    // So does the connection's end.
    reset.store(false, Ordering::SeqCst);
    let mut c = Client::connect(addr, &[]);
    c.send(1, 0x4, 1, &block);
    assert_eq!(c.next().unwrap().kind, 1);
    drop(c);
    assert!(set(&reset), "the connection's end reached the handler");
}

#[test]
fn a_body_s_window_given_back() {
    let addr = start(Limits::default(), Arc::default());
    let block = |c: &mut Client, id: u32| {
        let mut block = Vec::new();
        hpack::encode(
            &[(":method", "POST"), (":path", "/s"), (":scheme", "http")],
            &mut block,
        );
        c.send(1, 0x4, id, &block);
    };
    // Frames read until the answer's head: the stream's WINDOW_UPDATEs.
    let grants = |c: &mut Client, id: u32| {
        let mut grants = Vec::new();
        loop {
            let f = c.next().unwrap();
            match (f.kind, f.id == id) {
                (1, true) => return grants,
                (8, true) => grants.push(u32::from_be_bytes(f.payload[..4].try_into().unwrap())),
                _ => {}
            }
        }
    };
    // Half the stream's window read (padding counts) and the body not yet
    // ended: those bytes are given back.
    let mut c = Client::connect(addr, &[]);
    block(&mut c, 1);
    for _ in 0..32 {
        c.send(0, 0, 1, &[7; 16_000]);
    }
    let mut padding = vec![0u8; 256];
    padding[0] = 255;
    for _ in 0..48 {
        c.send(0, 0x8, 1, &padding);
    }
    c.send(0, 0, 1, b"x");
    c.tcp
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let grant = loop {
        let f = c.next().expect("the stream's window given back");
        if (f.kind, f.id) == (8, 1) {
            break u32::from_be_bytes(f.payload[..4].try_into().unwrap());
        }
    };
    assert_eq!(grant, 512 << 10);
    c.send(0, 1, 1, b"");
    assert_eq!(grants(&mut c, 1), []);
    // The same read with the body's end: nothing is given back.
    let mut c = Client::connect(addr, &[]);
    block(&mut c, 1);
    for i in 0..32 {
        c.send(0, if i == 31 { 1 } else { 0 }, 1, &[7; 16_384]);
    }
    assert_eq!(grants(&mut c, 1), []);
}
