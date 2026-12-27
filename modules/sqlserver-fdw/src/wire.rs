// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The bytes of the Tabular Data Stream: its packets, and its tokens'
//! fields, as Microsoft's [MS-TDS] describes them.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

use nucleus_client::Stream;
use nucleus_sql::ext::{Error, Result};

/// The packets' types.
pub const BATCH: u8 = 0x01;
pub const RESPONSE: u8 = 0x04;
pub const ATTENTION: u8 = 0x06;
pub const LOGIN: u8 = 0x10;
pub const PRELOGIN: u8 = 0x12;

/// A packet's header.
pub const HEADER: usize = 8;
/// The last packet of a message.
const LAST: u8 = 1;

/// An answer that is not of the protocol.
pub fn malformed() -> Error {
    Error::with_state("08P01", "SQL Server: an answer that is not of its protocol")
}

/// `payload` in packets of `kind`, of `size` bytes at most.
pub fn packets(kind: u8, payload: &[u8], size: usize) -> Vec<u8> {
    let most = size - HEADER;
    let n = payload.len().div_ceil(most).max(1);
    let mut out = Vec::with_capacity(payload.len() + n * HEADER);
    for i in 0..n {
        let part = &payload[i * most..payload.len().min((i + 1) * most)];
        out.push(kind);
        out.push(if i + 1 == n { LAST } else { 0 });
        out.extend_from_slice(&((part.len() + HEADER) as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0, (i + 1) as u8, 0]);
        out.extend_from_slice(part);
    }
    out
}

/// A packet's header: its type, whether it is the last, its payload's
/// length.
pub fn header(h: [u8; HEADER]) -> io::Result<(u8, bool, usize)> {
    let length = usize::from(u16::from_be_bytes([h[2], h[3]]));
    let n = length.checked_sub(HEADER).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a packet shorter than its header",
        )
    })?;
    Ok((h[0], h[1] & LAST != 0, n))
}

/// The stream a TLS handshake is made on before TDS 8.0: its messages in
/// `PRELOGIN` packets; once [`Hello::over`] is said, as they are.
pub struct Hello(Arc<Mutex<Inner>>);

struct Inner {
    stream: Box<dyn Stream>,
    /// Said, not yet sent.
    out: Vec<u8>,
    /// Bytes left of the packet being read.
    left: usize,
    over: bool,
}

impl Inner {
    fn send(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            let out = std::mem::take(&mut self.out);
            self.stream.write_all(&packets(PRELOGIN, &out, 4096))?;
        }
        self.stream.flush()
    }
}

/// Says that the handshake is over.
pub struct Over(Arc<Mutex<Inner>>);

impl Hello {
    /// Over `stream`.
    pub fn new(stream: Box<dyn Stream>) -> (Hello, Over) {
        let inner = Arc::new(Mutex::new(Inner {
            stream,
            out: Vec::new(),
            left: 0,
            over: false,
        }));
        (Hello(Arc::clone(&inner)), Over(inner))
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Over {
    /// What comes next is not in packets of the handshake's.
    pub fn over(self) -> io::Result<()> {
        let mut i = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        i.send()?;
        i.over = true;
        Ok(())
    }
}

impl Read for Hello {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let mut i = self.inner();
        if i.over {
            return i.stream.read(b);
        }
        i.send()?;
        while i.left == 0 {
            let mut h = [0; HEADER];
            i.stream.read_exact(&mut h)?;
            let (kind, _, n) = header(h)?;
            if !matches!(kind, PRELOGIN | RESPONSE) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a packet of the handshake's",
                ));
            }
            i.left = n;
        }
        let n = b.len().min(i.left);
        let n = i.stream.read(&mut b[..n])?;
        i.left -= n;
        Ok(n)
    }
}

impl Write for Hello {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let mut i = self.inner();
        if i.over {
            return i.stream.write(b);
        }
        i.out.extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // (Sent with the next read: a flight in one packet.)
        let mut i = self.inner();
        if i.over { i.stream.flush() } else { Ok(()) }
    }
}

/// Fields read off the front of bytes.
pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    /// `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).ok_or_else(malformed)?;
        self.0 = b;
        Ok(a)
    }

    /// A number of `n` bytes, the lowest first.
    pub fn number(&mut self, n: usize) -> Result<u64> {
        Ok(self
            .take(n)?
            .iter()
            .rev()
            .fold(0, |a, b| a << 8 | u64::from(*b)))
    }

    /// `chars` characters of UTF-16.
    pub fn text(&mut self, chars: usize) -> Result<String> {
        Ok(utf16(self.take(chars * 2)?))
    }
}

/// UTF-16, the lower byte first.
pub fn utf16(b: &[u8]) -> String {
    let (units, _) = b.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&units)
}

/// `s` in UTF-16, the lower byte first.
pub fn to_utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_goes_in_packets() {
        let p = packets(BATCH, &[7; 20], 16);
        assert_eq!(p.len(), 20 + 3 * HEADER);
        assert_eq!(p[..8], [1, 0, 0, 16, 0, 0, 1, 0]);
        assert_eq!(p[32..40], [1, 1, 0, 12, 0, 0, 3, 0]);
        assert_eq!(packets(BATCH, &[], 16).len(), HEADER);
        assert!(header([4, 1, 0, 7, 0, 0, 0, 0]).is_err());
        assert_eq!(utf16(&to_utf16("á🦀")), "á🦀");
        assert!(Fields(&[1]).number(2).is_err());
    }

    /// The handshake's bytes in packets, both ways, and none after it.
    #[test]
    fn a_handshake_in_packets() {
        struct Both(io::Cursor<Vec<u8>>, Arc<Mutex<Vec<u8>>>);
        impl Read for Both {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Both {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.1.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut said = packets(PRELOGIN, b"abcde", 11);
        said.extend_from_slice(b"raw");
        let (mut h, over) = Hello::new(Box::new(Both(io::Cursor::new(said), Arc::clone(&sent))));
        h.write_all(b"he").unwrap();
        h.write_all(b"llo").unwrap();
        let mut b = [0; 5];
        h.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"abcde");
        h.write_all(b"end").unwrap();
        over.over().unwrap();
        h.write_all(b"plain").unwrap();
        h.read_exact(&mut b[..3]).unwrap();
        assert_eq!(&b[..3], b"raw");
        let whole = [
            packets(PRELOGIN, b"hello", 4096),
            packets(PRELOGIN, b"end", 4096),
            b"plain".to_vec(),
        ];
        assert_eq!(*sent.lock().unwrap(), whole.concat());
    }
}
