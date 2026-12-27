// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! The nucleus protocol's wire format (`ncp`, DOCS.md §10), defined once
//! for both ends: the server (`nucleus-server`) and the Rust driver
//! (`nucleus-client`) each map their own values onto it.
//!
//! What is here: the protocol's versions, its message kinds and value
//! tags; frames (a kind, a `u32` length, the body); reading a body's
//! fields ([`Reader`]); a value's encoding ([`put`]) and decoding
//! ([`read_value`] into a [`WireValue`]); the columnar layout's widths
//! and padding ([`columnar`]).  Every integer is little-endian.  No
//! dependencies, no I/O but [`read_frame`]'s.

use std::io::{self, Read};

/// The newest protocol version.  2 adds registered types (tag 11); 3
/// tags 12–20; 4 SCRAM-SHA-256 logins; 5 a hint in `E`; 6 streaming
/// (`S`, `F`, `c`) and a fetch size in `Q`; 7 columnar results (`B`) and
/// `COPY … FROM STDIN` (`I`, `d`, `e`, `f`); 8 a subject's key presented
/// or given into its user's keeping (`k`); 9 requests on a collection's
/// documents (`O`); 10 waiting on a stream (`w`); 11 replication (`L`:
/// the connection becomes a replica's stream, [`replication`]); 12 the
/// server's role in `W` (a [`role`]) and the session's last commit in
/// `R` (its commit token); 13 the routes of a replica's stream (`r`); 14
/// the branches (`b`); 15 each branch's own branches on its stream, where
/// they were made (`n`); 16 a cluster's ranges: Raft's frames between
/// nodes (`T`) and the replicated key-value store's calls (`M`, `m`;
/// [`kv`]); 17 a request given up by its number, from another connection
/// (`q`, [`cancel`]), and in `W` the secret that takes; 18 what a statement
/// says beside its result (`N`), and in `E` its detail, where it came
/// about and what it concerns ([`Said`]), and what a server is, asked
/// without a login (`i`, [`identify`]).
pub const VERSION: u16 = 18;

/// A server's role, in `W` from version 12 (PLAN.md §M17.5 R5).
pub mod role {
    /// A primary taking writes.
    pub const PRIMARY: u8 = 0;
    /// A replica: it reads only, following its primary.
    pub const REPLICA: u8 = 1;
    /// A primary taking no writes: without its cluster's lease, or
    /// replaced by a newer epoch's.
    pub const READ_ONLY: u8 = 2;
}
/// The oldest still spoken.
pub const MIN_VERSION: u16 = 1;
/// The largest body a frame may have.
pub const MAX_BODY: u32 = 1 << 30;

/// Message kinds (a frame's first byte).
pub mod kind {
    /// Hello (client, first).
    pub const HELLO: u8 = b'H';
    /// Authentication (server).
    pub const AUTH: u8 = b'A';
    /// Authentication response (client).
    pub const AUTH_RESPONSE: u8 = b'a';
    /// Welcome (server).
    pub const WELCOME: u8 = b'W';
    /// Query (client).
    pub const QUERY: u8 = b'Q';
    /// Columns (server).
    pub const COLUMNS: u8 = b'C';
    /// A row (server).
    pub const ROW: u8 = b'D';
    /// A columnar batch (server; client during `COPY`).
    pub const BATCH: u8 = b'B';
    /// Copy in: a `COPY … FROM STDIN` takes data (server).
    pub const COPY_IN: u8 = b'I';
    /// Copy data (client).
    pub const COPY_DATA: u8 = b'd';
    /// Copy end (client).
    pub const COPY_END: u8 = b'e';
    /// Copy fail (client).
    pub const COPY_FAIL: u8 = b'f';
    /// Done: a statement's tag and count (server).
    pub const DONE: u8 = b'K';
    /// Error (server).
    pub const ERROR: u8 = b'E';
    /// Ready, with the transaction status (server).
    pub const READY: u8 = b'R';
    /// Suspended: a batch is sent (server).
    pub const SUSPENDED: u8 = b'S';
    /// Fetch the next batch (client).
    pub const FETCH: u8 = b'F';
    /// Close: no more rows (client).
    pub const CLOSE: u8 = b'c';
    /// Bye (client).
    pub const BYE: u8 = b'X';
    /// A subject's key (client, from version 8): an action (0 presented,
    /// 1 given into the user's keeping), the subject, the user's 32-byte
    /// secret — never a statement's text, so no log holds it.
    pub const SUBJECT_KEY: u8 = b'k';
    /// A request on a collection's documents (client, from version 9):
    /// the operation (`u8`: 1 find, 2 count, 3 insert, 4 update, 5
    /// replace, 6 delete), flags (`u8`: 1 every match, 2 upsert), the
    /// collection, the filter, the body (documents, update, replacement or
    /// projection) and the sort document (JSON texts, empty where not
    /// given), skip and limit (`u64`, limit 0 none).  Answered as a `Q`
    /// is: the statement it compiles to runs (PLAN.md §M16 Q4).
    pub const DOCUMENT: u8 = b'O';
    /// A wait on a stream (client, from version 10): the stream, the
    /// `seq` waited past (`i64`) and the longest wait in milliseconds
    /// (`u32`).  Answered as a `Q` of one row and column, `seq bigint`
    /// — the stream's newest, past the one given unless the time ran
    /// out; the server waits holding no transaction (PLAN.md §M16.5 S4).
    pub const STREAM_WAIT: u8 = b'w';
    /// Replicate (client, from version 11; a superuser): the connection
    /// becomes a replica's stream of the database ([`crate::replication`]).
    pub const REPLICATE: u8 = b'L';
    /// A replica's seed begins: the snapshot's commit (server).
    pub const SEED: u8 = b'Y';
    /// Keys of the seed's snapshot (server).
    pub const SEED_KEYS: u8 = b'y';
    /// The seed's snapshot is whole (server).
    pub const SEED_END: u8 = b'Z';
    /// A commit (server).
    pub const COMMIT: u8 = b'G';
    /// Writes of the commit to come, more following (server).
    pub const COMMIT_PART: u8 = b'g';
    /// The primary is there: its last commit and its clock (server).
    pub const HEARTBEAT: u8 = b'h';
    /// The store's routes, before the commits that write into them
    /// (server, from version 13).
    pub const ROUTES: u8 = b'r';
    /// The database's branches (server, version 14 only).
    pub const BRANCHES: u8 = b'b';
    /// The stream's branch's own branches (server, from version 15).
    pub const CHILDREN: u8 = b'n';
    /// What the replica has applied and made durable (client).
    pub const APPLIED: u8 = b'p';
    /// A cluster member asks for a vote (version 11, §M17.5 R4c).
    pub const VOTE: u8 = b'V';
    /// A primary asks for its lease (version 11, §M17.5 R4c).
    pub const LEASE: u8 = b'U';
    /// A member's answer to `V` or `U`.
    pub const CLUSTER_REPLY: u8 = b'v';
    /// A frame of Raft's from another node of the cluster's ranges
    /// (version 16, a superuser; nucleus PLAN.md §M20): taken in, not
    /// answered — the sender writes them one after another.
    pub const RAFT: u8 = b'T';
    /// A call on the replicated key-value store (version 16, [`kv`]).
    pub const KV: u8 = b'M';
    /// Its answer.
    pub const KV_REPLY: u8 = b'm';
    /// A session's request given up (version 17, [`super::cancel`]): a
    /// connection's first and only message, no Hello before it.
    pub const CANCEL: u8 = b'q';
    /// A notice (server, from version 18): the level (`NOTICE`, `WARNING`,
    /// …), then the fields of an [`ERROR`] — before the end of the
    /// statement that said it (its `K` or `E`).
    pub const NOTICE: u8 = b'N';
    /// What the server is, asked and answered (version 18,
    /// [`super::identify`]): a connection's first and only message, no
    /// Hello before it.
    pub const IDENTIFY: u8 = b'i';
}

