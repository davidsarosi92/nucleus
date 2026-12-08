// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! WebSocket (RFC 6455): the opening handshake, then frames.
//!
//! - A server checks a request with [`is_upgrade`] and answers it with
//!   [`accept`]; a client opens one with [`connect`].
//! - [`WebSocket`] speaks the frames over a stream: whole messages
//!   ([`WebSocket::read_message`], [`WebSocket::send`]), or, through
//!   `Read` and `Write`, a byte stream carried in binary messages (how
//!   `ncp` goes over it: message boundaries mean nothing).
//! - A client masks what it sends and a server requires it (§5.3); pings
//!   are answered; a close is answered and ends the reading; a message
//!   past [`MAX_MESSAGE`] closes the connection (1009).
//! - A read the stream times out (or, non-blocking, would block) leaves
//!   it as it was — the frame and the message begun are kept, and the
//!   next read goes on with them ([`timed_out`]): a reader may wait a
//!   while, let a writer in, and read again.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};

use crate::{Limits, Request, bad, read_request};

/// What a key is joined with before its digest (§1.3).
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The largest message taken (its fragments together).
pub const MAX_MESSAGE: usize = 64 << 20;

/// `Sec-WebSocket-Accept` for a client's `Sec-WebSocket-Key`.
pub fn accept_key(key: &str) -> String {
    nucleus_crypto::base64_encode(&nucleus_crypto::sha1(format!("{key}{GUID}").as_bytes()))
}

/// Whether `req` asks to open a WebSocket (§4.2.1): a `GET` with
/// `Upgrade: websocket`, `Connection: Upgrade`, version 13 and a key.
pub fn is_upgrade(req: &Request) -> bool {
    req.method == "GET"
        && req.header_has("upgrade", "websocket")
        && req.header_has("connection", "upgrade")
        && req.header("sec-websocket-version") == Some("13")
        && req.header("sec-websocket-key").is_some()
}

/// The subprotocols a client offers (`Sec-WebSocket-Protocol`).
pub fn protocols(req: &Request) -> Vec<String> {
    req.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-protocol"))
        .flat_map(|(_, v)| v.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Answers an upgrade request (`101 Switching Protocols`), naming
/// `protocol` if the client offered it.
pub fn accept(req: &Request, w: &mut impl Write, protocol: Option<&str>) -> io::Result<()> {
    let key = req
        .header("sec-websocket-key")
        .ok_or_else(|| bad("no Sec-WebSocket-Key"))?;
    let mut head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n",
        accept_key(key)
    );
    if let Some(p) = protocol.filter(|p| protocols(req).iter().any(|o| o == p)) {
        head.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.flush()
}

/// Opens a WebSocket as a client over `stream`: the handshake for `path`
/// at `host`, offering `protocol`.  The bytes read past the server's
/// answer (frames sent at once) are returned, for [`WebSocket::client`].
pub fn connect<S: Read + Write>(
    stream: &mut S,
    host: &str,
    path: &str,
    protocol: Option<&str>,
) -> io::Result<Vec<u8>> {
    let mut nonce = [0u8; 16];
    fill_random(&mut nonce);
    let key = nucleus_crypto::base64_encode(&nonce);
    let mut head = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(p) = protocol {
        head.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    let mut r = BufReader::new(&mut *stream);
    // The answer reads as a request does: a first line, headers.
    let answer = read_answer(&mut r)?;
    if !answer.method.starts_with("HTTP/1.") || answer.target != "101" {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("no WebSocket: the server answered {}", answer.target),
        ));
    }
    if answer.header("sec-websocket-accept") != Some(accept_key(&key).as_str()) {
        return Err(bad("the server's Sec-WebSocket-Accept is wrong"));
    }
    Ok(r.buffer().to_vec())
}

/// A response's head read as a request's: `method` is its version,
/// `target` its status.
fn read_answer(r: &mut impl BufRead) -> io::Result<Request> {
    // The reason dropped: a line of three parts, as a request's.
    let mut line = Vec::new();
    r.read_until(b'\n', &mut line)?;
    let text = String::from_utf8_lossy(&line);
    let mut parts = text.trim_end().splitn(3, ' ');
    let first = format!(
        "{} {} {}\r\n",
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        "HTTP/1.1"
    );
    let mut rest = Vec::new();
    loop {
        let before = rest.len();
        if r.read_until(b'\n', &mut rest)? == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        if rest.len() > Limits::default().head {
            return Err(bad("the answer's head is too long"));
        }
        if &rest[before..] == b"\r\n" || &rest[before..] == b"\n" {
            break;
        }
    }
    let mut whole = first.into_bytes();
    whole.extend_from_slice(&rest);
    let req = read_request(&mut BufReader::new(&whole[..]), Limits::default())?
        .ok_or_else(|| bad("no answer"))?;
    Ok(req)
}

/// Random bytes from the process's randomly keyed hasher (the masks need
/// to be unpredictable to a page, not secret).
fn fill_random(out: &mut [u8]) {
    let state = RandomState::new();
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = state.build_hasher();
        h.write_usize(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        let x = h.finish().to_le_bytes();
        chunk.copy_from_slice(&x[..chunk.len()]);
    }
}

/// Which end of the connection this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// It accepted the handshake: what it reads is masked.
    Server,
    /// It opened it: what it sends is masked.
    Client,
}

