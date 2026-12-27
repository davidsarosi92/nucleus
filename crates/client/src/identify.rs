// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! What a server is, asked without a login (DOCS.md §10, "What a server
//! is").

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub use nucleus_wire::identify::Identity;
use nucleus_wire::{frame, identify::MOST, kind};

use crate::{Error, PROTOCOL_VERSION};

/// What answered at an address.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Found {
    /// A nucleus server, and what it says of itself.
    Nucleus(Identity),
    /// A nucleus server from before 0.5.0, which says no more without a
    /// login.
    Older,
}

/// Asks `host:port` what it is: no login, nothing sent but the question.
/// Each of the name's addresses in turn, `timeout` for all of it.  An
/// error: nobody there, or something that is not nucleus.
pub fn identify(host: &str, port: u16, timeout: Duration) -> Result<Found, Error> {
    let end = Instant::now() + timeout;
    let left = || {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::from(io::ErrorKind::TimedOut))
        } else {
            Ok(left)
        }
    };
    let mut last = io::Error::other(format!("cannot resolve {host}"));
    for addr in (host, port).to_socket_addrs()? {
        let mut stream = match left().and_then(|t| TcpStream::connect_timeout(&addr, t)) {
            Ok(s) => s,
            Err(e) => {
                last = e;
                continue;
            }
        };
        stream.set_write_timeout(Some(left()?))?;
        stream.write_all(&frame(kind::IDENTIFY, &PROTOCOL_VERSION.to_le_bytes()))?;
        let stranger = || Error::Protocol(format!("{host}:{port} is not a nucleus server"));
        // (One that hangs up at a message it does not know is not either.)
        let hung_up = |e: io::Error| match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => stranger(),
            _ => Error::Io(e),
        };
        let mut head = [0; 5];
        read(&mut stream, &mut head, &left).map_err(hung_up)?;
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        if !matches!(head[0], kind::IDENTIFY | kind::ERROR) || len > MOST {
            return Err(stranger());
        }
        let mut body = vec![0; len as usize];
        read(&mut stream, &mut body, &left).map_err(hung_up)?;
        if head[0] == kind::IDENTIFY {
            return nucleus_wire::identify::decode(&body)
                .map(Found::Nucleus)
                .map_err(|_| stranger());
        }
        // One from before: it wanted Hello.
        let code = nucleus_wire::Reader::new(&body).str();
        return match code {
            Ok(c) if c == "08P01" => Ok(Found::Older),
            _ => Err(stranger()),
        };
    }
    Err(last.into())
}

/// Fills `buf`, however slowly it comes, within the time left.
fn read(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    left: &dyn Fn() -> io::Result<Duration>,
) -> io::Result<()> {
    while !buf.is_empty() {
        stream.set_read_timeout(Some(left()?.max(Duration::from_millis(1))))?;
        match stream.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
