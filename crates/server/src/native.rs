// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The nucleus protocol (`ncp`, DOCS §10): one connection.

use std::collections::VecDeque;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use nucleus_kv::Kv;
use nucleus_sql::ext::TypeRef;
use nucleus_sql::{DataType, Error, OutColumn, Row, Session, Sink, TxnStatus, Value};
use nucleus_wire::{Reader, WireValue, message_waiting, put, read_value, tag};

use crate::Config;

/// The connection's read and write buffers: 64 KiB, so a large result
/// goes out in few writes (and, over TLS, in full-size records) rather
/// than one per 8 KiB.
const WIRE_BUFFER: usize = 64 << 10;

/// The newest protocol version this server speaks ([`nucleus_wire::VERSION`]).  Version 2 adds
/// registered types (value and type tag 11: name and binary form); a
/// version-1 client gets them as text.  Version 3 adds tags 12–20
/// (`smallint`, `integer`, `real`, `bytea`, `time`, `char(n)`, `inet`,
/// `cidr`, enums); an older client gets them as before — integers as
/// `bigint`, a real as a double, the rest as text.  Version 4 logs in by
/// SCRAM-SHA-256 (`A` / `a` messages), so a password never crosses the
/// wire; older clients still send theirs in clear.  Version 5 adds a hint
/// to `E` (what to do about the error; empty: none).  Version 6 streams:
/// `Q` carries a fetch size, and a result fetched in batches pauses with
/// `S` after each until the client asks for more (`F`) or no more (`c`).
/// Version 7 adds the columnar result format (2): batches `B` of a buffer
/// per column instead of a `D` per row; and `COPY … FROM STDIN`: `I`, then
/// the client's data (`d` bytes, `B` batches of typed rows) to `e` (or
/// `f`).  Version 8 a subject's key (`k`); version 9 requests on a
/// collection's documents (`O`), compiled to one statement each
/// (`nucleus_sql::documents`).  Version 12 adds the server's role to `W`
/// and the session's commit token to `R` (PLAN.md §M17.5 R5).  Version 18
/// adds `N`, what a statement says beside its result, and what an error
/// concerns to `E` (PLAN.md §M30 A8).
pub const VERSION: u16 = nucleus_wire::VERSION;
/// The oldest it still speaks.
pub const MIN_VERSION: u16 = nucleus_wire::MIN_VERSION;

/// An outgoing message.
struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    fn new(kind: u8) -> Self {
        let mut buf = Vec::new();
        nucleus_wire::begin_frame(&mut buf, kind);
        Self { buf }
    }
    fn u8(mut self, v: u8) -> Self {
        self.buf.push(v);
        self
    }
    fn u16(mut self, v: u16) -> Self {
        put::u16(&mut self.buf, v);
        self
    }
    fn u32(mut self, v: u32) -> Self {
        put::u32(&mut self.buf, v);
        self
    }
    fn u64(mut self, v: u64) -> Self {
        put::u64(&mut self.buf, v);
        self
    }
    fn str(mut self, s: &str) -> Self {
        put::str(&mut self.buf, s);
        self
    }
    fn ty(mut self, t: Option<DataType>, version: u16) -> Self {
        match t {
            Some(DataType::Ext(t)) if version >= 2 && !t.imp().travels_as_text() => {
                self.u8(tag::EXT).str(t.name())
            }
            Some(DataType::Enum(e)) if version >= 3 => self.u8(tag::ENUM).str(e.name()),
            None => self.u8(tag::NULL),
            Some(t @ DataType::Array(e)) => {
                self = self.u8(type_tag(t, version));
                self.u8(type_tag(*e, version))
            }
            Some(t) => self.u8(type_tag(t, version)),
        }
    }
    fn value(mut self, v: &Value, ty: Option<DataType>, version: u16) -> Self {
        wire_value(&mut self.buf, v, ty, version);
        self
    }
    fn finish(mut self) -> Vec<u8> {
        nucleus_wire::end_frame(&mut self.buf, 0);
        self.buf
    }
}

/// A column type's tag in protocol `version` (DOCS §10).
pub(crate) fn type_tag(t: DataType, version: u16) -> u8 {
    let v3 = version >= 3;
    match t {
        DataType::Bool => tag::BOOL,
        DataType::SmallInt if v3 => tag::SMALLINT,
        DataType::Integer if v3 => tag::INTEGER,
        DataType::SmallInt | DataType::Integer | DataType::BigInt => tag::BIGINT,
        DataType::Real if v3 => tag::REAL,
        DataType::Real | DataType::Float => tag::DOUBLE,
        DataType::Bytea if v3 => tag::BYTEA,
        DataType::Time if v3 => tag::TIME,
        DataType::Char if v3 => tag::CHAR,
        DataType::Inet if v3 => tag::INET,
        DataType::Cidr if v3 => tag::CIDR,
        DataType::Text
        | DataType::Char
        | DataType::Bytea
        | DataType::Time
        | DataType::Inet
        | DataType::Cidr => tag::TEXT,
        DataType::Numeric => tag::NUMERIC,
        DataType::Date => tag::DATE,
        DataType::Timestamp => tag::TIMESTAMP,
        DataType::TimestampTz => tag::TIMESTAMPTZ,
        DataType::Interval => tag::INTERVAL,
        DataType::Array(_) => tag::ARRAY,
        // Registered types (to version-1 clients) and enums (before
        // version 3) travel as text; records and composite values always.
        DataType::Ext(_) | DataType::Enum(_) | DataType::Composite(_) | DataType::Record => {
            tag::TEXT
        }
    }
}

/// Appends a value of column type `ty` in the protocol's encoding (DOCS
/// §10, [`nucleus_wire`]) — the protocol's own, not the storage's.
pub(crate) fn wire_value(buf: &mut Vec<u8>, v: &Value, ty: Option<DataType>, version: u16) {
    let v3 = version >= 3;
    match v {
        Value::Null => put::null(buf),
        Value::Bool(b) => put::bool(buf, *b),
        Value::Int(i) => match ty {
            Some(DataType::SmallInt) if v3 => put::smallint(buf, *i as i16),
            Some(DataType::Integer) if v3 => put::integer(buf, *i as i32),
            _ => put::bigint(buf, *i),
        },
        Value::Real(f) if v3 => put::real(buf, *f),
        Value::Real(f) => put::double(buf, f64::from(*f)),
        Value::Float(f) => put::double(buf, *f),
        Value::Text(s) => put::text(buf, s),
        Value::Numeric(d) => put::numeric(buf, d.mantissa(), d.scale() as u8),
        Value::Date(d) => put::date(buf, *d),
        Value::Timestamp(t) => put::timestamp(buf, *t, false),
        Value::TimestampTz(t) => put::timestamp(buf, *t, true),
        Value::Interval(i) => put::interval(buf, i.months, i.days, i.micros),
        Value::Bytea(b) if v3 => put::bytea(buf, b),
        Value::Time(t) if v3 => put::time(buf, *t),
        Value::Inet(n) | Value::Cidr(n) if v3 => {
            let b = n.to_bytes();
            put::net(buf, matches!(v, Value::Cidr(_)), b[0], b[1], &b[2..]);
        }
        // char(n) and enum values are text (their column types say what
        // they are); older clients get the others as text too.
        Value::Bytea(_)
        | Value::Time(_)
        | Value::Char(_)
        | Value::Inet(_)
        | Value::Cidr(_)
        | Value::Enum(_)
        | Value::Record(_) => put::text(buf, &v.render()),
        Value::Array(items) => {
            put::array(buf, items.len());
            let elem = ty.and_then(DataType::element);
            for item in items {
                wire_value(buf, item, elem, version);
            }
        }
        Value::Ext(t, bytes) if version >= 2 && !t.imp().travels_as_text() => {
            match t.imp().wire_output(v) {
                Some(form) => put::ext(buf, t.name(), &form),
                None => put::ext(buf, t.name(), bytes),
            }
        }
        // Registered types travel as text to version-1 clients, some always.
        Value::Ext(..) => put::text(buf, &v.render()),
    }
}

fn protocol(what: impl Into<String>) -> Error {
    Error {
        code: "08P01",
        message: what.into(),
        hint: None,
        more: None,
    }
}

fn read_message<R: Read + ?Sized>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    nucleus_wire::read_frame(r)
}

/// Reads the fields of a client message.
struct Body<'a> {
    r: Reader<'a>,
}

impl<'a> Body<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { r: Reader::new(b) }
    }
    fn u8(&mut self) -> Result<u8, Error> {
        self.r.u8().map_err(malformed)
    }
    fn u16(&mut self) -> Result<u16, Error> {
        self.r.u16().map_err(malformed)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        self.r.u32().map_err(malformed)
    }
    fn str(&mut self) -> Result<String, Error> {
        self.r.str().map_err(malformed)
    }
    fn u64(&mut self) -> Result<u64, Error> {
        self.r.u64().map_err(malformed)
    }
}

/// An `O` message's request (PLAN.md §M16 Q4).
fn document_request(body: &[u8]) -> Result<nucleus_sql::documents::Request, Error> {
    use nucleus_sql::documents::{Op, Request};
    let mut b = Body::new(body);
    let op = Op::of(b.u8()?)?;
    let flags = b.u8()?;
    Ok(Request {
        op: Some(op),
        many: flags & 1 != 0,
        upsert: flags & 2 != 0,
        collection: b.str()?,
        filter: b.str()?,
        body: b.str()?,
        sort: b.str()?,
        skip: b.u64()?,
        limit: b.u64()?,
    })
}

fn malformed(e: nucleus_wire::Malformed) -> Error {
    protocol(e.0)
}

/// `E` for a session of `version` (0: before one was agreed).
fn error_msg(e: &Error, version: u16) -> Vec<u8> {
    said(Msg::new(b'E'), e, version).finish()
}

/// An error's fields, or a notice's.
fn said(m: Msg, e: &Error, version: u16) -> Msg {
    let m = m.str(e.code).str(&e.message);
    if version < 5 {
        return m;
    }
    let mut m = m.str(e.hint.as_deref().unwrap_or(""));
    if version >= 18 {
        let more = e.more.as_deref().cloned().unwrap_or_default();
        nucleus_wire::Said {
            detail: more.detail,
            context: more.context,
            schema: more.schema,
            table: more.table,
            column: more.column,
            datatype: more.datatype,
            constraint: more.constraint,
        }
        .put(&mut m.buf);
    }
    m
}

