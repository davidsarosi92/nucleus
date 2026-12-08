// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! HTTP/2 (RFC 9113) for a server, synchronous: a connection's frames
//! read by one thread, each request handed at its headers — its body read
//! as it comes — to a thread of the connection's, its answer written as it
//! comes, under the peer's flow control.  What gRPC needs, and no more: no server push,
//! priorities ignored, no `CONNECT`.
//!
//! - The connection: the client's preface, then `SETTINGS` both ways (ours:
//!   100 streams at once, a window of 1 MiB, header lists of 64 KiB),
//!   `PING` answered, `GOAWAY` sent on a protocol error.
//! - A request: `HEADERS` (with `CONTINUATION`, padding, a priority
//!   skipped) decoded by HPACK ([`crate::hpack`]), handed to its handler
//!   at once, its body read as it comes ([`Body`]: a frame's bytes at a
//!   time — a bidirectional stream — or whole, 16 MiB at most), the
//!   windows granted again as it is read (a megabyte at a time to the
//!   connection, half a window to a stream, as its handler reads).  A
//!   stream past the limit is refused (`REFUSED_STREAM`).
//!   Requests run on the connection's threads: an idle one, else a new
//!   one; eight wait at most, ten seconds each.
//! - An answer ([`Response`]): headers, data — split to the peer's frame
//!   size, each frame waiting for the stream's and the connection's
//!   windows — and trailers, each written as it comes or, held
//!   ([`Response::hold`]), together.  A stream the client resets is seen
//!   by its handler ([`Response::cancelled`]); its writes fail.
//! - Over TLS, as over TCP: the reader waits on the socket holding
//!   nothing, then reads what came non-blocking with the stream held, so
//!   writes from other threads go out meanwhile.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::Request;
use crate::hpack;

/// The client's first bytes.
pub const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Frame types (RFC 9113 §6).
mod kind {
    pub const DATA: u8 = 0;
    pub const HEADERS: u8 = 1;
    pub const PRIORITY: u8 = 2;
    pub const RST_STREAM: u8 = 3;
    pub const SETTINGS: u8 = 4;
    pub const PUSH_PROMISE: u8 = 5;
    pub const PING: u8 = 6;
    pub const GOAWAY: u8 = 7;
    pub const WINDOW_UPDATE: u8 = 8;
    pub const CONTINUATION: u8 = 9;
}

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY_FLAG: u8 = 0x20;

/// Error codes (RFC 9113 §7).
pub mod code {
    /// Nothing wrong.
    pub const NO_ERROR: u32 = 0;
    /// The peer broke the protocol.
    pub const PROTOCOL_ERROR: u32 = 1;
    /// Something went wrong here.
    pub const INTERNAL_ERROR: u32 = 2;
    /// A window past 2^31 - 1.
    pub const FLOW_CONTROL_ERROR: u32 = 3;
    /// A frame on a stream already closed.
    pub const STREAM_CLOSED: u32 = 5;
    /// A frame larger than allowed.
    pub const FRAME_SIZE_ERROR: u32 = 6;
    /// A stream not taken: too many at once.
    pub const REFUSED_STREAM: u32 = 7;
    /// A stream no longer wanted.
    pub const CANCEL: u32 = 8;
    /// A header block that does not decode.
    pub const COMPRESSION_ERROR: u32 = 9;
    /// More than will be taken.
    pub const ENHANCE_YOUR_CALM: u32 = 11;
}

/// What a server takes.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Streams answered at once.
    pub streams: usize,
    /// A request body's largest size.
    pub body: usize,
    /// A header list's largest size (names, values, and 32 each).
    pub header_list: usize,
    /// How long a write may wait for the peer's window or socket.
    pub write_wait: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            streams: 100,
            body: 16 << 20,
            header_list: 64 << 10,
            write_wait: Duration::from_secs(30),
        }
    }
}

/// Our frames' largest size (the default: we do not raise it).
const MAX_FRAME: usize = 16_384;
/// The window each stream is given.
const STREAM_WINDOW: u32 = 1 << 20;
/// The connection's window.
const CONNECTION_WINDOW: u32 = 16 << 20;
/// A body's bytes are given back to the connection's window this many
/// at a time, and to a stream's half its window at a time: a frame
/// written for each `DATA` read would wake the peer once more for each
/// request.
const CONNECTION_GRANT: u32 = 1 << 20;
const STREAM_GRANT: u32 = STREAM_WINDOW / 2;
/// Frames held by an answer ([`Response::hold`]) go out at this many
/// bytes.
const HELD: usize = 64 << 10;
const MAX_WINDOW: i64 = (1 << 31) - 1;

