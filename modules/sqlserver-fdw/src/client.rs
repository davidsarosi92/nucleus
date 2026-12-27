// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client of the Tabular Data Stream, as Microsoft's [MS-TDS] describes
//! it: SQL Server's logins, a statement at a time, its rows as they come.
//!
//! Two forms of the link: TLS from the first byte (TDS 8.0, SQL Server
//! 2022 and later), and TLS begun within the protocol (7.4).  The first is
//! tried first, where the link is to be encrypted; in either nothing but
//! the client's version is said before the link is.  A login sent as it is
//! does not exist here: the protocol only disguises the password.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Mutex, PoisonError};

use nucleus_client::{Step, Stream, Tls};
use nucleus_sql::ext::{DataType, Decimal, Error, Result, Row, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

use crate::wire::{
    ATTENTION, BATCH, Fields, HEADER, Hello, LOGIN, PRELOGIN, RESPONSE, header, malformed, packets,
    to_utf16, utf16,
};

/// Bytes of a packet asked for.
const PACKET: usize = 8192;
/// The longest value taken.
const LONGEST: usize = 1 << 30;
/// Rows not wanted are read on to this many bytes, before their query is
/// ended instead.
const READ_ON: usize = 256 << 10;

/// What each session is set to, whatever the server's defaults: how
/// constants are read, that what does not fit is an error, that nothing is
/// cut off.
const SESSION: &str = "SET QUOTED_IDENTIFIER, ANSI_NULLS, ANSI_PADDING, ANSI_WARNINGS, ARITHABORT, \
CONCAT_NULL_YIELDS_NULL ON; SET NUMERIC_ROUNDABORT, XACT_ABORT, IMPLICIT_TRANSACTIONS, NOCOUNT OFF; \
SET LANGUAGE us_english; SET DATEFORMAT ymd; SET TEXTSIZE 2147483647; SET ROWCOUNT 0";

/// Servers that did not take TLS from the first byte, by address: not
/// tried so again.
static OLDER: Mutex<Option<HashSet<(String, u16)>>> = Mutex::new(None);

/// A connection.
pub struct Client {
    stream: Box<dyn Stream>,
    /// Read, not yet taken: from `at`.
    buffer: Vec<u8>,
    at: usize,
    /// The packet the buffer ends with was the message's last.
    last: bool,
    /// Bytes of a packet sent.
    packet: usize,
    release: String,
    encrypted: bool,
    /// The transaction open (0: none), as each statement names it.
    transaction: u64,
    begun: bool,
    snapshots: bool,
    /// The columns of the rows on their way.
    columns: Option<Vec<Column>>,
    /// Bytes of rows read since the query.
    read: usize,
    /// Why it can do no more.
    lost: Option<Error>,
    /// The server, for errors.
    whom: String,
}

/// A result's column: its type.
#[derive(Clone, Copy, Debug)]
struct Column {
    kind: u8,
    /// Its length's own length: 0 (fixed: `size`), 1, 2, or 8 (in parts).
    prefix: u8,
    size: usize,
    scale: u8,
}

/// What a token says.
enum Said {
    Columns(Vec<Column>),
    Row(Row),
    /// The end of a statement; the rows it changed, if it says.
    Done {
        more: bool,
        count: Option<u64>,
        attention: bool,
    },
    Failed(Error, bool),
    Nothing,
}

/// The SQLSTATE nucleus gives an error of the server.
fn state(number: i32, said: &str) -> &'static str {
    match number {
        18456 | 18452 | 18470 | 18486..=18488 => "28P01",
        4060 | 911 => "3D000",
        208 | 4902 => "42P01",
        207 => "42703",
        102 | 105 | 156 | 170 => "42601",
        229 | 230 | 262 | 297 | 300 | 916 => "42501",
        2601 | 2627 => "23505",
        515 => "23502",
        547 if said.contains("CHECK constraint") => "23514",
        547 => "23503",
        2628 | 8152 => "22001",
        220 | 232 | 517 | 1007 | 8115 => "22003",
        241 | 242 | 245 | 295 | 8114 | 8169 | 206 | 305 | 306 | 402 | 529 => "22P02",
        1205 | 3960 | 3961 | 3966 => "40001",
        1222 => "55P03",
        3906 | 3908 => "25006",
        447 | 468 => "42P22",
        701 | 802 | 8645 => "53200",
        10928 | 17809 => "53300",
        6005 | 40197 | 40501 | 40613 => "57P03",
        _ => "HV000",
    }
}