/// What a server is, asked before any login (version 18): whether it is
/// nucleus, what it speaks — nothing of what it holds.  The question's
/// body is the asker's version; the server answers and closes.  One from
/// before answers an error (`08P01`), as to any first message but Hello.
pub mod identify {
    use super::{Malformed, Reader, put};

    /// The word an answer begins with.
    pub const NAME: &str = "nucleus";
    /// The largest answer a client takes: what is asked may be anything
    /// that listens.
    pub const MOST: u32 = 4096;
    const TLS: u8 = 1;

    /// A server's answer.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Identity {
        /// The oldest protocol version it speaks.
        pub oldest: u16,
        /// The newest.
        pub newest: u16,
        /// Whether it speaks TLS.
        pub tls: bool,
        /// Its release (`0.5.0`), where its administrator lets it be told
        /// (the setting `show_release`).
        pub release: Option<String>,
    }

    /// An answer's body.
    pub fn body(i: &Identity) -> Vec<u8> {
        let mut out = Vec::new();
        put::str(&mut out, NAME);
        put::u16(&mut out, i.oldest);
        put::u16(&mut out, i.newest);
        out.push(if i.tls { TLS } else { 0 });
        put::str(&mut out, i.release.as_deref().unwrap_or_default());
        out
    }

    /// An answer's body read (what a later version adds after it is left).
    pub fn decode(body: &[u8]) -> Result<Identity, Malformed> {
        let mut r = Reader::new(body);
        if r.str()? != NAME {
            return Err(Malformed("an identity that is not nucleus's"));
        }
        Ok(Identity {
            oldest: r.u16()?,
            newest: r.u16()?,
            tls: r.u8()? & TLS != 0,
            release: Some(r.str()?.to_string()).filter(|s| !s.is_empty()),
        })
    }
}

/// What an error or a notice says beside its message and hint, from
/// version 18: seven strings after the hint, in this order, empty where
/// there is none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Said {
    /// More about it.
    pub detail: Option<String>,
    /// Where it came about: the routines running, the innermost first.
    pub context: Option<String>,
    /// The schema of what it concerns.
    pub schema: Option<String>,
    /// The table.
    pub table: Option<String>,
    /// The column.
    pub column: Option<String>,
    /// The type.
    pub datatype: Option<String>,
    /// The constraint.
    pub constraint: Option<String>,
}

impl Said {
    /// Writes them.
    pub fn put(&self, out: &mut Vec<u8>) {
        for s in [
            &self.detail,
            &self.context,
            &self.schema,
            &self.table,
            &self.column,
            &self.datatype,
            &self.constraint,
        ] {
            put::str(out, s.as_deref().unwrap_or_default());
        }
    }

    /// Reads them; none where the message ends (an older server's).
    pub fn read(r: &mut Reader<'_>) -> Result<Self, Malformed> {
        let mut said = Said::default();
        if r.is_empty() {
            return Ok(said);
        }
        for s in [
            &mut said.detail,
            &mut said.context,
            &mut said.schema,
            &mut said.table,
            &mut said.column,
            &mut said.datatype,
            &mut said.constraint,
        ] {
            *s = Some(r.str()?.to_string()).filter(|s| !s.is_empty());
        }
        Ok(said)
    }
}

/// A request given up while it runs (version 17): sent on a connection of
/// its own, in Hello's place, by whoever knows the session's number and
/// secret (both in its `W`).  It names one request: the session's `Q`,
/// `O`, `w` and `k` messages, numbered from 1 in the order sent.  Answered
/// `K` with the tag `CANCEL` and 1 — the request was still to be answered
/// and now ends with `57014`, unless it finishes first — or 0: answered
/// already, or no such session; then the connection closes.
pub mod cancel {
    use super::{Malformed, Reader, put};

    /// The length of a session's secret.
    pub const SECRET: usize = 16;

    /// A cancellation.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Cancel {
        /// The protocol version of who sends it.
        pub version: u16,
        /// The session's number, from its `W`.
        pub session: u32,
        /// Its secret, from there.
        pub secret: [u8; SECRET],
        /// The request's number.
        pub request: u64,
    }

    /// Its message's body.
    pub fn body(c: &Cancel) -> Vec<u8> {
        let mut b = Vec::with_capacity(30);
        put::u16(&mut b, c.version);
        put::u32(&mut b, c.session);
        b.extend_from_slice(&c.secret);
        put::u64(&mut b, c.request);
        b
    }

    /// A message's body read.
    pub fn decode(body: &[u8]) -> Result<Cancel, Malformed> {
        let mut r = Reader::new(body);
        Ok(Cancel {
            version: r.u16()?,
            session: r.u32()?,
            secret: secret(&mut r)?,
            request: r.u64()?,
        })
    }

    /// A secret read (in `W`, after the role).
    pub fn secret(r: &mut Reader<'_>) -> Result<[u8; SECRET], Malformed> {
        let mut s = [0; SECRET];
        for b in &mut s {
            *b = r.u8()?;
        }
        Ok(s)
    }
}

/// Value and type tags.
pub mod tag {
    /// NULL (a value) or an unknown type (a column).
    pub const NULL: u8 = 0;
    /// `boolean`: a `u8`.
    pub const BOOL: u8 = 1;
    /// `bigint` (and, before version 3, `smallint` and `integer`): `i64`.
    pub const BIGINT: u8 = 2;
    /// `double precision` (and, before version 3, `real`): `f64`.
    pub const DOUBLE: u8 = 3;
    /// `text` (and what an older client gets as text): a string.
    pub const TEXT: u8 = 4;
    /// `numeric`: `i128` mantissa, `u8` scale.
    pub const NUMERIC: u8 = 5;
    /// `date`: `i32` days since 2000-01-01.
    pub const DATE: u8 = 6;
    /// `timestamp`: `i64` µs since 2000-01-01.
    pub const TIMESTAMP: u8 = 7;
    /// `timestamptz`: `i64` µs since 2000-01-01 UTC.
    pub const TIMESTAMPTZ: u8 = 8;
    /// `interval`: `i32` months, `i32` days, `i64` µs.
    pub const INTERVAL: u8 = 9;
    /// An array: `u32` count, then the values.
    pub const ARRAY: u8 = 10;
    /// A registered type (version 2): its name, then its binary form.
    pub const EXT: u8 = 11;
    /// `smallint` (version 3): `i16`.
    pub const SMALLINT: u8 = 12;
    /// `integer` (version 3): `i32`.
    pub const INTEGER: u8 = 13;
    /// `real` (version 3): `f32`.
    pub const REAL: u8 = 14;
    /// `bytea` (version 3): `u32` length and bytes.
    pub const BYTEA: u8 = 15;
    /// `time` (version 3): `i64` µs since midnight.
    pub const TIME: u8 = 16;
    /// `char(n)` (version 3; a column type, its values text).
    pub const CHAR: u8 = 17;
    /// `inet` (version 3): family (4, 6), mask length, address.
    pub const INET: u8 = 18;
    /// `cidr` (version 3): as `inet`.
    pub const CIDR: u8 = 19;
    /// An enum (version 3; a column type with its name, its values text).
    pub const ENUM: u8 = 20;
}

/// A body too short for what it should hold, or a field not what it
/// should be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Malformed {}

/// A frame: `kind`, the body's length, the body.
pub fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    put_frame(&mut out, kind, body);
    out
}

/// Appends a frame to `out`.
pub fn put_frame(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
}

/// Begins a frame of `kind` in `out` (its length to be set by
/// [`end_frame`]): the frame's start.
pub fn begin_frame(out: &mut Vec<u8>, kind: u8) -> usize {
    let at = out.len();
    out.extend_from_slice(&[kind, 0, 0, 0, 0]);
    at
}

/// Sets the length of the frame begun at `at`: what follows its header.
pub fn end_frame(out: &mut [u8], at: usize) {
    let len = (out.len() - at - 5) as u32;
    out[at + 1..at + 5].copy_from_slice(&len.to_le_bytes());
}