/// A connection's bytes: TCP, or TLS over it.
pub trait Stream: Read + Write + Send {}

impl<T: Read + Write + Send> Stream for T {}

/// What answers a request: called on a thread of the connection's at the
/// request's headers (its `body` empty), the body read from [`Body`] as
/// it comes.
pub type Handler = Arc<dyn Fn(Request, Body, Response) + Send + Sync>;

/// A stream being answered: its window and whether the peer reset it.
struct Out {
    window: i64,
    reset: bool,
}

struct State {
    /// The connection's send window.
    window: i64,
    /// The peer's `SETTINGS_INITIAL_WINDOW_SIZE`.
    initial: i64,
    /// The peer's `SETTINGS_MAX_FRAME_SIZE`.
    max_frame: usize,
    streams: HashMap<u32, Out>,
    /// The connection ended.
    closed: bool,
}

/// A connection's shared half: the stream written under a lock, the
/// windows.
struct Conn {
    io: Mutex<Box<dyn Stream>>,
    control: TcpStream,
    state: Mutex<State>,
    changed: Condvar,
    limits: Limits,
}

impl Conn {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn io(&self) -> MutexGuard<'_, Box<dyn Stream>> {
        self.io.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Frames written together, nothing between them.
    fn write(&self, frames: &[(u8, u8, u32, &[u8])]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for &(kind, flags, id, payload) in frames {
            put_header(&mut bytes, payload.len(), kind, flags, id);
            bytes.extend_from_slice(payload);
        }
        self.send(&bytes)
    }

    /// Frames already encoded, written at once.
    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let mut io = self.io();
        io.write_all(bytes)?;
        io.flush()
    }

    fn reset(&self, id: u32, code: u32) -> io::Result<()> {
        self.write(&[(kind::RST_STREAM, 0, id, &code.to_be_bytes())])
    }

    fn goaway(&self, last: u32, code: u32, why: &str) -> io::Result<()> {
        let mut p = last.to_be_bytes().to_vec();
        p.extend_from_slice(&code.to_be_bytes());
        p.extend_from_slice(why.as_bytes());
        self.write(&[(kind::GOAWAY, 0, 0, &p)])
    }

    /// A header block as `HEADERS` and `CONTINUATION` frames, together,
    /// put in `out`.
    fn headers(&self, id: u32, fields: &[(&str, &str)], end: bool, out: &mut Vec<u8>) {
        let mut block = Vec::new();
        hpack::encode(fields, &mut block);
        let max = self.state().max_frame;
        let chunks: Vec<&[u8]> = if block.is_empty() {
            vec![&[]]
        } else {
            block.chunks(max).collect()
        };
        let last = chunks.len() - 1;
        let frames: Vec<(u8, u8, u32, &[u8])> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let kind = if i == 0 {
                    kind::HEADERS
                } else {
                    kind::CONTINUATION
                };
                let mut flags = if i == last { END_HEADERS } else { 0 };
                if i == 0 && end {
                    flags |= END_STREAM;
                }
                (kind, flags, id, *c)
            })
            .collect();
        for (kind, flags, id, payload) in frames {
            put_header(out, payload.len(), kind, flags, id);
            out.extend_from_slice(payload);
        }
    }
}

fn put_header(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, id: u32) {
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&(id & 0x7fff_ffff).to_be_bytes());
}

/// The answer to one request.
pub struct Response {
    conn: Arc<Conn>,
    id: u32,
    ended: bool,
    /// Frames not yet written ([`Response::hold`]).
    held: Vec<u8>,
    holding: bool,
}

fn gone() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the stream was reset or the connection ended",
    )
}

impl Response {
    /// Its stream's id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Whether the client reset the stream, or the connection ended.
    pub fn cancelled(&self) -> bool {
        let s = self.conn.state();
        s.closed || s.streams.get(&self.id).is_none_or(|o| o.reset)
    }