fn refusal(number: i32, said: &str) -> Error {
    let e = Error::with_state(
        state(number, said),
        format!("SQL Server: {said} ({number})"),
    );
    match number {
        544 => e.with_hint("The column makes its own values: leave it out of the INSERT."),
        _ => e,
    }
}

/// The password as `LOGIN7` has it: a disguise, no secret.
fn disguised(password: &str) -> Vec<u8> {
    to_utf16(password)
        .into_iter()
        .map(|b| b.rotate_left(4) ^ 0xa5)
        .collect()
}

fn login(to: &Target, password: &str, version: u32) -> Vec<u8> {
    const FIXED: usize = 94;
    let mut fixed = Vec::with_capacity(FIXED);
    fixed.extend_from_slice(&[0; 4]);
    fixed.extend_from_slice(&version.to_le_bytes());
    fixed.extend_from_slice(&(PACKET as u32).to_le_bytes());
    // The program's version, its process, the connection (none said).
    fixed.extend_from_slice(&[0; 12]);
    // The database and the language must be had; as ODBC's sessions are.
    fixed.extend_from_slice(&[0xe0, 0x03, 0, 0]);
    // The time zone, the collation: not used.
    fixed.extend_from_slice(&[0; 8]);
    let database = to.database.as_deref().unwrap_or("");
    let mut data: Vec<u8> = Vec::new();
    let mut put = |fixed: &mut Vec<u8>, b: Vec<u8>| {
        fixed.extend_from_slice(&((FIXED + data.len()) as u16).to_le_bytes());
        fixed.extend_from_slice(&((b.len() / 2) as u16).to_le_bytes());
        data.extend_from_slice(&b);
    };
    put(&mut fixed, Vec::new()); // this machine's name
    put(&mut fixed, to_utf16(&to.user));
    put(&mut fixed, disguised(password));
    put(&mut fixed, to_utf16("nucleus")); // the program
    put(&mut fixed, to_utf16(&to.host));
    put(&mut fixed, Vec::new()); // extensions
    put(&mut fixed, to_utf16("nucleus")); // the library
    put(&mut fixed, Vec::new()); // the language: the login's
    put(&mut fixed, to_utf16(database));
    fixed.extend_from_slice(&[0; 6]);
    put(&mut fixed, Vec::new()); // SSPI
    put(&mut fixed, Vec::new()); // a file to attach
    put(&mut fixed, Vec::new()); // a new password
    fixed.extend_from_slice(&[0; 4]);
    debug_assert_eq!(fixed.len(), FIXED);
    let mut out = fixed;
    out.extend_from_slice(&data);
    let n = (out.len() as u32).to_le_bytes();
    out[..4].copy_from_slice(&n);
    out
}

/// What encryption is asked for, and answered.
const ENCRYPT_ON: u8 = 1;
const ENCRYPT_NONE: u8 = 2;
const ENCRYPT_REQUIRED: u8 = 3;

fn prelogin(encrypt: u8) -> Vec<u8> {
    let options: [(u8, &[u8]); 5] = [
        (0, &[0, 0, 0, 0, 0, 0]),
        (1, &[encrypt]),
        (2, &[0]),
        (3, &[0; 4]),
        (4, &[0]),
    ];
    let mut head = Vec::new();
    let mut data = Vec::new();
    let from = options.len() * 5 + 1;
    for (o, v) in options {
        head.push(o);
        head.extend_from_slice(&((from + data.len()) as u16).to_be_bytes());
        head.extend_from_slice(&(v.len() as u16).to_be_bytes());
        data.extend_from_slice(v);
    }
    head.push(0xff);
    head.extend_from_slice(&data);
    head
}