/// Ready: the transaction status — and, from version 12, the session's
/// last commit (its commit token, `nc_last_commit()`).
fn ready_msg(session: &Session, version: u16) -> Vec<u8> {
    let m = Msg::new(b'R').u8(match session.status() {
        TxnStatus::Idle => 0,
        TxnStatus::InBlock => 1,
        TxnStatus::Failed => 2,
    });
    if version >= 12 {
        m.u64(session.last_commit()).finish()
    } else {
        m.finish()
    }
}

/// What the server is, for the Welcome ([`nucleus_wire::role`]).
fn role(config: &Config, kv: &dyn Kv) -> u8 {
    if !kv.is_replica() {
        nucleus_wire::role::PRIMARY
    } else if config
        .replica
        .as_ref()
        .is_some_and(|r| r.state().promoted.is_none())
    {
        nucleus_wire::role::REPLICA
    } else {
        nucleus_wire::role::READ_ONLY
    }
}

/// `INSERT 0 3` → (`INSERT`, 3); `CREATE TABLE` → (`CREATE TABLE`, 0).
fn split_tag(tag: &str) -> (String, u64) {
    let words: Vec<&str> = tag.split_whitespace().collect();
    match words.last().and_then(|w| w.parse::<u64>().ok()) {
        Some(n) => {
            let cmd: Vec<&str> = words[..words.len() - 1]
                .iter()
                .copied()
                .filter(|w| w.parse::<u64>().is_err())
                .collect();
            (cmd.join(" "), n)
        }
        None => (tag.to_string(), 0),
    }
}

fn logger(config: &Config, id: u32) -> impl Fn(&str, &str) + '_ {
    move |what: &str, text: &str| {
        if config.log_queries {
            nucleus_platform::log!(
                "nucleus-server: [{id}] {what}: {}",
                nucleus_sql::statements::redacted(text.trim())
            );
        }
    }
}

/// Serves one client until it says Bye or goes away.
pub fn handle(mut stream: TcpStream, kv: Arc<dyn Kv>, config: &Config, id: u32) -> io::Result<()> {
    let log = logger(config, id);
    // Logged in by then, or shut down: the proxy's header, TLS's handshake
    // and the login all within it.
    let login = crate::LoginDeadline::start(&stream, config.login_timeout);
    // Behind a trusted proxy, the address its header names.
    let peer = crate::transport::client_address(&mut stream, &config.trusted_proxies)?;
    // A client that starts with a TLS handshake asks for TLS (§10).
    let mut first = [0u8; 1];
    if stream.peek(&mut first)? == 0 {
        return Ok(());
    }
    let mut tls_info = None;
    // The socket itself, for a replica's stream's timeout (TLS or not).
    // Plain, the very handle read and written: on Windows a socket's
    // timeouts belong to its handle, and a clone's (a handle duplicated)
    // do not reach the reads of the original.
    let socket;
    let stream: Box<dyn crate::Stream> = if first[0] == crate::transport::TLS_HANDSHAKE {
        socket = stream.try_clone().ok().map(Arc::new);
        let Some(tls) = &config.tls else {
            log("tls", "refused: this server has no TLS configured");
            return Ok(());
        };
        let secured = tls.accept(stream)?;
        log(
            "tls",
            &format!(
                "{} {} {}",
                secured.info.version, secured.info.cipher, secured.info.key_agreement
            ),
        );
        tls_info = Some(secured.info);
        secured.stream
    } else {
        let shared = Arc::new(stream);
        socket = Some(Arc::clone(&shared));
        Box::new(crate::transport::SharedSocket(shared))
    };
    serve(
        stream,
        kv,
        config,
        id,
        peer,
        tls_info,
        socket.clone().map(|s| s as Arc<dyn crate::Peer>),
        socket,
        Some(login),
        None,
    )
}

/// Serves one client over any byte stream until it says Bye or goes
/// away — a connection made in the process, or a fuzzer's bytes: no TLS
/// and no client address.
pub fn handle_stream(
    stream: Box<dyn crate::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
) -> io::Result<()> {
    serve(stream, kv, config, id, None, None, None, None, None, None)
}

/// [`handle_stream`] over a Unix socket.
#[cfg(unix)]
pub fn handle_local(
    stream: std::os::unix::net::UnixStream,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
) -> io::Result<()> {
    let shared = Arc::new(stream);
    let peer: Arc<dyn crate::Peer> = Arc::clone(&shared) as _;
    let stream = Box::new(crate::transport::SharedSocket(shared));
    serve(
        stream,
        kv,
        config,
        id,
        None,
        None,
        Some(peer),
        None,
        None,
        None,
    )
}

/// [`handle_stream`] for a session of this process: `requests` is given
/// the session's once it has logged in, for its owner to cancel one
/// directly, without the second connection a client elsewhere needs.
pub fn handle_in_process(
    stream: Box<dyn crate::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    requests: &OnceLock<Arc<nucleus_sql::cancel::Requests>>,
    client: Arc<dyn crate::Peer>,
) -> io::Result<()> {
    serve(
        stream,
        kv,
        config,
        id,
        None,
        None,
        Some(client),
        None,
        None,
        Some(requests),
    )
}

/// Serves one client over a byte stream a front end opened — `ncp`
/// carried in another protocol (WebSocket, `modules/web`) — with the
/// client's address and the TLS it came over, for the login's throttle,
/// its audit and SCRAM's channel binding.
pub fn handle_carried(
    stream: Box<dyn crate::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    peer: Option<std::net::IpAddr>,
    tls_info: Option<crate::TlsInfo>,
) -> io::Result<()> {
    handle_carried_over(stream, kv, config, id, peer, tls_info, None)
}

/// [`handle_carried`], with the connection it is carried on: its client
/// looked for while a statement runs ([`crate::ClientCheck`]).
pub fn handle_carried_over(
    stream: Box<dyn crate::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    peer: Option<std::net::IpAddr>,
    tls_info: Option<crate::TlsInfo>,
    over: Option<Arc<dyn crate::Peer>>,
) -> io::Result<()> {
    serve(
        stream, kv, config, id, peer, tls_info, over, None, None, None,
    )
}

/// No node of the cluster's ranges here.
fn no_ranges() -> Error {
    Error {
        code: "55000",
        message: "this server is no node of a cluster's ranges".into(),
        hint: Some("start it with --join, or after `nucleus cluster init`".into()),
        more: None,
    }
}

/// The key a call is on (a transaction's command: its key; unreadable,
/// none — refused).
fn kv_key(op: &nucleus_wire::kv::Op) -> std::borrow::Cow<'_, [u8]> {
    use nucleus_wire::kv::Op;
    match op {
        Op::Get { key } | Op::Put { key, .. } | Op::Delete { key } | Op::Cas { key, .. } => {
            key.as_slice().into()
        }
        Op::Txn { op } | Op::TxnWhere { op, .. } => nucleus_raft::mvcc::TxnOp::from_bytes(op)
            .map(|o| o.key().to_vec())
            .unwrap_or_default()
            .into(),
        // (On no key: the node's own answer.)
        Op::Ping => (&[1u8][..]).into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    stream: Box<dyn crate::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    peer: Option<std::net::IpAddr>,
    tls_info: Option<crate::TlsInfo>,
    client: Option<Arc<dyn crate::Peer>>,
    socket: Option<Arc<TcpStream>>,
    deadline: Option<crate::LoginDeadline>,
    requests: Option<&OnceLock<Arc<nucleus_sql::cancel::Requests>>>,
) -> io::Result<()> {
    let log = logger(config, id);
    let shown = tls_info.as_ref().is_some_and(|t| t.peer);
    let (r, w) = crate::transport::split(stream);
    let mut input = BufReader::with_capacity(WIRE_BUFFER, r);
    let mut out = BufWriter::with_capacity(WIRE_BUFFER, w);

    let first = read_message(&mut input)?;
    if first.0 == nucleus_wire::kind::CANCEL {
        // Another session's request given up: all this connection is for.
        out.write_all(&cancel(&first.1, &log))?;
        return out.flush();
    }
    if first.0 == nucleus_wire::kind::IDENTIFY {
        out.write_all(&identity(&*kv, config))?;
        return out.flush();
    }
    // Hello, and the login it starts.
    let hello = login(
        first,
        &mut input,
        &mut out,
        &kv,
        config,
        tls_info.as_ref(),
        peer,
        &log,
    )?;
    let (version, mut session) = match hello {
        Ok(v) => v,
        Err(e) => {
            out.write_all(&error_msg(&e, 0))?;
            return out.flush();
        }
    };
    if let Some(r) = requests {
        let _ = r.set(Arc::clone(session.requests()));
    }
    let _check = crate::ClientCheck::start(client, session.requests(), config.client_check);
    let reachable = reachable(kv.as_ref(), id, &session);
    welcome(
        &mut out,
        version,
        &session,
        role(config, kv.as_ref()),
        &reachable,
        id,
    )?;
    out.flush()?;
    drop(deadline);

    // Whether it speaks for another server, asked at its first such message.
    let mut a_server = AsServer {
        known: None,
        unproven: config.known_peers && !shown,
    };
    loop {
        let (kind, body) = read_message(&mut input)?;
        if kind == nucleus_wire::kind::VOTE || kind == nucleus_wire::kind::LEASE {
            // Another member of the cluster (PLAN.md §M17.5 R4c).
            let refused = if version < 11 {
                Some(protocol("a cluster needs protocol version 11"))
            } else if let Some(e) = a_server.refused(&session, "a cluster's member") {
                Some(e)
            } else if config.cluster.is_none() {
                Some(Error {
                    code: "55000",
                    message: "this server is no cluster's member".into(),
                    hint: Some("start it with --cluster".into()),
                    more: None,
                })
            } else {
                None
            };
            match (refused, &config.cluster) {
                (None, Some(member)) => match nucleus_wire::cluster::decode(kind, &body) {
                    Ok(Some(req)) => {
                        let reply = member.answer(&req);
                        out.write_all(&nucleus_wire::frame(
                            nucleus_wire::kind::CLUSTER_REPLY,
                            &nucleus_wire::cluster::reply_body(reply),
                        ))?;
                    }
                    _ => out.write_all(&error_msg(
                        &protocol("a malformed cluster request"),
                        version,
                    ))?,
                },
                (Some(e), _) => out.write_all(&error_msg(&e, version))?,
                (None, None) => out.write_all(&error_msg(&protocol("no cluster"), version))?,
            }
            out.flush()?;
            continue;
        }
        if kind == nucleus_wire::kind::RAFT {
            // Another node of the cluster's ranges (PLAN.md §M20): its
            // frames taken in, one after another, none answered.
            let refused = if version < 16 {
                Some(protocol("a cluster's ranges need protocol version 16"))
            } else if let Some(e) = a_server.refused(&session, "a cluster's node") {
                Some(e)
            } else if config.kvnode.is_none() {
                Some(no_ranges())
            } else {
                None
            };
            match (refused, &config.kvnode) {
                (None, Some(node)) => node.deliver(body),
                (refused, _) => {
                    // Refused: said once, and the connection closed (the
                    // sender writes on, unanswered).
                    out.write_all(&error_msg(&refused.unwrap_or_else(no_ranges), version))?;
                    return out.flush();
                }
            }
            continue;
        }
        if kind == nucleus_wire::kind::KV {
            // A call on the replicated key-value store (PLAN.md §M20).
            let reply = if version < 16 {
                Err(protocol("the key-value store needs protocol version 16"))
            } else if let Some(e) = a_server.refused(&session, "the key-value store's client") {
                // (Grants on it: later.)
                Err(e)
            } else {
                match (&config.kvnode, nucleus_wire::kv::decode(&body)) {
                    (None, _) => Err(no_ranges()),
                    (_, Err(_)) => Err(protocol("a malformed key-value call")),
                    (Some(node), Ok((op, hops))) => {
                        if !crate::kvnode::client_key(&kv_key(&op)) {
                            Err(Error {
                                code: "22023",
                                message: "a key-value store's key starts at byte 0x01 \
                                          (below are the cluster's own)"
                                    .into(),
                                hint: None,
                                more: None,
                            })
                        } else {
                            Ok(node.call(&op, hops))
                        }
                    }
                }
            };
            match reply {
                Ok(r) => out.write_all(&nucleus_wire::frame(
                    nucleus_wire::kind::KV_REPLY,
                    &nucleus_wire::kv::reply_body(&r),
                ))?,
                Err(e) => out.write_all(&error_msg(&e, version))?,
            }
            out.flush()?;
            continue;
        }
        if kind == nucleus_wire::kind::REPLICATE {
            // The connection becomes a replica's stream (PLAN.md §M17.5).
            let refused = if version < 11 {
                Some(protocol("replication needs protocol version 11"))
            } else {
                a_server.refused(&session, "a replica")
            };
            match (refused, &config.replication) {
                (Some(e), _) => out.write_all(&error_msg(&e, version))?,
                (None, None) => out.write_all(&error_msg(
                    &Error {
                        code: "55000",
                        message: "this server serves no replicas".into(),
                        hint: Some("start it with --replication".into()),
                        more: None,
                    },
                    version,
                ))?,
                (None, Some(primary)) => {
                    log("replication", "a replica connected");
                    // A replica fallen silent is let go (§M17.5 R6c).
                    if let Some(s) = &socket {
                        s.set_read_timeout(Some(primary.timeout()))?;
                        s.set_write_timeout(Some(primary.timeout()))?;
                    }
                    // The branch the session logged in to (§M17.5).
                    let r = match primary.for_branch(&session.branch_name()) {
                        Ok(p) => p.serve(&body, version, &mut input, &mut out, peer),
                        Err(e) => {
                            out.write_all(&error_msg(
                                &Error {
                                    code: "XX000",
                                    message: format!("the branch's replication: {e}"),
                                    hint: None,
                                    more: None,
                                },
                                version,
                            ))?;
                            out.flush()
                        }
                    };
                    log("replication", "a replica went");
                    return r;
                }
            }
            return out.flush();
        }
        match message(
            &mut session,
            version,
            kind,
            &body,
            &mut input,
            &mut out,
            &log,
            false,
        )? {
            // Ended from another session: its error was the answer.
            Next::Go if session.requests().ended() => return out.flush(),
            Next::Go => {
                // A client that sent the next message already (pipelined)
                // gets the replies together: written when it waits.
                if !message_waiting(input.buffer()) {
                    out.flush()?;
                }
            }
            Next::End => return out.flush(),
        }
    }
}

