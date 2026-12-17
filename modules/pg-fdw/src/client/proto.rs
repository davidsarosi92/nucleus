// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The messages of PostgreSQL's frontend/backend protocol, version 3.0, as
//! its documentation gives them ("Message Formats",
//! <https://www.postgresql.org/docs/current/protocol-message-formats.html>):
//! the frontend's encoded, the backend's decoded.  No I/O here.

use super::{Column, ServerError};

/// Protocol version 3.0 (major 3 in the high 16 bits, minor 0).
pub(crate) const PROTOCOL_3_0: i32 = 3 << 16;
/// The code an `SSLRequest` carries in place of a version.
pub(crate) const SSL_REQUEST: i32 = 80_877_103;
/// The code a `CancelRequest` carries in place of a version.
pub(crate) const CANCEL_REQUEST: i32 = 80_877_102;
/// The largest backend message read: PostgreSQL's own limit on a field
/// is 1 GB, and a longer length is a broken stream, not a row.
pub(crate) const MAX_MESSAGE: usize = (1 << 30) + (1 << 20);

/// A string the protocol cannot carry: it holds a NUL, which would end
/// it early (and so send the server something else than was meant).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HasNul(pub &'static str);

fn cstr(b: &mut Vec<u8>, s: &str, what: &'static str) -> Result<(), HasNul> {
    if s.as_bytes().contains(&0) {
        return Err(HasNul(what));
    }
    b.extend_from_slice(s.as_bytes());
    b.push(0);
    Ok(())
}

/// Appends a message: its tag (none for the startup-phase messages), its
/// length (itself included), then what `body` writes.
fn frame<E>(
    b: &mut Vec<u8>,
    tag: Option<u8>,
    body: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    let start = b.len();
    if let Some(t) = tag {
        b.push(t);
    }
    let at = b.len();
    b.extend_from_slice(&[0; 4]);
    if let Err(e) = body(b) {
        b.truncate(start);
        return Err(e);
    }
    let len = (b.len() - at) as u32;
    b[at..at + 4].copy_from_slice(&len.to_be_bytes());
    Ok(())
}

/// `StartupMessage`: protocol 3.0 and the parameters.
pub(crate) fn startup(b: &mut Vec<u8>, params: &[(&str, &str)]) -> Result<(), HasNul> {
    frame(b, None, |b| {
        b.extend_from_slice(&PROTOCOL_3_0.to_be_bytes());
        for (k, v) in params {
            cstr(b, k, "a startup parameter's name")?;
            cstr(b, v, "a startup parameter's value")?;
        }
        b.push(0);
        Ok(())
    })
}

/// `SSLRequest`.
pub(crate) fn ssl_request(b: &mut Vec<u8>) {
    let _ = frame::<()>(b, None, |b| {
        b.extend_from_slice(&SSL_REQUEST.to_be_bytes());
        Ok(())
    });
}

/// `CancelRequest`: the backend's process id and secret key.
pub(crate) fn cancel_request(b: &mut Vec<u8>, pid: i32, key: &[u8]) {
    let _ = frame::<()>(b, None, |b| {
        b.extend_from_slice(&CANCEL_REQUEST.to_be_bytes());
        b.extend_from_slice(&pid.to_be_bytes());
        b.extend_from_slice(key);
        Ok(())
    });
}

/// `PasswordMessage` (a cleartext password, or MD5's answer).
pub(crate) fn password(b: &mut Vec<u8>, password: &str) -> Result<(), HasNul> {
    frame(b, Some(b'p'), |b| cstr(b, password, "the password"))
}

/// `SASLInitialResponse`: the mechanism chosen and its first message.
pub(crate) fn sasl_initial(b: &mut Vec<u8>, mechanism: &str, data: &[u8]) {
    let _ = frame::<()>(b, Some(b'p'), |b| {
        b.extend_from_slice(mechanism.as_bytes());
        b.push(0);
        b.extend_from_slice(&(data.len() as i32).to_be_bytes());
        b.extend_from_slice(data);
        Ok(())
    });
}

/// `SASLResponse`.
pub(crate) fn sasl_response(b: &mut Vec<u8>, data: &[u8]) {
    let _ = frame::<()>(b, Some(b'p'), |b| {
        b.extend_from_slice(data);
        Ok(())
    });
}

