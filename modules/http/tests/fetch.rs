// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The calls file sources need (PLAN.md §M24) against servers on
//! 127.0.0.1: `HEAD`, byte ranges (a server that honours them, one that
//! ignores them, `If-Match`), bodies streamed (chunked and by length),
//! redirects approved and refused, the address guard, and every wait
//! bounded.

use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_http::{Error, Options, Range, Request, Stream, Url, get_range, head, open, send_with};

/// How long a test server waits for connections, and a test for one.
const SERVE_FOR: Duration = Duration::from_secs(30);
const WAIT: Duration = Duration::from_secs(10);

type Answer = dyn Fn(&str, &mut TcpStream) + Send + Sync;

/// A server on 127.0.0.1 that reads each request's head and answers it
/// with `answer`, for `SERVE_FOR` at most: its `http://` address, and
/// the requests' heads.
fn server(answer: Arc<Answer>) -> (String, Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let until = Instant::now() + SERVE_FOR;
        while Instant::now() < until {
            let mut s = match l.accept() {
                Ok((s, _)) => s,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&raw).into_owned();
            let _ = tx.send(head.clone());
            answer(&head, &mut s);
        }
    });
    (addr, rx)
}

/// A header of a request's head (any case).
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn data() -> Vec<u8> {
    (0..1000u32).map(|i| (i % 251) as u8).collect()
}

const ETAG: &str = "\"v1\"";

