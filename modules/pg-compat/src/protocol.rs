// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The front end: PostgreSQL's protocol (version 3), one connection at a
//! time (`nucleus server --pg-compat`).

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use nucleus_kv::Kv;
use nucleus_server::{Config, FrontEnd};
use nucleus_sql::ext::{
    DataType, Decimal, Error, Interval, OutColumn, Output, Registry, Requests, Row, Running,
    Session, Sink, Statement, TxnStatus, TypeRef, Value, ranges,
};

use crate::PgCompat;

/// The connection's read and write buffers: 64 KiB, so a large result
/// goes out in few writes (and, over TLS, in full-size records) rather
/// than one per 8 KiB.
const WIRE_BUFFER: usize = 64 << 10;

/// The front end's sessions' registry: `base` (the server's) and
/// [`PgCompat`], which PostgreSQL clients need (`pg_catalog`, the `pg_*`
/// functions).  Made once per base registry.
pub fn registry(base: &Arc<Registry>) -> Arc<Registry> {
    type Cache = std::sync::Mutex<Vec<(Arc<Registry>, Arc<Registry>)>>;
    static R: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    let mut cache = R
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, r)) = cache.iter().find(|(b, _)| Arc::ptr_eq(b, base)) {
        return r.clone();
    }
    let mut r = (**base).clone();
    if !r.modules().iter().any(|m| m == "pg-compat") {
        r.add(&PgCompat).expect("pg-compat registers");
    }
    let r = Arc::new(r);
    cache.push((base.clone(), r.clone()));
    r
}

/// PostgreSQL's protocol as a front end (`pg`, default
/// `127.0.0.1:5432`); its sessions have [`PgCompat`].
pub struct Pg;

impl FrontEnd for Pg {
    fn name(&self) -> &str {
        "pg"
    }
    fn default_addr(&self) -> String {
        "127.0.0.1:5432".into()
    }
    fn handle(
        &self,
        stream: TcpStream,
        kv: Arc<dyn Kv>,
        config: &Config,
        id: u32,
    ) -> io::Result<()> {
        handle(stream, kv, config, id)
    }
}

const PROTOCOL_V3: i32 = 196_608;
const SSL_REQUEST: i32 = 80_877_103;
const GSSENC_REQUEST: i32 = 80_877_104;
const CANCEL_REQUEST: i32 = 80_877_102;

// Type OIDs.
const BOOL: i32 = 16;
const INT8: i32 = 20;
const INT2: i32 = 21;
const INT4: i32 = 23;
const TEXT: i32 = 25;
const FLOAT4: i32 = 700;
const FLOAT8: i32 = 701;
const VARCHAR: i32 = 1043;
const UNKNOWN: i32 = 705;
const BPCHAR: i32 = 1042;
const NAME: i32 = 19;
const NUMERIC: i32 = 1700;
const DATE: i32 = 1082;
const TIMESTAMP: i32 = 1114;
const TIMESTAMPTZ: i32 = 1184;
const INTERVAL: i32 = 1186;

fn oid(t: DataType) -> i32 {
    crate::type_oid(t) as i32
}

fn type_of_oid(o: i32) -> Option<DataType> {
    Some(match o {
        2950 => DataType::Ext(TypeRef::named("uuid")?),
        o if i64::from(o) == crate::catalog::JSONB || i64::from(o) == crate::catalog::JSON => {
            DataType::Ext(TypeRef::named("json")?)
        }
        o if crate::catalog::range_name(o.into()).is_some() => {
            DataType::Ext(TypeRef::named(crate::catalog::range_name(o.into())?)?)
        }
        o if i64::from(o) == crate::catalog::JSONPATH => DataType::Ext(TypeRef::named("jsonpath")?),
        o if i64::from(o) == crate::catalog::VECTOR => DataType::Ext(TypeRef::named("vector")?),
        o if i64::from(o) == crate::catalog::SPARSEVEC => {
            DataType::Ext(TypeRef::named("sparsevec")?)
        }
        o if i64::from(o) == crate::catalog::TSVECTOR => {
            DataType::Ext(crate::tsearch::tsvector_type())
        }
        o if i64::from(o) == crate::catalog::TSQUERY => {
            DataType::Ext(crate::tsearch::tsquery_type())
        }
        BOOL => DataType::Bool,
        INT2 => DataType::SmallInt,
        INT4 => DataType::Integer,
        INT8 => DataType::BigInt,
        FLOAT4 => DataType::Real,
        FLOAT8 => DataType::Float,
        TEXT | VARCHAR | UNKNOWN | NAME => DataType::Text,
        BPCHAR => DataType::Char,
        NUMERIC => DataType::Numeric,
        17 => DataType::Bytea,
        1001 => DataType::Array(&DataType::Bytea),
        DATE => DataType::Date,
        TIMESTAMP => DataType::Timestamp,
        TIMESTAMPTZ => DataType::TimestampTz,
        INTERVAL => DataType::Interval,
        1000 => DataType::Array(&DataType::Bool),
        1005 => DataType::Array(&DataType::SmallInt),
        1007 => DataType::Array(&DataType::Integer),
        1016 | 1028 => DataType::Array(&DataType::BigInt),
        1021 => DataType::Array(&DataType::Real),
        1022 => DataType::Array(&DataType::Float),
        1009 | 1015 | 1003 => DataType::Array(&DataType::Text),
        1014 => DataType::Array(&DataType::Char),
        1231 => DataType::Array(&DataType::Numeric),
        1182 => DataType::Array(&DataType::Date),
        1083 => DataType::Time,
        1183 => DataType::Array(&DataType::Time),
        1115 => DataType::Array(&DataType::Timestamp),
        1185 => DataType::Array(&DataType::TimestampTz),
        1187 => DataType::Array(&DataType::Interval),
        869 => DataType::Inet,
        650 => DataType::Cidr,
        1041 => DataType::Array(&DataType::Inet),
        651 => DataType::Array(&DataType::Cidr),
        // `json[]`, `uuid[]` and the other registered types'.
        o => type_of_oid(crate::catalog::element_oid(o)?)?.array_of()?,
    })
}

fn type_size(t: DataType) -> i16 {
    match t {
        DataType::Bool => 1,
        DataType::SmallInt => 2,
        DataType::Integer | DataType::Real | DataType::Date => 4,
        DataType::BigInt
        | DataType::Float
        | DataType::Time
        | DataType::Timestamp
        | DataType::TimestampTz => 8,
        DataType::Interval => 16,
        DataType::Ext(t) if t.name() == "uuid" => 16,
        DataType::Text
        | DataType::Char
        | DataType::Bytea
        | DataType::Inet
        | DataType::Cidr
        | DataType::Numeric
        | DataType::Array(_)
        | DataType::Ext(_)
        | DataType::Enum(_)
        | DataType::Composite(_)
        | DataType::Record => -1,
    }
}

/// PostgreSQL's binary `numeric`: digit count, weight, sign and display
/// scale, then base-10000 digits.
fn numeric_binary(d: &Decimal) -> Vec<u8> {
    let s = d.scale() as usize;
    let digits = d.mantissa().unsigned_abs().to_string();
    let padded = format!("{digits:0>width$}", width = s + 1);
    let (int, frac) = padded.split_at(padded.len() - s);
    let int = int.trim_start_matches('0');
    // Integer groups from the right, fraction groups from the left.
    let lead = (4 - int.len() % 4) % 4;
    let int = format!("{}{int}", "0".repeat(lead));
    let frac = format!("{frac}{}", "0".repeat((4 - frac.len() % 4) % 4));
    let mut groups: Vec<i16> = int
        .as_bytes()
        .chunks(4)
        .chain(frac.as_bytes().chunks(4))
        .map(|c| std::str::from_utf8(c).unwrap().parse().unwrap())
        .collect();
    let mut weight = (int.len() / 4) as i16 - 1;
    while groups.first() == Some(&0) {
        groups.remove(0);
        weight -= 1;
    }
    while groups.last() == Some(&0) {
        groups.pop();
    }
    if groups.is_empty() {
        weight = 0;
    }
    let mut out = Vec::with_capacity(8 + 2 * groups.len());
    out.extend_from_slice(&(groups.len() as i16).to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&(if d.signum() < 0 { 0x4000u16 } else { 0 }).to_be_bytes());
    out.extend_from_slice(&(s as i16).to_be_bytes());
    for g in groups {
        out.extend_from_slice(&g.to_be_bytes());
    }
    out
}

fn numeric_from_binary(b: &[u8]) -> Option<Decimal> {
    let i16_at = |i: usize| Some(i16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?));
    let (n, weight, sign, dscale) = (i16_at(0)?, i16_at(2)?, i16_at(4)? as u16, i16_at(6)?);
    if sign == 0xC000 {
        return None; // NaN
    }
    let mut text = String::new();
    for i in 0..n as usize {
        text.push_str(&format!("{:04}", i16_at(8 + 2 * i)?));
    }
    // The digits are worth 10000^(weight - i): place the point.
    let point = 4 * (i64::from(weight) + 1);
    let value = format!("{}0.{text}e{point}", if sign == 0x4000 { "-" } else { "" });
    Decimal::parse(&value).ok()?.round(i32::from(dscale)).ok()
}

