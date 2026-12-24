// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! nucleus where TCP cannot go (PLAN.md §M16.6b, D19): the nucleus
//! protocol (`ncp`, DOCS §10) carried over WebSocket and over HTTP, for
//! browsers and the serverless and edge runtimes that cannot open a TCP
//! connection.
//!
//! A front end named `web` (`nucleus server --web`, default
//! [`DEFAULT_ADDR`]):
//!
//! - `GET /ncp` with `Upgrade: websocket` (RFC 6455; the subprotocol
//!   `ncp` named when offered) opens a WebSocket whose binary messages
//!   carry `ncp`'s bytes both ways.  The server behind it is the one TCP
//!   clients reach — the same Hello, SCRAM login (no channel binding: a
//!   page cannot see the certificate), roles, budgets and live queries —
//!   with the client's address and the TLS it came over.
//! - `POST /ncp?version=<v>&database=<db>` ([`CONTENT_TYPE`]) is one
//!   request: its body the messages a client sends after logging in, the
//!   reply the server's answers to them, in a session of its own that ends
//!   with the request ([`nucleus_server::Exchange::logged_in`]).
//!   `Authorization` says who sends it: `Basic` (a password — over TLS or
//!   from this machine only) or `Bearer` (a token, when the server takes
//!   them); none on a server that asks for no password.  A refused login
//!   is `401` (`28P01: …` as text), audited and throttled as over TCP.
//! - TLS when the client starts it (the server's certificate, `wss://`,
//!   `https://`).
//! - Nothing rides on the page's origin: the caller is named in each
//!   request (`Authorization`) or inside the protocol, never by a cookie,
//!   so a page of any origin may call (`Access-Control-Allow-Origin: *`,
//!   without credentials), and proves who it is as any client does.  A
//!   `POST` must say [`CONTENT_TYPE`], which a page can send only after a
//!   preflight: a form of another site cannot post to it with a password
//!   the browser remembers.
//! - [`Service`]s at paths of their own beside `/ncp` (GraphQL, REST:
//!   [`Web::with`]), each request answered in a session logged in as its
//!   caller ([`Call::session`]) by the same `Authorization`.  A service
//!   may take a WebSocket at its path too ([`Service::subprotocol`]): a
//!   [`Socket`] whose messages one thread reads and any sends, and the
//!   [`Logins`] of a caller who names itself in a message.