/// Reads one frame: its kind and body.
pub fn read_frame<R: Read + ?Sized>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes(h[1..5].try_into().unwrap());
    if len > MAX_BODY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    Ok((h[0], body))
}

/// Whether `buffered` (bytes received, not yet read) holds a whole frame:
/// a pipelined message waits (§10, Pipelining).
pub fn message_waiting(buffered: &[u8]) -> bool {
    buffered.len() >= 5
        && buffered.len() - 5 >= u32::from_le_bytes(buffered[1..5].try_into().unwrap()) as usize
}

/// Reads a body's fields in order.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Reads `b`.
    pub fn new(b: &'a [u8]) -> Self {
        Self { b }
    }
    /// What is left.
    pub fn rest(&self) -> &'a [u8] {
        self.b
    }
    /// Nothing is left.
    pub fn is_empty(&self) -> bool {
        self.b.is_empty()
    }
    /// The next byte, not taken.
    pub fn peek(&self) -> Option<u8> {
        self.b.first().copied()
    }
    /// The next `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.b.len() < n {
            return Err(Malformed("message too short"));
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    /// A `u8`.
    pub fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(self.take(1)?[0])
    }
    /// A `u16`.
    pub fn u16(&mut self) -> Result<u16, Malformed> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    /// A `u32`.
    pub fn u32(&mut self) -> Result<u32, Malformed> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    /// A `u64`.
    pub fn u64(&mut self) -> Result<u64, Malformed> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// An `i16`.
    pub fn i16(&mut self) -> Result<i16, Malformed> {
        Ok(i16::from_le_bytes(self.array()?))
    }
    /// An `i32`.
    pub fn i32(&mut self) -> Result<i32, Malformed> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    /// An `i64`.
    pub fn i64(&mut self) -> Result<i64, Malformed> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    /// An `i128`.
    pub fn i128(&mut self) -> Result<i128, Malformed> {
        Ok(i128::from_le_bytes(self.array()?))
    }
    /// An `f32`.
    pub fn f32(&mut self) -> Result<f32, Malformed> {
        Ok(f32::from_le_bytes(self.array()?))
    }
    /// An `f64`.
    pub fn f64(&mut self) -> Result<f64, Malformed> {
        Ok(f64::from_le_bytes(self.array()?))
    }
    /// A string's bytes: `u32` length and that many.
    pub fn bytes(&mut self) -> Result<&'a [u8], Malformed> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    /// A string, borrowed.
    pub fn str_ref(&mut self) -> Result<&'a str, Malformed> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Malformed("string is not UTF-8"))
    }
    /// A string.
    pub fn str(&mut self) -> Result<String, Malformed> {
        self.str_ref().map(str::to_string)
    }
}

/// Appending fields and values.
pub mod put {
    use super::tag;

    /// A `u16`.
    pub fn u16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    /// A `u32`.
    pub fn u32(out: &mut Vec<u8>, v: u32) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    /// A `u64`.
    pub fn u64(out: &mut Vec<u8>, v: u64) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    /// Bytes with their `u32` length.
    pub fn bytes(out: &mut Vec<u8>, b: &[u8]) {
        u32(out, b.len() as u32);
        out.extend_from_slice(b);
    }
    /// A string: its `u32` length and UTF-8.
    pub fn str(out: &mut Vec<u8>, s: &str) {
        bytes(out, s.as_bytes());
    }

    /// NULL.
    pub fn null(out: &mut Vec<u8>) {
        out.push(tag::NULL);
    }
    /// A boolean.
    pub fn bool(out: &mut Vec<u8>, b: bool) {
        out.extend_from_slice(&[tag::BOOL, u8::from(b)]);
    }
    /// A `smallint`.
    pub fn smallint(out: &mut Vec<u8>, i: i16) {
        out.push(tag::SMALLINT);
        out.extend_from_slice(&i.to_le_bytes());
    }
    /// An `integer`.
    pub fn integer(out: &mut Vec<u8>, i: i32) {
        out.push(tag::INTEGER);
        out.extend_from_slice(&i.to_le_bytes());
    }
    /// A `bigint`.
    pub fn bigint(out: &mut Vec<u8>, i: i64) {
        out.push(tag::BIGINT);
        out.extend_from_slice(&i.to_le_bytes());
    }
    /// A `real`.
    pub fn real(out: &mut Vec<u8>, f: f32) {
        out.push(tag::REAL);
        out.extend_from_slice(&f.to_le_bytes());
    }
    /// A `double precision`.
    pub fn double(out: &mut Vec<u8>, f: f64) {
        out.push(tag::DOUBLE);
        out.extend_from_slice(&f.to_le_bytes());
    }
    /// Text.
    pub fn text(out: &mut Vec<u8>, s: &str) {
        out.push(tag::TEXT);
        str(out, s);
    }
    /// A `numeric`: mantissa × 10^-scale.
    pub fn numeric(out: &mut Vec<u8>, mantissa: i128, scale: u8) {
        out.push(tag::NUMERIC);
        out.extend_from_slice(&mantissa.to_le_bytes());
        out.push(scale);
    }
    /// A `date`: days since 2000-01-01.
    pub fn date(out: &mut Vec<u8>, days: i32) {
        out.push(tag::DATE);
        out.extend_from_slice(&days.to_le_bytes());
    }
    /// A `timestamp` (or with `tz`, a `timestamptz`): µs since 2000-01-01.
    pub fn timestamp(out: &mut Vec<u8>, micros: i64, tz: bool) {
        out.push(if tz { tag::TIMESTAMPTZ } else { tag::TIMESTAMP });
        out.extend_from_slice(&micros.to_le_bytes());
    }
    /// An `interval`.
    pub fn interval(out: &mut Vec<u8>, months: i32, days: i32, micros: i64) {
        out.push(tag::INTERVAL);
        out.extend_from_slice(&months.to_le_bytes());
        out.extend_from_slice(&days.to_le_bytes());
        out.extend_from_slice(&micros.to_le_bytes());
    }
    /// An array's head: its `count` values follow.
    pub fn array(out: &mut Vec<u8>, count: usize) {
        out.push(tag::ARRAY);
        u32(out, count as u32);
    }
    /// A registered type's value: its type's name and binary form.
    pub fn ext(out: &mut Vec<u8>, type_name: &str, binary: &[u8]) {
        out.push(tag::EXT);
        str(out, type_name);
        bytes(out, binary);
    }
    /// A `bytea`.
    pub fn bytea(out: &mut Vec<u8>, b: &[u8]) {
        out.push(tag::BYTEA);
        bytes(out, b);
    }
    /// A `time`: µs since midnight.
    pub fn time(out: &mut Vec<u8>, micros: i64) {
        out.push(tag::TIME);
        out.extend_from_slice(&micros.to_le_bytes());
    }
    /// An `inet` (or with `cidr`, a `cidr`): family 4 or 6, mask length,
    /// the address's 4 or 16 bytes.
    pub fn net(out: &mut Vec<u8>, cidr: bool, family: u8, bits: u8, addr: &[u8]) {
        out.push(if cidr { tag::CIDR } else { tag::INET });
        out.extend_from_slice(&[family, bits]);
        out.extend_from_slice(addr);
    }
}

/// A value as the protocol carries it, decoded ([`read_value`]); each end
/// maps it onto its own values.
#[derive(Clone, Debug, PartialEq)]
pub enum WireValue {
    /// NULL.
    Null,
    /// `boolean`.
    Bool(bool),
    /// `smallint`.
    SmallInt(i16),
    /// `integer`.
    Integer(i32),
    /// `bigint`.
    BigInt(i64),
    /// `real`.
    Real(f32),
    /// `double precision`.
    Double(f64),
    /// Text.
    Text(String),
    /// `numeric`: mantissa × 10^-scale.
    Numeric {
        /// The digits.
        mantissa: i128,
        /// Where the point is.
        scale: u8,
    },
    /// `date`: days since 2000-01-01.
    Date(i32),
    /// `timestamp`: µs since 2000-01-01.
    Timestamp(i64),
    /// `timestamptz`: µs since 2000-01-01 UTC.
    TimestampTz(i64),
    /// `interval`.
    Interval {
        /// Months.
        months: i32,
        /// Days.
        days: i32,
        /// Microseconds.
        micros: i64,
    },
    /// An array.
    Array(Vec<WireValue>),
    /// A registered type's value.
    Ext {
        /// Its type's name.
        type_name: String,
        /// Its binary form.
        bytes: Vec<u8>,
    },
    /// `bytea`.
    Bytea(Vec<u8>),
    /// `time`: µs since midnight.
    Time(i64),
    /// `inet` or (`cidr`) `cidr`.
    Net {
        /// A `cidr`, not an `inet`.
        cidr: bool,
        /// 4 or 6.
        family: u8,
        /// The mask's length.
        bits: u8,
        /// The address (4 bytes used for family 4).
        addr: [u8; 16],
    },
}