/// SCRAM-SHA-256 over PostgreSQL's SASL messages: AuthenticationSASL
/// (`R` 10), SASLInitialResponse (`p`), SASLContinue (`R` 11), SASLResponse
/// (`p`), SASLFinal (`R` 12).  Whether the client proved its password; a
/// malformed exchange is a refusal.  Over TLS with a channel binding
/// (`TlsInfo::channel_binding`), SCRAM-SHA-256-PLUS is offered first, and
/// libpq takes it: the proof is then bound to this TLS session, so a man in
/// the middle cannot relay it.
fn sasl(
    input: &mut impl Read,
    out: &mut impl Write,
    mut server: nucleus_server::ScramServer,
    binding: Option<&[u8]>,
) -> io::Result<bool> {
    let mut offer = Msg::new(b'R').i32(10);
    if let Some(b) = binding {
        server = server.with_channel_binding(b.to_vec());
        offer = offer.str("SCRAM-SHA-256-PLUS");
    }
    out.write_all(&offer.str("SCRAM-SHA-256").u8(0).finish())?;
    out.flush()?;
    let (tag, body) = read_message(input)?;
    let mut b = Body { b: &body };
    if tag != b'p' {
        return Ok(false);
    }
    let plus = match b.cstr()?.as_str() {
        "SCRAM-SHA-256" => false,
        "SCRAM-SHA-256-PLUS" if binding.is_some() => true,
        _ => return Ok(false),
    };
    let n = usize::try_from(b.i32()?).map_err(|_| bad("no SASL initial response"))?;
    let Ok(first) = std::str::from_utf8(b.take(n)?) else {
        return Ok(false);
    };
    let Ok(server_first) = server.first(first) else {
        return Ok(false);
    };
    // The mechanism and the GS2 header agree: -PLUS binds, the other not.
    if server.channel_bound() != plus {
        return Ok(false);
    }
    out.write_all(
        &Msg::new(b'R')
            .i32(11)
            .bytes(server_first.as_bytes())
            .finish(),
    )?;
    out.flush()?;
    let (tag, body) = read_message(input)?;
    let Ok(last) = std::str::from_utf8(&body) else {
        return Ok(false);
    };
    if tag != b'p' {
        return Ok(false);
    }
    match server.finish(last) {
        Ok(server_final) => {
            out.write_all(
                &Msg::new(b'R')
                    .i32(12)
                    .bytes(server_final.as_bytes())
                    .finish(),
            )?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// An outgoing message being built.
struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    fn new(tag: u8) -> Self {
        Self {
            buf: vec![tag, 0, 0, 0, 0],
        }
    }
    fn i16(mut self, v: i16) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn i32(mut self, v: i32) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn str(mut self, s: &str) -> Self {
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        self
    }
    fn bytes(mut self, b: &[u8]) -> Self {
        self.buf.extend_from_slice(b);
        self
    }
    fn u8(mut self, b: u8) -> Self {
        self.buf.push(b);
        self
    }
    fn finish(mut self) -> Vec<u8> {
        let len = (self.buf.len() - 1) as i32;
        self.buf[1..5].copy_from_slice(&len.to_be_bytes());
        self.buf
    }
}

/// An incoming message body being read.
struct Body<'a> {
    b: &'a [u8],
}

fn bad(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("protocol violation: {what}"),
    )
}

impl<'a> Body<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(bad("message too short"));
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn i16(&mut self) -> io::Result<i16> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    /// A count (an `Int16` that may not be negative).
    fn count(&mut self) -> io::Result<usize> {
        usize::try_from(self.i16()?).map_err(|_| bad("a negative count"))
    }
    fn i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn cstr(&mut self) -> io::Result<String> {
        let end = self
            .b
            .iter()
            .position(|&c| c == 0)
            .ok_or_else(|| bad("unterminated string"))?;
        let s = String::from_utf8(self.b[..end].to_vec()).map_err(|_| bad("string not UTF-8"))?;
        self.b = &self.b[end + 1..];
        Ok(s)
    }
}

struct Prepared {
    stmt: Option<Statement>,
    /// Its text, for the audit log.
    text: String,
    params: Vec<Option<DataType>>,
    columns: Option<Vec<OutColumn>>,
}

struct Portal {
    stmt: Option<Statement>,
    text: String,
    params: Vec<Value>,
    result_formats: Vec<i16>,
    columns: Option<Vec<OutColumn>>,
    /// Rows produced but not yet sent (after a suspended Execute), and the
    /// command tag to send once they are.
    pending: Option<(std::collections::VecDeque<Vec<Value>>, String)>,
}

struct Conn {
    out: BufWriter<nucleus_server::transport::WriteHalf>,
    /// The connection number and whether to log (see `Config::log_queries`).
    log: Option<u32>,
    session: Session,
    prepared: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
}

/// What a connection arrives over: TCP, which TLS can be started on, or
/// any other byte stream (in the process, or a fuzzer's), which it cannot.
enum Transport {
    Tcp(TcpStream),
    Other(Box<dyn nucleus_server::Stream>),
}

impl Transport {
    fn stream(&mut self) -> &mut dyn nucleus_server::Stream {
        match self {
            Transport::Tcp(t) => t,
            Transport::Other(s) => s.as_mut(),
        }
    }

    /// The stream the session is on — `secured`, or this one — and the
    /// socket under it, to see its client gone.
    fn after_startup(
        self,
        secured: Option<Box<dyn nucleus_server::Stream>>,
    ) -> (
        Box<dyn nucleus_server::Stream>,
        Option<Arc<dyn nucleus_server::Peer>>,
    ) {
        match self {
            Transport::Tcp(t) => {
                let socket = Arc::new(t);
                let stream = secured.unwrap_or_else(|| {
                    Box::new(nucleus_server::transport::SharedSocket(Arc::clone(&socket)))
                });
                (stream, Some(socket))
            }
            Transport::Other(s) => (secured.unwrap_or(s), None),
        }
    }
}

/// The sessions a `CancelRequest` can reach, by their number.
type Open = HashMap<u32, Vec<Target>>;

/// One of them.
#[derive(Clone)]
struct Target {
    /// What its client was told.
    key: u32,
    requests: Arc<Requests>,
    /// When the request that runs began ([`now`]).
    began: Arc<AtomicU64>,
}

/// Nanoseconds on this process's clock.
fn now() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);

/// A session [`cancel`] reaches, until dropped.
struct Reachable {
    id: u32,
    target: Target,
}

impl Reachable {
    fn new(id: u32, key: u32, requests: &Arc<Requests>) -> Self {
        let target = Target {
            key,
            requests: Arc::clone(requests),
            began: Arc::default(),
        };
        OPEN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_default()
            .entry(id)
            .or_default()
            .push(target.clone());
        Self { id, target }
    }

    /// Its client's next request begins, until the guard drops.
    fn begin(&self) -> Running {
        // (Before it can be found running: its time is never another's.)
        self.target.began.store(now(), Ordering::SeqCst);
        self.target.requests.begin()
    }
}

impl Drop for Reachable {
    fn drop(&mut self) {
        let mut all = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(all) = all.as_mut()
            && let Some(l) = all.get_mut(&self.id)
        {
            if let Some(at) = l
                .iter()
                .position(|t| Arc::ptr_eq(&t.requests, &self.target.requests))
            {
                l.swap_remove(at);
            }
            if l.is_empty() {
                all.remove(&self.id);
            }
        }
    }
}

/// Stops the statement session `id` runs, its key `key`: whether one ran.
/// PostgreSQL's request names no statement.  So that a late one does not
/// stop the next, only a statement that ran already as the request's
/// connection came (`came`) is stopped, by its number, and none is kept.
fn cancel(id: u32, key: u32, came: u64) -> bool {
    let target = OPEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|all| all.get(&id))
        .and_then(|l| l.iter().find(|t| t.key == key))
        .cloned();
    target.is_some_and(|t| {
        let Some(n) = t.requests.running() else {
            return false;
        };
        // (Read after `n`: that request's own, or a later one's, `n` ended.)
        t.began.load(Ordering::SeqCst) <= came && t.requests.cancel(n)
    })
}

/// Serves one client connection until it terminates.
pub fn handle(mut stream: TcpStream, kv: Arc<dyn Kv>, config: &Config, id: u32) -> io::Result<()> {
    // Logged in by then, or shut down (PostgreSQL's authentication_timeout).
    let login = nucleus_server::LoginDeadline::start(&stream, config.login_timeout);
    let peer = nucleus_server::transport::client_address(&mut stream, &config.trusted_proxies)?;
    serve(Transport::Tcp(stream), kv, config, id, peer, Some(login))
}

/// Serves one client over any byte stream until it terminates — a
/// connection made in the process, or a fuzzer's bytes: no TLS (an
/// `SSLRequest` is declined) and no client address.
pub fn handle_stream(
    stream: Box<dyn nucleus_server::Stream>,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
) -> io::Result<()> {
    serve(Transport::Other(stream), kv, config, id, None, None)
}