use std::io::{self, BufReader, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nucleus_http_serve::websocket::{self, Message, WebSocket};
use nucleus_http_serve::{Limits, Request, read_request_then, reason};
use nucleus_kv::Kv;
use nucleus_server::transport::{Stream, TLS_HANDSHAKE};
use nucleus_server::{Caller, Config, Credential, Exchange, FrontEnd, TlsInfo};
use nucleus_sql::ext::Session;

/// Where it listens unless told otherwise.
pub const DEFAULT_ADDR: &str = "127.0.0.1:20039";

/// The media type of `ncp` messages over HTTP: a request's body and its
/// reply.
pub const CONTENT_TYPE: &str = "application/vnd.nucleus.ncp";

/// How long a connection may take to send a request, and stay idle
/// between two.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A request's size at most: its head, and a body of messages as large as
/// a WebSocket message may be.
const LIMITS: Limits = Limits {
    head: 16 << 10,
    body: websocket::MAX_MESSAGE,
};

/// The front end `web`: `/ncp`, and the services it was given.
#[derive(Default)]
pub struct Web {
    services: Vec<Arc<dyn Service>>,
}

impl Web {
    /// The front end with `/ncp` alone.
    pub fn new() -> Self {
        Self::default()
    }

    /// With a service at its path, beside `/ncp`.
    pub fn with(mut self, service: Arc<dyn Service>) -> Self {
        self.services.push(service);
        self
    }

    /// The service a path is at: its own path, or below it.
    fn service(&self, path: &str) -> Option<&Arc<dyn Service>> {
        self.services.iter().find(|s| {
            let at = s.path();
            path.strip_prefix(at)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    }
}

/// A service of the front end at a path of its own (`/graphql`): it
/// answers each request there, in a session logged in as its caller.
pub trait Service: Send + Sync {
    /// Where it is: requests at this path and below it are its own.
    fn path(&self) -> &str;

    /// Its name, as the session sees it (`nucleus.front_end`) and the
    /// audit records it: `graphql`.
    fn name(&self) -> &str;

    /// The methods it takes, for a preflight's answer.
    fn methods(&self) -> &str {
        "GET, POST"
    }

    /// The answer to a request.
    fn serve(&self, req: &Request, call: &mut Call<'_>) -> Reply;

    /// The WebSocket subprotocol it speaks at its path
    /// (`graphql-transport-ws`), if it takes WebSockets: an upgrade that
    /// does not offer it is `400`.
    fn subprotocol(&self) -> Option<&str> {
        None
    }

    /// A WebSocket opened at its path, its subprotocol agreed: served
    /// until it ends.
    fn socket(&self, socket: Socket, logins: Logins) -> io::Result<()> {
        let _ = (socket, logins);
        Ok(())
    }
}

/// A WebSocket a service took: its messages read by one thread, sent by
/// any (each whole).  A reader waiting holds nothing: a send goes out
/// meanwhile.
#[derive(Clone)]
pub struct Socket {
    ws: Arc<Mutex<WebSocket<Box<dyn Stream>>>>,
    /// The connection under it (TLS's too): waited on for bytes, made
    /// non-blocking to read what came.
    control: Arc<TcpStream>,
}

/// What a read of a [`Socket`] found.
#[derive(Debug)]
pub enum Received {
    /// A whole message.
    Message(Message),
    /// The other side closed (its close answered) or went.
    Closed,
    /// Nothing within the time given.
    TimedOut,
}

impl Socket {
    fn lock(&self) -> MutexGuard<'_, WebSocket<Box<dyn Stream>>> {
        self.ws.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next message, waiting at most `wait` (`None`: as long as it
    /// takes).  One thread reads.
    pub fn read(&self, wait: Option<Duration>) -> io::Result<Received> {
        let deadline = wait.map(|w| Instant::now() + w);
        loop {
            {
                // What came already, the stream not waited on: non-blocking
                // while the socket is held, so no send sees it so.
                let mut ws = self.lock();
                self.control.set_nonblocking(true)?;
                let read = ws.read_message();
                self.control.set_nonblocking(false)?;
                match read {
                    Ok(Some(m)) => return Ok(Received::Message(m)),
                    Ok(None) => return Ok(Received::Closed),
                    Err(e) if websocket::timed_out(&e) => {}
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                        return Ok(Received::Closed);
                    }
                    Err(e) => return Err(e),
                }
            }
            // Nothing whole yet: bytes waited for, nothing held.
            let left = match deadline {
                None => None,
                Some(d) => match d.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => Some(left),
                    _ => return Ok(Received::TimedOut),
                },
            };
            self.control.set_read_timeout(left)?;
            match self.control.peek(&mut [0u8]) {
                Ok(0) => return Ok(Received::Closed),
                Ok(_) => {}
                Err(e) if websocket::timed_out(&e) => return Ok(Received::TimedOut),
                Err(e) => return Err(e),
            }
        }
    }

    /// Sends a text message.
    pub fn send(&self, text: &str) -> io::Result<()> {
        self.lock().send(true, text.as_bytes())
    }

    /// Sends a text message if `still` holds when its turn comes — checked
    /// with the socket held, so what [`Socket::hold`] changes is seen
    /// before or after it, never between.
    pub fn send_if(&self, text: &str, still: impl FnOnce() -> bool) -> io::Result<bool> {
        let mut ws = self.lock();
        if !still() {
            return Ok(false);
        }
        ws.send(true, text.as_bytes())?;
        Ok(true)
    }

    /// Runs `f` with no message sent meanwhile.
    pub fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let _held = self.lock();
        f()
    }

    /// Closes it: `code` and why.
    pub fn close(&self, code: u16, reason: &str) -> io::Result<()> {
        self.lock().close_because(code, reason)
    }
}

/// The sessions of a WebSocket's caller, who may name itself in a
/// message rather than in the upgrade: each a login with `session_for`'s
/// checks (the throttle, the proof, the role's `LOGIN` and `VALID UNTIL`,
/// the access rules), the first admitted recorded in the audit log, the
/// same again not.
pub struct Logins {
    /// The upgrade request: its `?database=`, `?client=`, `?user=`, and its
    /// `Authorization` if it has one.
    req: Request,
    kv: Arc<dyn Kv>,
    config: Config,
    id: u32,
    from: Context,
    name: String,
    admitted: Mutex<Option<String>>,
    /// The session a request was answered in and gave back
    /// ([`Logins::done`]), with its login: the next request of the same
    /// login logs in on it again (issue #28).
    kept: Mutex<Option<(String, Session)>>,
}

impl Logins {
    /// The logins of a connection another front end serves (gRPC, over
    /// HTTP/2): `req` names what a request leaves unsaid (`?database=`,
    /// `?client=`, `?user=`, its `Authorization`); `peer` and `tls` are
    /// the connection's; `name` the front end's (`nucleus.front_end`).
    pub fn new(
        req: Request,
        kv: Arc<dyn Kv>,
        config: Config,
        id: u32,
        peer: Option<IpAddr>,
        tls: Option<TlsInfo>,
        name: &str,
    ) -> Self {
        Self {
            req,
            kv,
            config,
            id,
            from: Context { peer, tls },
            name: name.into(),
            admitted: Mutex::new(None),
            kept: Mutex::new(None),
        }
    }

    /// A session as `req` names its caller — its `Authorization`,
    /// `?database=`, `?client=`, `?user=` — one of the connection's
    /// requests: the same login again is not recorded again.
    pub fn session_for(&self, req: &Request) -> Result<Session, Reply> {
        let mut admitted = self.admitted.lock().unwrap_or_else(PoisonError::into_inner);
        let (caller, login) = caller(
            req,
            req.header("authorization"),
            &self.from,
            &admitted,
            nucleus_server::PROTOCOL_VERSION,
            &self.name,
        )?;
        let kept = self.kept_for(&login);
        match nucleus_server::session_for_reusing(
            self.kv.clone(),
            &self.config,
            self.id,
            caller,
            kept,
        ) {
            Ok(session) => {
                *admitted = Some(login);
                Ok(session)
            }
            Err(e) => {
                *admitted = None;
                Err(refusal(e.code, &e.message, &self.config))
            }
        }
    }

    /// Gives back the session a request was answered in, for the next
    /// request of the same login to log in on again: its parsed statements
    /// and catalog reads kept ([`nucleus_server::session_for_reusing`]).
    /// Only a session a request is done with; one a stream or subscription
    /// still holds is not given back.
    pub fn done(&self, session: Session) {
        let admitted = self.admitted.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(login) = admitted.as_ref() {
            *self.kept.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((login.clone(), session));
        }
    }

    /// The kept session, if it is `login`'s.
    fn kept_for(&self, login: &str) -> Option<Session> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        match kept.take() {
            Some((l, s)) if l == login => Some(s),
            other => {
                *kept = other;
                None
            }
        }
    }

    /// A session as `authorization` names its caller (`Basic …` or
    /// `Bearer …`, as the header says it) — `None`: the upgrade's own
    /// `Authorization`, if any — or the refusal (its status and
    /// `SQLSTATE: message` as text).
    pub fn session(&self, authorization: Option<&str>) -> Result<Session, Reply> {
        let authorization = authorization.or(self.req.header("authorization"));
        let mut admitted = self.admitted.lock().unwrap_or_else(PoisonError::into_inner);
        let (caller, login) = caller(
            &self.req,
            authorization,
            &self.from,
            &admitted,
            nucleus_server::PROTOCOL_VERSION,
            &self.name,
        )?;
        let kept = self.kept_for(&login);
        match nucleus_server::session_for_reusing(
            self.kv.clone(),
            &self.config,
            self.id,
            caller,
            kept,
        ) {
            Ok(session) => {
                *admitted = Some(login);
                Ok(session)
            }
            Err(e) => Err(refusal(e.code, &e.message, &self.config)),
        }
    }

    /// The caller's address.
    pub fn peer(&self) -> Option<IpAddr> {
        self.from.peer
    }
}

/// What a service needs from the front end to answer a request: its
/// caller's session.
pub struct Call<'a> {
    req: &'a Request,
    kv: &'a Arc<dyn Kv>,
    config: &'a Config,
    id: u32,
    from: &'a Context,
    admitted: &'a mut Option<String>,
    /// The session the connection's last request gave back, with its
    /// login ([`Call::done`]).
    kept: &'a mut Option<(String, Session)>,
    name: &'a str,
}