    /// From now on its frames are held and written together: when the
    /// answer ends, when 64 KiB are held, before a write waits for the
    /// peer's window, or at [`Response::flush`] — an answer of headers,
    /// a message and trailers in one write, not three.
    pub fn hold(&mut self) {
        self.holding = true;
    }

    /// The frames held, written.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.held);
        self.conn.send(&held)
    }

    /// The frame just put written, unless it is held.
    fn put(&mut self, end: bool) -> io::Result<()> {
        if !self.holding || end || self.held.len() >= HELD {
            self.flush()?;
        }
        Ok(())
    }

    /// Headers (`:status` first; trailers after data); `end`: the last.
    pub fn headers(&mut self, fields: &[(&str, &str)], end: bool) -> io::Result<()> {
        if self.cancelled() {
            return Err(gone());
        }
        self.conn.headers(self.id, fields, end, &mut self.held);
        if end {
            // Let go before the last frame is written: a peer that has
            // read it may open its next stream at once, within the limit.
            self.end();
        }
        self.put(end)?;
        Ok(())
    }

    /// Data, in frames the peer's windows let through; `end`: the last.
    pub fn data(&mut self, mut bytes: &[u8], end: bool) -> io::Result<()> {
        loop {
            let take = {
                let mut s = self.conn.state();
                loop {
                    if s.closed {
                        return Err(gone());
                    }
                    let max = s.max_frame;
                    let conn = s.window;
                    let Some(o) = s.streams.get(&self.id).filter(|o| !o.reset) else {
                        return Err(gone());
                    };
                    let room = conn.min(o.window).min(max as i64).max(0) as usize;
                    if room == 0 && !bytes.is_empty() && !self.held.is_empty() {
                        // What is held goes before waiting: the peer's
                        // window opens as it reads.
                        drop(s);
                        self.flush()?;
                        s = self.conn.state();
                        continue;
                    }
                    if room > 0 || bytes.is_empty() {
                        let take = room.min(bytes.len());
                        s.window -= take as i64;
                        if let Some(o) = s.streams.get_mut(&self.id) {
                            o.window -= take as i64;
                        }
                        break take;
                    }
                    let (next, waited) = self
                        .conn
                        .changed
                        .wait_timeout(s, self.conn.limits.write_wait)
                        .unwrap_or_else(PoisonError::into_inner);
                    s = next;
                    if waited.timed_out() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "the peer's window stayed shut",
                        ));
                    }
                }
            };
            let last = take == bytes.len();
            let flags = if end && last { END_STREAM } else { 0 };
            put_header(&mut self.held, take, kind::DATA, flags, self.id);
            self.held.extend_from_slice(&bytes[..take]);
            if end && last {
                // As for headers: let go before the last frame goes.
                self.end();
            }
            self.put(end && last)?;
            bytes = &bytes[take..];
            if last {
                break;
            }
        }
        if end {
            self.end();
        }
        Ok(())
    }

    fn end(&mut self) {
        self.ended = true;
        self.conn.state().streams.remove(&self.id);
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        if !self.ended {
            let reset = {
                let mut s = self.conn.state();
                let was = s.streams.remove(&self.id);
                !s.closed && was.is_some_and(|o| !o.reset)
            };
            if reset {
                let _ = self.conn.reset(self.id, code::INTERNAL_ERROR);
            }
        }
    }
}

/// A request's body as it comes: its frames' bytes, until its end, read
/// by its handler ([`Body`]).
#[derive(Default)]
struct Inbox {
    parts: Mutex<Parts>,
    ready: Condvar,
}

#[derive(Default)]
struct Parts {
    /// Each `DATA` frame's bytes, and its size as flow control counts it
    /// (its padding too).
    chunks: VecDeque<(Vec<u8>, u32)>,
    /// `END_STREAM` came.
    ended: bool,
    /// The peer reset the stream, the connection ended, or the handler
    /// refused the body.
    gone: bool,
}

impl Inbox {
    fn parts(&self) -> MutexGuard<'_, Parts> {
        self.parts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A frame's bytes; `false`: the body is taken no more.
    fn put(&self, bytes: Vec<u8>, n: u32, end: bool) -> bool {
        let mut p = self.parts();
        if p.gone {
            return false;
        }
        if n > 0 {
            p.chunks.push_back((bytes, n));
        }
        p.ended |= end;
        self.ready.notify_all();
        true
    }