/// Whether a read failed only for time — the stream's read timeout, or a
/// non-blocking stream's nothing yet — and may be tried again.
pub fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// A whole message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// A text message (UTF-8); else binary.
    pub text: bool,
    /// Its payload.
    pub data: Vec<u8>,
}

const CONTINUATION: u8 = 0x0;
const TEXT: u8 = 0x1;
const BINARY: u8 = 0x2;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
const PONG: u8 = 0xA;

/// A WebSocket over `S`, after the handshake.
pub struct WebSocket<S> {
    inner: S,
    role: Role,
    /// Bytes read from `inner` and not yet used; the frame being read
    /// began at `start`.
    raw: Vec<u8>,
    at: usize,
    start: usize,
    /// A message whose first fragments came, its last not yet.
    partial: Option<Message>,
    /// The other side's close: its code and why.
    received: Option<(u16, String)>,
    /// Of the binary message being read as a byte stream: its payload,
    /// and how much of it was read.
    payload: Vec<u8>,
    pos: usize,
    /// A close was received (reading is over) / sent.
    closed: bool,
    close_sent: bool,
}

impl<S: Read + Write> WebSocket<S> {
    /// A server's end; `prefix` the bytes read past the handshake.
    pub fn server(inner: S, prefix: Vec<u8>) -> Self {
        Self::new(inner, Role::Server, prefix)
    }

    /// A client's end; `prefix` what [`connect`] returned.
    pub fn client(inner: S, prefix: Vec<u8>) -> Self {
        Self::new(inner, Role::Client, prefix)
    }

    fn new(inner: S, role: Role, prefix: Vec<u8>) -> Self {
        Self {
            inner,
            role,
            raw: prefix,
            at: 0,
            start: 0,
            partial: None,
            received: None,
            payload: Vec::new(),
            pos: 0,
            closed: false,
            close_sent: false,
        }
    }

    /// The other side's close, once it came: its code and why.
    pub fn close_received(&self) -> Option<(u16, &str)> {
        self.received.as_ref().map(|(c, w)| (*c, w.as_str()))
    }

    /// The stream it is over.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// `n` bytes from the connection.
    fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.raw.len() - self.at < n {
            // What came before the frame being read is used: dropped.
            if self.start > 0 {
                self.raw.drain(..self.start);
                self.at -= self.start;
                self.start = 0;
            }
            let mut buf = [0u8; 16 << 10];
            let got = self.inner.read(&mut buf)?;
            if got == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            self.raw.extend_from_slice(&buf[..got]);
        }
        let out = self.raw[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(out)
    }

    /// Fails the connection: a close with `code` sent, an error returned.
    fn fail(&mut self, code: u16, why: &str) -> io::Error {
        let _ = self.close(code);
        self.closed = true;
        bad(why)
    }

    /// The next frame: (fin, opcode, payload).  A read that timed out
    /// leaves the frame to be read again whole.
    fn frame(&mut self) -> io::Result<(bool, u8, Vec<u8>)> {
        self.start = self.at;
        let frame = self.frame_from_start();
        if let Err(e) = &frame
            && timed_out(e)
        {
            self.at = self.start;
        }
        frame
    }