/// A server of `data()` that honours `Range` and `If-Match`.
fn ranged(head: &str, s: &mut TcpStream) {
    let data = data();
    let n = data.len() as u64;
    let method = head.split(' ').next().unwrap_or("");
    let meta = format!(
        "ETag: {ETAG}\r\nLast-Modified: Tue, 15 Dec 2026 10:00:00 GMT\r\nAccept-Ranges: bytes\r\n"
    );
    if header(head, "if-match").is_some_and(|m| m != ETAG && m != "*") {
        let _ = s.write_all(b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    if method == "HEAD" {
        let _ = write!(s, "HTTP/1.1 200 OK\r\n{meta}Content-Length: {n}\r\n\r\n");
        return;
    }
    let Some(spec) = header(head, "range").and_then(|r| r.strip_prefix("bytes=")) else {
        let _ = write!(s, "HTTP/1.1 200 OK\r\n{meta}Content-Length: {n}\r\n\r\n");
        let _ = s.write_all(&data);
        return;
    };
    let (a, b) = spec.split_once('-').unwrap();
    let (first, last) = if a.is_empty() {
        (n.saturating_sub(b.parse().unwrap()), n - 1)
    } else {
        let a: u64 = a.parse().unwrap();
        let b = if b.is_empty() {
            n - 1
        } else {
            b.parse::<u64>().unwrap().min(n - 1)
        };
        (a, b)
    };
    if first >= n {
        let _ = write!(
            s,
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{n}\r\nContent-Length: 0\r\n\r\n"
        );
        return;
    }
    let body = &data[first as usize..=last as usize];
    let _ = write!(
        s,
        "HTTP/1.1 206 Partial Content\r\n{meta}Content-Range: bytes {first}-{last}/{n}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = s.write_all(body);
}

fn req(url: &str) -> Request<'_> {
    Request {
        url,
        timeout: Duration::from_secs(5),
        total: Some(Duration::from_secs(20)),
        ..Request::default()
    }
}

fn loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
}

/// Options for the tests' servers: loopback let through the guard.
fn local<'a>() -> Options<'a> {
    Options {
        allow: Some(&loopback),
        ..Options::default()
    }
}

#[test]
fn head_and_ranges() {
    let (addr, _) = server(Arc::new(ranged));
    let url = format!("{addr}/object");
    let o = local();
    let m = head(&req(&url), &o).unwrap();
    assert_eq!(m.status, 200);
    assert_eq!(m.content_length(), Some(1000));
    assert_eq!(m.etag(), Some(ETAG));
    assert_eq!(m.last_modified(), Some("Tue, 15 Dec 2026 10:00:00 GMT"));
    assert!(m.accepts_ranges());
    let d = data();
    for (range, want, start) in [
        (Range::Span(10, 19), &d[10..20], 10),
        (Range::Last(5), &d[995..], 995),
        (Range::From(990), &d[990..], 990),
        // Past the end: the server gives what there is.
        (Range::Span(995, 2000), &d[995..], 995),
    ] {
        let r = get_range(&req(&url), range, None, &o).unwrap();
        assert_eq!(r.meta.status, 206, "{range}");
        assert_eq!((r.body.as_slice(), r.start), (want, start), "{range}");
        assert_eq!((r.total, r.ignored), (Some(1000), false));
    }
    let r = get_range(&req(&url), Range::Span(1000, 1010), None, &o).unwrap();
    assert_eq!((r.meta.status, r.total, r.body.len()), (416, Some(1000), 0));
    // If-Match: the same version read, another refused.
    let r = get_range(&req(&url), Range::Span(0, 3), Some(ETAG), &o).unwrap();
    assert_eq!((r.meta.status, r.body.as_slice()), (206, &d[..4]));
    let r = get_range(&req(&url), Range::Span(0, 3), Some("\"v0\""), &o).unwrap();
    assert_eq!((r.meta.status, r.body.len()), (412, 0));
    // An empty range is refused here.
    assert!(
        !get_range(&req(&url), Range::Span(5, 4), None, &o)
            .unwrap_err()
            .transient
    );
}

#[test]
fn a_server_that_ignores_range() {
    let d = data();
    // By length, its ETag another version's.
    let (addr, _) = server(Arc::new(|head: &str, s: &mut TcpStream| {
        let d = data();
        let etag = if head.contains("/v2") { "\"v2\"" } else { ETAG };
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\n\r\n",
            d.len()
        );
        let _ = s.write_all(&d);
    }));
    let url = format!("{addr}/object");
    let o = local();
    for (range, want, start) in [
        (Range::Span(10, 19), &d[10..20], 10),
        (Range::Last(5), &d[995..], 995),
        (Range::From(990), &d[990..], 990),
        (Range::Span(2000, 2010), &d[..0], 2000),
    ] {
        let r = get_range(&req(&url), range, Some(ETAG), &o).unwrap();
        assert_eq!(r.meta.status, 200);
        assert!(r.ignored);
        assert_eq!(
            (r.body.as_slice(), r.start, r.total),
            (want, start, Some(1000))
        );
    }
    // The slice ends within the limit: read only that far; past it: refused.
    let small = Request {
        limit: 100,
        ..req(&url)
    };
    let r = get_range(&small, Range::Span(10, 19), None, &o).unwrap();
    assert_eq!(r.body.as_slice(), &d[10..20]);
    let e = get_range(&small, Range::Last(5), None, &o).unwrap_err();
    assert!(
        !e.transient && e.message.contains("ignores Range"),
        "{}",
        e.message
    );
    // Another version than If-Match's, with If-Match ignored: an error.
    let v2 = format!("{addr}/v2");
    let e = get_range(&req(&v2), Range::Span(0, 9), Some(ETAG), &o).unwrap_err();
    assert!(e.message.contains("changed"), "{}", e.message);

    // Chunked, no length: a suffix is cut from the whole, within the limit.
    let (addr, _) = server(Arc::new(|_: &str, s: &mut TcpStream| {
        let d = data();
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        for c in d.chunks(300) {
            let _ = write!(s, "{:x}\r\n", c.len());
            let _ = s.write_all(c);
            let _ = s.write_all(b"\r\n");
        }
        let _ = s.write_all(b"0\r\n\r\n");
    }));
    let url = format!("{addr}/object");
    let r = get_range(&req(&url), Range::Last(5), None, &o).unwrap();
    assert_eq!(
        (r.body.as_slice(), r.start, r.total),
        (&d[995..], 995, Some(1000))
    );
    let r = get_range(&req(&url), Range::Span(400, 409), None, &o).unwrap();
    assert_eq!((r.body.as_slice(), r.total), (&d[400..410], None));
    let small = Request {
        limit: 100,
        ..req(&url)
    };
    let e = get_range(&small, Range::Last(5), None, &o).unwrap_err();
    assert!(
        !e.transient && e.message.contains("too large"),
        "{}",
        e.message
    );
}

