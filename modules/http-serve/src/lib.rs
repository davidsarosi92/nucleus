// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! HTTP/1.1 requests read, and WebSocket spoken, for nucleus's front-end
//! modules (PLAN.md §M16.6b): the web console, `ncp` over WebSocket and
//! HTTP, GraphQL, REST.  The standard library only (SHA-1 and base64 from
//! `nucleus-crypto`).
//!
//! - [`read_request`] reads one request: its head (at most
//!   [`Limits::head`]) and a body by `Content-Length` (at most
//!   [`Limits::body`]); malformed ones are `InvalidData`.
//! - [`websocket`]: the opening handshake (RFC 6455 §4) and the frames
//!   (§5), as messages or as a byte stream of binary messages.

use std::io::{self, BufRead, Read};

pub mod h2;
pub mod hpack;
pub mod websocket;

/// How much of a request is read at most.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Its head: the request line and the headers.
    pub head: usize,
    /// Its body.
    pub body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            head: 16 << 10,
            body: 1 << 20,
        }
    }
}

/// An HTTP request.
#[derive(Clone, Debug)]
pub struct Request {
    /// `GET`, `POST`, …
    pub method: String,
    /// The request target: a path, and a query after `?`.
    pub target: String,
    /// `HTTP/1.1` or `HTTP/1.0`.
    pub version: String,
    /// The headers, as they came.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

impl Request {
    /// The target's path.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("/")
    }

    /// The target's query, after `?` (empty when none).
    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, q)| q)
    }

    /// A parameter of the query (`?database=app&version=10`), decoded
    /// (`%xx`, `+` a space); the first when it is repeated.  `None` when
    /// absent or not UTF-8 once decoded.
    pub fn param(&self, name: &str) -> Option<String> {
        self.query()
            .split('&')
            .filter_map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (decode(k)? == name).then(|| decode(v))
            })
            .next()
            .flatten()
    }

    /// A header's value, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether a header holds `token` in its comma-separated list (as
    /// `Connection: keep-alive, Upgrade`), in any case.
    pub fn header_has(&self, name: &str, token: &str) -> bool {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .flat_map(|(_, v)| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case(token))
    }

    /// A cookie's value.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .flat_map(|(_, v)| v.split(';'))
            .filter_map(|c| c.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v)
    }

    /// Whether the connection stays open after the reply.
    pub fn keep_alive(&self) -> bool {
        match self.version.as_str() {
            "HTTP/1.1" => !self.header_has("connection", "close"),
            _ => self.header_has("connection", "keep-alive"),
        }
    }
}

/// A query string's part decoded: `%xx` its byte, `+` a space (the form
/// encoding).  `None` when malformed or not UTF-8.
pub fn decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => {
                let hex = [bytes.next()?, bytes.next()?];
                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

/// A malformed request's error (`InvalidData`).
pub fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// The next request on a connection; `None` at its end.
pub fn read_request(r: &mut impl BufRead, limits: Limits) -> io::Result<Option<Request>> {
    read_request_then(r, limits, || {})
}

/// [`read_request`], calling `after_head` once the request's head is read,
/// before its body: a server bounds the head's time as a whole (nginx's
/// `client_header_timeout`; a head sent a byte at a time, or blank lines
/// before it, outlasts a timeout of each read) and the body's by each
/// read (`client_body_timeout`), a large upload on a slow link taking as
/// long as it takes.
pub fn read_request_then(
    r: &mut impl BufRead,
    limits: Limits,
    after_head: impl FnOnce(),
) -> io::Result<Option<Request>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        let n = r
            .take((limits.head - head.len()) as u64 + 1)
            .read_until(b'\n', &mut head)?;
        if n == 0 {
            if head.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        if head.len() > limits.head {
            return Err(bad("the request's head is too long"));
        }
        let line = &head[before..];
        // A blank line ends the head (leading ones are skipped, RFC 9112 2.2).
        if line == b"\r\n" || line == b"\n" {
            if before == 0 {
                head.clear();
                continue;
            }
            break;
        }
    }
    let head = std::str::from_utf8(&head).map_err(|_| bad("the request's head is not UTF-8"))?;
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(bad("a malformed request line"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(bad("HTTP/1.x only"));
    }
    let mut headers = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| bad("a malformed header"))?;
        if k.is_empty() || k.contains(char::is_whitespace) {
            return Err(bad("a malformed header"));
        }
        headers.push((k.to_string(), v.trim().to_string()));
    }
    let mut req = Request {
        method: method.to_string(),
        target: target.to_string(),
        version: version.to_string(),
        headers,
        body: Vec::new(),
    };
    if req.header("transfer-encoding").is_some() {
        return Err(bad("chunked bodies are not taken: send Content-Length"));
    }
    let length = match req.header("content-length") {
        Some(l) => l
            .parse::<usize>()
            .map_err(|_| bad("a malformed Content-Length"))?,
        None => 0,
    };
    if length > limits.body {
        return Err(bad("the request's body is too large"));
    }
    after_head();
    req.body = vec![0; length];
    r.read_exact(&mut req.body)?;
    Ok(Some(req))
}

