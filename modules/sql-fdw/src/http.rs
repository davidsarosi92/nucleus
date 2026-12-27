// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The links of systems spoken to over HTTP: their requests on a
//! connection made as the [`Target`] says, kept from one to the next.

use std::time::{Duration, Instant};

use nucleus_client::Step;
use nucleus_http::{Io, Kept, Stream};
use nucleus_sql::ext::{Error, Result};

use crate::link::{Encrypt, Target};

/// A connection idle for longer is not used again: the server may be
/// closing it, and a request lost so may have been done or not.
const IDLE: Duration = Duration::from_secs(2);

/// Requests to one server.
pub struct Http {
    to: Target,
    kept: Option<(Kept, Instant)>,
}

fn failed(e: &nucleus_http::Error) -> Error {
    Error::with_state("08006", e.message.clone())
}

impl Http {
    /// To `to`; connected with the first request.
    pub fn new(to: Target) -> Http {
        Http { to, kept: None }
    }

    /// The server.
    pub fn target(&self) -> &Target {
        &self.to
    }

    /// Whether what goes over it is encrypted.  (HTTP offers nothing on a
    /// plain port: to this machine, nothing said, it is not.)
    pub fn encrypted(&self) -> bool {
        matches!(self.to.encrypt, Encrypt::Must(_))
    }

    fn connection(&mut self) -> Result<Kept> {
        if let Some((k, since)) = self.kept.take()
            && since.elapsed() < IDLE
        {
            return Ok(k);
        }
        let to = &self.to;
        let tcp = to.tcp()?;
        let waits = tcp.try_clone().map_err(|e| to.failed(&e))?;
        let io: Box<dyn Io> = match &to.encrypt {
            Encrypt::Must(tls) => Box::new(to.encrypted(tcp, &**tls)?.stream),
            Encrypt::No | Encrypt::IfOffered(_) => Box::new(tcp),
        };
        waits
            .set_read_timeout(Some(to.read_timeout))
            .map_err(|e| to.failed(&e))?;
        to.progress.at(Step::Protocol);
        let host = match to.host.contains(':') && !to.host.starts_with('[') {
            true => format!("[{}]", to.host),
            false => to.host.clone(),
        };
        Ok(Kept::over(io, &format!("{host}:{}", to.port), "nucleus"))
    }

    /// Sends a request; the answer's body is still to read, and given back
    /// to [`done`](Self::done).
    pub fn send(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: u64,
    ) -> Result<Stream> {
        let again = self.kept.is_some() && matches!(method, "GET" | "DELETE");
        match self.connection()?.send(method, path, headers, body, limit) {
            // (Closed there meanwhile; and asked twice is as good as once.)
            Err(e) if e.transient && again => {
                self.connection()?.send(method, path, headers, body, limit)
            }
            r => r,
        }
        .map_err(|e| failed(&e))
    }

    /// Keeps the connection of an answer read to its end.
    pub fn done(&mut self, s: Stream) {
        self.kept = s.again().map(|k| (k, Instant::now()));
    }

    /// The whole body of `s`, its connection kept.
    pub fn body(&mut self, mut s: Stream) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        s.chunks(&mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .map_err(|e| failed(&e))?;
        self.done(s);
        Ok(out)
    }
}