/// `Query`: the simple query protocol.
pub(crate) fn query(b: &mut Vec<u8>, sql: &str) -> Result<(), HasNul> {
    frame(b, Some(b'Q'), |b| cstr(b, sql, "the query"))
}

/// `Parse`: a statement, its parameters' type OIDs (0: the server infers).
pub(crate) fn parse(b: &mut Vec<u8>, name: &str, sql: &str, types: &[u32]) -> Result<(), HasNul> {
    frame(b, Some(b'P'), |b| {
        cstr(b, name, "a statement's name")?;
        cstr(b, sql, "the query")?;
        b.extend_from_slice(&(types.len() as u16).to_be_bytes());
        for t in types {
            b.extend_from_slice(&t.to_be_bytes());
        }
        Ok(())
    })
}

/// `Bind`: every parameter and every result column in text format.
pub(crate) fn bind(
    b: &mut Vec<u8>,
    portal: &str,
    statement: &str,
    params: &[Option<&str>],
) -> Result<(), HasNul> {
    frame(b, Some(b'B'), |b| {
        cstr(b, portal, "a portal's name")?;
        cstr(b, statement, "a statement's name")?;
        // No parameter format codes: all text.
        b.extend_from_slice(&0i16.to_be_bytes());
        b.extend_from_slice(&(params.len() as u16).to_be_bytes());
        for p in params {
            match p {
                None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    // A text parameter is passed as the server reads text:
                    // a NUL in it is refused there too, so refuse it here.
                    if s.as_bytes().contains(&0) {
                        return Err(HasNul("a parameter"));
                    }
                    b.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    b.extend_from_slice(s.as_bytes());
                }
            }
        }
        // No result format codes: all text.
        b.extend_from_slice(&0i16.to_be_bytes());
        Ok(())
    })
}

/// `Describe` a statement (`b'S'`) or a portal (`b'P'`).
pub(crate) fn describe(b: &mut Vec<u8>, kind: u8, name: &str) -> Result<(), HasNul> {
    frame(b, Some(b'D'), |b| {
        b.push(kind);
        cstr(b, name, "a statement's or portal's name")
    })
}

/// `Execute` a portal, at most `max_rows` rows (0: all).
pub(crate) fn execute(b: &mut Vec<u8>, portal: &str, max_rows: i32) -> Result<(), HasNul> {
    frame(b, Some(b'E'), |b| {
        cstr(b, portal, "a portal's name")?;
        b.extend_from_slice(&max_rows.to_be_bytes());
        Ok(())
    })
}

fn empty(b: &mut Vec<u8>, tag: u8) {
    let _ = frame::<()>(b, Some(tag), |_| Ok(()));
}

/// `Sync`.
pub(crate) fn sync(b: &mut Vec<u8>) {
    empty(b, b'S');
}

/// `Flush`.
pub(crate) fn flush(b: &mut Vec<u8>) {
    empty(b, b'H');
}

/// `Terminate`.
pub(crate) fn terminate(b: &mut Vec<u8>) {
    empty(b, b'X');
}

/// `CopyFail`: refuses a `COPY … FROM STDIN` the client did not ask for.
pub(crate) fn copy_fail(b: &mut Vec<u8>, why: &str) -> Result<(), HasNul> {
    frame(b, Some(b'f'), |b| cstr(b, why, "the reason"))
}

/// An `Authentication*` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Auth {
    /// `AuthenticationOk`.
    Ok,
    /// `AuthenticationCleartextPassword`.
    Cleartext,
    /// `AuthenticationMD5Password`, with its salt.
    Md5([u8; 4]),
    /// `AuthenticationSASL`: the mechanisms offered.
    Sasl(Vec<String>),
    /// `AuthenticationSASLContinue`.
    SaslContinue(Vec<u8>),
    /// `AuthenticationSASLFinal`.
    SaslFinal(Vec<u8>),
    /// Another method (Kerberos, GSSAPI, SSPI): its code.
    Other(i32),
}