/// Reads a value (tag and payload).
pub fn read_value(r: &mut Reader) -> Result<WireValue, Malformed> {
    Ok(match r.u8()? {
        tag::NULL => WireValue::Null,
        tag::BOOL => WireValue::Bool(r.u8()? != 0),
        tag::BIGINT => WireValue::BigInt(r.i64()?),
        tag::DOUBLE => WireValue::Double(r.f64()?),
        tag::TEXT => WireValue::Text(r.str()?),
        tag::NUMERIC => WireValue::Numeric {
            mantissa: r.i128()?,
            scale: r.u8()?,
        },
        tag::DATE => WireValue::Date(r.i32()?),
        tag::TIMESTAMP => WireValue::Timestamp(r.i64()?),
        tag::TIMESTAMPTZ => WireValue::TimestampTz(r.i64()?),
        tag::INTERVAL => WireValue::Interval {
            months: r.i32()?,
            days: r.i32()?,
            micros: r.i64()?,
        },
        tag::ARRAY => {
            let n = r.u32()? as usize;
            let mut items = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                items.push(read_value(r)?);
            }
            WireValue::Array(items)
        }
        tag::EXT => WireValue::Ext {
            type_name: r.str()?,
            bytes: r.bytes()?.to_vec(),
        },
        tag::SMALLINT => WireValue::SmallInt(r.i16()?),
        tag::INTEGER => WireValue::Integer(r.i32()?),
        tag::REAL => WireValue::Real(r.f32()?),
        tag::BYTEA => WireValue::Bytea(r.bytes()?.to_vec()),
        tag::TIME => WireValue::Time(r.i64()?),
        t @ (tag::INET | tag::CIDR) => {
            let (family, bits) = (r.u8()?, r.u8()?);
            let n = match family {
                4 => 4,
                6 => 16,
                _ => return Err(Malformed("unknown address family")),
            };
            let mut addr = [0u8; 16];
            addr[..n].copy_from_slice(r.take(n)?);
            WireValue::Net {
                cidr: t == tag::CIDR,
                family,
                bits,
                addr,
            }
        }
        _ => return Err(Malformed("unknown value tag")),
    })
}

/// Appends `v` ([`read_value`]'s inverse).
pub fn put_value(out: &mut Vec<u8>, v: &WireValue) {
    match v {
        WireValue::Null => put::null(out),
        WireValue::Bool(b) => put::bool(out, *b),
        WireValue::SmallInt(i) => put::smallint(out, *i),
        WireValue::Integer(i) => put::integer(out, *i),
        WireValue::BigInt(i) => put::bigint(out, *i),
        WireValue::Real(f) => put::real(out, *f),
        WireValue::Double(f) => put::double(out, *f),
        WireValue::Text(s) => put::text(out, s),
        WireValue::Numeric { mantissa, scale } => put::numeric(out, *mantissa, *scale),
        WireValue::Date(d) => put::date(out, *d),
        WireValue::Timestamp(t) => put::timestamp(out, *t, false),
        WireValue::TimestampTz(t) => put::timestamp(out, *t, true),
        WireValue::Interval {
            months,
            days,
            micros,
        } => put::interval(out, *months, *days, *micros),
        WireValue::Array(items) => {
            put::array(out, items.len());
            for i in items {
                put_value(out, i);
            }
        }
        WireValue::Ext { type_name, bytes } => put::ext(out, type_name, bytes),
        WireValue::Bytea(b) => put::bytea(out, b),
        WireValue::Time(t) => put::time(out, *t),
        WireValue::Net {
            cidr,
            family,
            bits,
            addr,
        } => put::net(out, *cidr, *family, *bits, &addr[..net_len(*family)]),
    }
}

/// An address's length for its family.
pub fn net_len(family: u8) -> usize {
    if family == 4 { 4 } else { 16 }
}

/// The columnar layout (version 7, §10 *Columnar results*): a batch's
/// body is a `u32` row count, then per column a `u8` (1: a validity
/// bitmap follows), the bitmap, and the data — every bitmap, data and
/// offsets buffer at a multiple of 8 bytes from the body's start.
pub mod columnar {
    use super::tag;

    /// The bytes a value of a column with type tag `t` (a registered
    /// type's: named `ext`) takes in a batch; 0: variable width (`u32`
    /// offsets, then the bytes).
    pub fn width(t: u8, ext: Option<&str>) -> usize {
        match t {
            tag::BOOL => 1,
            tag::SMALLINT => 2,
            tag::INTEGER | tag::REAL | tag::DATE => 4,
            tag::BIGINT | tag::DOUBLE | tag::TIMESTAMP | tag::TIMESTAMPTZ | tag::TIME => 8,
            tag::INTERVAL => 16,
            tag::NUMERIC => 17,
            tag::EXT if ext == Some("uuid") => 16,
            _ => 0,
        }
    }

    /// Pads `buf` with zeros to a multiple of 8 bytes from `start` (where
    /// the body begins in it).
    pub fn pad(buf: &mut Vec<u8>, start: usize) {
        let n = (buf.len() - start).next_multiple_of(8) + start;
        buf.resize(n, 0);
    }