impl Call<'_> {
    /// A session logged in as the request's caller — named by its
    /// `Authorization` (as at `/ncp`) and `?database=` — or the refusal to
    /// answer with (`401` and how to log in, `403`, `503`).
    pub fn session(&mut self) -> Result<Session, Reply> {
        let (caller, login) = caller(
            self.req,
            self.req.header("authorization"),
            self.from,
            self.admitted,
            nucleus_server::PROTOCOL_VERSION,
            self.name,
        )?;
        // The connection's last session, if it was this login's: logged
        // in on again, every check made again (issue #28).
        let kept = match self.kept.take() {
            Some((l, s)) if l == login => Some(s),
            _ => None,
        };
        match nucleus_server::session_for_reusing(
            self.kv.clone(),
            self.config,
            self.id,
            caller,
            kept,
        ) {
            Ok(session) => {
                *self.admitted = Some(login);
                Ok(session)
            }
            Err(e) => {
                *self.admitted = None;
                Err(refusal(e.code, &e.message, self.config))
            }
        }
    }

    /// Gives back the session the request was answered in, for the
    /// connection's next request of the same login to log in on again:
    /// what it parsed and read of the catalog kept.  Only a session the
    /// request is done with — not one a streamed answer still holds.
    pub fn done(&mut self, session: Session) {
        if let Some(login) = self.admitted.as_ref() {
            *self.kept = Some((login.clone(), session));
        }
    }

    /// The caller's address.
    pub fn peer(&self) -> Option<IpAddr> {
        self.from.peer
    }
}