    fn frame_from_start(&mut self) -> io::Result<(bool, u8, Vec<u8>)> {
        let head = self.take(2)?;
        let (fin, rsv, opcode) = (head[0] & 0x80 != 0, head[0] & 0x70, head[0] & 0x0f);
        let masked = head[1] & 0x80 != 0;
        if rsv != 0 {
            return Err(self.fail(1002, "a WebSocket frame with reserved bits (no extension)"));
        }
        if masked != (self.role == Role::Server) {
            return Err(self.fail(1002, "a WebSocket frame masked wrongly for its side"));
        }
        let len = match head[1] & 0x7f {
            126 => u16::from_be_bytes(self.take(2)?.try_into().expect("2")) as u64,
            127 => u64::from_be_bytes(self.take(8)?.try_into().expect("8")),
            n => n as u64,
        };
        if opcode >= CLOSE && (len > 125 || !fin) {
            return Err(self.fail(1002, "a WebSocket control frame too long or fragmented"));
        }
        if len > MAX_MESSAGE as u64 {
            return Err(self.fail(1009, "a WebSocket message too large"));
        }
        let mask = if masked { Some(self.take(4)?) } else { None };
        let mut payload = self.take(len as usize)?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Ok((fin, opcode, payload))
    }

    /// The next whole message; `None` once the other side closed (its
    /// close answered).  Pings are answered on the way.
    pub fn read_message(&mut self) -> io::Result<Option<Message>> {
        let mut message: Option<Message> = self.partial.take();
        loop {
            if self.closed {
                return Ok(None);
            }
            let (fin, opcode, payload) = match self.frame() {
                Ok(f) => f,
                Err(e) => {
                    // Its fragments so far kept for the next read.
                    self.partial = message;
                    return Err(e);
                }
            };
            match opcode {
                PING => {
                    self.write_frame(PONG, &payload)?;
                    continue;
                }
                PONG => continue,
                CLOSE => {
                    self.closed = true;
                    // Its code echoed (none if it gave none).
                    let code = payload
                        .get(..2)
                        .map_or(1000, |c| u16::from_be_bytes([c[0], c[1]]));
                    let why = String::from_utf8_lossy(payload.get(2..).unwrap_or_default());
                    self.received = Some((code, why.into_owned()));
                    let _ = self.close(code);
                    return Ok(None);
                }
                TEXT | BINARY if message.is_none() => {
                    message = Some(Message {
                        text: opcode == TEXT,
                        data: payload,
                    });
                }
                CONTINUATION if message.is_some() => {
                    let m = message.as_mut().expect("a message");
                    if m.data.len() + payload.len() > MAX_MESSAGE {
                        return Err(self.fail(1009, "a WebSocket message too large"));
                    }
                    m.data.extend_from_slice(&payload);
                }
                _ => {
                    return Err(self.fail(1002, "a WebSocket frame out of order"));
                }
            }
            if fin {
                let m = message.take().expect("a message");
                if m.text && std::str::from_utf8(&m.data).is_err() {
                    return Err(self.fail(1007, "a WebSocket text message not UTF-8"));
                }
                return Ok(Some(m));
            }
        }
    }

    /// Sends a whole message, in one frame.
    pub fn send(&mut self, text: bool, data: &[u8]) -> io::Result<()> {
        self.write_frame(if text { TEXT } else { BINARY }, data)?;
        self.inner.flush()
    }

    /// Sends a close with `code` (once); reading goes on until the other
    /// side's.
    pub fn close(&mut self, code: u16) -> io::Result<()> {
        self.close_because(code, "")
    }