/// The session's requests made reachable by a secret of its own
/// ([`nucleus_wire::cancel`]), until dropped.
fn reachable(kv: &dyn Kv, id: u32, session: &Session) -> nucleus_sql::cancel::Reachable {
    let mut secret = [0; nucleus_wire::cancel::SECRET];
    kv.random_bytes(&mut secret);
    nucleus_sql::cancel::Reachable::new(id, secret, session.requests())
}

/// The answer to a cancellation (`q`).
fn cancel(body: &[u8], log: &dyn Fn(&str, &str)) -> Vec<u8> {
    match nucleus_wire::cancel::decode(body) {
        Ok(c) => {
            let done = nucleus_sql::cancel::cancel(c.session, &c.secret, c.request);
            log(
                "cancel",
                &format!(
                    "request {} of session {}: {}",
                    c.request,
                    c.session,
                    if done { "cancelled" } else { "nothing to stop" }
                ),
            );
            Msg::new(b'K').str("CANCEL").u64(done.into()).finish()
        }
        Err(e) => error_msg(&malformed(e), 0),
    }
}

/// The answer to who this server is (`i`), to anybody: nothing of its
/// databases, roles or cluster, and its release where the setting
/// `show_release` lets it (not where that cannot be read).
fn identity(kv: &dyn Kv, config: &Config) -> Vec<u8> {
    nucleus_wire::frame(
        nucleus_wire::kind::IDENTIFY,
        &nucleus_wire::identify::body(&who(kv, config)),
    )
}

/// What this server says of itself to anybody.
pub fn who(kv: &dyn Kv, config: &Config) -> nucleus_wire::identify::Identity {
    let shown = kv
        .begin(nucleus_kv::TxnOptions::read_only())
        .map_err(nucleus_sql::Error::from)
        .and_then(|txn| nucleus_sql::dbsettings::get(&*txn, nucleus_sql::dbsettings::SHOW_RELEASE))
        .is_ok_and(|v| v == "on");
    nucleus_wire::identify::Identity {
        oldest: MIN_VERSION,
        newest: VERSION,
        tls: config.tls.is_some(),
        release: shown.then(|| env!("CARGO_PKG_VERSION").to_string()),
    }
}

/// Welcome (the version agreed, the server, the session's id, its secret)
/// and the first Ready.
fn welcome(
    out: &mut impl Write,
    version: u16,
    session: &Session,
    role: u8,
    reachable: &nucleus_sql::cancel::Reachable,
    id: u32,
) -> io::Result<()> {
    let mut m = Msg::new(b'W')
        .u16(version)
        .str(&format!("nucleus {}", env!("CARGO_PKG_VERSION")))
        .u32(id);
    if version >= 12 {
        m = m.u8(role);
    }
    if version >= 17 {
        m.buf.extend_from_slice(reachable.secret());
    }
    out.write_all(&m.finish())?;
    out.write_all(&ready_msg(session, version))
}

/// What the session does after a message.
enum Next {
    /// Reads the next.
    Go,
    /// Ends (Bye, or an error that closes it).
    End,
}

/// Answers one client message (after the login); `input` holds what a
/// statement reads beyond it (`COPY` data, a stream's fetches); `stepped`:
/// for an [`Exchange`], where nothing more can come while it runs.
// The session's parts, each its own (a struct of them would be built for
// this one call).
#[allow(clippy::too_many_arguments)]
fn message<R: Read, W: Write>(
    session: &mut Session,
    version: u16,
    kind: u8,
    body: &[u8],
    input: &mut BufReader<R>,
    out: &mut W,
    log: &dyn Fn(&str, &str),
    stepped: bool,
) -> io::Result<Next> {
    // The session's next request, till its Ready is written: cancelled by
    // its number (every message answered with one counts, malformed too).
    let _running = matches!(kind, b'Q' | b'O' | b'w' | b'k').then(|| session.requests().begin());
    match kind {
        b'Q' => {
            let parsed = (|| -> Result<(String, u8, u32, Vec<Value>), Error> {
                let mut b = Body::new(body);
                let sql = b.str()?;
                let format = b.u8()?;
                let fetch = if version >= 6 { b.u32()? } else { 0 };
                let n = b.u16()? as usize;
                let mut r = b.r;
                let mut params = Vec::with_capacity(n);
                for _ in 0..n {
                    params.push(parameter(&mut r)?);
                }
                Ok((sql, format, fetch, params))
            })();
            match parsed {
                Ok((sql, format, fetch, params)) => {
                    log("query", &sql);
                    let query = Query {
                        sql: &sql,
                        format: match format {
                            1 => Format::Text,
                            2 if version >= 7 => Format::Columnar,
                            _ => Format::Typed,
                        },
                        fetch,
                        params: &params,
                        stepped,
                    };
                    match run(session, &query, version, input, out)? {
                        Ran::Done => {}
                        Ran::Failed(e) => {
                            log("error", &format!("{} {}", e.code, e.message));
                            out.write_all(&error_msg(&e, version))?;
                        }
                        Ran::Close(e) => {
                            if let Some(e) = e {
                                out.write_all(&error_msg(&e, version))?;
                            }
                            return Ok(Next::End);
                        }
                    }
                }
                Err(e) => out.write_all(&error_msg(&e, version))?,
            }
            out.write_all(&ready_msg(session, version))?;
            Ok(Next::Go)
        }
        b'O' if version >= 9 => {
            // A request on a collection's documents: the statement it
            // compiles to, run as a `Q`'s (typed rows, fetched whole).
            match document_request(body).and_then(|r| nucleus_sql::documents::statement(&r)) {
                Ok(sql) => {
                    log("document", &sql);
                    let query = Query {
                        sql: &sql,
                        format: Format::Typed,
                        fetch: 0,
                        params: &[],
                        stepped,
                    };
                    match run(session, &query, version, input, out)? {
                        Ran::Done => {}
                        Ran::Failed(e) => {
                            log("error", &format!("{} {}", e.code, e.message));
                            out.write_all(&error_msg(&e, version))?;
                        }
                        Ran::Close(e) => {
                            if let Some(e) = e {
                                out.write_all(&error_msg(&e, version))?;
                            }
                            return Ok(Next::End);
                        }
                    }
                }
                Err(e) => out.write_all(&error_msg(&e, version))?,
            }
            out.write_all(&ready_msg(session, version))?;
            Ok(Next::Go)
        }
        b'w' if version >= 10 => {
            // A wait on a stream: done outside any transaction, then its
            // answer given as a `Q`'s.
            let waited = (|| -> Result<i64, Error> {
                let mut b = Body::new(body);
                let stream = b.str()?;
                let after = b.r.i64().map_err(malformed)?;
                let ms = b.u32()?;
                log("stream wait", &stream);
                session.wait_stream(
                    &stream,
                    after,
                    std::time::Duration::from_millis(u64::from(ms)),
                )
            })();
            match waited {
                Ok(n) => {
                    let query = Query {
                        sql: "SELECT $1::bigint AS seq",
                        format: Format::Typed,
                        fetch: 0,
                        params: &[Value::Int(n)],
                        stepped,
                    };
                    match run(session, &query, version, input, out)? {
                        Ran::Done => {}
                        Ran::Failed(e) => out.write_all(&error_msg(&e, version))?,
                        Ran::Close(e) => {
                            if let Some(e) = e {
                                out.write_all(&error_msg(&e, version))?;
                            }
                            return Ok(Next::End);
                        }
                    }
                }
                Err(e) => {
                    log("error", &format!("{} {}", e.code, e.message));
                    out.write_all(&error_msg(&e, version))?;
                }
            }
            out.write_all(&ready_msg(session, version))?;
            Ok(Next::Go)
        }
        b'k' if version >= 8 => {
            let parsed = (|| -> Result<(u8, String, [u8; 32]), Error> {
                let mut b = Body::new(body);
                let action = b.u8()?;
                let subject = b.str()?;
                let secret: [u8; 32] =
                    b.r.bytes()
                        .map_err(malformed)?
                        .try_into()
                        .map_err(|_| protocol("a subject's secret is 32 bytes"))?;
                Ok((action, subject, secret))
            })();
            // Logged without the subject or the secret.
            log("subject key", "");
            let done = parsed.and_then(|(action, subject, secret)| match action {
                0 => session.present_subject_key(&subject, secret),
                1 => session.hold_subject_key(&subject, secret),
                a => Err(protocol(format!("no subject key action {a}"))),
            });
            if let Err(e) = done {
                out.write_all(&error_msg(&e, version))?;
            }
            out.write_all(&ready_msg(session, version))?;
            Ok(Next::Go)
        }
        b'X' => Ok(Next::End),
        // Copy data after a COPY that failed before it took any: a client
        // that sends it with the statement (the embedded edition in
        // WebAssembly does) has nothing to wait for — dropped, as
        // PostgreSQL drops it.
        b'd' | b'e' | b'f' => Ok(Next::Go),
        other => {
            out.write_all(&error_msg(
                &protocol(format!("unexpected message {:?}", other as char)),
                version,
            ))?;
            Ok(Next::End)
        }
    }
}