/// The encryption a `PRELOGIN` answer says.
fn answered(b: &[u8]) -> Result<u8> {
    let mut at = 0;
    loop {
        let o = *b.get(at).ok_or_else(malformed)?;
        if o == 0xff {
            return Err(malformed());
        }
        let f = b.get(at + 1..at + 5).ok_or_else(malformed)?;
        if o == 1 {
            let from = usize::from(u16::from_be_bytes([f[0], f[1]]));
            return b.get(from).copied().ok_or_else(malformed);
        }
        at += 5;
    }
}

impl Client {
    /// Connects to `to` and logs in.
    pub fn connect(to: &Target) -> Result<Client> {
        let Encrypt::Must(tls) = &to.encrypt else {
            return Client::log_in(to, Client::within(to)?, 0x7400_0004);
        };
        let key = (to.host.clone(), to.port);
        let older = || OLDER.lock().unwrap_or_else(PoisonError::into_inner);
        if !older().as_ref().is_some_and(|o| o.contains(&key)) {
            if let Some(c) = Client::from_the_first_byte(to, &**tls)? {
                return Client::log_in(to, c, 0x0800_0000);
            }
            let c = Client::within(to)?;
            // (It answers, and so did not take the other.)
            older().get_or_insert_default().insert(key);
            return Client::log_in(to, c, 0x7400_0004);
        }
        Client::log_in(to, Client::within(to)?, 0x7400_0004)
    }

    fn new(to: &Target, stream: Box<dyn Stream>, encrypted: bool) -> Client {
        Client {
            stream,
            buffer: Vec::new(),
            at: 0,
            last: true,
            packet: 4096,
            release: String::new(),
            encrypted,
            transaction: 0,
            begun: false,
            snapshots: false,
            columns: None,
            read: 0,
            lost: None,
            whom: format!("{}:{}", to.host, to.port),
        }
    }

    /// TDS 8.0; `None`: the server does not speak it (it hangs up on what
    /// is no packet of its own).  A certificate refused is an error: it
    /// would be refused in the other form too.
    fn from_the_first_byte(to: &Target, tls: &dyn Tls) -> Result<Option<Client>> {
        let tcp = to.tcp()?;
        let waits = tcp.try_clone().map_err(|e| to.failed(&e))?;
        to.progress.at(Step::Tls);
        let host = to.host.trim_matches(['[', ']']);
        let s = match tls.over(Box::new(tcp), host, &[b"tds/8.0"]) {
            Ok(s) => s,
            Err(e)
                if e.kind() == std::io::ErrorKind::InvalidData
                    && e.to_string().contains("certificate") =>
            {
                return Err(to.not_encrypted(&e));
            }
            Err(_) => return Ok(None),
        };
        to.progress.at(Step::Protocol);
        let mut c = Client::new(to, s.stream, true);
        c.send(PRELOGIN, &prelogin(ENCRYPT_ON))?;
        c.message()?;
        waits
            .set_read_timeout(Some(to.read_timeout))
            .map_err(|e| to.failed(&e))?;
        Ok(Some(c))
    }