    fn end(&self) {
        self.parts().ended = true;
        self.ready.notify_all();
    }

    fn close(&self) {
        self.parts().gone = true;
        self.ready.notify_all();
    }
}

/// A request's body, read as it comes: a frame's bytes at a time
/// ([`Body::part`]) or whole ([`Body::whole`]).  The stream's window is
/// given back as it is read — a handler that reads nothing holds a
/// window's bytes at most.
pub struct Body {
    conn: Arc<Conn>,
    id: u32,
    inbox: Arc<Inbox>,
    /// Bytes read not yet given back to the stream's window.
    owed: u32,
}

impl Body {
    /// The body's next bytes as they came (a frame's), `None` at its end;
    /// an error if the peer reset the stream or the connection ended.
    pub fn part(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let ((bytes, n), ended) = {
                let mut p = self.inbox.parts();
                loop {
                    if let Some(c) = p.chunks.pop_front() {
                        break (c, p.ended);
                    }
                    if p.gone {
                        return Err(gone());
                    }
                    if p.ended {
                        return Ok(None);
                    }
                    p = self
                        .inbox
                        .ready
                        .wait(p)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            self.owed += n;
            if self.owed >= STREAM_GRANT && !ended {
                self.conn
                    .write(&[(kind::WINDOW_UPDATE, 0, self.id, &self.owed.to_be_bytes())])?;
                self.owed = 0;
            }
            if !bytes.is_empty() {
                return Ok(Some(bytes));
            }
        }
    }

    /// The whole body; one past the server's limit is refused, its stream
    /// reset (`ENHANCE_YOUR_CALM`).
    pub fn whole(&mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(bytes) = self.part()? {
            if out.len() + bytes.len() > self.conn.limits.body {
                self.inbox.close();
                self.conn.state().streams.remove(&self.id);
                self.conn.changed.notify_all();
                let _ = self.conn.reset(self.id, code::ENHANCE_YOUR_CALM);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a request body past the limit",
                ));
            }
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }
}

/// A request's work, run by one of [`Workers`].
type Job = Box<dyn FnOnce() + Send>;

/// How long a thread with nothing to do waits for the next request.
const IDLE_WAIT: Duration = Duration::from_secs(10);
/// Threads kept waiting, at most.
const IDLE_MOST: usize = 8;

/// A connection's threads for its requests: an idle one takes the next
/// request, else one is started — a thread started for each request cost
/// more than the rest of a call by a key.
#[derive(Default)]
struct Workers {
    queue: Mutex<Queue>,
    ready: Condvar,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Threads waiting for a job: always more than the jobs queued, so
    /// each job has one of its own and none waits behind another.
    idle: usize,
    closed: bool,
}

impl Workers {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `job` run on an idle thread, or a new one.
    fn run(self: &Arc<Self>, job: Job) -> io::Result<()> {
        {
            let mut q = self.queue();
            if q.idle > q.jobs.len() {
                q.jobs.push_back(job);
                self.ready.notify_one();
                return Ok(());
            }
        }
        let workers = Arc::clone(self);
        std::thread::Builder::new()
            .name("nucleus-h2".into())
            .spawn(move || {
                job();
                workers.wait();
            })
            .map(|_| ())
    }

    /// A thread's jobs after its first, until none comes for a while.
    fn wait(&self) {
        let mut q = self.queue();
        loop {
            if q.closed || q.idle >= IDLE_MOST {
                return;
            }
            q.idle += 1;
            let job = loop {
                if let Some(job) = q.jobs.pop_front() {
                    break Some(job);
                }
                if q.closed {
                    break None;
                }
                let (next, waited) = self
                    .ready
                    .wait_timeout(q, IDLE_WAIT)
                    .unwrap_or_else(PoisonError::into_inner);
                q = next;
                if waited.timed_out() && q.jobs.is_empty() {
                    break None;
                }
            };
            q.idle -= 1;
            let Some(job) = job else {
                return;
            };
            drop(q);
            job();
            q = self.queue();
        }
    }

    /// The connection ended: the idle threads go.
    fn close(&self) {
        self.queue().closed = true;
        self.ready.notify_all();
    }
}