/// A backend message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Backend {
    Auth(Auth),
    KeyData {
        pid: i32,
        key: Vec<u8>,
    },
    ParameterStatus {
        name: String,
        value: String,
    },
    ReadyForQuery(u8),
    RowDescription(Vec<Column>),
    DataRow(Vec<Option<String>>),
    CommandComplete(String),
    EmptyQuery,
    Error(Box<ServerError>),
    Notice(Box<ServerError>),
    ParseComplete,
    BindComplete,
    CloseComplete,
    NoData,
    PortalSuspended,
    ParameterDescription(Vec<u32>),
    /// `CopyOutResponse`: its overall format (0 text, 1 binary).
    CopyOut {
        format: u8,
    },
    CopyIn,
    CopyBoth,
    CopyData(Vec<u8>),
    CopyDone,
    Notification,
    NegotiateProtocolVersion {
        minor: i32,
        unrecognized: Vec<String>,
    },
}

/// Reads a message's body.
struct Body<'a> {
    b: &'a [u8],
    at: usize,
}

type Decoded<T> = Result<T, String>;

impl<'a> Body<'a> {
    fn take(&mut self, n: usize) -> Decoded<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| "a message ends early".to_string())?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Decoded<u8> {
        Ok(self.take(1)?[0])
    }
    fn i16(&mut self) -> Decoded<i16> {
        Ok(i16::from_be_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    fn i32(&mut self) -> Decoded<i32> {
        Ok(i32::from_be_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    fn str(&mut self) -> Decoded<String> {
        let rest = &self.b[self.at..];
        let n = rest
            .iter()
            .position(|&c| c == 0)
            .ok_or_else(|| "a string without its NUL".to_string())?;
        let s = std::str::from_utf8(&rest[..n])
            .map_err(|_| "a string that is not UTF-8".to_string())?
            .to_string();
        self.at += n + 1;
        Ok(s)
    }
    fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.at..];
        self.at = self.b.len();
        s
    }
}

fn count(n: i16) -> Decoded<usize> {
    usize::try_from(n).map_err(|_| format!("a negative count {n}"))
}

/// The fields of an `ErrorResponse` or `NoticeResponse` ("Error and Notice
/// Message Fields").
pub(crate) fn error_fields(body: &[u8]) -> Decoded<ServerError> {
    let mut r = Body { b: body, at: 0 };
    let mut e = ServerError::default();
    let mut localized = None;
    loop {
        let code = r.u8()?;
        if code == 0 {
            break;
        }
        let v = r.str()?;
        match code {
            b'S' => localized = Some(v),
            b'V' => e.severity = v,
            b'C' => e.code = v,
            b'M' => e.message = v,
            b'D' => e.detail = Some(v),
            b'H' => e.hint = Some(v),
            b'P' => e.position = v.parse().ok(),
            b'W' => e.context = Some(v),
            b's' => e.schema = Some(v),
            b't' => e.table = Some(v),
            b'c' => e.column = Some(v),
            b'd' => e.data_type = Some(v),
            b'n' => e.constraint = Some(v),
            // Unknown fields are to be ignored (the documentation says
            // more may be added).
            _ => {}
        }
    }
    if e.severity.is_empty() {
        // Servers before 9.6 send only the localized severity.
        e.severity = localized.unwrap_or_default();
    }
    Ok(e)
}

/// Decodes a backend message from its tag and body.
pub(crate) fn decode(tag: u8, body: Vec<u8>) -> Decoded<Backend> {
    if tag == b'd' {
        // The bulk path: the body is the data, kept as it came.
        return Ok(Backend::CopyData(body));
    }
    let mut r = Body { b: &body, at: 0 };
    let m = match tag {
        b'R' => Backend::Auth(match r.i32()? {
            0 => Auth::Ok,
            3 => Auth::Cleartext,
            5 => Auth::Md5(r.take(4)?.try_into().expect("4 bytes")),
            10 => {
                let mut names = Vec::new();
                loop {
                    let s = r.str()?;
                    if s.is_empty() {
                        break;
                    }
                    names.push(s);
                }
                Auth::Sasl(names)
            }
            11 => Auth::SaslContinue(r.rest().to_vec()),
            12 => Auth::SaslFinal(r.rest().to_vec()),
            n => Auth::Other(n),
        }),
        b'K' => {
            let pid = r.i32()?;
            let key = r.rest().to_vec();
            if key.len() < 4 || key.len() > 256 {
                return Err(format!("a cancel key of {} bytes", key.len()));
            }
            Backend::KeyData { pid, key }
        }
        b'S' => Backend::ParameterStatus {
            name: r.str()?,
            value: r.str()?,
        },
        b'Z' => Backend::ReadyForQuery(r.u8()?),
        b'T' => {
            let n = count(r.i16()?)?;
            let mut cols = Vec::with_capacity(n);
            for _ in 0..n {
                cols.push(Column {
                    name: r.str()?,
                    table_oid: r.i32()? as u32,
                    column_number: r.i16()?,
                    type_oid: r.i32()? as u32,
                    type_size: r.i16()?,
                    type_modifier: r.i32()?,
                    format: r.i16()?,
                });
            }
            Backend::RowDescription(cols)
        }
        b'D' => {
            let n = count(r.i16()?)?;
            let mut row = Vec::with_capacity(n);
            for _ in 0..n {
                let len = r.i32()?;
                row.push(if len < 0 {
                    None
                } else {
                    let v = r.take(len as usize)?;
                    Some(
                        String::from_utf8(v.to_vec())
                            .map_err(|_| "a value that is not UTF-8".to_string())?,
                    )
                });
            }
            Backend::DataRow(row)
        }
        b'C' => Backend::CommandComplete(r.str()?),
        b'I' => Backend::EmptyQuery,
        b'E' => Backend::Error(Box::new(error_fields(&body)?)),
        b'N' => Backend::Notice(Box::new(error_fields(&body)?)),
        b'1' => Backend::ParseComplete,
        b'2' => Backend::BindComplete,
        b'3' => Backend::CloseComplete,
        b'n' => Backend::NoData,
        b's' => Backend::PortalSuspended,
        b't' => {
            let n = count(r.i16()?)?;
            let mut types = Vec::with_capacity(n);
            for _ in 0..n {
                types.push(r.i32()? as u32);
            }
            Backend::ParameterDescription(types)
        }
        b'H' => Backend::CopyOut { format: r.u8()? },
        b'G' => Backend::CopyIn,
        b'W' => Backend::CopyBoth,
        b'c' => Backend::CopyDone,
        b'A' => Backend::Notification,
        b'v' => {
            let minor = r.i32()?;
            let n = r.i32()?.max(0) as usize;
            let mut unrecognized = Vec::new();
            for _ in 0..n {
                unrecognized.push(r.str()?);
            }
            Backend::NegotiateProtocolVersion {
                minor,
                unrecognized,
            }
        }
        t => return Err(format!("an unknown message type {:?}", t as char)),
    };
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_message_bytes() {
        let mut b = Vec::new();
        startup(&mut b, &[("user", "u"), ("database", "d")]).unwrap();
        let mut want = Vec::new();
        let body = b"\x00\x03\x00\x00user\0u\0database\0d\0\0";
        want.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        want.extend_from_slice(body);
        assert_eq!(b, want);
    }

    #[test]
    fn ssl_and_cancel_requests() {
        let mut b = Vec::new();
        ssl_request(&mut b);
        assert_eq!(b, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
        let mut b = Vec::new();
        cancel_request(&mut b, 0x0102_0304, &[9, 8, 7, 6]);
        assert_eq!(
            b,
            [0, 0, 0, 16, 0x04, 0xd2, 0x16, 0x2e, 1, 2, 3, 4, 9, 8, 7, 6]
        );
    }

    #[test]
    fn query_and_extended_messages() {
        let mut b = Vec::new();
        query(&mut b, "SELECT 1").unwrap();
        assert_eq!(b, b"Q\0\0\0\x0dSELECT 1\0");

        let mut b = Vec::new();
        parse(&mut b, "", "SELECT $1", &[23]).unwrap();
        assert_eq!(b, b"P\0\0\0\x15\0SELECT $1\0\0\x01\0\0\0\x17");

        let mut b = Vec::new();
        bind(&mut b, "", "", &[Some("42"), None]).unwrap();
        assert_eq!(
            b,
            b"B\0\0\0\x16\0\0\0\0\0\x02\0\0\0\x0242\xff\xff\xff\xff\0\0".as_slice()
        );

        let mut b = Vec::new();
        describe(&mut b, b'P', "").unwrap();
        execute(&mut b, "", 100).unwrap();
        flush(&mut b);
        sync(&mut b);
        assert_eq!(
            b,
            b"D\0\0\0\x06P\0E\0\0\0\x09\0\0\0\0\x64H\0\0\0\x04S\0\0\0\x04".as_slice()
        );
    }

    #[test]
    fn nul_is_refused_and_nothing_written() {
        let mut b = b"keep".to_vec();
        assert_eq!(query(&mut b, "SELECT '\0'"), Err(HasNul("the query")));
        assert_eq!(
            bind(&mut b, "", "", &[Some("a\0b")]),
            Err(HasNul("a parameter"))
        );
        assert_eq!(b, b"keep");
    }

    #[test]
    fn sasl_messages() {
        let mut b = Vec::new();
        sasl_initial(&mut b, "SCRAM-SHA-256", b"n,,n=,r=abc");
        assert_eq!(
            b,
            b"p\0\0\0\x21SCRAM-SHA-256\0\0\0\0\x0bn,,n=,r=abc".as_slice()
        );
    }

    #[test]
    fn decodes_backend_messages() {
        assert_eq!(
            decode(b'R', vec![0, 0, 0, 0]).unwrap(),
            Backend::Auth(Auth::Ok)
        );
        assert_eq!(
            decode(b'R', vec![0, 0, 0, 5, 1, 2, 3, 4]).unwrap(),
            Backend::Auth(Auth::Md5([1, 2, 3, 4]))
        );
        assert_eq!(
            decode(
                b'R',
                b"\0\0\0\x0aSCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0".to_vec()
            )
            .unwrap(),
            Backend::Auth(Auth::Sasl(vec![
                "SCRAM-SHA-256-PLUS".into(),
                "SCRAM-SHA-256".into()
            ]))
        );
        assert_eq!(
            decode(b'K', vec![0, 0, 0, 7, 0xde, 0xad, 0xbe, 0xef]).unwrap(),
            Backend::KeyData {
                pid: 7,
                key: vec![0xde, 0xad, 0xbe, 0xef]
            }
        );
        assert_eq!(
            decode(b'Z', b"T".to_vec()).unwrap(),
            Backend::ReadyForQuery(b'T')
        );
        let mut t = vec![0, 1];
        t.extend_from_slice(b"n\0");
        t.extend_from_slice(&16384u32.to_be_bytes());
        t.extend_from_slice(&2i16.to_be_bytes());
        t.extend_from_slice(&1043u32.to_be_bytes());
        t.extend_from_slice(&(-1i16).to_be_bytes());
        t.extend_from_slice(&14i32.to_be_bytes());
        t.extend_from_slice(&0i16.to_be_bytes());
        let Backend::RowDescription(cols) = decode(b'T', t).unwrap() else {
            panic!("a row description")
        };
        assert_eq!(cols[0].name, "n");
        assert_eq!(cols[0].type_oid, 1043);
        assert_eq!(cols[0].type_modifier, 14);
        assert_eq!(cols[0].column_number, 2);
        assert_eq!(
            decode(b'D', b"\0\x02\0\0\0\x02hi\xff\xff\xff\xff".to_vec()).unwrap(),
            Backend::DataRow(vec![Some("hi".into()), None])
        );
        assert_eq!(
            decode(b'C', b"SELECT 2\0".to_vec()).unwrap(),
            Backend::CommandComplete("SELECT 2".into())
        );
        assert_eq!(
            decode(b'H', b"\0\0\x01\0\0".to_vec()).unwrap(),
            Backend::CopyOut { format: 0 }
        );
        assert_eq!(
            decode(b'd', b"1\tx\n".to_vec()).unwrap(),
            Backend::CopyData(b"1\tx\n".to_vec())
        );
        assert!(
            decode(b'D', b"\0\x01\0\0\0\x09hi".to_vec()).is_err(),
            "ends early"
        );
        assert!(decode(b'?', Vec::new()).is_err());
    }

    #[test]
    fn decodes_error_fields() {
        let body = b"SERROR\0VERROR\0C42P01\0Mrelation \"nope\" does not exist\0P15\0Hcheck it\0Dmore\0Fparse_relation.c\0\0";
        let Backend::Error(e) = decode(b'E', body.to_vec()).unwrap() else {
            panic!("an error")
        };
        assert_eq!(e.severity, "ERROR");
        assert_eq!(e.code, "42P01");
        assert_eq!(e.message, "relation \"nope\" does not exist");
        assert_eq!(e.position, Some(15));
        assert_eq!(e.hint.as_deref(), Some("check it"));
        assert_eq!(e.detail.as_deref(), Some("more"));
    }
}