fn serve(
    mut transport: Transport,
    kv: Arc<dyn Kv>,
    config: &Config,
    id: u32,
    peer: Option<std::net::IpAddr>,
    login: Option<nucleus_server::LoginDeadline>,
) -> io::Result<()> {
    let came = now();
    // Startup, possibly after SSL (accepted when the server has TLS) and
    // GSSAPI (declined) requests.  Read unbuffered: nothing a client sends
    // before the TLS handshake may be taken as sent inside it.
    let mut secured: Option<Box<dyn nucleus_server::Stream>> = None;
    let mut tls_info = None;
    let mut decrypted = None;
    let params = loop {
        let plain = secured.is_none();
        let tcp = matches!(transport, Transport::Tcp(_));
        let s: &mut dyn nucleus_server::Stream = match &mut secured {
            Some(s) => s.as_mut(),
            None => transport.stream(),
        };
        let len = read_i32(s)?;
        if !(8..=10_000).contains(&len) {
            return Err(bad("bad startup length"));
        }
        let mut body = vec![0u8; len as usize - 4];
        s.read_exact(&mut body)?;
        let code = i32::from_be_bytes(body[0..4].try_into().unwrap());
        match code {
            SSL_REQUEST if plain && tcp && config.tls.is_some() => {
                let Transport::Tcp(tcp) = &mut transport else {
                    unreachable!("checked")
                };
                tcp.write_all(b"S")?;
                tcp.flush()?;
                let tls = config.tls.as_ref().expect("checked");
                let s = tls.accept(tcp.try_clone()?)?;
                tls_info = Some(s.info);
                decrypted = Some(s.pending);
                secured = Some(s.stream);
            }
            SSL_REQUEST | GSSENC_REQUEST => {
                s.write_all(b"N")?;
                s.flush()?;
            }
            CANCEL_REQUEST => {
                // Done before this connection is closed, unanswered as
                // PostgreSQL's: a client that waits for the end (libpq)
                // knows then that nothing it sends later is stopped.
                let word = |at: usize| {
                    body.get(at..at + 4)
                        .map(|b| u32::from_be_bytes(b.try_into().expect("four")))
                };
                if let (Some(session), Some(key)) = (word(4), word(8)) {
                    let done = cancel(session, key, came);
                    if config.log_queries {
                        nucleus_server::log!(
                            "pg {id}: cancel session {session}: {}",
                            if done {
                                "a statement stopped"
                            } else {
                                "nothing runs"
                            }
                        );
                    }
                }
                return Ok(());
            }
            PROTOCOL_V3 => {
                let mut b = Body { b: &body[4..] };
                let mut params = HashMap::new();
                loop {
                    let k = b.cstr()?;
                    if k.is_empty() {
                        break;
                    }
                    params.insert(k, b.cstr()?);
                }
                break params;
            }
            v => {
                let mut out = BufWriter::with_capacity(WIRE_BUFFER, s);
                send_error(
                    &mut out,
                    &Error {
                        code: "08P01",
                        message: format!(
                            "unsupported frontend protocol {}.{}",
                            v >> 16,
                            v & 0xFFFF
                        ),
                        hint: None,
                        more: None,
                    },
                )?;
                out.flush()?;
                return Ok(());
            }
        }
    };
    let (stream, client) = transport.after_startup(secured);
    let (r, w) = nucleus_server::transport::split(stream);
    let mut input = BufReader::with_capacity(WIRE_BUFFER, r);
    let mut out = BufWriter::with_capacity(WIRE_BUFFER, w);

    let user = params.get("user").cloned().unwrap_or_default();
    if let Some(why) = config.throttle.locked(&*kv, &user) {
        send_error(
            &mut out,
            &Error {
                code: "28000",
                message: why,
                hint: None,
                more: None,
            },
        )?;
        out.flush()?;
        return Ok(());
    }
    let by_certificate =
        match nucleus_server::certificate_login(config, &*kv, tls_info.as_ref(), &user) {
            Ok(b) => b,
            Err(e) => return unchecked(&mut out, e),
        };
    if config.auth.wants_password()
        && !by_certificate
        && tls_info.is_none()
        && nucleus_server::directory_user(config, &*kv, &user)
    {
        send_error(
            &mut out,
            &Error {
                code: "28000",
                message: format!(
                    "the password of \"{user}\" is checked by a directory, which needs TLS (sslmode=require)"
                ),
                hint: None,
                more: None,
            },
        )?;
        out.flush()?;
        return Ok(());
    }
    let proved = if !config.auth.wants_password() || by_certificate {
        true
    } else if nucleus_server::directory_user(config, &*kv, &user) {
        // The directory needs the password itself: asked for in clear,
        // over TLS only.
        tls_info.is_some() && {
            out.write_all(&Msg::new(b'R').i32(3).finish())?;
            out.flush()?;
            let (tag, body) = read_message(&mut input)?;
            let given = Body { b: &body }.cstr().unwrap_or_default();
            tag == b'p' && nucleus_server::directory_accepts(config, &user, &given).unwrap_or(false)
        }
    } else {
        let server = match nucleus_server::scram_server(config, &*kv, &user) {
            Ok(s) => s,
            Err(e) => return unchecked(&mut out, e),
        };
        sasl(
            &mut input,
            &mut out,
            server,
            tls_info.as_ref().and_then(|t| t.channel_binding.as_deref()),
        )?
    };
    if !proved {
        config.throttle.failed(&*kv, &user, peer);
        let _ = nucleus_sql::ext::audit_refused_login(
            &kv,
            &user,
            nucleus_sql::ext::Context {
                client_addr: peer,
                front_end: "pg".into(),
                auth_method: nucleus_server::password_method(config, &*kv, &user).into(),
                tls: tls_info.is_some(),
                key_agreement: tls_info.as_ref().map(|t| t.key_agreement.clone()),
            },
            "28P01",
            &format!("password authentication failed for user \"{user}\""),
        );
        send_error(
            &mut out,
            &Error {
                code: "28P01",
                message: format!("password authentication failed for user \"{user}\""),
                hint: None,
                more: None,
            },
        )?;
        out.flush()?;
        return Ok(());
    }
    let method = if !config.auth.wants_password() {
        "trust"
    } else if by_certificate {
        "certificate"
    } else {
        nucleus_server::password_method(config, &*kv, &user)
    };
    // A database of the server's (PLAN.md §M30 A11) or a branch (§M14.13);
    // any other name — a PostgreSQL client's default is the user's, or
    // `postgres` — the main database, as before both.  Where there are
    // several, only those defaults: another name said there would tell
    // whether a database it may not enter is there.  `shop@dev` names a
    // branch: never the main one in its place.
    let named = params.get("database").map(String::as_str).unwrap_or("");
    let data = match nucleus_server::branch_of(&kv, named) {
        Ok(data) => Ok(data),
        Err(e)
            if e.code == "3D000"
                && (named.contains('@') || nucleus_sql::ext::databases::several(&kv))
                && named != user
                && named != "postgres" =>
        {
            Err(e)
        }
        Err(_) => Ok(Arc::clone(&kv)),
    };
    let data = match data {
        Ok(data) => data,
        Err(e) => {
            send_error(&mut out, &e)?;
            out.flush()?;
            return Ok(());
        }
    };
    let mut session = Session::with_registry(data, registry(&config.registry));
    let admitted = session
        .login(&user)
        .and_then(|()| nucleus_server::room_for(config, &kv, &session))
        .and_then(|()| {
            session.admit(nucleus_sql::ext::Context {
                client_addr: peer,
                front_end: "pg".into(),
                auth_method: method.into(),
                tls: tls_info.is_some(),
                key_agreement: tls_info.as_ref().map(|t| t.key_agreement.clone()),
            })
        });
    if let Err(e) = admitted {
        send_error(&mut out, &e)?;
        out.flush()?;
        return Ok(());
    }
    // Asked for as the connection starts, a protection: kept or refused.
    if let Some(on) = setting_from_start(&params, "default_transaction_read_only")
        && let Err(e) = session.execute(&format!(
            "SET default_transaction_read_only = '{}'",
            on.replace('\'', "''")
        ))
    {
        send_error(&mut out, &e)?;
        out.flush()?;
        return Ok(());
    }
    // (pgjdbc's `currentSchema`, libpq's `options=-csearch_path=…`.)
    if let Some(path) = setting_from_start(&params, "search_path") {
        session.start_search_path(&path);
    }
    out.write_all(&Msg::new(b'R').i32(0).finish())?;
    drop(login);
    // The client's zone (pgjdbc sends its JVM's), if nucleus knows it.
    let zone = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("timezone"))
        .map(|(_, v)| v.clone())
        .filter(|z| session.set_time_zone(z))
        // (Else the one its role's sessions begin with.)
        .or_else(|| session.time_zone_setting().map(str::to_string))
        .unwrap_or_else(|| "UTC".into());
    for (k, v) in [
        ("server_version", "16.0 (nucleus)"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("TimeZone", zone.as_str()),
        ("IntervalStyle", "postgres"),
        ("is_superuser", "on"),
        (
            "application_name",
            params.get("application_name").map_or("", String::as_str),
        ),
    ] {
        out.write_all(&Msg::new(b'S').str(k).str(v).finish())?;
    }
    let mut key = [0; 4];
    kv.random_bytes(&mut key);
    let mut arrivals = client.clone().map(crate::idle::Arrivals::new);
    let _check =
        nucleus_server::ClientCheck::start(client, session.requests(), config.client_check);
    // (The process id its client is told, `pg_backend_pid()`.)
    let pid = session
        .requests()
        .number()
        .map_or(id as i32, crate::catalog::pid);
    let reachable = Reachable::new(pid as u32, u32::from_be_bytes(key), session.requests());
    out.write_all(
        &Msg::new(b'K')
            .i32(pid)
            .i32(reachable.target.key as i32)
            .finish(),
    )?;
    let mut conn = Conn {
        out,
        log: config.log_queries.then_some(id),
        session,
        prepared: HashMap::new(),
        portals: HashMap::new(),
    };
    conn.ready()?;

    // After an error in the extended protocol, skip until Sync.
    let mut skipping = false;
    // Whether the client was last told the session is ready.
    let mut told = true;
    loop {
        if conn.session.requests().ended() {
            // Ended from another session: an error was its last answer.
            return conn.out.flush();
        }
        // What comes on the channels it listens to goes out while it idles.
        while told
            && input.buffer().is_empty()
            && !(decrypted.as_ref()).is_some_and(|d| d.load(std::sync::atomic::Ordering::Relaxed))
            && conn.session.status() == TxnStatus::Idle
            && let Some(arrivals) = &mut arrivals
            && let Some(mailbox) = conn.session.mailbox()
        {
            match arrivals.wait(&mailbox) {
                crate::idle::Came::Request => break,
                crate::idle::Came::Notifications => {
                    if !conn.notifications()? {
                        return conn.out.flush();
                    }
                    conn.out.flush()?;
                }
            }
        }
        let (tag, body) = read_message(&mut input)?;
        told = matches!(tag, b'Q' | b'S');
        if skipping && tag != b'S' && tag != b'X' {
            continue;
        }
        // What may run a statement: a cancellation stops it from here to
        // its answer, never while the session waits for its client.
        let _running = matches!(tag, b'Q' | b'P' | b'B' | b'D' | b'E').then(|| reachable.begin());
        let r = match tag {
            b'Q' => {
                let sql = Body { b: &body }.cstr()?;
                conn.simple_query(&sql, &mut input)?;
                conn.ready()?;
                continue;
            }
            b'P' => conn.parse(&body),
            b'B' => conn.bind(&body),
            b'D' => conn.describe(&body),
            b'E' => conn.execute(&body, &mut input),
            b'C' => conn.close(&body),
            b'S' => {
                skipping = false;
                conn.portals.retain(|name, _| !name.is_empty());
                conn.ready()?;
                continue;
            }
            b'H' => {
                conn.out.flush()?;
                continue;
            }
            b'X' => return Ok(()),
            // COPY data after the COPY ended (an error): dropped.
            b'd' | b'c' | b'f' => continue,
            other => Err(Error {
                code: "08P01",
                message: format!("unsupported message type {:?}", other as char),
                hint: None,
                more: None,
            }),
        };
        match r {
            Ok(()) => {}
            Err(e) => {
                conn.log_error(&e);
                send_error(&mut conn.out, &e)?;
                skipping = true;
            }
        }
    }
}