/// What ended a connection on our side: its `GOAWAY`.
struct Fatal(u32, &'static str);

/// Serves an HTTP/2 connection until it ends: `stream` (TCP or TLS over
/// `control`), its preface not yet read.
pub fn serve(
    mut stream: Box<dyn Stream>,
    control: TcpStream,
    limits: Limits,
    handler: Handler,
) -> io::Result<()> {
    let mut preface = [0u8; 24];
    stream.read_exact(&mut preface)?;
    if &preface != PREFACE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not HTTP/2's preface",
        ));
    }
    control.set_write_timeout(Some(limits.write_wait))?;
    let conn = Arc::new(Conn {
        io: Mutex::new(stream),
        control,
        state: Mutex::new(State {
            window: 65_535,
            initial: 65_535,
            max_frame: MAX_FRAME,
            streams: HashMap::new(),
            closed: false,
        }),
        changed: Condvar::new(),
        limits,
    });
    let mut settings = Vec::new();
    for (id, v) in [
        (0x3u16, limits.streams as u32),
        (0x4, STREAM_WINDOW),
        (0x6, limits.header_list as u32),
    ] {
        settings.extend_from_slice(&id.to_be_bytes());
        settings.extend_from_slice(&v.to_be_bytes());
    }
    conn.write(&[
        (kind::SETTINGS, 0, 0, &settings),
        (
            kind::WINDOW_UPDATE,
            0,
            0,
            &(CONNECTION_WINDOW - 65_535).to_be_bytes(),
        ),
    ])?;
    let mut reader = Reader {
        conn: Arc::clone(&conn),
        buf: Vec::new(),
        at: 0,
        decoder: hpack::Decoder::new(4096),
        incoming: HashMap::new(),
        last: 0,
        handler,
        workers: Arc::default(),
        owed: 0,
    };
    let ended = reader.run();
    reader.workers.close();
    for (_, inbox) in reader.incoming.drain() {
        inbox.close();
    }
    // Every stream's handler sees it ended (`Response::cancelled`).
    conn.state().closed = true;
    conn.changed.notify_all();
    let goaway = match ended {
        Ok(()) => Ok(()),
        Err(Ended::Io(e)) => Err(e),
        Err(Ended::Fatal(Fatal(code, why))) => {
            let _ = conn.goaway(reader.last, code, why);
            Ok(())
        }
    };
    // Closed now, though handlers may still hold it: their writes fail.
    let _ = conn.control.shutdown(std::net::Shutdown::Both);
    goaway
}

enum Ended {
    Io(io::Error),
    Fatal(Fatal),
}

impl From<io::Error> for Ended {
    fn from(e: io::Error) -> Self {
        Ended::Io(e)
    }
}

impl From<Fatal> for Ended {
    fn from(f: Fatal) -> Self {
        Ended::Fatal(f)
    }
}

/// A frame read: its type, flags, stream and payload.
type Frame = (u8, u8, u32, Vec<u8>);

struct Reader {
    conn: Arc<Conn>,
    buf: Vec<u8>,
    at: usize,
    decoder: hpack::Decoder,
    /// The requests whose bodies are still coming.
    incoming: HashMap<u32, Arc<Inbox>>,
    /// The highest stream the client opened.
    last: u32,
    handler: Handler,
    workers: Arc<Workers>,
    /// Bytes read not yet given back to the connection's window.
    owed: u32,
}

impl Reader {
    /// More bytes: what came, read non-blocking with the stream held;
    /// else waited for holding nothing.  `false`: the peer closed.
    fn fill(&mut self) -> io::Result<bool> {
        if self.at > 0 {
            self.buf.drain(..self.at);
            self.at = 0;
        }
        loop {
            let before = self.buf.len();
            {
                let mut io = self.conn.io();
                self.conn.control.set_nonblocking(true)?;
                let mut chunk = [0u8; 16_384];
                let read = loop {
                    match io.read(&mut chunk) {
                        Ok(0) => break Ok(false),
                        Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(true),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => break Err(e),
                    }
                };
                self.conn.control.set_nonblocking(false)?;
                if !read? {
                    return Ok(self.buf.len() > before);
                }
            }
            if self.buf.len() > before {
                return Ok(true);
            }
            self.conn.control.set_read_timeout(None)?;
            if self.conn.control.peek(&mut [0u8])? == 0 {
                return Ok(false);
            }
        }
    }