    /// TDS 7.4, encrypted as `to` says.
    fn within(to: &Target) -> Result<Client> {
        let here = nucleus_client::is_loopback(&to.host);
        if matches!(to.encrypt, Encrypt::No) && !here {
            // (It has had encryption since 2005, its own certificate if it
            // is given none.)
            return Err(Error::invalid_parameter(
                "SQL Server's login shows the password to who reads the link: tls 'off' only to \
                 this machine",
            )
            .with_hint("tls 'unverified' takes whatever certificate the server has."));
        }
        let tcp = to.tcp()?;
        let waits: TcpStream = tcp.try_clone().map_err(|e| to.failed(&e))?;
        to.progress.at(Step::Protocol);
        let mut c = Client::new(to, Box::new(tcp), false);
        let (tls, must) = match &to.encrypt {
            Encrypt::No => (None, false),
            Encrypt::IfOffered(t) => (Some(t), false),
            Encrypt::Must(t) => (Some(t), true),
        };
        c.send(
            PRELOGIN,
            &prelogin(if tls.is_some() {
                ENCRYPT_ON
            } else {
                ENCRYPT_NONE
            }),
        )?;
        let encrypts = matches!(answered(&c.message()?)?, ENCRYPT_ON | ENCRYPT_REQUIRED);
        match tls {
            Some(tls) if encrypts => {
                to.progress.at(Step::Tls);
                let Client { stream, .. } = c;
                let (hello, over) = Hello::new(stream);
                let host = to.host.trim_matches(['[', ']']);
                let s = tls
                    .over(Box::new(hello), host, &[])
                    .map_err(|e| to.not_encrypted(&e))?;
                over.over().map_err(|e| to.failed(&e))?;
                c = Client::new(to, s.stream, true);
            }
            Some(_) if must => {
                to.progress.at(Step::Tls);
                return Err(Error::with_state(
                    "08006",
                    format!("{}: the server does not encrypt the link", c.whom),
                ));
            }
            None if encrypts => {
                return Err(Error::with_state(
                    "08006",
                    format!("{}: the server takes an encrypted link alone", c.whom),
                ));
            }
            _ => {}
        }
        waits
            .set_read_timeout(Some(to.read_timeout))
            .map_err(|e| to.failed(&e))?;
        Ok(c)
    }

    fn log_in(to: &Target, mut c: Client, version: u32) -> Result<Client> {
        to.progress.at(Step::Login);
        let password = to.password.as_deref().unwrap_or("");
        c.send(LOGIN, &login(to, password, version))?;
        c.answer()?;
        if c.release.is_empty() {
            return Err(malformed());
        }
        c.ask(SESSION)?;
        c.query(
            "SELECT CAST(snapshot_isolation_state AS int) FROM sys.databases \
             WHERE database_id = DB_ID()",
        )?;
        while let Some(r) = c.row(&[DataType::Integer])? {
            c.snapshots = matches!(r[..], [Value::Int(1)]);
        }
        Ok(c)
    }