fn read_i32(r: &mut (impl Read + ?Sized)) -> io::Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_be_bytes(b))
}

fn read_message<R: Read + ?Sized>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    let len = read_i32(r)?;
    if !(4..=(1 << 30)).contains(&len) {
        return Err(bad("bad message length"));
    }
    let mut body = vec![0u8; len as usize - 4];
    r.read_exact(&mut body)?;
    Ok((tag[0], body))
}

/// A login that could not be checked (the catalog could not be read): the
/// error as it is — not a refusal, so not counted against the user.
fn unchecked(out: &mut impl Write, e: nucleus_sql::ext::Error) -> io::Result<()> {
    send_error(
        out,
        &Error {
            code: e.code,
            message: e.message,
            hint: e.hint,
            more: e.more,
        },
    )?;
    out.flush()
}

fn send_error(out: &mut impl Write, e: &Error) -> io::Result<()> {
    out.write_all(&said(b'E', "ERROR", e))
}

/// What the session's statement said beside its result.
fn send_notices(out: &mut impl Write, session: &mut Session) -> io::Result<()> {
    for n in session.take_notices() {
        out.write_all(&said(b'N', n.level.name(), &n.says))?;
    }
    Ok(())
}

/// An error or a notice: its fields, those it has.
fn said(kind: u8, level: &str, e: &Error) -> Vec<u8> {
    let mut m = Msg::new(kind)
        .u8(b'S')
        .str(level)
        .u8(b'V')
        .str(level)
        .u8(b'C')
        .str(e.code)
        .u8(b'M')
        .str(&e.message);
    let more = e.more.as_deref();
    let fields = [
        (b'D', more.and_then(|m| m.detail.as_ref())),
        // The hint, as PostgreSQL's clients show it (`HINT:` in psql).
        (b'H', e.hint.as_ref()),
        (b'W', more.and_then(|m| m.context.as_ref())),
        (b's', more.and_then(|m| m.schema.as_ref())),
        (b't', more.and_then(|m| m.table.as_ref())),
        (b'c', more.and_then(|m| m.column.as_ref())),
        (b'd', more.and_then(|m| m.datatype.as_ref())),
        (b'n', more.and_then(|m| m.constraint.as_ref())),
    ];
    for (field, value) in fields {
        if let Some(v) = value {
            m = m.u8(field).str(v);
        }
    }
    m.u8(0).finish()
}

fn proto(e: io::Error) -> Error {
    Error {
        code: "08P01",
        message: e.to_string(),
        hint: None,
        more: None,
    }
}

/// The text form of a value, as PostgreSQL sends it.
fn text_value(v: &Value) -> String {
    v.render()
}

/// PostgreSQL's binary range (`range_send`): flags — 1 empty, 2 and 4 the
/// lower and the upper bound held, 8 and 16 none there — then each bound's
/// length and binary form.
fn range_binary(v: &Value, ty: DataType) -> Result<Vec<u8>, Error> {
    let elem = ranges::element(ty).unwrap_or(DataType::Text);
    let Some((lower, upper)) = ranges::bounds(v)? else {
        return Ok(vec![1]);
    };
    let mut out = vec![0u8];
    for (b, held, none) in [(lower, 2, 8), (upper, 4, 16)] {
        let Some((v, inclusive)) = b else {
            out[0] |= none;
            continue;
        };
        out[0] |= if inclusive { held } else { 0 };
        let b = binary_value(&v, elem);
        out.extend_from_slice(&(b.len() as i32).to_be_bytes());
        out.extend_from_slice(&b);
    }
    Ok(out)
}

fn binary_value(v: &Value, ty: DataType) -> Vec<u8> {
    match (v, ty) {
        // PostgreSQL's binary uuid is its 16 bytes, as nucleus's canonical form.
        (Value::Ext(t, bytes), _) if t.name() == "uuid" => bytes.to_vec(),
        // `jsonb_send` and `jsonpath_send`: a version byte (1), then the
        // text.
        (Value::Ext(t, _), _) if t.name() == "json" || t.name() == "jsonpath" => {
            let mut out = vec![1u8];
            out.extend_from_slice(v.render().as_bytes());
            out
        }
        // pgvector's binary vector: the dimension count and an unused
        // int16, then the components as big-endian float4s.
        (Value::Ext(t, bytes), _) if t.name() == "vector" => {
            let mut out = Vec::with_capacity(4 + bytes.len());
            out.extend_from_slice(&((bytes.len() / 4) as i16).to_be_bytes());
            out.extend_from_slice(&[0, 0]);
            for c in bytes.as_chunks::<4>().0 {
                out.extend(c.iter().rev());
            }
            out
        }
        // pgvector's binary sparsevec: the dimension count, the non-zero
        // count, an unused int32, the 0-based positions, then the values —
        // all big-endian.
        (Value::Ext(t, _), _) if t.name() == "sparsevec" => {
            let Ok(s) = nucleus_sql::ext::sparse::Sparse::of(v) else {
                return Vec::new();
            };
            let mut out = Vec::with_capacity(12 + 8 * s.at.len());
            out.extend_from_slice(&s.dims.to_be_bytes());
            out.extend_from_slice(&(s.at.len() as u32).to_be_bytes());
            out.extend_from_slice(&[0; 4]);
            for a in &s.at {
                out.extend_from_slice(&a.to_be_bytes());
            }
            for x in &s.values {
                out.extend_from_slice(&x.to_be_bytes());
            }
            out
        }
        // PostgreSQL's binary tsvector and tsquery (`tsvectorsend`,
        // `tsquerysend`).
        (Value::Ext(t, _), _) if t.name() == "tsvector" => {
            crate::tsearch::vector_send(v).unwrap_or_default()
        }
        (Value::Ext(t, _), _) if t.name() == "tsquery" => {
            crate::tsearch::query_send(v).unwrap_or_default()
        }
        (Value::Ext(..), ty) if ranges::element(ty).is_some() => {
            range_binary(v, ty).unwrap_or_default()
        }
        (Value::Bool(b), _) => vec![u8::from(*b)],
        // PostgreSQL's binary bytea is its bytes.
        (Value::Bytea(b), _) => b.to_vec(),
        (Value::Int(i), DataType::Float) => (*i as f64).to_be_bytes().to_vec(),
        (Value::Int(i), DataType::SmallInt) => (*i as i16).to_be_bytes().to_vec(),
        (Value::Int(i), DataType::Integer) => (*i as i32).to_be_bytes().to_vec(),
        (Value::Int(i), _) => i.to_be_bytes().to_vec(),
        (Value::Float(f), DataType::Real) => (*f as f32).to_be_bytes().to_vec(),
        (Value::Float(f), _) => f.to_be_bytes().to_vec(),
        (Value::Real(f), DataType::Float) => f64::from(*f).to_be_bytes().to_vec(),
        (Value::Real(f), _) => f.to_be_bytes().to_vec(),
        (Value::Numeric(d), _) => numeric_binary(d),
        (Value::Date(d), _) => d.to_be_bytes().to_vec(),
        (Value::Time(t), _) => t.to_be_bytes().to_vec(),
        // PostgreSQL's binary inet / cidr: family (2 IPv4, 3 IPv6), mask
        // length, whether a cidr, address length, the address.
        (Value::Inet(n) | Value::Cidr(n), _) => {
            let b = n.to_bytes();
            let mut out = vec![if n.v6 { 3 } else { 2 }, n.bits];
            out.push(u8::from(matches!(v, Value::Cidr(_))));
            out.push((b.len() - 2) as u8);
            out.extend_from_slice(&b[2..]);
            out
        }
        (Value::Timestamp(t) | Value::TimestampTz(t), _) => t.to_be_bytes().to_vec(),
        (Value::Interval(i), _) => {
            let mut b = i.micros.to_be_bytes().to_vec();
            b.extend_from_slice(&i.days.to_be_bytes());
            b.extend_from_slice(&i.months.to_be_bytes());
            b
        }
        (Value::Array(items), t) => {
            // Dimensions, a has-NULLs flag, the element type, then (length,
            // lower bound) per dimension and the elements.
            let elem = t.element().unwrap_or(DataType::Text);
            let mut b = Vec::new();
            let dims: i32 = if items.is_empty() { 0 } else { 1 };
            b.extend_from_slice(&dims.to_be_bytes());
            b.extend_from_slice(&i32::from(items.iter().any(Value::is_null)).to_be_bytes());
            b.extend_from_slice(&oid(elem).to_be_bytes());
            if dims == 1 {
                b.extend_from_slice(&(items.len() as i32).to_be_bytes());
                b.extend_from_slice(&1i32.to_be_bytes());
            }
            for v in items {
                if v.is_null() {
                    b.extend_from_slice(&(-1i32).to_be_bytes());
                } else {
                    let e = binary_value(v, elem);
                    b.extend_from_slice(&(e.len() as i32).to_be_bytes());
                    b.extend_from_slice(&e);
                }
            }
            b
        }
        // (Told as text, which its form is then too.)
        (v @ Value::Record(_), DataType::Composite(_)) => v.render().into_bytes(),
        (Value::Record(fields), _) => {
            // `record_send`: the field count, then each field's type oid,
            // its length (-1: NULL) and its binary form.
            let mut b = Vec::new();
            b.extend_from_slice(&(fields.len() as i32).to_be_bytes());
            for v in fields.iter() {
                let ty = v.data_type().unwrap_or(DataType::Text);
                b.extend_from_slice(&oid(ty).to_be_bytes());
                if v.is_null() {
                    b.extend_from_slice(&(-1i32).to_be_bytes());
                } else {
                    let e = binary_value(v, ty);
                    b.extend_from_slice(&(e.len() as i32).to_be_bytes());
                    b.extend_from_slice(&e);
                }
            }
            b
        }
        (v, _) => text_value(v).into_bytes(),
    }
}