    /// `at` rounded up to a multiple of 8.
    pub fn align(at: usize) -> usize {
        at.next_multiple_of(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_back_as_written() {
        let values = vec![
            WireValue::Null,
            WireValue::Bool(true),
            WireValue::SmallInt(-3),
            WireValue::Integer(1 << 20),
            WireValue::BigInt(-(1 << 40)),
            WireValue::Real(0.5),
            WireValue::Double(-2.25),
            WireValue::Text("héllo".into()),
            WireValue::Numeric {
                mantissa: -12345,
                scale: 2,
            },
            WireValue::Date(8766),
            WireValue::Timestamp(1),
            WireValue::TimestampTz(-1),
            WireValue::Interval {
                months: 1,
                days: 2,
                micros: 3,
            },
            WireValue::Array(vec![WireValue::Text("a".into()), WireValue::Null]),
            WireValue::Ext {
                type_name: "uuid".into(),
                bytes: vec![7; 16],
            },
            WireValue::Bytea(vec![0, 255]),
            WireValue::Time(86_400_000_000),
            WireValue::Net {
                cidr: false,
                family: 4,
                bits: 24,
                addr: [10, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            },
            WireValue::Net {
                cidr: true,
                family: 6,
                bits: 64,
                addr: [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            },
        ];
        let mut out = Vec::new();
        for v in &values {
            put_value(&mut out, v);
        }
        let mut r = Reader::new(&out);
        for v in &values {
            assert_eq!(&read_value(&mut r).unwrap(), v);
        }
        assert!(r.is_empty());
        // Cut anywhere, it is malformed, never a panic.
        for n in 0..out.len() {
            let mut r = Reader::new(&out[..n]);
            while !r.is_empty() {
                if read_value(&mut r).is_err() {
                    break;
                }
            }
        }
    }

    #[test]
    fn frames_and_waiting_messages() {
        let f = frame(kind::QUERY, b"abc");
        assert_eq!(f, [b'Q', 3, 0, 0, 0, b'a', b'b', b'c']);
        assert!(message_waiting(&f));
        assert!(!message_waiting(&f[..7]));
        assert!(!message_waiting(&f[..4]));
        let (k, body) = read_frame(&mut &f[..]).unwrap();
        assert_eq!((k, body.as_slice()), (b'Q', &b"abc"[..]));
        let mut out = vec![9];
        let at = begin_frame(&mut out, kind::READY);
        out.push(0);
        end_frame(&mut out, at);
        assert_eq!(out, [9, b'R', 1, 0, 0, 0, 0]);
        let mut big = vec![b'Q'];
        big.extend_from_slice(&(MAX_BODY + 1).to_le_bytes());
        assert!(read_frame(&mut &big[..]).is_err());
    }

    #[test]
    fn columnar_padding() {
        let mut b = vec![1, 2, 3, 4, 5, 6, 7];
        columnar::pad(&mut b, 5);
        assert_eq!(b.len(), 13);
        columnar::pad(&mut b, 5);
        assert_eq!(b.len(), 13);
        assert_eq!(columnar::align(9), 16);
        assert_eq!(columnar::width(tag::NUMERIC, None), 17);
        assert_eq!(columnar::width(tag::EXT, Some("uuid")), 16);
        assert_eq!(columnar::width(tag::TEXT, None), 0);
    }
}

/// The messages between a cluster's members (PLAN.md §M17.5 R4c, DOCS
/// §10): votes for a new primary and a primary's lease.
pub mod cluster {
    use super::{Malformed, Reader, kind, put};

    /// What a member asks another.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Request {
        /// A vote for `candidate` as the primary of `epoch`.
        Vote {
            /// The database's identity.
            system: u64,
            /// The epoch it stands for.
            epoch: u64,
            /// Its name.
            candidate: String,
            /// Its last commit.
            applied: u64,
            /// Only asking whether it would get it (Raft's pre-vote):
            /// nothing is kept.
            pre: bool,
            /// The epoch of its last commit — its database's newest
            /// (Raft's last log term).  `None` from a member before it
            /// was sent (2026-12-04), whose last commit alone is weighed.
            last_epoch: Option<u64>,
        },
        /// The lease of the primary of `epoch`.
        Lease {
            /// The database's identity.
            system: u64,
            /// The primary's epoch.
            epoch: u64,
            /// Its name.
            primary: String,
        },
    }

    /// A member's answer.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Reply {
        /// Yes or no.
        pub granted: bool,
        /// The newest epoch the member knows.
        pub epoch: u64,
    }

    /// A request's kind and body.
    pub fn encode(r: &Request) -> (u8, Vec<u8>) {
        let mut out = Vec::new();
        match r {
            Request::Vote {
                system,
                epoch,
                candidate,
                applied,
                pre,
                last_epoch,
            } => {
                put::u64(&mut out, *system);
                put::u64(&mut out, *epoch);
                put::str(&mut out, candidate);
                put::u64(&mut out, *applied);
                out.push(u8::from(*pre));
                if let Some(e) = last_epoch {
                    put::u64(&mut out, *e);
                }
                (kind::VOTE, out)
            }
            Request::Lease {
                system,
                epoch,
                primary,
            } => {
                put::u64(&mut out, *system);
                put::u64(&mut out, *epoch);
                put::str(&mut out, primary);
                (kind::LEASE, out)
            }
        }
    }

    /// The request a frame holds; `None` for another kind.
    pub fn decode(k: u8, body: &[u8]) -> Result<Option<Request>, Malformed> {
        let mut r = Reader::new(body);
        let req = match k {
            kind::VOTE => Request::Vote {
                system: r.u64()?,
                epoch: r.u64()?,
                candidate: r.str()?,
                applied: r.u64()?,
                pre: r.u8()? == 1,
                last_epoch: if r.is_empty() { None } else { Some(r.u64()?) },
            },
            kind::LEASE => Request::Lease {
                system: r.u64()?,
                epoch: r.u64()?,
                primary: r.str()?,
            },
            _ => return Ok(None),
        };
        if !r.is_empty() {
            return Err(Malformed("a cluster request longer than its fields"));
        }
        Ok(Some(req))
    }

    /// The body of a [`kind::CLUSTER_REPLY`].
    pub fn reply_body(r: Reply) -> Vec<u8> {
        let mut out = vec![u8::from(r.granted)];
        put::u64(&mut out, r.epoch);
        out
    }

    /// A [`kind::CLUSTER_REPLY`]'s answer.
    pub fn read_reply(body: &[u8]) -> Result<Reply, Malformed> {
        let mut r = Reader::new(body);
        let granted = r.u8()? == 1;
        let epoch = r.u64()?;
        Ok(Reply { granted, epoch })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn requests_round_trip() {
            for req in [
                Request::Vote {
                    system: 1,
                    epoch: 2,
                    candidate: "b".into(),
                    applied: 3,
                    pre: true,
                    last_epoch: Some(6),
                },
                Request::Vote {
                    system: 1,
                    epoch: 2,
                    candidate: "b".into(),
                    applied: 3,
                    pre: false,
                    last_epoch: None,
                },
                Request::Lease {
                    system: 4,
                    epoch: 5,
                    primary: "p".into(),
                },
            ] {
                let (k, b) = encode(&req);
                assert_eq!(decode(k, &b).unwrap(), Some(req));
                assert!(decode(k, &b[..b.len() - 1]).is_err());
            }
            let r = Reply {
                granted: true,
                epoch: 7,
            };
            assert_eq!(read_reply(&reply_body(r)).unwrap(), r);
        }
    }
}

/// The replicated key-value store's calls (version 16, nucleus PLAN.md
/// §M20): an `M` holds the hops it has taken (`u8`: a server not serving
/// the key forwards it to one that may, at most a few times), the op
/// (`u8`: 1 get, 2 put, 3 delete, 4 compare-and-set, 5 a transaction's
/// command — its bytes as the cluster encodes them, §M21; 6 a
/// transaction's scan with a fragment its range runs on the rows, §M22)
/// and its
/// fields — a key, a value, an optional value as `u8` 0, or 1 and the
/// bytes.  The `m` answer: `u8` 0 and what the key held (optional; a
/// transaction's command: its result's bytes), 1 (the outcome is not
/// known: it may have taken effect), 2 (not served now: no range's
/// leader reached; ask again), or 3 (a transaction's command over keys no
/// longer of one range: cut it again).
pub mod kv {
    use super::{Malformed, Reader, put};

    /// A call.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Op {
        /// What `key` holds, linearizably.
        Get {
            #[allow(missing_docs)]
            key: Vec<u8>,
        },
        /// `key` set to `value`.
        Put {
            #[allow(missing_docs)]
            key: Vec<u8>,
            #[allow(missing_docs)]
            value: Vec<u8>,
        },
        /// `key` removed; what it held.
        Delete {
            #[allow(missing_docs)]
            key: Vec<u8>,
        },
        /// `key` set to `to` (`None`: removed) if it holds `from` (`None`:
        /// nothing); what it held.
        Cas {
            #[allow(missing_docs)]
            key: Vec<u8>,
            #[allow(missing_docs)]
            from: Option<Vec<u8>>,
            #[allow(missing_docs)]
            to: Option<Vec<u8>>,
        },
        /// A transaction's command on a range (nucleus PLAN.md §M21 T7),
        /// as the cluster encodes it.
        Txn {
            #[allow(missing_docs)]
            op: Vec<u8>,
        },
        /// A transaction's scan with a fragment the range's leader runs on
        /// the rows it read before answering (nucleus PLAN.md §M22 Q1).
        TxnWhere {
            #[allow(missing_docs)]
            op: Vec<u8>,
            #[allow(missing_docs)]
            fragment: Vec<u8>,
        },
        /// Answered by the node itself at once, `Done(None)`: that it runs
        /// (a node's look at another's, nucleus gh #41).
        Ping,
    }

    /// An answer.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Reply {
        /// Done: what the key held (a get's value, a put's nothing).
        Done(Option<Vec<u8>>),
        /// No answer in time: it may or may not have taken effect.
        Unknown,
        /// Not served now (no leader reached): it did not take effect.
        Unavailable,
        /// A transaction's command over keys no longer of one range: it
        /// did not take effect.
        Moved,
    }