/// A service's answer.
pub struct Reply {
    /// Its status: `200`.
    pub status: u16,
    /// Its media type.
    pub content_type: String,
    /// More headers, each `Name: value`.
    pub headers: Vec<String>,
    /// Its body.
    pub body: Vec<u8>,
    /// A body written as it comes instead ([`Reply::streamed`]).
    pub stream: Option<Writer>,
}

/// What writes a streamed answer's body, until it returns (its end, or a
/// write that failed: the client gone, or not reading for
/// [`STREAM_WRITE_TIMEOUT`]).
pub type Writer = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()>>;

/// How long a streamed answer's write may wait for the client to read.
pub const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reply")
            .field("status", &self.status)
            .field("content_type", &self.content_type)
            .field("headers", &self.headers)
            .field("body", &self.body.len())
            .field("stream", &self.stream.is_some())
            .finish()
    }
}

impl Reply {
    /// An answer of this media type.
    pub fn new(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            headers: Vec::new(),
            body,
            stream: None,
        }
    }

    /// An answer whose body `writer` writes as it comes (server-sent
    /// events): no length, the connection closed at its end.
    pub fn streamed(status: u16, content_type: &str, writer: Writer) -> Self {
        Self {
            stream: Some(writer),
            ..Self::new(status, content_type, Vec::new())
        }
    }

    /// A plain-text answer (a line).
    pub fn text(status: u16, text: &str) -> Self {
        let mut body = text.as_bytes().to_vec();
        body.push(b'\n');
        Self::new(status, "text/plain; charset=utf-8", body)
    }

    /// A JSON answer.
    pub fn json(status: u16, body: Vec<u8>) -> Self {
        Self::new(status, "application/json", body)
    }

    /// With one more header.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push(format!("{name}: {value}"));
        self
    }
}

impl FrontEnd for Web {
    fn name(&self) -> &str {
        "web"
    }

    fn default_addr(&self) -> String {
        DEFAULT_ADDR.into()
    }