    /// The next frame: its type, flags, stream and payload.
    fn frame(&mut self) -> Result<Option<Frame>, Ended> {
        loop {
            let have = &self.buf[self.at..];
            if have.len() >= 9 {
                let len = u32::from_be_bytes([0, have[0], have[1], have[2]]) as usize;
                if len > MAX_FRAME {
                    return Err(Fatal(code::FRAME_SIZE_ERROR, "a frame past 16384 bytes").into());
                }
                if have.len() >= 9 + len {
                    let kind = have[3];
                    let flags = have[4];
                    let id = u32::from_be_bytes([have[5], have[6], have[7], have[8]]) & 0x7fff_ffff;
                    let payload = have[9..9 + len].to_vec();
                    self.at += 9 + len;
                    return Ok(Some((kind, flags, id, payload)));
                }
            }
            if !self.fill()? {
                return Ok(None);
            }
        }
    }

    fn run(&mut self) -> Result<(), Ended> {
        loop {
            let Some((kind, flags, id, payload)) = self.frame()? else {
                return Ok(());
            };
            match kind {
                kind::DATA => self.data(flags, id, payload)?,
                kind::HEADERS => self.headers(flags, id, payload)?,
                kind::PRIORITY => {
                    if id == 0 || payload.len() != 5 {
                        return Err(Fatal(code::PROTOCOL_ERROR, "a malformed PRIORITY").into());
                    }
                }
                kind::RST_STREAM => {
                    if id == 0 || payload.len() != 4 {
                        return Err(Fatal(code::PROTOCOL_ERROR, "a malformed RST_STREAM").into());
                    }
                    if id > self.last {
                        return Err(
                            Fatal(code::PROTOCOL_ERROR, "RST_STREAM on an idle stream").into()
                        );
                    }
                    // Marked reset before its handler is woken: one that
                    // ends then must not answer a reset with a reset
                    // (RFC 9113 §5.4.2), as it did when it ran first.
                    if let Some(o) = self.conn.state().streams.get_mut(&id) {
                        o.reset = true;
                    }
                    if let Some(inbox) = self.incoming.remove(&id) {
                        inbox.close();
                    }
                    self.conn.changed.notify_all();
                }
                kind::SETTINGS => self.settings(flags, id, &payload)?,
                kind::PUSH_PROMISE => {
                    return Err(Fatal(code::PROTOCOL_ERROR, "PUSH_PROMISE from a client").into());
                }
                kind::PING => {
                    if id != 0 || payload.len() != 8 {
                        return Err(Fatal(code::PROTOCOL_ERROR, "a malformed PING").into());
                    }
                    if flags & ACK == 0 {
                        self.conn.write(&[(kind::PING, ACK, 0, &payload)])?;
                    }
                }
                kind::GOAWAY => {
                    // The peer opens no more streams; those open are
                    // answered, and the connection ends with its close.
                }
                kind::WINDOW_UPDATE => self.window_update(id, &payload)?,
                kind::CONTINUATION => {
                    return Err(
                        Fatal(code::PROTOCOL_ERROR, "CONTINUATION after a whole block").into(),
                    );
                }
                _ => {}
            }
        }
    }

    /// A frame's payload without its padding.
    fn unpad(flags: u8, payload: &[u8]) -> Result<&[u8], Fatal> {
        if flags & PADDED == 0 {
            return Ok(payload);
        }
        let pad = *payload
            .first()
            .ok_or(Fatal(code::PROTOCOL_ERROR, "padding cut short"))? as usize;
        if pad + 1 > payload.len() {
            return Err(Fatal(code::PROTOCOL_ERROR, "padding past the frame"));
        }
        Ok(&payload[1..payload.len() - pad])
    }