    fn opt(out: &mut Vec<u8>, v: Option<&[u8]>) {
        match v {
            None => out.push(0),
            Some(v) => {
                out.push(1);
                put::bytes(out, v);
            }
        }
    }

    fn read_opt(r: &mut Reader<'_>) -> Result<Option<Vec<u8>>, Malformed> {
        match r.u8()? {
            0 => Ok(None),
            1 => Ok(Some(r.bytes()?.to_vec())),
            _ => Err(Malformed("an optional value's tag")),
        }
    }

    /// An `M`'s body.
    pub fn encode(op: &Op, hops: u8) -> Vec<u8> {
        let mut out = vec![hops];
        match op {
            Op::Get { key } => {
                out.push(1);
                put::bytes(&mut out, key);
            }
            Op::Put { key, value } => {
                out.push(2);
                put::bytes(&mut out, key);
                put::bytes(&mut out, value);
            }
            Op::Delete { key } => {
                out.push(3);
                put::bytes(&mut out, key);
            }
            Op::Cas { key, from, to } => {
                out.push(4);
                put::bytes(&mut out, key);
                opt(&mut out, from.as_deref());
                opt(&mut out, to.as_deref());
            }
            Op::Txn { op } => {
                out.push(5);
                put::bytes(&mut out, op);
            }
            Op::TxnWhere { op, fragment } => {
                out.push(6);
                put::bytes(&mut out, op);
                put::bytes(&mut out, fragment);
            }
            Op::Ping => out.push(7),
        }
        out
    }

    /// An `M`'s op and hops.
    pub fn decode(body: &[u8]) -> Result<(Op, u8), Malformed> {
        let mut r = Reader::new(body);
        let hops = r.u8()?;
        let op = match r.u8()? {
            1 => Op::Get {
                key: r.bytes()?.to_vec(),
            },
            2 => Op::Put {
                key: r.bytes()?.to_vec(),
                value: r.bytes()?.to_vec(),
            },
            3 => Op::Delete {
                key: r.bytes()?.to_vec(),
            },
            4 => Op::Cas {
                key: r.bytes()?.to_vec(),
                from: read_opt(&mut r)?,
                to: read_opt(&mut r)?,
            },
            5 => Op::Txn {
                op: r.bytes()?.to_vec(),
            },
            6 => Op::TxnWhere {
                op: r.bytes()?.to_vec(),
                fragment: r.bytes()?.to_vec(),
            },
            7 => Op::Ping,
            _ => return Err(Malformed("an unknown key-value op")),
        };
        if !r.is_empty() {
            return Err(Malformed("a key-value call longer than its fields"));
        }
        Ok((op, hops))
    }

    /// An `m`'s body.
    pub fn reply_body(r: &Reply) -> Vec<u8> {
        let mut out = Vec::new();
        match r {
            Reply::Done(v) => {
                out.push(0);
                opt(&mut out, v.as_deref());
            }
            Reply::Unknown => out.push(1),
            Reply::Unavailable => out.push(2),
            Reply::Moved => out.push(3),
        }
        out
    }

    /// An `m`'s answer.
    pub fn read_reply(body: &[u8]) -> Result<Reply, Malformed> {
        let mut r = Reader::new(body);
        let reply = match r.u8()? {
            0 => Reply::Done(read_opt(&mut r)?),
            1 => Reply::Unknown,
            2 => Reply::Unavailable,
            3 => Reply::Moved,
            _ => return Err(Malformed("an unknown key-value answer")),
        };
        if !r.is_empty() {
            return Err(Malformed("a key-value answer longer than its fields"));
        }
        Ok(reply)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn calls_round_trip() {
            for op in [
                Op::Get { key: b"k".to_vec() },
                Op::Put {
                    key: b"k".to_vec(),
                    value: b"v".to_vec(),
                },
                Op::Delete { key: Vec::new() },
                Op::Cas {
                    key: b"k".to_vec(),
                    from: None,
                    to: Some(b"to".to_vec()),
                },
                Op::Cas {
                    key: b"k".to_vec(),
                    from: Some(Vec::new()),
                    to: None,
                },
                Op::Txn {
                    op: b"\x01op".to_vec(),
                },
                Op::TxnWhere {
                    op: b"\x01op".to_vec(),
                    fragment: b"f".to_vec(),
                },
                Op::Ping,
            ] {
                let b = encode(&op, 2);
                assert_eq!(decode(&b).unwrap(), (op, 2));
                for cut in 0..b.len() {
                    assert!(decode(&b[..cut]).is_err());
                }
                let mut long = b.clone();
                long.push(0);
                assert!(decode(&long).is_err());
            }
            for r in [
                Reply::Done(None),
                Reply::Done(Some(b"v".to_vec())),
                Reply::Unknown,
                Reply::Unavailable,
                Reply::Moved,
            ] {
                let b = reply_body(&r);
                assert_eq!(read_reply(&b).unwrap(), r);
                for cut in 0..b.len() {
                    assert!(read_reply(&b[..cut]).is_err());
                }
            }
        }
    }
}

/// The replication stream (version 11, PLAN.md §M17.5, D25): after a
/// login as a superuser, a [`kind::REPLICATE`] makes the connection a
/// replica's, and from then on only these messages cross it.
///
/// - `L` (client): the slot's name, then `0` (seed me) or `1` and where to
///   read again from (the restart LSN, `u64`) and the last commit had
///   (`u64`); then, from a replica that says its build (§M29 U4), `0xB1`,
///   its release (`u64`) and the newest database level it reads (`u32`)
///   — after the start, so a primary that does not read them reads the
///   rest; a primary refuses a replica that cannot read its level.
/// - A seed: `Y` the snapshot's commit (`u64` timestamp, its time, the
///   restart LSN the commits after it start from), `y` its keys and values
///   in key order (`u32` count, then each key and value as bytes), `Z`.
/// - `G` a commit: its timestamp, its time, where it ends in the log and
///   where to read again from after it (`u64` each), its writes (`u32`
///   count, then each key, `u8` 1 and the value or 0 for a delete).  A
///   large commit's writes come first in `g` parts (the count and writes
///   alone), so no frame holds it whole.
/// - `h` (server, after each batch of commits and once a second when
///   there are none): the primary's last commit (`u64`) and its clock (µs
///   since the Unix epoch, `u64`).  The replica answers each with a `p`;
///   the primary sends at most a few more before reading the answers.
/// - `r` (server, from version 13): the primary's routes — ranges of
///   store keys given an engine of their own (§M14.28) — before a seed's
///   keys and before the first commit after one is made: a `u32` count,
///   then each start, end (bytes) and engine (`u8`).  They are made out
///   of the log, so a replica makes them as told.
/// - `b` (server, from version 14, on the main branch's stream): the
///   database's other branches, parents before children — a `u32` count,
///   then each name, its parent's name and its id there (`u32`, never
///   reused: a branch dropped and made again under its name is another)
///   — at the stream's start and again when they changed.  A replica
///   follows each on a stream of its own, logged in to that branch.
///   Version 14 only: from 15, `n`.
/// - `n` (server, from version 15, on every branch's stream): the
///   stream's branch's own branches — a `u32` count, then each name, its
///   id (`u32`) and, when its log is whole from where it was made and a
///   slot of the stream's name holds it, its clock then (`u8` 1 and a
///   `u64`; else `u8` 0) — at the stream's start, then before the first
///   commit after one was made, and when one was dropped.  A replica
///   whose copy is at that clock makes the branch of it (constant time)
///   and follows it from its log's start; else it seeds it.  It follows
///   each on a stream of its own, logged in to that branch.
/// - `p` (client): the restart LSN and the timestamp of the last commit
///   applied and durable there: the primary holds its log from that LSN.
/// - An error (`E`) ends the stream; so does closing the connection.
///
/// A time is a `u8` (1: there is one) and a `u64` (µs since the Unix
/// epoch).
pub mod replication {
    use super::{Malformed, Reader, kind, put};