/// A parameter value from the wire.
fn decode_param(bytes: &[u8], format: i16, ty: Option<DataType>) -> Result<Value, Error> {
    let bad = |what: &str| Error {
        code: "22P03",
        message: format!("invalid binary parameter: {what}"),
        hint: None,
        more: None,
    };
    if format == 1 {
        return Ok(match (ty, bytes.len()) {
            (Some(DataType::Bool), 1) => Value::Bool(bytes[0] != 0),
            (Some(t), 8) if t.is_integer() => {
                Value::Int(i64::from_be_bytes(bytes.try_into().unwrap())).cast(t)?
            }
            (Some(t), 4) if t.is_integer() => {
                Value::Int(i32::from_be_bytes(bytes.try_into().unwrap()).into()).cast(t)?
            }
            (Some(t), 2) if t.is_integer() => {
                Value::Int(i16::from_be_bytes(bytes.try_into().unwrap()).into())
            }
            (Some(DataType::Float), 8) => {
                Value::Float(f64::from_be_bytes(bytes.try_into().unwrap()))
            }
            (Some(DataType::Float), 4) => {
                Value::Float(f32::from_be_bytes(bytes.try_into().unwrap()).into())
            }
            (Some(DataType::Real), 4) => Value::Real(f32::from_be_bytes(bytes.try_into().unwrap())),
            (Some(DataType::Real), 8) => {
                Value::Float(f64::from_be_bytes(bytes.try_into().unwrap())).cast(DataType::Real)?
            }
            (Some(DataType::Bytea), _) => Value::Bytea(bytes.into()),
            (Some(t @ (DataType::Inet | DataType::Cidr)), _) => {
                let family = match bytes.first() {
                    Some(2) => 4,
                    Some(3) => 6,
                    _ => return Err(bad("inet family")),
                };
                let mut b = vec![family, *bytes.get(1).ok_or_else(|| bad("inet"))?];
                b.extend_from_slice(bytes.get(4..).ok_or_else(|| bad("inet"))?);
                let n = nucleus_sql::ext::Net::from_bytes(&b).ok_or_else(|| bad("inet"))?;
                if t == DataType::Cidr {
                    if n.network() != n {
                        return Err(bad("cidr has bits set to the right of its mask"));
                    }
                    Value::Cidr(n)
                } else {
                    Value::Inet(n)
                }
            }
            (Some(DataType::Char), _) => {
                Value::Char(String::from_utf8(bytes.to_vec()).map_err(|_| bad("text not UTF-8"))?)
            }
            (Some(DataType::Text) | None, _) => {
                Value::Text(String::from_utf8(bytes.to_vec()).map_err(|_| bad("text not UTF-8"))?)
            }
            (Some(DataType::Numeric), _) => {
                Value::Numeric(numeric_from_binary(bytes).ok_or_else(|| bad("numeric"))?)
            }
            (Some(DataType::Date), 4) => Value::Date(i32::from_be_bytes(bytes.try_into().unwrap())),
            (Some(DataType::Time), 8) => {
                let t = i64::from_be_bytes(bytes.try_into().unwrap());
                if !(0..=86_400_000_000).contains(&t) {
                    return Err(bad("time"));
                }
                Value::Time(t)
            }
            (Some(DataType::Timestamp), 8) => {
                Value::Timestamp(i64::from_be_bytes(bytes.try_into().unwrap()))
            }
            (Some(DataType::TimestampTz), 8) => {
                Value::TimestampTz(i64::from_be_bytes(bytes.try_into().unwrap()))
            }
            (Some(DataType::Ext(t)), 16) if t.name() == "uuid" => Value::ext(t, bytes.to_vec()),
            // `jsonb_recv` and `jsonpath_recv`: a version byte (1), then
            // the text; `json`'s binary form is the text alone (which
            // never starts with 1).
            (Some(DataType::Ext(t)), _) if t.name() == "json" || t.name() == "jsonpath" => {
                let text = match bytes.split_first() {
                    Some((1, text)) => text,
                    _ => bytes,
                };
                let text = std::str::from_utf8(text).map_err(|_| bad("jsonb"))?;
                t.imp().input(text)?
            }
            (Some(DataType::Ext(t)), _) if t.name() == "vector" => {
                let (head, body) = bytes.split_at_checked(4).ok_or_else(|| bad("vector"))?;
                let dims = i16::from_be_bytes([head[0], head[1]]);
                let (cs, rest) = body.as_chunks::<4>();
                if dims < 0 || dims as usize != cs.len() || !rest.is_empty() {
                    return Err(bad("vector"));
                }
                let cs: Vec<f32> = cs.iter().map(|c| f32::from_be_bytes(*c)).collect();
                nucleus_sql::ext::vectors::checked(&cs)?
            }
            (Some(DataType::Ext(t)), _) if t.name() == "sparsevec" => {
                let word = |i: usize| -> Result<u32, Error> {
                    Ok(u32::from_be_bytes(
                        bytes
                            .get(4 * i..4 * i + 4)
                            .ok_or_else(|| bad("sparsevec"))?
                            .try_into()
                            .unwrap(),
                    ))
                };
                let (dims, n) = (word(0)?, word(1)? as usize);
                if bytes.len() != 12 + 8 * n {
                    return Err(bad("sparsevec"));
                }
                let pairs = (0..n)
                    .map(|i| Ok((u64::from(word(3 + i)?), f32::from_bits(word(3 + n + i)?))))
                    .collect::<Result<Vec<_>, Error>>()?;
                nucleus_sql::ext::sparse::Sparse::checked(u64::from(dims), pairs)?.value()
            }
            (Some(DataType::Ext(t)), _) if t.name() == "tsvector" => {
                crate::tsearch::vector_recv(bytes)?
            }
            (Some(DataType::Ext(t)), _) if t.name() == "tsquery" => {
                crate::tsearch::query_recv(bytes)?
            }
            (Some(DataType::Array(elem)), _) => {
                let int = |at: usize| -> Result<i32, Error> {
                    Ok(i32::from_be_bytes(
                        bytes
                            .get(at..at + 4)
                            .ok_or_else(|| bad("array"))?
                            .try_into()
                            .unwrap(),
                    ))
                };
                let dims = int(0)?;
                if dims > 1 {
                    return Err(Error::feature("multidimensional arrays are not supported"));
                }
                let mut items = Vec::new();
                if dims == 1 {
                    let n = int(12)?;
                    let mut at = 20;
                    for _ in 0..n {
                        let len = int(at)?;
                        at += 4;
                        if len < 0 {
                            items.push(Value::Null);
                            continue;
                        }
                        let e = bytes
                            .get(at..at + len as usize)
                            .ok_or_else(|| bad("array"))?;
                        items.push(decode_param(e, 1, Some(*elem))?);
                        at += len as usize;
                    }
                }
                Value::Array(items)
            }
            (Some(DataType::Ext(t)), _) if ranges::element(DataType::Ext(t)).is_some() => {
                let elem = ranges::element(DataType::Ext(t));
                let (&flags, mut rest) = bytes.split_first().ok_or_else(|| bad("range"))?;
                if flags & 1 != 0 {
                    return Ok(ranges::empty(t));
                }
                let mut bound = |held: u8, none: u8| -> Result<ranges::Bound, Error> {
                    if flags & none != 0 {
                        return Ok(None);
                    }
                    let (len, after) = rest.split_first_chunk().ok_or_else(|| bad("range"))?;
                    let len =
                        usize::try_from(i32::from_be_bytes(*len)).map_err(|_| bad("range"))?;
                    let (b, after) = after.split_at_checked(len).ok_or_else(|| bad("range"))?;
                    rest = after;
                    Ok(Some((decode_param(b, 1, elem)?, flags & held != 0)))
                };
                let (lower, upper) = (bound(2, 8)?, bound(4, 16)?);
                ranges::make(t, lower, upper)?
            }
            (Some(DataType::Interval), 16) => Value::Interval(Interval {
                micros: i64::from_be_bytes(bytes[0..8].try_into().unwrap()),
                days: i32::from_be_bytes(bytes[8..12].try_into().unwrap()),
                months: i32::from_be_bytes(bytes[12..16].try_into().unwrap()),
            }),
            _ => return Err(bad("unexpected length for its type")),
        });
    }
    let s = String::from_utf8(bytes.to_vec()).map_err(|_| Error {
        code: "22021",
        message: "parameter is not valid UTF-8".into(),
        hint: None,
        more: None,
    })?;
    match ty {
        None | Some(DataType::Text) => Ok(Value::Text(s)),
        Some(t) => Value::Text(s).cast(t),
    }
}