/// One session's server driven by the bytes it is given rather than by a
/// thread waiting for them (sans-IO): each [`feed`](Self::feed) runs the
/// whole messages among what it has and returns the replies.  For a
/// platform without threads — the embedded edition in WebAssembly
/// (PLAN.md §M14.23) — where nothing can wait in the middle of a
/// statement, so a client sends what a statement reads with it: `COPY`
/// data with the `COPY` (a statement that would wait for more ends the
/// session, `08P01`), and results fetched whole (`fetch` 0).
pub struct Exchange {
    kv: Arc<dyn Kv>,
    config: Config,
    id: u32,
    /// The protocol version, once logged in.
    version: Option<u16>,
    /// The session, once logged in — until it ends.
    session: Slot,
    /// Its requests, once logged in.
    requests: Option<Arc<nucleus_sql::cancel::Requests>>,
    /// Its place among the sessions a cancellation reaches.
    reachable: Option<nucleus_sql::cancel::Reachable>,
    /// What came in and is not yet a whole message.
    input: Vec<u8>,
    ended: bool,
}

/// An [`Exchange`]'s session, which another session's end of it takes out
/// ([`reap`]).
type Slot = Arc<Mutex<Option<Session>>>;

/// The exchanges' sessions ended from another one while idle: nobody waits
/// for their clients, so nobody would let them go before the next word.
static IDLE_ENDED: Mutex<Vec<Weak<Mutex<Option<Session>>>>> = Mutex::new(Vec::new());

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drops the sessions ended while idle: their transactions roll back.
/// After an exchange's messages, not in the statement that ended them —
/// it may hold what a rollback needs, and there is no other thread.
fn reap() {
    let ended = std::mem::take(&mut *locked(&IDLE_ENDED));
    for s in ended.iter().filter_map(Weak::upgrade) {
        let session = locked(&s).take();
        drop(session);
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if let Some(r) = &self.requests {
            r.on_end(None);
        }
    }
}

impl Exchange {
    /// A session not yet greeted (Hello is the first message).
    pub fn new(kv: Arc<dyn Kv>, config: Config, id: u32) -> Self {
        Self {
            kv,
            config,
            id,
            version: None,
            session: Slot::default(),
            requests: None,
            reachable: None,
            input: Vec::new(),
            ended: false,
        }
    }

    /// The session logged in, and how another ends it while it is idle.
    fn logs_in(&mut self, version: u16, session: Session) {
        let requests = Arc::clone(session.requests());
        self.version = Some(version);
        *locked(&self.session) = Some(session);
        let slot = Arc::downgrade(&self.session);
        // (One that runs sees it itself, in `feed`.)
        requests.on_end(Some(Arc::new(move |runs| {
            if !runs {
                locked(&IDLE_ENDED).push(Weak::clone(&slot));
            }
        })));
        self.requests = Some(requests);
    }

    /// A session logged in at once, for one request carried over HTTP
    /// (PLAN.md §M16.6b W2): `caller` names the user and carries the
    /// proof, so what it is fed is the messages after a login, and its
    /// replies start with no Welcome.  The error when the login is
    /// refused (`28P01`, `28000`, …), audited and throttled as over a
    /// connection.
    pub fn logged_in(
        kv: Arc<dyn Kv>,
        config: Config,
        id: u32,
        caller: Caller,
    ) -> Result<Self, Error> {
        let (version, session) = login_once(&kv, &config, caller, &logger(&config, id), None)?;
        let mut x = Self::new(kv, config, id);
        x.logs_in(version, session);
        Ok(x)
    }

    /// The protocol version agreed, once logged in.
    pub fn version(&self) -> Option<u16> {
        self.version
    }

    /// Whether the session has ended (Bye, a failed login, a protocol
    /// error, its end from another session, once told); it then takes
    /// nothing more.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Takes the client's bytes and runs each whole message among them
    /// (with what follows it, if its statement reads more); returns what
    /// the server sends back.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if self.ended {
            return out;
        }
        // Ended from another session since the last word: told now.
        if locked(&self.session).is_none()
            && let Some(Err(e)) = self.requests.as_ref().map(|r| r.check())
        {
            self.ended = true;
            return error_msg(&e, self.version.unwrap_or(0));
        }
        self.input.extend_from_slice(bytes);
        while !self.ended && message_waiting(&self.input) {
            let input = std::mem::take(&mut self.input);
            let mut reader = BufReader::new(&input[..]);
            match self.step(&mut reader, &mut out) {
                Ok(Next::Go) => {}
                Ok(Next::End) => self.ended = true,
                Err(e) => {
                    // A statement that read past what was sent (or bytes
                    // that are no message): nothing can wait here.
                    let e = protocol(format!(
                        "a statement read past what was sent ({e}): send COPY data \
                         with its COPY, fetch results whole"
                    ));
                    let version = self.version.unwrap_or(0);
                    out.extend_from_slice(&error_msg(&e, version));
                    self.ended = true;
                }
            }
            let rest = reader.buffer().len() + reader.get_ref().len();
            self.input = input[input.len() - rest..].to_vec();
            // Ended while it ran: its error was the answer.
            if self.requests.as_ref().is_some_and(|r| r.ended()) {
                self.ended = true;
                let session = locked(&self.session).take();
                drop(session);
            }
        }
        reap();
        // No maintenance thread here: the tables where enough rows were
        // deleted are swept after the messages (`Kv::vacuum_garbage`, as
        // the thread does) — about one entry read for each deleted, once
        // past a thousand of them and a fifth of what is left.
        if self.kv.running() == 0
            && self.kv.garbage_due()
            && let Err(e) = self.kv.vacuum_garbage(&mut || true)
        {
            nucleus_platform::log!("nucleus: vacuum of deleted rows: {e}");
        }
        out
    }

    fn step(&mut self, input: &mut BufReader<&[u8]>, out: &mut Vec<u8>) -> io::Result<Next> {
        let log = logger(&self.config, self.id);
        let Some(version) = self.version else {
            let first = read_message(input)?;
            if first.0 == nucleus_wire::kind::CANCEL {
                out.write_all(&cancel(&first.1, &log))?;
                return Ok(Next::End);
            }
            if first.0 == nucleus_wire::kind::IDENTIFY {
                out.write_all(&identity(&*self.kv, &self.config))?;
                return Ok(Next::End);
            }
            match login(first, input, out, &self.kv, &self.config, None, None, &log)? {
                Ok((version, session)) => {
                    let role = role(&self.config, self.kv.as_ref());
                    let reachable = reachable(self.kv.as_ref(), self.id, &session);
                    welcome(out, version, &session, role, &reachable, self.id)?;
                    self.reachable = Some(reachable);
                    drop(log);
                    self.logs_in(version, session);
                    return Ok(Next::Go);
                }
                Err(e) => {
                    out.write_all(&error_msg(&e, 0))?;
                    return Ok(Next::End);
                }
            }
        };
        let mut session = locked(&self.session);
        let Some(session) = session.as_mut() else {
            return Ok(Next::End);
        };
        let (kind, body) = read_message(input)?;
        message(session, version, kind, &body, input, out, &log, true)
    }
}