    /// Where a replica asks to start.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Start {
        /// From a snapshot (a seed).
        Seed,
        /// From where it stopped: the restart LSN and the last commit it has.
        Resume {
            /// Where the primary reads its log again from.
            restart: u64,
            /// The last commit the replica has.
            after: u64,
            /// The newest epoch it knows (§M17.5 R4: a primary of an older
            /// one was replaced).
            epoch: u64,
            /// Its database's identity (§M17.5 R4b: a replica of another
            /// database is refused).
            system: u64,
        },
    }

    /// A key's write: its value, `None` a delete.
    pub type Write = (Vec<u8>, Option<Vec<u8>>);

    /// A branch as [`Message::Branches`] tells of it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BranchOf {
        /// Its name.
        pub name: String,
        /// Its parent's name.
        pub parent: String,
        /// Its id on the primary (never reused).
        pub id: u32,
    }

    /// A branch of the stream's branch, as [`Message::Children`] tells of
    /// it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ChildOf {
        /// Its name.
        pub name: String,
        /// Its id on the primary (never reused).
        pub id: u32,
        /// Its clock when it was made — the stream's branch's last commit
        /// then — when its log is whole from there and a slot of the
        /// stream's name holds it: a replica whose copy of the stream's
        /// branch is at that commit makes the branch of it and follows it
        /// from its log's start, with no seed.
        pub made_at: Option<u64>,
    }

    /// A message of the stream (the server's side).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Message {
        /// A seed begins.
        Seed {
            /// The snapshot's commit.
            ts: u64,
            /// Its time, if the primary keeps commit times.
            time: Option<u64>,
            /// Where the commits after it are read from.
            restart: u64,
            /// The primary's epoch.
            epoch: u64,
        },
        /// The snapshot's keys and values, in key order.
        SeedKeys(Vec<(Vec<u8>, Vec<u8>)>),
        /// The snapshot is whole.
        SeedEnd,
        /// A commit.
        Commit {
            /// Its timestamp.
            ts: u64,
            /// Its time, if the primary keeps commit times.
            time: Option<u64>,
            /// Where it ends in the log.
            end: u64,
            /// Where to read again from after it.
            restart: u64,
            /// Its writes, by key, ascending.
            writes: Vec<Write>,
        },
        /// Writes of the commit to come (before its [`Message::Commit`]).
        CommitPart(Vec<Write>),
        /// The primary's routes: each range of store keys `[start, end)`
        /// and its engine's code.
        Routes(Vec<(Vec<u8>, Vec<u8>, u8)>),
        /// The database's branches but the main one, parents first
        /// (version 14).
        Branches(Vec<BranchOf>),
        /// The stream's branch's own branches, all of them, each sent
        /// before the first commit after it was made.
        Children(Vec<ChildOf>),
        /// The primary's last commit and clock.
        Heartbeat {
            /// Its last commit.
            ts: u64,
            /// Its clock (µs since the Unix epoch).
            now: u64,
            /// Its epoch.
            epoch: u64,
            /// Its other replicas' slots and the last commit each applied:
            /// the replica keeps its own log for them, so that promoted it
            /// can serve them from where they are (§M17.5 R4b).
            slots: Vec<(String, u64)>,
        },
    }

    fn put_time(out: &mut Vec<u8>, time: Option<u64>) {
        out.push(u8::from(time.is_some()));
        put::u64(out, time.unwrap_or(0));
    }

    fn put_writes(out: &mut Vec<u8>, writes: &[Write]) {
        put::u32(out, writes.len() as u32);
        for (k, v) in writes {
            put::bytes(out, k);
            match v {
                Some(v) => {
                    out.push(1);
                    put::bytes(out, v);
                }
                None => out.push(0),
            }
        }
    }

    fn writes(r: &mut Reader) -> Result<Vec<Write>, Malformed> {
        let n = r.u32()? as usize;
        let mut writes = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let k = r.bytes()?.to_vec();
            let v = match r.u8()? {
                1 => Some(r.bytes()?.to_vec()),
                0 => None,
                _ => return Err(Malformed("a replicated write neither put nor delete")),
            };
            writes.push((k, v));
        }
        Ok(writes)
    }

    fn time(r: &mut Reader) -> Result<Option<u64>, Malformed> {
        let has = r.u8()?;
        let t = r.u64()?;
        Ok((has == 1).then_some(t))
    }

    /// The body of a [`kind::REPLICATE`].
    pub fn start_body(slot: &str, start: &Start) -> Vec<u8> {
        let mut out = Vec::new();
        put::str(&mut out, slot);
        match start {
            Start::Seed => out.push(0),
            Start::Resume {
                restart,
                after,
                epoch,
                system,
            } => {
                out.push(1);
                put::u64(&mut out, *restart);
                put::u64(&mut out, *after);
                put::u64(&mut out, *epoch);
                put::u64(&mut out, *system);
            }
        }
        out
    }

    /// What a replica's build reads (nucleus PLAN.md §M29 U4): its
    /// release (major, minor and patch, 21 bits each) and the newest
    /// database level it reads.  Sent after the start, so a primary of a
    /// release before reads the start and not this; a replica of a
    /// release before sends none ([`read_start_build`]: `None`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Build {
        /// Its release.
        pub release: u64,
        /// The newest level it reads.
        pub reads: u32,
    }

    /// The tag before a [`Build`] in a replication start.
    const BUILD: u8 = 0xB1;

    /// [`start_body`] with the replica's build after the start.
    pub fn start_body_built(slot: &str, start: &Start, build: &Build) -> Vec<u8> {
        let mut out = start_body(slot, start);
        out.push(BUILD);
        put::u64(&mut out, build.release);
        put::u32(&mut out, build.reads);
        out
    }

    /// A [`kind::REPLICATE`]'s slot and start.
    pub fn read_start(body: &[u8]) -> Result<(String, Start), Malformed> {
        let mut r = Reader::new(body);
        read_start_from(&mut r)
    }

    fn read_start_from(r: &mut Reader<'_>) -> Result<(String, Start), Malformed> {
        let slot = r.str()?;
        let start = match r.u8()? {
            0 => Start::Seed,
            1 => Start::Resume {
                restart: r.u64()?,
                after: r.u64()?,
                epoch: r.u64()?,
                system: r.u64()?,
            },
            _ => return Err(Malformed("a replication start neither seed nor resume")),
        };
        Ok((slot, start))
    }

    /// The replica's build a [`kind::REPLICATE`] carries after its start;
    /// `None` from a replica of a release before builds were said.
    pub fn read_start_build(body: &[u8]) -> Result<Option<Build>, Malformed> {
        let mut r = Reader::new(body);
        read_start_from(&mut r)?;
        if r.is_empty() {
            return Ok(None);
        }
        if r.u8()? != BUILD {
            return Err(Malformed(
                "a replication start with something after it not a build",
            ));
        }
        Ok(Some(Build {
            release: r.u64()?,
            reads: r.u32()?,
        }))
    }

    /// A message's kind and body.
    pub fn encode(m: &Message) -> (u8, Vec<u8>) {
        let mut out = Vec::new();
        let kind = match m {
            Message::Seed {
                ts,
                time,
                restart,
                epoch,
            } => {
                put::u64(&mut out, *ts);
                put_time(&mut out, *time);
                put::u64(&mut out, *restart);
                put::u64(&mut out, *epoch);
                kind::SEED
            }
            Message::SeedKeys(pairs) => {
                put::u32(&mut out, pairs.len() as u32);
                for (k, v) in pairs {
                    put::bytes(&mut out, k);
                    put::bytes(&mut out, v);
                }
                kind::SEED_KEYS
            }
            Message::SeedEnd => kind::SEED_END,
            Message::Commit {
                ts,
                time,
                end,
                restart,
                writes,
            } => {
                put::u64(&mut out, *ts);
                put_time(&mut out, *time);
                put::u64(&mut out, *end);
                put::u64(&mut out, *restart);
                put_writes(&mut out, writes);
                kind::COMMIT
            }
            Message::CommitPart(writes) => {
                put_writes(&mut out, writes);
                kind::COMMIT_PART
            }
            Message::Branches(all) => {
                put::u32(&mut out, all.len() as u32);
                for b in all {
                    put::str(&mut out, &b.name);
                    put::str(&mut out, &b.parent);
                    put::u32(&mut out, b.id);
                }
                kind::BRANCHES
            }
            Message::Children(all) => {
                put::u32(&mut out, all.len() as u32);
                for b in all {
                    put::str(&mut out, &b.name);
                    put::u32(&mut out, b.id);
                    match b.made_at {
                        Some(ts) => {
                            out.push(1);
                            put::u64(&mut out, ts);
                        }
                        None => out.push(0),
                    }
                }
                kind::CHILDREN
            }
            Message::Routes(routes) => {
                put::u32(&mut out, routes.len() as u32);
                for (start, end, engine) in routes {
                    put::bytes(&mut out, start);
                    put::bytes(&mut out, end);
                    out.push(*engine);
                }
                kind::ROUTES
            }
            Message::Heartbeat {
                ts,
                now,
                epoch,
                slots,
            } => {
                put::u64(&mut out, *ts);
                put::u64(&mut out, *now);
                put::u64(&mut out, *epoch);
                put::u32(&mut out, slots.len() as u32);
                for (name, applied) in slots {
                    put::str(&mut out, name);
                    put::u64(&mut out, *applied);
                }
                kind::HEARTBEAT
            }
        };
        (kind, out)
    }

    /// The message a frame of the stream holds; `None` for a kind that is
    /// not one (an error, for the caller to read).
    pub fn decode(kind: u8, body: &[u8]) -> Result<Option<Message>, Malformed> {
        let mut r = Reader::new(body);
        let m = match kind {
            kind::SEED => Message::Seed {
                ts: r.u64()?,
                time: time(&mut r)?,
                restart: r.u64()?,
                epoch: r.u64()?,
            },
            kind::SEED_KEYS => {
                let n = r.u32()? as usize;
                let mut pairs = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    let k = r.bytes()?.to_vec();
                    let v = r.bytes()?.to_vec();
                    pairs.push((k, v));
                }
                Message::SeedKeys(pairs)
            }
            kind::SEED_END => Message::SeedEnd,
            kind::COMMIT => {
                let ts = r.u64()?;
                let time = time(&mut r)?;
                let end = r.u64()?;
                let restart = r.u64()?;
                let writes = writes(&mut r)?;
                Message::Commit {
                    ts,
                    time,
                    end,
                    restart,
                    writes,
                }
            }
            kind::COMMIT_PART => Message::CommitPart(writes(&mut r)?),
            kind::BRANCHES => {
                let n = r.u32()? as usize;
                let mut all = Vec::with_capacity(n.min(1 << 10));
                for _ in 0..n {
                    all.push(BranchOf {
                        name: r.str()?,
                        parent: r.str()?,
                        id: r.u32()?,
                    });
                }
                Message::Branches(all)
            }
            kind::CHILDREN => {
                let n = r.u32()? as usize;
                let mut all = Vec::with_capacity(n.min(1 << 10));
                for _ in 0..n {
                    let name = r.str()?;
                    let id = r.u32()?;
                    let made_at = match r.u8()? {
                        0 => None,
                        _ => Some(r.u64()?),
                    };
                    all.push(ChildOf { name, id, made_at });
                }
                Message::Children(all)
            }
            kind::ROUTES => {
                let n = r.u32()? as usize;
                let mut routes = Vec::with_capacity(n.min(1 << 10));
                for _ in 0..n {
                    let start = r.bytes()?.to_vec();
                    let end = r.bytes()?.to_vec();
                    routes.push((start, end, r.u8()?));
                }
                Message::Routes(routes)
            }
            kind::HEARTBEAT => {
                let ts = r.u64()?;
                let now = r.u64()?;
                let epoch = r.u64()?;
                let n = r.u32()? as usize;
                let mut slots = Vec::with_capacity(n.min(1 << 10));
                for _ in 0..n {
                    slots.push((r.str()?, r.u64()?));
                }
                Message::Heartbeat {
                    ts,
                    now,
                    epoch,
                    slots,
                }
            }
            _ => return Ok(None),
        };
        if !r.is_empty() {
            return Err(Malformed("a replication message longer than its fields"));
        }
        Ok(Some(m))
    }

    /// The body of a [`kind::APPLIED`].
    pub fn applied_body(restart: u64, ts: u64) -> Vec<u8> {
        let mut out = Vec::new();
        put::u64(&mut out, restart);
        put::u64(&mut out, ts);
        out
    }

    /// A [`kind::APPLIED`]'s restart LSN and timestamp.
    pub fn read_applied(body: &[u8]) -> Result<(u64, u64), Malformed> {
        let mut r = Reader::new(body);
        Ok((r.u64()?, r.u64()?))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn messages_round_trip() {
            let all = [
                Message::Seed {
                    ts: 7,
                    time: Some(9),
                    restart: 11,
                    epoch: 2,
                },
                Message::Seed {
                    ts: 7,
                    time: None,
                    restart: 11,
                    epoch: 0,
                },
                Message::SeedKeys(vec![(b"a".to_vec(), b"1".to_vec()), (vec![], vec![0])]),
                Message::SeedEnd,
                Message::Commit {
                    ts: 8,
                    time: None,
                    end: 100,
                    restart: 90,
                    writes: vec![(b"a".to_vec(), Some(b"x".to_vec())), (b"b".to_vec(), None)],
                },
                Message::CommitPart(vec![(b"c".to_vec(), None)]),
                Message::Routes(vec![
                    (b"k".to_vec(), b"l".to_vec(), 2),
                    (vec![], vec![0], 1),
                ]),
                Message::Routes(vec![]),
                Message::Branches(vec![
                    BranchOf {
                        name: "dev".into(),
                        parent: "main".into(),
                        id: 3,
                    },
                    BranchOf {
                        name: "pr-1".into(),
                        parent: "dev".into(),
                        id: 4,
                    },
                ]),
                Message::Branches(vec![]),
                Message::Children(vec![
                    ChildOf {
                        name: "dev".into(),
                        id: 3,
                        made_at: Some(17),
                    },
                    ChildOf {
                        name: "x".into(),
                        id: 9,
                        made_at: None,
                    },
                ]),
                Message::Children(vec![]),
                Message::Heartbeat {
                    ts: 8,
                    now: 12,
                    epoch: 3,
                    slots: vec![("b".into(), 7), ("c_2".into(), 0)],
                },
                Message::Heartbeat {
                    ts: 8,
                    now: 12,
                    epoch: 0,
                    slots: vec![],
                },
            ];
            for m in all {
                let (k, b) = encode(&m);
                assert_eq!(decode(k, &b).unwrap(), Some(m.clone()));
                if !b.is_empty() {
                    assert!(decode(k, &b[..b.len() - 1]).is_err());
                }
            }
            for s in [
                Start::Seed,
                Start::Resume {
                    restart: 5,
                    after: 6,
                    epoch: 1,
                    system: 9,
                },
            ] {
                assert_eq!(
                    read_start(&start_body("r1", &s)).unwrap(),
                    ("r1".into(), s.clone())
                );
                assert_eq!(read_start_build(&start_body("r1", &s)).unwrap(), None);
                // With the build: the start read as before (a primary of
                // a release before), the build after it.
                let b = Build {
                    release: 7 << 21,
                    reads: 3,
                };
                let body = start_body_built("r1", &s, &b);
                assert_eq!(read_start(&body).unwrap(), ("r1".into(), s));
                assert_eq!(read_start_build(&body).unwrap(), Some(b));
            }
            assert_eq!(read_applied(&applied_body(3, 4)).unwrap(), (3, 4));
        }
    }
}
