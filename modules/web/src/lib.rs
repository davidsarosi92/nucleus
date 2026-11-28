//! nucleus where TCP cannot go (PLAN.md §M16.6b, D19): the nucleus
//! protocol (`ncp`, DOCS §10) carried over WebSocket, for browsers and the
//! serverless and edge runtimes that cannot open a TCP connection.
//!
//! A front end named `web` (`nucleus server --front-end web`, default
//! [`DEFAULT_ADDR`]):
//!
//! - `GET /ncp` with `Upgrade: websocket` (RFC 6455; the subprotocol
//!   `ncp` named when offered) opens a WebSocket whose binary messages
//!   carry `ncp`'s bytes both ways.  The server behind it is the one TCP
//!   clients reach — the same Hello, SCRAM login (no channel binding: a
//!   page cannot see the certificate), roles, budgets and live queries —
//!   with the client's address and the TLS it came over.
//! - TLS when the client starts it (the server's certificate, `wss://`).
//! - Nothing rides on the page's origin: the login is inside the
//!   protocol, never a cookie, so a page of any origin may connect, and
//!   proves who it is as any client does.

use std::io::{self, BufReader, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use nucleus_http_serve::websocket::{self, WebSocket};
use nucleus_http_serve::{Limits, read_request, reason};
use nucleus_kv::Kv;
use nucleus_server::transport::{Stream, TLS_HANDSHAKE};
use nucleus_server::{Config, FrontEnd, TlsInfo};

/// Where it listens unless told otherwise.
pub const DEFAULT_ADDR: &str = "127.0.0.1:20039";

/// How long a connection may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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
        let (mut stream, tls): (Box<dyn Stream>, Option<TlsInfo>) = if first[0] == TLS_HANDSHAKE {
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
        let (req, prefix) = {
            let mut r = BufReader::new(&mut stream);
            let req = match read_request(&mut r, Limits::default()) {
                Ok(Some(req)) => req,
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    drop(r);
                    return answer(&mut stream, 400, &e.to_string());
                }
                Err(e) => return Err(e),
            };
            let prefix = r.buffer().to_vec();
            (req, prefix)
        };
        match req.path() {
            "/ncp" if websocket::is_upgrade(&req) => {
                websocket::accept(&req, &mut stream, Some("ncp"))?;
                control.set_read_timeout(None)?;
                let ws = WebSocket::server(stream, prefix);
                nucleus_server::handle_native_carried(Box::new(ws), kv, config, id, peer, tls)
            }
            "/ncp" => answer(
                &mut stream,
                426,
                "/ncp speaks the nucleus protocol over a WebSocket: GET it with Upgrade: websocket",
            ),
            _ => answer(
                &mut stream,
                404,
                "not found: /ncp is the nucleus protocol over a WebSocket",
            ),
        }
    }
}

/// A plain-text answer, the connection closed after it.
fn answer(w: &mut impl Write, status: u16, text: &str) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n\
         Connection: close\r\n",
        reason(status),
        text.len() + 1,
    );
    if status == 426 {
        head.push_str("Upgrade: websocket\r\n");
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.write_all(text.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}