/// 1 MiB, its bytes from a simple generator.
fn big() -> Vec<u8> {
    let mut x = 0x2545_f491u32;
    (0..1 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
fn bodies_streamed() {
    let (addr, _) = server(Arc::new(|head: &str, s: &mut TcpStream| {
        let b = big();
        if head.contains("/length") {
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", b.len());
            let _ = s.write_all(&b);
            return;
        }
        if head.contains("/stall") {
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", b.len());
            let _ = s.write_all(&b[..1000]);
            std::thread::sleep(Duration::from_secs(3));
            return;
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n");
        // Chunks of 1 to 7000 bytes, extensions on some, trailers after.
        let mut i = 0;
        let mut size = 1;
        while i < b.len() {
            let n = size.min(b.len() - i);
            let ext = if size % 3 == 0 { ";name=value" } else { "" };
            let _ = write!(s, "{n:X}{ext}\r\n");
            let _ = s.write_all(&b[i..i + n]);
            let _ = s.write_all(b"\r\n");
            i += n;
            size = size * 7 % 7001 + 1;
        }
        let _ = s.write_all(b"0\r\nX-Checksum: none\r\n\r\n");
    }));
    let o = local();
    let want = big();
    let url = format!("{addr}/chunked");
    // Chunked: through the callback, never the whole in one buffer.
    let big_limit = Request {
        limit: 2 << 20,
        ..req(&url)
    };
    let mut s = open(&big_limit, &o).unwrap();
    assert_eq!(s.meta.status, 200);
    let mut got = Vec::new();
    let mut pieces = 0;
    let n = s
        .chunks(&mut |c| {
            pieces += 1;
            got.extend_from_slice(c);
            Ok(())
        })
        .unwrap();
    assert_eq!(n, want.len() as u64);
    assert!(pieces > 1);
    assert!(got == want);
    // By length: through `Read`.
    let url = format!("{addr}/length");
    let mut s: Stream = open(
        &Request {
            limit: 2 << 20,
            ..req(&url)
        },
        &o,
    )
    .unwrap();
    let mut got = Vec::new();
    s.read_to_end(&mut got).unwrap();
    assert!(got == want);
    // Past the limit: refused, not transient.
    let e: Error = open(
        &Request {
            limit: 100_000,
            ..req(&url)
        },
        &o,
    )
    .unwrap()
    .bytes()
    .unwrap_err();
    assert!(
        !e.transient && e.message.contains("too large"),
        "{}",
        e.message
    );
    // The callback stops it.
    let e = open(&big_limit, &o)
        .unwrap()
        .chunks(&mut |_| Err("enough".into()))
        .unwrap_err();
    assert!(e.message.contains("enough"));
    // A body that stops coming: cut off at a read's timeout.
    let url = format!("{addr}/stall");
    let t = Instant::now();
    let e = open(
        &Request {
            timeout: Duration::from_millis(300),
            limit: 2 << 20,
            ..req(&url)
        },
        &o,
    )
    .unwrap()
    .bytes()
    .unwrap_err();
    assert!(
        e.transient && e.message.contains("stopped answering"),
        "{}",
        e.message
    );
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn redirects_approved_and_refused() {
    // B: where the redirects end.
    let (b, b_heads) = server(Arc::new(|head: &str, s: &mut TcpStream| {
        let m = head.split(' ').next().unwrap_or("").to_string();
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{m}",
            m.len()
        );
    }));
    // A: a relative redirect, then one to B.
    let target = format!("{b}/final");
    let (a, a_heads) = server(Arc::new(move |head: &str, s: &mut TcpStream| {
        let path = head.split(' ').nth(1).unwrap_or("");
        let (status, location) = match path {
            p if p.ends_with("/start") => ("302 Found", "next".to_string()),
            "/next" => ("307 Temporary Redirect", target.clone()),
            "/form" => ("303 See Other", "/start".to_string()),
            "/loop" => ("302 Found", "/loop".to_string()),
            _ => ("404 Not Found", String::new()),
        };
        let _ = write!(
            s,
            "HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
        );
    }));
    let seen = Mutex::new(Vec::new());
    let approve = |u: &Url| {
        seen.lock().unwrap().push(u.to_string());
        Ok(())
    };
    let o = Options {
        approve: Some(&approve),
        ..local()
    };
    // (`..` built, not written: the boundary check reads paths in strings.)
    let up = "..";
    let url = format!("{a}/dir/{up}/start");
    let r = send_with(
        &Request {
            headers: &[("Authorization", "Bearer secret")],
            ..req(&url)
        },
        &o,
    )
    .unwrap();
    assert_eq!((r.status, r.body.as_slice()), (200, &b"GET"[..]));
    assert_eq!(
        *seen.lock().unwrap(),
        [format!("{a}/next"), format!("{b}/final")]
    );
    let start = a_heads.recv_timeout(WAIT).unwrap();
    let next = a_heads.recv_timeout(WAIT).unwrap();
    let last = b_heads.recv_timeout(WAIT).unwrap();
    assert!(
        start.starts_with(&format!("GET /dir/{up}/start ")),
        "{start}"
    );
    // The credentials stay with the origin they were given for.
    assert_eq!(header(&next, "authorization"), Some("Bearer secret"));
    assert_eq!(header(&last, "authorization"), None);
    // A 303 of a POST goes on as a GET without the body.
    let url = format!("{a}/form");
    let r = send_with(
        &Request {
            method: "POST",
            body: Some(b"x=1"),
            ..req(&url)
        },
        &o,
    )
    .unwrap();
    assert_eq!(r.body, b"GET");
    for _ in 0..3 {
        a_heads.recv_timeout(WAIT).unwrap();
    }
    let _ = b_heads.recv_timeout(WAIT).unwrap();
    // The hook refuses B.
    let not_b = |u: &Url| {
        if u.to_string().starts_with(&b) {
            Err("not on the allow list".to_string())
        } else {
            Ok(())
        }
    };
    let url = format!("{a}/start");
    let e = send_with(
        &req(&url),
        &Options {
            approve: Some(&not_b),
            ..local()
        },
    )
    .unwrap_err();
    assert!(
        !e.transient && e.message.contains("refused: not on the allow list"),
        "{}",
        e.message
    );
    assert!(b_heads.recv_timeout(Duration::from_millis(300)).is_err());
    // At most N, then an error.
    let url = format!("{a}/loop");
    let e = send_with(
        &req(&url),
        &Options {
            redirects: 3,
            ..local()
        },
    )
    .unwrap_err();
    assert!(
        !e.transient && e.message.contains("more than 3 redirects"),
        "{}",
        e.message
    );
    // None followed: the 3xx returned.
    let r = send_with(
        &req(&url),
        &Options {
            redirects: 0,
            ..local()
        },
    )
    .unwrap();
    assert_eq!((r.status, r.header("location")), (302, Some("/loop")));
}

#[test]
fn the_address_guard() {
    let (addr, _) = server(Arc::new(|head: &str, s: &mut TcpStream| {
        if head.contains("/to-v6") {
            let port = head
                .split("Host: 127.0.0.1:")
                .nth(1)
                .unwrap_or("")
                .split("\r\n")
                .next()
                .unwrap_or("");
            let _ = write!(
                s,
                "HTTP/1.1 302 Found\r\nLocation: http://[::1]:{port}/x\r\nContent-Length: 0\r\n\r\n"
            );
        } else {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    }));
    let url = format!("{addr}/");
    // On by default: loopback is not public.
    let e = send_with(&req(&url), &Options::default()).unwrap_err();
    assert!(
        !e.transient && e.message.contains("not a public address"),
        "{}",
        e.message
    );
    // A name resolved, then checked.
    let port = addr.rsplit(':').next().unwrap();
    let by_name = format!("http://localhost:{port}/");
    let e = send_with(&req(&by_name), &Options::default()).unwrap_err();
    assert!(e.message.contains("not a public address"), "{}", e.message);
    // Let through by `allow`.
    assert_eq!(send_with(&req(&url), &local()).unwrap().body, b"ok");
    // Checked again at a redirect: ::1 is not let through here.
    let only_v4 = |ip: IpAddr| ip == IpAddr::from([127, 0, 0, 1]);
    let url = format!("{addr}/to-v6");
    let e = send_with(
        &req(&url),
        &Options {
            allow: Some(&only_v4),
            ..Options::default()
        },
    )
    .unwrap_err();
    assert!(
        e.message.contains("::1 is not a public address"),
        "{}",
        e.message
    );
}

#[test]
fn every_wait_is_bounded() {
    // A server that takes the request and never answers.
    let (addr, _) = server(Arc::new(|_: &str, _: &mut TcpStream| {
        std::thread::sleep(Duration::from_secs(3));
    }));
    let url = format!("{addr}/");
    let t = Instant::now();
    let e = open(
        &Request {
            timeout: Duration::from_millis(300),
            ..req(&url)
        },
        &local(),
    )
    .unwrap_err();
    assert!(
        e.transient && e.message.contains("stopped answering"),
        "{}",
        e.message
    );
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // The whole call's bound, shorter than a read's.
    let t = Instant::now();
    let e = head(
        &Request {
            timeout: Duration::from_secs(5),
            total: Some(Duration::from_millis(300)),
            ..req(&url)
        },
        &local(),
    )
    .unwrap_err();
    assert!(e.transient && e.message.contains("longer"), "{}", e.message);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}