/// A status's reason phrase (the ones nucleus's front ends answer).
pub fn reason(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        426 => "Upgrade Required",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn parse(text: &str) -> io::Result<Option<Request>> {
        read_request(&mut BufReader::new(text.as_bytes()), Limits::default())
    }

    /// `after_head` is called once the head is read, before the body: a
    /// reader that fails inside the body has called it; one that fails in
    /// the head has not.
    #[test]
    fn the_head_is_told_apart_from_the_body() {
        let mut called = false;
        let mut r = BufReader::new(&b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab"[..]);
        assert!(read_request_then(&mut r, Limits::default(), || called = true).is_err());
        assert!(called, "the head was whole");
        let mut called = false;
        let mut r = BufReader::new(&b"\r\n\r\nGET / HTTP/1.1\r\nHost: x"[..]);
        assert!(read_request_then(&mut r, Limits::default(), || called = true).is_err());
        assert!(!called, "the head was not");
    }

    #[test]
    fn requests_are_read() {
        let r = parse(
            "POST /api/query?x=1 HTTP/1.1\r\nHost: localhost:20036\r\nCookie: a=1; sid=abc\r\n\
             Connection: keep-alive, Upgrade\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap()
        .unwrap();
        assert_eq!((r.method.as_str(), r.path()), ("POST", "/api/query"));
        assert_eq!(r.query(), "x=1");
        assert_eq!(r.cookie("sid"), Some("abc"));
        assert_eq!(r.header("HOST"), Some("localhost:20036"));
        assert!(r.header_has("connection", "upgrade"));
        assert!(!r.header_has("connection", "close"));
        assert_eq!(r.body, b"{}");
        assert!(r.keep_alive());
        assert_eq!(r.param("x").as_deref(), Some("1"));
        assert_eq!(r.param("y"), None);
        assert!(parse("").unwrap().is_none());
        let r = parse("GET / HTTP/1.0\r\n\r\n").unwrap().unwrap();
        assert!(!r.keep_alive() && r.query().is_empty());
    }

    #[test]
    fn query_parameters_are_decoded() {
        let r = parse(
            "GET /ncp?database=my%20db&a+b=c+d&e&x=%C3%A9&x=2&bad=%zz&cut=%4 HTTP/1.1\r\n\r\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.param("database").as_deref(), Some("my db"));
        assert_eq!(r.param("a b").as_deref(), Some("c d"));
        assert_eq!(r.param("e").as_deref(), Some(""));
        assert_eq!(r.param("x").as_deref(), Some("é"));
        assert_eq!(r.param("bad"), None);
        assert_eq!(r.param("cut"), None);
        assert_eq!(decode("%ff"), None);
    }

    #[test]
    fn malformed_requests_are_refused() {
        for text in [
            "GET /\r\n\r\n",
            "GET / HTTP/2\r\n\r\n",
            "GET / HTTP/1.1\r\nno colon\r\n\r\n",
            "GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            let e = parse(text).map(|_| ()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{text:?}");
        }
        let limits = Limits::default();
        let long = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(limits.head));
        assert!(parse(&long).is_err());
        let big = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            limits.body + 1
        );
        assert!(parse(&big).is_err());
    }
}