    fn handle(
        &self,
        stream: TcpStream,
        kv: Arc<dyn Kv>,
        config: &Config,
        id: u32,
    ) -> io::Result<()> {
        let peer = stream.peer_addr().ok().map(|a| a.ip());
        // Kept to lift the request's time limit once a WebSocket is open.
        let control = stream.try_clone()?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        // TLS's handshake and each request's head within REQUEST_TIMEOUT
        // as a whole, or the connection is shut down: a byte at a time
        // outlasts the read timeout (PLAN.md bug hunt 6).
        let mut head_deadline = Some(nucleus_server::LoginDeadline::start(
            &control,
            Some(REQUEST_TIMEOUT),
        ));
        let mut first = [0u8; 1];
        if stream.peek(&mut first)? == 0 {
            return Ok(());
        }
        let (stream, tls): (Box<dyn Stream>, Option<TlsInfo>) = if first[0] == TLS_HANDSHAKE {
            let Some(t) = &config.tls else {
                // A TLS hello to a server without a certificate: nothing
                // to answer it with.
                return Ok(());
            };
            let secured = t.accept(stream)?;
            (secured.stream, Some(secured.info))
        } else {
            (Box::new(stream), None)
        };
        let mut r = BufReader::new(stream);
        // The login this connection's requests made, once admitted: the
        // same again is not recorded again in the audit log.
        let mut admitted = None;
        // The session its last request gave back, with its login.
        let mut kept = None;
        loop {
            if head_deadline.is_none() {
                head_deadline = Some(nucleus_server::LoginDeadline::start(
                    &control,
                    Some(REQUEST_TIMEOUT),
                ));
            }
            let read = read_request_then(&mut r, LIMITS, || head_deadline = None);
            head_deadline = None;
            let req = match read {
                Ok(Some(req)) => req,
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    return answer(r.get_mut(), 400, &e.to_string(), false);
                }
                // An idle connection timed out, or went.
                Err(_) => return Ok(()),
            };
            let keep = req.keep_alive();
            let w = r.get_mut();
            match (req.method.as_str(), req.path()) {
                ("GET", "/ncp") if websocket::is_upgrade(&req) => {
                    let prefix = r.buffer().to_vec();
                    let mut stream = r.into_inner();
                    websocket::accept(&req, &mut stream, Some("ncp"))?;
                    control.set_read_timeout(None)?;
                    let ws = WebSocket::server(stream, prefix);
                    return nucleus_server::handle_native_carried_over(
                        Box::new(ws),
                        kv,
                        config,
                        id,
                        peer,
                        tls,
                        Some(Arc::new(control)),
                    );
                }
                ("POST", "/ncp") => {
                    let from = Context {
                        peer,
                        tls: tls.clone(),
                    };
                    request(&req, w, &kv, config, id, &from, &mut admitted, keep)?;
                }
                ("OPTIONS", "/ncp") => preflight(w, "POST", keep)?,
                ("GET", "/ncp") => answer(
                    w,
                    426,
                    "/ncp speaks the nucleus protocol: over a WebSocket (GET with Upgrade: \
                     websocket) or a request at a time (POST)",
                    keep,
                )?,
                (_, "/ncp") => answer(w, 405, "/ncp takes GET (a WebSocket) and POST", keep)?,
                ("GET", path)
                    if websocket::is_upgrade(&req)
                        && self
                            .service(path)
                            .is_some_and(|s| s.subprotocol().is_some()) =>
                {
                    let s = Arc::clone(self.service(path).expect("a service"));
                    let protocol = s.subprotocol().expect("a subprotocol");
                    if !websocket::protocols(&req).iter().any(|p| p == protocol) {
                        let text = format!(
                            "{path} speaks the WebSocket subprotocol {protocol}: offer it \
                             (Sec-WebSocket-Protocol)"
                        );
                        answer(w, 400, &text, keep)?;
                    } else {
                        let prefix = r.buffer().to_vec();
                        let mut stream = r.into_inner();
                        websocket::accept(&req, &mut stream, Some(protocol))?;
                        control.set_read_timeout(None)?;
                        let socket = Socket {
                            ws: Arc::new(Mutex::new(WebSocket::server(stream, prefix))),
                            control: Arc::new(control),
                        };
                        let logins = Logins {
                            req,
                            kv,
                            config: config.clone(),
                            id,
                            from: Context { peer, tls },
                            name: s.name().into(),
                            admitted: Mutex::new(None),
                            kept: Mutex::new(None),
                        };
                        return s.socket(socket, logins);
                    }
                }
                (method, path) => match self.service(path) {
                    Some(s) if method == "OPTIONS" => preflight(w, s.methods(), keep)?,
                    Some(s) => {
                        let from = Context {
                            peer,
                            tls: tls.clone(),
                        };
                        let mut call = Call {
                            req: &req,
                            kv: &kv,
                            config,
                            id,
                            from: &from,
                            admitted: &mut admitted,
                            kept: &mut kept,
                            name: s.name(),
                        };
                        let mut reply = s.serve(&req, &mut call);
                        if let Some(writer) = reply.stream.take() {
                            // Written as it comes, until its end: a client
                            // that stops reading ends it.
                            control.set_write_timeout(Some(STREAM_WRITE_TIMEOUT))?;
                            head(w, &reply, None, false)?;
                            w.flush()?;
                            let _ = writer(w);
                            return Ok(());
                        }
                        send(w, &reply, keep)?;
                    }
                    None => answer(w, 404, &self.not_found(), keep)?,
                },
            }
            if !keep {
                return Ok(());
            }
        }
    }
}