    fn data(&mut self, flags: u8, id: u32, payload: Vec<u8>) -> Result<(), Ended> {
        if id == 0 {
            return Err(Fatal(code::PROTOCOL_ERROR, "DATA on stream 0").into());
        }
        let n = payload.len() as u32;
        let body = Self::unpad(flags, &payload)?;
        // The connection's window given back whatever the stream, a
        // megabyte at a time.
        let mut grants: Vec<(u8, u8, u32, [u8; 4])> = Vec::new();
        self.owed += n;
        if self.owed >= CONNECTION_GRANT {
            grants.push((kind::WINDOW_UPDATE, 0, 0, self.owed.to_be_bytes()));
            self.owed = 0;
        }
        let Some(inbox) = self.incoming.get(&id) else {
            if id > self.last {
                return Err(Fatal(code::PROTOCOL_ERROR, "DATA on an idle stream").into());
            }
            self.send_grants(&grants)?;
            self.conn.reset(id, code::STREAM_CLOSED)?;
            return Ok(());
        };
        // Its handler reads it, giving the stream's window back as it does
        // ([`Body`]); a body it refused is passed over.
        let end = flags & END_STREAM != 0;
        if !inbox.put(body.to_vec(), n, end) || end {
            self.incoming.remove(&id);
        }
        self.send_grants(&grants)?;
        Ok(())
    }

    fn send_grants(&self, grants: &[(u8, u8, u32, [u8; 4])]) -> io::Result<()> {
        if grants.is_empty() {
            return Ok(());
        }
        let frames: Vec<(u8, u8, u32, &[u8])> = grants
            .iter()
            .map(|(k, f, id, p)| (*k, *f, *id, &p[..]))
            .collect();
        self.conn.write(&frames)
    }

    fn headers(&mut self, flags: u8, id: u32, payload: Vec<u8>) -> Result<(), Ended> {
        if id == 0 {
            return Err(Fatal(code::PROTOCOL_ERROR, "HEADERS on stream 0").into());
        }
        let mut block = Self::unpad(flags, &payload)?.to_vec();
        if flags & PRIORITY_FLAG != 0 {
            if block.len() < 5 {
                return Err(Fatal(code::PROTOCOL_ERROR, "a priority cut short").into());
            }
            block.drain(..5);
        }
        let mut done = flags & END_HEADERS != 0;
        while !done {
            let Some((kind, f, cid, more)) = self.frame()? else {
                return Ok(());
            };
            if kind != kind::CONTINUATION || cid != id {
                return Err(Fatal(code::PROTOCOL_ERROR, "a header block interrupted").into());
            }
            block.extend_from_slice(&more);
            if block.len() > self.conn.limits.header_list * 2 {
                return Err(Fatal(code::ENHANCE_YOUR_CALM, "a header block too large").into());
            }
            done = f & END_HEADERS != 0;
        }
        let fields = self
            .decoder
            .decode(&block, self.conn.limits.header_list)
            .map_err(|why| Fatal(code::COMPRESSION_ERROR, why))?;
        let end = flags & END_STREAM != 0;
        if let Some(inbox) = self.incoming.remove(&id) {
            // Trailers: the request ends.
            if !end {
                return Err(Fatal(code::PROTOCOL_ERROR, "trailers without END_STREAM").into());
            }
            inbox.end();
            return Ok(());
        }
        if id.is_multiple_of(2) || id <= self.last {
            return Err(Fatal(code::PROTOCOL_ERROR, "a stream id not new and odd").into());
        }
        self.last = id;
        {
            let mut s = self.conn.state();
            if s.streams.len() >= self.conn.limits.streams {
                drop(s);
                self.conn.reset(id, code::REFUSED_STREAM)?;
                return Ok(());
            }
            let initial = s.initial;
            s.streams.insert(
                id,
                Out {
                    window: initial,
                    reset: false,
                },
            );
        }
        let inbox = Arc::new(Inbox::default());
        if end {
            inbox.end();
        } else {
            self.incoming.insert(id, Arc::clone(&inbox));
        }
        self.dispatch(id, fields, inbox);
        Ok(())
    }