/// Logs the client in as `hello`, its first message, asks: by SCRAM-SHA-256 from protocol
/// version 4, else by the password Hello carries.  The session, or the
/// error to send.
#[allow(clippy::too_many_arguments)]
fn login(
    (kind, body): (u8, Vec<u8>),
    input: &mut impl Read,
    out: &mut impl Write,
    kv: &Arc<dyn Kv>,
    config: &Config,
    tls: Option<&crate::TlsInfo>,
    peer: Option<std::net::IpAddr>,
    log: &dyn Fn(&str, &str),
) -> io::Result<Result<(u16, Session), Error>> {
    let parsed = (|| -> Result<(u16, String, String, String), Error> {
        if kind != b'H' {
            return Err(protocol("expected Hello"));
        }
        let mut b = Body::new(&body);
        let version = b.u16()?;
        if version < MIN_VERSION {
            return Err(protocol(format!(
                "unsupported protocol version {version} (this server speaks \
                 {MIN_VERSION} to {VERSION})"
            )));
        }
        let user = b.str()?;
        let database = b.str()?;
        let password = b.str()?;
        let client = b.str()?;
        log("hello", &format!("user {user}, client {client}"));
        Ok((version.min(VERSION), user, database, password))
    })();
    let (version, user, database, password) = match parsed {
        Ok(p) => p,
        Err(e) => return Ok(Err(e)),
    };
    if let Some(why) = config.throttle.locked(&**kv, &user) {
        return Ok(Err(Error {
            code: "28000",
            message: why,
            hint: None,
            more: None,
        }));
    }
    let mut identity = None;
    let mut method = "trust";
    let by_certificate = match crate::certificate_login(config, &**kv, tls, &user) {
        Ok(b) => b,
        Err(e) => return Ok(Err(unchecked(e))),
    };
    if by_certificate {
        log("login", &format!("{user} by its client certificate"));
        method = "certificate";
    } else if config.auth.wants_password() {
        method = crate::password_method(config, &**kv, &user);
        if version >= 4 {
            match exchange(input, out, &**kv, config, &user, tls)? {
                Ok(Proved::Password) => {}
                Ok(Proved::Nothing) => {
                    return Ok(Err(refused(kv, config, &user, peer, tls, method, "ncp")));
                }
                Ok(Proved::Bearer(id)) => {
                    log("login", &format!("{} by a bearer token", id.user));
                    identity = Some(id);
                    method = "oidc";
                }
                Err(e) => {
                    let _ = nucleus_sql::session::audit_refused_login(
                        kv,
                        &user,
                        context(peer, tls, method, "ncp"),
                        e.code,
                        &e.message,
                    );
                    return Ok(Err(e));
                }
            }
        } else if crate::directory_user(config, &**kv, &user) {
            // A password sent in Hello: to the directory only over TLS.
            if tls.is_none() || !crate::directory_accepts(config, &user, &password).unwrap_or(false)
            {
                return Ok(Err(refused(kv, config, &user, peer, tls, method, "ncp")));
            }
        } else {
            match config.accepts(&**kv, &user, &password) {
                Ok(true) => {}
                Ok(false) => return Ok(Err(refused(kv, config, &user, peer, tls, method, "ncp"))),
                Err(e) => return Ok(Err(unchecked(e))),
            }
        }
    }
    Ok(admitted(
        kv, config, &user, &database, identity, peer, tls, method, false, "ncp", None,
    )
    .map(|s| (version, s)))
}

/// The login's context, for the access rules and the audit.
fn context(
    peer: Option<std::net::IpAddr>,
    tls: Option<&crate::TlsInfo>,
    method: &str,
    front_end: &str,
) -> nucleus_sql::access::Context {
    nucleus_sql::access::Context {
        client_addr: peer,
        front_end: front_end.into(),
        auth_method: method.into(),
        tls: tls.is_some(),
        key_agreement: tls
            .map(|t| t.key_agreement.clone())
            .filter(|k| !k.is_empty()),
    }
}

/// Whether a connection speaks for another server: its role may
/// ([`Session::may_replicate`]), and where the servers know each other by
/// certificate it showed one.
struct AsServer {
    known: Option<bool>,
    unproven: bool,
}

impl AsServer {
    /// Why it does not; `what` is what it asked to be.
    fn refused(&mut self, session: &Session, what: &str) -> Option<Error> {
        if self.unproven {
            nucleus_platform::log!(
                "nucleus-server: refused: {what} without a certificate of the servers' authority"
            );
            return Some(Error {
                hint: Some(
                    "This server has --peer-tls-ca: start the other with it too, and with a \
                     certificate of that authority (--tls-cert, --tls-key)."
                        .into(),
                ),
                ..nucleus_sql::access::denied(&format!(
                    "{what} shows a certificate of the servers' authority"
                ))
            });
        }
        let may = *self
            .known
            .get_or_insert_with(|| session.may_replicate().unwrap_or(false));
        (!may).then(|| {
            nucleus_sql::access::denied(&format!("{what} needs REPLICATION or a superuser"))
        })
    }
}

/// A login that could not be checked (the catalog could not be read): the
/// error as it is — not a refusal, so not counted against the user (found
/// by CI: a cluster out of time told a client its password was wrong).
fn unchecked(e: nucleus_sql::Error) -> Error {
    Error {
        code: e.code,
        message: e.message,
        hint: e.hint,
        more: e.more,
    }
}

/// A login refused for a wrong password (or none): counted against the
/// user by the throttle, and audited.
fn refused(
    kv: &Arc<dyn Kv>,
    config: &Config,
    user: &str,
    peer: Option<std::net::IpAddr>,
    tls: Option<&crate::TlsInfo>,
    method: &str,
    front_end: &str,
) -> Error {
    config.throttle.failed(&**kv, user, peer);
    let message = format!("password authentication failed for user \"{user}\"");
    let _ = nucleus_sql::session::audit_refused_login(
        kv,
        user,
        context(peer, tls, method, front_end),
        "28P01",
        &message,
    );
    Error {
        code: "28P01",
        message,
        hint: None,
        more: None,
    }
}

/// The session of a client that proved who it is: the branch `database`
/// names, the user (or the bearer token's identity) logged in, room made
/// and the access rules asked — the login recorded in the audit log
/// unless it was (`recorded`) and is admitted again.
#[allow(clippy::too_many_arguments)]
fn admitted(
    kv: &Arc<dyn Kv>,
    config: &Config,
    user: &str,
    database: &str,
    identity: Option<nucleus_sql::access::Identity>,
    peer: Option<std::net::IpAddr>,
    tls: Option<&crate::TlsInfo>,
    method: &str,
    recorded: bool,
    front_end: &str,
    kept: Option<Session>,
) -> Result<Session, Error> {
    // The branch it names (PLAN.md §M14.13) — told only to who logged
    // in: the login is the main database's, the data and the privileges
    // the branch's.
    let data = crate::branch_of(kv, database)?;
    // A session the front end kept from this caller's last request, if it
    // serves this database and is as a login left it: logged in again
    // below, every check made again, its parsed statements and catalog
    // reads kept (issue #28).
    let mut session = match kept {
        Some(mut s) if s.is_over(&data) => {
            if s.reuse() {
                s
            } else {
                Session::with_registry(data, config.registry.clone())
            }
        }
        _ => Session::with_registry(data, config.registry.clone()),
    };
    match &identity {
        Some(id) => session.login_as(id),
        None => session.login(user),
    }
    .and_then(|()| crate::room_for(config, kv, &session))
    .and_then(|()| {
        if recorded {
            session.admit_again(context(peer, tls, method, front_end))
        } else {
            session.admit(context(peer, tls, method, front_end))
        }
    })?;
    config.throttle.succeeded(user);
    Ok(session)
}

/// How a request carried over HTTP says who sent it (PLAN.md §M16.6b
/// W2): in the request itself, with no exchange to answer.
#[derive(Debug, Clone)]
pub enum Credential {
    /// Nothing: for a server that asks for no password, or a client
    /// certificate's login.
    Nothing,
    /// A role's password (HTTP `Basic`): taken only over TLS or from this
    /// machine (the loopback), since it crosses the wire in clear.
    Password(String),
    /// A bearer token (HTTP `Bearer`), checked by the server's
    /// [`crate::Bearer`]; it names the user.
    Bearer(String),
}

/// Who sends a request carried over HTTP: what Hello says on a
/// connection, with the proof that replaces the authentication exchange.
#[derive(Debug, Clone)]
pub struct Caller {
    /// The role it logs in as (a bearer token names its own).
    pub user: String,
    /// The database (a branch's name, or the main one).
    pub database: String,
    /// The protocol version it speaks.
    pub version: u16,
    /// Its name, for the log.
    pub client: String,
    /// Its proof.
    pub credential: Credential,
    /// Its address, for the throttle, the access rules and the audit.
    pub peer: Option<std::net::IpAddr>,
    /// The TLS it came over.
    pub tls: Option<crate::TlsInfo>,
    /// Its login was admitted and recorded in the audit log already — the
    /// same proof again on the same connection: admitted, it is not
    /// recorded again (refused, it is), so a connection's requests are one
    /// login in the log, as a TCP connection's are.
    pub recorded: bool,
    /// The front end it came through (`ncp`, `graphql`): what the session
    /// reads as `nucleus.front_end`, and the audit records.
    pub front_end: String,
}

/// A session logged in as `caller` at once, for a front end that answers
/// a request in it itself (GraphQL, REST): the checks of
/// [`Exchange::logged_in`]'s login — the throttle, the password or token,
/// the access rules, the audit.
pub fn session_for(
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    caller: Caller,
) -> Result<Session, Error> {
    login_once(&kv, config, caller, &logger(config, id), None).map(|(_, s)| s)
}

/// [`session_for`] on `kept`, the session of the same caller's last
/// request on this connection, when it can be reused
/// ([`Session::reuse`]): the same checks — the proof, the role, the
/// access rules — with what it parsed and read of the catalog kept, so a
/// request a front end answers at a time does not start cold (issue #28).
pub fn session_for_reusing(
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    caller: Caller,
    kept: Option<Session>,
) -> Result<Session, Error> {
    login_once(&kv, config, caller, &logger(config, id), kept).map(|(_, s)| s)
}