impl Web {
    /// What a request for no path here is told.
    fn not_found(&self) -> String {
        let mut text =
            String::from("not found: /ncp is the nucleus protocol over a WebSocket or HTTP");
        for s in &self.services {
            text.push_str(&format!("; {} is {}", s.path(), s.name()));
        }
        text
    }
}

/// Where a request came from.
struct Context {
    peer: Option<IpAddr>,
    tls: Option<TlsInfo>,
}

/// `POST /ncp`: one request's messages run in a session logged in for it.
/// `admitted`: the login this connection made last, admitted and recorded.
#[allow(clippy::too_many_arguments)]
fn request(
    req: &Request,
    w: &mut dyn Stream,
    kv: &Arc<dyn Kv>,
    config: &Config,
    id: u32,
    from: &Context,
    admitted: &mut Option<String>,
    keep: bool,
) -> io::Result<()> {
    let media = req.header("content-type").unwrap_or_default();
    if !media
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case(CONTENT_TYPE))
    {
        let text = format!("a request to /ncp is {CONTENT_TYPE}: ncp's messages");
        return answer(w, 415, &text, keep);
    }
    let Some(version) = req.param("version").and_then(|v| v.parse::<u16>().ok()) else {
        return answer(
            w,
            400,
            "say the protocol version the messages are in: /ncp?version=<n>",
            keep,
        );
    };
    let auth = req.header("authorization");
    let (caller, login) = match caller(req, auth, from, admitted, version, "ncp") {
        Ok(c) => c,
        Err(reply) => return send(w, &reply, keep),
    };
    let mut exchange = match Exchange::logged_in(kv.clone(), config.clone(), id, caller) {
        Ok(e) => {
            *admitted = Some(login);
            e
        }
        Err(e) => {
            *admitted = None;
            return send(w, &refusal(e.code, &e.message, config), keep);
        }
    };
    let out = exchange.feed(&req.body);
    let version = exchange.version().unwrap_or(version);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {CONTENT_TYPE}\r\nContent-Length: {}\r\n\
         Nucleus-Protocol: {version}\r\n{}{}\r\n",
        out.len(),
        COMMON,
        connection(keep),
    );
    w.write_all(head.as_bytes())?;
    w.write_all(&out)?;
    w.flush()
}

/// The caller a request names (`authorization`, `?database=`,
/// `?client=`), to the front end `front_end`, and the login it makes: the
/// same as the connection's last admitted one is not recorded again.
fn caller(
    req: &Request,
    authorization: Option<&str>,
    from: &Context,
    admitted: &Option<String>,
    version: u16,
    front_end: &str,
) -> Result<(Caller, String), Reply> {
    let (user, credential) = credential(req, authorization).map_err(|why| Reply::text(400, why))?;
    let database = req.param("database").unwrap_or_else(|| "nucleus".into());
    // Who, with what proof, to what: the same as before on this connection
    // is the same login.
    let login = format!(
        "{user}\0{database}\0{front_end}\0{}",
        authorization.unwrap_or_default()
    );
    let caller = Caller {
        user,
        database,
        version,
        client: req.param("client").unwrap_or_else(|| "http".into()),
        credential,
        peer: from.peer,
        tls: from.tls.clone(),
        recorded: admitted.as_deref() == Some(login.as_str()),
        front_end: front_end.into(),
    };
    Ok((caller, login))
}