/// `T`: a result's columns, each in its format (text unless 1).
fn row_description(out: &mut impl Write, columns: &[OutColumn], formats: &[i16]) -> io::Result<()> {
    let mut m = Msg::new(b'T').i16(columns.len() as i16);
    for (i, c) in columns.iter().enumerate() {
        let f = format_for(formats, i);
        m = m
            .str(&c.name)
            .i32(0)
            .i16(0)
            .i32(oid(c.ty))
            .i16(type_size(c.ty))
            .i32(-1)
            .i16(f);
    }
    out.write_all(&m.finish())
}

/// `D`: one row.
fn data_row(
    out: &mut impl Write,
    row: &[Value],
    columns: &[OutColumn],
    formats: &[i16],
) -> io::Result<()> {
    let mut m = Msg::new(b'D').i16(row.len() as i16);
    for (i, v) in row.iter().enumerate() {
        if v.is_null() {
            m = m.i32(-1);
            continue;
        }
        let bytes = if format_for(formats, i) == 1 {
            binary_value(v, columns.get(i).map_or(DataType::Text, |c| c.ty))
        } else {
            text_value(v).into_bytes()
        };
        m = m.i32(bytes.len() as i32).bytes(&bytes);
    }
    out.write_all(&m.finish())
}

/// A statement's rows onto the wire as they are produced: `T`, then a `D`
/// each (PLAN.md §M14.11).
struct Rows<'a, W: Write> {
    out: &'a mut W,
    /// The client's messages, for `COPY … FROM STDIN`.
    input: &'a mut dyn Read,
    /// Whether to send `T` (Execute does not: Describe does).
    describe: bool,
    formats: &'a [i16],
    columns: Vec<OutColumn>,
    /// The connection failed: the statement stopped on it.
    broken: Option<io::Error>,
    /// `COPY … TO STDOUT` sent `CopyOutResponse`: `CopyDone` is due.
    copying_out: bool,
}

impl<W: Write> Rows<'_, W> {
    fn broke(&mut self, e: io::Error) -> Error {
        self.broken = Some(e);
        Error {
            code: "08006",
            message: "the connection failed while the result was sent".into(),
            hint: None,
            more: None,
        }
    }
}

impl<W: Write> Sink for Rows<'_, W> {
    fn copy_out(&mut self, columns: &[OutColumn]) -> Result<(), Error> {
        // CopyOutResponse: text, every column text.
        let mut m = Msg::new(b'H').u8(0).i16(columns.len() as i16);
        for _ in columns {
            m = m.i16(0);
        }
        self.out.write_all(&m.finish()).map_err(|e| self.broke(e))?;
        self.copying_out = true;
        Ok(())
    }

    fn copy_line(&mut self, line: String) -> Result<ControlFlow<()>, Error> {
        let mut m = Msg::new(b'd');
        m.buf.extend_from_slice(line.as_bytes());
        self.out.write_all(&m.finish()).map_err(|e| self.broke(e))?;
        Ok(ControlFlow::Continue(()))
    }

    fn copy_in(&mut self, columns: &[OutColumn]) -> Result<(), Error> {
        // CopyInResponse: text, every column text.
        let mut m = Msg::new(b'G').u8(0).i16(columns.len() as i16);
        for _ in columns {
            m = m.i16(0);
        }
        self.out.write_all(&m.finish()).map_err(|e| self.broke(e))?;
        self.out.flush().map_err(|e| self.broke(e))
    }

    fn copy_data(&mut self) -> Result<Option<nucleus_sql::ext::CopyChunk>, Error> {
        loop {
            let input = &mut *self.input;
            let msg = nucleus_sql::ext::paused(|| read_message(input));
            match msg {
                Ok((b'd', body)) => return Ok(Some(nucleus_sql::ext::CopyChunk::Bytes(body))),
                Ok((b'c', _)) => return Ok(None),
                Ok((b'f', body)) => {
                    let why = Body { b: &body }.cstr().unwrap_or_default();
                    return Err(Error {
                        code: "57014",
                        message: format!("COPY from stdin failed: {why}"),
                        hint: None,
                        more: None,
                    });
                }
                // Flush and Sync mean nothing during COPY.
                Ok((b'H' | b'S', _)) => {}
                Ok((other, _)) => {
                    return Err(Error {
                        code: "08P01",
                        message: format!(
                            "unexpected message type {:?} during COPY from stdin",
                            other as char
                        ),
                        hint: None,
                        more: None,
                    });
                }
                Err(e) => return Err(self.broke(e)),
            }
        }
    }

    fn columns(&mut self, columns: &[OutColumn]) -> Result<(), Error> {
        self.columns = columns.to_vec();
        if !self.describe {
            return Ok(());
        }
        row_description(self.out, columns, self.formats).map_err(|e| self.broke(e))
    }

    fn row(&mut self, row: Row) -> Result<ControlFlow<()>, Error> {
        data_row(self.out, &row, &self.columns, self.formats).map_err(|e| self.broke(e))?;
        Ok(ControlFlow::Continue(()))
    }
}

impl Conn {
    /// Sends what came on the session's channels, before it is told
    /// ready; `false`: more came than was kept, and the connection ends
    /// (a client that goes on would believe it heard everything).
    fn notifications(&mut self) -> io::Result<bool> {
        let Some(mailbox) = self.session.mailbox() else {
            return Ok(true);
        };
        match mailbox.take() {
            Ok(notes) => {
                for n in notes {
                    let from = n.session.map_or(0, crate::catalog::pid);
                    self.out.write_all(
                        &Msg::new(b'A')
                            .i32(from)
                            .str(&n.channel)
                            .str(&n.payload)
                            .finish(),
                    )?;
                }
                Ok(true)
            }
            Err(e) => {
                send_error(&mut self.out, &e)?;
                Ok(false)
            }
        }
    }

    fn ready(&mut self) -> io::Result<()> {
        if self.session.status() == TxnStatus::Idle && !self.notifications()? {
            self.out.flush()?;
            return Err(bad("notifications were lost"));
        }
        let status = match self.session.status() {
            TxnStatus::Idle => b'I',
            TxnStatus::InBlock => b'T',
            TxnStatus::Failed => b'E',
        };
        self.out.write_all(&Msg::new(b'Z').u8(status).finish())?;
        self.out.flush()
    }

    fn row_description(&mut self, columns: &[OutColumn], formats: &[i16]) -> io::Result<()> {
        row_description(&mut self.out, columns, formats)
    }

    fn log(&self, what: &str, text: &str) {
        if let Some(id) = self.log {
            nucleus_server::log!(
                "nucleus-server: [{id}] {what}: {}",
                nucleus_sql::ext::redacted(text.trim())
            );
        }
    }

    fn log_error(&self, e: &Error) {
        self.log("error", &format!("{} {}", e.code, e.message));
    }

    fn simple_query(&mut self, sql: &str, input: &mut dyn Read) -> io::Result<()> {
        self.log("query", sql);
        let parsed = match self.session.parse(sql) {
            Ok(p) => p,
            Err(e) => {
                self.log_error(&e);
                return send_error(&mut self.out, &e);
            }
        };
        if parsed.is_empty() {
            return self.out.write_all(&Msg::new(b'I').finish());
        }
        // Several statements in one Query run in one implicit transaction
        // in PostgreSQL; here each runs on its own (autocommit), and the
        // first error stops the rest.
        for (stmt, text) in parsed.iter() {
            self.session.note_text(text);
            let mut rows = Rows {
                out: &mut self.out,
                input: &mut *input,
                describe: true,
                formats: &[],
                columns: Vec::new(),
                broken: None,
                copying_out: false,
            };
            // Its timestamptz values' text in the session's zone.
            let zone = self.session.time_zone();
            let r =
                nucleus_sql::ext::with_zone(zone, || self.session.run_into(stmt, &[], &mut rows));
            if let Some(e) = rows.broken {
                return Err(e);
            }
            let copied = rows.copying_out;
            send_notices(&mut self.out, &mut self.session)?;
            match r {
                Ok(tag) => {
                    if copied {
                        self.out.write_all(&Msg::new(b'c').finish())?;
                    }
                    self.out.write_all(&Msg::new(b'C').str(&tag).finish())?
                }
                Err(e) => {
                    self.log_error(&e);
                    return send_error(&mut self.out, &e);
                }
            }
        }
        Ok(())
    }

