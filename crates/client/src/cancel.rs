// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! Giving up a statement while it runs ([`CancelToken`], protocol version
//! 17): from another thread, over a connection of its own — the
//! statement's is busy with it.

use std::io::{self, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use nucleus_wire::cancel::{Cancel, SECRET};

use crate::{Client, Config, Error, Input, PROTOCOL_VERSION, Stream, frame, read_frame};

/// The longest a cancellation waits for its answer, when the
/// configuration sets no time itself.
const ANSWER: Duration = Duration::from_secs(10);

/// What makes another connection to a client's database.
pub(crate) type Dial = dyn Fn() -> io::Result<Box<dyn Stream>> + Send + Sync;

/// Where a client's server is, for a second connection to it.
#[derive(Clone)]
pub(crate) enum At {
    /// Asked of the caller ([`Client::over_dialed`]).
    Dial(Arc<Dial>),
    /// The address the client reached (not its name, which may lead to
    /// another server next time).
    Tcp(SocketAddr),
    /// A Unix socket's path.
    #[cfg(unix)]
    Unix(String),
}

/// Gives up one statement of a [`Client`], from any thread
/// ([`Client::cancel_token`]).
///
/// It names that statement alone, by its number in the session: used late,
/// once the statement has ended, it stops nothing — never the one after
/// it; used early, the statement ends as soon as it starts.
#[derive(Clone)]
pub struct CancelToken {
    at: At,
    config: Config,
    session: u32,
    secret: [u8; SECRET],
    request: u64,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Not its secret.)
        f.debug_struct("CancelToken")
            .field("session", &self.session)
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl CancelToken {
    /// Asks the server to stop the statement: `true` if it was still to be
    /// answered — it then ends with `57014`, unless it finishes first —,
    /// `false` if there was nothing left to stop.  The session goes on
    /// either way (a transaction block the statement was in has failed, as
    /// after any error).
    pub fn cancel(&self) -> Result<bool, Error> {
        let wait = self
            .config
            .hello_timeout
            .or(self.config.read_timeout)
            .unwrap_or(ANSWER)
            .max(Duration::from_millis(1));
        let stream: Box<dyn Stream> = match &self.at {
            At::Dial(dial) => dial()?,
            At::Tcp(addr) => {
                let s = TcpStream::connect_timeout(addr, self.config.connect_timeout)?;
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(wait))?;
                match &self.config.tls {
                    Some(tls) => tls.connect(s, &self.config.host)?.stream,
                    None => Box::new(s),
                }
            }
            #[cfg(unix)]
            At::Unix(path) => {
                let s = std::os::unix::net::UnixStream::connect(path)?;
                s.set_read_timeout(Some(wait))?;
                Box::new(s)
            }
        };
        let mut conn = BufReader::new(stream);
        let body = nucleus_wire::cancel::body(&Cancel {
            version: PROTOCOL_VERSION,
            session: self.session,
            secret: self.secret,
            request: self.request,
        });
        conn.get_mut()
            .write_all(&frame(nucleus_wire::kind::CANCEL, &body))?;
        conn.get_mut().flush()?;
        let (kind, body) = read_frame(&mut conn)?;
        let mut b = Input::new(&body);
        match kind {
            b'K' => Ok(b.tag()?.1 != 0),
            b'E' => Err(Error::Server(b.server_error()?)),
            k => Err(Error::Protocol(format!(
                "a cancellation answered {:?}",
                k as char
            ))),
        }
    }
}

impl Client {
    /// What gives up the *next* statement sent on this connection (the
    /// next [`query`](Client::query), [`cursor`](Client::cursor),
    /// document request or stream wait), from another thread while it
    /// runs.  Taken before the statement, so that it can name it: one
    /// token for one statement.  Of a call that sends several
    /// ([`pipeline`](Client::pipeline)), it names the first.
    ///
    /// `None` where there is no way to: a server older than protocol
    /// version 17, or a connection made over a stream of the caller's
    /// ([`Client::over`]; [`Client::over_dialed`] has one).
    pub fn cancel_token(&self) -> Option<CancelToken> {
        let mut config = self.config.clone();
        if let Some((host, _)) = &self.server_at {
            // (The name its certificate is checked against.)
            config.host.clone_from(host);
        }
        // (What it logs in with is not a cancellation's business.)
        config.password = None;
        config.token = None;
        Some(CancelToken {
            at: self.at.clone()?,
            config,
            session: self.session,
            secret: self.secret?,
            request: self.requests + 1,
        })
    }
}