    /// A request handed, at its headers, to a thread of the connection's.
    fn dispatch(&mut self, id: u32, fields: Vec<(String, String)>, inbox: Arc<Inbox>) {
        let mut method = String::new();
        let mut target = String::new();
        let mut headers = Vec::new();
        let mut malformed = false;
        for (k, v) in fields {
            match k.as_str() {
                ":method" => method = v,
                ":path" => target = v,
                ":authority" => headers.push(("host".to_string(), v)),
                ":scheme" => {}
                _ if k.starts_with(':') => malformed = true,
                _ if k.bytes().any(|b| b.is_ascii_uppercase()) => malformed = true,
                _ => headers.push((k, v)),
            }
        }
        if malformed || method.is_empty() || target.is_empty() {
            self.conn.state().streams.remove(&id);
            if let Some(inbox) = self.incoming.remove(&id) {
                inbox.close();
            }
            let _ = self.conn.reset(id, code::PROTOCOL_ERROR);
            return;
        }
        let body = Body {
            conn: Arc::clone(&self.conn),
            id,
            inbox,
            owed: 0,
        };
        let response = Response {
            conn: Arc::clone(&self.conn),
            id,
            ended: false,
            held: Vec::new(),
            holding: false,
        };
        let req = Request {
            method,
            target,
            version: "HTTP/2".into(),
            headers,
            body: Vec::new(),
        };
        let handler = Arc::clone(&self.handler);
        if self
            .workers
            .run(Box::new(move || handler(req, body, response)))
            .is_err()
        {
            // The response, dropped unanswered, resets the stream.
        }
    }

    fn settings(&mut self, flags: u8, id: u32, payload: &[u8]) -> Result<(), Ended> {
        if id != 0 {
            return Err(Fatal(code::PROTOCOL_ERROR, "SETTINGS on a stream").into());
        }
        if flags & ACK != 0 {
            if !payload.is_empty() {
                return Err(Fatal(code::FRAME_SIZE_ERROR, "a SETTINGS ack with a payload").into());
            }
            return Ok(());
        }
        if !payload.len().is_multiple_of(6) {
            return Err(Fatal(code::FRAME_SIZE_ERROR, "a malformed SETTINGS").into());
        }
        {
            let mut s = self.conn.state();
            for p in payload.chunks(6) {
                let key = u16::from_be_bytes([p[0], p[1]]);
                let value = u32::from_be_bytes([p[2], p[3], p[4], p[5]]);
                match key {
                    0x4 => {
                        if value as i64 > MAX_WINDOW {
                            return Err(
                                Fatal(code::FLOW_CONTROL_ERROR, "a window past 2^31 - 1").into()
                            );
                        }
                        let delta = value as i64 - s.initial;
                        s.initial = value as i64;
                        for o in s.streams.values_mut() {
                            o.window += delta;
                        }
                    }
                    0x5 => {
                        if !(16_384..=16_777_215).contains(&value) {
                            return Err(
                                Fatal(code::PROTOCOL_ERROR, "a frame size out of range").into()
                            );
                        }
                        s.max_frame = value as usize;
                    }
                    0x2 if value > 1 => {
                        return Err(Fatal(code::PROTOCOL_ERROR, "ENABLE_PUSH not 0 or 1").into());
                    }
                    _ => {}
                }
            }
        }
        self.conn.changed.notify_all();
        self.conn.write(&[(kind::SETTINGS, ACK, 0, &[])])?;
        Ok(())
    }

    fn window_update(&mut self, id: u32, payload: &[u8]) -> Result<(), Ended> {
        if payload.len() != 4 {
            return Err(Fatal(code::FRAME_SIZE_ERROR, "a malformed WINDOW_UPDATE").into());
        }
        let n = (u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7fff_ffff)
            as i64;
        let mut s = self.conn.state();
        if id == 0 {
            if n == 0 {
                return Err(Fatal(code::PROTOCOL_ERROR, "a window increment of 0").into());
            }
            s.window += n;
            if s.window > MAX_WINDOW {
                return Err(Fatal(code::FLOW_CONTROL_ERROR, "a window past 2^31 - 1").into());
            }
        } else if let Some(o) = s.streams.get_mut(&id) {
            let reset = if n == 0 {
                Some(code::PROTOCOL_ERROR)
            } else {
                o.window += n;
                (o.window > MAX_WINDOW).then_some(code::FLOW_CONTROL_ERROR)
            };
            if let Some(c) = reset {
                o.reset = true;
                drop(s);
                self.conn.changed.notify_all();
                self.conn.reset(id, c)?;
                return Ok(());
            }
        } else if id > self.last {
            return Err(Fatal(code::PROTOCOL_ERROR, "WINDOW_UPDATE on an idle stream").into());
        }
        drop(s);
        self.conn.changed.notify_all();
        Ok(())
    }
}