    fn parse(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut b = Body { b: body };
        let name = b.cstr().map_err(proto)?;
        let sql = b.cstr().map_err(proto)?;
        self.log("parse", &sql);
        let n = b.i16().map_err(proto)?;
        let mut given = Vec::new();
        for _ in 0..n {
            given.push(b.i32().map_err(proto)?);
        }
        let parsed = self.session.parse(&sql)?;
        if parsed.len() > 1 {
            return Err(Error::syntax(
                "cannot insert multiple commands into a prepared statement",
            ));
        }
        let stmt = parsed.first().map(|(s, _)| s.clone());
        let text = sql.trim().trim_end_matches(';').trim_end().to_string();
        let (mut params, columns) = match &stmt {
            Some(s) => self.session.describe(s, Some(&text))?,
            None => (vec![], None),
        };
        if params.len() < given.len() {
            params.resize(given.len(), None);
        }
        for (i, o) in given.iter().enumerate() {
            if *o != 0 {
                params[i] = type_of_oid(*o).or(params[i]);
            }
        }
        self.prepared.insert(
            name,
            Prepared {
                stmt,
                text,
                params,
                columns,
            },
        );
        self.out.write_all(&Msg::new(b'1').finish()).map_err(proto)
    }

    fn bind(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut b = Body { b: body };
        let portal = b.cstr().map_err(proto)?;
        let name = b.cstr().map_err(proto)?;
        let p = self.prepared.get(&name).ok_or_else(|| Error {
            code: "26000",
            message: format!("prepared statement \"{name}\" does not exist"),
            hint: None,
            more: None,
        })?;
        // Checked against the catalog as it is now (the session keeps the
        // description by its text while the catalog holds): a statement
        // whose result changed since it was prepared is refused, as
        // PostgreSQL refuses it.
        if let Some(stmt) = &p.stmt {
            let (_, columns) = self.session.describe(stmt, Some(&p.text))?;
            if columns != p.columns {
                return Err(Error {
                    code: "0A000",
                    message: "cached plan must not change result type".into(),
                    hint: None,
                    more: None,
                });
            }
        }
        let nf = b.count().map_err(proto)?;
        let mut formats = Vec::with_capacity(nf);
        for _ in 0..nf {
            formats.push(b.i16().map_err(proto)?);
        }
        let np = b.count().map_err(proto)?;
        let mut params = Vec::with_capacity(np);
        for i in 0..np {
            let len = b.i32().map_err(proto)?;
            if len < 0 {
                params.push(Value::Null);
                continue;
            }
            let bytes = b.take(len as usize).map_err(proto)?;
            // A timestamptz written without a zone is the session's.
            let zone = self.session.time_zone();
            params.push(nucleus_sql::ext::with_zone(zone, || {
                decode_param(
                    bytes,
                    format_for(&formats, i),
                    p.params.get(i).copied().flatten(),
                )
            })?);
        }
        let nr = b.count().map_err(proto)?;
        let mut result_formats = Vec::with_capacity(nr);
        for _ in 0..nr {
            result_formats.push(b.i16().map_err(proto)?);
        }
        let portal_value = Portal {
            stmt: p.stmt.clone(),
            text: p.text.clone(),
            params,
            result_formats,
            columns: p.columns.clone(),
            pending: None,
        };
        self.portals.insert(portal, portal_value);
        self.out.write_all(&Msg::new(b'2').finish()).map_err(proto)
    }

    fn describe(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut b = Body { b: body };
        let kind = b.take(1).map_err(proto)?[0];
        let name = b.cstr().map_err(proto)?;
        let (columns, formats, params) = match kind {
            b'S' => {
                let p = self.prepared.get(&name).ok_or_else(|| Error {
                    code: "26000",
                    message: format!("prepared statement \"{name}\" does not exist"),
                    hint: None,
                    more: None,
                })?;
                (p.columns.clone(), vec![], Some(p.params.clone()))
            }
            _ => {
                let p = self.portals.get(&name).ok_or_else(|| Error {
                    code: "34000",
                    message: format!("portal \"{name}\" does not exist"),
                    hint: None,
                    more: None,
                })?;
                (p.columns.clone(), p.result_formats.clone(), None)
            }
        };
        if let Some(params) = params {
            let mut m = Msg::new(b't').i16(params.len() as i16);
            for p in &params {
                m = m.i32(p.map_or(TEXT, oid));
            }
            self.out.write_all(&m.finish()).map_err(proto)?;
        }
        match columns {
            Some(c) => self.row_description(&c, &formats).map_err(proto),
            None => self.out.write_all(&Msg::new(b'n').finish()).map_err(proto),
        }
    }

    fn execute(&mut self, body: &[u8], input: &mut dyn Read) -> Result<(), Error> {
        let mut b = Body { b: body };
        let name = b.cstr().map_err(proto)?;
        let max = b.i32().map_err(proto)?;
        let mut portal = self.portals.remove(&name).ok_or_else(|| Error {
            code: "34000",
            message: format!("portal \"{name}\" does not exist"),
            hint: None,
            more: None,
        })?;
        let Some(stmt) = portal.stmt.clone() else {
            self.out
                .write_all(&Msg::new(b'I').finish())
                .map_err(proto)?;
            return Ok(());
        };
        if portal.pending.is_none() && max <= 0 {
            // The whole result: streamed as it is produced.
            self.session.note_text(&portal.text);
            let mut rows = Rows {
                out: &mut self.out,
                input,
                describe: false,
                formats: &portal.result_formats,
                columns: Vec::new(),
                broken: None,
                copying_out: false,
            };
            let zone = self.session.time_zone();
            let r = nucleus_sql::ext::with_zone(zone, || {
                self.session.run_into(&stmt, &portal.params, &mut rows)
            });
            if let Some(e) = rows.broken {
                return Err(proto(e));
            }
            let copied = rows.copying_out;
            send_notices(&mut self.out, &mut self.session).map_err(proto)?;
            let tag = r?;
            if copied {
                self.out
                    .write_all(&Msg::new(b'c').finish())
                    .map_err(proto)?;
            }
            self.out
                .write_all(&Msg::new(b'C').str(&tag).finish())
                .map_err(proto)?;
            portal.stmt = None; // a finished portal is not run again
            self.portals.insert(name, portal);
            return Ok(());
        }
        if portal.pending.is_none() {
            // A row limit: the result is kept, and sent a part at a time.
            self.session.note_text(&portal.text);
            let out = self.session.run(&stmt, &portal.params);
            send_notices(&mut self.out, &mut self.session).map_err(proto)?;
            let out = out?;
            let tag = nucleus_sql::ext::command_tag(&stmt, &out);
            let rows = match out {
                Output::Rows { rows, columns } => {
                    portal.columns = Some(columns);
                    rows.into()
                }
                Output::Command(_) => Default::default(),
            };
            portal.pending = Some((rows, tag));
        }
        let columns = portal.columns.clone().unwrap_or_default();
        let (rows, tag) = portal.pending.as_mut().expect("just set");
        let mut sent = 0;
        let zone = self.session.time_zone();
        while let Some(r) = rows.front() {
            if max > 0 && sent == max {
                break;
            }
            let r = r.clone();
            nucleus_sql::ext::with_zone(zone.clone(), || {
                data_row(&mut self.out, &r, &columns, &portal.result_formats)
            })
            .map_err(proto)?;
            rows.pop_front();
            sent += 1;
        }
        if rows.is_empty() {
            let tag = tag.clone();
            self.out
                .write_all(&Msg::new(b'C').str(&tag).finish())
                .map_err(proto)?;
            portal.pending = None;
            portal.stmt = None; // a finished portal is not run again
        } else {
            self.out
                .write_all(&Msg::new(b's').finish())
                .map_err(proto)?;
        }
        self.portals.insert(name, portal);
        Ok(())
    }

    fn close(&mut self, body: &[u8]) -> Result<(), Error> {
        let mut b = Body { b: body };
        let kind = b.take(1).map_err(proto)?[0];
        let name = b.cstr().map_err(proto)?;
        if kind == b'S' {
            self.prepared.remove(&name);
        } else {
            self.portals.remove(&name);
        }
        self.out.write_all(&Msg::new(b'3').finish()).map_err(proto)
    }
}

fn format_for(formats: &[i16], i: usize) -> i16 {
    match formats.len() {
        0 => 0,
        1 => formats[0],
        _ => formats.get(i).copied().unwrap_or(0),
    }
}

/// A setting as a startup packet sets it: a parameter of its own, or in
/// `options` (libpq's `PGOPTIONS`: `-c name=value`, `-cname=value`,
/// `--name=value`; a backslash keeps a space), the last one counting.
fn setting_from_start(params: &HashMap<String, String>, setting: &str) -> Option<String> {
    if let Some((_, v)) = params.iter().find(|(k, _)| k.eq_ignore_ascii_case(setting)) {
        return Some(v.clone());
    }
    let words = option_words(params.get("options")?);
    let mut words = words.iter().map(String::as_str);
    let mut last = None;
    while let Some(w) = words.next() {
        let set = match w.strip_prefix("--").or_else(|| w.strip_prefix("-c")) {
            Some("") => words.next().unwrap_or(""),
            Some(set) => set,
            None => continue,
        };
        if let Some((name, value)) = set.split_once('=')
            && name.replace('-', "_").eq_ignore_ascii_case(setting)
        {
            last = Some(value.to_string());
        }
    }
    last
}

