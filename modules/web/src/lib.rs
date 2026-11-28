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

use std::io::{self, BufReader};
use std::net::{IpAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_http_serve::{Limits, Request, read_request, reason};
use nucleus_kv::Kv;
use nucleus_server::transport::{Stream, TLS_HANDSHAKE};
use nucleus_server::{Caller, Config, Credential, Exchange, FrontEnd, TlsInfo};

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

/// The front end `web`.
pub struct Web;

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
        loop {
            let req = match read_request(&mut r, LIMITS) {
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
                    return nucleus_server::handle_native_carried(
                        Box::new(ws),
                        kv,
                        config,
                        id,
                        peer,
                        tls,
                    );
                }
                ("POST", "/ncp") => {
                    let from = Context {
                        peer,
                        tls: tls.clone(),
                    };
                    request(&req, w, &kv, config, id, from, &mut admitted, keep)?;
                }
                ("OPTIONS", "/ncp") => preflight(w, keep)?,
                ("GET", "/ncp") => answer(
                    w,
                    426,
                    "/ncp speaks the nucleus protocol: over a WebSocket (GET with Upgrade: \
                     websocket) or a request at a time (POST)",
                    keep,
                )?,
                (_, "/ncp") => answer(w, 405, "/ncp takes GET (a WebSocket) and POST", keep)?,
                _ => answer(
                    w,
                    404,
                    "not found: /ncp is the nucleus protocol over a WebSocket or HTTP",
                    keep,
                )?,
            }
            if !keep {
                return Ok(());
            }
        }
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
    from: Context,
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
    let (user, credential) = match credential(req) {
        Ok(c) => c,
        Err(why) => return answer(w, 400, why, keep),
    };
    let database = req.param("database").unwrap_or_else(|| "nucleus".into());
    // Who, with what proof, to what: the same as before on this connection
    // is the same login.
    let login = format!(
        "{user}\0{database}\0{}",
        req.header("authorization").unwrap_or_default()
    );
    let caller = Caller {
        user,
        database,
        version,
        client: req.param("client").unwrap_or_else(|| "http".into()),
        credential,
        peer: from.peer,
        tls: from.tls,
        recorded: admitted.as_deref() == Some(login.as_str()),
    };
    let mut exchange = match Exchange::logged_in(kv.clone(), config.clone(), id, caller) {
        Ok(e) => {
            *admitted = Some(login);
            e
        }
        Err(e) => {
            *admitted = None;
            let status = match e.code {
                c if c.starts_with("28") => 401,
                "08P01" => 400,
                c if c.starts_with("53") => 503,
                _ => 403,
            };
            return refusal(
                w,
                status,
                &format!("{}: {}", e.code, e.message),
                config,
                keep,
            );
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

/// Who a request names, and its proof: `Authorization: Basic` (the user
/// and a password) or `Bearer` (a token; the user is `?user=`, for the
/// throttle and the audit — the token names its own); none: `?user=`, or
/// `nucleus`.
fn credential(req: &Request) -> Result<(String, Credential), &'static str> {
    let named = || req.param("user").unwrap_or_else(|| "nucleus".into());
    let Some(auth) = req.header("authorization") else {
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
     Access-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Nucleus-Protocol\r\n";

fn connection(keep: bool) -> &'static str {
    if keep {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    }
}

/// The answer to a page's preflight (`OPTIONS`) before its `POST`.
fn preflight(w: &mut dyn Stream, keep: bool) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 204 No Content\r\n{COMMON}Access-Control-Allow-Methods: POST\r\n\
         Access-Control-Allow-Headers: Authorization, Content-Type\r\n\
         Access-Control-Max-Age: 86400\r\n{}\r\n",
        connection(keep)
    );
    w.write_all(head.as_bytes())?;
    w.flush()
}

/// A refused login: who to be, and how to say it.
fn refusal(
    w: &mut dyn Stream,
    status: u16,
    text: &str,
    config: &Config,
    keep: bool,
) -> io::Result<()> {
    let challenge = if status != 401 {
        String::new()
    } else if config.bearer.is_some() {
        "WWW-Authenticate: Basic realm=\"nucleus\", charset=\"UTF-8\"\r\n\
         WWW-Authenticate: Bearer realm=\"nucleus\"\r\n"
            .into()
    } else {
        "WWW-Authenticate: Basic realm=\"nucleus\", charset=\"UTF-8\"\r\n".into()
    };
    reply(w, status, text, &challenge, keep)
}

/// A plain-text answer.
fn answer(w: &mut dyn Stream, status: u16, text: &str, keep: bool) -> io::Result<()> {
    let extra = match status {
        426 => "Upgrade: websocket\r\n",
        405 => "Allow: GET, POST, OPTIONS\r\n",
        _ => "",
    };
    reply(w, status, text, extra, keep)
}

fn reply(w: &mut dyn Stream, status: u16, text: &str, extra: &str, keep: bool) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n{COMMON}{extra}{}\r\n",
        reason(status),
        text.len() + 1,
        connection(keep),
    );
    w.write_all(head.as_bytes())?;
    w.write_all(text.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}