    fn broken(&mut self, e: &std::io::Error) -> Error {
        let why = match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                "no answer in time".to_string()
            }
            std::io::ErrorKind::UnexpectedEof => "the connection was closed".to_string(),
            _ => e.to_string(),
        };
        let e = Error::with_state("08006", format!("{}: {why}", self.whom));
        self.lost = Some(e.clone());
        e
    }

    fn send(&mut self, kind: u8, payload: &[u8]) -> Result<()> {
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        let size = if kind == BATCH { self.packet } else { 4096 };
        let b = packets(kind, payload, size);
        self.buffer.clear();
        self.at = 0;
        self.last = false;
        // (Each its own TLS record.)
        (b.chunks(size).try_for_each(|p| self.stream.write_all(p)))
            .and_then(|()| self.stream.flush())
            .map_err(|e| self.broken(&e))
    }

    /// One more packet into the buffer.
    fn fill(&mut self) -> Result<()> {
        if self.last {
            // (More is wanted of a message than it has.)
            let e = malformed();
            self.lost = Some(e.clone());
            return Err(e);
        }
        self.buffer.drain(..self.at);
        self.at = 0;
        let mut h = [0; HEADER];
        let got = self.stream.read_exact(&mut h).and_then(|()| header(h));
        let (kind, last, n) = got.map_err(|e| self.broken(&e))?;
        if kind != RESPONSE {
            let e = malformed();
            self.lost = Some(e.clone());
            return Err(e);
        }
        let from = self.buffer.len();
        self.buffer.resize(from + n, 0);
        let mut b = std::mem::take(&mut self.buffer);
        let r = self.stream.read_exact(&mut b[from..]);
        self.buffer = b;
        r.map_err(|e| self.broken(&e))?;
        self.last = last;
        self.read += n;
        Ok(())
    }

    /// The whole of a message that is no stream of tokens.
    fn message(&mut self) -> Result<Vec<u8>> {
        while !self.last {
            self.fill()?;
            if self.buffer.len() > 1 << 20 {
                return Err(malformed());
            }
        }
        self.at = 0;
        Ok(std::mem::take(&mut self.buffer))
    }

    /// `n` bytes of the answer.
    fn take(&mut self, n: usize) -> Result<Vec<u8>> {
        if n > LONGEST {
            return Err(malformed());
        }
        while self.buffer.len() - self.at < n {
            self.fill()?;
        }
        let b = self.buffer[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(b)
    }

    /// The next token's kind, left where it is.
    fn next(&mut self) -> Result<u8> {
        while self.buffer.len() == self.at {
            self.fill()?;
        }
        Ok(self.buffer[self.at])
    }

    fn number(&mut self, n: usize) -> Result<u64> {
        let b = self.take(n)?;
        Fields(&b).number(n)
    }

    fn column(&mut self) -> Result<Column> {
        // The user's type, flags.
        self.take(6)?;
        let kind = self.number(1)? as u8;
        let mut c = Column {
            kind,
            prefix: 1,
            size: 0,
            scale: 0,
        };
        match kind {
            0x30 | 0x32 => c.size = 1,
            0x34 => c.size = 2,
            0x38 | 0x3a | 0x3b | 0x7a => c.size = 4,
            0x3c | 0x3d | 0x3e | 0x7f => c.size = 8,
            0x24 | 0x26 | 0x68 | 0x6d | 0x6e | 0x6f => {
                self.take(1)?;
            }
            0x28 => {}
            0x29..=0x2b => {
                self.take(1)?;
            }
            0x6a | 0x6c => c.scale = self.take(3)?[2],
            0xa5 | 0xad | 0xa7 | 0xaf | 0xe7 | 0xef => {
                let long = self.number(2)? == 0xffff;
                c.prefix = if long { 8 } else { 2 };
                if !matches!(kind, 0xa5 | 0xad) {
                    // The collation.
                    self.take(5)?;
                }
            }
            _ => return Err(malformed()),
        }
        if c.size > 0 {
            c.prefix = 0;
        }
        let name = self.number(1)? as usize;
        self.take(name * 2)?;
        Ok(c)
    }

    /// A value's bytes; `None`: `NULL`.
    fn bytes(&mut self, c: Column) -> Result<Option<Vec<u8>>> {
        let n = match c.prefix {
            0 => c.size,
            1 => match self.number(1)? as usize {
                0 => return Ok(None),
                n => n,
            },
            2 => match self.number(2)? as usize {
                0xffff => return Ok(None),
                n => n,
            },
            _ => {
                if self.number(8)? == u64::MAX {
                    return Ok(None);
                }
                let mut out = Vec::new();
                loop {
                    let n = self.number(4)? as usize;
                    if n == 0 {
                        return Ok(Some(out));
                    }
                    if out.len() + n > LONGEST {
                        return Err(malformed());
                    }
                    out.extend(self.take(n)?);
                }
            }
        };
        self.take(n).map(Some)
    }

    /// The answer's next token, a row's values of `types`.
    fn token(&mut self, types: &[DataType]) -> Result<Said> {
        let token = self.number(1)? as u8;
        Ok(match token {
            // COLMETADATA
            0x81 => {
                let n = self.number(2)?;
                let n = if n == 0xffff { 0 } else { n };
                Said::Columns((0..n).map(|_| self.column()).collect::<Result<_>>()?)
            }
            // ROW, NBCROW
            0xd1 | 0xd2 => {
                let columns = self.columns.clone().ok_or_else(malformed)?;
                let nulls = match token {
                    0xd2 => self.take(columns.len().div_ceil(8))?,
                    _ => vec![0; columns.len().div_ceil(8)],
                };
                let mut row = Vec::with_capacity(columns.len());
                let mut failed = None;
                for (i, c) in columns.iter().enumerate() {
                    if nulls[i / 8] >> (i % 8) & 1 == 1 {
                        row.push(Value::Null);
                        continue;
                    }
                    let b = self.bytes(*c)?;
                    // (The whole row is read before what it says is wrong.)
                    match b.map(|b| value(&b, *c, types.get(i).copied())).transpose() {
                        Ok(v) => row.push(v.unwrap_or(Value::Null)),
                        Err(e) => failed = failed.or(Some(e)),
                    }
                }
                match failed {
                    Some(e) => return Err(e),
                    None => Said::Row(row),
                }
            }
            // DONE, DONEPROC, DONEINPROC
            0xfd..=0xff => {
                let status = self.number(2)?;
                self.take(2)?;
                let count = self.number(8)?;
                Said::Done {
                    more: status & 1 != 0,
                    count: (status & 0x10 != 0).then_some(count),
                    attention: status & 0x20 != 0,
                }
            }
            // RETURNSTATUS
            0x79 => {
                self.take(4)?;
                Said::Nothing
            }
            // FEATUREEXTACK
            0xae => {
                while self.number(1)? != 0xff {
                    let n = self.number(4)? as usize;
                    self.take(n)?;
                }
                Said::Nothing
            }
            // ERROR, INFO, LOGINACK, ENVCHANGE, ORDER, TABNAME, COLINFO, SSPI
            0xaa | 0xab | 0xad | 0xe3 | 0xa9 | 0xa4 | 0xa5 | 0xed => {
                let n = self.number(2)? as usize;
                let b = self.take(n)?;
                self.said(token, Fields(&b))?
            }
            _ => {
                let e = malformed();
                self.lost = Some(e.clone());
                return Err(e);
            }
        })
    }

    fn said(&mut self, token: u8, mut f: Fields) -> Result<Said> {
        match token {
            0xaa => {
                let number = f.number(4)? as u32 as i32;
                let class = f.take(2)?[1];
                let n = f.number(2)? as usize;
                let said = f.text(n)?;
                // (From 20 on it hangs up.)
                return Ok(Said::Failed(refusal(number, &said), class >= 20));
            }
            0xad => {
                f.take(5)?;
                let n = f.number(1)? as usize;
                f.text(n)?;
                let v = f.take(4)?;
                let build = u16::from_be_bytes([v[2], v[3]]);
                self.release = format!("SQL Server {}.{}.{build}", v[0], v[1]);
            }
            0xe3 => match f.number(1)? {
                4 => {
                    let n = f.number(1)? as usize;
                    let size = f.text(n)?.parse().unwrap_or(0);
                    if (512..=32767).contains(&size) {
                        self.packet = size;
                    }
                }
                8 | 11 => {
                    let n = f.number(1)? as usize;
                    self.transaction = f.number(n.min(8))?;
                }
                9 | 10 | 12 => self.transaction = 0,
                20 => {
                    f.take(3)?;
                    let port = f.number(2)?;
                    let n = f.number(2)? as usize;
                    let host = f.text(n)?;
                    return Err(Error::with_state(
                        "08001",
                        format!(
                            "{}: the server sends its clients to {host}:{port}",
                            self.whom
                        ),
                    )
                    .with_hint("Name that one as the server's host and port."));
                }
                _ => {}
            },
            _ => {}
        }
        Ok(Said::Nothing)
    }

    /// The rest of an answer that has no rows to give: the rows changed.
    fn answer(&mut self) -> Result<u64> {
        let mut failed = None;
        let mut n = 0;
        loop {
            match self.token(&[])? {
                Said::Columns(c) => self.columns = Some(c),
                Said::Failed(e, gone) => {
                    if gone {
                        self.lost = Some(e.clone());
                    }
                    failed = failed.or(Some(e));
                }
                Said::Done { more, count, .. } => {
                    n += count.unwrap_or(0);
                    if !more {
                        self.columns = None;
                        return failed.map_or(Ok(n), Err);
                    }
                }
                Said::Row(_) | Said::Nothing => {}
            }
        }
    }

    fn batch(&mut self, sql: &str) -> Result<()> {
        let mut b = Vec::with_capacity(sql.len() * 2 + 22);
        b.extend_from_slice(&22u32.to_le_bytes());
        b.extend_from_slice(&18u32.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&self.transaction.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend(to_utf16(sql));
        self.read = 0;
        self.columns = None;
        self.send(BATCH, &b)
    }

    fn ask(&mut self, sql: &str) -> Result<u64> {
        self.batch(sql)?;
        self.answer()
    }
}

/// A value of column `c`, as one of `t`.
fn value(b: &[u8], c: Column, t: Option<DataType>) -> Result<Value> {
    let mut f = Fields(b);
    let signed = |f: &mut Fields| -> Result<i64> {
        let n = f.0.len();
        let v = f.number(n)?;
        let up = 64 - 8 * n as u32;
        // (A `tinyint` alone has no sign.)
        Ok(if n == 1 {
            v as i64
        } else {
            (v << up) as i64 >> up
        })
    };
    let v = match c.kind {
        0x26 | 0x30 | 0x34 | 0x38 | 0x7f if matches!(b.len(), 1 | 2 | 4 | 8) => {
            Value::Int(signed(&mut f)?)
        }
        0x68 | 0x32 => Value::Int(i64::from(f.number(1)? != 0)),
        0x6d | 0x3b | 0x3e => match b.len() {
            4 => Value::Real(f32::from_bits(f.number(4)? as u32)),
            8 => Value::Float(f64::from_bits(f.number(8)?)),
            _ => return Err(malformed()),
        },
        0x6e | 0x3c | 0x7a => {
            let n = match b.len() {
                4 => signed(&mut f)?,
                8 => {
                    let high = f.number(4)?;
                    (high << 32 | f.number(4)?) as i64
                }
                _ => return Err(malformed()),
            };
            Value::Numeric(Decimal::new(i128::from(n), 4)?)
        }
        0x6a | 0x6c if matches!(b.len(), 5 | 9 | 13 | 17) => {
            let positive = f.number(1)? == 1;
            let n = (f.0.iter().rev()).fold(0u128, |a, b| a << 8 | u128::from(*b));
            let n = i128::try_from(n).map_err(|_| malformed())?;
            Value::Numeric(Decimal::new(
                if positive { n } else { -n },
                u32::from(c.scale),
            )?)
        }
        // Texts come in UTF-8, as bytes.
        0xa5 | 0xad => match t {
            Some(DataType::Bytea) | None => return Ok(Value::Bytea(b.into())),
            Some(_) => Value::Text(
                String::from_utf8(b.to_vec())
                    .map_err(|_| Error::untranslatable("SQL Server: a text that is none"))?,
            ),
        },
        0xe7 | 0xef => Value::Text(utf16(b)),
        // (A group's text, or an aggregate's.)
        0xa7 => Value::Text(crate::sql::unescaped(b).ok_or_else(malformed)?),
        _ => return Err(malformed()),
    };
    let Some(t) = t else { return Ok(v) };
    match v {
        v if v.data_type() == Some(t) => Ok(v),
        Value::Int(i) if t == DataType::Bool => Ok(Value::Bool(i != 0)),
        Value::Int(i) if t == DataType::Text => Ok(Value::Text(i.to_string())),
        Value::Text(s) if t == DataType::TimestampTz => Value::from_text(&format!("{s}+00"), t),
        Value::Text(s) => Value::from_text(&s, t),
        v => v.cast(t),
    }
}

impl Link for Client {
    fn release(&self) -> String {
        self.release.clone()
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    fn begin(&mut self, _: bool) -> Result<()> {
        // One snapshot for all its reads where the database keeps the rows'
        // older versions; else each statement sees what is committed.
        let level = if self.snapshots {
            "SNAPSHOT"
        } else {
            "READ COMMITTED"
        };
        self.ask(&format!(
            "SET TRANSACTION ISOLATION LEVEL {level}; BEGIN TRANSACTION"
        ))?;
        self.begun = true;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        if self.begun && self.transaction == 0 && self.lost.is_none() {
            return Err(Error::serialization(
                "SQL Server: the server ended the transaction",
            ));
        }
        self.begun = false;
        // (One an error has doomed is refused, and rolled back.)
        self.ask("COMMIT TRANSACTION").map(|_| ())
    }

    fn rollback(&mut self) -> Result<()> {
        self.begun = false;
        if self.transaction == 0 {
            return Ok(());
        }
        self.ask("ROLLBACK TRANSACTION").map(|_| ())
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        self.ask(&format!("SAVE TRANSACTION {name}")).map(|_| ())
    }

    fn rollback_to(&mut self, name: &str) -> Result<()> {
        if self.transaction == 0 {
            return Err(Error::serialization(
                "SQL Server: the server ended the transaction",
            ));
        }
        self.ask(&format!("ROLLBACK TRANSACTION {name}"))
            .map(|_| ())
    }

    fn release_savepoint(&mut self, _: &str) -> Result<()> {
        // (There is no such statement: one of the same name takes its place.)
        Ok(())
    }

    fn execute(&mut self, sql: &str) -> Result<u64> {
        if self.begun && self.transaction == 0 {
            // (It would be committed alone.)
            return Err(Error::serialization(
                "SQL Server: the server ended the transaction",
            ));
        }
        self.ask(sql)
    }

    fn query(&mut self, sql: &str) -> Result<()> {
        self.batch(sql)?;
        loop {
            // (A constant that does not convert is said after the columns,
            // before any row: the caller may ask in another way then.)
            if self.columns.is_some() && matches!(self.next()?, 0xd1 | 0xd2 | 0xfd..=0xff) {
                return Ok(());
            }
            match self.token(&[])? {
                Said::Columns(c) if self.columns.is_none() => self.columns = Some(c),
                Said::Failed(e, gone) => {
                    if gone {
                        self.lost = Some(e.clone());
                    } else {
                        let _ = self.answer();
                    }
                    return Err(e);
                }
                Said::Columns(_) | Said::Done { more: false, .. } | Said::Row(_) => {
                    return Err(malformed());
                }
                Said::Done { .. } | Said::Nothing => {}
            }
        }
    }

    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>> {
        let Some(c) = &self.columns else {
            return Ok(None);
        };
        if c.len() != types.len() {
            return Err(malformed());
        }
        loop {
            match self.token(types)? {
                Said::Row(r) => return Ok(Some(r)),
                Said::Failed(e, gone) => {
                    if gone {
                        self.lost = Some(e.clone());
                    } else {
                        let _ = self.answer();
                    }
                    return Err(e);
                }
                Said::Done { more: false, .. } => {
                    self.columns = None;
                    return Ok(None);
                }
                Said::Columns(_) => return Err(malformed()),
                Said::Done { .. } | Said::Nothing => {}
            }
        }
    }

    fn abandon(&mut self) -> Result<()> {
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        let from = self.read;
        while self.columns.is_some() {
            if self.read - from > READ_ON {
                return self.attention();
            }
            match self.token(&[])? {
                Said::Done { more: false, .. } => self.columns = None,
                Said::Failed(e, true) => {
                    self.lost = Some(e.clone());
                    return Err(e);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Client {
    /// Has the statement ended, its rows let go of: the server says when.
    fn attention(&mut self) -> Result<()> {
        let b = packets(ATTENTION, &[], 4096);
        (self.stream.write_all(&b))
            .and_then(|()| self.stream.flush())
            .map_err(|e| self.broken(&e))?;
        loop {
            // (The message under way ends, then its acknowledgement comes,
            // perhaps in one of its own.)
            if self.last && self.at == self.buffer.len() {
                self.last = false;
            }
            match self.token(&[])? {
                Said::Done {
                    attention: true, ..
                } => {
                    self.columns = None;
                    return Ok(());
                }
                Said::Failed(e, true) => {
                    self.lost = Some(e.clone());
                    return Err(e);
                }
                _ => {}
            }
        }
    }
}