/// Logs `caller` in at once: the checks a login over a connection makes —
/// the throttle, the password or token, the access rules, the audit —
/// with the proof in hand.
fn login_once(
    kv: &Arc<dyn Kv>,
    config: &Config,
    caller: Caller,
    log: &dyn Fn(&str, &str),
    kept: Option<Session>,
) -> Result<(u16, Session), Error> {
    let Caller {
        user,
        database,
        version,
        client,
        credential,
        peer,
        tls,
        recorded,
        front_end,
    } = caller;
    if version < MIN_VERSION {
        return Err(protocol(format!(
            "unsupported protocol version {version} (this server speaks \
             {MIN_VERSION} to {VERSION})"
        )));
    }
    let version = version.min(VERSION);
    log(
        "hello",
        &format!("user {user}, client {client}, one request"),
    );
    let tls = tls.as_ref();
    let mut identity = None;
    let mut method = "trust";
    let refuse = |code: &'static str, message: String| Error {
        code,
        message,
        hint: None,
        more: None,
    };
    if let Some(why) = config.throttle.locked(&**kv, &user) {
        return Err(refuse("28000", why));
    }
    match credential {
        Credential::Bearer(token) => {
            let Some(bearer) = &config.bearer else {
                return Err(refuse("28000", "this server takes no bearer tokens".into()));
            };
            match bearer.verify(&**kv, &token) {
                Ok(id) => {
                    log("login", &format!("{} by a bearer token", id.user));
                    identity = Some(id);
                    method = "oidc";
                }
                Err(why) => {
                    let e = refuse("28000", format!("the bearer token was not accepted: {why}"));
                    let _ = nucleus_sql::session::audit_refused_login(
                        kv,
                        &user,
                        context(peer, tls, "oidc", &front_end),
                        e.code,
                        &e.message,
                    );
                    return Err(e);
                }
            }
        }
        _ if crate::certificate_login(config, &**kv, tls, &user).map_err(unchecked)? => {
            log("login", &format!("{user} by its client certificate"));
            method = "certificate";
        }
        _ if !config.auth.wants_password() => {}
        Credential::Nothing => {
            return Err(refuse(
                "28000",
                "this server asks who you are: a password (Basic) or a bearer token".into(),
            ));
        }
        Credential::Password(password) => {
            if tls.is_none() && !peer.is_some_and(|a| a.is_loopback()) {
                return Err(refuse(
                    "28000",
                    "a password is taken over HTTP only over TLS or from this machine".into(),
                ));
            }
            method = crate::password_method(config, &**kv, &user);
            let accepted = if crate::directory_user(config, &**kv, &user) {
                tls.is_some() && crate::directory_accepts(config, &user, &password).unwrap_or(false)
            } else {
                config.accepts(&**kv, &user, &password).map_err(unchecked)?
            };
            if !accepted {
                return Err(refused(kv, config, &user, peer, tls, method, &front_end));
            }
        }
    }
    admitted(
        kv, config, &user, &database, identity, peer, tls, method, recorded, &front_end, kept,
    )
    .map(|s| (version, s))
}

/// What a client proved in the exchange.
enum Proved {
    /// Nothing: refused.
    Nothing,
    /// Its password.
    Password,
    /// Who a bearer token says it is.
    Bearer(nucleus_sql::access::Identity),
}

/// An OAUTHBEARER initial response (RFC 7628): a GS2 header, then
/// `\x01`-separated `key=value` pairs, `auth=Bearer <token>` among them.
fn bearer_token(message: &str) -> Option<&str> {
    let (_gs2, pairs) = message.split_once('\x01')?;
    pairs
        .split('\x01')
        .find_map(|kv| kv.strip_prefix("auth="))
        .and_then(|a| {
            a.strip_prefix("Bearer ")
                .or_else(|| a.strip_prefix("bearer "))
        })
        .map(str::trim)
}

/// The authentication exchange: `A` names the mechanisms, then the
/// client's `a` takes one.  SCRAM-SHA-256: `a` (client first) / `A`
/// (server first) / `a` (client final) / `A` (server final); over TLS with a
/// channel binding SCRAM-SHA-256-PLUS is offered too, over TLS 1.3
/// [`nucleus_crypto::EXPORTER`], and the client's GS2 header says which it takes.  OAUTHBEARER (when the server has a
/// [`crate::Bearer`]): one `a` with the token (RFC 7628's initial
/// response), which names the user — Hello's is not used.  PLAIN (RFC
/// 4616), instead of SCRAM, for a role whose password a [`crate::Directory`]
/// checks — over TLS only: one `a` with the password.
fn exchange(
    input: &mut impl Read,
    out: &mut impl Write,
    kv: &dyn Kv,
    config: &Config,
    user: &str,
    tls: Option<&crate::TlsInfo>,
) -> io::Result<Result<Proved, Error>> {
    let mut server = match crate::scram_server(config, kv, user) {
        Ok(s) => s,
        Err(e) => return Ok(Err(unchecked(e))),
    };
    let directory = crate::directory_user(config, kv, user);
    let mut mechanisms = if directory {
        if tls.is_none() {
            return Ok(Err(Error {
                code: "28000",
                message: format!(
                    "the password of \"{user}\" is checked by a directory, which needs TLS"
                ),
                hint: None,
                more: None,
            }));
        }
        String::from("PLAIN")
    } else {
        String::from("SCRAM-SHA-256")
    };
    if let Some(b) = tls.and_then(|t| t.channel_binding.as_deref())
        && !directory
    {
        server = server.with_channel_binding(b.to_vec());
        mechanisms = "SCRAM-SHA-256-PLUS SCRAM-SHA-256".into();
    }
    if let Some(e) = tls.and_then(|t| t.exporter.as_deref())
        && !directory
    {
        server = server.with_exporter(e.to_vec());
        mechanisms.push(' ');
        mechanisms.push_str(nucleus_crypto::EXPORTER);
    }
    if config.bearer.is_some() {
        mechanisms.push_str(" OAUTHBEARER");
    }
    let send = |out: &mut dyn Write, s: &str| -> io::Result<()> {
        out.write_all(&Msg::new(b'A').str(s).finish())?;
        out.flush()
    };
    let receive = |input: &mut dyn Read| -> io::Result<Result<String, Error>> {
        let (kind, body) = read_message(input)?;
        if kind != b'a' {
            return Ok(Err(protocol("expected an authentication response")));
        }
        Ok(Body::new(&body).str())
    };
    send(out, &mechanisms)?;
    let first = match receive(input)? {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    if directory && first.contains('\0') {
        // PLAIN: [authzid] NUL authcid NUL password; the user is Hello's.
        let mut parts = first.splitn(3, '\0');
        let (_authzid, authcid, password) = (parts.next(), parts.next(), parts.next());
        if authcid.is_some_and(|a| !a.is_empty() && a != user) {
            return Ok(Ok(Proved::Nothing));
        }
        return Ok(
            match crate::directory_accepts(config, user, password.unwrap_or_default()) {
                Ok(true) => Ok(Proved::Password),
                Ok(false) => Ok(Proved::Nothing),
                Err(why) => Err(Error {
                    code: "08006",
                    message: format!("the directory could not check the password: {why}"),
                    hint: None,
                    more: None,
                }),
            },
        );
    }
    if directory {
        return Ok(Err(protocol("expected a PLAIN response")));
    }
    if let Some(bearer) = &config.bearer
        && first.contains('\x01')
    {
        let Some(token) = bearer_token(&first) else {
            return Ok(Err(protocol("malformed OAUTHBEARER message")));
        };
        return Ok(match bearer.verify(kv, token) {
            Ok(id) => Ok(Proved::Bearer(id)),
            Err(why) => Err(Error {
                code: "28000",
                message: format!("the bearer token was not accepted: {why}"),
                hint: None,
                more: None,
            }),
        });
    }
    let server_first = match server.first(&first) {
        Ok(m) => m,
        // A client that could bind, told it cannot: someone in between.
        Err(nucleus_crypto::ScramError::Rejected) => return Ok(Ok(Proved::Nothing)),
        Err(nucleus_crypto::ScramError::Malformed) => {
            return Ok(Err(protocol("malformed SCRAM message")));
        }
    };
    send(out, &server_first)?;
    let last = match receive(input)? {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    match server.finish(&last) {
        Ok(server_final) => {
            send(out, &server_final)?;
            Ok(Ok(Proved::Password))
        }
        Err(nucleus_crypto::ScramError::Rejected) => Ok(Ok(Proved::Nothing)),
        Err(nucleus_crypto::ScramError::Malformed) => Ok(Err(protocol("malformed SCRAM message"))),
    }
}

/// A parameter: a value in the protocol's encoding (tags 0–10 as the row
/// encoding's version 1, 11 a registered type's name and binary form,
/// 12–19 version 3's).
pub(crate) fn parameter(r: &mut Reader) -> Result<Value, Error> {
    let v = read_value(r).map_err(|_| protocol("malformed parameter"))?;
    from_wire(v)
}

/// The value a parameter carried.
fn from_wire(v: WireValue) -> Result<Value, Error> {
    let bad = |_| protocol("malformed parameter");
    Ok(match v {
        WireValue::Null => Value::Null,
        WireValue::Bool(b) => Value::Bool(b),
        WireValue::SmallInt(i) => Value::Int(i64::from(i)),
        WireValue::Integer(i) => Value::Int(i64::from(i)),
        WireValue::BigInt(i) => Value::Int(i),
        WireValue::Real(f) => Value::Real(f),
        WireValue::Double(f) => Value::Float(f),
        WireValue::Text(s) => Value::Text(s),
        WireValue::Numeric { mantissa, scale } => {
            Value::Numeric(nucleus_sql::ext::Decimal::new(mantissa, u32::from(scale)).map_err(bad)?)
        }
        WireValue::Date(d) => Value::Date(d),
        WireValue::Timestamp(t) => Value::Timestamp(t),
        WireValue::TimestampTz(t) => Value::TimestampTz(t),
        WireValue::Interval {
            months,
            days,
            micros,
        } => Value::Interval(nucleus_sql::ext::Interval {
            months,
            days,
            micros,
        }),
        WireValue::Array(items) => {
            Value::Array(items.into_iter().map(from_wire).collect::<Result<_, _>>()?)
        }
        WireValue::Bytea(b) => Value::Bytea(b.into()),
        WireValue::Time(t) => {
            if !(0..=86_400_000_000).contains(&t) {
                return Err(protocol("malformed parameter: a time of day out of range"));
            }
            Value::Time(t)
        }
        WireValue::Net {
            cidr,
            family,
            bits,
            addr,
        } => {
            let mut b = vec![family, bits];
            b.extend_from_slice(&addr[..nucleus_wire::net_len(family)]);
            let n = nucleus_sql::ext::Net::from_bytes(&b)
                .ok_or_else(|| protocol("malformed parameter"))?;
            if !cidr {
                Value::Inet(n)
            } else if n.network() != n {
                return Err(Error::invalid_text(
                    "invalid cidr value: it has bits set to the right of its mask",
                ));
            } else {
                Value::Cidr(n)
            }
        }
        WireValue::Ext { type_name, bytes } => {
            let t = TypeRef::named(&type_name).ok_or_else(|| Error {
                code: "42704",
                message: format!("type \"{type_name}\" does not exist"),
                hint: None,
                more: None,
            })?;
            // Checked as any input is, through the type's text form, and
            // kept as that reads back: the canonical bytes (a sparsevec's
            // positions in order, its zeros dropped).
            let checked = match t.imp().wire_input(&bytes) {
                Some(v) => v,
                None => {
                    let v = Value::ext(t, bytes);
                    t.imp().input(&t.imp().output(&v))
                }
            };
            checked.map_err(|e| Error {
                code: e.code,
                message: format!("malformed parameter: {}", e.message),
                hint: None,
                more: None,
            })?
        }
    })
}

/// How a result's rows go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    /// A `D` per row, typed values.
    Typed,
    /// A `D` per row, every value as text.
    Text,
    /// Batches `B`, a buffer per column (version 7).
    Columnar,
}

/// A `Q` message.
struct Query<'a> {
    sql: &'a str,
    format: Format,
    /// Rows per batch (0: the whole result at once).
    fetch: u32,
    params: &'a [Value],
    /// Driven by the bytes given ([`Exchange`]): nothing more comes while
    /// it runs.
    stepped: bool,
}