/// `options`' words: split at spaces, `\\ ` a space and `\\\\` a
/// backslash in one.
fn option_words(options: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = options.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => cur.extend(chars.next()),
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_a_connection_starts_with() {
        let of = |options: &str| {
            let params = HashMap::from([("options".to_string(), options.to_string())]);
            setting_from_start(&params, "search_path")
        };
        assert_eq!(of("-csearch_path=app").as_deref(), Some("app"));
        assert_eq!(
            of("-c search_path=app,\\ public -c x=1").as_deref(),
            Some("app, public")
        );
        assert_eq!(of("--search-path=a --search_path=b").as_deref(), Some("b"));
        assert_eq!(of("-c statement_timeout=0"), None);
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn numeric_binary_matches_postgresql() {
        // From PostgreSQL 16's numeric_send.
        for (v, want) in [
            ("12345.678", "0003000100000003000109291a7c"),
            ("0", "0000000000000000"),
            ("-0.0001", "0001ffff400000040001"),
            ("10000", "00010001000000000001"),
            ("1.50", "000200000000000200011388"),
            ("123456789.000", "0003000200000003000109291a85"),
        ] {
            let d = Decimal::parse(v).unwrap();
            let b = numeric_binary(&d);
            assert_eq!(hex(&b), want, "{v}");
            let back = numeric_from_binary(&b).unwrap();
            assert_eq!(back.to_string(), d.to_string(), "{v}");
        }
    }

    #[test]
    fn integer_binary_matches_postgresql() {
        // From PostgreSQL 18's int2send, int4send, int8send, array_send.
        for (v, ty, want) in [
            (-2, DataType::SmallInt, "fffe"),
            (i64::from(i32::MIN), DataType::Integer, "80000000"),
            (5, DataType::BigInt, "0000000000000005"),
        ] {
            assert_eq!(hex(&binary_value(&Value::Int(v), ty)), want);
            let back = decode_param(&binary_value(&Value::Int(v), ty), 1, Some(ty)).unwrap();
            assert_eq!(back, Value::Int(v));
        }
        let a = Value::Array(vec![Value::Int(1), Value::Int(-1)]);
        assert_eq!(
            hex(&binary_value(&a, DataType::Array(&DataType::SmallInt))),
            "000000010000000000000015000000020000000100000002000100000002ffff"
        );
        // A bigint parameter for an integer is range-checked.
        let wide = (1i64 << 40).to_be_bytes();
        assert_eq!(
            decode_param(&wide, 1, Some(DataType::Integer))
                .unwrap_err()
                .code,
            "22003"
        );
    }

    #[test]
    fn real_binary_matches_postgresql() {
        // From PostgreSQL 18's float4send and array_send.
        let real = DataType::Real;
        assert_eq!(hex(&binary_value(&Value::Real(1.5), real)), "3fc00000");
        assert_eq!(
            hex(&binary_value(&Value::Real(f32::NEG_INFINITY), real)),
            "ff800000"
        );
        assert_eq!(
            hex(&binary_value(
                &Value::Array(vec![Value::Real(0.1)]),
                DataType::Array(&DataType::Real)
            )),
            "0000000100000000000002bc0000000100000001000000043dcccccd"
        );
        assert_eq!(
            decode_param(&[0x3f, 0xc0, 0, 0], 1, Some(real)).unwrap(),
            Value::Real(1.5)
        );
        // A double parameter for a real is narrowed, and range-checked.
        assert_eq!(
            decode_param(&1e300f64.to_be_bytes(), 1, Some(real))
                .unwrap_err()
                .code,
            "22003"
        );
    }

    #[test]
    fn bytea_binary_matches_postgresql() {
        // From PostgreSQL 18's byteasend and array_send.
        let b = Value::Bytea(vec![0x01, 0xff].into());
        assert_eq!(hex(&binary_value(&b, DataType::Bytea)), "01ff");
        assert_eq!(
            hex(&binary_value(
                &Value::Array(vec![b.clone()]),
                DataType::Array(&DataType::Bytea)
            )),
            "00000001000000000000001100000001000000010000000201ff"
        );
        assert_eq!(
            decode_param(&[0x01, 0xff], 1, Some(DataType::Bytea)).unwrap(),
            b
        );
    }

    #[test]
    fn time_binary_matches_postgresql() {
        // From PostgreSQL 18's time_send: µs since midnight.
        let t = nucleus_sql::ext::parse_time_of_day("10:00").unwrap();
        assert_eq!(
            hex(&binary_value(&Value::Time(t), DataType::Time)),
            "0000000861c46800"
        );
        assert_eq!(
            decode_param(&t.to_be_bytes(), 1, Some(DataType::Time)).unwrap(),
            Value::Time(t)
        );
        assert!(decode_param(&(-1i64).to_be_bytes(), 1, Some(DataType::Time)).is_err());
    }

    #[test]
    fn inet_binary_matches_postgresql() {
        use nucleus_sql::ext::Net;
        // From PostgreSQL 18's inet_send and cidr_send.
        let v4 = |a: u32, bits| Net {
            v6: false,
            addr: u128::from(a),
            bits,
        };
        let inet = Value::Inet(v4(0x0a01_0203, 8));
        let cidr = Value::Cidr(v4(0x0a00_0000, 8));
        let v6 = Value::Inet(Net {
            v6: true,
            addr: 1,
            bits: 128,
        });
        for (v, ty, want) in [
            (&inet, DataType::Inet, "020800040a010203"),
            (&cidr, DataType::Cidr, "020801040a000000"),
            (
                &v6,
                DataType::Inet,
                "0380001000000000000000000000000000000001",
            ),
        ] {
            let b = binary_value(v, ty);
            assert_eq!(hex(&b), want);
            assert_eq!(&decode_param(&b, 1, Some(ty)).unwrap(), v);
        }
        // A binary cidr with host bits is refused.
        assert!(
            decode_param(
                &binary_value(&inet, DataType::Inet),
                1,
                Some(DataType::Cidr)
            )
            .is_err()
        );
    }

    /// pgvector's binary vector (its `vector_send` / `vector_recv`): the
    /// dimension count, an unused int16, big-endian float4s.
    #[test]
    fn vector_binary_matches_pgvector() {
        let _ = nucleus_sql::ext::Registry::builtin();
        let v = nucleus_sql::ext::vectors::value(&[1.0, -2.5]);
        let b = binary_value(&v, nucleus_sql::ext::vectors::data_type());
        assert_eq!(hex(&b), "000200003f800000c0200000");
        let ty = type_of_oid(crate::catalog::VECTOR as i32);
        assert_eq!(ty, Some(nucleus_sql::ext::vectors::data_type()));
        assert_eq!(decode_param(&b, 1, ty).unwrap(), v);
        // A count the bytes disagree with, a non-finite component, none.
        for bad in [
            "000300003f800000c0200000",
            "000200003f800000c02000",
            "000100007fc00000",
            "00000000",
            "0002",
        ] {
            let bytes: Vec<u8> = (0..bad.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&bad[i..i + 2], 16).unwrap())
                .collect();
            assert!(decode_param(&bytes, 1, ty).is_err(), "{bad}");
        }
    }

    /// pgvector's binary sparsevec (its `sparsevec_send` /
    /// `sparsevec_recv`): dimensions, non-zero count, an unused int32,
    /// the 0-based positions, the values — big-endian.
    #[test]
    fn sparsevec_binary_matches_pgvector() {
        let _ = nucleus_sql::ext::Registry::builtin();
        let v = nucleus_sql::ext::sparse::Sparse::checked(5, vec![(0, 1.0), (2, -2.5)])
            .unwrap()
            .value();
        let ty = type_of_oid(crate::catalog::SPARSEVEC as i32);
        assert_eq!(ty, Some(nucleus_sql::ext::sparse::data_type()));
        let b = binary_value(&v, ty.unwrap());
        assert_eq!(
            hex(&b),
            "00000005000000020000000000000000000000023f800000c0200000"
        );
        assert_eq!(decode_param(&b, 1, ty).unwrap(), v);
        // Positions out of order are put in order, as the text form does.
        let swapped = "0000000500000002000000000000000200000000c02000003f800000";
        let bytes: Vec<u8> = (0..swapped.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&swapped[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(decode_param(&bytes, 1, ty).unwrap(), v);
        // A count the bytes disagree with, a position past the dimensions,
        // a repeated one, a NaN, no dimensions, too short.
        for bad in [
            "00000005000000030000000000000000000000023f800000c0200000",
            "00000005000000020000000000000000000000053f800000c0200000",
            "00000005000000020000000000000002000000023f800000c0200000",
            "000000050000000100000000000000007fc00000",
            "000000000000000000000000",
            "00000005",
        ] {
            let bytes: Vec<u8> = (0..bad.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&bad[i..i + 2], 16).unwrap())
                .collect();
            assert!(decode_param(&bytes, 1, ty).is_err(), "{bad}");
        }
    }

    #[test]
    fn date_time_binary_matches_postgresql() {
        let iv = nucleus_sql::ext::parse_interval("1 mon 2 days 00:00:03").unwrap();
        assert_eq!(
            hex(&binary_value(&Value::Interval(iv), DataType::Interval)),
            "00000000002dc6c00000000200000001"
        );
        let d = nucleus_sql::ext::parse_date("2024-01-01").unwrap();
        assert_eq!(
            hex(&binary_value(&Value::Date(d), DataType::Date)),
            "0000223e"
        );
        let t = nucleus_sql::ext::parse_timestamp("2000-01-01 00:00:01", false).unwrap();
        assert_eq!(
            hex(&binary_value(&Value::Timestamp(t), DataType::Timestamp)),
            "00000000000f4240"
        );
    }
}