    /// Sends a close with `code` and why (at most 123 bytes of it, §5.5.1).
    pub fn close_because(&mut self, code: u16, reason: &str) -> io::Result<()> {
        if self.close_sent {
            return Ok(());
        }
        self.close_sent = true;
        let mut end = reason.len().min(123);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(&reason.as_bytes()[..end]);
        self.write_frame(CLOSE, &payload)?;
        self.inner.flush()
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | opcode);
        let mask_bit = if self.role == Role::Client { 0x80 } else { 0 };
        match payload.len() {
            n @ 0..=125 => out.push(mask_bit | n as u8),
            n @ 126..=0xffff => {
                out.push(mask_bit | 126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(mask_bit | 127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        if self.role == Role::Client {
            let mut mask = [0u8; 4];
            fill_random(&mut mask);
            out.extend_from_slice(&mask);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        } else {
            out.extend_from_slice(payload);
        }
        self.inner.write_all(&out)
    }
}

/// Binary messages' payloads, read as one byte stream (a text message is
/// refused: 1003).
impl<S: Read + Write> Read for WebSocket<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.payload.len() {
            match self.read_message()? {
                None => return Ok(0),
                Some(m) if m.text => {
                    return Err(self.fail(1003, "a text message where binary ones are spoken"));
                }
                Some(m) => {
                    self.payload = m.data;
                    self.pos = 0;
                }
            }
        }
        let n = buf.len().min(self.payload.len() - self.pos);
        buf[..n].copy_from_slice(&self.payload[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// What is written goes as binary messages, a write a message.
impl<S: Read + Write> Write for WebSocket<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.write_frame(BINARY, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A stream reading `input` and keeping what is written.
    struct Pipe {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // A byte at a time: every frame split everywhere.
            let n = buf.len().min(1);
            self.input.read(&mut buf[..n])
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn pipe(input: Vec<u8>) -> Pipe {
        Pipe {
            input: Cursor::new(input),
            output: Vec::new(),
        }
    }

    /// What a client sends for `messages`, each split into frames of at
    /// most `size` bytes.
    fn sent(messages: &[(bool, &[u8])], size: usize) -> Vec<u8> {
        let mut c = WebSocket::client(pipe(Vec::new()), Vec::new());
        for (text, data) in messages {
            let chunks: Vec<&[u8]> = if data.is_empty() {
                vec![&[][..]]
            } else {
                data.chunks(size).collect()
            };
            for (i, chunk) in chunks.iter().enumerate() {
                let opcode = match (i, *text) {
                    (0, true) => TEXT,
                    (0, false) => BINARY,
                    _ => CONTINUATION,
                };
                let fin = i + 1 == chunks.len();
                // Written as write_frame does, the FIN bit as it falls.
                let before = c.inner.output.len();
                c.write_frame(opcode, chunk).unwrap();
                if !fin {
                    c.inner.output[before] &= 0x7f;
                }
            }
        }
        c.inner.output
    }

    #[test]
    fn the_handshake_is_rfc_6455_s() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let req = read_request(
            &mut BufReader::new(
                &b"GET /ncp HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
                   Sec-WebSocket-Protocol: chat, ncp\r\n\r\n"[..],
            ),
            Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert!(is_upgrade(&req));
        let mut out = Vec::new();
        accept(&req, &mut out, Some("ncp")).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("HTTP/1.1 101 "), "{out}");
        assert!(out.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
        assert!(out.contains("Sec-WebSocket-Protocol: ncp\r\n"));
        let mut not = req.clone();
        not.headers.retain(|(k, _)| k != "Sec-WebSocket-Version");
        assert!(!is_upgrade(&not));
    }

    #[test]
    fn messages_come_whole_from_frames_split_anywhere() {
        let big = (0..70_000u32).map(|i| i as u8).collect::<Vec<_>>();
        let messages: Vec<(bool, &[u8])> = vec![
            (false, b"hello"),
            (true, "szia, világ".as_bytes()),
            (false, &big),
            (false, b""),
        ];
        for size in [1, 7, 125, 126, 65_536, 1 << 20] {
            let mut s = WebSocket::server(pipe(sent(&messages, size)), Vec::new());
            for (text, data) in &messages {
                let m = s.read_message().unwrap().unwrap();
                assert_eq!((m.text, &m.data[..]), (*text, *data), "size {size}");
            }
            // The stream's end, without a close: an error.
            assert!(s.read_message().is_err());
        }
    }

    /// A stream that times out before each byte it gives.
    struct Slow {
        input: Cursor<Vec<u8>>,
        ready: bool,
        output: Vec<u8>,
    }

    impl Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.ready = !self.ready;
            if self.ready {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = buf.len().min(1);
            self.input.read(&mut buf[..n])
        }
    }

    impl Write for Slow {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_read_that_times_out_loses_nothing() {
        let big = vec![7u8; 70_000];
        let input = sent(&[(true, b"hello"), (false, &big), (true, b"fragmented")], 4);
        let slow = Slow {
            input: Cursor::new(input),
            ready: false,
            output: Vec::new(),
        };
        let mut s = WebSocket::server(slow, Vec::new());
        let mut got = Vec::new();
        let mut timeouts = 0;
        loop {
            match s.read_message() {
                Ok(Some(m)) => got.push(m),
                Ok(None) => break,
                Err(e) if timed_out(&e) => timeouts += 1,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("{e}"),
            }
        }
        assert!(timeouts > 1000, "{timeouts}");
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].data, b"hello");
        assert_eq!(got[1].data, big);
        assert!(!got[1].text);
        assert_eq!(got[2].data, b"fragmented");
        // What was read and used is not kept.
        assert!(s.raw.len() < 16, "{}", s.raw.len());
    }

    #[test]
    fn a_close_says_why_within_its_limit() {
        let mut s = WebSocket::server(pipe(Vec::new()), Vec::new());
        s.close_because(4409, &"é".repeat(100)).unwrap();
        let out = &s.inner.output;
        // FIN + close, then a length of 2 + 122 (61 two-byte characters).
        assert_eq!(out[..4], [0x88, 124, 0x11, 0x39]);
        assert_eq!(out.len(), 2 + 124);
        assert!(std::str::from_utf8(&out[4..]).is_ok());
    }

    #[test]
    fn pings_are_answered_and_a_close_ends_it() {
        let mut c = WebSocket::client(pipe(Vec::new()), Vec::new());
        c.write_frame(PING, b"p").unwrap();
        c.write_frame(BINARY, b"ab").unwrap();
        c.write_frame(CLOSE, &1001u16.to_be_bytes()).unwrap();
        let mut s = WebSocket::server(pipe(c.inner.output), Vec::new());
        // Read as a byte stream.
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"ab");
        // A pong with the ping's payload, then the close echoed.
        assert_eq!(s.inner.output, [0x8a, 1, b'p', 0x88, 2, 0x03, 0xe9]);
        s.write_all(b"xyz").unwrap();
        assert_eq!(&s.inner.output[7..], [0x82, 3, b'x', b'y', b'z']);
    }

    #[test]
    fn frames_against_the_rules_close_it() {
        let unmasked = vec![0x82, 1, b'a'];
        let mut text_in_stream = sent(&[(true, b"t")], 10);
        text_in_stream.extend(sent(&[(false, b"b")], 10));
        let long_ping = {
            let mut c = WebSocket::client(pipe(Vec::new()), Vec::new());
            c.write_frame(PING, &[0; 126]).unwrap();
            c.inner.output
        };
        let mut continuation_first = sent(&[(false, b"x")], 10);
        continuation_first[0] = 0x80 | CONTINUATION;
        let mut reserved = sent(&[(false, b"x")], 10);
        reserved[0] |= 0x40;
        let mut not_utf8 = sent(&[(true, b"\xff")], 10);
        not_utf8.truncate(not_utf8.len());
        for (input, code) in [
            (unmasked, 1002u16),
            (long_ping, 1002),
            (continuation_first, 1002),
            (reserved, 1002),
            (not_utf8, 1007),
        ] {
            let mut s = WebSocket::server(pipe(input), Vec::new());
            let e = s.read_message().unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                s.inner.output,
                [0x88, 2, (code >> 8) as u8, code as u8],
                "{e}"
            );
        }
        // A text message read as a byte stream: 1003.
        let mut s = WebSocket::server(pipe(text_in_stream), Vec::new());
        assert!(s.read(&mut [0; 4]).is_err());
        assert_eq!(s.inner.output, [0x88, 2, 0x03, 0xeb]);
        // A frame past the limit, by its length alone.
        let mut huge = vec![0x82, 0x80 | 127];
        huge.extend_from_slice(&(MAX_MESSAGE as u64 + 1).to_be_bytes());
        let mut s = WebSocket::server(pipe(huge), Vec::new());
        assert!(s.read_message().is_err());
        assert_eq!(s.inner.output, [0x88, 2, 0x03, 0xf1]);
    }

    #[test]
    fn a_client_and_a_server_talk() {
        // The client's handshake against accept's answer.
        let mut answer = Vec::new();
        let server_side = |request: &[u8], answer: &mut Vec<u8>| {
            let req = read_request(&mut BufReader::new(request), Limits::default())
                .unwrap()
                .unwrap();
            assert!(is_upgrade(&req) && protocols(&req) == ["ncp"]);
            accept(&req, answer, Some("ncp")).unwrap();
        };
        // First the client's request, to answer it.
        let mut probe = pipe(Vec::new());
        let _ = connect(&mut probe, "h", "/ncp", Some("ncp"));
        server_side(&probe.output, &mut answer);
        // The accept key matches only the key it was made for: a fresh
        // connect sends another key, so its check fails.
        let mut again = pipe(answer.clone());
        let e = connect(&mut again, "h", "/ncp", Some("ncp")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut refused = pipe(b"HTTP/1.1 404 Not Found\r\n\r\n".to_vec());
        let e = connect(&mut refused, "h", "/ncp", None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
    }
}