/// How a `Q` went.
enum Ran {
    /// Every statement ran.
    Done,
    /// A statement failed: the error to send.
    Failed(Error),
    /// The client left while a result waited (`X`), or broke the protocol
    /// (the error to send): the connection ends.
    Close(Option<Error>),
}

/// A statement's rows onto the wire as the executor produces them.  With a
/// fetch size, after each batch an `S` and a wait for the client: `F`
/// (the next batch; its size, 0 for the rest) or `c` (no more — the
/// statement ends there).  While the client handles a batch, the next is
/// produced: the rows after an `S` wait here, up to a batch of the size
/// last asked for, and go out when the client asks for them (or are
/// dropped when it wants no more).
struct Wire<'a, R: Read, W: Write> {
    input: &'a mut BufReader<R>,
    out: &'a mut W,
    format: Format,
    version: u16,
    types: Vec<DataType>,
    fetch: u32,
    /// Rows left in the batch the client asked for (`None`: no limit).
    left: Option<u32>,
    /// Columnar: the batch being filled.
    pending: Option<crate::columnar::Builder>,
    /// Rows a batch holds: columnar, one `B`'s; with a fetch size, the
    /// size last asked for (what is read ahead).
    batch: usize,
    /// An `S` sent, the client's answer not read yet.
    waiting: bool,
    /// Rows (`D` messages) produced while `waiting`; columnar ones wait in
    /// `pending`.
    ahead: VecDeque<Vec<u8>>,
    /// Rows sent.
    sent: u64,
    /// The client wanted no more (`c`).
    stopped: bool,
    /// `COPY … FROM STDIN`: the columns, while the client's data comes.
    copying: Option<Vec<DataType>>,
    /// The connection failed: the statement stopped on it.
    broken: Option<io::Error>,
    /// How the connection ends instead of going on.
    close: Option<Option<Error>>,
    /// Driven by the bytes given ([`Exchange`]): a batch of a fetch is
    /// followed by the next without an `S` (no answer can come), a `COPY`
    /// without its data fails, and the reply is bounded
    /// ([`STEPPED_REPLY`]).
    stepped: bool,
    /// The bytes sent (stepped: what the reply holds).
    replied: usize,
}

/// The most a stepped session's reply to one statement holds: it is in
/// memory whole, in a 32-bit address space.
const STEPPED_REPLY: usize = 256 << 20;