/// Who a request names, and its proof: `Authorization: Basic` (the user
/// and a password) or `Bearer` (a token; the user is `?user=`, for the
/// throttle and the audit — the token names its own); none: `?user=`, or
/// `nucleus`.
fn credential(
    req: &Request,
    authorization: Option<&str>,
) -> Result<(String, Credential), &'static str> {
    let named = || req.param("user").unwrap_or_else(|| "nucleus".into());
    let Some(auth) = authorization else {
        return Ok((named(), Credential::Nothing));
    };
    let (scheme, rest) = auth.split_once(' ').unwrap_or((auth, ""));
    if scheme.eq_ignore_ascii_case("basic") {
        let pair = nucleus_crypto::base64_decode(rest.trim())
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or("a malformed Basic authorization")?;
        let (user, password) = pair
            .split_once(':')
            .ok_or("a malformed Basic authorization")?;
        Ok((user.into(), Credential::Password(password.into())))
    } else if scheme.eq_ignore_ascii_case("bearer") {
        Ok((named(), Credential::Bearer(rest.trim().into())))
    } else {
        Err("Authorization is Basic or Bearer")
    }
}

/// The headers every answer at `/ncp` carries: a page of any origin may
/// read it (without credentials: the caller is named in the request).
const COMMON: &str = "Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
     Access-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Nucleus-Protocol, Content-Range\r\n";

fn connection(keep: bool) -> &'static str {
    if keep {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    }
}

/// The answer to a page's preflight (`OPTIONS`) before its request.
fn preflight(w: &mut dyn Stream, methods: &str, keep: bool) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 204 No Content\r\n{COMMON}Access-Control-Allow-Methods: {methods}\r\n\
         Access-Control-Allow-Headers: Authorization, Content-Type, Accept, Prefer, Range, \
         MCP-Protocol-Version\r\n\
         Access-Control-Max-Age: 86400\r\n{}\r\n",
        connection(keep)
    );
    w.write_all(head.as_bytes())?;
    w.flush()
}

/// A refused login (its SQLSTATE and message): who to be, and how to say
/// it.
fn refusal(code: &str, message: &str, config: &Config) -> Reply {
    let status = match code {
        c if c.starts_with("28") => 401,
        "08P01" => 400,
        c if c.starts_with("53") => 503,
        _ => 403,
    };
    let reply = Reply::text(status, &format!("{code}: {message}"));
    if status != 401 {
        reply
    } else if config.bearer.is_some() {
        reply
            .header(
                "WWW-Authenticate",
                "Basic realm=\"nucleus\", charset=\"UTF-8\"",
            )
            .header("WWW-Authenticate", "Bearer realm=\"nucleus\"")
    } else {
        reply.header(
            "WWW-Authenticate",
            "Basic realm=\"nucleus\", charset=\"UTF-8\"",
        )
    }
}

/// A plain-text answer.
fn answer(w: &mut dyn Stream, status: u16, text: &str, keep: bool) -> io::Result<()> {
    let reply = Reply::text(status, text);
    let reply = match status {
        426 => reply.header("Upgrade", "websocket"),
        405 => reply.header("Allow", "GET, POST, OPTIONS"),
        _ => reply,
    };
    send(w, &reply, keep)
}

/// An answer written.
fn send(w: &mut dyn Stream, reply: &Reply, keep: bool) -> io::Result<()> {
    head(w, reply, Some(reply.body.len()), keep)?;
    w.write_all(&reply.body)?;
    w.flush()
}

/// An answer's head: its length if known (else the body ends with the
/// connection).
fn head(w: &mut dyn Stream, reply: &Reply, length: Option<usize>, keep: bool) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n{COMMON}",
        reply.status,
        reason(reply.status),
        reply.content_type,
    );
    if let Some(n) = length {
        head.push_str(&format!("Content-Length: {n}\r\n"));
    }
    for h in &reply.headers {
        head.push_str(h);
        head.push_str("\r\n");
    }
    head.push_str(connection(keep));
    head.push_str("\r\n");
    w.write_all(head.as_bytes())
}