impl<R: Read, W: Write> Wire<'_, R, W> {
    fn send(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.replied += bytes.len();
        if self.stepped && self.replied > STEPPED_REPLY {
            return Err(Error {
                code: "54000",
                message: format!(
                    "the result is past {} MB, more than a session without threads \
                     sends at once",
                    STEPPED_REPLY >> 20
                ),
                hint: Some("fetch it in parts (LIMIT and a key to go on from)".into()),
                more: None,
            });
        }
        self.out.write_all(bytes).map_err(|e| self.broke(e))
    }

    fn broke(&mut self, e: io::Error) -> Error {
        self.broken = Some(e);
        Error {
            code: "08006",
            message: "the connection failed while the result was sent".into(),
            hint: None,
            more: None,
        }
    }

    /// Columnar: sends the rows gathered as a batch.
    fn send_batch(&mut self) -> Result<(), Error> {
        let Some(b) = self.pending.as_mut().filter(|b| !b.is_empty()) else {
            return Ok(());
        };
        self.sent += b.len() as u64;
        let b = b.finish();
        self.send(&b)
    }

    /// Columnar: room for a row — a full batch sent first, and with a
    /// fetch size an `S` after it; `Break` when the client wants no more.
    fn room(&mut self) -> Result<ControlFlow<()>, Error> {
        loop {
            let len = self.pending.as_ref().map_or(0, |b| b.len());
            if self.waiting && (len >= self.batch || self.answered()) {
                if self.resolve()?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                continue;
            }
            if !self.waiting && len >= self.batch {
                self.send_batch()?;
                if self.left.is_some() {
                    self.pause()?;
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
    }

    /// Sends `S` after a batch: what is produced until the client answers
    /// waits.
    fn pause(&mut self) -> Result<(), Error> {
        if self.stepped {
            // No answer can come: the next batch, as if asked for.
            self.left = (self.fetch > 0).then_some(self.fetch);
            return Ok(());
        }
        self.send(&Msg::new(b'S').finish())?;
        self.out.flush().map_err(|e| self.broke(e))?;
        self.waiting = true;
        Ok(())
    }

    /// Whether the client's answer to `S` has come (without waiting for
    /// it).
    fn answered(&self) -> bool {
        self.waiting && message_waiting(self.input.buffer())
    }

    /// The client's answer to `S`: on `F` the rows read ahead go out, as
    /// many as it asked for (another `S` after them when more are left); on
    /// `c` they are dropped and `Break`.
    fn resolve(&mut self) -> Result<ControlFlow<()>, Error> {
        self.waiting = false;
        let input = &mut *self.input;
        let next = match nucleus_sql::budget::paused(|| read_message(input)) {
            Ok((b'F', body)) => {
                let n = Body::new(&body).u32()?;
                (n > 0).then_some(n)
            }
            Ok((b'c', _)) => {
                self.stopped = true;
                self.ahead.clear();
                if let Some(b) = &mut self.pending {
                    b.clear();
                }
                return Ok(ControlFlow::Break(()));
            }
            Ok((b'X', _)) => {
                self.close = Some(None);
                return Err(protocol("the client left"));
            }
            Ok((other, _)) => {
                let e = protocol(format!(
                    "unexpected message {:?} while a result waits for F or c",
                    other as char
                ));
                self.close = Some(Some(e.clone()));
                return Err(e);
            }
            Err(e) => return Err(self.broke(e)),
        };
        self.left = next;
        self.batch = next.map_or(crate::columnar::DEFAULT_BATCH, |n| n as usize);
        if let Some(b) = &mut self.pending {
            // More read ahead than asked for: a batch of the size asked
            // for, the rest kept (rare: drivers ask for the same size).
            if b.len() > self.batch {
                let rows = crate::columnar::rows(&b.finish()[5..], &self.types)?;
                for r in &rows[..self.batch] {
                    b.push_row(r)?;
                }
                self.send_batch()?;
                let b = self.pending.as_mut().expect("columnar");
                for r in &rows[self.batch..] {
                    b.push_row(r)?;
                }
                self.pause()?;
            }
            return Ok(ControlFlow::Continue(()));
        }
        while !self.ahead.is_empty() {
            if self.left == Some(0) {
                self.pause()?;
                break;
            }
            let m = self.ahead.pop_front().expect("a row");
            self.sent_row();
            self.send(&m)?;
        }
        Ok(ControlFlow::Continue(()))
    }

    fn sent_row(&mut self) {
        if let Some(n) = &mut self.left {
            *n -= 1;
        }
        self.sent += 1;
    }

    /// The statement's end (or the error that ended it): the rows read
    /// ahead go out as the client asks for them, then the last batch.
    fn finish(&mut self) -> Result<(), Error> {
        while self.waiting {
            if self.resolve()?.is_break() {
                return Ok(());
            }
        }
        self.send_batch()
    }

    /// After a `COPY` that ended early (an error): the client's remaining
    /// data, read and dropped up to its end.
    fn skip_copy(&mut self) -> io::Result<()> {
        while self.copying.is_some() {
            match read_message(self.input) {
                Ok((b'e' | b'f', _)) => self.copying = None,
                Ok((b'X', _)) => {
                    self.copying = None;
                    self.close = Some(None);
                }
                Ok(_) => {}
                // Stepped: the data sent with the COPY ran out.
                Err(e) if self.stepped && e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.copying = None;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl<R: Read, W: Write> Sink for Wire<'_, R, W> {
    fn copy_in(&mut self, columns: &[OutColumn]) -> Result<(), Error> {
        if self.version < 7 {
            return Err(Error::feature(
                "COPY FROM STDIN needs protocol version 7 (a newer driver)",
            ));
        }
        let mut m = Msg::new(b'I').u16(columns.len() as u16);
        for c in columns {
            m = m.str(&c.name).ty(Some(c.ty), self.version);
        }
        self.copying = Some(columns.iter().map(|c| c.ty).collect());
        self.send(&m.finish())?;
        self.out.flush().map_err(|e| self.broke(e))
    }

    fn copy_data(&mut self) -> Result<Option<nucleus_sql::copy::Chunk>, Error> {
        use nucleus_sql::copy::Chunk;
        nucleus_sql::budget::check_deadline()?;
        let input = &mut *self.input;
        match nucleus_sql::budget::paused(|| read_message(input)) {
            Ok((b'd', body)) => Ok(Some(Chunk::Bytes(body))),
            Ok((b'B', body)) => {
                let types = self.copying.clone().unwrap_or_default();
                crate::columnar::rows(&body, &types).map(|r| Some(Chunk::Rows(r)))
            }
            Ok((b'e', _)) => {
                self.copying = None;
                Ok(None)
            }
            Ok((b'f', body)) => {
                self.copying = None;
                let why = Body::new(&body).str().unwrap_or_default();
                Err(Error::query_canceled(format!(
                    "COPY from stdin failed: {why}"
                )))
            }
            Ok((b'X', _)) => {
                self.copying = None;
                self.close = Some(None);
                Err(protocol("the client left"))
            }
            Ok((other, _)) => {
                self.copying = None;
                let e = protocol(format!(
                    "unexpected message {:?} during COPY data",
                    other as char
                ));
                self.close = Some(Some(e.clone()));
                Err(e)
            }
            Err(e) if self.stepped && e.kind() == io::ErrorKind::UnexpectedEof => {
                self.copying = None;
                Err(Error::query_canceled(
                    "COPY from stdin failed: no data came with it (a session \
                     without threads takes a COPY's data sent with the COPY)",
                ))
            }
            Err(e) => Err(self.broke(e)),
        }
    }

    fn columns(&mut self, columns: &[OutColumn]) -> Result<(), Error> {
        let mut m = Msg::new(b'C').u16(columns.len() as u16);
        for c in columns {
            m = m.str(&c.name).ty(Some(c.ty), self.version);
        }
        self.types = columns.iter().map(|c| c.ty).collect();
        if self.format == Format::Columnar {
            self.pending = Some(crate::columnar::Builder::new(&self.types, self.version));
        }
        self.left = (self.fetch > 0).then_some(self.fetch);
        self.batch = match self.fetch {
            0 => crate::columnar::DEFAULT_BATCH,
            n => n as usize,
        };
        self.send(&m.finish())
    }

    fn row(&mut self, row: Row) -> Result<ControlFlow<()>, Error> {
        if let Some(flow) = self.columnar(|b| b.push_row(&row).map(|()| 1))? {
            return Ok(match flow {
                ControlFlow::Continue(_) => ControlFlow::Continue(()),
                ControlFlow::Break(()) => ControlFlow::Break(()),
            });
        }
        while self.waiting && (self.ahead.len() >= self.batch || self.answered()) {
            if self.resolve()?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !self.waiting && self.left == Some(0) {
            self.pause()?;
        }
        let mut m = Msg::new(b'D');
        for (v, t) in row.iter().zip(&self.types) {
            m = if self.format == Format::Text && !v.is_null() {
                m.value(&Value::Text(v.render()), None, self.version)
            } else {
                m.value(v, Some(*t), self.version)
            };
        }
        let m = m.finish();
        if self.waiting {
            self.ahead.push_back(m);
        } else {
            self.sent_row();
            self.send(&m)?;
        }
        Ok(ControlFlow::Continue(()))
    }

    fn takes_batches(&self) -> bool {
        self.format == Format::Columnar
    }

    fn batch(&mut self, b: &nucleus_sql::vector::Batch) -> Result<ControlFlow<usize>, Error> {
        if self.format != Format::Columnar {
            for (k, i) in b.sel.iter().enumerate() {
                if self.row(b.row(i))?.is_break() {
                    return Ok(ControlFlow::Break(k));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        // As much as each batch on the wire has room for.
        let mut k = 0;
        while k < b.sel.len() {
            let batch = self.batch;
            let flow = self.columnar(|p| {
                let n = (batch.saturating_sub(p.len())).clamp(1, b.sel.len() - k);
                p.push_batch(b, k, k + n).map(|()| n)
            })?;
            match flow {
                Some(ControlFlow::Continue(n)) => k += n,
                _ => return Ok(ControlFlow::Break(k)),
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

impl<R: Read, W: Write> Wire<'_, R, W> {
    /// Columnar: `push` into the batch being built once it has room (its
    /// rows taken, or `Break` when the client wants no more); `None` for
    /// another format.
    fn columnar(
        &mut self,
        push: impl FnOnce(&mut crate::columnar::Builder) -> Result<usize, Error>,
    ) -> Result<Option<ControlFlow<(), usize>>, Error> {
        if self.format != Format::Columnar {
            return Ok(None);
        }
        if self.room()?.is_break() {
            return Ok(Some(ControlFlow::Break(())));
        }
        let b = self.pending.as_mut().expect("columns before rows");
        Ok(Some(ControlFlow::Continue(push(b)?)))
    }
}

/// Runs a Query's statements, writing their results as they are produced;
/// the first error is returned (not yet written).
fn run<R: Read, W: Write>(
    session: &mut Session,
    query: &Query,
    version: u16,
    input: &mut BufReader<R>,
    out: &mut W,
) -> io::Result<Ran> {
    let parsed = match session.parse(query.sql) {
        Ok(p) => p,
        Err(e) => return Ok(Ran::Failed(e)),
    };
    if !query.params.is_empty() && parsed.len() > 1 {
        return Ok(Ran::Failed(Error::syntax(
            "a query with parameters must hold one statement",
        )));
    }
    if query.fetch > 0 && parsed.len() > 1 {
        return Ok(Ran::Failed(Error::syntax(
            "a query fetched in batches must hold one statement",
        )));
    }
    // Parameters take the types their places need (text is parsed).
    let mut converted = query.params.to_vec();
    if let [(stmt, text)] = &parsed[..]
        && !query.params.is_empty()
    {
        let types = match session.describe(stmt, Some(text)) {
            Ok((types, _)) => types,
            Err(e) => return Ok(Ran::Failed(e)),
        };
        for (v, t) in converted.iter_mut().zip(types) {
            // (An enum's label and a composite value are converted by the
            // statement, through the catalog.)
            if let Some(t) = t
                && !v.is_null()
                && !t.in_catalog()
                && v.data_type() != Some(t)
            {
                // A timestamp made a timestamptz: in the session's zone.
                let zone = session.time_zone();
                match nucleus_sql::tz::with_zone(zone, || v.clone().cast(t)) {
                    Ok(c) => *v = c,
                    Err(e) => return Ok(Ran::Failed(e)),
                }
            }
        }
    }
    let params = converted.as_slice();
    for (stmt, stmt_text) in parsed.iter() {
        session.note_text(stmt_text);
        let mut wire = Wire {
            input: &mut *input,
            out: &mut *out,
            format: query.format,
            version,
            types: Vec::new(),
            fetch: query.fetch,
            left: None,
            pending: None,
            batch: crate::columnar::DEFAULT_BATCH,
            waiting: false,
            ahead: VecDeque::new(),
            sent: 0,
            stopped: false,
            copying: None,
            broken: None,
            close: None,
            stepped: query.stepped,
            replied: 0,
        };
        let mut r = session.run_into(stmt, params, &mut wire);
        if wire.broken.is_none() {
            wire.skip_copy()?;
        }
        // The rows read ahead and the last batch, before the end (or the
        // error that ended it).
        if wire.broken.is_none()
            && wire.close.is_none()
            && let Err(e) = wire.finish()
            && r.is_ok()
        {
            r = Err(e);
        }
        if let Some(e) = wire.broken {
            return Err(e);
        }
        if let Some(close) = wire.close {
            return Ok(Ran::Close(close));
        }
        let (stopped, sent) = (wire.stopped, wire.sent);
        for n in session.take_notices() {
            if version >= 18 {
                let m = Msg::new(nucleus_wire::kind::NOTICE).str(n.level.name());
                out.write_all(&said(m, &n.says, version).finish())?;
            }
        }
        let tag = match r {
            Ok(tag) => tag,
            Err(e) => return Ok(Ran::Failed(e)),
        };
        let (command, mut count) = split_tag(&tag);
        if stopped {
            // Rows read ahead and dropped are not the client's.
            count = sent;
        }
        out.write_all(&Msg::new(b'K').str(&command).u64(count).finish())?;
    }
    Ok(Ran::Done)
}

#[cfg(test)]
mod tests {
    use super::{from_wire, split_tag};
    use nucleus_sql::ext::TypeRef;
    use nucleus_wire::WireValue;

    /// A vector's or a sparse vector's parameter, read from its bytes, is
    /// what the text form read: the same value, or an error of the same
    /// code — `-0`, subnormals, the largest, `NaN`, infinities, none;
    /// positions out of order, repeated, past the dimensions, zeros.
    #[test]
    fn vector_parameters_read_as_their_text() {
        let f = |cs: &[f32]| cs.iter().flat_map(|c| c.to_le_bytes()).collect::<Vec<u8>>();
        let s = |dims: u32, at: &[u32], vs: &[f32]| {
            let mut b = dims.to_le_bytes().to_vec();
            b.extend((at.len() as u32).to_le_bytes());
            at.iter().for_each(|a| b.extend(a.to_le_bytes()));
            vs.iter().for_each(|v| b.extend(v.to_le_bytes()));
            b
        };
        let _types = nucleus_sql::ext::Registry::builtin();
        let cases = [
            ("vector", f(&[1.0, 2.5, -3.0])),
            (
                "vector",
                f(&[-0.0, 0.0, 1e-45, -1.2e-38, 3.4028235e38, 0.1]),
            ),
            ("vector", f(&[1.0, f32::NAN])),
            ("vector", f(&[f32::INFINITY])),
            ("vector", f(&[f32::NEG_INFINITY, 1.0])),
            ("vector", f(&[])),
            ("vector", f(&vec![0.25; 16001])),
            ("sparsevec", s(10, &[3, 1], &[0.5, 2.0])),
            ("sparsevec", s(10, &[1, 1], &[0.5, 2.0])),
            ("sparsevec", s(10, &[10], &[0.5])),
            ("sparsevec", s(10, &[2, 4], &[0.0, -0.0])),
            ("sparsevec", s(10, &[2], &[f32::NAN])),
            ("sparsevec", s(10, &[2], &[f32::INFINITY])),
            ("sparsevec", s(0, &[], &[])),
            ("sparsevec", s(1_000_001, &[], &[])),
            ("sparsevec", s(5, &[], &[])),
        ];
        for (name, bytes) in cases {
            let t = TypeRef::named(name).unwrap();
            let text = t
                .imp()
                .input(&t.imp().output(&nucleus_sql::Value::ext(t, bytes.clone())));
            let wire = from_wire(WireValue::Ext {
                type_name: name.into(),
                bytes: bytes.clone(),
            });
            match (text, wire) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{name} {bytes:?}"),
                (Err(a), Err(b)) => assert_eq!(a.code, b.code, "{name} {bytes:?}"),
                (a, b) => panic!("{name} {bytes:?}: text {a:?}, bytes {b:?}"),
            }
        }
        // Bytes no value has: refused.
        for (name, bytes) in [
            ("vector", vec![0; 5]),
            ("sparsevec", vec![1, 0, 0, 0, 1, 0, 0, 0]),
        ] {
            let wire = from_wire(WireValue::Ext {
                type_name: name.into(),
                bytes,
            });
            assert!(wire.is_err(), "{name}");
        }
    }

    #[test]
    fn tags() {
        assert_eq!(split_tag("INSERT 0 3"), ("INSERT".into(), 3));
        assert_eq!(split_tag("UPDATE 2"), ("UPDATE".into(), 2));
        assert_eq!(split_tag("SELECT 0"), ("SELECT".into(), 0));
        assert_eq!(split_tag("CREATE TABLE"), ("CREATE TABLE".into(), 0));
    }
}
